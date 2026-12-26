//! One statement on a pool member's connection (`pg.rs`), in either of the
//! two ways a cell asks:
//! - In Postgres's own bytes (`combd_sdk::pg::exec`): they go through as they
//!   are, each value with its length. Nothing here reads one. It can also ask
//!   what a statement takes and gives (`describe`), and on a session, for a
//!   script of many statements, or a result in pages.
//! - As JSON, `{"q": sql, "p": [params]}`: parameters go to Postgres as text,
//!   which it reads for any type, and its answer is written out as
//!   `{"changes": n, "rows": [[...]]}`. What JSON has no word for is text:
//!   `"12.50"` (numeric), `"NaN"`, `"2026-12-25T19:23:00.123456Z"`; bytes are
//!   `{"b64": "..."}`, as SQLite's blobs are.
//!
//! What a server sends is a tenant's to choose (the pool's URL is), so
//! nothing here trusts a length or a count in it.

pub use crate::store::MAX_RESULT as MAX_ANSWER;
use combd_sdk::pg::{self as bin, host, Error};
use serde_json::value::RawValue;
use serde_json::{json, Value as Json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::future::Future;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::{private::BytesMut, Format, FromSql, IsNull, Kind, ToSql, Type};
use tokio_postgres::{Client, Row, RowStream, SimpleQueryMessage, Statement};

/// A member's prepared statements, by their SQL (and the types they were
/// asked for with, in binary): a statement it has seen before skips the
/// prepare (a round trip, a third of a pooled statement's). Apps run the same
/// few statements over and over.
#[derive(Default)]
pub struct Stmts {
    /// (And how many of its rows make a page, as far as we've seen.)
    all: HashMap<Vec<u8>, (Statement, usize)>,
    /// A result being read in pages.
    open: Option<Open>,
    /// The server is out of step with us (it waits for a `COPY`'s data).
    pub lost: bool,
    /// How often one waited on the server for types (`few_waits`).
    waits: usize,
}
const MAX_STMTS: usize = 256;

/// A result in pages. A read is a cursor, and a page is one `FETCH` from it:
/// between two of them the database does nothing, so the time an app takes
/// over a page isn't the statement's (`statement_timeout`). Anything else
/// runs once, and what's over `MAX_ANSWER` waits on the connection.
struct Open {
    cols: Statement,
    /// What the server is sending: a `FETCH`'s rows, or all of them.
    rows: Option<std::pin::Pin<Box<RowStream>>>,
    /// Read, and too much for the last page.
    held: Option<Row>,
    cursor: Option<Cursor>,
}

struct Cursor {
    /// Its statement's, in `Stmts`.
    key: Vec<u8>,
    /// How many rows this `FETCH` asked for, and how many came.
    n: usize,
    got: usize,
    bytes: usize,
    /// Rows in all.
    all: u64,
    /// It was asked for outside a transaction, so it has one of its own.
    own: bool,
}

/// How big a page should be, how many rows the first of a new statement asks
/// for, and how many times more the next may: with rows of up to 8 MB none
/// asks for more than one answer holds.
const PAGE: usize = 1 << 20;
const FIRST: usize = 2;
const MORE: usize = 16;

impl Stmts {
    /// The server is still sending a result.
    pub fn busy(&self) -> bool {
        self.open.as_ref().is_some_and(|o| o.rows.is_some())
    }

    /// The session was reset, and its cursor went with it.
    pub fn reset(&mut self) {
        self.open = None;
    }

    /// Nobody reads the rest of a result. (Of what the server is sending,
    /// the client reads past it.)
    async fn close(&mut self, c: &Client) {
        use futures_util::FutureExt;
        match self.open.take().and_then(|o| o.cursor) {
            Some(cur) if cur.own => drop(c.batch_execute("COMMIT").await),
            // Sent with the next statement, and its answer isn't waited for.
            Some(_) => drop(c.batch_execute("CLOSE combd_pages").now_or_never()),
            None => {}
        }
    }
}

/// Is it a read, and one a cursor can have? One that locks rows, or has a
/// word that might write, isn't: a wrong no only costs it its cursor, and a
/// wrong yes would fail its transaction.
fn reads(q: &str) -> bool {
    let mut from = q;
    loop {
        from = from.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
        from = match (from.strip_prefix("--"), from.strip_prefix("/*")) {
            (Some(s), _) => s.split_once('\n').map_or("", |s| s.1),
            (_, Some(s)) => s.split_once("*/").map_or("", |s| s.1),
            _ => break,
        };
    }
    let mut words = from.split(|c: char| !(c.is_alphanumeric() || c == '_')).map(str::to_ascii_lowercase);
    matches!(&words.next().unwrap_or_default()[..], "select" | "with" | "values" | "table") && !words.any(|w| matches!(&w[..], "insert" | "update" | "delete" | "merge" | "into" | "share"))
}

type Boxed = Box<dyn std::error::Error + Sync + Send>;

fn said(message: impl Into<String>) -> Error {
    Error { message: message.into(), ..Error::default() }
}

pub const TOO_LARGE: &str = "result too large";

fn too_large() -> Error {
    said(TOO_LARGE)
}

/// An answer that isn't rows, in the form `req` asked in.
pub fn refuse(req: &[u8], message: &str) -> Vec<u8> {
    tell(host::is(req), &said(message))
}

fn tell(binary: bool, e: &Error) -> Vec<u8> {
    let out = if binary {
        host::error(e)
    } else {
        let mut v = json!({ "error": e.message, "code": e.code });
        for (k, s) in [("detail", &e.detail), ("hint", &e.hint), ("constraint", &e.constraint), ("table", &e.table), ("column", &e.column)] {
            if let Some(s) = s {
                v[k] = json!(s);
            }
        }
        v.to_string().into_bytes()
    };
    if out.len() > MAX_ANSWER { tell(binary, &too_large()) } else { out }
}

/// What Postgres said, for the app: it's about its own statement, on its own
/// database. The server's own part (its source file, line, and function)
/// stays here.
fn err(e: tokio_postgres::Error) -> Error {
    let own = |s: Option<&str>| s.map(String::from);
    match e.as_db_error() {
        Some(d) => Error {
            code: Some(d.code().code().into()),
            message: d.message().into(),
            detail: own(d.detail()),
            hint: own(d.hint()),
            constraint: own(d.constraint()),
            table: own(d.table()),
            column: own(d.column()),
        },
        None => said(e.to_string()),
    }
}

/// A cached statement that's gone: deallocated by the user, or its plan
/// changed shape (a table it reads was altered).
fn stale(e: &tokio_postgres::Error) -> bool {
    e.code() == Some(&SqlState::INVALID_SQL_STATEMENT_NAME) || (e.code() == Some(&SqlState::FEATURE_NOT_SUPPORTED) && e.as_db_error().is_some_and(|d| d.message().contains("cached plan")))
}

/// The error, and whether the server still waits for something: the client
/// has no other name for that.
fn failed(stmts: &mut Stmts, e: tokio_postgres::Error) -> Error {
    stmts.lost |= e.as_db_error().is_none() && e.to_string().starts_with("unexpected message");
    err(e)
}

/// One statement, and its answer as the cell gets it. `leased`: the caller
/// has the connection to itself.
pub async fn run(c: &Client, stmts: &mut Stmts, req: &[u8], leased: bool) -> Vec<u8> {
    let binary = host::is(req);
    let r = if binary { exec_binary(c, stmts, req, leased).await } else { exec_json(c, stmts, req, leased).await };
    r.unwrap_or_else(|e| tell(binary, &e))
}

async fn exec_binary(c: &Client, stmts: &mut Stmts, req: &[u8], leased: bool) -> Result<Vec<u8>, Error> {
    let r = host::request(req).ok_or_else(|| said("bad request"))?;
    let how = match r.kind {
        host::RUN => How::Binary,
        host::DESCRIBE => return describe(c, stmts, r.key, r.q, &r.oids).await,
        host::SCRIPT | host::PAGES | host::NEXT if !leased => return Err(said("only a session can do that: open one")),
        host::SCRIPT => return script(c, stmts, r.q).await,
        host::NEXT => {
            let open = stmts.open.take().ok_or_else(|| said("no result is open on this session"))?;
            return page(c, stmts, open).await;
        }
        host::PAGES => How::Pages,
        k => return Err(said(format!("no request {k}: this node may be older than the cell"))),
    };
    let args: Vec<Arg> = r.values.iter().map(|v| Arg { v: v.map(Cow::Borrowed), format: Format::Binary }).collect();
    exec(c, stmts, r.key, r.q, &r.oids, how, leased, |_| Ok(Cow::Borrowed(&args))).await
}

async fn exec_json(c: &Client, stmts: &mut Stmts, req: &[u8], leased: bool) -> Result<Vec<u8>, Error> {
    #[derive(serde::Deserialize)]
    struct Ask<'a> {
        #[serde(borrow)]
        q: Option<Cow<'a, str>>,
        #[serde(borrow)]
        p: Option<&'a RawValue>,
    }
    let ask: Ask = serde_json::from_slice(req).map_err(|e| said(format!("bad request: {e}")))?;
    let q = ask.q.ok_or_else(|| said("missing q"))?;
    let ps: Vec<&RawValue> = ask.p.map_or(Ok(vec![]), |p| serde_json::from_str(p.get())).map_err(|_| said("p must be an array"))?;
    exec(c, stmts, q.as_bytes(), &q, &[], How::Json, leased, |types| {
        if types.len() != ps.len() {
            return Ok(Cow::Owned(ps.iter().map(|_| Arg { v: None, format: Format::Text }).collect())); // counted below
        }
        let all = types.iter().zip(&ps).enumerate().map(|(i, (t, p))| Ok(Arg { v: param(i + 1, t, p)?.map(|s| Cow::Owned(s.into_bytes())), format: Format::Text }));
        all.collect::<Result<_, _>>().map(Cow::Owned)
    })
    .await
}

