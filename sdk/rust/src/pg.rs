//! Postgres, through a pool the host runs (`[pool.<name>]` in combd.toml,
//! with this process among its `callers`). The cell waits, paused, while
//! the statement runs; it never holds a socket or a password.
//!
//! [`query`] takes and gives JSON. [`exec`] takes and gives Postgres's own
//! bytes, exact and faster:
//!
//! ```ignore
//! use combd_sdk::pg::{self, Numeric};
//!
//! let rows = pg::exec("main", "SELECT id, price FROM items WHERE id = ANY($1)", &[vec![1i64, 2].into()])?;
//! for r in 0..rows.len() {
//!     let (id, price): (i64, Option<Numeric>) = (rows.get(r, 0)?, rows.get(r, 1)?);
//! }
//! ```
//!
//! In a `cell_async!` handler, use [`crate::task::pg`]. A type that isn't
//! here goes as its bytes: [`Param`], [`Rows::raw`].
//!
//! The format, all numbers big-endian. A request: `1`, what it asks (`0`: run
//! the statement. `1`: only what it takes and gives. On a session, `2`: run a
//! script, `3`: run it and answer in pages, `4`: the next page), the pool (its length
//! as a u32, and it), the statement (the same), how many parameters (u32),
//! each one's type (u32), each one's value (its length as an i32, -1 for
//! NULL, and it). An answer: `1`, `0`, how many rows changed (u64), how many
//! columns (u32), each one's name, type (u32), and type's name, then each
//! row's values, as the parameters'. (`1`, `2`: there are more pages. A
//! statement's parameters come as columns, before its own: how many is in
//! place of the changes. A script's answer has a row for each statement, one
//! value, which is its answer.) Or an error: `1`, `1`, and each field of
//! [`Error`] in order, as a value.

use super::Value;

