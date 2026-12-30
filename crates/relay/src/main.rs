//! `relay [ADDRESS]`: runs the relay, by default for this machine only.

use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let address = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:8787".into());
    let listener = TcpListener::bind(&address).await?;
    println!("relay listening on ws://{}/doc/<name>", listener.local_addr()?);
    tokio::select! {
        () = relay::serve(listener) => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(())
}