/// Prepare `q` (or find it), and run it with what `args` makes of its
/// parameters' types.
#[allow(clippy::too_many_arguments)]
async fn exec<'a>(c: &Client, stmts: &mut Stmts, key: &[u8], q: &str, oids: &[u32], how: How, leased: bool, args: impl Fn(&[Type]) -> Result<Cow<'a, [Arg<'a>]>, Error>) -> Result<Vec<u8>, Error> {
    stmts.close(c).await;
    // Twice at most: a cached statement gone stale is prepared again, once.
    let mut again = true;
    loop {
        let cached = stmts.all.contains_key(key);
        let stmt = find(c, stmts, key, q, oids).await?;
        let args = args(stmt.params())?;
        if stmt.params().len() != args.len() {
            return Err(said(format!("the statement takes {} parameters, got {}", stmt.params().len(), args.len())));
        }
        let r = match how {
            How::Pages if reads(q) && !stmt.columns().is_empty() => return cursor(c, stmts, key, q, stmt, &args).await,
            How::Pages => match c.query_raw(&stmt, &*args).await {
                Ok(rows) => return page(c, stmts, Open { cols: stmt, rows: Some(Box::pin(rows)), held: None, cursor: None }).await,
                Err(e) => Err(e),
            },
            // Of a read that's over the limit, the rest could take as long
            // as it likes to come. On a pooled connection nothing else is
            // lost with it. (A session's transaction would be.)
            _ => rows(c, &stmt, &args, matches!(how, How::Binary), !leased && reads(q)).await,
        };
        match r {
            Err(e) if again && cached && stale(&e) => {
                again = false;
                stmts.all.remove(key);
            }
            Ok(Err((e, cut))) => {
                stmts.lost |= cut;
                return Err(e);
            }
            r => return r.map_err(|e| failed(stmts, e))?.map_err(|e| e.0),
        }
    }
}

/// How an answer's rows are written.
enum How {
    Json,
    Binary,
    Pages,
}

/// Its prepared statement, made now if it's new.
async fn find(c: &Client, stmts: &mut Stmts, key: &[u8], q: &str, oids: &[u32]) -> Result<Statement, Error> {
    if let Some(s) = stmts.all.get(key) {
        return Ok(s.0.clone());
    }
    let s = prepare(c, &mut stmts.waits, q, oids).await?;
    if stmts.all.len() >= MAX_STMTS {
        stmts.all.clear();
    }
    stmts.all.insert(key.into(), (s.clone(), FIRST));
    Ok(s)
}

/// What a statement takes and gives, without running it: an answer with no
/// rows, whose first `changes` columns are its parameters. Always asked
/// anew, since a table may have changed since it was prepared.
async fn describe(c: &Client, stmts: &mut Stmts, key: &[u8], q: &str, oids: &[u32]) -> Result<Vec<u8>, Error> {
    stmts.close(c).await;
    stmts.all.remove(key);
    let s = find(c, stmts, key, q, oids).await?;
    let params = s.params().iter().map(|t| ("", t.oid(), t.name()));
    let all: Vec<_> = params.chain(s.columns().iter().map(|c| (c.name(), c.type_().oid(), c.type_().name()))).collect();
    let mut out = host::answer(all.into_iter());
    host::changes(&mut out, s.params().len() as u64);
    Ok(out)
}

/// Statements with `;` between them and no parameters, as `psql` sends a
/// file: one row for each, which is its own answer, with its values as text.
async fn script(c: &Client, stmts: &mut Stmts, q: &str) -> Result<Vec<u8>, Error> {
    use futures_util::TryStreamExt;
    stmts.close(c).await;
    let all = c.simple_query_raw(q).await.map_err(err)?;
    let mut all = std::pin::pin!(all);
    let mut out = host::answer([("answer", 17, "bytea")].into_iter());
    let (mut one, mut big) = (host::answer([].into_iter()), false);
    while let Some(m) = all.try_next().await.map_err(|e| failed(stmts, e))? {
        match m {
            _ if big => {}
            SimpleQueryMessage::RowDescription(cols) => one = host::answer(cols.iter().map(|c| (c.name(), 25, "text"))),
            SimpleQueryMessage::Row(r) => (0..r.len()).for_each(|i| host::push(&mut one, r.try_get(i).ok().flatten().map(str::as_bytes))),
            SimpleQueryMessage::CommandComplete(n) => {
                host::changes(&mut one, n);
                host::push(&mut out, Some(&std::mem::replace(&mut one, host::answer([].into_iter()))));
            }
            _ => {}
        }
        big = out.len() + one.len() > MAX_ANSWER;
    }
    if big { Err(too_large()) } else { Ok(out) }
}

/// `q`'s result, from a cursor: its first page.
async fn cursor(c: &Client, stmts: &mut Stmts, key: &[u8], q: &str, stmt: Statement, args: &[Arg<'_>]) -> Result<Vec<u8>, Error> {
    let n = stmts.all.get(key).map_or(FIRST, |s| s.1);
    let declare = format!("DECLARE combd_pages NO SCROLL CURSOR FOR {q}");
    let typed: Vec<_> = args.iter().zip(stmt.params()).map(|(a, t)| (a as &(dyn ToSql + Sync), t.clone())).collect();
    let mut own = false;
    loop {
        // Sent one after the other, with no wait between them.
        let (made, rows) = crate::pg::in_order(c.execute_typed(&declare, &typed), fetch(c, &mut stmts.waits, n)).await;
        match made {
            // A cursor lives in a transaction, and there's none.
            Err(e) if !own && e.code() == Some(&SqlState::NO_ACTIVE_SQL_TRANSACTION) => {
                c.batch_execute("BEGIN").await.map_err(err)?;
                own = true;
            }
            Err(e) => {
                let e = failed(stmts, e);
                return Err(over(c, stmts, own, e).await);
            }
            Ok(_) => {
                let cur = Cursor { key: key.into(), n, got: 0, bytes: 0, all: 0, own };
                let rows = match rows {
                    Ok(r) => Some(Box::pin(r)),
                    Err(e) => {
                        stmts.lost |= e.code.is_none();
                        return Err(over(c, stmts, own, e).await);
                    }
                };
                return page(c, stmts, Open { cols: stmt, rows, held: None, cursor: Some(cur) }).await;
            }
        }
    }
}

async fn fetch(c: &Client, waits: &mut usize, n: usize) -> Result<RowStream, Error> {
    let q = format!("FETCH {n} FROM combd_pages");
    few_waits(c, waits, c.query_typed_raw(&q, std::iter::empty::<(i32, Type)>())).await
}

/// A result in pages failed: its own transaction, if it had one, goes too.
async fn over(c: &Client, stmts: &mut Stmts, own: bool, e: Error) -> Error {
    if own {
        stmts.lost |= c.batch_execute("ROLLBACK").await.is_err();
    }
    e
}

/// The next rows of `open`, about `PAGE` of them. It stays open if there may
/// be more.
async fn page(c: &Client, stmts: &mut Stmts, mut open: Open) -> Result<Vec<u8>, Error> {
    let own = open.cursor.as_ref().is_some_and(|c| c.own);
    match fill(c, stmts, &mut open).await {
        Ok((mut out, true)) => {
            host::more(&mut out);
            stmts.open = Some(open);
            Ok(out)
        }
        Ok((mut out, false)) => {
            let n = match &open.cursor {
                Some(cur) => cur.all,
                None => open.rows.as_ref().and_then(|r| r.rows_affected()).unwrap_or(0),
            };
            host::changes(&mut out, n);
            open.rows = None;
            stmts.open = Some(open);
            stmts.close(c).await;
            Ok(out)
        }
        // (Its cursor is as good as gone: its transaction failed, or `CLOSE`.)
        Err((e, ours)) => {
            if ours && !own {
                stmts.open = Some(open);
                stmts.close(c).await;
            }
            Err(over(c, stmts, own, e).await)
        }
    }
}

/// A page, and whether there may be more. An error: is it only ours, so its
/// transaction goes on?
async fn fill(c: &Client, stmts: &mut Stmts, open: &mut Open) -> Result<(Vec<u8>, bool), (Error, bool)> {
    use futures_util::TryStreamExt;
    if let (None, Some(cur)) = (&open.rows, &mut open.cursor) {
        let rows = fetch(c, &mut stmts.waits, cur.n).await.map_err(|e| {
            stmts.lost |= e.code.is_none();
            (e, false)
        })?;
        open.rows = Some(Box::pin(rows));
    }
    let rows = open.rows.as_mut().expect("a result is open");
    let mut out = vec![];
    let mut n = 0;
    loop {
        let row = match open.held.take() {
            Some(r) => Some(r),
            None => rows.try_next().await.map_err(|e| (failed(stmts, e), false))?,
        };
        let Some(row) = row else { break };
        if out.is_empty() {
            // (The table may have changed since the statement was prepared.)
            out = host::answer(row.columns().iter().map(|c| (c.name(), c.type_().oid(), c.type_().name())));
        }
        let was = out.len();
        for i in 0..row.len() {
            host::push(&mut out, row.try_get::<_, Option<Raw>>(i).map_err(|e| (err(e), true))?.map(|r| r.0));
        }
        if out.len() > MAX_ANSWER {
            if n == 0 {
                return Err((too_large(), true));
            }
            // ponytail: rows much bigger than those before them. The rest of
            // this `FETCH` waits on the connection, so here the app's time
            // does count.
            out.truncate(was);
            open.held = Some(row);
            return Ok((out, true));
        }
        n += 1;
        if let Some(cur) = &mut open.cursor {
            (cur.got, cur.all, cur.bytes) = (cur.got + 1, cur.all + 1, cur.bytes + out.len() - was);
        }
    }
    if out.is_empty() {
        out = host::answer(open.cols.columns().iter().map(|c| (c.name(), c.type_().oid(), c.type_().name())));
    }
    let Some(cur) = &mut open.cursor else { return Ok((out, false)) };
    let more = cur.got == cur.n;
    if cur.got > 0 {
        cur.n = (PAGE / (cur.bytes / cur.got).max(1)).clamp(1, cur.n * MORE);
        if let Some(s) = stmts.all.get_mut(&cur.key) {
            s.1 = cur.n;
        }
    }
    (cur.got, cur.bytes) = (0, 0);
    open.rows = None;
    Ok((out, more))
}

/// The most times a prepare may wait on the server. The client asks it what
/// each type it doesn't know is made of, and what those are, one inside the
/// other: a server that made them up as it goes would have it use up the
/// thread's stack, and that ends the node. (Three waits a type, at most.)
const MAX_WAITS: usize = 2000;
/// The client remembers types for as long as it's connected, so the next
/// statement's could be made of the last one's, and so on, a few at a time.
/// After this many waits it's made to forget them.
const FORGET: usize = 100;
/// Room on a member's thread for that many, one inside the other
/// (`types_without_end` is the test).
pub const STACK: usize = 16 << 20;

async fn prepare(c: &Client, waits: &mut usize, q: &str, oids: &[u32]) -> Result<Statement, Error> {
    // Only its number goes to the server.
    let types: Vec<Type> = oids.iter().map(|&o| Type::new(String::new(), o, Kind::Simple, String::new())).collect();
    few_waits(c, waits, c.prepare_typed(q, &types)).await
}

/// `waits`: the connection's, since it last forgot its types.
async fn few_waits<T>(c: &Client, waits: &mut usize, work: impl Future<Output = Result<T, tokio_postgres::Error>>) -> Result<T, Error> {
    let mut work = std::pin::pin!(work);
    if *waits > FORGET {
        c.clear_type_cache();
        *waits = 0;
    }
    let most = *waits + MAX_WAITS;
    std::future::poll_fn(|cx| {
        *waits += 1;
        if *waits > most {
            return std::task::Poll::Ready(Err(said("the statement has too many types of the database's own")));
        }
        work.as_mut().poll(cx).map_err(err)
    })
    .await
}

/// A parameter, as it goes to Postgres.
#[derive(Clone)]
struct Arg<'a> {
    v: Option<Cow<'a, [u8]>>,
    format: Format,
}

