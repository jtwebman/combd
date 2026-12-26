//! A client and its connections, on a combd pool. They hold no socket: each
//! command goes to the pool by itself, on whichever of its connections is
//! free, so one may be shared by all of an instance's requests.
//!
//! What needs a connection to itself has one: a command that waits, for as
//! long as it runs, and `WATCH` or `MULTI`, until `EXEC`. That's its
//! request's alone. Another request's commands, on a clone of the same
//! connection, don't see it.

use cell::aio::{AsyncPushSender, ConnectionLike};
use cell::{Cmd, Connection, ConnectionAddr, ConnectionInfo, ErrorKind, IntoConnectionInfo, Parser, Pipeline, ProtocolVersion, RedisConnectionInfo, RedisError, RedisFuture, RedisResult, ToRedisArgs, Value};
use combd_sdk::redis::{resp, Session};
use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Error as IoError, ErrorKind as Io};
use std::pin::{pin, Pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const SOURCE: &str = "a cell can't subscribe: a source in combd.toml sends an app its messages (https://docs.combd.dev/sources.html)";

fn cant(why: &str) -> RedisError {
    (ErrorKind::InvalidClientConfig, "not in a combd cell", why.to_string()).into()
}

/// Where a pool is, by its name: `redis://cache`.
#[derive(Debug, Clone)]
pub struct Client(ConnectionInfo);

impl Client {
    pub fn open<T: IntoConnectionInfo>(params: T) -> RedisResult<Client> {
        params.into_connection_info().map(Client).map_err(|e| match e.to_string() {
            s if s.contains("TLS") => cant("the URL is redis:// and the pool's name. The pool's own URL, in combd.toml, says rediss://"),
            _ => e,
        })
    }

    pub fn get_connection_info(&self) -> &ConnectionInfo {
        &self.0
    }

    /// (An error: it would hold up every request of the instance.)
    pub fn get_connection(&self) -> RedisResult<Connection> {
        Err(cant("use get_multiplexed_async_connection, in an async handler"))
    }

    pub fn get_connection_with_timeout(&self, _: Duration) -> RedisResult<Connection> {
        self.get_connection()
    }

    /// (It asks nothing yet. A pool that isn't there is the first command's
    /// error.)
    pub async fn get_multiplexed_async_connection(&self) -> RedisResult<MultiplexedConnection> {
        self.get_multiplexed_async_connection_with_config(&AsyncConnectionConfig::new()).await
    }

    pub async fn get_multiplexed_async_connection_with_config(&self, config: &AsyncConnectionConfig) -> RedisResult<MultiplexedConnection> {
        if config.pushes {
            return Err(cant(SOURCE));
        }
        MultiplexedConnection::open(&self.0, config.response_timeout)
    }

    #[cfg(feature = "connection-manager")]
    pub async fn get_connection_manager(&self) -> RedisResult<ConnectionManager> {
        ConnectionManager::new(self.clone()).await
    }

    #[cfg(feature = "connection-manager")]
    pub fn get_connection_manager_lazy(&self, config: cell::aio::ConnectionManagerConfig) -> RedisResult<ConnectionManager> {
        ConnectionManager::new_lazy_with_config(self.clone(), config)
    }

    #[cfg(feature = "connection-manager")]
    pub async fn get_connection_manager_with_config(&self, config: cell::aio::ConnectionManagerConfig) -> RedisResult<ConnectionManager> {
        ConnectionManager::new_with_config(self.clone(), config).await
    }

    pub async fn get_async_pubsub(&self) -> RedisResult<cell::aio::PubSub> {
        Err(cant(SOURCE))
    }

    pub async fn get_async_monitor(&self) -> RedisResult<cell::aio::Monitor> {
        Err(cant("MONITOR isn't allowed through a pool"))
    }
}

/// As the real one, whose fields can't be read. What tunes a socket changes
/// nothing here.
#[derive(Clone, Debug)]
pub struct AsyncConnectionConfig {
    response_timeout: Option<Duration>,
    pushes: bool,
}

impl Default for AsyncConnectionConfig {
    fn default() -> Self {
        AsyncConnectionConfig { response_timeout: Some(Duration::from_millis(500)), pushes: false }
    }
}

impl AsyncConnectionConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_response_timeout(mut self, response_timeout: Option<Duration>) -> Self {
        self.response_timeout = response_timeout;
        self
    }

    /// (The pool connects, and has its own limits: `wait_ms`.)
    pub fn set_connection_timeout(self, _: Option<Duration>) -> Self {
        self
    }

    pub fn set_push_sender(mut self, _: impl AsyncPushSender) -> Self {
        self.pushes = true;
        self
    }

    pub fn set_dns_resolver(self, _: impl cell::io::AsyncDNSResolver) -> Self {
        self
    }

    pub fn set_pipeline_buffer_size(self, _: usize) -> Self {
        self
    }

    pub fn set_concurrency_limit(self, _: usize) -> Self {
        self
    }

    pub fn set_write_backpressure_boundary(self, _: usize) -> Self {
        self
    }
}

