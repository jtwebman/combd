//! Fetches that stream, from a plain worker, for combd/src/tests/relay.rs.
//! (guest-sdk/src/relay.rs does the same in an async one.)

use combd_sdk::fetch::{Fetch, Kind, Open};
use combd_sdk::{cell, json, stream, Request, Response};

fn to(req: &Request) -> String {
    format!("http://127.0.0.1:{}/{}", req.query("port").unwrap_or("1"), req.query("path").unwrap_or(""))
}

fn failed(e: combd_sdk::fetch::Error) -> Response {
    Response::json(599, &json!({ "kind": format!("{:?}", e.kind), "sent": e.sent, "error": e.message }))
}

fn get(req: &Request) -> Open {
    Fetch::get(&to(req)).open()
}

fn handle(req: Request) -> Response {
    match req.route() {
        // The client's body to a server, and its answer to the client, each
        // as it comes.
        "/relay" => {
            let up = Fetch::new("PUT", &to(&req)).streamed(req.query("length").map(|n| n.parse().unwrap())).open();
            loop {
                match stream::read() {
                    Ok(Some(b)) if up.write(&b).is_ok() => {}
                    // (Over already: its answer says why.)
                    Ok(_) => break,
                    Err(stream::Gone) => return Response::text(400, "gone"),
                }
            }
            let head = match up.answer() {
                Ok(a) => a,
                Err(e) => return failed(e),
            };
            let mut a = stream::start(Response { status: head.status, headers: vec![], body: vec![] });
            while let Some(b) = up.read().expect("an answer cut off isn't passed on as whole") {
                if a.write(&b).is_err() {
                    break;
                }
            }
            a.done()
        }
        // The same, and none of it comes here.
        "/pipe" if req.method == "GET" => {
            let up = get(&req);
            up.answer().unwrap();
            up.pipe_answer(Response::text(200, ""))
        }
        "/pipe" => {
            let up = Fetch::new("PUT", &to(&req)).streamed(req.query("length").map(|n| n.parse().unwrap())).open();
            if req.query("first").is_some() {
                let b = stream::read().unwrap().unwrap();
                up.write(&b).unwrap();
            }
            if up.pipe_body().is_err() {
                return Response::text(400, "gone");
            }
            assert_eq!(stream::read(), Err(stream::Gone), "it isn't the cell's any more");
            let head = match up.answer() {
                Ok(a) => a,
                Err(e) => return failed(e),
            };
            let a = up.pipe_answer(Response { status: head.status, headers: vec![], body: b"> ".to_vec() });
            assert!(req.query("crash").is_none(), "after it's piped");
            a
        }
        // What can't be piped breaks off.
        "/mispipe" => {
            let msg = |m: &str, more: &str| format!("{{\"method\":\"{m}\",\"url\":{:?}{more}}}\n", to(&req));
            let open = |m: String| unsafe { fetch_open(m.as_ptr(), m.len() as u32) };
            let (a, b) = (open(msg("GET", "")), open(msg("PUT", ",\"stream\":true")));
            let mut all = vec![];
            unsafe {
                all.push(pipe_answer(a)); // the client's answer hasn't begun
                all.push(pipe_body(99999)); // no such fetch
                all.push(pipe_body(b)); // yes
                all.push(pipe_body(b)); // it is already
                all.push(fetch_write(b, "x".as_ptr(), 1));
            }
            stream::start(Response::text(200, "").header("x", &format!("{all:?}"))).done()
        }
        "/leave" => {
            let _up = get(&req);
            let up = get(&req);
            let head = up.answer().unwrap();
            Response::text(200, &head.status.to_string())
        }
        "/crash" => {
            let up = get(&req);
            up.answer().unwrap();
            panic!("with a fetch at work");
        }
        "/take" => {
            let up = get(&req);
            up.answer().unwrap();
            let mut n = 0;
            let end = loop {
                match up.read() {
                    Ok(Some(b)) => n += b.len(),
                    end => break end,
                }
            };
            Response::text(200, &format!("{n} {end:?}"))
        }
        // Another request's fetch, by its handle, which is easily guessed.
        "/steal" => {
            let h: u64 = req.query("h").unwrap().parse().unwrap();
            let all = unsafe { [fetch_answer(h), fetch_read(h, 9), fetch_write(h, "x".as_ptr(), 1), fetch_end(h), fetch_close(h)] };
            Response::json(200, &json!(all))
        }
        "/mine" => {
            let msg = format!("{{\"url\":{:?}}}\n", to(&req));
            let h = unsafe { fetch_open(msg.as_ptr(), msg.len() as u32) };
            let mut a = stream::start(Response { status: 200, headers: vec![], body: h.to_string().into() });
            while let Ok(Some(_)) = stream::read() {}
            let ok = unsafe { fetch_answer(h) > 0 && fetch_close(h) == 0 && fetch_close(h) == -1 && fetch_read(h, 9) == -1 };
            let _ = a.write(if ok { b" mine" } else { b" lost" });
            a.done()
        }
        // How many it may have open at once, and what the next one says.
        "/lots" => {
            let all: Vec<_> = (0..101).map(|_| get(&req)).collect();
            Response::text(200, &all.iter().filter(|o| matches!(o.answer(), Err(e) if e.kind == Kind::Bad)).count().to_string())
        }
        "/memory" => Response::text(200, &(core::arch::wasm32::memory_size(0) << 16).to_string()),
        _ => Response::text(404, "not found"),
    }
}

cell!(handle);

#[link(wasm_import_module = "combd")]
extern "C" {
    fn fetch_open(ptr: *const u8, len: u32) -> u64;
    fn fetch_write(h: u64, ptr: *const u8, len: u32) -> i32;
    fn fetch_end(h: u64) -> i32;
    fn fetch_answer(h: u64) -> i32;
    fn fetch_read(h: u64, cap: u32) -> i32;
    fn fetch_close(h: u64) -> i32;
    fn pipe_body(h: u64) -> i32;
    fn pipe_answer(h: u64) -> i32;
}
