use sync_client::{Command, Snapshot};

pub fn parse(args: &[String]) -> Option<Command> {
    match args {
        [cmd] if cmd == "status" => Some(Command::Snapshot),
        [cmd, kib, revision] if cmd == "set-limit" => Some(Command::SetLimit {
            kib: kib.parse().ok()?,
            revision: revision.parse().ok()?,
        }),
        _ => None,
    }
}

pub fn folder_limit(shared: u32, folder: Option<u32>) -> String {
    match folder {
        Some(kib) => format!(
            "Folder limit: {kib} KiB/s | Effective: {} KiB/s",
            shared.min(kib)
        ),
        None => format!("Inherited: {shared} KiB/s"),
    }
}

pub fn summary(snapshot: &Snapshot) -> String {
    format!(
        "Revision {} | Download limit: {} KiB/s",
        snapshot.revision, snapshot.download_limit_kib
    )
}

#[test]
fn settings_commands_keep_limit_and_revision_distinct() {
    let command = |args: &[&str]| parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert!(matches!(command(&["status"]), Some(Command::Snapshot)));
    assert!(matches!(
        command(&["set-limit", "250", "4294967296"]),
        Some(Command::SetLimit {
            kib: 250,
            revision: 4294967296
        })
    ));
    for args in [
        &["status", "extra"][..],
        &["set-limit", "250"],
        &["set-limit", "4294967296", "1"],
        &["set-limit", "250", "-1"],
        &["start"],
        &["stop"],
    ] {
        assert!(command(args).is_none(), "{args:?}");
    }
}