/// One statement on a pooled connection of pool `db`, `$1`, `$2`... for
/// `params`; the rows it returns. An error starts with its SQLSTATE
/// (`23505 duplicate key value...`). Each statement is its own
/// transaction. The connection isn't reset after it, as with most pools:
/// what it changes in the session (a `SET`, a session advisory lock, a
/// temp table) stays for whichever statement uses that connection next.
/// Undo it yourself, or keep it to one request.
pub fn query(db: &str, q: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, String> {
    super::sql::rows(&raw(super::sql::statement(Some(db), q, params).as_bytes()))
}

/// The same, in Postgres's own bytes, with everything it says of an error.
pub fn exec(db: &str, q: &str, params: &[Param]) -> Result<Rows, Error> {
    let msg = request(host::RUN, db, q, params);
    // The host's own limit. Over it, it would crash the cell.
    if msg.len() > 1 << 20 {
        return Err(Error::said("too large: a statement is at most 1 MB"));
    }
    answer(raw(&msg))
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn raw(req: &[u8]) -> Vec<u8> {
    let n = unsafe { super::host::pg_query(0, req.as_ptr(), req.len() as u32) } as usize;
    let mut out = vec![0u8; n];
    let got = unsafe { super::host::pg_read(out.as_mut_ptr(), n as u32) } as usize;
    out.truncate(got);
    out
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn raw(_: &[u8]) -> Vec<u8> {
    unreachable!("combd-sdk calls the host: build for wasm32")
}

/// A parameter: its type, by Postgres's number for it, and its bytes, as
/// Postgres's binary format has them. `None`: NULL. From a value: `7i64.into()`.
#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    /// 0: whatever the statement wants there.
    pub oid: u32,
    pub bytes: Option<Vec<u8>>,
}

impl Param {
    /// Text for a type of your own, as an enum's value: Postgres decides the
    /// type from the statement.
    pub fn untyped(text: &str) -> Param {
        Param { oid: 0, bytes: Some(text.into()) }
    }
}

impl<T: ToPg> From<T> for Param {
    fn from(v: T) -> Param {
        Param { oid: T::OID, bytes: v.to_pg() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    /// Its type, by number. One from an extension, or your own, has another
    /// number in each database: go by its name.
    pub oid: u32,
    pub type_name: String,
}

/// What a statement gave back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rows {
    pub columns: Vec<Column>,
    /// How many rows it returned, or changed.
    pub changes: u64,
    /// There's another page of them ([`crate::task::pg::Session::next`]).
    pub more: bool,
    buf: Vec<u8>,
    /// Each value: where it starts in `buf`, and its length (-1: NULL).
    at: Vec<(u32, i32)>,
}

impl Rows {
    pub fn len(&self) -> usize {
        if self.columns.is_empty() { 0 } else { self.at.len() / self.columns.len() }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A value, as Postgres sent it. `None`: NULL, or there's no such row
    /// or column.
    pub fn raw(&self, row: usize, col: usize) -> Option<&[u8]> {
        if col >= self.columns.len() {
            return None;
        }
        let &(at, n) = self.at.get(row.checked_mul(self.columns.len())? + col)?;
        self.buf.get(at as usize..at as usize + usize::try_from(n).ok()?)
    }

    /// A value, as a Rust type. An `Option`, if it may be NULL.
    pub fn get<'a, T: FromPg<'a>>(&'a self, row: usize, col: usize) -> Result<T, String> {
        let Some(c) = self.columns.get(col).filter(|_| row < self.len()) else {
            return Err(format!("no row {row}, column {col}"));
        };
        T::from_pg(c.oid, self.raw(row, col)).map_err(|e| format!("column {:?} ({}): {e}", c.name, c.type_name))
    }
}

/// Why a statement failed. From Postgres itself, `code` is its SQLSTATE
/// (`23505`: a duplicate key). With no code it's the pool's own word: no
/// connection in time, or a lost one.
///
/// `detail` often has values from the row. It's for you, not your users.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Error {
    pub code: Option<String>,
    pub message: String,
    pub detail: Option<String>,
    pub hint: Option<String>,
    pub constraint: Option<String>,
    pub table: Option<String>,
    pub column: Option<String>,
}

impl Error {
    pub(crate) fn said(message: impl Into<String>) -> Error {
        Error { message: message.into(), ..Error::default() }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match &self.code {
            Some(c) => write!(f, "{c} {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for Error {}

/// A value's or a name's length, and it.
fn put(out: &mut Vec<u8>, b: Option<&[u8]>) {
    out.extend(b.map_or(-1, |b| b.len() as i32).to_be_bytes());
    out.extend(b.unwrap_or(&[]));
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (x, rest) = b.split_at_checked(n)?;
    *b = rest;
    Some(x)
}

fn int<const N: usize>(b: &mut &[u8]) -> Option<[u8; N]> {
    take(b, N)?.try_into().ok()
}

/// What `put` wrote.
fn value<'a>(b: &mut &'a [u8]) -> Option<Option<&'a [u8]>> {
    match i32::from_be_bytes(int(b)?) {
        -1 => Some(None),
        n => take(b, usize::try_from(n).ok()?).map(Some),
    }
}

fn text(b: &mut &[u8]) -> Option<String> {
    Some(String::from_utf8_lossy(value(b)??).into_owned())
}

/// A statement for `pg_query`. (`db` is empty for one on a session.)
pub(crate) fn request(kind: u8, db: &str, q: &str, params: &[Param]) -> Vec<u8> {
    let mut out = vec![1, kind];
    put(&mut out, Some(db.as_bytes()));
    put(&mut out, Some(q.as_bytes()));
    out.extend((params.len() as u32).to_be_bytes());
    params.iter().for_each(|p| out.extend(p.oid.to_be_bytes()));
    params.iter().for_each(|p| put(&mut out, p.bytes.as_deref()));
    out
}

/// What the host said to one.
pub(crate) fn answer(b: Vec<u8>) -> Result<Rows, Error> {
    match b.first() {
        Some(1) => read(b).unwrap_or_else(|| Err(Error::said("the answer was cut off"))),
        // Not Postgres's word but combd's, which is JSON.
        _ => {
            let v: Value = serde_json::from_slice(&b).unwrap_or_default();
            let e = v["error"].as_str().unwrap_or("no answer");
            // What a combd without this says to it, pooled, and on a session
            // or another node's connection.
            if e.contains("name a database binding (\"db\")") || e.starts_with("bad request: expected value at line 1") {
                return Err(Error::said("this needs combd 0.2.1: a node here is older, so use pg::query, or update it"));
            }
            Err(Error::said(e))
        }
    }
}

fn read(buf: Vec<u8>) -> Option<Result<Rows, Error>> {
    let b = &mut buf.get(1..)?;
    let [kind] = int(b)?;
    if !matches!(kind, 0 | 2) {
        let mut f = || Some(value(b)?.map(|v| String::from_utf8_lossy(v).into_owned()));
        return Some(Err(Error { code: f()?, message: f()?.unwrap_or_default(), detail: f()?, hint: f()?, constraint: f()?, table: f()?, column: f()? }));
    }
    let changes = u64::from_be_bytes(int(b)?);
    let mut columns = vec![];
    for _ in 0..u32::from_be_bytes(int(b)?) {
        columns.push(Column { name: text(b)?, oid: u32::from_be_bytes(int(b)?), type_name: text(b)? });
    }
    let mut at = vec![];
    while !b.is_empty() {
        let start = (buf.len() - b.len() + 4) as u32;
        at.push((start, value(b)?.map_or(-1, |v| v.len() as i32)));
    }
    if columns.is_empty() && !at.is_empty() || !columns.is_empty() && at.len() % columns.len() != 0 {
        return None;
    }
    Some(Ok(Rows { columns, changes, more: kind == 2, buf, at }))
}

/// What a statement takes and gives ([`crate::task::pg::describe`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shape {
    /// Its parameters' types, by number.
    pub params: Vec<u32>,
    pub columns: Vec<Column>,
}

pub(crate) fn shape(r: Rows) -> Shape {
    let mut columns = r.columns;
    let own = columns.split_off(columns.len().min(r.changes as usize));
    Shape { params: columns.iter().map(|c| c.oid).collect(), columns: own }
}

/// A script's answers, one a statement.
pub(crate) fn answers(r: Rows) -> Result<Vec<Rows>, Error> {
    (0..r.len()).map(|i| answer(r.raw(i, 0).unwrap_or_default().to_vec())).collect()
}

/// The host's side of the format, for combd itself.
#[doc(hidden)]
pub mod host {
    use super::{int, put, take, value, Error};

    pub const RUN: u8 = 0;
    pub const DESCRIBE: u8 = 1;
    pub const SCRIPT: u8 = 2;
    pub const PAGES: u8 = 3;
    pub const NEXT: u8 = 4;

    pub struct Request<'a> {
        pub kind: u8,
        pub db: &'a [u8],
        pub q: &'a str,
        /// The statement and its types as they came: what it's cached by.
        pub key: &'a [u8],
        pub oids: Vec<u32>,
        pub values: Vec<Option<&'a [u8]>>,
    }

    /// Is a request (or an answer) in this format, and not JSON?
    pub fn is(b: &[u8]) -> bool {
        b.first() == Some(&1)
    }

    /// The pool a request names.
    pub fn db(b: &[u8]) -> Option<&str> {
        std::str::from_utf8(value(&mut b.get(2..)?)??).ok()
    }

    pub fn request(b: &[u8]) -> Option<Request<'_>> {
        let kind = *b.get(1)?;
        let b = &mut b.get(2..)?;
        let db = value(b)??;
        let from = *b;
        let q = std::str::from_utf8(value(b)??).ok()?;
        let n = u32::from_be_bytes(int(b)?) as usize;
        let oids = take(b, n.checked_mul(4)?)?.chunks_exact(4).map(|o| u32::from_be_bytes(o.try_into().unwrap())).collect();
        let key = &from[..from.len() - b.len()];
        let values = (0..n).map(|_| value(b)).collect::<Option<_>>()?;
        b.is_empty().then_some(Request { kind, db, q, key, oids, values })
    }

    /// An answer with no rows yet: `changes` is set at its end.
    pub fn answer<'a>(columns: impl ExactSizeIterator<Item = (&'a str, u32, &'a str)>) -> Vec<u8> {
        let mut out = vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        out.extend((columns.len() as u32).to_be_bytes());
        for (name, oid, type_name) in columns {
            put(&mut out, Some(name.as_bytes()));
            out.extend(oid.to_be_bytes());
            put(&mut out, Some(type_name.as_bytes()));
        }
        out
    }

    /// It's a page, and not the last.
    pub fn more(out: &mut [u8]) {
        out[1] = 2;
    }

    pub fn changes(out: &mut [u8], n: u64) {
        out[2..10].copy_from_slice(&n.to_be_bytes());
    }

    pub fn push(out: &mut Vec<u8>, v: Option<&[u8]>) {
        put(out, v);
    }

    pub fn error(e: &Error) -> Vec<u8> {
        let mut out = vec![1, 1];
        for f in [&e.code, &Some(e.message.clone()), &e.detail, &e.hint, &e.constraint, &e.table, &e.column] {
            put(&mut out, f.as_ref().map(|s| s.as_bytes()));
        }
        out
    }

    /// For combd's tests and fuzzers: the cell's side.
    pub fn ask(db: &str, q: &str, params: &[super::Param]) -> Vec<u8> {
        super::request(RUN, db, q, params)
    }
    pub fn asks(kind: u8, q: &str, params: &[super::Param]) -> Vec<u8> {
        super::request(kind, "", q, params)
    }
    pub fn told(b: Vec<u8>) -> Result<super::Rows, Error> {
        super::answer(b)
    }
}

/// A Rust value as Postgres reads it.
pub trait ToPg {
    /// Its type's number, and its array's. 0: whatever the statement wants.
    const OID: u32;
    const ARRAY: u32;
    /// `None`: NULL.
    fn to_pg(&self) -> Option<Vec<u8>>;
}

/// A Rust value from what Postgres sent.
pub trait FromPg<'a>: Sized {
    /// `oid`: the type it is there. `None`: NULL.
    fn from_pg(oid: u32, b: Option<&'a [u8]>) -> Result<Self, String>;
}

fn some<'a>(b: Option<&'a [u8]>) -> Result<&'a [u8], String> {
    b.ok_or_else(|| "it's NULL: read it as an Option".into())
}

