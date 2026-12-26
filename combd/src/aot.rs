//! The AOT tier behind the engine interface: modules compiled ahead of time
//! by `aot-gen` into `combd-aot`, found by the hash of their Wasm bytes.
//!
//! A call runs on a fiber (its own stack) when it may pause: in the guard
//! build, any call with a time slice; in the lite build, a call of a module
//! that waits on the host (Postgres, `call`), which pauses only there.
//! ponytail: the lite build's cells can't pause for time: each call runs to
//! the end, with a hard CPU limit that traps a runaway loop.

use crate::engine::{CellVm, Engine, Import, Outcome};
use crate::host::{self, DbOp, HostState, Mem};
use std::sync::{Arc, Mutex};
use combd_aot::rt::{Ctx, Host, Mem as AotMem};
use combd_aot::Compiled;
#[cfg(feature = "aot-guard")]
use combd_aot::fiber;
#[cfg(not(feature = "aot-guard"))]
use combd_load::fiber;

/// Ticks (loop iterations) one call may run before it is killed: about 100 ms
/// of tight-loop work. The lite build's cells can't pause for time, so this keeps a
/// stuck request from freezing its event loop (like Workers' CPU limit).
/// `COMBD_CPU_LIMIT_TICKS` overrides it.
fn cpu_limit() -> i64 {
    static LIMIT: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| std::env::var("COMBD_CPU_LIMIT_TICKS").ok().and_then(|v| v.parse().ok()).unwrap_or(100_000_000))
}

pub struct Aot;

struct SliceMem<'a>(&'a mut [u8]);

impl Mem for SliceMem<'_> {
    fn read(&self, ptr: u32, len: u32) -> Option<Vec<u8>> {
        self.0.get(ptr as usize..(ptr as usize).checked_add(len as usize)?).map(<[u8]>::to_vec)
    }
    fn write(&mut self, ptr: u32, bytes: &[u8]) -> bool {
        match self.0.get_mut(ptr as usize..ptr as usize + bytes.len()) {
            Some(to) => {
                to.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }
}

struct AotHost {
    imports: Vec<Import>,
    st: HostState,
    mail: Arc<Mutex<Mail>>,
}

/// A database call between a paused compiled cell and its event loop. While
/// the call runs on its fiber, the loop can't reach the cell's host state,
/// so the request and the answer pass through here.
#[derive(Default)]
struct Mail {
    pending: Option<DbOp>,
    answer: Option<(u64, Vec<u8>)>,
    /// The cell is being dropped: its call ends here (`AotVm::drop`).
    over: bool,
}

impl Host for AotHost {
    fn call(&mut self, import: u32, args: &[u64], mem: &mut [u8]) -> Result<u64, String> {
        let imp = self.imports.get(import as usize).ok_or("unknown import")?;
        // Only a cell on a fiber can pause inside a host call; off one,
        // `yield_now` says so below.
        self.st.can_park = true;
        let r = host::call(imp, args, &mut SliceMem(mem), &mut self.st)?;
        if let Some(op) = self.st.pending.take() {
            self.mail.lock().unwrap().pending = Some(op);
            // Pause until the loop has the answer (it parks this cell; it
            // doesn't resume it before then).
            loop {
                if !fiber::yield_now() {
                    self.mail.lock().unwrap().pending = None;
                    return Err(format!("{}: a database call needs a pausable cell", imp.name));
                }
                let mut mail = self.mail.lock().unwrap();
                if mail.over {
                    return Err(format!("{}: the cell is over", imp.name));
                }
                if let Some((v, out)) = mail.answer.take() {
                    self.st.pg_out = out;
                    return Ok(v);
                }
            }
        }
        Ok(r.first().copied().unwrap_or(0))
    }
    fn stop(&mut self) -> bool {
        self.st.stop.as_ref().is_some_and(|s| s.check().is_err()) || self.mail.lock().unwrap().over
    }
    fn boxed_clone(&self) -> Box<dyn Host> {
        Box::new(AotHost { imports: self.imports.clone(), st: self.st.clone(), mail: Default::default() })
    }
    fn as_any(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn out(&self) -> Vec<u8> {
        self.st.out.clone()
    }
}

pub struct AotVm {
    /// The cell between calls. `None` while a call is in flight on its fiber.
    state: Option<(Ctx, AotMem)>,
    mail: Arc<Mutex<Mail>>,
    m: &'static Compiled,
    pending: Option<(u32, Vec<u64>)>,
    /// The module imports a host call that waits (lite build: its calls run
    /// on a fiber).
    parks: bool,
    fiber: Option<fiber::Fiber<Ran>>,
    spare: Option<combd_load::fiber::DefaultStack>,
}

/// A cell dropped in the middle of a call (paused on its fiber) returns from
/// it first, as from a trap. Dropping the fiber would unwind its stack, and
/// through a loaded build's frames that aborts the process: a build has a
/// standard library of its own, and one can't catch the other's unwinding.
impl Drop for AotVm {
    fn drop(&mut self) {
        let Some(mut f) = self.fiber.take() else { return };
        self.mail.lock().unwrap().over = true;
        for _ in 0..3 {
            if let (fiber::Step::Done(_), _) = f.resume() {
                return;
            }
        }
        // Never seen: a stack lost is better than a node lost.
        eprintln!("combd     a paused cell wouldn't end: its stack is leaked");
        std::mem::forget(f);
    }
}

type CallResult = Option<Result<Vec<u64>, combd_aot::rt::Trap>>;
/// What a finished call hands back: the cell, and its result (`None` if a
/// guard page turned an out-of-bounds access into a trap).
type Ran = (Ctx, AotMem, CallResult);

/// Run a call, with out-of-bounds accesses caught by the guard pages
/// (guard build) or by the generated code's bounds checks (lite).
fn guarded(mem: &mut AotMem, f: impl FnOnce(&mut AotMem) -> Result<Vec<u64>, combd_aot::rt::Trap>) -> CallResult {
    #[cfg(feature = "aot-guard")]
    return combd_aot::guard::catch(mem.range(), || f(mem));
    #[cfg(not(feature = "aot-guard"))]
    Some(f(mem))
}

fn outcome(c: &mut Ctx, r: CallResult) -> Outcome {
    match r {
        None => Outcome::Trap("out of bounds memory access (guard page)".into()),
        Some(Ok(v)) => Outcome::Done(v),
        Some(Err(combd_aot::rt::Trap::Host)) => Outcome::Trap(c.host_err.take().unwrap_or_default()),
        Some(Err(t)) => Outcome::Trap(t.to_string()),
    }
}

/// Compiled-cell ticks per interpreter reduction. A run of 2,500 reductions is
/// about 50 us either way.
const TICKS_PER_REDUCTION: i64 = 20;

/// `COMBD_NO_YIELD=1` turns pausing off (run each call to the end), to compare.
fn no_yield() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var_os("COMBD_NO_YIELD").is_some())
}

