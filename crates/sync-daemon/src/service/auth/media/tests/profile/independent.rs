use super::*;
use sync_core::planner::Receipt;

const FILMS: FileId = FileId::new(10);
const MUSIC: FileId = FileId::new(20);

#[derive(Clone, Copy)]
struct Download {
    pair: &'static str,
    parent: FileId,
    id: FileId,
    name: &'static str,
    bytes: &'static [u8],
}

const PREVIOUS: Download = Download {
    pair: "films",
    parent: FILMS,
    id: FileId::new(41),
    name: "previous.bin",
    bytes: b"previous",
};
const FILM: Download = Download {
    pair: "films",
    parent: FILMS,
    id: FILE,
    name: NAME,
    bytes: DATA,
};
const TRACK: Download = Download {
    pair: "music",
    parent: MUSIC,
    id: FileId::new(43),
    name: NAME,
    bytes: b"12345678",
};

impl Transport for Download {
    async fn send(&mut self, request: Request) -> io::Result<Response> {
        assert!(request.headers == [("Authorization", "Token synthetic-api".into())]);
        assert!(request.url.ends_with(&format!("/files/{}", self.id.get())));
        let mut file = metadata(self.bytes);
        file["id"] = json!(self.id.get());
        file["parent_id"] = json!(self.parent.get());
        file["name"] = json!(self.name);
        Ok(Response {
            status: 200,
            headers: vec![],
            body: serde_json::to_vec(&json!({"status":"OK","file":file}))?,
        })
    }
}

fn configure() -> io::Result<Pair> {
    let roots = [("films", FILMS), ("music", MUSIC)];
    let folders = roots.map(|(name, id)| Entry {
        id,
        name: name.into(),
        parent: FileId::ROOT,
        directory: true,
        version: None,
    });
    let downloads = [PREVIOUS, FILM, TRACK];
    let files = downloads.map(|file| Entry {
        id: file.id,
        parent: file.parent,
        name: file.name.into(),
        directory: false,
        version: None,
    });
    let mut catalog =
        Catalog::new(7, folders.into_iter().chain(files))?.with_complete_trees(&[FILMS, MUSIC])?;
    for file in downloads {
        catalog.verify_bytes(file.id.get(), file.bytes)?;
    }
    Pair::configured(catalog, &roots)
}

fn serve_downloads(exercise: impl FnOnce(SocketAddr, &[u8]) -> io::Result<()>) -> io::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(vec![ORIGIN.into()]).unwrap();
    #[expect(deprecated, reason = "Match reqwest's ring provider on loopback only")]
    let provider = rustls::crypto::ring::default_provider();
    let config = Arc::new(
        ServerConfig::builder_with_provider(provider.into())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap(),
    );
    thread::scope(|scope| {
        scope.spawn(|| {
            let prefix = reply(
                206,
                "Content-Range: bytes 0-7/8\r\nContent-Length: 8",
                "abc",
            );
            let suffix = reply(
                206,
                "Content-Range: bytes 3-7/8\r\nContent-Length: 5",
                "defgh",
            );
            let [previous] = full(PREVIOUS.bytes);
            let [track] = full(TRACK.bytes);
            for (id, (offset, response)) in [
                (41, previous),
                (42, (Some(0), prefix)),
                (43, track),
                (42, (Some(3), suffix)),
            ] {
                let path = format!("/v2/files/{id}/download");
                exchange(&listener, &config, ORIGIN, &path, offset, &response);
            }
            let (end, _) = listener.accept().unwrap();
            end.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            assert_eq!(end.peek(&mut [0]).unwrap(), 0, "unexpected download");
        });
        let _wake = Wake(addr);
        exercise(addr, cert.der())
    })
}

impl Download {
    fn prepare(self, pair: &Pair) -> io::Result<String> {
        pair.begin(self.pair, self.id)
    }

    fn commit(self, pair: &Pair, request: &str, staged: Outcome) -> io::Result<Receipt> {
        let Outcome::Staged(receipt) = staged else {
            panic!("expected staged file");
        };
        let target = pair.root.with_file_name(self.pair).join(self.name);
        assert!(!target.try_exists()?);
        assert_eq!(
            pair.advance_request(request, Goal::Verify)?,
            Outcome::Verified(receipt)
        );
        assert!(!target.try_exists()?);
        assert_eq!(
            pair.advance_request(request, Goal::Commit)?,
            Outcome::Committed(receipt)
        );
        assert_eq!(target.metadata()?.ino(), receipt.identity);
        assert_eq!(fs::read(target)?, self.bytes);
        Ok(receipt)
    }
}