fn exact<const N: usize>(b: &[u8]) -> Result<[u8; N], String> {
    b.try_into().map_err(|_| format!("{} bytes, not {N}", b.len()))
}

fn wrong<T>(what: &str) -> Result<T, String> {
    Err(format!("it isn't {what}"))
}

impl<T: ToPg> ToPg for Option<T> {
    const OID: u32 = T::OID;
    const ARRAY: u32 = T::ARRAY;
    fn to_pg(&self) -> Option<Vec<u8>> {
        self.as_ref()?.to_pg()
    }
}

impl<'a, T: FromPg<'a>> FromPg<'a> for Option<T> {
    fn from_pg(oid: u32, b: Option<&'a [u8]>) -> Result<Self, String> {
        b.map(|_| T::from_pg(oid, b)).transpose()
    }
}

/// The ones that are a fixed number of bytes: each type's number and its
/// array's, and the types it can be read from (none narrower than it).
macro_rules! fixed {
    ($($t:ty, $oid:literal, $array:literal, [$($from:literal => $as:ty),*];)*) => { $(
        impl ToPg for $t {
            const OID: u32 = $oid;
            const ARRAY: u32 = $array;
            fn to_pg(&self) -> Option<Vec<u8>> {
                Some(self.to_be_bytes().into())
            }
        }
        impl FromPg<'_> for $t {
            fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<$t, String> {
                let b = some(b)?;
                match oid {
                    $($from => Ok(<$as>::from_be_bytes(exact(b)?) as $t),)*
                    _ => wrong(stringify!($t)),
                }
            }
        }
    )* };
}
fixed! {
    i16, 21, 1005, [21 => i16];
    i32, 23, 1007, [21 => i16, 23 => i32];
    i64, 20, 1016, [21 => i16, 23 => i32, 20 => i64, 26 => u32];
    f32, 700, 1021, [700 => f32];
    f64, 701, 1022, [700 => f32, 701 => f64];
}

