//! Time, on combd's timers, which are whole milliseconds.

pub use real::time::Instant;
pub use std::time::Duration;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{ready, Context, Poll};

pub mod error {
    #[derive(Debug, PartialEq, Eq)]
    pub struct Elapsed(pub(super) ());

    impl std::fmt::Display for Elapsed {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("deadline has elapsed")
        }
    }

    impl std::error::Error for Elapsed {}

    impl From<Elapsed> for std::io::Error {
        fn from(_: Elapsed) -> std::io::Error {
            std::io::ErrorKind::TimedOut.into()
        }
    }
}

/// `after` from `from`. One that's too far off is 30 years, as in tokio.
fn later(from: Instant, after: Duration) -> Instant {
    from.checked_add(after).unwrap_or_else(|| from + Duration::from_secs(86400 * 365 * 30))
}

pub struct Sleep {
    at: Instant,
    /// The host's timer, from the first poll, and the request it's for. It's
    /// lost if that request runs out of time first, so another's task needs
    /// its own. (An interval in the app's state.)
    wait: Option<(u64, Pin<Box<dyn Future<Output = ()> + Send + Sync>>)>,
}

impl Sleep {
    pub fn deadline(&self) -> Instant {
        self.at
    }
    pub fn is_elapsed(&self) -> bool {
        Instant::now() >= self.at
    }
    pub fn reset(mut self: Pin<&mut Self>, at: Instant) {
        (self.at, self.wait) = (at, None);
    }
}

impl std::fmt::Debug for Sleep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sleep").field("deadline", &self.at).finish()
    }
}

impl Future for Sleep {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            let left = self.at.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.wait = None;
                return Poll::Ready(());
            }
            // (The clock may still be short of it when the timer is done.)
            let ms = left.as_nanos().div_ceil(1_000_000) as u64;
            let req = combd_sdk::task::request();
            self.wait.take_if(|w| w.0 != req);
            let wait = self.wait.get_or_insert_with(|| (req, Box::pin(combd_sdk::task::sleep(ms))));
            ready!(wait.1.as_mut().poll(cx));
            self.wait = None;
        }
    }
}

pub fn sleep(time: Duration) -> Sleep {
    sleep_until(later(Instant::now(), time))
}

pub fn sleep_until(at: Instant) -> Sleep {
    Sleep { at, wait: None }
}

pin_project_lite::pin_project! {
    #[derive(Debug)]
    pub struct Timeout<T> {
        #[pin]
        work: T,
        late: Sleep,
    }
}

impl<T> Timeout<T> {
    pub fn get_ref(&self) -> &T {
        &self.work
    }
    pub fn get_mut(&mut self) -> &mut T {
        &mut self.work
    }
    pub fn into_inner(self) -> T {
        self.work
    }
}

impl<T: Future> Future for Timeout<T> {
    type Output = Result<T::Output, error::Elapsed>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let me = self.project();
        // The work first: most is ready at once, and needs no timer.
        if let Poll::Ready(v) = me.work.poll(cx) {
            return Poll::Ready(Ok(v));
        }
        Pin::new(me.late).poll(cx).map(|()| Err(error::Elapsed(())))
    }
}

pub fn timeout<F: IntoFuture>(within: Duration, work: F) -> Timeout<F::IntoFuture> {
    timeout_at(later(Instant::now(), within), work)
}

pub fn timeout_at<F: IntoFuture>(at: Instant, work: F) -> Timeout<F::IntoFuture> {
    Timeout { work: work.into_future(), late: sleep_until(at) }
}

/// What an [`Interval`] does about beats that went by unseen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MissedTickBehavior {
    /// All of them now, one after another.
    #[default]
    Burst,
    /// The next is a whole period from now.
    Delay,
    /// The next is when it would have been.
    Skip,
}

#[derive(Debug)]
pub struct Interval {
    next: Sleep,
    period: Duration,
    missed: MissedTickBehavior,
}

/// The first beat is at once.
#[track_caller]
pub fn interval(period: Duration) -> Interval {
    interval_at(Instant::now(), period)
}

#[track_caller]
pub fn interval_at(start: Instant, period: Duration) -> Interval {
    assert!(period > Duration::ZERO, "`period` must be non-zero.");
    Interval { next: sleep_until(start), period, missed: MissedTickBehavior::Burst }
}

impl Interval {
    pub async fn tick(&mut self) -> Instant {
        std::future::poll_fn(|cx| self.poll_tick(cx)).await
    }
    pub fn poll_tick(&mut self, cx: &mut Context<'_>) -> Poll<Instant> {
        ready!(Pin::new(&mut self.next).poll(cx));
        let (due, now) = (self.next.at, Instant::now());
        // (5 ms late is on time, as in tokio.)
        let next = if now > due + Duration::from_millis(5) {
            match self.missed {
                MissedTickBehavior::Burst => later(due, self.period),
                MissedTickBehavior::Delay => later(now, self.period),
                MissedTickBehavior::Skip => {
                    let past = (now - due).as_nanos() % self.period.as_nanos();
                    later(now, self.period - Duration::from_nanos(past.try_into().unwrap_or(0)))
                }
            }
        } else {
            later(due, self.period)
        };
        self.reset_at(next);
        Poll::Ready(due)
    }
    pub fn reset(&mut self) {
        self.reset_after(self.period);
    }
    pub fn reset_immediately(&mut self) {
        self.reset_at(Instant::now());
    }
    pub fn reset_after(&mut self, after: Duration) {
        self.reset_at(later(Instant::now(), after));
    }
    pub fn reset_at(&mut self, at: Instant) {
        Pin::new(&mut self.next).reset(at);
    }
    pub fn period(&self) -> Duration {
        self.period
    }
    pub fn missed_tick_behavior(&self) -> MissedTickBehavior {
        self.missed
    }
    pub fn set_missed_tick_behavior(&mut self, how: MissedTickBehavior) {
        self.missed = how;
    }
}
