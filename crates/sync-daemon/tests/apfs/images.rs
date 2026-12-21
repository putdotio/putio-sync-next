use super::events;
use nix::sys::statvfs::{FsFlags, statvfs};
use serde_json::Value;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

const IMAGES: [&str; 2] = ["original", "other"];
const DIAGNOSTIC_LIMIT: u64 = 1024;

fn operation(args: &[&str]) -> String {
    match args {
        ["-extract", key, format, ..] => format!("extract:{key}:{format}"),
        ["-convert", format, ..] => format!("convert:{format}"),
        [verb, ..] => verb.to_string(),
        [] => "unknown".into(),
    }
}

fn native(root: &Path, program: &str, args: &[&str], input: &[u8]) -> io::Result<Vec<u8>> {
    let mut stdin = tempfile::tempfile_in(root)?;
    stdin.write_all(input)?;
    stdin.rewind()?;
    let mut output = tempfile::tempfile_in(root)?;
    let mut errors = tempfile::tempfile_in(root)?;
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("HOME", root)
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .current_dir(root)
        .args(args)
        .stdin(stdin)
        .stdout(output.try_clone()?)
        .stderr(errors.try_clone()?);
    let seconds = if args[0] == "create" { 60 } else { 30 };
    let operation = operation(args);
    let status = if std::env::var_os("APFS_CASE").is_some() {
        events::nested(&mut command, seconds)
    } else {
        events::group(&mut command, seconds)
    }
    .inspect_err(|e| eprintln!("APFS native={operation} error={:?}", e.kind()))?;
    let mut bytes = Vec::new();
    if !status.success() {
        errors.rewind()?;
        errors.take(DIAGNOSTIC_LIMIT).read_to_end(&mut bytes)?;
        output.rewind()?;
        output.take(DIAGNOSTIC_LIMIT).read_to_end(&mut bytes)?;
        let reason = diagnostic(&operation, status.code(), &bytes);
        eprintln!("APFS native={operation} status={status} reason={reason}");
        return Err(io::Error::other(format!(
            "{operation}: {status} ({reason})"
        )));
    }
    output.rewind()?;
    output.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn diagnostic(operation: &str, code: Option<i32>, stderr: &[u8]) -> &'static str {
    let text = String::from_utf8_lossy(stderr);
    if operation == "unmountDisk" {
        return if text.contains("dissented") || text.contains("dissenter") {
            "unmount refused"
        } else if text.contains("Resource busy") {
            "Resource busy stage=unmount"
        } else {
            "unmount failed"
        };
    }
    if code == Some(16) && text.contains("Resource busy") {
        if text.contains("couldn't eject") {
            "Resource busy stage=eject"
        } else {
            "Resource busy"
        }
    } else if text.contains("JSON") || text.contains("Invalid object in plist") {
        "invalid JSON conversion"
    } else if text.contains("No value") || text.contains("key path") {
        "missing plist key"
    } else if text.contains("Expected") || text.contains("type mismatch") {
        "unexpected plist type"
    } else if text.contains("Unexpected character")
        || text.contains("parse")
        || text.contains("XML")
    {
        "invalid plist syntax"
    } else {
        "command failed"
    }
}

fn extract(root: &Path, plist: &[u8], key: &str, kind: &str) -> io::Result<String> {
    let bytes = native(
        root,
        "/usr/bin/plutil",
        &[
            "-extract", key, "raw", "-expect", kind, "-n", "-o", "-", "-",
        ],
        plist,
    )?;
    String::from_utf8(bytes).map_err(|_| io::Error::other("Invalid plist output"))
}

fn entities(root: &Path, plist: &[u8], key: &str) -> io::Result<Value> {
    let array = native(
        root,
        "/usr/bin/plutil",
        &["-extract", key, "xml1", "-expect", "array", "-o", "-", "-"],
        plist,
    )
    .inspect_err(|e| eprintln!("APFS entities=extract error={:?}", e.kind()))?;
    let json = native(
        root,
        "/usr/bin/plutil",
        &["-convert", "json", "-o", "-", "-"],
        &array,
    )
    .inspect_err(|e| eprintln!("APFS entities=convert error={:?}", e.kind()))?;
    serde_json::from_slice(&json)
        .inspect_err(|e| eprintln!("APFS entities=json error={:?}", e.classify()))
        .map_err(Into::into)
}

