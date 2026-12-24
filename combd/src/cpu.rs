//! CPU workers (`cpu = true`): threads of their own for work that computes
//! for a long time, away from the loops that serve everyone else. A job has
//! its thread from start to finish; what it waits for (`fetch`, a query, a
//! stream) goes through the loop it came from, which answers it here, so its
//! cell never leaves the thread. It's stopped when it runs past `run_ms`, or
//! when its client leaves.

use crate::app::App;
use crate::cells::{as_taken, fresh, said, Code};
use crate::engine::{CellVm, Engine, Outcome};
use crate::host::{DbOp, Stop, WsOut};
use crate::msg::CellReq;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

/// How long a job runs between looks at the time: about 10 ms.
const SLICE: u32 = 500_000;

/// A request for a CPU worker.
pub(crate) struct Ask<P> {
    /// Its loop, and that loop's number for it.
    pub back: usize,
    pub id: u64,
    pub org: String,
    pub proc: usize,
    pub app: Arc<App>,
    pub code: Arc<Code<P>>,
    pub environ: Arc<Vec<Vec<u8>>>,
    pub req: CellReq,
    /// Set: nobody wants it any more.
    pub gone: Arc<AtomicBool>,
    /// What it waited for: the host call's result, and what `pg_read` gets.
    pub answers: Receiver<(u64, Vec<u8>)>,
}

/// What a job tells its loop.
pub(crate) enum Say {
    /// It waits for this.
    Op { id: u64, op: DbOp },
    /// It's over: the answer or why not (and what it had printed), its
    /// `send`s, and the time it had its thread, waits left out.
    Done { id: u64, answer: Result<Vec<u8>, String>, said: String, out: Vec<WsOut>, ns: u64 },
}

pub(crate) struct Cpu<P> {
    line: Mutex<Line<P>>,
    ready: Condvar,
    /// The loops: where to say, and what wakes them.
    loops: Vec<(Sender<Say>, Arc<mio::Waker>)>,
    /// Threads: none, and a node takes no CPU work.
    pub threads: usize,
}

struct Line<P> {
    waiting: VecDeque<Ask<P>>,
    running: Vec<Arc<AtomicBool>>,
    /// When each org last had a thread, in turns.
    turns: HashMap<String, u64>,
    turn: u64,
    closed: bool,
}

impl<P> Cpu<P> {
    pub fn new(threads: usize, loops: Vec<(Sender<Say>, Arc<mio::Waker>)>) -> Cpu<P> {
        Cpu { line: Mutex::new(Line { waiting: VecDeque::new(), running: vec![], turns: HashMap::new(), turn: 0, closed: false }), ready: Condvar::new(), loops, threads }
    }

    /// In line, unless `most` of its process are already.
    pub fn push(&self, a: Ask<P>, most: usize) -> bool {
        let mut l = self.line.lock().unwrap();
        if l.closed || self.threads == 0 || l.waiting.iter().filter(|w| w.proc == a.proc).count() >= most {
            return false;
        }
        l.waiting.push_back(a);
        self.ready.notify_one();
        true
    }

    /// Out of the line. False: it isn't in it (it runs, or ran).
    pub fn forget(&self, back: usize, id: u64) -> bool {
        let mut l = self.line.lock().unwrap();
        let at = l.waiting.iter().position(|w| (w.back, w.id) == (back, id));
        at.and_then(|i| l.waiting.remove(i)).is_some()
    }

    /// Jobs waiting and running.
    pub fn load(&self) -> (u64, u64) {
        let l = self.line.lock().unwrap();
        (l.waiting.len() as u64, l.running.len() as u64)
    }

    /// The next job: the oldest of the org that has waited longest for a
    /// thread, so one with a thousand jobs doesn't hold up one with one.
    /// `None` once closed.
    fn next(&self) -> Option<Ask<P>> {
        let mut l = self.line.lock().unwrap();
        loop {
            if l.closed {
                return None;
            }
            let at = (0..l.waiting.len()).min_by_key(|&i| (l.turns.get(&l.waiting[i].org).copied().unwrap_or(0), i));
            if let Some(a) = at.and_then(|i| l.waiting.remove(i)) {
                l.turn += 1;
                let turn = l.turn;
                l.turns.insert(a.org.clone(), turn);
                l.running.push(a.gone.clone());
                return Some(a);
            }
            l = self.ready.wait(l).unwrap();
        }
    }

    fn over(&self, gone: &Arc<AtomicBool>) {
        self.line.lock().unwrap().running.retain(|r| !Arc::ptr_eq(r, gone));
    }

    /// The node is stopping: so do the threads, and what they run.
    pub fn close(&self) {
        let mut l = self.line.lock().unwrap();
        l.closed = true;
        l.waiting.clear();
        for r in &l.running {
            r.store(true, Relaxed);
        }
        self.ready.notify_all();
    }

    fn say(&self, back: usize, s: Say) {
        let (tx, waker) = &self.loops[back];
        let _ = tx.send(s);
        let _ = waker.wake();
    }
}

