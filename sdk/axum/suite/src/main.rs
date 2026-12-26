//! `serve <port>`: the suite's router, under `axum::serve`.
//! `ask <port>`: what a server on that port says to everything.

mod client;

use std::net::SocketAddr;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let (what, port) = (args.next().unwrap(), args.next().unwrap().parse::<u16>().unwrap());
    let at = SocketAddr::from(([127, 0, 0, 1], port));
    match what.as_str() {
        "serve" => {
            let listener = tokio::net::TcpListener::bind(at).await.unwrap();
            println!("listening on {at}");
            axum::serve(listener, axum_suite::app().await.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap();
        }
        "ask" => tokio::task::block_in_place(|| client::all(at)),
        _ => panic!("serve or ask"),
    }
}
