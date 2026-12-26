//! A Postgres server with no database: it reads what sqlx's driver writes,
//! runs it on a combd pool, and answers as Postgres would.
//! <https://www.postgresql.org/docs/current/protocol-message-formats.html>
//!
//! It holds a connection of the pool's (a session) only while it needs to:
//! in a transaction, or after a statement whose effect lasts on its
//! connection. Any other statement runs on whichever is free.

use crate::sql::{self, Kind};
use combd_sdk::pg::{Column, Error, Param, Rows, Shape};
use combd_sdk::task::pg::{self, Session};
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::{poll_fn, Future};
use std::io;
use std::marker::PhantomData;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

/// The socket, as sqlx holds it: `T` is the kind of socket it thinks it is.
pub struct Async<T>(Socket, PhantomData<T>);

// SAFETY: sqlx wants its sockets `Send` and `Sync`. A cell has one thread,
// so nothing in it is ever sent to another, or shared with one.
unsafe impl<T> Send for Async<T> {}
unsafe impl<T> Sync for Async<T> {}
const _: () = assert!(cfg!(not(target_feature = "atomics")), "a cell with threads: the two lines above would be wrong");

pub struct Socket {
    wire: Rc<RefCell<Wire>>,
    /// Gone: it was closed, or it ended.
    server: Option<Pin<Box<dyn Future<Output = Result<(), String>>>>>,
    /// Why it ended.
    lost: Option<String>,
}

/// What's written on it either way, and not yet read.
#[derive(Default)]
struct Wire {
    asked: Vec<u8>,
    answers: Vec<u8>,
    /// How much of `answers` sqlx has read.
    read: usize,
}

impl Async<std::net::TcpStream> {
    /// `to`: the pool's name, which is the host in sqlx's URL.
    pub async fn connect(to: String) -> io::Result<Self> {
        let wire = Rc::<RefCell<Wire>>::default();
        let server = Some(Box::pin(serve(wire.clone(), to)) as Pin<Box<dyn Future<Output = _>>>);
        Ok(Async(Socket { wire, server, lost: None }, PhantomData))
    }
}

impl<T> Async<T> {
    pub fn get_ref(&self) -> &Socket {
        &self.0
    }
    pub fn get_mut(&mut self) -> &mut Socket {
        &mut self.0
    }

    /// The server runs in here: only while sqlx waits for what it says.
    pub fn poll_readable(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let s = &mut self.0;
        if !s.has_answers() {
            if let Some(Poll::Ready(end)) = s.server.as_mut().map(|f| f.as_mut().poll(cx)) {
                s.server = None;
                s.lost = end.err();
            }
        }
        if s.has_answers() || s.server.is_none() { Poll::Ready(Ok(())) } else { Poll::Pending }
    }