/// (Not its value: this could end up in a log.)
impl std::fmt::Debug for Arg<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{:?} bytes", self.v.as_ref().map(|v| v.len()))
    }
}

impl ToSql for Arg<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Result<IsNull, Boxed> {
        let Some(v) = &self.v else { return Ok(IsNull::Yes) };
        out.extend_from_slice(v);
        Ok(IsNull::No)
    }
    fn accepts(_: &Type) -> bool {
        true
    }
    fn encode_format(&self, _: &Type) -> Format {
        self.format
    }
    fn to_sql_checked(&self, t: &Type, out: &mut BytesMut) -> Result<IsNull, Boxed> {
        self.to_sql(t, out)
    }
}

/// A value, as Postgres sent it.
struct Raw<'a>(&'a [u8]);

impl<'a> FromSql<'a> for Raw<'a> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Raw<'a>, Boxed> {
        Ok(Raw(raw))
    }
    fn accepts(_: &Type) -> bool {
        true
    }
}

/// A statement's rows, written out as each one comes: past `MAX_ANSWER` none
/// is kept, and the rest are only read, so the connection stays in step (or
/// with `cut`, not read, and it isn't: the error says so).
async fn rows(c: &Client, stmt: &Statement, args: &[Arg<'_>], binary: bool, cut: bool) -> Result<Result<Vec<u8>, (Error, bool)>, tokio_postgres::Error> {
    use futures_util::TryStreamExt;
    let mut all = std::pin::pin!(c.query_raw(stmt, args).await?);
    let cols = stmt.columns();
    let mut out = if binary { host::answer(cols.iter().map(|c| (c.name(), c.type_().oid(), c.type_().name()))) } else { vec![] };
    let (mut n, mut bad) = (0u64, None);
    while let Some(row) = all.try_next().await? {
        if bad.is_some() || cols.is_empty() {
            continue;
        }
        n += 1;
        if !binary {
            out.extend(if n == 1 { &b"["[..] } else { b",[" });
        }
        for (i, col) in cols.iter().enumerate() {
            let v = row.try_get::<_, Option<Raw>>(i)?.map(|r| r.0);
            let done = if binary {
                host::push(&mut out, v);
                Ok(())
            } else {
                if i > 0 {
                    out.push(b',');
                }
                column(&mut out, col.type_(), v).map_err(|e| e.unwrap_or_else(|| said(format!("column {} is {}, which we can't read yet: cast it to text", i + 1, col.type_()))))
            };
            let big = out.len() > MAX_ANSWER;
            bad = done.err().or_else(|| big.then(too_large));
            if big && cut {
                return Ok(Err((too_large(), true)));
            }
            if bad.is_some() {
                out = vec![];
                break;
            }
        }
        if !binary && bad.is_none() {
            out.push(b']');
        }
    }
    if let Some(e) = bad {
        return Ok(Err((e, false)));
    }
    let changed = all.rows_affected().unwrap_or(0);
    if binary {
        host::changes(&mut out, changed);
    } else {
        let head = format!("{{\"changes\":{},\"rows\":[", if cols.is_empty() { changed } else { n });
        out.splice(0..0, head.into_bytes());
        out.extend(b"]}");
    }
    Ok(if out.len() > MAX_ANSWER { Err((too_large(), false)) } else { Ok(out) })
}

/// What a domain is a domain of.
fn base(mut t: &Type) -> &Type {
    while let Kind::Domain(of) = t.kind() {
        t = of;
    }
    t
}

/// A JSON parameter, as the text Postgres reads for the type the statement
/// wants.
fn param(n: usize, t: &Type, raw: &RawValue) -> Result<Option<String>, Error> {
    let bad = || said(format!("parameter ${n} is {t}: can't use {}", short(raw.get())));
    let t = base(t);
    // As it's written: parsed, a big number in it would lose its end.
    if matches!(*t, Type::JSON | Type::JSONB) {
        return Ok(Some(raw.get().to_string()).filter(|s| s != "null"));
    }
    let v: Json = serde_json::from_str(raw.get()).map_err(|_| bad())?;
    if v.is_null() {
        return Ok(None);
    }
    let whole = |v: &Json| v.as_i64().or_else(|| v.as_str()?.parse().ok());
    Ok(Some(match *t {
        Type::BOOL => v.as_bool().ok_or_else(bad)?.to_string(),
        Type::INT2 => i16::try_from(whole(&v).ok_or_else(bad)?).map_err(|_| bad())?.to_string(),
        Type::INT4 => i32::try_from(whole(&v).ok_or_else(bad)?).map_err(|_| bad())?.to_string(),
        Type::INT8 => whole(&v).ok_or_else(bad)?.to_string(),
        // (`NaN`, `Infinity`, and `-Infinity` are strings.)
        Type::FLOAT4 | Type::FLOAT8 => v.as_f64().or_else(|| v.as_str()?.parse().ok()).ok_or_else(bad)?.to_string(),
        Type::NUMERIC if v.is_number() => raw.get().to_string(),
        Type::BYTEA if v.is_object() => hex(&v).ok_or_else(bad)?,
        _ => match (&v, t.kind()) {
            (Json::String(s), _) => s.clone(),
            (Json::Array(_), Kind::Array(of)) => {
                let mut out = String::new();
                array(&mut out, base(of), raw, 0).ok_or_else(bad)?;
                out
            }
            _ => v.to_string(),
        },
    }))
}

/// A value for an error's message.
fn short(s: &str) -> String {
    if s.len() <= 200 { s.into() } else { s.chars().take(200).chain("...".chars()).collect() }
}

/// `{"b64": "..."}` as a bytea's text.
fn hex(v: &Json) -> Option<String> {
    let b = crate::ws::unbase64(v["b64"].as_str()?)?;
    Some(b.iter().fold("\\x".to_string(), |s, x| s + &format!("{x:02x}")))
}

/// A JSON array as an array's text: `{1,NULL,"a \"b\""}`.
fn array(out: &mut String, of: &Type, raw: &RawValue, depth: usize) -> Option<()> {
    // Six deep is Postgres's own limit.
    let all: Vec<&RawValue> = serde_json::from_str(raw.get()).ok().filter(|_| depth < 6)?;
    let json = matches!(*of, Type::JSON | Type::JSONB);
    out.push('{');
    for (i, r) in all.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let s = r.get();
        match s.as_bytes().first()? {
            b'n' => out.push_str("NULL"),
            b'[' if !json => array(out, of, r, depth + 1)?,
            b'"' | b'{' | b'[' => {
                let text = if json {
                    s.to_string()
                } else if s.starts_with('"') {
                    serde_json::from_str(s).ok()?
                } else {
                    hex(&serde_json::from_str(s).ok()?).filter(|_| *of == Type::BYTEA)?
                };
                out.push('"');
                for c in text.chars() {
                    if matches!(c, '"' | '\\') {
                        out.push('\\');
                    }
                    out.push(c);
                }
                out.push('"');
            }
            _ => out.push_str(s),
        }
    }
    out.push('}');
    Some(())
}