/// A pool's connection that one request has to itself.
struct Lease {
    on: Session,
    /// In a `MULTI` of the app's own.
    multi: bool,
    /// The pool said no to something in it, which Redis hasn't seen.
    spoilt: bool,
}

/// By request, for all of a connection's clones: `transaction_async` watches
/// with one, and reads and writes with another.
type Leases = Arc<Mutex<BTreeMap<u64, Arc<tokio::sync::Mutex<Lease>>>>>;

#[derive(Clone)]
pub struct MultiplexedConnection {
    pool: Arc<str>,
    timeout: Option<Duration>,
    leases: Leases,
}

impl std::fmt::Debug for MultiplexedConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MultiplexedConnection").field("pool", &self.pool).field("response_timeout", &self.timeout).field("leases", &self.leases.lock().unwrap().len()).finish()
    }
}

/// What some commands ask of the connection they're on.
#[derive(Default)]
struct Needs {
    /// It's theirs from here on (`WATCH`, `MULTI`), and in a `MULTI`.
    start: bool,
    multi: bool,
    /// It's nobody's after them.
    end: bool,
}

impl Needs {
    fn of<'a>(cmds: impl Iterator<Item = &'a Cmd>, multi: bool) -> RedisResult<Needs> {
        let mut n = Needs { multi, ..Needs::default() };
        for c in cmds {
            let name = c.args_iter().next().map(|a| if let cell::Arg::Simple(b) = a { b.to_ascii_uppercase() } else { vec![] });
            match name.as_deref().unwrap_or_default() {
                b"" => return Err((ErrorKind::Client, "empty command").into()),
                b"SUBSCRIBE" | b"PSUBSCRIBE" | b"SSUBSCRIBE" | b"UNSUBSCRIBE" | b"PUNSUBSCRIBE" | b"SUNSUBSCRIBE" => return Err(cant(SOURCE)),
                // (It would last here only until the lease ends, and the
                // commands after that would be on the wrong one.)
                b"SELECT" => return Err(cant("SELECT doesn't last: give each database a pool of its own, with its number in the pool's URL")),
                b"WATCH" => (n.start, n.end) = (true, false),
                b"MULTI" => (n.start, n.multi, n.end) = (true, true, false),
                b"EXEC" | b"DISCARD" => (n.multi, n.end) = (false, true),
                b"UNWATCH" => n.end |= !n.multi,
                _ => {}
            }
        }
        Ok(n)
    }
}

impl MultiplexedConnection {
    fn open(to: &ConnectionInfo, timeout: Option<Duration>) -> RedisResult<MultiplexedConnection> {
        let ConnectionAddr::Tcp(pool, _) = to.addr() else {
            return Err(cant("the URL is redis:// and the name of a pool in combd.toml"));
        };
        let r = to.redis_settings();
        if r.db() != 0 {
            return Err(cant("the database's number goes in the pool's URL, in combd.toml"));
        }
        if r.protocol() != ProtocolVersion::RESP2 {
            return Err(cant("a pool speaks RESP2: leave out protocol=resp3"));
        }
        Ok(MultiplexedConnection { pool: pool.as_str().into(), timeout, leases: Arc::default() })
    }

    pub fn set_response_timeout(&mut self, timeout: Duration) {
        self.timeout = Some(timeout);
    }

    pub async fn send_packed_command(&mut self, cmd: &Cmd) -> RedisResult<Value> {
        let answers = self.ask(|| std::iter::once(cmd), false).await?;
        let v = values(&answers, 1)?.remove(0);
        Ok(if cmd.is_no_response() { Value::Nil } else { v })
    }

    pub async fn send_packed_commands(&mut self, pipeline: &Pipeline, offset: usize, count: usize) -> RedisResult<Vec<Value>> {
        let (n, atomic) = (pipeline.cmd_iter().count(), pipeline.is_transaction());
        if n == 0 && !atomic {
            return Err((ErrorKind::Client, "empty command").into());
        }
        let answers = if n == 0 { b"+OK\r\n*0\r\n".to_vec() } else { self.ask(|| pipeline.cmd_iter(), atomic).await? };
        let mut all = values(&answers, if atomic { n + 2 } else { n })?;
        // One was refused as it was queued, so none ran.
        if atomic && all[..=n].iter().any(|v| matches!(v, Value::ServerError(_))) {
            return refused(pipeline, offset, count, answers).await;
        }
        all.drain(..offset.min(all.len()));
        all.truncate(count);
        Ok(all)
    }

