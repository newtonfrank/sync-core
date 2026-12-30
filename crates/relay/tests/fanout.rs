use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(relay::serve(listener));
    url
}

async fn join(url: &str, doc: &str) -> Client {
    connect_async(format!("{url}/doc/{doc}")).await.unwrap().0
}

/// The next binary frame, or `None` if nothing comes.
async fn next(client: &mut Client) -> Option<Vec<u8>> {
    loop {
        match timeout(Duration::from_millis(300), client.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => return Some(bytes),
            Ok(Some(Ok(_))) => {}
            _ => return None,
        }
    }
}

#[tokio::test]
async fn frames_reach_everyone_else_on_the_same_document() {
    let url = start().await;
    let (mut a, mut b, mut c) =
        (join(&url, "x").await, join(&url, "x").await, join(&url, "x").await);
    let mut elsewhere = join(&url, "y").await;

    // Not a valid message: the relay has no opinion about that.
    let frame = vec![0xFF, 0x00, 0x13];
    a.send(Message::Binary(frame.clone())).await.unwrap();
    assert_eq!(next(&mut b).await, Some(frame.clone()));
    assert_eq!(next(&mut c).await, Some(frame));
    assert_eq!(next(&mut a).await, None, "no echo");
    assert_eq!(next(&mut elsewhere).await, None, "documents are separate");
}

#[tokio::test]
async fn one_client_leaving_does_not_disturb_the_rest() {
    let url = start().await;
    let (mut a, b, mut c) = (join(&url, "x").await, join(&url, "x").await, join(&url, "x").await);
    drop(b);
    a.send(Message::Binary(vec![1])).await.unwrap();
    assert_eq!(next(&mut c).await, Some(vec![1]));

    drop((a, c));
    let (mut a, mut b) = (join(&url, "x").await, join(&url, "x").await);
    b.send(Message::Binary(vec![2])).await.unwrap();
    assert_eq!(next(&mut a).await, Some(vec![2]));
}

#[tokio::test]
async fn other_paths_are_refused() {
    let url = start().await;
    for path in ["/", "/doc/", "/docs/x"] {
        assert!(connect_async(format!("{url}{path}")).await.is_err(), "{path}");
    }
}