impl ToPg for bool {
    const OID: u32 = 16;
    const ARRAY: u32 = 1000;
    fn to_pg(&self) -> Option<Vec<u8>> {
        Some(vec![*self as u8])
    }
}

impl FromPg<'_> for bool {
    fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<bool, String> {
        let b = some(b)?;
        if oid == 16 { Ok(exact::<1>(b)? != [0]) } else { wrong("a bool") }
    }
}

macro_rules! texts {
    ($($t:ty),*) => { $(impl ToPg for $t {
        const OID: u32 = 25;
        const ARRAY: u32 = 1009;
        fn to_pg(&self) -> Option<Vec<u8>> {
            Some(self.as_bytes().into())
        }
    })* };
}
texts!(&str, String, &String);

impl<'a> FromPg<'a> for &'a str {
    /// Text, JSON as it's written, an enum's value, or another type of the
    /// database's own that is text underneath.
    fn from_pg(oid: u32, b: Option<&'a [u8]>) -> Result<&'a str, String> {
        let b = some(b)?;
        let b = match oid {
            // Its version comes first.
            3802 => b.strip_prefix(&[1]).ok_or("a jsonb this can't read")?,
            // char, name, text, json, xml, unknown, bpchar, varchar
            18 | 19 | 25 | 114 | 142 | 705 | 1042 | 1043 | 16384.. => b,
            _ => return wrong("text"),
        };
        std::str::from_utf8(b).or_else(|_| wrong("text"))
    }
}

impl FromPg<'_> for String {
    fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<String, String> {
        <&str>::from_pg(oid, b).map(String::from)
    }
}

/// `bytea`.
impl ToPg for &[u8] {
    const OID: u32 = 17;
    const ARRAY: u32 = 1001;
    fn to_pg(&self) -> Option<Vec<u8>> {
        Some(self.to_vec())
    }
}

impl ToPg for Vec<u8> {
    const OID: u32 = 17;
    const ARRAY: u32 = 1001;
    fn to_pg(&self) -> Option<Vec<u8>> {
        Some(self.clone())
    }
}

impl<'a> FromPg<'a> for &'a [u8] {
    fn from_pg(oid: u32, b: Option<&'a [u8]>) -> Result<&'a [u8], String> {
        let b = some(b)?;
        if oid == 17 { Ok(b) } else { wrong("bytea") }
    }
}

