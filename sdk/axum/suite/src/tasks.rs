//! What tokio does, a line for each. (No two things at the same time, so
//! that their order is the same each time.)

use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify, RwLock, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{interval, sleep, timeout, Instant, MissedTickBehavior};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

struct Drops(Arc<Mutex<Vec<&'static str>>>, &'static str);

impl Drop for Drops {
    fn drop(&mut self) {
        self.0.lock().unwrap().push(self.1);
    }
}

tokio::task_local!(static WHO: &'static str);

pub async fn all() -> String {
    let mut out = vec![];
    let mut say = |what: &str, got: String| out.push(format!("{what}: {got}"));

    say("spawn", format!("{:?}", tokio::spawn(async { 7 }).await.unwrap()));
    say("spawn_blocking", format!("{:?}", tokio::task::spawn_blocking(|| 8).await.unwrap()));

    let drops = Arc::new(Mutex::new(vec![]));
    let held = Drops(drops.clone(), "held");
    let h = tokio::spawn(async move {
        let _held = held;
        sleep(ms(5000)).await;
    });
    sleep(ms(10)).await;
    say("finished before abort", h.is_finished().to_string());
    h.abort();
    let e = h.await.unwrap_err();
    say("abort", format!("{} {} {:?}", e.is_cancelled(), e.is_panic(), drops.lock().unwrap()));

    let h = tokio::spawn(async { 1 });
    let a = h.abort_handle();
    sleep(ms(10)).await;
    a.abort();
    say("abort when done", format!("{} {:?}", a.is_finished(), h.await.ok()));

    let mut set = JoinSet::new();
    for n in [60, 20, 40] {
        set.spawn(async move {
            sleep(ms(n)).await;
            n
        });
    }
    sleep(ms(100)).await;
    let mut order = vec![];
    while let Some(n) = set.join_next().await {
        order.push(n.unwrap());
    }
    say("JoinSet, all done before", format!("{order:?}"));
    for n in [60, 20, 40] {
        set.spawn(async move {
            sleep(ms(n)).await;
            n
        });
    }
    let first = set.join_next().await.unwrap().unwrap();
    say("JoinSet, as they end", format!("{first} and {} left", set.len()));
    drop(set);

    let d = drops.clone();
    let mut set = JoinSet::new();
    set.spawn(async move {
        let _held = Drops(d, "in a set");
        sleep(ms(5000)).await;
    });
    sleep(ms(10)).await;
    drop(set);
    sleep(ms(10)).await;
    say("JoinSet dropped", format!("{:?}", drops.lock().unwrap()));

    let t = Instant::now();
    let late = timeout(ms(30), sleep(ms(5000))).await;
    say("timeout", format!("{} {}", late.unwrap_err(), t.elapsed() >= ms(30) && t.elapsed() < ms(1000)));
    say("timeout in time", format!("{:?}", timeout(ms(5000), async { 1 }).await));
    say("no timeout at all", format!("{:?}", timeout(Duration::MAX, async { sleep(ms(5)).await }).await));

    let t = Instant::now();
    let mut beat = interval(ms(30));
    for _ in 0..4 {
        beat.tick().await;
    }
    say("interval", (t.elapsed() >= ms(90) && t.elapsed() < ms(1000)).to_string());
    for how in [MissedTickBehavior::Burst, MissedTickBehavior::Skip, MissedTickBehavior::Delay] {
        let mut beat = interval(ms(100));
        beat.set_missed_tick_behavior(how);
        let first = beat.tick().await;
        sleep(ms(250)).await;
        // (Rounded down, as a sleep is never exact.)
        let mut at = vec![];
        for _ in 0..3 {
            at.push((beat.tick().await - first).as_millis() / 50 * 50);
        }
        say(&format!("interval, {how:?}"), format!("{at:?}"));
    }

    let pause = sleep(ms(5000));
    tokio::pin!(pause);
    pause.as_mut().reset(Instant::now() + ms(10));
    let got = tokio::select! {
        () = &mut pause => "the timer",
        () = sleep(ms(1000)) => "the other",
    };
    say("reset", format!("{got} {}", pause.is_elapsed()));

    let (tx, mut rx) = mpsc::channel(1);
    let sender = tokio::spawn(async move {
        for i in 0..3 {
            tx.send(i).await.unwrap();
        }
    });
    let mut got = vec![];
    while let Some(i) = rx.recv().await {
        got.push(i);
    }
    sender.await.unwrap();
    say("mpsc", format!("{got:?}"));
    let (tx, rx) = oneshot::channel::<()>();
    drop(tx);
    say("oneshot", format!("{:?}", rx.await));
    let (tx, mut rx) = broadcast::channel(2);
    for i in 0..4 {
        tx.send(i).unwrap();
    }
    say("broadcast", format!("{:?} {:?}", rx.recv().await, rx.recv().await));
    let (tx, mut rx) = watch::channel(0);
    tokio::spawn(async move {
        sleep(ms(5)).await;
        tx.send(1).unwrap();
    });
    rx.changed().await.unwrap();
    say("watch", format!("{}", *rx.borrow()));

    let (notify, lock, places) = (Arc::new(Notify::new()), Arc::new(RwLock::new(0)), Arc::new(Semaphore::new(2)));
    let (n, l) = (notify.clone(), lock.clone());
    tokio::spawn(async move {
        *l.write().await += 5;
        n.notify_one();
    });
    notify.notified().await;
    say("notify", format!("{}", *lock.read().await));
    let (a, b) = (places.clone().acquire_owned().await.unwrap(), places.acquire().await.unwrap());
    say("semaphore", format!("{}", timeout(ms(10), places.acquire()).await.is_err()));
    drop((a, b));

    let (tracker, stop) = (tokio_util::task::TaskTracker::new(), tokio_util::sync::CancellationToken::new());
    let s = stop.clone();
    let h = tracker.spawn(async move { s.run_until_cancelled(sleep(ms(5000))).await });
    tracker.close();
    stop.cancel();
    tracker.wait().await;
    say("tokio-util", format!("{:?}", h.await.unwrap()));

    say("task_local", WHO.scope("ann", async { WHO.with(|w| w.to_string()) }).await);
    let (a, b) = tokio::join!(async { sleep(ms(5)).await; 1 }, async { 2 });
    say("join", format!("{a} {b}"));
    let r = tokio::try_join!(async { Ok::<_, &str>(1) }, async { Err::<i32, _>("no") });
    say("try_join", format!("{r:?}"));
    // It lets timers and requests in, not only this one's tasks.
    let slept = Arc::new(Mutex::new(false));
    let s = slept.clone();
    tokio::spawn(async move {
        sleep(ms(5)).await;
        *s.lock().unwrap() = true;
    });
    while !*slept.lock().unwrap() {
        tokio::task::yield_now().await;
    }
    say("yield_now", "all had their turn".into());
    out.join("\n")
}
