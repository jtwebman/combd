//! What sqlx uses of `async-std`, on combd's own tasks and timers. (See
//! ../README.md.)
//!
//! Outside a cell it's only enough for sqlx's macros, which connect to a
//! database while your app compiles: there, everything blocks.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

pub mod future {
    use super::*;

    #[derive(Debug)]
    pub struct TimeoutError;

    pub async fn timeout<F: Future>(within: Duration, work: F) -> Result<F::Output, TimeoutError> {
        let (mut work, mut late) = (std::pin::pin!(work), std::pin::pin!(task::sleep(within)));
        // The work first: most is ready at once, and needs no timer.
        std::future::poll_fn(|cx| match work.as_mut().poll(cx) {
            Poll::Ready(v) => Poll::Ready(Ok(v)),
            Poll::Pending => late.as_mut().poll(cx).map(|()| Err(TimeoutError)),
        })
        .await
    }
}

pub mod net {
    use super::*;

    pub trait ToSocketAddrs {
        type Addr;
        fn to_socket_addrs(&self) -> impl Future<Output = std::io::Result<std::vec::IntoIter<Self::Addr>>> + Send;
    }

    impl ToSocketAddrs for (&str, u16) {
        /// In a cell, a host is a pool's name, and needs no looking up.
        #[cfg(target_family = "wasm")]
        type Addr = String;
        #[cfg(target_family = "wasm")]
        fn to_socket_addrs(&self) -> impl Future<Output = std::io::Result<std::vec::IntoIter<String>>> + Send {
            std::future::ready(Ok(vec![self.0.to_string()].into_iter()))
        }

        #[cfg(not(target_family = "wasm"))]
        type Addr = std::net::SocketAddr;
        #[cfg(not(target_family = "wasm"))]
        fn to_socket_addrs(&self) -> impl Future<Output = std::io::Result<std::vec::IntoIter<std::net::SocketAddr>>> + Send {
            std::future::ready(std::net::ToSocketAddrs::to_socket_addrs(self))
        }
    }
}

pub mod task {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::task::Waker;

    /// What a task gave, once it has, and who waits for it.
    type Slot<T> = Arc<Mutex<(Option<T>, Option<Waker>)>>;

    pub struct JoinHandle<T>(Slot<T>);

    impl<T> Future for JoinHandle<T> {
        type Output = T;
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
            let mut slot = self.0.lock().unwrap();
            slot.1 = Some(cx.waker().clone());
            slot.0.take().map_or(Poll::Pending, Poll::Ready)
        }
    }

    pub fn spawn_blocking<R>(work: impl FnOnce() -> R) -> JoinHandle<R> {
        JoinHandle(Arc::new(Mutex::new((Some(work()), None))))
    }

    /// The task is the current request's, and ends with it.
    #[cfg(target_family = "wasm")]
    pub fn spawn<F: Future<Output = T> + 'static, T: 'static>(work: F) -> JoinHandle<T> {
        let slot = Slot::<T>::default();
        let theirs = slot.clone();
        combd_sdk::task::spawn(async move {
            let v = work.await;
            let waker = {
                let mut slot = theirs.lock().unwrap();
                slot.0 = Some(v);
                slot.1.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        });
        JoinHandle(slot)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn spawn<F: Future<Output = T>, T>(_: F) -> JoinHandle<T> {
        panic!("this async-std is combd's, for sqlx in a cell: outside one, use sqlx's `runtime-tokio`")
    }

    pub async fn sleep(time: Duration) {
        // A request lasts about a minute, and its tasks no longer. So a
        // longer sleep never ends, and the host, asked for a timer, would
        // only keep the request for it. (sqlx's pool sleeps for ten minutes
        // between looks at its idle connections.)
        #[cfg(target_family = "wasm")]
        match time.as_secs() {
            0..60 => combd_sdk::task::sleep(time.as_micros().div_ceil(1000) as u64).await,
            _ => std::future::pending().await,
        }
        // Everything outside a cell blocks, so nothing ever waits for this.
        #[cfg(not(target_family = "wasm"))]
        {
            let _ = time;
            std::future::pending().await
        }
    }

    /// Everyone else first, and the host too: a loop on this waits for what
    /// only the host brings.
    #[cfg(target_family = "wasm")]
    pub async fn yield_now() {
        combd_sdk::task::sleep(0).await
    }

    #[cfg(not(target_family = "wasm"))]
    pub async fn yield_now() {
        let mut once = false;
        std::future::poll_fn(|cx| {
            if std::mem::replace(&mut once, true) {
                return Poll::Ready(());
            }
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await
    }

    /// (sqlx's macros. The sockets under it block, so it's ready when it's
    /// polled, or soon.)
    pub fn block_on<F: Future>(work: F) -> F::Output {
        let mut work = std::pin::pin!(work);
        loop {
            if let Poll::Ready(v) = work.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                return v;
            }
            std::thread::yield_now();
        }
    }
}
