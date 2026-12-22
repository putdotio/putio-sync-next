//! One versioned message per direction. The transport owns peer checks and deadlines.

use serde::{Serialize, de::DeserializeOwned};
use std::io::{self, Read, Write};

pub const VERSION: u16 = 7;
pub(super) const MAX_FRAME: usize = 2 * 1024 * 1024;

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
            return Err(io::Error::other("Incomplete service message."));
        }
        if let Some(end) = buf[..n].iter().position(|&b| b == b'\n') {
            bytes.extend_from_slice(&buf[..=end]);
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    let (version, message): (u16, T) = serde_json::from_slice(&bytes)?;
    if version != VERSION {
        return Err(io::Error::other("Incompatible service version."));
    }
    Ok(message)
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
                    link: None,
                    revision,
                    download_limit_kib: 100,
                    warning: None,
                    folders: None,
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
        assert_eq!(encoded, b"[7,\"Snapshot\"]\n");
        for input in [b"[6,\"Snapshot\"]\n".as_slice(), b"[7,\"Snapshot\"]"] {
            let (reader, mut writer) = io::pipe()?;
            writer.write_all(input)?;
            drop(writer);
            assert!(receive::<Command>(reader).is_err());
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
