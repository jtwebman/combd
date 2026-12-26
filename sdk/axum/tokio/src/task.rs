//! Tasks, on combd's. One belongs to the request that spawned it, and is
//! dropped with it, 60 s after the request came at the latest.

pub use real::task::{coop, futures, unconstrained, LocalKey, Unconstrained};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

/// Which task it is, of all this instance has had.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Id(u64);

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The task never gave anything: it was aborted, or its request ended. (Not
/// a panic. That ends the instance.)
#[derive(Debug)]
pub struct JoinError(Id);

impl JoinError {
    pub fn id(&self) -> Id {
        self.0
    }
    pub fn into_panic(self) -> Box<dyn std::any::Any + Send> {
        panic!("a task that was cancelled has no panic")
    }
    pub fn is_cancelled(&self) -> bool {
        true
    }
    pub fn is_panic(&self) -> bool {
        false
    }
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "task {} was cancelled", self.0)
    }
}

impl std::error::Error for JoinError {}

impl From<JoinError> for std::io::Error {
    fn from(e: JoinError) -> std::io::Error {
        std::io::Error::other(e)
    }
}

/// What the next task to be done gets for its `State::done`.
static DONE: AtomicU64 = AtomicU64::new(1);
/// The next one's `Id`.
static NEXT: AtomicU64 = AtomicU64::new(1);

/// What a task's handles tell it, and it them.
struct State {
    id: Id,
    /// When it was done, counted in tasks. 0: it isn't.
    done: u64,
    abort: bool,
    task: Option<Waker>,
}

/// What it gave, once it has, and who waits for that.
type Out<T> = (Option<Result<T, JoinError>>, Option<Waker>);

/// The task itself. Dropped before it's done, it was cancelled.
struct Run<F: Future> {
    work: Option<Pin<Box<F>>>,
    state: AbortHandle,
    out: Arc<Mutex<Out<F::Output>>>,
}