impl FromPg<'_> for Vec<u8> {
    fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<Vec<u8>, String> {
        <&[u8]>::from_pg(oid, b).map(<[u8]>::to_vec)
    }
}

/// `uuid`.
impl ToPg for [u8; 16] {
    const OID: u32 = 2950;
    const ARRAY: u32 = 2951;
    fn to_pg(&self) -> Option<Vec<u8>> {
        Some(self.to_vec())
    }
}

impl FromPg<'_> for [u8; 16] {
    fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<[u8; 16], String> {
        let b = some(b)?;
        if oid == 2950 { exact(b) } else { wrong("a uuid") }
    }
}

/// `jsonb`, and `json` where a column is that. (serde_json's numbers are 64
/// bits: read a bigger one as a `String`.)
impl ToPg for Value {
    const OID: u32 = 3802;
    const ARRAY: u32 = 3807;
    fn to_pg(&self) -> Option<Vec<u8>> {
        let mut out = vec![1];
        serde_json::to_writer(&mut out, self).ok()?;
        Some(out)
    }
}

impl FromPg<'_> for Value {
    fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<Value, String> {
        if b.is_some() && !matches!(oid, 114 | 3802) {
            return wrong("json");
        }
        serde_json::from_str(<&str>::from_pg(oid, b)?).map_err(|e| e.to_string())
    }
}

/// Times, in microseconds since 1970, as exact as Postgres keeps them. Its
/// `infinity` is `i64::MAX`, and `-infinity` is `i64::MIN`.
macro_rules! times {
    ($($(#[$doc:meta])* $t:ident, $oid:literal, $array:literal;)*) => { $(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $t(pub i64);

        impl ToPg for $t {
            const OID: u32 = $oid;
            const ARRAY: u32 = $array;
            fn to_pg(&self) -> Option<Vec<u8>> {
                let us = if self.0 == i64::MAX { self.0 } else { self.0.saturating_sub(EPOCH) };
                Some(us.to_be_bytes().into())
            }
        }

        impl FromPg<'_> for $t {
            fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<$t, String> {
                let b = some(b)?;
                if oid != $oid {
                    return wrong(stringify!($t));
                }
                let us = i64::from_be_bytes(exact(b)?);
                Ok($t(if us == i64::MIN { us } else { us.saturating_add(EPOCH) }))
            }
        }
    )* };
}
/// 2000-01-01, where Postgres counts from, in microseconds since 1970.
const EPOCH: i64 = 946_684_800_000_000;
times! {
    /// `timestamptz`: a moment.
    Timestamptz, 1184, 1185;
    /// `timestamp`: a date and a time of day, wherever that is. (Counted as
    /// if it were UTC.)
    Timestamp, 1114, 1115;
}

/// `numeric`, exact, as it's written: `12.50`, `NaN`, `-Infinity`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Numeric(String);