fn disk_number(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

fn whole_device(value: &str) -> bool {
    value.strip_prefix("/dev/disk").is_some_and(disk_number)
}

fn device_kind(value: &str) -> &'static str {
    if whole_device(value) {
        return "whole";
    }
    match value
        .strip_prefix("/dev/disk")
        .and_then(|s| s.split_once('s'))
    {
        Some((disk, part)) if disk_number(disk) && disk_number(part) => "partition",
        _ => "unknown",
    }
}

fn device_entries(entities: &Value) -> io::Result<Vec<String>> {
    let entries = entities
        .as_array()
        .ok_or_else(|| io::Error::other("not-array"))?;
    if entries.is_empty() {
        return Err(io::Error::other("empty-array"));
    }
    entries
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let entry = item
                .get("dev-entry")
                .ok_or_else(|| io::Error::other(format!("missing-entry index={index}")))?;
            entry
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other(format!("non-string-entry index={index}")))
        })
        .collect()
}

fn devices(entities: &Value) -> io::Result<Vec<String>> {
    let devices = device_entries(entities)?;
    if !whole_device(&devices[0]) {
        let first = device_kind(&devices[0]);
        let whole = devices.iter().filter(|device| whole_device(device)).count();
        return Err(io::Error::other(format!(
            "first-device-not-whole first={first} entries={} whole={whole}",
            devices.len()
        )));
    }
    Ok(devices)
}

type Inventory = Vec<(String, Vec<String>)>;

fn image_info(root: &Path) -> io::Result<Vec<u8>> {
    native(root, "/usr/bin/hdiutil", &["info", "-plist"], &[])
}

fn inventory(root: &Path) -> io::Result<Inventory> {
    parse_inventory(root, &image_info(root)?)
}

pub(super) fn other_attached(root: &Path) -> io::Result<bool> {
    let other = root.join("other.dmg");
    Ok(inventory(root)?
        .iter()
        .any(|(path, _)| Path::new(path) == other))
}

fn image_paths(root: &Path, info: &[u8]) -> io::Result<Vec<String>> {
    let count = extract(root, info, "images", "array")?
        .parse::<usize>()
        .map_err(io::Error::other)?;
    (0..count)
        .map(|i| extract(root, info, &format!("images.{i}.image-path"), "string"))
        .collect()
}

fn parse_inventory(root: &Path, info: &[u8]) -> io::Result<Inventory> {
    image_paths(root, info)?
        .into_iter()
        .enumerate()
        .map(|(i, path)| {
            let entries = entities(root, info, &format!("images.{i}.system-entities"))?;
            let devices =
                devices(&entries).inspect_err(|e| eprintln!("APFS entities=devices reason={e}"))?;
            Ok((path, devices))
        })
        .collect()
}