/// A value of type `t`, as JSON, onto `out`. The error is `None` for a type
/// there's no JSON for yet.
pub fn column(out: &mut Vec<u8>, t: &Type, v: Option<&[u8]>) -> Result<(), Option<Error>> {
    let t = base(t);
    let Some(b) = v.filter(|_| *t != Type::VOID) else {
        out.extend(b"null");
        return Ok(());
    };
    let bad = || Some(said(format!("the database sent a {t} that isn't one")));
    macro_rules! num {
        ($n:ty) => { <$n>::from_be_bytes(b.try_into().map_err(|_| bad())?) };
    }
    let mut float = |f: f64| match f {
        f if f.is_nan() => out.extend(b"\"NaN\""),
        f if f.is_infinite() => out.extend(if f > 0.0 { &b"\"Infinity\""[..] } else { b"\"-Infinity\"" }),
        f => out.extend(json!(f).to_string().bytes()),
    };
    match *t {
        Type::BOOL => out.extend(if b == [0] { &b"false"[..] } else { b"true" }),
        Type::INT2 => out.extend(num!(i16).to_string().bytes()),
        Type::INT4 => out.extend(num!(i32).to_string().bytes()),
        Type::INT8 => out.extend(num!(i64).to_string().bytes()),
        Type::OID => out.extend(num!(u32).to_string().bytes()),
        Type::FLOAT4 => float(num!(f32) as f64),
        Type::FLOAT8 => float(num!(f64)),
        // As it's written there, big numbers and all.
        Type::JSON | Type::JSONB => {
            let b = if *t == Type::JSONB { b.strip_prefix(&[1]).ok_or_else(bad)? } else { b };
            std::str::from_utf8(b).ok().and_then(|s| serde_json::from_str::<serde::de::IgnoredAny>(s).ok()).ok_or_else(bad)?;
            out.extend(b);
        }
        Type::NUMERIC => quote(out, &bin::numeric(b).ok_or_else(bad)?),
        Type::BYTEA => out.extend(format!("{{\"b64\":\"{}\"}}", crate::ws::base64(b)).bytes()),
        Type::UUID => {
            let h = format!("{:032x}", num!(u128));
            quote(out, &format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]));
        }
        Type::DATE => quote(out, &match num!(i32) {
            i32::MAX => "infinity".into(),
            i32::MIN => "-infinity".into(),
            d => date(d as i64 + EPOCH_DAY, ""),
        }),
        Type::TIME => quote(out, &Some(num!(i64)).filter(|us| (0..=DAY_US).contains(us)).map(time).ok_or_else(bad)?),
        Type::TIMESTAMP | Type::TIMESTAMPTZ => quote(out, &match num!(i64) {
            i64::MAX => "infinity".into(),
            i64::MIN => "-infinity".into(),
            us => date(us.div_euclid(DAY_US) + EPOCH_DAY, &format!("T{}{}", time(us.rem_euclid(DAY_US)), if *t == Type::TIMESTAMPTZ { "Z" } else { "" })),
        }),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => quote(out, std::str::from_utf8(b).map_err(|_| bad())?),
        _ => match (t.kind(), t.name()) {
            (Kind::Enum(_), _) | (Kind::Simple, "citext") => quote(out, std::str::from_utf8(b).map_err(|_| bad())?),
            (Kind::Array(of), _) => {
                let a = bin::Array::read(b).ok_or_else(bad)?;
                nest(out, of, &a.dims, &mut a.values.into_iter())?;
            }
            (Kind::Simple, "vector") => {
                out.push(b'[');
                for (i, x) in bin::vector(b).ok_or_else(bad)?.enumerate() {
                    out.extend(if i > 0 { "," } else { "" }.bytes());
                    out.extend(serde_json::to_string(&x).unwrap_or_default().bytes());
                }
                out.push(b']');
            }
            _ => return Err(None),
        },
    }
    Ok(())
}

/// An array's values, a JSON array for each of its dimensions.
fn nest<'a>(out: &mut Vec<u8>, of: &Type, dims: &[usize], values: &mut impl Iterator<Item = Option<&'a [u8]>>) -> Result<(), Option<Error>> {
    out.push(b'[');
    for i in 0..dims.first().copied().unwrap_or(0) {
        if i > 0 {
            out.push(b',');
        }
        // A few bytes there can be many here.
        if out.len() > MAX_ANSWER {
            return Err(Some(too_large()));
        }
        match dims {
            [_] => column(out, of, values.next().flatten())?,
            _ => nest(out, of, &dims[1..], values)?,
        }
    }
    out.push(b']');
    Ok(())
}

fn quote(out: &mut Vec<u8>, s: &str) {
    let _ = serde_json::to_writer(out, s);
}

/// 2000-01-01, where Postgres counts from.
const EPOCH_DAY: i64 = 10_957;
const DAY_US: i64 = 86_400_000_000;

/// A day since 1970, and its time, as Postgres reads them back (a year before
/// 1 ends in `BC`).
fn date(day: i64, time: &str) -> String {
    let (y, m, d) = crate::cron::civil(day);
    let (y, bc) = if y > 0 { (y, "") } else { (1 - y, " BC") };
    format!("{y:04}-{m:02}-{d:02}{time}{bc}")
}