    pub fn poll_writable(&self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl Socket {
    fn has_answers(&self) -> bool {
        let w = self.wire.borrow();
        w.read < w.answers.len()
    }

    pub fn set_nodelay(&self, _: bool) -> io::Result<()> {
        Ok(())
    }

    /// (Its session, if it has one, is closed with it.)
    pub fn shutdown(&mut self, _: std::net::Shutdown) -> io::Result<()> {
        self.server = None;
        Ok(())
    }
}

impl io::Read for Socket {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        if !self.has_answers() {
            return match (&self.server, &self.lost) {
                (Some(_), _) => Err(io::ErrorKind::WouldBlock.into()),
                (None, Some(why)) => Err(io::Error::other(why.clone())),
                (None, None) => Ok(0),
            };
        }
        let mut w = self.wire.borrow_mut();
        let n = to.len().min(w.answers.len() - w.read);
        to[..n].copy_from_slice(&w.answers[w.read..w.read + n]);
        w.read += n;
        if w.read == w.answers.len() {
            w.answers.clear();
            w.read = 0;
            w.answers.shrink_to(CHUNK * 2);
        }
        Ok(n)
    }
}

impl io::Write for Socket {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        if self.server.is_none() {
            return Err(self.lost.clone().map_or(io::ErrorKind::BrokenPipe.into(), io::Error::other));
        }
        self.wire.borrow_mut().asked.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Rows go out this much at a time.
const CHUNK: usize = 64 << 10;
/// Statements this instance remembers the shape of, but for very long ones: an
/// app makes those up as it goes, and each would stay here.
const MAX_SHAPES: usize = 1000;
const LONG: usize = 10_000;

/// A statement's shape, and whether its result was too large for one answer.
type Shapes = HashMap<(String, String, Vec<u32>), (Rc<Shape>, bool)>;

thread_local! {
    static SHAPES: RefCell<Shapes> = RefCell::default();
    /// What each pool's server said of itself: its version, time zone, date
    /// style, and database.
    static FACTS: RefCell<HashMap<String, Rc<[String; 4]>>> = RefCell::default();
}

enum Fail {
    /// The database said no. It's sqlx's `Error::Database`.
    Sql(Error),
    /// Anything else: no connection in time, or it's lost. It's `Error::Io`,
    /// and this socket is done.
    Lost(String),
}

impl From<Error> for Fail {
    fn from(e: Error) -> Fail {
        if e.code.is_some() { Fail::Sql(e) } else { Fail::Lost(e.message) }
    }
}

fn no(code: &str, message: String) -> Fail {
    Fail::Sql(Error { code: Some(code.into()), message, ..Error::default() })
}

struct Prepared {
    sql: String,
    types: Vec<u32>,
    kind: Kind,
    /// How many parameters it takes and its columns' types, as sqlx was told.
    told: RefCell<Option<(usize, Vec<u32>)>>,
}

fn types(all: &[Column]) -> Vec<u32> {
    all.iter().map(|c| c.oid).collect()
}

struct Server {
    wire: Rc<RefCell<Wire>>,
    pool: String,
    /// The transaction, in Postgres's letters: `I` none, `T` in one, `E` in
    /// one that failed.
    state: u8,
    session: Option<Session>,
    /// The session has something that lasts (`Kind::keeps`).
    keeps: bool,
    /// It may have made an id (`Kind::makes`), so `lastval()` is this
    /// connection's.
    made: bool,
    /// The settings this connection has made, the last of each: each new
    /// session gets them. The first `fixed` came with the connection.
    setup: Vec<String>,
    fixed: usize,
    /// And the ones of this transaction, if it's committed.
    pending: Vec<String>,
    prepared: HashMap<Vec<u8>, Rc<Prepared>>,
    bound: Option<(Rc<Prepared>, Vec<Param>)>,
}

async fn serve(wire: Rc<RefCell<Wire>>, pool: String) -> Result<(), String> {
    let mut s = Server { wire, pool, state: b'I', session: None, keeps: false, made: false, setup: vec![], fixed: 0, pending: vec![], prepared: HashMap::new(), bound: None };
    match s.start().await {
        Ok(()) => {}
        Err(Fail::Lost(why)) => return Err(why),
        Err(Fail::Sql(e)) => {
            s.error("FATAL", &e);
            return Ok(());
        }
    }
    // After an error, what came with the same `Sync` isn't run.
    let mut skip = false;
    // A `Sync` with nothing before it: sqlx gives its connection back.
    let mut idle = true;
    loop {
        let (what, body) = s.next().await;
        match what {
            b'S' => {
                if idle && s.state == b'I' {
                    s.session = None;
                    s.keeps = false;
                }
                (skip, idle) = (false, true);
                s.ready();
                continue;
            }
            b'X' => return Ok(()),
            _ if skip => continue,
            _ => idle = false,
        }
        match s.answer(what, &body).await {
            Ok(()) => {}
            Err(Fail::Lost(why)) => return Err(why),
            Err(Fail::Sql(e)) => {
                s.error("ERROR", &e);
                skip = what != b'Q';
            }
        }
        if what == b'Q' {
            idle = true;
            s.ready();
        }
    }
}

/// The next thing in a message. sqlx wrote it, so it's never cut short, but
/// by a zero byte in some SQL (`zero_byte`).
struct Body<'a>(&'a [u8]);

impl<'a> Body<'a> {
    fn take(&mut self, n: usize) -> &'a [u8] {
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        a
    }
    fn name(&mut self) -> &'a [u8] {
        let n = self.0.iter().position(|&b| b == 0).expect("a name ends");
        &self.take(n + 1)[..n]
    }
    fn text(&mut self) -> String {
        String::from_utf8_lossy(self.name()).into_owned()
    }
    fn u16(&mut self) -> u16 {
        u16::from_be_bytes(self.take(2).try_into().unwrap())
    }
    fn u32(&mut self) -> u32 {
        u32::from_be_bytes(self.take(4).try_into().unwrap())
    }
}