/// A CPU worker's slice: about 10 ms of tight loop between looks at its
/// `Stop`, which is what ends it, not a count.
const OWN_SLICE: i64 = 10_000_000;

/// The lite build has no slices: its cells don't pause for time.
fn slice_for(reductions: u32) -> i64 {
    if !cfg!(feature = "aot-guard") || reductions == u32::MAX || no_yield() { i64::MAX } else { reductions as i64 * TICKS_PER_REDUCTION }
}

/// The build of `wasm` in `dir`, loaded once (and kept: see combd-load).
pub fn built(dir: &std::path::Path, wasm: &[u8]) -> Result<&'static Compiled, String> {
    static LOADED: std::sync::Mutex<Vec<&'static Compiled>> = std::sync::Mutex::new(Vec::new());
    let h = combd_aot::hash(wasm);
    let mut loaded = LOADED.lock().unwrap();
    if let Some(m) = loaded.iter().find(|m| m.hash == h) {
        return Ok(m);
    }
    let path = dir.join(format!("{}.so", crate::builds::module_id(wasm)));
    if !path.exists() {
        return Err(format!("no AOT build for this module yet ({})", path.display()));
    }
    let m = combd_load::open(&path)?;
    if m.hash != h {
        return Err(format!("{}: a build of another module", path.display()));
    }
    loaded.push(m);
    Ok(m)
}

impl Engine for Aot {
    fn child(&self) -> String {
        "aot".into()
    }

    type Program = &'static Compiled;
    type Vm = AotVm;

    /// Built into this binary, or a build in `COMBD_AOT_DIR` (`<hash>.so`).
    fn load(&self, wasm: &[u8]) -> Result<&'static Compiled, String> {
        if let Some(m) = combd_aot::find(wasm) {
            return Ok(m);
        }
        let dir = std::env::var_os("COMBD_AOT_DIR").ok_or("no AOT build for this module: none built in, and no COMBD_AOT_DIR")?;
        built(std::path::Path::new(&dir), wasm)
    }

    fn load_as(&self, wasm: &[u8], kind: crate::engine::Kind) -> Result<&'static Compiled, String> {
        match kind {
            crate::engine::Kind::Compiled => self.load(wasm),
            crate::engine::Kind::Interpreted => Err("this node runs modules compiled only".into()),
        }
    }

    fn spawn(&self, m: &&'static Compiled) -> Result<AotVm, String> {
        let imports = m.imports.iter().map(|(md, n, r)| Import { module: md.to_string(), name: n.to_string(), results: *r }).collect();
        let mail: Arc<Mutex<Mail>> = Default::default();
        let host = Box::new(AotHost { imports, st: HostState::default(), mail: mail.clone() });
        let (c, mem) = (m.new)(host).map_err(|t| t.to_string())?;
        let parks = m.imports.iter().any(|&(md, n, _)| md == "combd" && matches!(n, "pg_open" | "pg_query" | "pg_close" | "call" | "fetch" | "body_read" | "answer_start" | "answer_write" | "fetch_open" | "fetch_write" | "fetch_end" | "fetch_answer" | "fetch_read" | "fetch_close" | "pipe_body" | "pipe_answer"));
        Ok(AotVm { state: Some((c, mem)), mail, m, pending: None, parks, fiber: None, spare: None })
    }
}

