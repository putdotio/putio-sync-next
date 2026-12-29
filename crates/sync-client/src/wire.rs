//! One versioned request and reply, with optional listing counts before an Add reply. The transport owns peer checks and deadlines.

#[cfg(any(unix, feature = "fixture-pipe"))]
use crate::{Command, Reply};
use serde::{
    Serialize,
    de::{DeserializeOwned, IgnoredAny},
};
use std::io::{self, Read, Write};

// From v25, End terminates the service even when saving Stop fails. A v24
// service could keep transferring after an error, including under a database lock.
pub const VERSION: u16 = 25;
pub const MAX_FRAME: usize = 2 * 1024 * 1024;

#[derive(Debug)]
struct OtherVersion(u16);

impl std::fmt::Display for OtherVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The app and the Sync service have different versions. Restart the service.")
    }
}

impl std::error::Error for OtherVersion {}

/// The version that the other side reported in a version mismatch.
pub fn other_version(error: &io::Error) -> Option<u16> {
    let other = error.get_ref().and_then(|error| error.downcast_ref());
    other.map(|OtherVersion(version)| *version)
}

/// Whether the other side has a later version than this program.
pub fn newer(error: &io::Error) -> bool {
    other_version(error).is_some_and(|version| version > VERSION)
}

pub fn send(stream: impl Write, message: impl Serialize) -> io::Result<()> {
    send_from(stream, VERSION, message)
}

/// Send a frame for an older protocol when a v24 service cannot decode a current request.
pub fn send_from(mut stream: impl Write, version: u16, message: impl Serialize) -> io::Result<()> {
    let mut frame = serde_json::to_vec(&(version, message))?;
    frame.push(b'\n');
    if frame.len() > MAX_FRAME {
        return Err(oversize());
    }
    stream.write_all(&frame)
}

fn oversize() -> io::Error {
    io::Error::other("Service message exceeds the size limit.")
}

pub fn receive<T: DeserializeOwned>(stream: impl Read) -> io::Result<T> {
    receive_from(stream, VERSION)
}

/// Read a frame of an exact protocol version.
pub fn receive_from<T: DeserializeOwned>(mut stream: impl Read, version: u16) -> io::Result<T> {
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let remaining = MAX_FRAME - bytes.len();
        if remaining == 0 {
            return Err(oversize());
        }
        let limit = remaining.min(buf.len());
        let n = stream.read(&mut buf[..limit])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Incomplete service message.",
            ));
        }
        if let Some(end) = buf[..n].iter().position(|&b| b == b'\n') {
            bytes.extend_from_slice(&buf[..=end]);
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    decode(&bytes, version)
}

fn decode<T: DeserializeOwned>(bytes: &[u8], wanted: u16) -> io::Result<T> {
    let (version, _): (u16, IgnoredAny) = serde_json::from_slice(bytes)?;
    if version != wanted {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            OtherVersion(version),
        ));
    }
    let (_, message): (u16, T) = serde_json::from_slice(bytes)?;
    Ok(message)
}

#[cfg(any(unix, feature = "fixture-pipe"))]
/// Decode a command. Return the reply for a client with another version as the inner error.
pub(crate) fn command(stream: impl Read) -> io::Result<Result<Command, Reply>> {
    match receive(stream) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(Err(Err(error.to_string()))),
        result => result.map(Ok),
    }
}

#[cfg(unix)]
#[derive(serde::Deserialize, Serialize)]
pub(crate) enum Frame {
    Listing(usize),
    Ok(Box<crate::Snapshot>),
    Err(String),
}