impl Server {
    /// `n` bytes from sqlx, once they're here.
    async fn bytes(&self, n: usize) -> Vec<u8> {
        poll_fn(|_| {
            let asked = &mut self.wire.borrow_mut().asked;
            // (What it writes next, it reads the answer of: that polls this.)
            if asked.len() < n { Poll::Pending } else { Poll::Ready(asked.drain(..n).collect()) }
        })
        .await
    }

    async fn next(&self) -> (u8, Vec<u8>) {
        let head = self.bytes(5).await;
        (head[0], self.bytes(Body(&head[1..]).u32() as usize - 4).await)
    }

    /// Once sqlx has read what's there: a big result isn't all here at once.
    async fn drained(&self) {
        poll_fn(|_| if self.wire.borrow().answers.is_empty() { Poll::Ready(()) } else { Poll::Pending }).await
    }

    fn say(&self, what: u8, body: &[&[u8]]) {
        let out = &mut self.wire.borrow_mut().answers;
        out.push(what);
        out.extend((body.iter().map(|b| b.len()).sum::<usize>() as u32 + 4).to_be_bytes());
        body.iter().for_each(|b| out.extend_from_slice(b));
    }

    fn ready(&self) {
        self.say(b'Z', &[&[self.state]]);
    }

    fn error(&self, severity: &str, e: &Error) {
        let mut b = vec![];
        let fields = [(b'S', Some(severity)), (b'V', Some(severity)), (b'C', e.code.as_deref()), (b'M', Some(&e.message[..])), (b'D', e.detail.as_deref()), (b'H', e.hint.as_deref()), (b't', e.table.as_deref()), (b'c', e.column.as_deref()), (b'n', e.constraint.as_deref())];
        for (k, v) in fields {
            if let Some(v) = v {
                b.push(k);
                b.extend(v.bytes().filter(|&b| b != 0));
                b.push(0);
            }
        }
        self.say(b'E', &[&b, &[0]]);
    }

