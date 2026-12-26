//! tokio, for a combd cell. What needs no machine under it is the real one.
//! Tasks and time are combd's own, and a cell has no sockets. Anywhere else
//! it's all of the real tokio. (See ../../README.md.)

#[cfg(not(target_family = "wasm"))]
pub use real::*;

#[cfg(target_family = "wasm")]
pub use real::{io, join, pin, select, sync, task_local, try_join};
#[cfg(target_family = "wasm")]
pub use task::spawn;

#[cfg(target_family = "wasm")]
pub mod net;
#[cfg(target_family = "wasm")]
pub mod task;
#[cfg(target_family = "wasm")]
pub mod time;

#[cfg(target_family = "wasm")]
pub mod runtime;

/// For an app's `main`, if it's built for a cell. Nothing runs it there.
#[cfg(target_family = "wasm")]
pub mod signal {
    /// It never comes: a cell isn't told when its node stops.
    pub async fn ctrl_c() -> std::io::Result<()> {
        std::future::pending().await
    }

    /// Nor any other.
    pub mod unix {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct SignalKind(i32);

        impl SignalKind {
            pub const fn from_raw(n: i32) -> Self {
                SignalKind(n)
            }
            pub const fn as_raw_value(&self) -> i32 {
                self.0
            }
            // Linux's numbers.
            pub const fn hangup() -> Self {
                SignalKind(1)
            }
            pub const fn interrupt() -> Self {
                SignalKind(2)
            }
            pub const fn quit() -> Self {
                SignalKind(3)
            }
            pub const fn user_defined1() -> Self {
                SignalKind(10)
            }
            pub const fn user_defined2() -> Self {
                SignalKind(12)
            }
            pub const fn terminate() -> Self {
                SignalKind(15)
            }
        }

        #[derive(Debug)]
        pub struct Signal(());

        pub fn signal(_: SignalKind) -> std::io::Result<Signal> {
            Ok(Signal(()))
        }

        impl Signal {
            pub async fn recv(&mut self) -> Option<()> {
                std::future::pending().await
            }
        }
    }
}