    pub async fn subscribe(&mut self, _: impl ToRedisArgs) -> RedisResult<()> {
        Err(cant(SOURCE))
    }

    pub async fn unsubscribe(&mut self, _: impl ToRedisArgs) -> RedisResult<()> {
        Err(cant(SOURCE))
    }

    pub async fn psubscribe(&mut self, _: impl ToRedisArgs) -> RedisResult<()> {
        Err(cant(SOURCE))
    }

    pub async fn punsubscribe(&mut self, _: impl ToRedisArgs) -> RedisResult<()> {
        Err(cant(SOURCE))
    }

    /// Redis's answers to these, one after another as it wrote them.
    async fn ask<'a, I: Iterator<Item = &'a Cmd>>(&self, cmds: impl Fn() -> I, atomic: bool) -> RedisResult<Vec<u8>> {
        let mut out = vec![];
        cmds().for_each(|c| c.write_packed_command(&mut out));
        let ask = self.run(&out, atomic, |multi| Needs::of(cmds(), multi));
        match self.timeout {
            Some(t) => tokio::time::timeout(t, ask).await.map_err(|_| RedisError::from(IoError::from(Io::TimedOut)))?,
            None => ask.await,
        }
    }

    async fn run(&self, cmds: &[u8], atomic: bool, needs: impl Fn(bool) -> RedisResult<Needs>) -> RedisResult<Vec<u8>> {
        let me = combd_sdk::task::request();
        let held = || self.leases.lock().unwrap().get(&me).cloned();
        let mut l = loop {
            if let Some(lease) = held() {
                let l = lease.clone().lock_owned().await;
                // (Another task may have ended it meanwhile.)
                if held().is_some_and(|now| Arc::ptr_eq(&now, &lease)) {
                    break l;
                }
                continue;
            }
            if !needs(false)?.start {
                if cmds == b"*1\r\n$7\r\nUNWATCH\r\n" {
                    return Ok(b"+OK\r\n".to_vec()); // nothing's watched
                }
                match resp(&self.pool, cmds, atomic).await {
                    // (Nothing was sent. The pool knows which those are.)
                    Err(e) if !e.sent && e.message.contains("needs a connection of its own") => {}
                    r => return r.map_err(said),
                }
                return Session::open(&self.pool).await.map_err(said)?.resp(cmds, atomic).await.map_err(said);
            }
            let on = Session::open(&self.pool).await.map_err(said)?;
            let mut all = self.leases.lock().unwrap();
            // A request that ended as it watched left its own here. (The host
            // has its connection back.)
            all.retain(|req, _| combd_sdk::task::running(*req));
            // (Another task of this request may have been first. Then it's
            // that one's, for both.)
            all.entry(me).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(Lease { on, multi: false, spoilt: false })));
        };
        let (was, n) = (l.multi, needs(l.multi));
        // Whatever comes of the end, it is one: an EXEC that failed isn't
        // followed by another that nothing watches.
        let over = (atomic || n.as_ref().is_ok_and(|n| n.end)).then(|| Over(self, me));
        if l.spoilt && over.is_some() && cmds != b"*1\r\n$7\r\nDISCARD\r\n" {
            // As Redis does when it was the one to say no.
            if let Value::ServerError(e) = values(b"-EXECABORT Transaction discarded because of previous errors.\r\n", 1)?.remove(0) {
                return Err(e.into());
            }
        }
        let mut starts = false;
        let r = match n {
            Ok(n) => {
                (l.multi, starts) = (n.multi, n.start);
                l.on.resp(cmds, atomic).await.map_err(said)
            }
            Err(e) => Err(e),
        };
        if r.is_err() {
            (l.multi, l.spoilt) = (was, l.spoilt || was);
            // A WATCH that failed starts over, so an app that tries again has
            // a new connection if this one is gone.
            if starts && !was {
                drop(Over(self, me));
            }
        }
        r
    }
}

/// Request `.1`'s lease ends when this goes.
struct Over<'a>(&'a MultiplexedConnection, u64);

impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.leases.lock().unwrap().remove(&self.1);
    }
}

impl ConnectionLike for MultiplexedConnection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        Box::pin(Here(Box::pin(self.send_packed_command(cmd))))
    }

    fn req_packed_commands<'a>(&'a mut self, pipeline: &'a Pipeline, offset: usize, count: usize) -> RedisFuture<'a, Vec<Value>> {
        Box::pin(Here(Box::pin(self.send_packed_commands(pipeline, offset, count))))
    }

    fn get_db(&self) -> i64 {
        0
    }
}

/// The real one connects again when it has to. A pool does that itself, so
/// this is a connection by another name.
#[cfg(feature = "connection-manager")]
#[derive(Clone, Debug)]
pub struct ConnectionManager(MultiplexedConnection);

