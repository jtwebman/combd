//! The types, so that crates which name them compile. A cell has no sockets,
//! so there's never one of these.

use crate::io::{AsyncRead, AsyncWrite, ReadBuf};
use std::io::{Error, ErrorKind, Result};
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

fn none<T>() -> Result<T> {
    Err(Error::new(ErrorKind::Unsupported, "a combd cell has no sockets: serve with combd_axum, and ask others with combd_sdk's fetch, a pool, or a call"))
}

#[derive(Debug)]
pub enum TcpListener {}

impl TcpListener {
    pub async fn bind<A>(_: A) -> Result<TcpListener> {
        none()
    }
    pub async fn accept(&self) -> Result<(TcpStream, SocketAddr)> {
        match *self {}
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        match *self {}
    }
}

#[derive(Debug)]
pub enum TcpStream {}

impl TcpStream {
    pub async fn connect<A>(_: A) -> Result<TcpStream> {
        none()
    }
    pub fn local_addr(&self) -> Result<SocketAddr> {
        match *self {}
    }
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        match *self {}
    }
    pub fn set_nodelay(&self, _: bool) -> Result<()> {
        match *self {}
    }
}

impl AsyncRead for TcpStream {
    fn poll_read(self: Pin<&mut Self>, _: &mut Context<'_>, _: &mut ReadBuf<'_>) -> Poll<Result<()>> {
        match *self {}
    }
}

impl AsyncWrite for TcpStream {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<Result<usize>> {
        match *self {}
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<()>> {
        match *self {}
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<()>> {
        match *self {}
    }
}

impl TcpStream {
    pub fn into_std(self) -> Result<std::net::TcpStream> {
        match self {}
    }
    pub fn from_std(_: std::net::TcpStream) -> Result<TcpStream> {
        none()
    }
}

pub async fn lookup_host<A>(_: A) -> Result<std::iter::Empty<SocketAddr>> {
    none()
}
