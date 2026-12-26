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
}
