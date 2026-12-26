//! redis 1.x for a combd cell. In one, it's the real crate, but for what
//! makes a connection: `Client`, and the connections it gives, which are on a
//! combd pool. Commands, pipelines, scripts, and every type are the real
//! ones. Anywhere else it's all of the real crate. (See README.md.)

#[cfg(not(target_family = "wasm"))]
pub use real::*;

// (What's named here goes before what a `*` brings.)
#[cfg(target_family = "wasm")]
pub use cell::*;
#[cfg(target_family = "wasm")]
mod pool;
#[cfg(target_family = "wasm")]
pub use pool::{AsyncConnectionConfig, Client};

#[cfg(target_family = "wasm")]
pub mod aio {
    #[cfg(feature = "connection-manager")]
    pub use crate::pool::ConnectionManager;
    pub use crate::pool::MultiplexedConnection;
    pub use cell::aio::*;
}

#[cfg(all(target_family = "wasm", any(feature = "cluster", feature = "cluster-async", feature = "sentinel")))]
compile_error!("a combd pool is one Redis server, not a cluster or its sentinels: leave out redis's `cluster`, `cluster-async`, and `sentinel` features");
