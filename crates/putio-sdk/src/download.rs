use crate::{Error, Response, Result};

/// Byte framing for one open-ended media response.
#[derive(Debug)]
#[must_use = "pass every chunk through the validator and call finish at clean EOF"]
pub struct DownloadBody {
    remaining: Option<u64>,
}

impl Response {
    /// Validate the final response headers for [`crate::Account::download`].
    /// Supply the requested offset and the independently known full file size.
    /// Leave `body` empty and stream the payload without content decoding.
    /// Nonempty files require a single 206 range through the last byte.
    /// An empty file requires 200, an explicit zero length and no range.
    pub fn download_body(&self, offset: u64, size: u64) -> Result<DownloadBody> {
        if offset > size || (offset == size && size != 0) {
            return Err(Error::invalid());
        }
        let remaining = size - offset;
        let length = self.number("Content-Length")?;
        let range = self.header("Content-Range")?;
        if !self.body.is_empty()
            || length.is_some_and(|n| n != remaining)
            || self.header("Content-Type")?.is_some_and(|value| {
                let media_type = value.split_once(';').map_or(value, |(name, _)| name);
                media_type
                    .trim_end()
                    .eq_ignore_ascii_case("multipart/byteranges")
            })
            || self
                .header("Content-Encoding")?
                .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
            || self
                .header("Transfer-Encoding")?
                .is_some_and(|v| length.is_some() || !v.eq_ignore_ascii_case("chunked"))
        {
            return Err(Error::contract());
        }
        match (self.status, size, range) {
            (200, 0, None) if length == Some(0) => (),
            (206, 1.., Some(value)) if byte_range(value) == Some((offset, size - 1, size)) => (),
            _ => return Err(Error::contract()),
        }
        Ok(DownloadBody {
            remaining: Some(remaining),
        })
    }
}

fn byte_range(value: &str) -> Option<(u64, u64, u64)> {
    fn decimal(value: &str) -> Option<u64> {
        if !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    }

    let (unit, range) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (start, rest) = range.split_once('-')?;
    let (end, size) = rest.split_once('/')?;
    Some((decimal(start)?, decimal(end)?, decimal(size)?))
}

impl DownloadBody {
    /// Return the complete borrowed chunk for writing only if it fits.
    /// An overrun permanently invalidates this response. Abort on any read or write error.
    pub fn chunk<'a>(&mut self, bytes: &'a [u8]) -> Result<&'a [u8]> {
        self.remaining = self
            .remaining
            .and_then(|n| n.checked_sub(bytes.len() as u64));
        self.remaining.map(|_| bytes).ok_or_else(Error::contract)
    }

    /// Call once at clean EOF, even if the expected byte count was already reached.
    /// Success confirms framing only. Check version and checksum separately before publication.
    pub fn finish(self) -> Result<()> {
        if self.remaining != Some(0) {
            return Err(Error::contract());
        }
        Ok(())
    }
}
