//! One versioned message per direction. The transport owns peer checks and deadlines.

#[cfg(any(unix, feature = "fixture-pipe"))]
use crate::{Command, Reply};
use serde::{
    Serialize,
    de::{DeserializeOwned, IgnoredAny},
};
use std::io::{self, Read, Write};

pub const VERSION: u16 = 19;
pub const MAX_FRAME: usize = 2 * 1024 * 1024;

#[derive(Debug)]
struct OtherVersion(u16);

impl std::fmt::Display for OtherVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The app and the Sync service have different versions. Restart the service.")
    }
}

impl std::error::Error for OtherVersion {}

/// Whether the other side has a later version than this program.
pub fn newer(error: &io::Error) -> bool {
    let other = error.get_ref().and_then(|error| error.downcast_ref());
    other.is_some_and(|OtherVersion(version)| *version > VERSION)
}

pub fn send(mut stream: impl Write, message: impl Serialize) -> io::Result<()> {
    let mut frame = serde_json::to_vec(&(VERSION, message))?;
    frame.push(b'\n');
    if frame.len() > MAX_FRAME {
        return Err(oversize());
    }
    stream.write_all(&frame)
}

fn oversize() -> io::Error {
    io::Error::other("Service message exceeds the size limit.")
}

pub fn receive<T: DeserializeOwned>(mut stream: impl Read) -> io::Result<T> {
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
    let (version, _): (u16, IgnoredAny) = serde_json::from_slice(&bytes)?;
    if version != VERSION {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            OtherVersion(version),
        ));
    }
    let (_, message): (u16, T) = serde_json::from_slice(&bytes)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Reply, Snapshot};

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