impl Numeric {
    /// `None`: it isn't a number, or is longer than Postgres keeps. (No
    /// exponent: `1e5` isn't one here.)
    pub fn new(s: &str) -> Option<Numeric> {
        let named = matches!(s, "NaN" | "Infinity" | "-Infinity");
        let (int, frac) = s.strip_prefix('-').unwrap_or(s).split_once('.').unwrap_or((s.strip_prefix('-').unwrap_or(s), "0"));
        let digits = |s: &str, max: usize| !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit());
        (named || digits(int, 131_072) && digits(frac, 16_383)).then(|| Numeric(s.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Numeric {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl ToPg for Numeric {
    const OID: u32 = 1700;
    const ARRAY: u32 = 1231;
    /// Groups of four digits, counted out from the point: how many, the
    /// first one's place, the sign, how many decimals to show, and they.
    fn to_pg(&self) -> Option<Vec<u8>> {
        let (neg, s) = self.0.strip_prefix('-').map_or((false, self.0.as_str()), |s| (true, s));
        let (sign, s) = match (s, neg) {
            ("NaN", _) => (0xC000u16, ""),
            ("Infinity", false) => (0xD000, ""),
            ("Infinity", true) => (0xF000, ""),
            _ => (if neg { 0x4000 } else { 0 }, s),
        };
        let (int, frac) = s.split_once('.').unwrap_or((s, ""));
        let whole = int.len().div_ceil(4);
        let padded = format!("{}{int}{frac}{}", "0".repeat(whole * 4 - int.len()), "0".repeat(frac.len().next_multiple_of(4) - frac.len()));
        let mut groups: Vec<i16> = padded.as_bytes().chunks(4).map(|c| c.iter().fold(0, |n, d| n * 10 + (d - b'0') as i16)).collect();
        while groups.last() == Some(&0) {
            groups.pop();
        }
        let first = groups.iter().position(|&g| g != 0).unwrap_or(0);
        let weight = if groups.is_empty() { 0 } else { whole as i32 - 1 - first as i32 };
        let mut out = vec![];
        for n in [(groups.len() - first) as u16, weight as i16 as u16, sign, frac.len() as u16] {
            out.extend(n.to_be_bytes());
        }
        groups[first..].iter().for_each(|g| out.extend(g.to_be_bytes()));
        Some(out)
    }
}

impl FromPg<'_> for Numeric {
    fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<Numeric, String> {
        let b = some(b)?;
        if oid == 1700 { numeric(b).map(Numeric).ok_or("a numeric this can't read".into()) } else { wrong("numeric") }
    }
}

/// A `numeric`'s bytes, written out. (Eight of them can make 150 KB.)
#[doc(hidden)]
pub fn numeric(mut b: &[u8]) -> Option<String> {
    let b = &mut b;
    let mut u = || Some(u16::from_be_bytes(int(b)?));
    let (n, weight, sign, scale) = (u()? as usize, u()? as i16 as i32, u()?, u()? as usize);
    let sign = match sign {
        0 => "",
        0x4000 => "-",
        0xC000 => return Some("NaN".into()),
        0xD000 => return Some("Infinity".into()),
        0xF000 => return Some("-Infinity".into()),
        _ => return None,
    };
    let groups: Vec<u16> = (0..n).map(|_| u().filter(|g| *g < 10_000)).collect::<Option<_>>()?;
    if !b.is_empty() || scale > 16_383 {
        return None;
    }
    // The group at `place`: 0 is the one just before the point.
    let at = |place: i32| usize::try_from(weight - place).ok().and_then(|i| groups.get(i)).copied().unwrap_or(0);
    let mut out = String::from(sign);
    out += &at(weight.max(0)).to_string();
    (0..weight.max(0)).rev().for_each(|p| out += &format!("{:04}", at(p)));
    if scale > 0 {
        let frac: String = (1..=scale.div_ceil(4) as i32).map(|p| format!("{:04}", at(-p))).collect();
        out.push('.');
        out += &frac[..scale];
    }
    Some(out)
}

/// `vector`, from pgvector.
#[derive(Clone, Debug, PartialEq)]
pub struct Vector(pub Vec<f32>);

impl ToPg for Vector {
    const OID: u32 = 0;
    const ARRAY: u32 = 0;
    fn to_pg(&self) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(4 + self.0.len() * 4);
        out.extend((self.0.len() as u16).to_be_bytes());
        out.extend([0, 0]);
        self.0.iter().for_each(|x| out.extend(x.to_be_bytes()));
        Some(out)
    }
}

impl FromPg<'_> for Vector {
    fn from_pg(oid: u32, b: Option<&[u8]>) -> Result<Vector, String> {
        let b = some(b)?;
        match vector(b).filter(|_| oid >= 16384) {
            Some(all) => Ok(Vector(all.collect())),
            None => wrong("a vector"),
        }
    }
}

/// A `vector`'s numbers.
#[doc(hidden)]
pub fn vector(b: &[u8]) -> Option<impl Iterator<Item = f32> + '_> {
    let n = u16::from_be_bytes(b.get(..2)?.try_into().ok()?) as usize;
    (b.len() == 4 + n * 4).then(|| b[4..].chunks_exact(4).map(|x| f32::from_be_bytes(x.try_into().unwrap())))
}

/// One dimension; an `Option` inside, if some may be NULL.
impl<T: ToPg> ToPg for Vec<T> {
    const OID: u32 = T::ARRAY;
    const ARRAY: u32 = 0;
    fn to_pg(&self) -> Option<Vec<u8>> {
        let all: Vec<Option<Vec<u8>>> = self.iter().map(ToPg::to_pg).collect();
        let mut out = vec![];
        out.extend((!all.is_empty() as i32).to_be_bytes());
        out.extend((all.iter().any(Option::is_none) as i32).to_be_bytes());
        out.extend(T::OID.to_be_bytes());
        if !all.is_empty() {
            out.extend((all.len() as i32).to_be_bytes());
            out.extend(1i32.to_be_bytes());
        }
        all.iter().for_each(|v| put(&mut out, v.as_deref()));
        Some(out)
    }
}

impl<'a, T: FromPg<'a>> FromPg<'a> for Vec<T> {
    fn from_pg(_: u32, b: Option<&'a [u8]>) -> Result<Vec<T>, String> {
        let a = Array::read(some(b)?).ok_or("it isn't an array")?;
        if a.dims.len() > 1 {
            return Err("an array of arrays: read it with Rows::raw".into());
        }
        a.values.into_iter().map(|v| T::from_pg(a.oid, v)).collect()
    }
}