    /// The connection's start: its settings, and what the server is.
    async fn start(&mut self) -> Result<(), Fail> {
        let mut asked = HashMap::new();
        loop {
            let n = Body(&self.bytes(4).await).u32() as usize;
            let body = self.bytes(n - 4).await;
            let mut b = Body(&body);
            // TLS? It isn't a real connection: no.
            if b.u32() == 80_877_103 {
                self.wire.borrow_mut().answers.push(b'N');
                continue;
            }
            while b.0.len() > 1 {
                asked.insert(b.text(), b.text());
            }
            break;
        }
        let known = FACTS.with(|f| f.borrow().get(&self.pool).cloned());
        let facts = match known {
            Some(f) => f,
            None => {
                let r = pg::exec(&self.pool, "SELECT current_setting('server_version'), current_setting('TimeZone'), current_setting('DateStyle'), current_database()::text", &[]).await?;
                let f = Rc::new([0, 1, 2, 3].map(|i| r.get::<String>(0, i).unwrap_or_default()));
                FACTS.with(|all| all.borrow_mut().insert(self.pool.clone(), f.clone()));
                f
            }
        };
        let [version, zone, dates, database] = &*facts;
        if let Some(d) = asked.get("database").filter(|d| *d != database) {
            return Err(no("3D000", format!("the pool {:?} connects to the database {database:?}, not {d:?}: take it out of the URL", self.pool)));
        }
        let mut set = |name: &str, value: &str| self.setup.push(format!("SELECT set_config({}, {}, false)", sql::quoted(name), sql::quoted(value)));
        // sqlx's connections are in UTC. The pool's are as the database has
        // them, and most are too.
        if !matches!(&zone.to_ascii_uppercase()[..], "UTC" | "ETC/UTC" | "UCT" | "ETC/UCT" | "ZULU" | "ETC/ZULU") {
            set("TimeZone", "UTC");
        }
        if dates != "ISO, MDY" {
            set("DateStyle", "ISO, MDY");
        }
        // (1 and up are the same, since Postgres 12.)
        if let Some(n) = asked.get("extra_float_digits").filter(|n| n.parse::<i32>().is_ok_and(|n| n < 1)) {
            set("extra_float_digits", n);
        }
        if let Some(o) = asked.get("options") {
            let all = sql::options(o).ok_or_else(|| no("22023", format!("can't read the connection's options: {o:?}")))?;
            all.iter().for_each(|(k, v)| set(k, v));
            // A wrong one is an error now, not at the first statement.
            self.session().await?;
            self.session = None;
        }
        self.fixed = self.setup.len();
        self.say(b'R', &[&[0; 4]]);
        self.say(b'S', &[b"server_version\0", version.as_bytes(), &[0]]);
        self.say(b'K', &[&[0; 8]]);
        self.ready();
        Ok(())
    }

    async fn answer(&mut self, what: u8, body: &[u8]) -> Result<(), Fail> {
        let mut b = Body(body);
        match what {
            b'Q' => {
                let sql = b.text();
                zero_byte(b.0.is_empty())?;
                self.script(&sql).await?
            }
            // Prepare. Nothing's wrong with it until it's described or run.
            b'P' => {
                let (name, sql) = (b.name().to_vec(), b.text());
                let n = b.u16();
                zero_byte(b.0.len() == n as usize * 4)?;
                let types = (0..n).map(|_| b.u32()).collect();
                let kind = sql::kind(&sql);
                refuse(&kind)?;
                self.prepared.insert(name, Rc::new(Prepared { sql, types, kind, told: RefCell::default() }));
                self.say(b'1', &[]);
            }
            b'D' => {
                let p = self.find(&body[1..])?;
                let shape = self.shape(&p.sql, &p.types).await?.0;
                let params: Vec<u8> = shape.params.iter().flat_map(|o| o.to_be_bytes()).collect();
                *p.told.borrow_mut() = Some((shape.params.len(), types(&shape.columns)));
                self.say(b't', &[&(shape.params.len() as u16).to_be_bytes(), &params]);
                match shape.columns.is_empty() {
                    true => self.say(b'n', &[]),
                    false => self.columns(&shape.columns, 1),
                }
            }
            b'B' => {
                b.name();
                let p = self.find(body.get(1..).unwrap_or_default())?;
                b.name();
                if (0..b.u16()).any(|_| b.u16() != 1) {
                    return Err(no("0A000", "a parameter in text".into()));
                }
                let mut params = vec![];
                for i in 0..b.u16() as usize {
                    let n = b.u32() as i32;
                    let bytes = (n >= 0).then(|| b.take(n as usize).to_vec());
                    params.push(Param { oid: p.types.get(i).copied().unwrap_or(0), bytes });
                }
                if let Some((n, _)) = p.told.borrow().as_ref().filter(|t| t.0 != params.len()) {
                    return Err(no("08P01", format!("the statement takes {n} parameters, got {}", params.len())));
                }
                self.bound = Some((p, params));
                self.say(b'2', &[]);
            }
            b'E' => {
                if let Some((p, params)) = self.bound.take() {
                    self.run(&p, &params).await?;
                }
            }
            b'C' => {
                if body[0] == b'S' {
                    self.prepared.remove(b.0[1..].strip_suffix(&[0]).unwrap_or_default());
                }
                self.say(b'3', &[]);
            }
            _ => {}
        }
        Ok(())
    }

