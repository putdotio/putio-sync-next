use super::super::exercise_from;
use super::*;

pub(in crate::service::auth) fn slot(profile: &Path) -> Location {
    Location::open(profile, 7, REQUEST, 9).unwrap()
}

pub(in crate::service::auth) fn interrupt(
    base: &Path,
    open: fn(&Path) -> Location,
) -> io::Result<()> {
    let (root, _) = seed(base)?;
    let location = open(&root);
    assert!(matches!(location.load(), Err(Failure::Missing)));
    let stored = journey(
        &root,
        [
            ("POST", Reply::Headers(CREATED)),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::Headers("204 No Content\r\nUpload-Offset: 2"),
            ),
            ("HEAD", Reply::Offset),
            (
                "PATCH",
                Reply::LostAfterPrefix {
                    sent: 2..6,
                    accepted: 2,
                },
            ),
        ],
        move |root, server| {
            let attempt = attempts_with_slot(root, server, location);
            assert_eq!(attempt(2, 100)?, Phase::Bound);
            failure(attempt(4, 100), ErrorKind::Transport);
            check_pending(root, Phase::Bound, (2, 6))
        },
    );
    assert_eq!(stored, DATA[..4]);
    check_private(&root)?;
    fs::write(base.join("server-prefix"), stored)
}

pub(in crate::service::auth) fn resume(base: &Path, location: Location) -> io::Result<()> {
    let root = base.join("profile");
    check_pending(&root, Phase::Bound, (2, 6))?;
    match location.load() {
        Err(Failure::Missing) => panic!("missing saved upload location"),
        Err(error) => return Err(storage(error)),
        Ok(session) => assert!(session.location() == LOCATION),
    }
    let prefix = fs::read(base.join("server-prefix"))?;
    assert_eq!(prefix, DATA[..4]);
    let profile = root.clone();
    let stored = exercise_from(
        DATA,
        prefix,
        [("HEAD", Reply::Offset), ("PATCH", Reply::Complete)],
        async move |server| {
            tokio::task::spawn_blocking(move || {
                let attempt = attempts_with_slot(&profile, server, location);
                assert_eq!(
                    attempt(9, 100).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                assert_eq!(
                    attempt(9, 102).unwrap(),
                    Phase::Confirmed(Completion::File(42))
                );
            })
            .await
            .unwrap();
        },
    );
    assert_eq!(stored, DATA);
    assert_eq!(fs::read(base.join("files").join(NAME))?, DATA);
    check_pending(&root, Phase::Confirmed(Completion::File(42)), (9, 9))?;
    check_private(&root)
}

#[test]
fn fresh_server_requires_head_at_an_interior_offset() -> io::Result<()> {
    let scratch = tempfile::tempdir()?;
    let base = scratch.path();
    let mock = |profile: &Path| Location::mock(profile, 7, REQUEST, 9);
    interrupt(base, mock)?;
    let location = mock(&base.join("profile"));
    location
        .save(&Upload::restore(LOCATION, 9).unwrap())
        .unwrap();
    resume(base, location)
}
