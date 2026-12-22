#![cfg(windows)]

use rune_update::win_install::{extract_overlay_payload, read_overlay};
use std::fs::{self, File};
use std::path::Path;

#[test]
#[ignore = "requires the packaged Windows probe"]
fn setup_contains_the_packaged_probe() {
    let native = Path::new("target/native");
    let mut installers = fs::read_dir(native)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().ends_with("-setup.exe"));
    let mut setup = File::open(installers.next().expect("missing setup executable")).unwrap();
    assert!(installers.next().is_none(), "multiple setup executables");
    let mut info = read_overlay(&mut setup)
        .unwrap()
        .expect("missing setup payload");
    assert_eq!(info.meta.app_id, "org.example.sync-rune-probe");
    assert_eq!(info.meta.name, "Sync Rune Probe");
    assert_eq!(info.meta.exe, "sync-rune-probe.exe");
    let scratch = native.join(format!("unpack-{}", std::process::id()));
    fs::create_dir(&scratch).unwrap();
    info.footer.payload_sha256[0] ^= 1;
    let error = extract_overlay_payload(&mut setup, &info, &scratch).unwrap_err();
    assert!(error.contains("SHA-256 mismatch"), "{error}");
    assert!(fs::read_dir(&scratch).unwrap().next().is_none());
    info.footer.payload_sha256[0] ^= 1;
    extract_overlay_payload(&mut setup, &info, &scratch).unwrap();
    let packaged = native
        .join("sync-rune-probe-windows-x86_64")
        .join(&info.meta.exe);
    let extracted = scratch.join(&info.meta.exe);
    assert!(
        fs::read(packaged).unwrap() == fs::read(extracted).unwrap(),
        "setup executable differs from the packaged probe"
    );
    fs::remove_dir_all(scratch).unwrap();
    println!("Windows setup: rejected mismatched digest, extracted identical probe");
}