    fn find(&self, name: &[u8]) -> Result<Rc<Prepared>, Fail> {
        let name = Body(name).name();
        self.prepared.get(name).cloned().ok_or_else(|| no("26000", "there's no such prepared statement".into()))
    }

    fn columns(&self, all: &[Column], format: u16) {
        let mut b = (all.len() as u16).to_be_bytes().to_vec();
        for c in all {
            b.extend(c.name.bytes());
            // Its table, and its place there: not known.
            b.extend([0; 7]);
            b.extend(c.oid.to_be_bytes());
            b.extend((-1i16).to_be_bytes());
            b.extend((-1i32).to_be_bytes());
            b.extend(format.to_be_bytes());
        }
        self.say(b'T', &[&b]);
    }

    async fn rows(&self, r: &Rows) {
        let n = r.columns.len();
        for i in 0..r.len() {
            let mut b = (n as u16).to_be_bytes().to_vec();
            for c in 0..n {
                let v = r.raw(i, c);
                b.extend(v.map_or(-1, |v| v.len() as i32).to_be_bytes());
                b.extend(v.unwrap_or_default());
            }
            self.say(b'D', &[&b]);
            if self.wire.borrow().answers.len() > CHUNK {
                self.drained().await;
            }
        }
    }

    fn done(&self, changes: u64) {
        self.say(b'C', &[format!("OK {changes}\0").as_bytes()]);
    }

    /// What a statement takes and gives, and whether its result was too
    /// large for one answer. Asked once an instance.
    async fn shape(&mut self, sql: &str, types: &[u32]) -> Result<(Rc<Shape>, bool), Fail> {
        let own = self.own();
        let key = (self.pool.clone(), sql.to_string(), types.to_vec());
        if let Some(s) = SHAPES.with(|s| s.borrow().get(&key).cloned()).filter(|_| !own) {
            return Ok(s);
        }
        let s = match own || self.session.is_some() {
            true => self.session().await?.describe(sql, types).await,
            false => pg::describe(&self.pool, sql, types).await,
        };
        let s = (Rc::new(s.map_err(|e| self.failed(e))?), false);
        if !own {
            self.remember(key, s.clone());
        }
        Ok(s)
    }

    /// A statement may mean something else here than on any other connection:
    /// a setting (`search_path`), or a temp table, says what a name is.
    fn own(&self) -> bool {
        !self.setup.is_empty() || !self.pending.is_empty() || self.keeps
    }

    fn remember(&self, key: (String, String, Vec<u32>), s: (Rc<Shape>, bool)) {
        if key.1.len() > LONG {
            return;
        }
        SHAPES.with(|all| {
            let mut all = all.borrow_mut();
            if all.len() >= MAX_SHAPES {
                all.clear();
            }
            all.insert(key, s);
        });
    }

    /// The session, opened now if there's none.
    async fn session(&mut self) -> Result<&mut Session, Fail> {
        if self.session.is_none() {
            let mut s = pg::open(&self.pool).await.map_err(Fail::Lost)?;
            if !self.setup.is_empty() {
                s.script(&self.setup.join(";\n")).await?;
            }
            self.session = Some(s);
            self.made = false;
        }
        Ok(self.session.as_mut().unwrap())
    }

    /// A statement failed: so has its transaction.
    fn failed(&mut self, e: Error) -> Fail {
        if self.state == b'T' {
            self.state = b'E';
        }
        e.into()
    }

