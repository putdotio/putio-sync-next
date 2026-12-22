#![cfg(target_os = "macos")]

use std::process::Command;

fn output(command: &mut Command) -> String {
    let result = command.output().unwrap();
    assert!(result.status.success(), "{command:?}: {result:?}");
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

#[test]
#[ignore = "requires the packaged macOS probe"]
fn packaged_deployment_target() {
    const FLOOR: &str = "13.0";
    let contents = std::path::Path::new("target/native/Sync Rune Probe.app/Contents");
    let plist = |key: &str| {
        output(
            Command::new("plutil")
                .args(["-extract", key, "raw", "-expect", "string", "-o", "-"])
                .arg(contents.join("Info.plist")),
        )
    };
    assert_eq!(plist("LSMinimumSystemVersion"), FLOOR, "bundle minimum");
    let name = plist("CFBundleExecutable");
    assert_eq!(name, "sync-rune-probe");
    let executable = contents.join("MacOS").join(name);
    let archs = output(
        Command::new("xcrun")
            .args(["lipo", "-archs"])
            .arg(&executable),
    );
    assert!(!archs.is_empty());
    for arch in archs.split_whitespace() {
        let build = output(
            Command::new("xcrun")
                .args(["vtool", "-arch", arch, "-show-build"])
                .arg(&executable),
        );
        let fields = |key: &str| {
            build
                .lines()
                .filter_map(|line| {
                    let mut words = line.split_whitespace();
                    (words.next()? == key).then_some(words.next()?)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(fields("platform"), ["MACOS"], "platform for {arch}");
        assert_eq!(fields("minos"), [FLOOR], "executable minimum for {arch}");
        println!("macOS {arch}: bundle and executable minimum {FLOOR}");
    }
}
