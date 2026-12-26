//! Bodies as streams, for combd/src/tests/streams.rs: what the plain worker
//! there does, and what only an async one can.

use super::start_and_drop;
use combd_sdk::task::{self, stream};
use combd_sdk::{Request, Response};
use std::cell::Cell;

thread_local! {
    /// How many requests heard that their client was gone.
    static GONE: Cell<u32> = const { Cell::new(0) };
    static ASKING: Cell<u32> = const { Cell::new(0) };
    /// Bytes `pour` has handed over.
    static POURED: Cell<usize> = const { Cell::new(0) };
}

fn gone() {
    GONE.set(GONE.get() + 1);
}

async fn begin() -> stream::Answer {
    stream::start(Response { status: 200, headers: vec![], body: vec![] }).await
}

pub async fn worker(req: &Request<'_>, what: &str) -> Response {
    match what {
        "echo" | "e" => {
            let mut a = begin().await;
            loop {
                match stream::read().await {
                    Ok(Some(b)) if a.write(&b).await.is_ok() => {}
                    Ok(None) => break,
                    _ => {
                        gone();
                        break;
                    }
                }
            }
            a.done()
        }
        "count" | "c" => {
            let mut sum = 0u64;
            loop {
                match stream::read().await {
                    Ok(Some(b)) => sum += b.len() as u64,
                    Ok(None) => break,
                    Err(stream::Gone) => {
                        gone();
                        break;
                    }
                }
            }
            let mut a = begin().await;
            let _ = a.write(&sum.to_le_bytes()).await;
            a.done()
        }
        "no" | "n" => Response::text(200, "no thanks"),
        "x" => {
            begin().await.write(b"hello").await.unwrap();
            panic!("in the middle of its answer");
        }
        "pour" | "p" => {
            let mut a = begin().await;
            while a.write(&[b'x'; 65536]).await.is_ok() {
                POURED.set(POURED.get() + 65536);
            }
            gone();
            a.done()
        }
        "poured" => Response::text(200, &POURED.get().to_string()),
        // How many heard their client go. (Of those that ask at once, one is
        // told: the test adds up what every cell says.)
        "lost" | "l" => {
            ASKING.set(ASKING.get() + 1);
            let first = ASKING.get() == 1;
            let _ = stream::read_all(9).await;
            ASKING.set(ASKING.get() - 1);
            Response::text(200, &if first { GONE.get() } else { 0 }.to_string())
        }
        // Begun, and then something else.
        "open" => {
            let _ = begin().await.write(b"hello").await;
            Response::text(500, "it changed its mind")
        }
        // A write that's dropped with some of it not handed over.
        "hole" => {
            let mut a = begin().await;
            let _ = a.write(b"hello").await;
            start_and_drop(a.write(&vec![b'x'; 1 << 20])).await;
            task::sleep(50).await;
            a.done()
        }
        // Reads all of it and writes as much, at once: whichever the client
        // does first.
        "both" => {
            let n = req.query("n").unwrap().parse().unwrap();
            let read = async { stream::read_all(usize::MAX).await.unwrap().unwrap().len() };
            let write = async {
                let mut a = begin().await;
                a.write(&vec![b'y'; n]).await.unwrap();
                a
            };
            let (got, a) = task::join(read, write).await;
            assert_eq!(got, n);
            a.done()
        }
        // An echo that gives up every other read and write, and starts over.
        "again" => {
            let mut a = begin().await;
            loop {
                start_and_drop(stream::read()).await;
                task::sleep(1).await;
                let next = stream::read().await.unwrap();
                // (With none before it on their way, a write's bytes are
                // handed over at once.)
                a.write(&[]).await.unwrap();
                let Some(b) = next else { return a.done() };
                start_and_drop(a.write(&b)).await;
            }
        }
        // It answers, and leaves work that reads on.
        "left" => {
            task::spawn(async {
                assert_eq!(stream::read().await, Err(stream::Gone));
                assert_eq!(stream::read().await, Err(stream::Gone));
            });
            task::sleep(1).await;
            Response::text(200, "bye")
        }
        // Its answer begins, and that's all.
        "dawdle" => {
            let a = begin().await;
            task::sleep(100_000).await;
            a.done()
        }
        // It reads nothing, for a while.
        "hold" => {
            task::sleep(1000).await;
            Response::text(200, &format!("{:?}", stream::read_all(usize::MAX).await.map(|b| b.map(|b| b.len()))))
        }
        #[cfg(target_arch = "wasm32")]
        "memory" => Response::text(200, &(core::arch::wasm32::memory_size(0) << 16).to_string()),
        _ => Response::text(404, "not found"),
    }
}