    /// After a statement: is it in a transaction, and what lasts of it?
    async fn after(&mut self, sql: &str, kind: &Kind, many: bool, ok: bool) -> Result<(), Fail> {
        let was = self.state;
        if kind.control || many {
            self.state = match sql {
                "BEGIN" if ok => b'T',
                "COMMIT" | "ROLLBACK" if ok => b'I',
                s if ok && ["SAVEPOINT _sqlx", "RELEASE SAVEPOINT _sqlx", "ROLLBACK TO SAVEPOINT _sqlx"].iter().any(|p| s.starts_with(p)) => b'T',
                // Only the server knows. This works in a transaction, fails
                // one way in a failed one, and another outside of one.
                _ => match self.session().await?.script("SAVEPOINT combd").await {
                    Ok(_) => {
                        self.session().await?.script("RELEASE combd").await?;
                        b'T'
                    }
                    Err(e) => match e.code.as_deref() {
                        Some("25P01") => b'I',
                        Some("25P02") => b'E',
                        _ => return Err(Fail::Lost(e.to_string())),
                    },
                },
            };
        }
        if ok && (kind.sets || many) {
            // Only what it set is done again on the next session, not the
            // rest of a script. Where that can't be told, this one stays.
            match if many { sql::settings(sql) } else { Some(vec![sql.to_string()]) } {
                Some(mut all) => self.pending.append(&mut all),
                None => self.keeps = true,
            }
        }
        self.keeps |= kind.keeps;
        self.made |= kind.makes && self.session.is_some();
        if self.state == b'I' {
            // A setting made in a transaction goes with it.
            let pending = std::mem::take(&mut self.pending);
            if was == b'I' || was == b'T' && ok && matches!(&kind.first[..], "commit" | "end") {
                for one in pending {
                    self.set(one).await?;
                }
            }
            if !self.keeps && self.setup.is_empty() {
                self.session = None;
            }
        }
        Ok(())
    }

    /// A setting that lasts, or a `RESET`.
    async fn set(&mut self, one: String) -> Result<(), Fail> {
        let (kind, name, fixed) = (sql::kind(&one), sql::setting(&one), self.fixed);
        let mut i = 0;
        self.setup.retain(|s| {
            i += 1;
            // (`RESET ALL` leaves who it is as it was.)
            i <= fixed || if kind.clears { kind.first == "reset" && matches!(&sql::setting(s)[..], "role" | "session_authorization") } else { sql::setting(s) != name }
        });
        if !kind.clears {
            self.setup.push(one);
        } else if kind.first == "discard" {
            self.keeps = false;
            self.session = None;
        } else if !self.setup.is_empty() {
            // It undid what came with the connection too.
            let setup = self.setup.join(";\n");
            self.session().await?.script(&setup).await?;
        }
        Ok(())
    }

    /// The simple protocol: a script of any number of statements, and its
    /// rows as text.
    async fn script(&mut self, sql: &str) -> Result<(), Fail> {
        let kind = sql::kind(sql);
        refuse(&kind)?;
        self.others_id(&kind)?;
        let many = sql::many(sql);
        let all = match self.session().await?.script(sql).await {
            Ok(all) => all,
            Err(e) => {
                let e = self.failed(e);
                if let Fail::Sql(_) = e {
                    self.after(sql, &kind, many, false).await?;
                }
                return Err(e);
            }
        };
        let one = all.len() == 1;
        for r in all {
            if !r.columns.is_empty() {
                // Their types aren't said here. For one statement they can
                // be asked for: with more, they stay text.
                let shape = if one { self.shape(sql, &[]).await?.0.columns.clone() } else { vec![] };
                self.columns(if shape.len() == r.columns.len() { &shape } else { &r.columns }, 0);
                self.rows(&r).await;
            }
            self.done(r.changes);
        }
        self.after(sql, &kind, many, true).await
    }

    /// The id its connection made last: without a session that made one, it
    /// would be another request's.
    fn others_id(&self, kind: &Kind) -> Result<(), Fail> {
        match kind.last && !(self.made && self.session.is_some()) {
            true => Err(no("55000", "lastval() and currval() don't work here: in a cell each statement outside a transaction may run on another connection. Use RETURNING, or do both in one transaction".into())),
            false => Ok(()),
        }
    }

