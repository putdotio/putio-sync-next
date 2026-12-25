mod identity;

use crate::{Command, Reply, Snapshot, wire};
use std::io;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer};
use tokio::time::timeout;
use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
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

#[must_use]
#[derive(Debug)]
pub enum Exchange {
    Acknowledged,
    Unacknowledged(io::Error),
}

impl Listener {
    pub fn bind(id: u128) -> io::Result<Self> {
        let user = identity::current()?;
        let pipe = identity::bind(&name(id), &user)?;
        Ok(Self { pipe, user })
    }

    pub async fn serve_once(mut self, dispatch: impl FnOnce(Command) -> Reply) -> io::Result<()> {
        self.connect().await?;
        self.exchange(dispatch).await
    }

    pub async fn serve_next(
        &mut self,
        dispatch: impl FnOnce(Command) -> Reply,
    ) -> io::Result<Exchange> {
        self.connect().await?;
        let outcome = match self.exchange(dispatch).await {
            Ok(()) => Exchange::Acknowledged,
            Err(error) => Exchange::Unacknowledged(error),
        };
        self.pipe.disconnect()?;
        Ok(outcome)
    }

    async fn connect(&self) -> io::Result<()> {
        timeout(Duration::from_secs(10), self.pipe.connect()).await?
    }

    async fn exchange(&mut self, dispatch: impl FnOnce(Command) -> Reply) -> io::Result<()> {
        let bytes = timeout(Duration::from_secs(1), read(&mut self.pipe)).await??;
        identity::client(&self.pipe, &self.user)?;
        let result = wire::command(bytes.as_slice())?.map_or_else(|reply| reply, dispatch);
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
    let (mut pipe, reply) = request(id, command).await?;
    timeout(Duration::from_secs(3), pipe.write_u8(b'\n')).await??;
    reply.map_err(io::Error::other)
}

pub async fn disconnect_before_ack(id: u128, command: Command) -> io::Result<Snapshot> {
    let (_, reply) = request(id, command).await?;
    reply.map_err(io::Error::other)
}

async fn request(id: u128, command: Command) -> io::Result<(NamedPipeClient, Reply)> {
    let mut options = ClientOptions::new();
    options.security_qos_flags(SECURITY_IDENTIFICATION);
    let address = name(id);
    let mut pipe = timeout(Duration::from_secs(1), async {
        loop {
            match options.open(&address) {
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => return result,
            }
        }
    })
    .await??;
    identity::owner(&pipe, &identity::current()?)?;
    timeout(Duration::from_secs(3), send(&mut pipe, command)).await??;
    let bytes = timeout(Duration::from_secs(60), read(&mut pipe)).await??;
    let reply = wire::receive::<Reply>(bytes.as_slice())?;
    Ok((pipe, reply))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_request_expires_without_stopping_the_listener() -> io::Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let id = (u128::from(std::process::id()) << 64) + 3;
                let mut listener = Listener::bind(id)?;
                let mut partial = ClientOptions::new()
                    .security_qos_flags(SECURITY_IDENTIFICATION)
                    .open(name(id))?;
                partial.write_all(format!("[{},", wire::VERSION).as_bytes()).await?;
                let outcome = listener
                    .serve_next(|_| panic!("partial request dispatched"))
                    .await?;
                assert!(
                    matches!(outcome, Exchange::Unacknowledged(ref e) if e.kind() == io::ErrorKind::TimedOut),
                    "{outcome:?}"
                );
                drop(partial);
                let server = tokio::spawn(listener.serve_once(|command| {
                    assert!(matches!(command, Command::Snapshot));
                    Err("still serving".into())
                }));
                assert_eq!(
                    call(id, Command::Snapshot).await.unwrap_err().to_string(),
                    "still serving"
                );
                server.await??;
                Ok(())
            })
    }

    #[test]
    fn listener_serves_a_verified_client_after_rejecting_a_peer() -> io::Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let id = (u128::from(std::process::id()) << 64) + 4;
                let mut listener = Listener::bind(id)?;
                let mut rejected = ClientOptions::new()
                    .security_qos_flags(SECURITY_IDENTIFICATION)
                    .open(name(id))?;
                let user = std::mem::replace(&mut listener.user, "S-1-0-0".into());
                timeout(Duration::from_secs(3), send(&mut rejected, Command::Stop)).await??;
                let outcome = listener
                    .serve_next(|_| panic!("rejected Stop dispatched"))
                    .await?;
                assert!(
                    matches!(outcome, Exchange::Unacknowledged(ref e) if e.kind() == io::ErrorKind::PermissionDenied),
                    "{outcome:?}"
                );
                drop(rejected);
                listener.user = user;
                let server = tokio::spawn(async move {
                    listener
                        .serve_next(|command| {
                            assert!(matches!(command, Command::Snapshot));
                            Err("verified after rejection".into())
                        })
                        .await
                });
                let reply = timeout(Duration::from_secs(5), call(id, Command::Snapshot)).await?;
                assert_eq!(reply.unwrap_err().to_string(), "verified after rejection");
                assert!(matches!(server.await??, Exchange::Acknowledged));
                Ok(())
            })
    }

    #[test]
    fn busy_pipe_waits_for_the_next_connection_before_sending() -> io::Result<()> {
        use std::task::{Context, Waker};
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let id = (u128::from(std::process::id()) << 64) + 2;
                let mut listener = Listener::bind(id)?;
                let mut first = ClientOptions::new()
                    .security_qos_flags(SECURITY_IDENTIFICATION)
                    .open(name(id))?;
                let mut next = std::pin::pin!(call(id, Command::Snapshot));
                assert!(
                    next.as_mut()
                        .poll(&mut Context::from_waker(Waker::noop()))
                        .is_pending()
                );
                let server = tokio::spawn(async move {
                    assert!(matches!(
                        listener.serve_next(|_| Err("first".into())).await?,
                        Exchange::Acknowledged
                    ));
                    listener.serve_once(|_| Err("second".into())).await
                });
                send(&mut first, Command::Snapshot).await?;
                let bytes = timeout(Duration::from_secs(3), read(&mut first)).await??;
                assert_eq!(wire::receive::<Reply>(&bytes[..])?.unwrap_err(), "first");
                first.write_u8(b'\n').await?;
                assert_eq!(next.await.unwrap_err().to_string(), "second");
                server.await??;
                Ok(())
            })
    }

    #[test]
    fn partial_request_and_missing_acknowledgment_expire() -> io::Result<()> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                for complete_request in [false, true] {
                    let id = (u128::from(std::process::id()) << 64) + u128::from(complete_request);
                    let listener = Listener::bind(id)?;
                    let mut client = ClientOptions::new()
                        .security_qos_flags(SECURITY_IDENTIFICATION)
                        .open(name(id))?;
                    let server = tokio::spawn(listener.serve_once(move |command| {
                        assert!(complete_request && matches!(command, Command::Snapshot));
                        Err("response".into())
                    }));
                    if complete_request {
                        send(&mut client, Command::Snapshot).await?;
                        let bytes = timeout(Duration::from_secs(4), read(&mut client)).await??;
                        assert_eq!(wire::receive::<Reply>(&bytes[..])?.unwrap_err(), "response");
                    } else {
                        client
                            .write_all(format!("[{},", wire::VERSION).as_bytes())
                            .await?;
                    }
                    let result = timeout(Duration::from_secs(5), server).await??;
                    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
                    drop(client);
                }
                Ok(())
            })
    }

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