impl CellVm for AotVm {
    fn begin(&mut self, export: &str, args: &[u64]) -> Result<(), String> {
        let f = (self.m.export)(export).ok_or("no such export")?;
        self.pending = Some((f, args.to_vec()));
        Ok(())
    }

    fn run(&mut self, reductions: u32) -> Outcome {
        // On a thread of its own (`cpu.rs`)?
        let own = reductions != u32::MAX && self.host_state().is_some_and(|h| h.stop.is_some());
        let (slice, budget) = if own { (OWN_SLICE, i64::MAX) } else { (slice_for(reductions), cpu_limit()) };
        // A call that can't pause needs no fiber: run it right here.
        let pausable = (slice != i64::MAX && cfg!(feature = "aot-guard")) || (self.parks && reductions != u32::MAX);
        if self.fiber.is_none() && !pausable {
            let Some((f, args)) = self.pending.take() else { return Outcome::Trap("cell is not running".into()) };
            let Some((c, mem)) = self.state.as_mut() else { return Outcome::Trap("cell is busy".into()) };
            c.slice = slice;
            c.budget = budget;
            c.fuel = c.slice.min(c.budget);
            let call = self.m.call;
            let r = guarded(mem, |mem| call(c, mem, f, &args));
            return outcome(c, r);
        }
        if self.fiber.is_none() {
            let Some((f, args)) = self.pending.take() else { return Outcome::Trap("cell is not running".into()) };
            let Some((mut c, mut mem)) = self.state.take() else { return Outcome::Trap("cell is busy".into()) };
            c.slice = slice;
            c.budget = budget;
            c.fuel = c.slice.min(c.budget);
            let call = self.m.call;
            self.fiber = Some(fiber::Fiber::start(self.spare.take(), move || {
                let r = guarded(&mut mem, |mem| call(&mut c, mem, f, &args));
                (c, mem, r)
            }));
        }
        // (Out of `self` while it runs: if it panics, there's nothing to resume.)
        let mut fiber = self.fiber.take().unwrap();
        let (step, stack) = fiber.resume();
        if stack.is_some() {
            self.spare = stack;
        }
        match step {
            fiber::Step::Paused => {
                self.fiber = Some(fiber);
                Outcome::Yield
            }
            fiber::Step::Done((mut c, mem, r)) => {
                let out = outcome(&mut c, r);
                self.state = Some((c, mem));
                out
            }
        }
    }

    fn resume(&mut self, _results: &[u64]) {}

    fn read(&self, ptr: u32, len: u32) -> Option<Vec<u8>> {
        self.state.as_ref()?.1.get(ptr as usize, len as usize).map(<[u8]>::to_vec)
    }

    fn write(&mut self, ptr: u32, bytes: &[u8]) -> bool {
        let Some((_, mem)) = self.state.as_mut() else { return false };
        match mem.get_mut(ptr as usize, bytes.len()) {
            Some(to) => {
                to.copy_from_slice(bytes);
                true
            }
            None => false,
        }
    }

    fn import(&self, _idx: u32) -> Option<&Import> {
        None // host calls run inline
    }

    fn has_export(&mut self, name: &str) -> bool {
        (self.m.export)(name).is_some()
    }

    /// The generated code reads the limit from the cell (`c.max_pages`) on
    /// every grow, so lowering it here is all it takes.
    fn cap_memory(&mut self, pages: u32) -> Result<(), String> {
        let (c, mem) = self.state.as_mut().ok_or("cell is running")?;
        let have = mem.len() / combd_aot::rt::PAGE;
        if have > pages as usize {
            return Err(format!("memory_kb {} is under this module's starting memory ({} KB): give it more, or build it smaller (a Rust module's 1 MB stack: -C link-arg=-zstack-size=65536)", pages as usize * 64, have * 64));
        }
        c.max_pages = c.max_pages.min(pages);
        Ok(())
    }

    fn host_out(&self) -> Vec<u8> {
        self.state.as_ref().map_or_else(Vec::new, |(c, _)| c.host.out())
    }

    fn host_state(&mut self) -> Option<&mut HostState> {
        let (c, _) = self.state.as_mut()?;
        c.host.as_any().downcast_mut::<AotHost>().map(|h| &mut h.st)
    }

    fn db_pending(&mut self) -> Option<DbOp> {
        self.mail.lock().unwrap().pending.take()
    }

    fn db_done(&mut self, value: u64, out: Vec<u8>) {
        self.mail.lock().unwrap().answer = Some((value, out));
    }

    /// Between calls a compiled cell is plain data, so it can be copied.
    fn snapshot(&self) -> Option<AotVm> {
        let (c, mem) = self.state.as_ref()?;
        // The copy gets its own mailbox, shared with its own host.
        let mut c = c.clone();
        let mail: Arc<Mutex<Mail>> = Default::default();
        if let Some(h) = c.host.as_any().downcast_mut::<AotHost>() {
            h.mail = mail.clone();
        }
        self.pending.is_none().then(|| AotVm {
            state: Some((c, mem.clone())),
            mail,
            m: self.m,
            pending: None,
            parks: self.parks,
            fiber: None,
            spare: None,
        })
    }
}