/// An array's bytes, taken apart.
#[doc(hidden)]
pub struct Array<'a> {
    pub oid: u32,
    /// How long it is each way. None: it's empty.
    pub dims: Vec<usize>,
    pub values: Vec<Option<&'a [u8]>>,
}

impl<'a> Array<'a> {
    pub fn read(mut b: &'a [u8]) -> Option<Array<'a>> {
        let b = &mut b;
        let n = i32::from_be_bytes(int(b)?);
        let (_flags, oid) = (int::<4>(b)?, u32::from_be_bytes(int(b)?));
        // Six is Postgres's own limit.
        if !(0..=6).contains(&n) {
            return None;
        }
        let mut dims = vec![];
        for _ in 0..n {
            dims.push(usize::try_from(i32::from_be_bytes(int(b)?)).ok().filter(|&d| d > 0)?);
            int::<4>(b)?; // where it counts from
        }
        // Each value is 4 bytes at least, so a count past that is a lie.
        let total = if dims.is_empty() { 0 } else { dims.iter().try_fold(1usize, |a, &d| a.checked_mul(d))? };
        if total > b.len() / 4 {
            return None;
        }
        let values = (0..total).map(|_| value(b)).collect::<Option<_>>()?;
        b.is_empty().then_some(Array { oid, dims, values })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn back<T: ToPg + for<'a> FromPg<'a> + PartialEq + std::fmt::Debug>(v: T) {
        let b = v.to_pg();
        assert_eq!(T::from_pg(if T::OID == 0 { 20_000 } else { T::OID }, b.as_deref()), Ok(v));
    }

    #[test]
    fn values_come_back_as_they_went() {
        back(i64::MIN);
        back(-7i32);
        back(i16::MAX);
        back(f64::INFINITY);
        back(1.1f32);
        back(true);
        back("h\u{e9}\0".to_string());
        back(vec![0u8, 255]);
        back([7u8; 16]);
        back(crate::json!({ "a": [1, null] }));
        back(Vector(vec![0.1, -2.0]));
        back(vec![Some(1i64), None, Some(3)]);
        back(Vec::<String>::new());
        back(None::<i64>);
        for t in [0, 1, -1, i64::MAX, i64::MIN, 1_766_690_580_123_456] {
            back(Timestamptz(t));
            back(Timestamp(t));
        }
        assert!(f64::from_pg(701, f64::NAN.to_pg().as_deref()).unwrap().is_nan());
        // A narrower one reads as a wider, not the other way, and never one
        // kind's bytes as another's.
        assert_eq!(i64::from_pg(23, 5i32.to_pg().as_deref()), Ok(5));
        assert!(i32::from_pg(20, 5i64.to_pg().as_deref()).is_err());
        assert!(i64::from_pg(701, 5f64.to_pg().as_deref()).is_err());
        assert!(i64::from_pg(20, None).unwrap_err().contains("NULL"));
        assert!(String::from_pg(25, Some(&[0xff])).is_err());
    }

    #[test]
    fn numerics_are_exact() {
        for s in ["0", "0.00", "1", "-1", "10000", "9999", "12345678901234567890.0123456789", "0.0001", "0.00001", "-0.5", "100000000", "1.10", "NaN", "Infinity", "-Infinity", "10000.00001"] {
            back(Numeric::new(s).unwrap());
        }
        for s in ["", "-", ".", "1.", ".5", "1e5", "+1", "--1", "1.2.3", "0x1", "infinity", " 1"] {
            assert_eq!(Numeric::new(s), None, "{s}");
        }
        assert_eq!(Numeric::new("007.50").map(|n| numeric(&n.to_pg().unwrap()).unwrap()), Some("7.50".into()));
        // Bytes that lie.
        for b in [&[][..], &[0, 1, 0, 0, 0, 0, 0, 0], &[0, 0, 0, 0, 0x12, 0, 0, 0], &[0, 0, 0, 0, 0, 0, 0xff, 0xff], &[0, 1, 0, 0, 0, 0, 0, 0, 0x27, 0x10]] {
            assert_eq!(numeric(b), None, "{b:?}");
        }
        assert_eq!(numeric(&[0, 0, 0x7f, 0xff, 0, 0, 0, 0]).unwrap().len(), 1 + 32_767 * 4);
    }

    #[test]
    fn requests_and_answers_read_as_written() {
        let params = [7i64.into(), None::<String>.into(), Param::untyped("happy")];
        let b = request(host::RUN, "main", "SELECT $1", &params);
        assert_eq!(host::db(&b), Some("main"));
        let r = host::request(&b).unwrap();
        assert_eq!((r.q, &r.oids[..], r.values.len()), ("SELECT $1", &[20, 25, 0][..], 3));
        assert_eq!((r.values[1], r.values[2]), (None, Some(&b"happy"[..])));
        // Other types, or another statement: another key. Other values: the same.
        let key = |q: &str, p: &[Param]| host::request(&request(host::RUN, "x", q, p)).unwrap().key.to_vec();
        assert_eq!(r.key, key("SELECT $1", &[8i64.into(), "a".into(), Param::untyped("b")]));
        assert_ne!(r.key, key("SELECT $1", &[8i32.into(), "a".into(), Param::untyped("b")]));
        assert_ne!(key("SELECT 1", &[]), key("SELECT 2", &[]));

        let mut a = host::answer([("id", 20, "int8"), ("n", 25, "text")].into_iter());
        for v in [Some(&[0, 0, 0, 0, 0, 0, 0, 9][..]), None, Some(&[0; 8]), Some(b"")] {
            host::push(&mut a, v);
        }
        host::changes(&mut a, 2);
        let rows = answer(a.clone()).unwrap();
        assert_eq!((rows.len(), rows.changes, rows.get(0, 0), rows.get::<Option<&str>>(0, 1), rows.get(1, 1)), (2, 2, Ok(9i64), Ok(None), Ok("")));
        assert!(rows.get::<i64>(2, 0).is_err() && rows.get::<i64>(0, 2).is_err() && rows.raw(0, 2).is_none());
        assert_eq!(rows.get::<i64>(0, 1).unwrap_err(), "column \"n\" (text): it's NULL: read it as an Option");

        // A page says there's more, and a description which are parameters.
        host::more(&mut a);
        assert!(answer(a.clone()).unwrap().more && !rows.more);
        let what = shape(Rows { changes: 1, ..rows.clone() });
        assert_eq!((&what.params[..], &what.columns[..]), (&[20][..], &rows.columns[1..]));
        assert_eq!(shape(Rows { changes: u64::MAX, ..rows.clone() }).columns, []);
        let mut all = host::answer([("answer", 17, "bytea")].into_iter());
        host::push(&mut all, Some(&host::answer([].into_iter())));
        assert_eq!(answers(answer(all.clone()).unwrap()).unwrap(), [Rows::default()].map(|r| Rows { buf: host::answer([].into_iter()), ..r }));
        host::push(&mut all, None);
        assert!(answers(answer(all).unwrap()).is_err());

        let e = Error { code: Some("23505".into()), message: "duplicate".into(), constraint: Some("t_pkey".into()), ..Error::default() };
        assert_eq!(answer(host::error(&e)), Err(e.clone()));
        assert_eq!(e.to_string(), "23505 duplicate");
        // Cut short anywhere, neither is read as whole (but at a row's end)
        // and neither panics.
        for n in 0..b.len() {
            assert!(host::request(&b[..n]).is_none(), "{n}");
        }
        let bad = (1..a.len()).filter(|&n| answer(a[..n].to_vec()).is_err()).count();
        assert_eq!(bad, a.len() - 3, "all but none and one of its rows");
        for n in 1..host::error(&e).len() {
            assert_eq!(answer(host::error(&e)[..n].to_vec()).unwrap_err().code, None);
        }
        // What combd itself says, and one too old for this.
        assert_eq!(answer(b"{\"error\":\"no such handle\"}".to_vec()).unwrap_err().message, "no such handle");
        for old in ["pg_query: name a database binding (\\\"db\\\"), or use a handle", "bad request: expected value at line 1 column 1"] {
            assert!(answer(format!("{{\"error\":\"{old}\"}}").into()).unwrap_err().message.contains("0.2.1"));
        }
    }

    #[test]
    fn an_array_that_lies_is_refused() {
        let head = |ndim: i32, dims: &[i32]| {
            let mut b = vec![];
            [ndim, 0, 20].iter().for_each(|n| b.extend(n.to_be_bytes()));
            dims.iter().for_each(|d| [*d, 1].iter().for_each(|n| b.extend(n.to_be_bytes())));
            b
        };
        for (n, dims) in [(1, &[i32::MAX][..]), (1, &[-1]), (2, &[i32::MAX, 0]), (6, &[i32::MAX; 6]), (7, &[1; 7]), (-1, &[]), (1, &[])] {
            assert!(Array::read(&head(n, dims)).is_none(), "{n} {dims:?}");
        }
        assert!(Array::read(&head(0, &[])).unwrap().values.is_empty());
    }
}
