//! reqwest 0.12 for a combd cell. In one, it's the async API of the real
//! crate over combd's `fetch`, and the node makes the requests: so the
//! `fetch` list, the checks on addresses, private CAs, and the limits all
//! hold, and there's nothing here that could turn one off. Anywhere else it
//! is the real crate. (See README.md.)

#[cfg(not(target_family = "wasm"))]
pub use real::*;

#[cfg(target_family = "wasm")]
mod cell;
#[cfg(target_family = "wasm")]
pub use cell::*;
