//! `relay [ADDRESS [ORIGIN...]]`: runs the relay, by default for this machine
//! only. To serve a page hosted elsewhere, name its origin, for example
//! `relay 0.0.0.0:8787 https://notes.example`.

use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    let address = args.next().unwrap_or_else(|| "127.0.0.1:8787".into());
    let listener = TcpListener::bind(&address).await?;
    println!("relay listening on ws://{}/doc/<name>", listener.local_addr()?);
    tokio::select! {
        () = relay::serve(listener, args.collect()) => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(())
}
