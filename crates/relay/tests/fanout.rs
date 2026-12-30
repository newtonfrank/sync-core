use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn start() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    tokio::spawn(relay::serve(listener, Vec::new()));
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

/// Someone joins just as the last client leaves. Whoever comes next must end
/// up in the same room as they did.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joining_while_the_room_empties_does_not_split_it() {
    let url = start().await;
    for round in 0..400 {
        let doc = format!("room-{round}");
        let mut last = join(&url, &doc).await;
        let leave = tokio::spawn(async move { last.close(None).await });
        let mut b = join(&url, &doc).await;
        leave.await.unwrap().unwrap();
        let mut c = join(&url, &doc).await;
        c.send(Message::Binary(vec![7])).await.unwrap();
        assert_eq!(next(&mut b).await, Some(vec![7]), "round {round}");
    }
}

/// Browsers let any page connect to any server and only say, in `Origin`,
/// which page it was.
#[tokio::test]
async fn pages_from_elsewhere_are_refused() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/doc/x", listener.local_addr().unwrap());
    tokio::spawn(relay::serve(listener, vec!["https://notes.example".into()]));
    let connects = |origin: &'static str| {
        let mut request = url.as_str().into_client_request().unwrap();
        request.headers_mut().insert("origin", origin.parse().unwrap());
        async move { connect_async(request).await.is_ok() }
    };
    for origin in [
        "http://localhost:5173",
        "http://127.0.0.1",
        "http://[::1]:80",
        "https://notes.example",
    ] {
        assert!(connects(origin).await, "{origin}");
    }
    for origin in [
        "https://evil.example",
        "http://localhost.evil.example",
        "http://localhost:80.evil.example",
        "http://evil.example/localhost",
        "https://notes.example.evil.example",
        "https://notes.example:444",
        "null",
        "",
    ] {
        assert!(!connects(origin).await, "{origin}");
    }
}

#[tokio::test]
async fn other_paths_are_refused() {
    let url = start().await;
    for path in ["/", "/doc/", "/docs/x"] {
        assert!(connect_async(format!("{url}{path}")).await.is_err(), "{path}");
    }
}
