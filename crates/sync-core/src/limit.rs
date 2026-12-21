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
    let doc =
        Document::parse(text).map_err(|_| io::Error::other("Fix TOML syntax in config.toml."))?;
    if doc.iter().any(|(key, _)| !matches!(key, KEY | "folders")) {
        return Err(io::Error::other(
            "Keep only download_limit_kib and folders in config.toml.",
        ));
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
