//! What sqlx uses of `async-io`: its sockets. In a cell there are none, so
//! one is a small Postgres server right here (`server.rs`), which runs what
//! it's asked on a pool of combd's. (See ../README.md.)

#[cfg(target_family = "wasm")]
mod server;
#[cfg(any(target_family = "wasm", test))]
mod sql;
#[cfg(target_family = "wasm")]
pub use server::Async;

/// Real sockets, that block: for sqlx's macros, which connect to a database
/// while your app compiles.
#[cfg(not(target_family = "wasm"))]
mod native {
    use std::io;
    use std::task::{Context, Poll};

    pub struct Async<T>(T);

    impl Async<std::net::TcpStream> {
        pub async fn connect(to: std::net::SocketAddr) -> io::Result<Self> {
            std::net::TcpStream::connect(to).map(Async)
        }
    }

    #[cfg(unix)]
    impl Async<std::os::unix::net::UnixStream> {
        pub async fn connect(to: impl AsRef<std::path::Path>) -> io::Result<Self> {
            std::os::unix::net::UnixStream::connect(to).map(Async)
        }
    }

    impl<T> Async<T> {
        pub fn get_ref(&self) -> &T {
            &self.0
        }
        pub fn get_mut(&mut self) -> &mut T {
            &mut self.0
        }
        pub fn poll_readable(&self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        pub fn poll_writable(&self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}
#[cfg(not(target_family = "wasm"))]
pub use native::Async;