impl<F: Future> Run<F> {
    /// `None`: it was cancelled.
    fn end(&mut self, out: Option<F::Output>) {
        // (What it holds goes first, as in tokio. And no lock is held while
        // anyone's drop or waker runs.)
        self.work = None;
        let id = {
            let mut s = self.state.0.lock().unwrap();
            if s.done > 0 {
                return;
            }
            (s.done, s.task) = (DONE.fetch_add(1, Relaxed), None);
            s.id
        };
        let waker = {
            let mut o = self.out.lock().unwrap();
            o.0 = Some(out.ok_or(JoinError(id)));
            o.1.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

impl<F: Future> Future for Run<F> {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let abort = {
            let mut s = self.state.0.lock().unwrap();
            s.task = Some(cx.waker().clone());
            s.abort
        };
        if abort {
            self.end(None);
            return Poll::Ready(());
        }
        let Some(work) = self.work.as_mut() else { return Poll::Ready(()) };
        let Poll::Ready(v) = work.as_mut().poll(cx) else { return Poll::Pending };
        self.end(Some(v));
        Poll::Ready(())
    }
}

impl<F: Future> Drop for Run<F> {
    fn drop(&mut self) {
        self.end(None);
    }
}

// (Nothing in `Run` is pinned in place: its work is in a box.)
impl<F: Future> Unpin for Run<F> {}

pub struct JoinHandle<T> {
    state: AbortHandle,
    out: Arc<Mutex<Out<T>>>,
}

impl<T> JoinHandle<T> {
    pub fn id(&self) -> Id {
        self.state.id()
    }
    pub fn abort(&self) {
        self.state.abort();
    }
    pub fn is_finished(&self) -> bool {
        self.state.is_finished()
    }
    pub fn abort_handle(&self) -> AbortHandle {
        self.state.clone()
    }
}

impl<T> std::fmt::Debug for JoinHandle<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinHandle").field("id", &self.id()).finish()
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = Result<T, JoinError>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut o = self.out.lock().unwrap();
        match o.0.take() {
            Some(out) => Poll::Ready(out),
            None if self.is_finished() => panic!("JoinHandle polled after completion"),
            None => {
                o.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

#[derive(Clone)]
pub struct AbortHandle(Arc<Mutex<State>>);

impl AbortHandle {
    pub fn id(&self) -> Id {
        self.0.lock().unwrap().id
    }
    pub fn abort(&self) {
        let waker = {
            let mut s = self.0.lock().unwrap();
            s.abort = true;
            s.task.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
    pub fn is_finished(&self) -> bool {
        self.0.lock().unwrap().done > 0
    }
}

impl std::fmt::Debug for AbortHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AbortHandle").field("id", &self.id()).finish()
    }
}

/// Every other task and request that's ready goes first. (The real one, with
/// no runtime under it, is back at once, and a loop on it would keep the host
/// out for ever.)
pub async fn yield_now() {
    combd_sdk::task::sleep(0).await
}

/// (`Send`, though a cell has one thread: what compiles here compiles
/// elsewhere too.)
pub fn spawn<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    spawn_local(work)
}

pub fn spawn_local<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + 'static,
    F::Output: 'static,
{
    let state = AbortHandle(Arc::new(Mutex::new(State { id: Id(NEXT.fetch_add(1, Relaxed)), done: 0, abort: false, task: None })));
    let out = Arc::new(Mutex::new((None, None)));
    combd_sdk::task::spawn(Run { work: Some(Box::pin(work)), state: state.clone(), out: out.clone() });
    JoinHandle { state, out }
}

/// A cell has one thread, so this runs on it, and every request of the
/// instance waits until it's done.
pub fn spawn_blocking<F, R>(work: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    spawn(async move { work() })
}

/// As `spawn_blocking`: the whole instance waits.
pub fn block_in_place<R>(work: impl FnOnce() -> R) -> R {
    work()
}

/// A cell has one thread, so every task is as good as local.
#[derive(Debug, Default)]
pub struct LocalSet(());

impl LocalSet {
    pub fn new() -> LocalSet {
        LocalSet(())
    }
    pub fn spawn_local<F>(&self, work: F) -> JoinHandle<F::Output>
    where
        F: Future + 'static,
        F::Output: 'static,
    {
        spawn_local(work)
    }
    pub async fn run_until<F: Future>(&self, work: F) -> F::Output {
        work.await
    }
}

/// Tasks to wait for as they end. Dropped, it aborts those that are left.
// ponytail: each wake looks at every task that's left; a list of those that
// are done if someone holds thousands.
pub struct JoinSet<T>(Vec<JoinHandle<T>>);

impl<T: 'static> JoinSet<T> {
    pub fn new() -> JoinSet<T> {
        JoinSet(Vec::new())
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn spawn<F>(&mut self, work: F) -> AbortHandle
    where
        F: Future<Output = T> + Send + 'static,
        T: Send,
    {
        let h = spawn(work);
        let abort = h.abort_handle();
        self.0.push(h);
        abort
    }
    pub fn spawn_blocking<F>(&mut self, work: F) -> AbortHandle
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send,
    {
        self.spawn(async move { work() })
    }
    pub async fn join_next(&mut self) -> Option<Result<T, JoinError>> {
        std::future::poll_fn(|cx| self.poll_join_next(cx)).await
    }
    pub fn poll_join_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<T, JoinError>>> {
        if self.0.is_empty() {
            return Poll::Ready(None);
        }
        // The one that was done first, as in tokio. If none is, every one
        // left wakes this.
        let mut first = None;
        for (i, h) in self.0.iter().enumerate() {
            let done = h.state.0.lock().unwrap().done;
            match done {
                0 => h.out.lock().unwrap().1 = Some(cx.waker().clone()),
                at if first.is_none_or(|f| (at, i) < f) => first = Some((at, i)),
                _ => {}
            }
        }
        let Some((_, i)) = first else { return Poll::Pending };
        let h = self.0.remove(i);
        let out = h.out.lock().unwrap().0.take();
        Poll::Ready(out)
    }
    pub fn try_join_next(&mut self) -> Option<Result<T, JoinError>> {
        match self.poll_join_next(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(out) => out,
            Poll::Pending => None,
        }
    }
    /// All of them. (Like tokio's, it panics if one was cancelled.)
    pub async fn join_all(mut self) -> Vec<T> {
        let mut all = Vec::with_capacity(self.len());
        while let Some(out) = self.join_next().await {
            all.push(out.unwrap());
        }
        all
    }
    pub fn abort_all(&mut self) {
        self.0.iter().for_each(JoinHandle::abort);
    }
    pub async fn shutdown(&mut self) {
        self.abort_all();
        while self.join_next().await.is_some() {}
    }
    /// Let them go on by themselves.
    pub fn detach_all(&mut self) {
        self.0.clear();
    }
}

impl<T: 'static> Default for JoinSet<T> {
    fn default() -> JoinSet<T> {
        JoinSet::new()
    }
}

impl<T> std::fmt::Debug for JoinSet<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinSet").field("len", &self.0.len()).finish()
    }
}

impl<T> Drop for JoinSet<T> {
    fn drop(&mut self) {
        self.0.iter().for_each(JoinHandle::abort);
    }
}
