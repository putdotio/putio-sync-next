use super::*;

const DATA: &[u8] = b"123456789";

fn full() -> Vec<u8> {
    reply(206, "Content-Range: bytes 0-8/9\r\nContent-Length: 9", DATA)
}

fn suffix() -> Vec<u8> {
    reply(
        206,
        "Content-Range: bytes 4-8/9\r\nContent-Length: 5",
        b"56789",
    )
}

#[test]
fn verifies_standard_crc32_over_prefix_and_suffix() {
    run([(Some(4), suffix())], async |media, account, stage| {
        let file = metadata(DATA);
        assert_eq!(file["crc32"], "cbf43926");
        let mut api = api([file.clone(), file.clone(), file]);
        let source = source(DATA, &mut api).await;
        stage.write_all(b"1234").unwrap();
        media
            .download(account, &mut api, &source, 4, stage)
            .await
            .unwrap();
        stage.verify(DATA).unwrap();
    });
}

#[test]
fn rereads_the_prefix_after_appending_the_correct_suffix() {
    run([(Some(4), suffix())], async |media, account, stage| {
        let file = metadata(DATA);
        let mut api = api([file.clone(), file.clone(), file]);
        let source = source(DATA, &mut api).await;
        stage.write_all(b"1234").unwrap();
        stage.corrupt_prefix_on_write = true;
        let error = media
            .download(account, &mut api, &source, 4, stage)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        stage.verify(b"x23456789").unwrap();
    });
}

#[test]
fn rejects_version_change_during_resume() {
    run([(Some(4), suffix())], async |media, account, stage| {
        let mut changed = metadata(DATA);
        changed["updated_at"] = json!("fixture-v2");
        let mut api = api([metadata(DATA), metadata(DATA), changed]);
        let source = source(DATA, &mut api).await;
        stage.write_all(b"1234").unwrap();
        let error = media
            .download(account, &mut api, &source, 4, stage)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        stage.verify(DATA).unwrap();
    });
}

#[test]
fn rejects_wrong_crc_even_when_sha256_matches() {
    run([(Some(0), full())], async |media, account, stage| {
        let mut file = metadata(DATA);
        file["crc32"] = json!("00000000");
        let mut api = api([file.clone(), file]);
        let source = source(DATA, &mut api).await;
        let error = media
            .download(account, &mut api, &source, 0, stage)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        stage.verify(DATA).unwrap();
    });
}

#[test]
fn rejects_changed_or_incomplete_metadata_after_the_body() {
    for (field, value) in [
        ("updated_at", json!("fixture-v2")),
        ("updated_at", Value::Null),
        ("size", json!(10)),
        ("id", json!(43)),
        ("crc32", Value::Null),
        ("crc32", json!("00000000")),
        ("name", json!("other.bin")),
        ("parent_id", json!(7)),
    ] {
        run([(Some(0), full())], async |media, account, stage| {
            let mut fresh = metadata(DATA);
            fresh[field] = value;
            let mut api = api([metadata(DATA), fresh]);
            let source = source(DATA, &mut api).await;
            assert!(
                media
                    .download(account, &mut api, &source, 0, stage)
                    .await
                    .is_err(),
                "{field}"
            );
            stage.verify(DATA).unwrap();
        });
    }
}

#[test]
fn refuses_stale_or_wrong_length_prefix_before_requesting_a_suffix() {
    for prefix in [b"123x".as_slice(), b"123", b"12345"] {
        run([], async |media, account, stage| {
            let mut api = api([metadata(DATA), metadata(DATA)]);
            let source = source(DATA, &mut api).await;
            stage.write_all(prefix).unwrap();
            let error = media
                .download(account, &mut api, &source, 4, stage)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            stage.verify(prefix).unwrap();
        });
    }
}

#[test]
fn refuses_changed_version_before_resuming() {
    run([], async |media, account, stage| {
        let mut changed = metadata(DATA);
        changed["updated_at"] = json!("fixture-v2");
        let mut api = api([metadata(DATA), changed]);
        let source = source(DATA, &mut api).await;
        stage.write_all(b"1234").unwrap();
        let error = media
            .download(account, &mut api, &source, 4, stage)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        stage.verify(b"1234").unwrap();
    });
}

#[test]
fn refuses_a_version_change_during_complete_stage_recovery() {
    run([], async |media, account, stage| {
        let mut changed = metadata(DATA);
        changed["updated_at"] = json!("fixture-v2");
        let mut api = api([metadata(DATA), metadata(DATA), changed]);
        let source = source(DATA, &mut api).await;
        stage.write_all(DATA).unwrap();
        let error = media
            .download(account, &mut api, &source, source.file.size, stage)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        stage.verify(DATA).unwrap();
    });
}

#[test]
fn refuses_missing_checksum_or_wrong_source_before_download() {
    for (field, value) in [
        ("crc32", Value::Null),
        ("size", json!(8)),
        ("file_type", json!("FOLDER")),
    ] {
        run([], async |media, account, stage| {
            let mut file = metadata(DATA);
            file[field] = value;
            let mut api = api([file]);
            let source = source(DATA, &mut api).await;
            let error = media
                .download(account, &mut api, &source, 0, stage)
                .await
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            stage.verify(b"").unwrap();
        });
    }
}