fn unavailable(pair: &Pair, id: &str, allocated: Receipt) -> io::Result<()> {
    let mut profile = pair.open()?;
    let cursor = profile.runtime()?;
    let (_, states) = profile.folders(&pair.catalog)?;
    assert_eq!(states[0].name, "films");
    let reason = states[0].unavailable.as_ref().expect("films unavailable");
    assert_eq!(states[1].name, "music");
    assert!(states[1].unavailable.is_none());
    assert_eq!(
        &profile
            .plan(&pair.catalog, "films")
            .unwrap_err()
            .to_string(),
        reason
    );
    let error = profile
        .rescan_local(
            7,
            profile.current()?.0,
            "films",
            pair.now.get(),
            || pair.read(),
            |phase| panic!("unexpected change: {phase:?}"),
        )
        .unwrap_err();
    assert_eq!(&error.to_string(), reason);
    let error = profile
        .stage_with(
            7,
            id,
            pair.now.get(),
            || pair.read(),
            |_, _, _| panic!("download for unavailable root"),
            |phase| panic!("unexpected change: {phase:?}"),
        )
        .unwrap_err();
    assert_eq!(&error.to_string(), reason);
    assert_eq!(
        profile.operation(7, id)?.outcome,
        Outcome::Allocated(allocated.identity)
    );
    assert_eq!(profile.runtime()?, cursor);
    assert_eq!(fs::read(pair.entry(allocated.identity)?.path())?, b"abc");
    Ok(())
}

#[test]
fn offline_pair_keeps_its_prefix_while_an_independent_pair_commits() -> io::Result<()> {
    let pair = configure()?;
    let films = pair.target.parent().unwrap();
    let away = films.with_file_name("away");
    let music = films.with_file_name("music");
    let identity = films.metadata()?.ino();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let account = runtime.block_on(api([]).account()).unwrap();
    serve_downloads(|addr, der| {
        let stage = |file: Download, request: &str| -> io::Result<Outcome> {
            let mut profile = pair.open()?;
            let mut media = Media::loopback(addr, der, profile.deadlines())?;
            let op = profile.stage_with(
                account.user_id,
                request,
                pair.now.get(),
                || pair.read(),
                |op, offset, stage| {
                    media.stage_ready(offset, file.bytes.len() as u64)?;
                    let token = AccessToken::new("synthetic-api".into()).unwrap();
                    let mut api = putio_sdk::Client::new(file, Some(token));
                    let source = FixtureSource {
                        file: runtime.block_on(api.file(file.id)).unwrap(),
                        bytes: file.bytes,
                    };
                    source.check_operation(op)?;
                    runtime.block_on(media.download(&account, &mut api, &source, offset, stage))
                },
                |_| Ok(()),
            )?;
            Ok(op.outcome)
        };

        let previous_id = PREVIOUS.prepare(&pair)?;
        let previous = PREVIOUS.commit(&pair, &previous_id, stage(PREVIOUS, &previous_id)?)?;
        let id = FILM.prepare(&pair)?;
        assert_eq!(
            stage(FILM, &id).unwrap_err().kind(),
            ErrorKind::ConnectionAborted
        );
        let op = pair.open()?.operation(7, &id)?;
        pair.now.set(op.retry.expect("missing film retry").after);
        let Outcome::Allocated(allocated) = op.outcome else {
            panic!("lost allocation");
        };
        let allocated = saved(allocated, FILM.bytes);
        let prefix = pair.entry(allocated.identity)?.path();
        assert_eq!(fs::read(&prefix)?, b"abc");
        assert!(!pair.target.try_exists()?);

        fs::rename(films, &away)?;
        unavailable(&pair, &id, allocated)?;
        assert!(!films.try_exists()?);
        let track_id = TRACK.prepare(&pair)?;
        let track = TRACK.commit(&pair, &track_id, stage(TRACK, &track_id)?)?;
        assert!(!films.try_exists()?);
        assert_eq!(fs::read(&prefix)?, b"abc");
        assert_eq!(
            away.join(PREVIOUS.name).metadata()?.ino(),
            previous.identity
        );

        fs::create_dir(films)?;
        assert_ne!(films.metadata()?.ino(), identity);
        unavailable(&pair, &id, allocated)?;
        assert_eq!(films.read_dir()?.count(), 0);
        fs::remove_dir(films)?;
        fs::rename(&away, films)?;
        assert_eq!(films.metadata()?.ino(), identity);
        assert_eq!(FILM.commit(&pair, &id, stage(FILM, &id)?)?, allocated);
        assert!(!prefix.try_exists()?);

        let profile = pair.open()?;
        for file in [FILM, TRACK] {
            assert!(profile.plan(&pair.catalog, file.pair)?.is_empty());
        }
        let cursor = profile.runtime()?;
        drop(profile);
        for (file, request, receipt) in [
            (PREVIOUS, previous_id, previous),
            (FILM, id, allocated),
            (TRACK, track_id, track),
        ] {
            assert_eq!(stage(file, &request)?, Outcome::Committed(receipt));
        }
        assert_eq!(pair.open()?.runtime()?, cursor);
        assert_eq!(fs::read(films.join(PREVIOUS.name))?, PREVIOUS.bytes);
        assert_eq!(fs::read(music.join(TRACK.name))?, TRACK.bytes);
        Ok(())
    })
}