fn attachment_order(entries: &Value, attached: &[String], point: &str) -> String {
    attached
        .iter()
        .enumerate()
        .map(|(i, device)| {
            let kind = device_kind(device);
            let entry = &entries[i];
            if kind == "partition" && entry["mount-point"].as_str() == Some(point) {
                return "mounted";
            }
            match (kind, entry["content-hint"].as_str()) {
                ("whole", Some("GUID_partition_scheme")) => "guid",
                ("partition", Some("Apple_APFS")) => "apfs-partition",
                ("whole", Some("Apple_APFS_Container")) => "container",
                _ => kind,
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn inventory_order(
    root: &Path,
    image: &Path,
    attached: &[String],
    info: &[u8],
) -> io::Result<String> {
    let paths = image_paths(root, info)?;
    let mut matches = paths
        .iter()
        .enumerate()
        .filter(|(_, path)| Path::new(path) == image);
    let Some((i, _)) = matches.next() else {
        return Ok("missing-image".into());
    };
    if matches.next().is_some() {
        return Ok("ambiguous-image".into());
    }
    let current = device_entries(&entities(
        root,
        info,
        &format!("images.{i}.system-entities"),
    )?)?;
    let mut positions = std::collections::BTreeMap::new();
    for (index, device) in attached.iter().enumerate() {
        if positions.insert(device, index).is_some() {
            return Ok("duplicate-attachment".into());
        }
    }
    let mut order = Vec::new();
    for device in &current {
        let Some(index) = positions.remove(device) else {
            return Ok("different-devices".into());
        };
        order.push(index.to_string());
    }
    if !positions.is_empty() {
        return Ok("different-devices".into());
    }
    Ok(order.join(","))
}

fn claim(
    root: &Path,
    name: &str,
    point: &str,
    entries: &Value,
    inspect: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<()> {
    let devices = devices(entries).map_err(|error| {
        eprintln!("APFS entities=devices reason={error}");
        let Ok(attached) = device_entries(entries) else {
            return error;
        };
        let order = attachment_order(entries, &attached, point);
        let image = root.join(format!("{name}.dmg"));
        let inventory = inspect()
            .and_then(|info| inventory_order(root, &image, &attached, &info))
            .unwrap_or_else(|_| "unavailable".into());
        io::Error::other(format!(
            "{error} attach_order={order} info_attach_indices={inventory}"
        ))
    })?;
    fs::File::create_new(root.join(format!("{name}.device")))?.write_all(devices[0].as_bytes())?;
    eprintln!(
        "APFS attach={name} attach_order={}",
        attachment_order(entries, &devices, point)
    );
    Ok(())
}

fn detach_owned(
    root: &Path,
    name: &str,
    mut inspect: impl FnMut(&Path) -> io::Result<Inventory>,
    unmount: impl FnOnce(&str) -> io::Result<()>,
    eject: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<()> {
    let claim = root.join(format!("{name}.device"));
    if !claim.try_exists()? {
        return Ok(());
    }
    let expected = fs::read_to_string(&claim)?;
    fs::remove_file(claim)?;
    let image = root.join(format!("{name}.dmg"));
    verify_device(&image, &expected, inspect(root)?)?;
    unmount(&expected)?;
    verify_device(&image, &expected, inspect(root)?)?;
    eject(&expected)
}

fn verify_device(image: &Path, expected: &str, images: Inventory) -> io::Result<()> {
    let mut matches = images.iter().filter(|(path, _)| Path::new(path) == image);
    if matches
        .next()
        .and_then(|(_, devices)| devices.first())
        .map(String::as_str)
        != Some(expected)
        || matches.next().is_some()
        || images
            .iter()
            .flat_map(|(_, devices)| devices)
            .filter(|d| d.as_str() == expected)
            .count()
            != 1
    {
        return Err(io::Error::other(
            "Changed or ambiguous APFS device ownership",
        ));
    }
    Ok(())
}

pub(super) fn detach(root: &Path) -> io::Result<()> {
    let mut failure = None;
    for name in IMAGES {
        if let Err(error) = detach_owned(
            root,
            name,
            inventory,
            |disk| {
                native(root, "/usr/sbin/diskutil", &["unmountDisk", disk], &[])?;
                eprintln!("APFS unmount={name} status=complete");
                Ok(())
            },
            |disk| native(root, "/usr/bin/hdiutil", &["detach", disk], &[]).map(drop),
        ) {
            eprintln!("APFS detach={name} failed: {error}");
            failure.get_or_insert(error);
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    for (path, _) in inventory(root)? {
        if let Some(name) = IMAGES
            .iter()
            .find(|name| root.join(format!("{name}.dmg")) == Path::new(&path))
        {
            eprintln!("APFS inventory={name} state=still-attached");
            return Err(io::Error::other("APFS image still attached"));
        }
    }
    for dir in ["drive", "parked", "Music/nested"] {
        let mount = root.join(dir);
        if mount.try_exists()? {
            let meta = mount.symlink_metadata()?;
            if !meta.is_dir() || meta.dev() != root.metadata()?.dev() {
                return Err(io::Error::other("APFS mount remains"));
            }
            fs::remove_dir(mount)?;
        }
    }
    Ok(())
}

pub(super) fn create(root: &Path) -> io::Result<()> {
    for name in IMAGES {
        native(
            root,
            "/usr/bin/hdiutil",
            &[
                "create",
                "-type",
                "UDIF",
                "-size",
                "256m",
                "-layout",
                "NONE",
                "-fs",
                "APFS",
                "-volname",
                name,
                "-nospotlight",
                &format!("{name}.dmg"),
            ],
            &[],
        )?;
    }
    Ok(())
}

fn attach(root: &Path, name: &str, dir: &str, readonly: bool) -> io::Result<String> {
    let mount = root.join(dir);
    fs::create_dir(&mount)?;
    let point = mount
        .to_str()
        .ok_or_else(|| io::Error::other("Invalid mount path"))?;
    let image = format!("{name}.dmg");
    let mut args = vec![
        "attach",
        "-plist",
        "-nobrowse",
        "-noautoopen",
        "-mountpoint",
        point,
    ];
    if readonly {
        args.push("-readonly");
    }
    args.push(&image);
    let attached = native(root, "/usr/bin/hdiutil", &args, &[])?;
    let entries = entities(root, &attached, "system-entities")
        .inspect_err(|_| eprintln!("APFS attach={name} failed=inventory"))?;
    claim(root, name, point, &entries, || image_info(root))
        .inspect_err(|e| eprintln!("APFS attach={name} failed=inventory reason={e}"))?;
    let info = native(root, "/usr/sbin/diskutil", &["info", "-plist", point], &[])?;
    let field = |key| extract(root, &info, key, "string");
    let uuid = field("VolumeUUID")?;
    let valid_uuid = uuid.len() == 36
        && uuid.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    let expected_path = field("MountPoint")? == point;
    let apfs = field("FilesystemType")? == "apfs";
    let separate = mount.metadata()?.dev() != root.metadata()?.dev();
    let actual_readonly = statvfs(&mount)?.flags().contains(FsFlags::ST_RDONLY);
    if !expected_path || !apfs || !separate || actual_readonly != readonly || !valid_uuid {
        eprintln!(
            "APFS attach={name} expected_path={expected_path} apfs={apfs} separate={separate} \
             readonly={actual_readonly} expected_readonly={readonly} valid_uuid={valid_uuid}"
        );
        return Err(io::Error::other("Invalid private APFS mount"));
    }
    Ok(uuid)
}

pub(super) fn mount(action: &str) -> io::Result<String> {
    transition(action, None)
}

pub(super) fn replace_after_restart(device: u64) -> io::Result<String> {
    transition("other", Some(device))
}

fn transition(action: &str, restarted: Option<u64>) -> io::Result<String> {
    let root = std::env::current_dir()?;
    eprintln!("APFS phase={action}");
    if let Some(device) = restarted {
        super::busy::restart(&root, device, "before-detach");
    }
    detach(&root).inspect_err(|_| {
        eprintln!("APFS phase={action} failed=detach");
        if let Some(device) = restarted {
            super::busy::restart(&root, device, "after-failure");
        }
    })?;
    match action {
        "unplug" => Ok(String::new()),
        "nested" => attach(&root, "original", "Music/nested", true),
        "renumbered" => {
            attach(&root, "other", "parked", true)?;
            attach(&root, "original", "drive", false)
        }
        "readonly" => attach(&root, "original", "drive", true),
        "original" | "other" => attach(&root, action, "drive", false),
        _ => Err(io::Error::other("Unknown APFS operation")),
    }
}

#[test]
fn native_inventory_requires_whole_devices() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let plist = br#"<?xml version="1.0" encoding="UTF-8"?>
    <plist version="1.0"><dict><key>images</key><array><dict>
    <key>image-path</key><string>/scratch/other.dmg</string>
    <key>image-alias</key><data>YWJj</data>
    <key>system-entities</key><array><dict>
    <key>dev-entry</key><string>/dev/disk5</string>
    </dict></array></dict></array></dict></plist>"#;
    native(dir.path(), "/usr/bin/plutil", &["-lint", "-"], plist)?;
    eprintln!("APFS sample=alias-data plist=valid");
    assert_eq!(
        parse_inventory(dir.path(), plist)?,
        vec![("/scratch/other.dmg".into(), vec!["/dev/disk5".into()])]
    );
    eprintln!("APFS sample=alias-data isolated-entities=passed");
    for bad in [
        "",
        "disk5",
        "/dev/disk",
        "/dev/disk5s1",
        "/dev/disk5\n",
        "-force",
    ] {
        assert!(devices(&serde_json::json!([{"dev-entry": bad}])).is_err());
    }
    for (bad, reason) in [
        ("null", "not-array"),
        ("[]", "empty-array"),
        ("[{}]", "missing-entry index=0"),
        (r#"[{"dev-entry":5}]"#, "non-string-entry index=0"),
        (
            r#"[{"dev-entry":"/dev/disk5"},{"name":"private"}]"#,
            "missing-entry index=1",
        ),
        (
            r#"[{"dev-entry":"/dev/disk5s1"},{"dev-entry":"/dev/disk5"}]"#,
            "first-device-not-whole first=partition entries=2 whole=1",
        ),
        (
            r#"[{"dev-entry":"/dev/disk5s1"}]"#,
            "first-device-not-whole first=partition entries=1 whole=0",
        ),
        (
            r#"[{"dev-entry":"private"},{"dev-entry":"/dev/disk5"},{"dev-entry":"/dev/disk6"}]"#,
            "first-device-not-whole first=unknown entries=3 whole=2",
        ),
    ] {
        assert_eq!(
            devices(&serde_json::from_str(bad)?)
                .unwrap_err()
                .to_string(),
            reason
        );
    }
    Ok(())
}

#[test]
fn partition_first_reports_order_without_claiming_the_image() -> io::Result<()> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let point = "private-mount";
    let entries = json!([
        {"dev-entry":"/dev/disk5s1","content-hint":"Apple_APFS"},
        {"dev-entry":"/dev/disk6s1","mount-point":point},
        {"dev-entry":"/dev/disk6","content-hint":"private-hint"},
        {"dev-entry":"/dev/disk5","content-hint":"GUID_partition_scheme"}
    ]);
    let image = |list: &Value| json!({"image-path":root.join("other.dmg"), "system-entities":list});
    let unrelated = json!({"image-path":"private-image","system-entities":entries});
    let reordered = json!([entries[3], entries[0], entries[2], entries[1]]);
    let changed = json!([entries[3], entries[0], entries[2], {"dev-entry":"private-device"}]);
    let duplicate = json!([entries[3], entries[0], entries[2], entries[2]]);
    let expected = "first-device-not-whole first=partition entries=4 whole=2 \
                    attach_order=apfs-partition,mounted,whole,guid info_attach_indices=";
    for (images, result) in [
        (json!([unrelated, image(&reordered)]), "3,0,2,1"),
        (json!([image(&entries)]), "0,1,2,3"),
        (json!([image(&changed)]), "different-devices"),
        (json!([image(&duplicate)]), "different-devices"),
        (json!([unrelated]), "missing-image"),
        (
            json!([image(&entries), image(&reordered)]),
            "ambiguous-image",
        ),
    ] {
        let info = serde_json::to_vec(&json!({"images":images}))?;
        let error = claim(root, "other", point, &entries, || Ok(info)).unwrap_err();
        assert!(
            error.to_string() == format!("{expected}{result}"),
            "unexpected evidence for {result}"
        );
        assert!(!root.join("other.device").try_exists()?);
    }
    let error = claim(root, "other", point, &entries, || {
        Err(io::Error::other("private-error"))
    })
    .unwrap_err();
    assert!(error.to_string() == format!("{expected}unavailable"));
    assert!(!root.join("other.device").try_exists()?);
    let invalid = json!([entries[0], {"private":"invalid"}]);
    let error = claim(root, "other", point, &invalid, || {
        panic!("unexpected probe")
    })
    .unwrap_err();
    assert!(error.to_string() == "missing-entry index=1");
    assert!(!root.join("other.device").try_exists()?);
    claim(root, "other", point, &reordered, || {
        panic!("unexpected probe")
    })?;
    assert!(fs::read_to_string(root.join("other.device"))? == "/dev/disk5");
    Ok(())
}

#[test]
fn changed_missing_or_ambiguous_mapping_never_ejects() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let image =
        |name: &str, disk: &str| (root.join(name).display().to_string(), vec![disk.to_owned()]);
    let owned = image("other.dmg", "/dev/disk5");
    let unrelated = image("unrelated.dmg", "/dev/disk5");
    for images in [
        vec![],
        vec![unrelated.clone()],
        vec![image("other.dmg", "/dev/disk6"), unrelated.clone()],
        vec![owned.clone(), unrelated],
        vec![owned.clone(), owned],
    ] {
        fs::write(root.join("other.device"), "/dev/disk5")?;
        assert!(
            detach_owned(
                root,
                "other",
                |_| Ok(images.clone()),
                |_| panic!("unsafe unmount"),
                |_| panic!("unsafe eject")
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn eject_requires_fresh_ownership_after_unmount() -> io::Result<()> {
    use std::cell::Cell;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let claim = root.join("other.device");
    let image = root.join("other.dmg").display().to_string();
    for (busy, changed) in [(true, false), (false, true), (false, false)] {
        fs::write(&claim, "/dev/disk5")?;
        let reads = Cell::new(0);
        let unmounted = Cell::new(false);
        let ejected = Cell::new(false);
        let result = detach_owned(
            root,
            "other",
            |_| {
                assert_eq!(reads.get(), usize::from(unmounted.get()));
                reads.set(reads.get() + 1);
                let disk = if changed && unmounted.get() {
                    "/dev/disk6"
                } else {
                    "/dev/disk5"
                };
                Ok(vec![(image.clone(), vec![disk.into()])])
            },
            |disk| {
                assert_eq!(disk, "/dev/disk5");
                assert_eq!(reads.get(), 1);
                if busy {
                    return Err(io::Error::from_raw_os_error(16));
                }
                unmounted.set(true);
                Ok(())
            },
            |disk| {
                assert_eq!(disk, "/dev/disk5");
                assert_eq!(reads.get(), 2);
                ejected.set(true);
                Ok(())
            },
        );
        assert_eq!(result.is_ok(), !busy && !changed);
        assert_eq!(ejected.get(), result.is_ok());
        assert_eq!(reads.get(), if busy { 1 } else { 2 });
        assert!(!claim.try_exists()?);
    }
    Ok(())
}

#[test]
fn busy_diagnostic_distinguishes_eject_without_exposing_the_device() {
    let eject = b"hdiutil: couldn't eject \"disk5\" - Resource busy\n";
    assert_eq!(
        diagnostic("detach", Some(16), eject),
        "Resource busy stage=eject"
    );
    assert_eq!(
        diagnostic("detach", Some(16), b"Resource busy"),
        "Resource busy"
    );
    assert_eq!(diagnostic("detach", Some(1), eject), "command failed");
    for (message, reason) in [
        (
            "Unmount was dissented by PID 123 (private)",
            "unmount refused",
        ),
        ("dissenter: private", "unmount refused"),
        ("Resource busy: private", "Resource busy stage=unmount"),
        ("private could not be unmounted", "unmount failed"),
    ] {
        assert_eq!(
            diagnostic("unmountDisk", Some(1), message.as_bytes()),
            reason
        );
    }
}

#[test]
fn cleanup_never_repeats_a_failed_detach() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    for code in [16, 1] {
        fs::write(root.join("other.device"), "/dev/disk5")?;
        let inventory = |root: &Path| {
            Ok(vec![
                (
                    root.join("other.dmg").display().to_string(),
                    vec!["/dev/disk5".into()],
                ),
                (
                    root.join("unrelated.dmg").display().to_string(),
                    vec!["/dev/disk9".into()],
                ),
            ])
        };
        let error = detach_owned(
            root,
            "other",
            inventory,
            |_| Ok(()),
            |disk| {
                assert_eq!(disk, "/dev/disk5");
                Err(io::Error::from_raw_os_error(code))
            },
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(code));
        detach_owned(
            root,
            "other",
            inventory,
            |_| panic!("repeated unmount"),
            |_| panic!("repeated detach"),
        )?;
    }
    assert_eq!(
        diagnostic("detach", Some(16), b"private detail"),
        "command failed"
    );
    assert_eq!(
        diagnostic(
            "convert:json",
            Some(1),
            b"private detail: Invalid object in plist for JSON format"
        ),
        "invalid JSON conversion"
    );
    Ok(())
}