    async fn run(&mut self, p: &Prepared, params: &[Param]) -> Result<(), Fail> {
        self.others_id(&p.kind)?;
        let key = (self.pool.clone(), p.sql.clone(), p.types.clone());
        let known = SHAPES.with(|s| s.borrow().get(&key).cloned()).filter(|_| !self.own());
        let big = known.as_ref().is_some_and(|k| k.1);
        let pooled = self.session.is_none() && self.setup.is_empty() && !(p.kind.control || p.kind.keeps || p.kind.sets || big);
        // Over an answer's limit: once more, in pages, on a session. It has
        // run, so only as one that can't write.
        let mut again = false;
        let r = if pooled {
            match pg::exec(&self.pool, &p.sql, params).await {
                Err(e) if e.code.is_none() && e.message == "result too large" => {
                    again = true;
                    let s = self.session().await?;
                    s.script("BEGIN READ ONLY").await?;
                    match s.pages(&p.sql, params).await {
                        Err(e) if e.code.as_deref() == Some("25006") || !p.kind.reads => {
                            if let Some((shape, _)) = known {
                                self.remember(key, (shape, true));
                            }
                            // (A read that calls a function that writes: the
                            // node hung up on it, so nobody knows.)
                            let saved = if p.kind.reads && p.kind.first != "with" { "may be" } else { "is" };
                            return Err(Fail::Lost(format!("result too large: over 16 MB, from a statement that writes. What it wrote {saved} saved. Run it in a transaction to get a result of any size")));
                        }
                        r => r,
                    }
                }
                r => r,
            }
        } else {
            self.session().await?.pages(&p.sql, params).await
        };
        let mut r = match r {
            Ok(r) => r,
            Err(e) => return self.ended(p, e).await,
        };
        // Its table changed since it was described: these are its columns now.
        let now = types(&r.columns);
        let told = p.told.borrow().clone().or_else(|| known.as_ref().map(|k| (k.0.params.len(), types(&k.0.columns))));
        if let Some((n, _)) = told.filter(|t| !now.is_empty() && t.1 != now) {
            self.columns(&r.columns, 1);
            *p.told.borrow_mut() = Some((n, now.clone()));
        }
        if let Some((shape, _)) = known.filter(|k| again || types(&k.0.columns) != now) {
            let shape = Shape { columns: r.columns.clone(), ..(*shape).clone() };
            self.remember(key, (Rc::new(shape), big || again));
        }
        loop {
            self.rows(&r).await;
            if !r.more {
                break;
            }
            self.drained().await;
            r = match self.session().await?.next().await {
                Ok(r) => r,
                Err(e) => return self.ended(p, e).await,
            };
        }
        self.done(r.changes);
        if again {
            self.session().await?.script("COMMIT").await?;
        }
        self.after(&p.sql, &p.kind, false, true).await
    }

    async fn ended(&mut self, p: &Prepared, e: Error) -> Result<(), Fail> {
        let e = self.failed(e);
        if let Fail::Sql(_) = e {
            self.after(&p.sql, &p.kind, false, false).await?;
        }
        Err(e)
    }
}

/// SQL ends at its first zero byte, and one inside it makes the rest of the
/// message nonsense. These are Postgres's words for that.
fn zero_byte(ends_right: bool) -> Result<(), Fail> {
    if ends_right { Ok(()) } else { Err(no("08P01", "invalid message format".into())) }
}

/// What would wait for ever.
fn refuse(kind: &Kind) -> Result<(), Fail> {
    match &kind.first[..] {
        "listen" => Err(no("0A000", "LISTEN doesn't work in a cell: a source in combd.toml sends an app its notifications".into())),
        "copy" => Err(no("0A000", "COPY doesn't work in a cell: insert many rows with UNNEST, and read many with fetch".into())),
        _ => Ok(()),
    }
}
