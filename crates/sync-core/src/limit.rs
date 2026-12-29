use std::io;
use std::ops::Range;
use toml_edit::Document;

pub(crate) const KEY: &str = "download_limit_kib";
pub(crate) const MAX_CONFIG: u64 = 64 * 1024;
pub const STALE: &str = "Config changed. Read status and retry.";

fn invalid() -> io::Error {
    io::Error::other("Set download_limit_kib to an integer from 1 to 1048576.")
}

pub(crate) fn parse(text: &str) -> io::Result<(u32, Range<usize>, Document<&str>)> {
    if text.len() > MAX_CONFIG as usize {
        return Err(io::Error::other("Reduce config.toml to 64 KiB."));
    }
    let line = |span: Option<Range<usize>>| {
        let before = span.and_then(|span| text.get(..span.start));
        before.map_or(1, |before| before.matches('\n').count() + 1)
    };
    let doc = Document::parse(text).map_err(|error| {
        let line = line(error.span());
        io::Error::other(format!("Line {line}: this is not valid TOML."))
    })?;
    if let Some((key, _)) = doc.iter().find(|(key, _)| !matches!(*key, KEY | "folders")) {
        let line = line(doc.key(key).and_then(toml_edit::Key::span));
        return Err(io::Error::other(format!(
            "Line {line}: {key:?} is not a setting."
        )));
    }
    let field = doc.get(KEY).ok_or_else(invalid)?;
    let kib = field
        .as_integer()
        .filter(|n| (1..=1_048_576).contains(n))
        .ok_or_else(invalid)?;
    Ok((
        u32::try_from(kib).map_err(|_| invalid())?,
        field.span().ok_or_else(invalid)?,
        doc,
    ))
}

pub fn read_only_limit(text: &str) -> io::Result<u32> {
    let (kib, _, doc) = parse(text)?;
    if doc.contains_key("folders") {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(kib)
}

pub fn edit(text: &str, kib: u32) -> io::Result<String> {
    if !(1..=1_048_576).contains(&kib) {
        return Err(invalid());
    }
    let mut next = text.to_owned();
    next.replace_range(parse(text)?.1, &kib.to_string());
    if next.len() > MAX_CONFIG as usize {
        return Err(io::Error::other("Reduce config.toml to 64 KiB."));
    }
    Ok(next)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn edit_folder(
    text: &str,
    account: u64,
    name: &str,
    kib: Option<u32>,
) -> io::Result<String> {
    use crate::folders::accounts;

    let (global, _, doc) = parse(text)?;
    let mut expected = accounts(doc.as_table())?;
    let pair = expected
        .get_mut(&account)
        .and_then(|settings| settings.pairs.get_mut(name))
        .ok_or_else(|| io::Error::other("Choose a configured folder pair."))?;
    if pair.download_limit_kib == kib {
        return Ok(text.to_owned());
    }
    pair.download_limit_kib = kib;

    let table = doc
        .get("folders")
        .and_then(|item| item.get(account.to_string()))
        .and_then(|item| item.get("pairs"))
        .and_then(|item| item.get(name))
        .and_then(toml_edit::Item::as_table)
        .ok_or_else(invalid)?;
    let first = text.len() - text.trim_start_matches('\u{feff}').len();
    let line_start = |at: usize| text[..at].rfind('\n').map_or(first, |i| i + 1);
    let mut next = text.to_owned();
    match (table.get(KEY), kib) {
        (Some(field), Some(value)) => {
            next.replace_range(field.span().ok_or_else(invalid)?, &value.to_string());
        }
        (Some(field), None) => {
            let span = field.span().ok_or_else(invalid)?;
            let tail = &text[span.end..];
            let line = tail.split_inclusive('\n').next().unwrap_or_default();
            // Leave a trailing comment on its own line.
            let end = if line.trim().is_empty() {
                span.end + line.len()
            } else {
                span.end
            };
            next.replace_range(line_start(span.start)..end, "");
        }
        (None, Some(value)) => {
            // Copy the required mode key's indentation and any dotted path verbatim.
            let mode = table
                .key("mode")
                .and_then(toml_edit::Key::span)
                .ok_or_else(invalid)?;
            let start = line_start(mode.start);
            let prefix = &text[start..mode.start];
            let end = text[start..].find('\n').map_or(start, |i| start + i + 1);
            let newline = if text[..end].ends_with("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            next.insert_str(start, &format!("{prefix}{KEY} = {value}{newline}"));
        }
        (None, None) => return Err(invalid()),
    }
    let (limit, _, edited) = parse(&next)?;
    if limit != global || accounts(edited.as_table())? != expected {
        return Err(invalid());
    }
    Ok(next)
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[test]
fn folder_limits_follow_dotted_keys_and_keep_comments() -> io::Result<()> {
    let text = concat!(
        "download_limit_kib = 1_000\r\n",
        "folders.8.pairs.a.local = '/a'\r\n",
        "folders.8.pairs.a.remote = 1\r\n",
        "folders.8.pairs.a.mode = 'download'\r\n",
        "folders.8.pairs.a.download_limit_kib = 42\r\n",
        "folders.7.pairs.a.local = '/b'\r\n",
        "folders.7.pairs.a.remote = 2\r\n",
        "  folders.'7'.pairs.\"a\" . 'mode' = 'download' # last",
    );
    let added = edit_folder(text, 7, "a", Some(1))?;
    let line = "  folders.'7'.pairs.\"a\" . download_limit_kib = 1\r\n";
    assert_eq!(
        added,
        text.replace("  folders.", &format!("{line}  folders."))
    );
    assert_eq!(edit_folder(&added, 7, "a", None)?, text);
    let hex = "folders.7.pairs.a.'download_limit_kib'=0x2A # mine\r\n";
    let quoted = added.replace(line, hex);
    assert_eq!(edit_folder(&quoted, 7, "a", Some(42))?, quoted);
    assert_eq!(
        edit_folder(&quoted, 7, "a", Some(1_048_576))?,
        quoted.replace("0x2A", "1048576")
    );
    assert_eq!(
        edit_folder(&quoted, 7, "a", None)?,
        added.replace(line, " # mine\r\n")
    );
    Ok(())
}