fn time(us: i64) -> String {
    let s = us / 1_000_000;
    let t = format!("{:02}:{:02}:{:02}.{:06}", s / 3600, s / 60 % 60, s % 60, us % 1_000_000);
    t.trim_end_matches('0').trim_end_matches('.').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use combd_sdk::pg::{Numeric, Param, Rows, Timestamptz, ToPg};
    use std::io::{Read, Write};

    struct Db {
        rt: tokio::runtime::Runtime,
        c: Client,
        stmts: Stmts,
    }

    impl Db {
        /// `None`: the variable isn't set, so there's nothing to test on.
        fn new(var: &str) -> Option<Db> {
            let Ok(url) = std::env::var(var) else {
                eprintln!("skipping: set {var} to a Postgres URL");
                return None;
            };
            Some(Db::at(&url).unwrap())
        }
        fn at(url: &str) -> Result<Db, tokio_postgres::Error> {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let c = crate::pg::connect(&rt, &url.parse().unwrap(), &crate::s3::tls_config())?.0;
            Ok(Db { rt, c, stmts: Stmts::default() })
        }
        fn run(&mut self, req: &[u8]) -> Vec<u8> {
            self.rt.block_on(run(&self.c, &mut self.stmts, req, true))
        }
        fn bin(&mut self, q: &str, p: &[Param]) -> Result<Rows, Error> {
            host::told(self.run(&host::ask("", q, p)))
        }
        /// Its answer, or its error, as JSON.
        fn json(&mut self, q: &str, p: Json) -> Json {
            serde_json::from_slice(&self.run(json!({ "q": q, "p": p }).to_string().as_bytes())).unwrap()
        }
        fn one(&mut self, q: &str, p: Json) -> Json {
            let v = self.json(q, p);
            assert!(v["error"].is_null(), "{q}: {v}");
            v["rows"][0][0].clone()
        }
    }

    /// Each value out of Postgres and back into it: the same value there, in
    /// its own bytes and in JSON.
    fn round_trips(db: &mut Db, all: &[(&str, &[&str])], json_too: bool) {
        for (t, values) in all {
            for v in *values {
                let want = format!("'{}'::{t}", v.replace('\'', "''"));
                let q = format!("SELECT {want}, NULL::{t}");
                let same = format!("SELECT ($1::{t})::text = ({want})::text, $1 IS NOT NULL");
                let r = db.bin(&q, &[]).unwrap_or_else(|e| panic!("{q}: {e}"));
                assert_eq!(r.raw(0, 1), None);
                for oid in [r.columns[0].oid, 0] {
                    let p = Param { oid, bytes: r.raw(0, 0).map(<[u8]>::to_vec) };
                    let back = db.bin(&same, &[p]).unwrap_or_else(|e| panic!("{same}: {e}"));
                    assert_eq!((back.get(0, 0), back.get(0, 1)), (Ok(true), Ok(true)), "{want} in binary, as {oid}");
                }
                if json_too {
                    // (Its text as it is: read here, a big number would be cut.)
                    let j = String::from_utf8(db.run(json!({ "q": q }).to_string().as_bytes())).unwrap();
                    let v = j.strip_prefix("{\"changes\":1,\"rows\":[[").and_then(|j| j.strip_suffix(",null]]}")).unwrap_or_else(|| panic!("{q}: {j}"));
                    let back = db.run(format!("{{\"q\":{},\"p\":[{v}]}}", json!(same)).as_bytes());
                    assert_eq!(String::from_utf8(back).unwrap(), "{\"changes\":1,\"rows\":[[true,true]]}", "{want} as {v}");
                }
            }
        }
    }

    #[test]
    fn every_type_goes_both_ways() {
        let Some(mut db) = Db::new("COMBD_PG_TEST") else { return };
        db.c.batch_execute_now(&db.rt, "CREATE TYPE pg_temp.mood AS ENUM ('sad', 'so \"so\"'); CREATE DOMAIN pg_temp.cents AS int8 CHECK (VALUE >= 0); CREATE DOMAIN pg_temp.dear AS pg_temp.cents");
        let both: &[(&str, &[&str])] = &[
            ("bool", &["t", "f"]),
            ("int2", &["-32768", "32767"]),
            ("int4", &["-2147483648", "0"]),
            ("int8", &["9007199254740993", "-9223372036854775808", "9223372036854775807"]),
            ("oid", &["4294967295"]),
            ("float4", &["1.1", "-0", "NaN", "Infinity", "-Infinity", "1e-40"]),
            ("float8", &["0.1", "1e308", "5e-324", "NaN", "Infinity", "-Infinity"]),
            ("numeric", &["0", "0.00", "12.50", "-0.00012345", "123456789012345678901234567890.123456789", "100000000", "NaN", "Infinity", "-Infinity", "1e40", "1e-30"]),
            ("text", &["", "h\u{e9}llo \"q\" \\ \n", "NULL"]),
            ("varchar(9)", &["abc"]),
            ("char(4)", &["ab"]),
            ("name", &["abc"]),
            ("json", &["{\"b\": 123456789012345678901234567890, \"a\": [1.10, null]}", "\"s\"", "3"]),
            ("jsonb", &["{\"a\": 123456789012345678901234567890.5}", "[]"]),
            ("bytea", &["", "\\x00ff5c22"]),
            ("uuid", &["a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"]),
            ("date", &["2026-12-25", "0044-03-15 BC", "0001-01-01", "99999-12-31", "infinity", "-infinity", "2000-02-29"]),
            ("time", &["00:00", "23:59:59.999999", "24:00", "07:05:00.5"]),
            ("timestamp", &["2026-12-25 19:23:00.123456", "1969-12-31 23:59:59.999999", "0044-03-15 12:00 BC", "294276-12-31 23:59:59", "infinity", "-infinity"]),
            ("timestamptz", &["2026-12-25 19:23:00.123456+02", "1970-01-01 00:00Z", "infinity", "-infinity"]),
            ("int8[]", &["{}", "{1,NULL,9007199254740993}", "{{1,2},{3,NULL}}", "{{{1}}}"]),
            ("text[]", &["{\"\",NULL,\"NULL\",\"a \\\"b\\\" \\\\ {,}\"}"]),
            ("bool[]", &["{t,NULL,f}"]),
            ("float8[]", &["{NaN,Infinity,1.5}"]),
            ("numeric[]", &["{1.10,NaN}"]),
            ("bytea[]", &["{\"\\\\x00ff\",NULL}"]),
            ("uuid[]", &["{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}"]),
            ("timestamptz[]", &["{\"2026-12-25 19:23:00.000001Z\",NULL}"]),
            ("jsonb[]", &["{\"[1, [2]]\",NULL,\"{\\\"a\\\": 1.10}\",\"\\\"s\\\"\"}"]),
            ("pg_temp.mood", &["sad", "so \"so\""]),
            ("pg_temp.mood[]", &["{sad,NULL,\"so \\\"so\\\"\"}"]),
            ("pg_temp.cents", &["9007199254740993"]),
            ("pg_temp.dear", &["7"]),
            ("pg_temp.cents[]", &["{1,NULL}"]),
        ];
        round_trips(&mut db, both, true);
        // What JSON has no words for yet goes through all the same.
        round_trips(&mut db, &[("interval", &["1 mon 2 days 03:04:05.000006"]), ("inet", &["10.0.0.0/8", "::1"]), ("int4range", &["[1,5)", "empty"]), ("timetz", &["12:00+02"]), ("point", &["(1,2)"]), ("bit(3)", &["101"])], false);
        let e = db.json("SELECT '1 day'::interval", json!([]));
        assert_eq!(e["error"], "column 1 is interval, which we can't read yet: cast it to text");
        // A row type of the database's own, and a type's name with it.
        let r = db.bin("SELECT 'sad'::pg_temp.mood, ARRAY['sad'::pg_temp.mood], ROW(1, 'a')", &[]).unwrap();
        assert_eq!(r.columns.iter().map(|c| &c.type_name[..]).collect::<Vec<_>>(), ["mood", "_mood", "record"]);
        assert_eq!((r.get(0, 0), r.get(0, 1)), (Ok("sad"), Ok(vec!["sad"])));
    }

    /// `COMBD_PGVECTOR_TEST`: one with pgvector.
    #[test]
    fn vectors_go_both_ways() {
        let Some(mut db) = Db::new("COMBD_PGVECTOR_TEST") else { return };
        db.c.batch_execute_now(&db.rt, "CREATE EXTENSION IF NOT EXISTS vector");
        round_trips(&mut db, &[("vector", &["[1,-2.5,0.1]"])], true);
        round_trips(&mut db, &[("vector[]", &["{\"[1,2]\",NULL}"]), ("halfvec", &["[1,0.5]"]), ("sparsevec", &["{1:1.5,3:2}/5"])], false);
        let v = bin::Vector((0..1536).map(|i| i as f32 / 7.0).collect());
        let r = db.bin("SELECT $1::vector, $1::vector <-> $1::vector", &[v.clone().into()]).unwrap();
        assert_eq!((r.get(0, 0), r.get(0, 1)), (Ok(v), Ok(0f64)));
        assert_eq!(db.one("SELECT '[1,0.1]'::vector", json!([])), json!([1.0, 0.1]));
    }

    /// Rust's values, as Postgres understands them (not only as this reads
    /// them back), and in JSON, as they're written.
    #[test]
    fn values_mean_the_same_there() {
        let Some(mut db) = Db::new("COMBD_PG_TEST") else { return };
        let says = |db: &mut Db, t: &str, p: Param| db.bin(&format!("SELECT $1::{t}::text"), &[p]).unwrap().get::<Option<String>>(0, 0).unwrap();
        db.c.batch_execute_now(&db.rt, "SET timezone = 'UTC'");
        for (t, p, want) in [
            ("int8", i64::MIN.into(), "-9223372036854775808"),
            ("float8", f64::NEG_INFINITY.into(), "-Infinity"),
            ("numeric", Numeric::new("-12345678901234567890.00010").unwrap().into(), "-12345678901234567890.00010"),
            ("numeric", Numeric::new("0.00001234").unwrap().into(), "0.00001234"),
            ("numeric", Numeric::new("-0").unwrap().into(), "0"),
            ("timestamptz", Timestamptz(1_766_690_580_123_456).into(), "2025-12-25 19:23:00.123456+00"),
            ("timestamptz", Timestamptz(i64::MAX).into(), "infinity"),
            ("timestamp", bin::Timestamp(-1).into(), "1969-12-31 23:59:59.999999"),
            ("uuid", [0xabu8; 16].into(), "abababab-abab-abab-abab-abababababab"),
            ("bytea", vec![0u8, 255].into(), "\\x00ff"),
            ("jsonb", json!({ "a": [1, null] }).into(), "{\"a\": [1, null]}"),
            ("int4[]", vec![Some(1i32), None].into(), "{1,NULL}"),
            ("text[]", vec!["a,b", ""].into(), "{\"a,b\",\"\"}"),
            ("text[]", Vec::<String>::new().into(), "{}"),
        ] {
            assert_eq!(says(&mut db, t, p).as_deref(), Some(want), "{t}");
        }
        assert_eq!(says(&mut db, "int8", None::<i64>.into()), None);
        for (q, want) in [
            ("SELECT 9007199254740993", json!(9007199254740993i64)),
            ("SELECT 12.50", json!("12.50")),
            ("SELECT 'NaN'::float8", json!("NaN")),
            ("SELECT '-Infinity'::float4", json!("-Infinity")),
            ("SELECT 1.5::float4", json!(1.5)),
            ("SELECT '2026-12-25 19:23:00.120'::timestamp", json!("2026-12-25T19:23:00.12")),
            ("SELECT '2026-12-25 19:23:00+02'::timestamptz", json!("2026-12-25T17:23:00Z")),
            ("SELECT '0044-03-15 12:00Z BC'::timestamptz", json!("0044-03-15T12:00:00Z BC")),
            ("SELECT 'a0eebc999c0b4ef8bb6d6bb9bd380a11'::uuid", json!("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11")),
            ("SELECT '\\x00ff'::bytea", json!({ "b64": "AP8=" })),
            ("SELECT ARRAY[[1,NULL],[3,4]]", json!([[1, null], [3, 4]])),
        ] {
            assert_eq!(db.one(q, json!([])), want, "{q}");
        }
        // Parameters in the words other languages have for them.
        for (q, p, want) in [
            ("SELECT $1::int8", json!("9007199254740993"), "9007199254740993"),
            ("SELECT $1::numeric", json!(1.5), "1.5"),
            ("SELECT $1::float8", json!("-inf"), "-Infinity"),
            ("SELECT $1::int4[]", json!([1, null]), "{1,NULL}"),
            ("SELECT $1::int4[]", json!("{1,2}"), "{1,2}"),
            ("SELECT $1::inet", json!("10.0.0.1"), "10.0.0.1/32"),
            ("SELECT $1::text", json!(1.0), "1.0"),
            ("SELECT $1::text", json!({ "a": 1 }), "{\"a\":1}"),
        ] {
            assert_eq!(db.one(&format!("SELECT ({})::text", &q[7..]), json!([p])), want, "{q}");
        }
        // Numbers a double can't hold stay whole both ways.
        let big = "{\"n\": 123456789012345678901234567890.5}";
        let ask = |v: &str, t: &str| format!("{{\"q\":\"SELECT $1::{t}\",\"p\":[{v}]}}");
        assert_eq!(db.run(ask(big, "jsonb").as_bytes()), format!("{{\"changes\":1,\"rows\":[[{big}]]}}").as_bytes());
        assert_eq!(db.run(ask("123456789012345678901234567890.5", "numeric").as_bytes()), b"{\"changes\":1,\"rows\":[[\"123456789012345678901234567890.5\"]]}");
    }

    /// What a cell made before this sends, and the bytes it gets.
    #[test]
    fn a_cell_from_before_sees_no_change() {
        let Some(mut db) = Db::new("COMBD_PG_TEST") else { return };
        for (req, want) in [
            ("{\"db\":\"main\",\"q\":\"SELECT 1, 'a\\\"b', true, null, 1.5::float8, 1.1::float4, '{\\\"a\\\":1}'::jsonb\"}", "{\"changes\":1,\"rows\":[[1,\"a\\\"b\",true,null,1.5,1.100000023841858,{\"a\": 1}]]}"),
            ("{\"q\":\"SELECT generate_series(1,3)\",\"p\":null}", "{\"changes\":3,\"rows\":[[1],[2],[3]]}"),
            ("{\"q\":\"SELECT 1 WHERE false\"}", "{\"changes\":0,\"rows\":[]}"),
            ("{\"q\":\"BEGIN\"}", "{\"changes\":0,\"rows\":[]}"),
            ("{\"q\":\"CREATE TEMP TABLE old (k int) ON COMMIT DROP\"}", "{\"changes\":0,\"rows\":[]}"),
            ("{\"q\":\"INSERT INTO old VALUES ($1), ($2)\",\"p\":[1,2]}", "{\"changes\":2,\"rows\":[]}"),
            ("{\"q\":\"COMMIT\"}", "{\"changes\":0,\"rows\":[]}"),
            ("{\"q\":\"SELECT $1::int4\",\"p\":[\"x\"]}", "{\"code\":null,\"error\":\"parameter $1 is int4: can't use \\\"x\\\"\"}"),
            ("{\"q\":\"SELECT 1\",\"p\":[1]}", "{\"code\":null,\"error\":\"the statement takes 0 parameters, got 1\"}"),
            ("{\"q\":\"SELECT 1\",\"p\":1}", "{\"code\":null,\"error\":\"p must be an array\"}"),
            ("{}", "{\"code\":null,\"error\":\"missing q\"}"),
        ] {
            assert_eq!(String::from_utf8(db.run(req.as_bytes())).unwrap(), want, "{req}");
        }
        // And this format, on a node from before it.
        for (old, said) in [(&b"\x01\0\0"[..], "bad request: expected value at line 1 column 1")] {
            assert_eq!(serde_json::from_slice::<Json>(old).map_err(|e| format!("bad request: {e}")).unwrap_err(), said);
        }
    }

    /// The types an app gives are part of the statement: the same words with
    /// others are prepared apart.
    #[test]
    fn a_statement_is_cached_with_its_types() {
        let Some(mut db) = Db::new("COMBD_PG_TEST") else { return };
        db.c.batch_execute_now(&db.rt, "CREATE TEMP TABLE n (v int8)");
        let q = "INSERT INTO n VALUES ($1) RETURNING v";
        // Four bytes, where eight go: said to be four, Postgres widens them.
        for _ in 0..2 {
            assert_eq!(db.bin(q, &[7i32.into()]).unwrap().get(0, 0), Ok(7i64));
            assert_eq!(db.bin(q, &[(1i64 << 40).into()]).unwrap().get(0, 0), Ok(1i64 << 40));
            assert_eq!(db.bin(q, &[9i16.into()]).unwrap().get(0, 0), Ok(9i64));
        }
        assert_eq!(db.stmts.all.len(), 3);
        // Not said: refused, not read as something else.
        let e = db.bin(q, &[Param { oid: 0, bytes: 7i32.to_pg() }]).unwrap_err();
        assert_eq!(e.code.as_deref(), Some("08P01"), "{e:?}");
        assert_eq!(db.bin(q, &["7".into()]).unwrap_err().code.as_deref(), Some("42804"));
        assert_eq!(db.one("SELECT count(*) FROM n", json!([])), 6);
        // One gone stale is prepared again, with its types.
        db.c.batch_execute_now(&db.rt, "DEALLOCATE ALL");
        assert_eq!(db.bin(q, &[7i32.into()]).unwrap().get(0, 0), Ok(7i64));
        assert_eq!(db.bin("UPDATE n SET v = 0", &[]).unwrap().changes, 7);
        assert!(db.bin("SELECT $1::int8", &[]).unwrap_err().message.contains("takes 1 parameters, got 0"));
        assert_eq!(host::told(db.run(&[1, 2, 3])).unwrap_err().message, "bad request");
    }

    #[test]
    fn describes_scripts_and_pages() {
        let Some(mut db) = Db::new("COMBD_PG_TEST") else { return };
        let mut ask = |kind, q: &str, p: &[Param]| host::told(db.run(&host::asks(kind, q, p)));
        // A script: an answer each, all or nothing.
        let r = ask(host::SCRIPT, "CREATE TEMP TABLE t (id int, note text); INSERT INTO t VALUES (1, 'a;b'), (2, NULL); SELECT * FROM t; ;", &[]).unwrap();
        let each: Vec<Rows> = (0..r.len()).map(|i| host::told(r.raw(i, 0).unwrap().to_vec()).unwrap()).collect();
        assert_eq!(each.iter().map(|r| (r.changes, r.columns.len(), r.len())).collect::<Vec<_>>(), [(0, 0, 0), (2, 0, 0), (2, 2, 2)]);
        assert_eq!((each[2].raw(0, 1), each[2].raw(1, 0), each[2].raw(1, 1)), (Some(&b"a;b"[..]), Some(&b"2"[..]), None));
        assert_eq!(ask(host::SCRIPT, "DELETE FROM t; SELECT 1/0", &[]).unwrap_err().code.as_deref(), Some("22012"));
        assert_eq!(ask(host::RUN, "SELECT count(*) FROM t", &[]).unwrap().get(0, 0), Ok(2i64));
        // What a statement takes and gives, and nothing run.
        let q = "INSERT INTO t VALUES ($1, $2) RETURNING id, note";
        let what = |r: &Rows| (r.changes, r.len(), r.columns.iter().map(|c| (c.name.clone(), c.oid)).collect::<Vec<_>>());
        let col = |n: &str, o| (n.to_string(), o);
        assert_eq!(what(&ask(host::DESCRIBE, q, &[]).unwrap()), (2, 0, vec![col("", 23), col("", 25), col("id", 23), col("note", 25)]));
        assert_eq!(ask(host::RUN, "SELECT count(*) FROM t", &[]).unwrap().get(0, 0), Ok(2i64));
        // It isn't answered from before the table changed.
        assert_eq!(ask(host::DESCRIBE, "SELECT * FROM t", &[]).unwrap().columns.len(), 2);
        ask(host::RUN, "ALTER TABLE t ADD at date", &[]).unwrap();
        assert_eq!(ask(host::DESCRIBE, "SELECT * FROM t", &[]).unwrap().columns.len(), 3);
        // Pages: 40 MB of rows, over the limit for one answer.
        let q = "SELECT i, repeat('x', 100000) FROM generate_series(1, $1) i";
        let mut r = ask(host::PAGES, q, &[400i32.into()]).unwrap();
        let (mut n, mut pages) = (0, 1);
        loop {
            for i in 0..r.len() {
                n += 1;
                assert_eq!(r.get(i, 0), Ok(n));
            }
            if !r.more {
                break;
            }
            r = ask(host::NEXT, "", &[]).unwrap();
            pages += 1;
        }
        assert_eq!((n, r.changes), (400, 400));
        assert!((30..60).contains(&pages), "{pages}");
        assert!(ask(host::NEXT, "", &[]).unwrap_err().message.contains("no result is open"));
        // Left half-read, the next statement still gets its own answer.
        assert!(ask(host::PAGES, q, &[100i32.into()]).unwrap().more);
        assert_eq!(ask(host::RUN, "SELECT 7", &[]).unwrap().get(0, 0), Ok(7));
        assert!(ask(host::NEXT, "", &[]).is_err());
        // An error on a later page is that, and ends it.
        assert!(ask(host::PAGES, "SELECT 100 / (300 - i), repeat('x', 10000) FROM generate_series(1, 300) i", &[]).unwrap().more);
        let e = std::iter::repeat_with(|| ask(host::NEXT, "", &[])).find_map(Result::err).unwrap();
        assert_eq!(e.code.as_deref(), Some("22012"));
        assert_eq!(ask(host::PAGES, "SELECT repeat('x', 17000000)", &[]), Err(too_large()));
        assert!(ask(9, "SELECT 1", &[]).unwrap_err().message.contains("no request 9"));
        // Off a session, only a description.
        for (kind, ok) in [(host::DESCRIBE, true), (host::SCRIPT, false), (host::PAGES, false), (host::NEXT, false)] {
            let b = db.rt.block_on(run(&db.c, &mut db.stmts, &host::asks(kind, "SELECT 1", &[]), false));
            assert_eq!(host::told(b).is_ok(), ok, "{kind}");
        }
    }

    /// The time an app takes over a page isn't its statement's, and a slow
    /// statement still ends.
    #[test]
    fn a_page_can_be_read_slowly() {
        let Some(mut db) = Db::new("COMBD_PG_TEST") else { return };
        db.c.batch_execute_now(&db.rt, "SET statement_timeout = 500; CREATE TEMP TABLE w (id int)");
        let mut ask = |kind, q: &str, p: &[Param]| host::told(db.run(&host::asks(kind, q, p)));
        // All of `q`'s rows, with a wait in the middle.
        let slowly = |ask: &mut dyn FnMut(u8, &str, &[Param]) -> Result<Rows, Error>, q: &str| {
            let mut r = ask(host::PAGES, q, &[])?;
            let (mut n, mut page) = (r.len(), 0);
            while r.more {
                if [1, 5].contains(&page) {
                    std::thread::sleep(std::time::Duration::from_millis(800));
                }
                r = ask(host::NEXT, "", &[])?;
                (n, page) = (n + r.len(), page + 1);
            }
            assert_eq!(r.changes, n as u64, "{q}");
            Ok::<_, Error>(n)
        };
        let big = "SELECT i, repeat('x', 100000) FROM generate_series(1, 400) i";
        let huge = "-- a note\n(WITH a AS (SELECT 1) SELECT repeat('x', 7000000) FROM generate_series(1, 6));";
        // In a transaction, and in none.
        for (begin, end) in [("BEGIN", "COMMIT"), ("SELECT 1", "SELECT 1")] {
            ask(host::RUN, begin, &[]).unwrap();
            for (q, n) in [(big, 400), (big, 400), (huge, 6), ("SELECT 1 WHERE false", 0), ("VALUES (1), (2)", 2), ("TABLE w", 0)] {
                assert_eq!(slowly(&mut ask, q), Ok(n), "{q}");
            }
            // One that writes has no cursor, but up to a whole answer's worth
            // is read at once.
            assert_eq!(slowly(&mut ask, "INSERT INTO w SELECT 1 FROM generate_series(1, 100) RETURNING id, repeat('x', 100000)"), Ok(100));
            ask(host::RUN, "DELETE FROM w", &[]).unwrap();
            let slow = "SELECT i, pg_sleep(0.02) FROM generate_series(1, 1000) i";
            assert_eq!(slowly(&mut ask, slow).unwrap_err().code.as_deref(), Some("57014"));
            ask(host::RUN, if end == "COMMIT" { "ROLLBACK" } else { end }, &[]).unwrap();
        }
        // None of that left a transaction open, or ended one that was.
        assert_eq!(ask(host::SCRIPT, "SAVEPOINT a", &[]).unwrap_err().code.as_deref(), Some("25P01"));
        ask(host::RUN, "BEGIN", &[]).unwrap();
        ask(host::RUN, "INSERT INTO w VALUES (1)", &[]).unwrap();
        assert!(ask(host::PAGES, big, &[]).unwrap().more);
        ask(host::RUN, "SAVEPOINT a", &[]).unwrap();
        assert!(ask(host::PAGES, big, &[]).unwrap().more);
        ask(host::RUN, "ROLLBACK TO a", &[]).unwrap();
        assert_eq!(ask(host::PAGES, "SELECT repeat('x', 17000000)", &[]), Err(too_large()));
        assert_eq!(ask(host::PAGES, "SELECT id FROM w", &[]).unwrap().len(), 1);
        ask(host::RUN, "COMMIT", &[]).unwrap();
        // A new holder gets nothing of the last one's.
        assert!(ask(host::PAGES, big, &[]).unwrap().more && !db.stmts.busy());
        db.stmts.reset();
        assert!(host::told(db.run(&host::asks(host::NEXT, "", &[]))).is_err());
    }

    #[test]
    fn what_a_cursor_can_have() {
        for (q, yes) in [
            ("SELECT 1", true),
            ("/* a */ -- b\n ( select updated_at from inserts", true),
            ("with a as (select 1) select * from a", true),
            ("SELECT * FROM t FOR UPDATE", false),
            ("select * from t for key share", false),
            ("WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a", false),
            ("SELECT * INTO u FROM t", false),
            ("INSERT INTO t VALUES (1) RETURNING id", false),
            ("SHOW work_mem", false),
            ("-- SELECT", false),
            ("/* SELECT", false),
            ("", false),
        ] {
            assert_eq!(reads(q), yes, "{q}");
        }
    }

    /// `COPY` wants data we never send: the connection would answer each
    /// statement with the one before's.
    #[test]
    fn a_copy_ends_the_connection() {
        for kind in [host::RUN, host::PAGES, host::SCRIPT] {
            let Some(mut db) = Db::new("COMBD_PG_TEST") else { return };
            db.bin("CREATE TEMP TABLE c (id int)", &[]).unwrap();
            assert!(!db.stmts.lost);
            assert!(host::told(db.run(&host::asks(kind, "COPY c FROM STDIN", &[]))).is_err());
            assert!(db.stmts.lost, "{kind}");
        }
    }

    #[test]
    fn errors_say_what_postgres_said() {
        let Some(mut db) = Db::new("COMBD_PG_TEST") else { return };
        db.c.batch_execute_now(&db.rt, "CREATE TEMP TABLE users (id int PRIMARY KEY, email text NOT NULL CONSTRAINT users_email_key UNIQUE)");
        db.bin("INSERT INTO users VALUES (1, 'a@x')", &[]).unwrap();
        let e = db.bin("INSERT INTO users VALUES ($1, $2)", &[2i32.into(), "a@x".into()]).unwrap_err();
        let own = |s: &str| Some(s.to_string());
        assert_eq!((&e.code, &e.constraint, &e.table, &e.column), (&own("23505"), &own("users_email_key"), &own("users"), &None));
        assert_eq!(e.detail.as_deref(), Some("Key (email)=(a@x) already exists."));
        let e = db.bin("INSERT INTO users VALUES (3, NULL)", &[]).unwrap_err();
        assert_eq!((e.code, e.column), (own("23502"), own("email")));
        let e = db.json("INSERT INTO users VALUES (2, 'a@x')", json!([]));
        assert_eq!((&e["code"], &e["constraint"], &e["table"]), (&json!("23505"), &json!("users_email_key"), &json!("users")));
        assert!(e.as_object().unwrap().keys().all(|k| matches!(&k[..], "code" | "error" | "detail" | "constraint" | "table")), "{e}");
        assert!(db.json("SELECT nope", json!([]))["hint"].is_null());
        // An answer over the limit is an error, and the connection goes on.
        assert_eq!(db.bin("SELECT repeat('x', 1000000) FROM generate_series(1, 20)", &[]).unwrap_err(), too_large());
        assert_eq!(db.json("SELECT repeat('x', 1000000) FROM generate_series(1, 20)", json!([]))["error"], "result too large");
        assert_eq!(db.bin("DO $$BEGIN RAISE EXCEPTION '%', repeat('x', 17000000); END$$", &[]).unwrap_err(), too_large());
        assert_eq!(db.one("SELECT 1", json!([])), 1);
    }

    /// Bytes no Postgres would send: refused, and never more out than the
    /// limit and a value.
    #[test]
    fn a_server_that_lies_gets_an_error() {
        let col = |t: &Type, b: &[u8]| {
            let mut out = vec![];
            column(&mut out, t, Some(b)).map(|_| out)
        };
        for (t, b) in [(Type::INT8, &[0; 4][..]), (Type::TEXT, &[0xff]), (Type::JSON, b"{"), (Type::JSON, b"1,2"), (Type::JSONB, b"2{}"), (Type::NUMERIC, &[1]), (Type::UUID, &[0; 15]), (Type::TIME, &[0xff; 8]), (Type::INT4_ARRAY, &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 23, 0x7f, 0xff, 0xff, 0xff, 0, 0, 0, 1])] {
            assert!(matches!(col(&t, b), Err(Some(_))), "{t} {b:?}");
        }
        for b in [i64::MAX - 1, i64::MIN + 1] {
            assert!(col(&Type::TIMESTAMPTZ, &b.to_be_bytes()).is_ok());
        }
        assert!(col(&Type::DATE, &(i32::MIN + 1).to_be_bytes()).is_ok());
        // Ten thousand numerics, each eight bytes that take 130 KB to write.
        let mut b = vec![];
        [1i32, 0, 1700, 10_000, 1].iter().for_each(|n| b.extend(n.to_be_bytes()));
        (0..10_000).for_each(|_| b.extend([0, 0, 0, 8, 0, 0, 0x7f, 0xff, 0, 0, 0, 0]));
        assert!(matches!(col(&Type::NUMERIC_ARRAY, &b), Err(Some(e)) if e == too_large()));
        // And a cell's: an array inside an array, half a million deep.
        let deep = format!("{{\"q\":\"\",\"p\":[{}{}]}}", "[".repeat(500_000), "]".repeat(500_000));
        let p: Vec<&RawValue> = serde_json::from_str(&deep[12..deep.len() - 1]).unwrap();
        assert!(param(1, &Type::INT4_ARRAY, p[0]).is_err());
        let six = |n: usize| RawValue::from_string(format!("{}1{}", "[".repeat(n), "]".repeat(n))).unwrap();
        assert_eq!(param(1, &Type::INT4_ARRAY, &six(6)), Ok(Some("{{{{{{1}}}}}}".into())));
        assert!(param(1, &Type::INT4_ARRAY, &six(7)).is_err());
    }

    /// A server that says a type is made of another, and that of another,
    /// without end: an error, on a member's thread, not the end of the node.
    #[test]
    fn types_without_end() {
        let url = types(|oid| Some(oid + 1), 1);
        let e = std::thread::Builder::new().stack_size(STACK).spawn(move || Db::at(&url).unwrap().bin("SELECT x", &[]).unwrap_err()).unwrap().join().unwrap();
        assert!(e.message.contains("too many types"), "{e:?}");
    }

    /// The same, a few at a time: each statement's type is made of the last
    /// one's, which the client remembers.
    #[test]
    fn types_without_end_by_many_statements() {
        for each in [20, 500] {
            let url = types(|oid| (oid > 100_000).then(|| oid - 1), each);
            let deep = move || {
                let mut db = Db::at(&url).unwrap();
                let made = (0..60).filter(|i| db.bin(&format!("SELECT {i}"), &[]).is_ok()).count();
                let depth = |s: &Statement| {
                    let (mut t, mut n) = (s.columns()[0].type_().clone(), 0usize);
                    while let Kind::Domain(of) = t.kind() {
                        (t, n) = (of.clone(), n + 1);
                    }
                    n
                };
                (made, db.stmts.all.values().map(|s| depth(&s.0)).max().unwrap())
            };
            let (made, deepest) = std::thread::Builder::new().stack_size(STACK).spawn(deep).unwrap().join().unwrap();
            eprintln!("{each} types each: {made} of 60 statements made, {deepest} deep at most");
            assert!(made > 0 && deepest >= each as usize && deepest <= MAX_WAITS + FORGET, "{made}, {deepest}");
        }
    }

    /// A server whose types are domains, each of what `of` says. Its `n`th
    /// statement gives the type 100,000 + `n` * `each`.
    fn types(of: fn(u32) -> Option<u32>, each: u32) -> String {
        let listen = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("postgres://u@{}/x", listen.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listen.accept().unwrap();
            let msg = |t: u8, body: &[u8]| [&[t][..], &(body.len() as i32 + 4).to_be_bytes(), body].concat();
            let field = |name: &str, oid: u32, len: i16| [name.as_bytes(), &[0, 0, 0, 0, 0, 0, 0], &oid.to_be_bytes(), &len.to_be_bytes(), &[0xff; 4], &[0, 1]].concat();
            let mut n = [0; 4];
            s.read_exact(&mut n).unwrap();
            s.read_exact(&mut vec![0; i32::from_be_bytes(n) as usize - 4]).unwrap();
            s.write_all(&[msg(b'R', &[0; 4]), msg(b'Z', b"I")].concat()).unwrap();
            // The type info statement's columns (`typtype` is a "char").
            let info = [&[0, 7][..], &field("typname", 19, 64), &field("typtype", 18, 1), &field("typelem", 26, 4), &field("rngsubtype", 26, 4), &field("typbasetype", 26, 4), &field("nspname", 19, 64), &field("typrelid", 26, 4)].concat();
            let (mut parses, mut asks_type, mut oid) = (0, false, 0u32);
            let mut infos = vec![];
            let mut out = vec![];
            loop {
                let mut head = [0; 5];
                if s.read_exact(&mut head).is_err() {
                    return;
                }
                let mut body = vec![0; i32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4];
                s.read_exact(&mut body).unwrap();
                match head[0] {
                    b'P' => {
                        let mut s = body.split(|&b| b == 0);
                        let (name, q) = (s.next().unwrap().to_vec(), s.next().unwrap());
                        asks_type = q.windows(7).any(|w| w == b"pg_type");
                        if asks_type {
                            infos.push(name);
                        } else {
                            parses += 1;
                        }
                        out.extend(msg(b'1', &[]));
                    }
                    // The app's statement gives a type nobody has heard of.
                    b'D' if !asks_type => out.extend([msg(b't', &[0, 0]), msg(b'T', &[&[0, 1][..], &field("x", 100_000 + parses * each, -1)].concat())].concat()),
                    b'D' => out.extend([msg(b't', &[0, 1, 0, 0, 0, 26]), msg(b'T', &info)].concat()),
                    b'B' => {
                        // (Which type it asks about: its one parameter.)
                        let name = body.split(|&b| b == 0).nth(1).unwrap();
                        asks_type = infos.iter().any(|n| n == name);
                        if asks_type {
                            oid = u32::from_be_bytes(body[name.len() + 12..][..4].try_into().unwrap());
                        }
                        out.extend(msg(b'2', &[]));
                    }
                    b'E' if !asks_type => out.extend(msg(b'C', b"SELECT 0\0")),
                    b'E' => {
                        let v = |b: &[u8]| [&(b.len() as i32).to_be_bytes()[..], b].concat();
                        let zero = v(&[0; 4]);
                        let row = [&[0, 7][..], &v(b"t"), &v(b"d"), &zero, &[0xff; 4], &v(&of(oid).unwrap_or(0).to_be_bytes()), &v(b"s"), &zero].concat();
                        out.extend([msg(b'D', &row), msg(b'C', b"SELECT 1\0")].concat());
                    }
                    b'S' => {
                        out.extend(msg(b'Z', b"I"));
                        if s.write_all(&std::mem::take(&mut out)).is_err() {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        });
        url
    }

    /// Requests, answers, and values, whole and broken in every way: nothing
    /// panics, what's whole reads back as it was, and what's written as JSON
    /// is JSON, within the limit. Run for releases (check.sh); `PG_FUZZ` says
    /// how many, `PG_FUZZ_FROM` from which seed.
    #[test]
    #[ignore]
    fn pg_fuzz() {
        use combd_sdk::pg::{FromPg, Timestamp, Vector};
        let env = |k: &str, d: u64| std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d);
        let (from, n) = (env("PG_FUZZ_FROM", 0), env("PG_FUZZ", 200_000));
        let mood = Type::new("mood".into(), 20_000, Kind::Enum(vec![]), "public".into());
        let vector = Type::new("vector".into(), 20_001, Kind::Simple, "public".into());
        let own = |name: &str, kind| Type::new(name.into(), 20_002, kind, "public".into());
        let types: Vec<Type> = (16..4000).filter_map(Type::from_oid).chain([own("_mood", Kind::Array(mood.clone())), own("cents", Kind::Domain(Type::NUMERIC)), own("_vector", Kind::Array(vector.clone())), mood, vector]).collect();
        // How often each came out well: a fuzzer whose every try is refused
        // at the door finds nothing.
        let (mut whole, mut read, mut wrote, mut asked) = (0, 0, 0, 0);
        for seed in from..from + n {
            let mut r = crate::sim::Rng::new(seed);
            let digits = |r: &mut crate::sim::Rng, n: u64| (0..1 + r.below(n)).map(|_| (b'0' + if r.chance(0.4) { 0 } else { r.below(10) as u8 }) as char).collect::<String>();
            let value = |r: &mut crate::sim::Rng| -> (u32, Vec<u8>) {
                let small = r.below(5) as i64 - 2;
                let p: Param = match r.below(12) {
                    0 => (r.next() as i64).into(),
                    1 => (small as i32).into(),
                    2 => f64::from_bits(r.next()).into(),
                    3 => digits(r, 20).into(),
                    4 => {
                        let s = format!("{}{}.{}", if r.chance(0.5) { "-" } else { "" }, digits(r, 30), digits(r, 30));
                        let n = Numeric::new(&s).unwrap();
                        let back = Numeric::from_pg(1700, n.to_pg().as_deref()).unwrap();
                        let trim = |s: &str| s.trim_start_matches('-').trim_start_matches('0').to_string();
                        assert_eq!(trim(back.as_str()), trim(&s), "seed {seed}");
                        n.into()
                    }
                    5 => vec![Some(r.next() as i64), None].into(),
                    6 => vec![Numeric::new(&digits(r, 9)); r.below(4) as usize].into(),
                    7 => json!({ "a": [digits(r, 5), null] }).into(),
                    8 => Timestamptz(r.next() as i64).into(),
                    9 => Vector((0..r.below(6)).map(|_| f32::from_bits(r.next() as u32)).collect()).into(),
                    10 => vec![vec![0u8, 1, 2]; r.below(3) as usize].into(),
                    _ => [r.next() as u8; 16].into(),
                };
                (p.oid, p.bytes.unwrap())
            };
            let spoil = |r: &mut crate::sim::Rng, b: &mut Vec<u8>| {
                for _ in 0..1 + r.below(3) {
                    let at = r.below(b.len() as u64 + 1) as usize;
                    match r.below(4) {
                        0 => b.truncate(at),
                        1 => b.insert(at, r.next() as u8),
                        2 if at + 4 <= b.len() => b[at..at + 4].copy_from_slice(&[[0u8; 4], [0xff; 4], [0x7f, 0xff, 0xff, 0xff], [0, 0, 0, 5]][r.below(4) as usize]),
                        _ if at < b.len() => b[at] ^= 1 << r.below(8),
                        _ => {}
                    }
                }
            };
            // A request.
            let params: Vec<Param> = (0..r.below(4)).map(|_| { let (oid, b) = value(&mut r); Param { oid, bytes: Some(b).filter(|_| r.chance(0.8)) } }).collect();
            let q = digits(&mut r, 9);
            let mut b = host::ask("main", &q, &params);
            let got = host::request(&b).unwrap();
            assert!(got.q == q && got.oids.iter().zip(&got.values).map(|(o, v)| (*o, *v)).eq(params.iter().map(|p| (p.oid, p.bytes.as_deref()))), "seed {seed}");
            spoil(&mut r, &mut b);
            let _ = (host::db(&b), host::request(&b).map(|q| q.values.len()));
            // An answer, and each of its values read as every type.
            let cols = 1 + r.below(3) as usize;
            let mut b = host::answer((0..cols).map(|_| ("c", 20u32, "int8")).collect::<Vec<_>>().into_iter());
            let all: Vec<Vec<u8>> = (0..cols * r.below(4) as usize).map(|_| value(&mut r).1).collect();
            all.iter().for_each(|v| host::push(&mut b, Some(v)));
            let got = host::told(b.clone()).unwrap();
            assert!(all.iter().enumerate().all(|(i, v)| got.raw(i / cols, i % cols) == Some(v)), "seed {seed}");
            spoil(&mut r, &mut b);
            if let Ok(rows) = host::told(b) {
                whole += 1;
                for i in 0..(rows.len() * rows.columns.len()).min(50) {
                    let v = rows.raw(i / rows.columns.len(), i % rows.columns.len());
                    macro_rules! every { ($($t:ty),*) => { $(for oid in [<$t>::OID, 20_000] { read += <$t>::from_pg(oid, v).is_ok() as u64; })* } }
                    every!(i64, f64, bool, String, Vec<u8>, [u8; 16], Json, Timestamp, Numeric, Vector, Vec<Option<i64>>, Vec<Numeric>, Vec<Vec<u8>>);
                }
            }
            // A value as JSON, as its own type or as any.
            let (oid, mut b) = value(&mut r);
            if r.chance(0.5) {
                spoil(&mut r, &mut b);
            }
            let t = Type::from_oid(oid).filter(|_| r.chance(0.5)).unwrap_or_else(|| types[r.below(types.len() as u64) as usize].clone());
            let mut out = vec![];
            if column(&mut out, &t, Some(&b)).is_ok() {
                wrote += 1;
                assert!(serde_json::from_slice::<serde::de::IgnoredAny>(&out).is_ok() && out.len() < MAX_ANSWER + (1 << 18), "seed {seed}: {t}");
            }
            // And JSON as a parameter of any type.
            let j = ["null", "[1,null,\"a\\\"\"]", "{\"b64\":\"AP8=\"}", "[[{\"b64\":\"AP8=\"}],[1]]", "\"NaN\"", "-1.5e300", "true", "12345678901234567890"][r.below(8) as usize];
            asked += param(1, &t, &RawValue::from_string(j.into()).unwrap()).is_ok() as u64;
        }
        eprintln!("pg_fuzz: {n} seeds; {whole} spoiled answers still read, {read} values read, {wrote} written as JSON, {asked} parameters made");
        assert!(n < 1000 || [whole, read, wrote, asked].iter().all(|&k| k > n / 100), "it hardly gets in");
    }

    trait Now {
        fn batch_execute_now(&self, rt: &tokio::runtime::Runtime, sql: &str);
    }
    impl Now for Client {
        fn batch_execute_now(&self, rt: &tokio::runtime::Runtime, sql: &str) {
            rt.block_on(self.batch_execute(sql)).unwrap();
        }
    }
}
