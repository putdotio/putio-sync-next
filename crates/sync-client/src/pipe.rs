mod identity;

use crate::{Command, Reply, Snapshot, wire};
use std::io;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer};
use tokio::time::timeout;
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

fn name(id: u128) -> String {
    format!(r"\\.\pipe\putio-sync-fixture-{id:032x}")
}

async fn read(pipe: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    while bytes.len() < wire::MAX_FRAME {
        let limit = chunk.len().min(wire::MAX_FRAME - bytes.len());
        let count = pipe.read(&mut chunk[..limit]).await?;
        if count == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        bytes.extend_from_slice(&chunk[..count]);
        if chunk[..count].contains(&b'\n') {
            return Ok(bytes);
        }
    }
    Err(io::ErrorKind::InvalidData.into())
}

async fn send(
    pipe: &mut (impl AsyncWrite + Unpin),
    message: impl serde::Serialize,
) -> io::Result<()> {
    let mut bytes = Vec::new();
    wire::send(&mut bytes, message)?;
    pipe.write_all(&bytes).await
}

pub struct Listener {
    pipe: NamedPipeServer,
    user: String,
}

impl Listener {
    pub fn bind(id: u128) -> io::Result<Self> {
        let user = identity::current()?;
        let pipe = identity::bind(&name(id), &user)?;
        Ok(Self { pipe, user })
    }

    pub async fn serve_once(mut self, dispatch: impl FnOnce(Command) -> Reply) -> io::Result<()> {
        timeout(Duration::from_secs(10), self.pipe.connect()).await??;
        let bytes = timeout(Duration::from_secs(1), read(&mut self.pipe)).await??;
        identity::client(&self.pipe, &self.user)?;
        let result = dispatch(wire::receive(bytes.as_slice())?);
        timeout(Duration::from_secs(3), async {
            send(&mut self.pipe, result).await?;
            if self.pipe.read_u8().await? != b'\n' {
                return Err(io::ErrorKind::InvalidData.into());
            }
            Ok(())
        })
        .await?
    }
}

pub async fn call(id: u128, command: Command) -> io::Result<Snapshot> {
    let mut pipe = ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(name(id))?;
    identity::owner(&pipe, &identity::current()?)?;
    timeout(Duration::from_secs(3), send(&mut pipe, command)).await??;
    let bytes = timeout(Duration::from_secs(60), read(&mut pipe)).await??;
    let reply = wire::receive::<Reply>(bytes.as_slice())?;
    timeout(Duration::from_secs(3), pipe.write_u8(b'\n')).await??;
    reply.map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_pipe_verifies_each_peer_and_refuses_a_second_owner() -> io::Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let id = u128::from(std::process::id());
                let listener = Listener::bind(id)?;
                assert!(Listener::bind(id).is_err());
                let server = tokio::spawn(listener.serve_once(|command| {
                    assert!(matches!(command, Command::Snapshot));
                    Err("verified reply".into())
                }));
                let error = call(id, Command::Snapshot).await.unwrap_err();
                assert_eq!(error.to_string(), "verified reply");
                server.await??;
                let mut listener = Listener::bind(id + 1)?;
                let mut client = ClientOptions::new()
                    .security_qos_flags(SECURITY_IDENTIFICATION)
                    .open(name(id + 1))?;
                assert_eq!(
                    identity::owner(&client, "S-1-0-0").unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied
                );
                listener.user = "S-1-0-0".into();
                let server =
                    tokio::spawn(listener.serve_once(|_| panic!("wrong client dispatched")));
                send(&mut client, Command::Stop).await?;
                assert_eq!(
                    server.await?.unwrap_err().kind(),
                    io::ErrorKind::PermissionDenied
                );
                Ok(())
            })
    }
}
