//! The messages about changes, as put.io sends them over a WebSocket.

use crate::cloud::{State, lock};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use http_body_util::channel::Channel;
use hyper::body::{Bytes, Incoming};
use hyper::{Request, Response, StatusCode, Version};
use hyper_util::rt::TokioIo;
use sha1::{Digest, Sha1};
use std::io;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};

pub const SOCKET: &str = "socket.put.io";

/// What happens on an open connection.
#[derive(Clone, Debug)]
pub enum Frame {
    Text(String),
    Binary(Vec<u8>),
    /// Acknowledge when the client has read all earlier frames.
    Barrier(std::sync::mpsc::Sender<()>),
    /// Bytes that do not have to be a frame.
    Raw(Vec<u8>),
    Close(u16),
    /// End the connection without a word.
    Drop,
    /// Keep the connection open, and never read or write again.
    Silence,
}

struct Listening(Arc<Mutex<State>>);

impl Listening {
    fn new(state: &Arc<Mutex<State>>) -> Self {
        let mut held = lock(state);
        held.listeners += 1;
        held.opened += 1;
        Self(state.clone())
    }
}

impl Drop for Listening {
    fn drop(&mut self) {
        lock(&self.0).listeners -= 1;
    }
}

/// The token may only come in the first message.
pub(crate) fn accept(
    state: Arc<Mutex<State>>,
    mut request: Request<Incoming>,
) -> io::Result<Response<Channel<Bytes, io::Error>>> {
    let header = |name: &str| request.headers().get(name)?.to_str().ok();
    let asks = request.uri() == "/socket/sockjs/websocket"
        && request.version() == Version::HTTP_11
        && header("Upgrade") == Some("websocket")
        && header("Connection") == Some("Upgrade")
        && header("Sec-WebSocket-Version") == Some("13")
        && header("Authorization").is_none();
    let key = header("Sec-WebSocket-Key").filter(|_| asks);
    let body = Channel::new(1).1;
    let Some(key) = key else {
        let line = format!("{} https://{SOCKET}{}", request.method(), request.uri());
        lock(&state).unexpected.push(line);
        let refused = Response::builder().status(StatusCode::BAD_REQUEST);
        return refused.body(body).map_err(io::Error::other);
    };
    let accept = Sha1::digest(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11"));
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        if let Ok(stream) = upgrade.await {
            let stream = TokioIo::new(stream);
            let socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
            let _ = serve(&state, socket).await;
        }
    });
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Accept", STANDARD.encode(accept))
        .body(body)
        .map_err(io::Error::other)
}

async fn serve<S>(state: &Arc<Mutex<State>>, mut socket: WebSocketStream<S>) -> Option<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let close = |code: u16| {
        Message::Close(Some(CloseFrame {
            code: code.into(),
            reason: "".into(),
        }))
    };
    let first = socket.next().await?.ok()?;
    let (known, mut frames) = {
        let state = lock(state);
        (
            first.to_text().ok() == Some(state.token.as_str()),
            state.frames.subscribe(),
        )
    };
    if !known {
        return socket.send(close(4001)).await.ok();
    }
    let listening = Listening::new(state);
    loop {
        let frame = tokio::select! {
            frame = frames.recv() => Ok(frame),
            read = socket.next() => Err(read),
        };
        let frame = match frame {
            Ok(frame) => frame.ok()?,
            Err(read) => {
                read?.ok()?;
                continue;
            }
        };
        match frame {
            Frame::Barrier(done) => {
                socket.send(Message::Ping(Bytes::new())).await.ok()?;
                loop {
                    if matches!(socket.next().await?.ok()?, Message::Pong(_)) {
                        let _ = done.send(());
                        break;
                    }
                }
            }
            Frame::Text(text) => socket.send(Message::text(text)).await.ok()?,
            Frame::Binary(bytes) => socket.send(Message::binary(bytes)).await.ok()?,
            Frame::Raw(bytes) => {
                socket.get_mut().write_all(&bytes).await.ok()?;
                socket.get_mut().flush().await.ok()?;
            }
            Frame::Close(code) => return socket.send(close(code)).await.ok(),
            Frame::Drop => return None,
            Frame::Silence => {
                drop(listening);
                return std::future::pending().await;
            }
        }
    }
}