/// A CPU thread's life.
pub(crate) fn work<E: Engine>(eng: &E, cpu: &Cpu<E::Program>) {
    step_back();
    while let Some(a) = cpu.next() {
        let (back, id, gone) = (a.back, a.id, a.gone.clone());
        // A bug of ours in one job isn't the end of the thread, which would
        // leave the node one short for good.
        let (answer, said, out, ns) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(eng, cpu, a))).unwrap_or_else(|_| (Err("the host failed".into()), String::new(), vec![], 0));
        cpu.over(&gone);
        cpu.say(back, Say::Done { id, answer, said, out, ns });
    }
}

/// Behind the event loops when there isn't enough CPU for both. (On Linux a
/// thread has its own priority; elsewhere it's left as it is.)
fn step_back() {
    #[cfg(target_os = "linux")]
    if let Err(e) = combd_wall::nice_thread() {
        eprintln!("combd     a CPU thread runs at the loops' priority: {e}");
    }
}

type Ran = (Result<Vec<u8>, String>, String, Vec<WsOut>, u64);

fn job<E: Engine>(eng: &E, cpu: &Cpu<E::Program>, a: Ask<E::Program>) -> Ran {
    let limit = a.app.procs[a.proc].cpu.map(|c| c.run).unwrap_or_default();
    let begun = Instant::now();
    let stop = Stop { until: begun + limit, gone: a.gone.clone() };
    let mut waited = std::time::Duration::ZERO;
    let mut cell = match fresh(eng, &a.app, &a.code, a.proc, &a.environ) {
        Ok(c) => c,
        Err(e) => return (Err(format!("can't start a cell: {e}")), String::new(), vec![], 0),
    };
    cell.host().stop = Some(stop.clone());
    let answer = (|| {
        let req = as_taken(&mut cell.vm, a.req);
        crate::start(&mut cell.vm, &req, &mut cell.st)?;
        // Ask the loop, and wait here for what comes of it.
        let mut ask = |op| {
            let at = Instant::now();
            cpu.say(a.back, Say::Op { id: a.id, op });
            // (Its time runs out, or its client leaves, in a wait too.)
            let left = stop.until.saturating_duration_since(at);
            let r = a.answers.recv_timeout(left).map_err(|_| stop.check().err().unwrap_or_else(|| "the node is stopping".into()));
            waited += at.elapsed();
            r
        };
        loop {
            stop.check()?;
            match cell.vm.run(SLICE) {
                Outcome::HostCall { import, args } => {
                    crate::serve(&mut cell.vm, import, &args, &mut cell.st)?;
                    if let Some(op) = cell.st.pending.take() {
                        let (value, out) = ask(op)?;
                        cell.answer(true, value, out);
                    }
                }
                // Out of its slice, or (compiled) waiting.
                Outcome::Yield => {
                    if let Some(op) = cell.vm.db_pending() {
                        let (value, out) = ask(op)?;
                        cell.answer(false, value, out);
                    }
                }
                Outcome::Done(r) => return Ok(crate::response(&cell.vm, &r)),
                // Stopped inside compiled code: why.
                Outcome::Trap(t) => return Err(stop.check().err().unwrap_or(t)),
            }
        }
    })();
    let out = if answer.is_ok() { std::mem::take(&mut cell.host().ws_out) } else { vec![] };
    let said = if answer.is_err() { said(&mut cell) } else { String::new() };
    (answer, said, out, (begun.elapsed() - waited).as_nanos() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu(threads: usize) -> Cpu<()> {
        Cpu::new(threads, vec![])
    }

    fn ask(org: &str, proc: usize, id: u64) -> Ask<()> {
        let (_, answers) = std::sync::mpsc::channel();
        Ask { back: 0, id, org: org.into(), proc, app: Arc::new(App::empty()), code: Arc::new(Code::empty()), environ: Arc::default(), req: "api GET /".into(), gone: Arc::default(), answers }
    }

    #[test]
    fn orgs_take_turns() {
        let c = cpu(1);
        for i in 0..4 {
            assert!(c.push(ask("big", 0, i), 9));
        }
        assert_eq!(c.next().unwrap().id, 0);
        assert!(c.push(ask("small", 1, 10), 9) && c.push(ask("small", 1, 11), 9));
        let ids: Vec<u64> = (0..5).map(|_| c.next().unwrap().id).collect();
        assert_eq!(ids, [10, 1, 11, 2, 3]);
    }

    #[test]
    fn a_line_is_as_long_as_its_process_says() {
        let c = cpu(1);
        assert!(c.push(ask("a", 0, 1), 2) && c.push(ask("a", 0, 2), 2));
        assert!(!c.push(ask("a", 0, 3), 2));
        assert!(c.push(ask("a", 1, 4), 2), "another process has its own");
        assert!(c.forget(0, 1) && !c.forget(0, 1));
        assert!(c.push(ask("a", 0, 5), 2), "one left");
        assert_eq!(c.load(), (3, 0));
        let a = c.next().unwrap();
        assert_eq!((a.id, c.load()), (2, (2, 1)));
        assert!(!c.forget(0, 2), "it runs");
        c.close();
        assert!(a.gone.load(Relaxed) && c.next().is_none() && !c.push(ask("a", 0, 6), 2));
        c.over(&a.gone);
        assert_eq!(c.load(), (0, 0));
        assert!(!cpu(0).push(ask("a", 0, 1), 2), "no threads, no work");
    }
}
