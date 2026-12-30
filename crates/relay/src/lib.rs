//! relay: passes frames between the peers of a document, and nothing else.
//!
//! A client connects to `/doc/<name>`; every binary frame it sends goes to
//! every other client connected to the same name. Frames are not decoded,
//! stored, ordered or acknowledged, and this crate does not depend on
//! `merge-core`. So the relay cannot corrupt a document, only fail to
//! deliver, which the peers already have to cope with. For the same reason a
//! client that falls behind simply loses frames.
//!
//! There is no authentication. Any program that can reach the port can read
//! and edit any document whose name it knows. Web pages can only if they are
//! served from this machine or from an origin given to [`serve`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error, Message};

/// Frames queued per document for its slowest client.
const QUEUE: usize = 1024;
const MAX_FRAME: usize = 16 << 20;
const MAX_NAME: usize = 200;
/// How often an idle connection is pinged, so that proxies keep it open and
/// dead ones are noticed.
const PING: Duration = Duration::from_secs(20);

type Frame = (u64, Message);
type Rooms = Arc<Mutex<HashMap<String, broadcast::Sender<Frame>>>>;

/// Accepts connections until the task is dropped: from programs, from pages
/// served by this machine, and from pages of the given origins, each written
/// as browsers do (`https://notes.example`).
pub async fn serve(listener: TcpListener, origins: Vec<String>) {
    let origins: Arc<[String]> = origins.into();
    let rooms = Rooms::default();
    let mut next_client = 0;
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                next_client += 1;
                tokio::spawn(client(stream, next_client, rooms.clone(), origins.clone()));
            }
            Err(e) => {
                // Typically out of file descriptors; give it time to pass.
                eprintln!("relay: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn client(stream: TcpStream, id: u64, rooms: Rooms, origins: Arc<[String]>) {
    let _ = stream.set_nodelay(true);
    // Joining happens during the handshake, so that a client that sees its
    // connection open already gets what the others send.
    let mut joined = None;
    #[allow(clippy::result_large_err)] // the signature is the library's
    let route = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        if !request.headers().get_all("origin").iter().all(|o| may_connect(o.as_bytes(), &origins)) {
            let mut refusal = ErrorResponse::new(Some("origin not allowed\n".into()));
            *refusal.status_mut() = StatusCode::FORBIDDEN;
            return Err(refusal);
        }
        match request.uri().path().strip_prefix("/doc/") {
            Some(name) if !name.is_empty() && name.len() <= MAX_NAME => {
                let mut rooms = rooms.lock().unwrap();
                let peers =
                    rooms.entry(name.to_owned()).or_insert_with(|| broadcast::channel(QUEUE).0);
                // Subscribed under the lock, or a client leaving at this
                // moment could find the room empty and remove it.
                joined = Some((name.to_owned(), peers.clone(), peers.subscribe()));
                Ok(response)
            }
            _ => {
                let mut refusal = ErrorResponse::new(Some("connect to /doc/<name>\n".into()));
                *refusal.status_mut() = StatusCode::NOT_FOUND;
                Err(refusal)
            }
        }
    };
    let config = WebSocketConfig {
        max_message_size: Some(MAX_FRAME),
        max_frame_size: Some(MAX_FRAME),
        ..WebSocketConfig::default()
    };
    let accepted =
        tokio_tungstenite::accept_hdr_async_with_config(stream, route, Some(config)).await;
    let Some((room, peers, inbox)) = joined else { return };
    if let Ok(socket) = accepted {
        let _ = relay(socket, id, &peers, inbox).await;
    } else {
        drop(inbox);
    }

    // The receiver is gone by now; the last one out removes the room.
    let mut rooms = rooms.lock().unwrap();
    if peers.receiver_count() == 0 {
        rooms.remove(&room);
    }
}

/// Whether a page of this origin may connect. Without this check any website
/// could, from the browser of anyone who can reach the relay, even one that
/// listens on their own machine only. Comparing with the `Host` header would
/// not do: a website can point its own name at 127.0.0.1.
fn may_connect(origin: &[u8], allowed: &[String]) -> bool {
    let Ok(origin) = std::str::from_utf8(origin) else { return false };
    if allowed.iter().any(|a| a == origin) {
        return true;
    }
    let Some(host) = origin.strip_prefix("http://").or(origin.strip_prefix("https://")) else {
        return false;
    };
    ["localhost", "127.0.0.1", "[::1]"].iter().any(|local| {
        host.strip_prefix(local).is_some_and(|port| {
            port.is_empty() || port.strip_prefix(':').is_some_and(|p| p.parse::<u16>().is_ok())
        })
    })
}

async fn relay(
    socket: tokio_tungstenite::WebSocketStream<TcpStream>,
    id: u64,
    peers: &broadcast::Sender<Frame>,
    mut inbox: broadcast::Receiver<Frame>,
) -> Result<(), Error> {
    let (mut to_client, mut from_client) = socket.split();
    let mut ping = tokio::time::interval(PING);
    let mut heard_from = true;
    loop {
        tokio::select! {
            frame = from_client.next() => match frame.transpose()? {
                None | Some(Message::Close(_)) => return Ok(()),
                Some(frame @ Message::Binary(_)) => {
                    heard_from = true;
                    let _ = peers.send((id, frame));
                }
                Some(_) => heard_from = true,
            },
            frame = inbox.recv() => match frame {
                Ok((from, _)) if from == id => {}
                Ok((_, frame)) => to_client.send(frame).await?,
                Err(RecvError::Lagged(_)) => {} // lost; peers will resend
                Err(RecvError::Closed) => return Ok(()),
            },
            _ = ping.tick() => {
                if !std::mem::take(&mut heard_from) {
                    return Ok(());
                }
                to_client.send(Message::Ping(Vec::new())).await?;
            }
        }
    }
}
