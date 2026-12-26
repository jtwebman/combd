//! combd runs the tasks, so there's no runtime to have. Crates name these
//! types all the same.

use crate::task::JoinHandle;
use std::future::Future;
use std::io::{Error, ErrorKind, Result};

#[derive(Debug, Clone)]
pub struct Handle(());

/// Tasks can be spawned with it or without it.
pub struct EnterGuard<'a>(std::marker::PhantomData<&'a Handle>);

impl Handle {
    pub fn current() -> Handle {
        Handle(())
    }
    pub fn try_current() -> std::result::Result<Handle, real::runtime::TryCurrentError> {
        Ok(Handle(()))
    }
    pub fn enter(&self) -> EnterGuard<'_> {
        EnterGuard(std::marker::PhantomData)
    }
    pub fn spawn<F>(&self, work: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        crate::spawn(work)
    }
    pub fn spawn_blocking<F, R>(&self, work: F) -> JoinHandle<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        crate::task::spawn_blocking(work)
    }
}

/// There's never one of these.
#[derive(Debug)]
pub enum Runtime {}

pub type LocalRuntime = Runtime;

impl Runtime {
    pub fn new() -> Result<Runtime> {
        Err(Error::new(ErrorKind::Unsupported, "a combd cell can't have a tokio runtime of its own: `tokio::spawn` works without one"))
    }
    pub fn handle(&self) -> &Handle {
        match *self {}
    }
    pub fn block_on<F: Future>(&self, _: F) -> F::Output {
        match *self {}
    }
}