#[cfg(feature = "connection-manager")]
impl ConnectionManager {
    pub async fn new(client: Client) -> RedisResult<Self> {
        Self::new_with_config(client, Default::default()).await
    }

    pub async fn new_with_config(client: Client, config: cell::aio::ConnectionManagerConfig) -> RedisResult<Self> {
        Self::new_lazy_with_config(client, config)
    }

    pub fn new_lazy_with_config(client: Client, config: cell::aio::ConnectionManagerConfig) -> RedisResult<Self> {
        MultiplexedConnection::open(&client.0, config.response_timeout()).map(ConnectionManager)
    }

    pub async fn send_packed_command(&mut self, cmd: &Cmd) -> RedisResult<Value> {
        self.0.send_packed_command(cmd).await
    }

    pub async fn send_packed_commands(&mut self, pipeline: &Pipeline, offset: usize, count: usize) -> RedisResult<Vec<Value>> {
        self.0.send_packed_commands(pipeline, offset, count).await
    }

    pub async fn subscribe(&mut self, _: impl ToRedisArgs) -> RedisResult<()> {
        Err(cant(SOURCE))
    }

    pub async fn unsubscribe(&mut self, _: impl ToRedisArgs) -> RedisResult<()> {
        Err(cant(SOURCE))
    }

    pub async fn psubscribe(&mut self, _: impl ToRedisArgs) -> RedisResult<()> {
        Err(cant(SOURCE))
    }

    pub async fn punsubscribe(&mut self, _: impl ToRedisArgs) -> RedisResult<()> {
        Err(cant(SOURCE))
    }
}

#[cfg(feature = "connection-manager")]
impl ConnectionLike for ConnectionManager {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        self.0.req_packed_command(cmd)
    }

    fn req_packed_commands<'a>(&'a mut self, pipeline: &'a Pipeline, offset: usize, count: usize) -> RedisFuture<'a, Vec<Value>> {
        self.0.req_packed_commands(pipeline, offset, count)
    }

    fn get_db(&self) -> i64 {
        0
    }
}

/// The `n` answers in `b`.
fn values(mut b: &[u8], n: usize) -> RedisResult<Vec<Value>> {
    let mut p = Parser::new();
    (0..n).map(|_| p.parse_value(&mut b)).collect()
}

/// No answer from Redis: what the pool says, as the kind of error the real
/// crate would have had.
fn said(e: combd_sdk::redis::Error) -> RedisError {
    let has = |all: &[&str]| all.iter().any(|s| e.message.contains(s));
    let kind = if has(&["denied: ", "database binding"]) {
        return cant(&format!("no pool of this name for this process: {}", e.message));
    } else if has(&["took too long", "free in time"]) {
        Io::TimedOut
    } else if has(&["can't connect", "unreachable"]) {
        Io::ConnectionRefused
    } else if e.sent || has(&["was lost", "closed"]) {
        Io::BrokenPipe
    } else {
        return (ErrorKind::Client, "combd's pool", e.message).into();
    };
    IoError::new(kind, e.message).into()
}

/// What the real crate makes of a transaction that was refused as it was
/// queued. Only it can make that error, so it reads the answers itself, on a
/// connection that has nothing but them.
async fn refused(pipeline: &Pipeline, offset: usize, count: usize, answers: Vec<u8>) -> RedisResult<Vec<Value>> {
    let bare = RedisConnectionInfo::default().set_skip_set_lib_name();
    let (mut con, driver) = cell::aio::MultiplexedConnection::new(&bare, Canned { answers, at: 0, asked: false, wakes: None }).await?;
    let (mut driver, mut ask) = (pin!(driver), pin!(con.send_packed_commands(pipeline, offset, count)));
    let mut over = false;
    std::future::poll_fn(|cx| {
        let r = ask.as_mut().poll(cx);
        if r.is_pending() && !over {
            over = driver.as_mut().poll(cx).is_ready();
            return ask.as_mut().poll(cx);
        }
        r
    })
    .await
}

struct Canned {
    answers: Vec<u8>,
    at: usize,
    asked: bool,
    wakes: Option<Waker>,
}

impl AsyncRead for Canned {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, to: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        if !self.asked {
            self.wakes = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = to.remaining().min(self.answers.len() - self.at);
        to.put_slice(&self.answers[self.at..self.at + n]);
        self.at += n;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Canned {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, b: &[u8]) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(b.len()))
    }
    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.asked = true;
        if let Some(w) = self.wakes.take() {
            w.wake();
        }
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// What stays in this cell. redis's futures are `Send`, and code written for
/// it counts on that.
struct Here<F>(Pin<Box<F>>);

// SAFETY: a cell has one thread, so nothing is ever on another.
unsafe impl<F> Send for Here<F> {}

impl<F: Future> Future for Here<F> {
    type Output = F::Output;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        self.0.as_mut().poll(cx)
    }
}