#[cfg(unix)]
pub(crate) fn addition(stream: impl Read, mut show: impl FnMut(usize)) -> io::Result<Reply> {
    use std::io::{BufRead, BufReader};
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    let mut last = None;
    loop {
        bytes.clear();
        reader
            .by_ref()
            .take(MAX_FRAME as u64)
            .read_until(b'\n', &mut bytes)?;
        if !bytes.ends_with(b"\n") {
            if bytes.len() == MAX_FRAME {
                return Err(oversize());
            }
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        match decode(&bytes, VERSION)? {
            Frame::Ok(snapshot) => return Ok(Ok(*snapshot)),
            Frame::Err(reason) => return Ok(Err(reason)),
            Frame::Listing(count) => {
                if count > 100_000 || last.is_some_and(|old| count <= old) {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                last = Some(count);
                show(count);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Reply, Snapshot};

    #[cfg(unix)]
    #[test]
    fn listing_counts_share_a_read_with_beats_and_the_reply() -> io::Result<()> {
        let mut bytes = vec![b' '];
        for count in [0, 17, 300] {
            send(&mut bytes, Frame::Listing(count))?;
            bytes.push(b' ');
        }
        send(&mut bytes, Reply::Err("stop".into()))?;
        let mut counts = Vec::new();
        let reply = addition(bytes.as_slice(), |n| counts.push(n))?;
        assert_eq!(reply.unwrap_err(), "stop");
        assert_eq!(counts, [0, 17, 300]);
        for bad in ["17", "16", "-1", "100001", "null", "17,1", "1.5"] {
            let mut bytes = Vec::new();
            send(&mut bytes, Frame::Listing(17))?;
            writeln!(bytes, "[{VERSION},{{\"Listing\":{bad}}}]")?;
            send(&mut bytes, Reply::Err("end".into()))?;
            assert!(addition(bytes.as_slice(), |_| {}).is_err(), "{bad}");
        }
        let older = b"[20,{\"Err\":\"old service\"}]\n";
        let error = addition(older.as_slice(), |_| panic!("older frame")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(addition(&vec![b' '; MAX_FRAME][..], |_| {}).is_err());
        Ok(())
    }

    #[test]
    fn native_pipes_carry_large_commands_and_replies() -> io::Result<()> {
        let (requests, writer) = io::pipe()?;
        let (responses, reply) = io::pipe()?;
        let worker = std::thread::spawn(move || -> io::Result<()> {
            let Command::Preview {
                account,
                revision,
                config,
            } = receive(requests)?
            else {
                panic!("expected preview");
            };
            assert_eq!(config, "文".repeat(8192));
            send(
                reply,
                Reply::Ok(Snapshot {
                    cursor: 7,
                    stopped: false,
                    operation: None,
                    account: Some(account),
                    user: None,
                    link: None,
                    revision,
                    download_limit_kib: 100,
                    warning: None,
                    notice: None,
                    problems: 0,
                    folders: None,
                    answer: None,
                }),
            )
        });
        send(
            writer,
            Command::Preview {
                account: 42,
                revision: 9,
                config: "文".repeat(8192),
            },
        )?;
        let result = receive::<Reply>(responses)?.map_err(io::Error::other)?;
        worker.join().unwrap()?;
        assert_eq!(
            (result.account, result.revision, result.cursor),
            (Some(42), 9, 7)
        );
        Ok(())
    }

    #[test]
    fn framing_rejects_truncation_version_drift_and_excess_bytes() -> io::Result<()> {
        let mut encoded = Vec::new();
        send(&mut encoded, Command::Snapshot)?;
        let frame = |version: u16, rest: &str| format!("[{version},{rest}").into_bytes();
        assert_eq!(encoded, frame(VERSION, "\"Snapshot\"]\n"));
        for (input, other_version) in [
            (frame(VERSION - 1, "\"Snapshot\"]\n"), true),
            (frame(VERSION + 1, "\"Snapshot\"]\n"), true),
            (frame(VERSION + 1, "{\"Later\":1}]\n"), true),
            (frame(VERSION, "{\"Later\":1}]\n"), false),
            (frame(VERSION, "\"Snapshot\"]"), false),
        ] {
            let (reader, mut writer) = io::pipe()?;
            writer.write_all(&input)?;
            drop(writer);
            let error = receive::<Command>(reader).unwrap_err();
            assert_eq!(error.kind() == io::ErrorKind::Unsupported, other_version);
        }
        let mut padded = vec![b' '; MAX_FRAME - encoded.len()];
        padded.extend(encoded);
        assert!(matches!(receive(&padded[..])?, Command::Snapshot));
        padded.insert(0, b' ');
        assert!(
            receive::<Command>(&padded[..])
                .unwrap_err()
                .to_string()
                .contains("size limit")
        );
        Ok(())
    }
}
