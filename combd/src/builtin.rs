//! Objects combd ships. A manifest names one as a durable process's module:
//!
//! ```toml
//! [durable.main]
//! module = "combd:sql"
//! callers = ["api"]
//! ```
//!
//! It's a durable object like any other (storage, moves, backups, mailbox,
//! output gate: none of that knows the difference), but what answers its
//! requests is a function of ours, `Kind::run`. A kind is one entry in
//! `KINDS`. There's one object per process, and no routes lead to it: only
//! the process's `callers`.
//!
//! Its module is a small one that hands each request to the host
//! (`builtin/host.wat`), interpreted, so it needs no builder. The process's
//! config (`Kind::config`) is in the module, as data: so a new config is a
//! new module, and a deploy swaps it in as it does any other. The function
//! runs where the cells do, inside their lockdown.

use crate::host::HostState;
use crate::manifest::Process;
use sha2::Digest;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

pub struct Kind {
    /// As the manifest has it: `combd:...`.
    pub name: &'static str,
    /// The settings it takes besides a durable object's placement, mailbox,
    /// and timeout, as `manifest::schema` writes them.
    pub settings: &'static str,
    /// What `run` needs to know of process `name` of the app in this folder,
    /// and that config's revision: the caller's app has one too, which `run`
    /// gets, so it can tell when it's behind the caller's (`Ask::rev`).
    pub config: fn(&Path, name: &str, &Process) -> Result<(Vec<u8>, u32), String>,
    /// Would this config run? Asked before a deploy goes live.
    pub check: fn(&[u8]) -> Result<(), String>,
    /// Answers a request, as a cell does: `<status> <body>`. It's in the
    /// request's transaction, which commits unless this is an `Err` (a
    /// crash). It has the object's storage (`HostState::db`), and in the
    /// same transaction it can set its alarm (`HostState::set_alarm`: an
    /// `ALARM` request comes) and send durable messages
    /// (`HostState::send_durable`: an `UNSENT` one, for one given up on).
    /// It holds up the event loop, so it must cap what it does.
    /// Any module can ask for it with any config: it's its own storage that
    /// it would spoil, but nothing here may be trusted.
    pub run: fn(&mut HostState, config: &[u8], &Ask) -> Result<Vec<u8>, String>,
}

/// A request, as `run` gets it.
#[derive(Debug, PartialEq)]
pub struct Ask<'a> {
    pub method: &'a str,
    /// The revision (`Kind::config`) in the caller's version of the app. In
    /// a fleet, a deploy reaches its node and the object's at two times.
    pub rev: u32,
    pub path: &'a str,
    pub body: &'a [u8],
}

pub const KINDS: &[Kind] = &[
    crate::cron::KIND,
    crate::queue::KIND,
    crate::topic::KIND,
    crate::db::KIND,
    crate::source::KIND,
    #[cfg(test)]
    crate::tests::builtin::TALLY,
];

pub fn find(module: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.name == module)
}

/// The methods only an object of combd's own can send: how a process knows
/// what a request is.
pub const METHODS: [&str; 4] = ["CRON", "QUEUE", "TOPIC", "SOURCE"];

/// A topic is an object for each `id`; the others, one for their process.
pub fn has_ids(module: &str) -> bool {
    module == crate::topic::KIND.name
}

/// The one object's id. No other can have it: an id from a route or a `call`
/// has no slash. So a process that was the app's own keeps those objects to
/// itself.
pub const ID: &str = "combd/one";

/// The path a request comes with, from a caller whose version has `rev`.
pub fn path(rev: u32, path: &str) -> String {
    format!("/{rev}{path}")
}

const HOST: &[u8] = include_bytes!("builtin/host.wasm");
const MAX_CONFIG: usize = 1 << 20;

/// A length, always five bytes, so what follows it is always in one place.
fn leb(n: usize) -> [u8; 5] {
    std::array::from_fn(|i| (n >> (7 * i)) as u8 & 0x7f | if i < 4 { 0x80 } else { 0 })
}

/// The module that runs `kind` with `config`: the same bytes for the same.
pub fn module(kind: &Kind, config: &[u8]) -> Result<Vec<u8>, String> {
    let len = kind.name.len() + 1 + config.len();
    if len > MAX_CONFIG {
        return Err(format!("{} KB in all: at most 1 MB", config.len() >> 10));
    }
    // One more section (11, data): one segment, at memory's `i32.const 0`.
    let segment = [&[1, 0, 0x41, 0, 0x0b], &leb(4 + len)[..], &(len as u32).to_le_bytes(), kind.name.as_bytes(), b"\n", config].concat();
    Ok([HOST, &[11], &leb(segment.len()), &segment].concat())
}

/// Before `wasm` goes live: if it's one of ours, would its config run? Asked
/// once of each that would: a deploy checks every app on the node, and must
/// not wait for the others' configs again.
/// ponytail: kept until the cells restart, as `cells::Progs` keeps programs.
pub fn check(wasm: &[u8]) -> Result<(), String> {
    static RAN: Mutex<BTreeSet<[u8; 32]>> = Mutex::new(BTreeSet::new());
    let Some(config) = wasm.strip_prefix(HOST).and_then(|data| data.get(20..)) else { return Ok(()) };
    let hash: [u8; 32] = sha2::Sha256::digest(wasm).into();
    if RAN.lock().unwrap().contains(&hash) {
        return Ok(());
    }
    let (kind, config) = split(config)?;
    (kind.check)(config)?;
    RAN.lock().unwrap().insert(hash);
    Ok(())
}

fn split(config: &[u8]) -> Result<(&'static Kind, &[u8]), String> {
    let n = config.iter().position(|&b| b == b'\n').ok_or("builtin: no such kind")?;
    let kind = std::str::from_utf8(&config[..n]).ok().and_then(find).ok_or("builtin: no such kind")?;
    Ok((kind, &config[n + 1..]))
}

/// `do <METHOD> /<rev>/<path>[ <body>]` from a caller (`path`). What the host
/// itself sends (`ALARM /`, `UNSENT /<id>`) has no revision: 0.
fn ask(req: &[u8]) -> Ask<'_> {
    let mut parts = req.splitn(4, |&b| b == b' ').skip(1);
    let mut next = || parts.next().unwrap_or_default();
    let (method, path, body) = (next(), next(), next());
    let path = std::str::from_utf8(path).unwrap_or("");
    let rev = path.get(1..).and_then(|p| p.split_once('/')).and_then(|(rev, _)| Some((rev.parse().ok()?, &path[1 + rev.len()..])));
    let (rev, path) = rev.unwrap_or((0, path));
    Ask { method: std::str::from_utf8(method).unwrap_or(""), rev, path, body }
}

/// The host's side of `builtin(config, config_len, req, req_len)`.
pub fn run(st: &mut HostState, config: &[u8], req: &[u8]) -> Result<Vec<u8>, String> {
    let (kind, config) = split(config)?;
    (kind.run)(st, config, &ask(req))
}
