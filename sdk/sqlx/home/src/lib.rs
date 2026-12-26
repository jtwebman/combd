//! sqlx asks where the user's folder is, for `~/.pgpass`. A cell has none,
//! and the real crate doesn't build for one. (See ../README.md.)

pub fn home_dir() -> Option<std::path::PathBuf> {
    // On your own machine, for the macros.
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|h| !cfg!(target_family = "wasm") && !h.is_empty()).map(Into::into)
}
