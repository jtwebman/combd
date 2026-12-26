# Other languages

A combd module is a WebAssembly module that speaks the host's small ABI.
Rust has an SDK, [`combd-sdk`](rust-sdk.md). Any other language that
compiles to Wasm can write a module against the ABI below.

## What's been run

| Language | Toolchain | Status |
|---|---|---|
| Rust | `wasm32-wasip1`, or `wasm32-unknown-unknown` | Apps, with `combd-sdk`. |
| C | `zig cc -target wasm32-wasi -mexec-model=reactor` | The test cell. |
| Zig | `zig build-exe -target wasm32-wasi -fno-entry -rdynamic` | The test cell. |
| Go | TinyGo, `-target=wasip1 -buildmode=c-shared` | The test cell. |
| AssemblyScript | `asc --exportStart _initialize` | The test cell. |
| JavaScript | | Not yet. A Workers-compatible library over combd's host, compiled to Wasm, is next. |

[`langs/`](https://github.com/jtwebman/combd/tree/main/langs) has the
same small cell in each language, built in Docker with
`docker build -f langs/Dockerfile -o langs/out langs`. Each exports
`alloc` and `handle`, calls one host function, prints, spins forever, and
panics. `cargo run --release -- langs`, in `combd/`, checks each on
combd's engines.

## The host ABI

### What a module exports

| Export | Signature | What it does |
|---|---|---|
| `alloc` | `(len: u32) -> ptr` | Memory for a request of `len` bytes. The host writes the request there. |
| `handle` | `(ptr, len: u32) -> u64` | Handle one request. Returns the answer as `(ptr << 32) \| len`. |
| `release` | `(ptr, len: u32)` | Optional. Frees an answer once the host has read it. |
| `handle_batch` | `(ptr, len: u32) -> u64` | Optional, for durable objects. Many requests at once. |
| `_initialize` | `()` | Optional. A reactor's start, run once first. |
| `on_request`, `on_event` | | An event cell, in place of `handle`. |

The request is the line `<kind> <METHOD> <path>[ <body>]`, or, if the module
exports `combd_headers`, `<kind> <METHOD> <path>\n<name>: <value>\n...\n\n<body>`
when it came from the internet. The answer is
`<status> <body>`, or `<status>\n<name>: <value>\n...\n\n<body>` with
headers. See [Processes](processes.md#requests-and-answers).

`handle_batch` gets each request as its length in decimal, a newline,
then the request, one after another. It answers each the same way, in
order, all in one transaction.

A module that exports a function named `combd_bytes` (it's never called)
gets bodies as they came, any bytes. Without it, a body is text, and what
isn't UTF-8 is replaced. An answer's body can be any bytes either way.

### What the host gives it

Imports from the `combd` module. A call that waits, like Postgres or
`call`, pauses the cell and costs no CPU meanwhile.

| Import | What it does |
|---|---|
| `sql(ptr, len) -> u32` | Run one statement, as `{"q", "p"}` JSON, on the object's SQLite. Returns the answer's length. |
| `sql_read(ptr)` | Copy that answer into the cell. |
| `now_ms() -> i64` | The wall clock, in ms since the epoch. |
| `alarm_set(at_ms: i64)` | Set the object's alarm. 0 or less clears it. |
| `alarm_get() -> i64` | The alarm, or -1 for none. |
| `tick_every(ms: u64)` | A `TICK` every `ms`, 10 to 60000. 0 stops it. |
| `ws_send(id: u64, ptr, len) -> u32` | Queue a text message to a socket. 0 OK, 1 no such socket, 2 too big or not UTF-8. |
| `ws_send_binary(id: u64, ptr, len) -> u32` | The same, for bytes. |
| `ws_close(id: u64, code) -> u32` | Close a socket with code 1000, or 3000 to 4999. 0 OK, 1 no such socket. |
| `ws_list(ptr, cap) -> u32` | Write the object's socket ids, at most `cap`, as little-endian u64s. Returns how many there are. |
| `ws_msg(ptr)` | Copy this event's bytes in, a `WSBIN` message or a `WAKE`'s state. |
| `call(ptr, len) -> u32` | Ask another process, in JSON, and wait. Returns the answer's length. `pg_read` copies it. |
| `send(ptr, len) -> u32` | Tell another process, if this request succeeds. 1 queued, 0 too much queued. |
| `send_durable(ptr, len) -> i64` | An object's only: a [durable send](processes.md#durable-sends). Returns its id, or 0 if too many wait. |
| `object_id(ptr, cap: u32) -> u32` | Writes this object's own id, cut to `cap` bytes. Returns its whole length, or 0 if this isn't an object. |
| `unsend(id: u64) -> u32` | Take back one that hasn't gone yet. 1: it never will, 0: too late. |
| `fetch(ptr, len) -> u32` | An [HTTP request](fetch.md) to the outside: `{"url", "method", "headers": [[name, value]], "timeout_ms", "connect_timeout_ms", "redirects", "sidecar"}`, a newline, then the body. Returns the answer's length: `{"status", "headers", "url"}`, a newline, and the body, or `{"error", "kind", "sent"}`. |
| `fetch_open(ptr, len) -> u64` | The same request, but bodies go [as they come](fetch.md#bodies-as-they-come). For a body you'll write, add `"stream"` to the JSON: `true`, or its length. Returns a handle, or 0 if this request can't have one. |
| `fetch_write(handle: u64, ptr, len) -> i32` | More of the request's body, up to 1 MiB at once. It waits while the server is behind. -1: it takes no more, and `fetch_answer` says why. |
| `fetch_end(handle: u64) -> i32` | That was all of the request's body. |
| `fetch_answer(handle: u64) -> i32` | Ends the request's body, and waits for the answer's status and headers. Returns their length, for `pg_read`, written as `fetch`'s answer is, with no body. |
| `fetch_read(handle: u64, cap) -> i32` | The next bytes of the answer's body: how many, for `pg_read`. It ends the request's body too. 0: that was all of it. -1: it was cut off. |
| `fetch_close(handle: u64) -> i32` | Done with a fetch. It stops. |
| `pipe_body(handle: u64) -> i32` | The rest of the client's body, and its end, go to the fetch. The process needs `stream_mb`. |
| `pipe_answer(handle: u64) -> i32` | The rest of the fetch's answer, and its end, go to the client, after `answer_start`. It goes on when the cell is done. What can't be piped is -1, and the body it was for breaks off. |
| `pg_open(ptr, len) -> u64` | Lease a Postgres connection with `{"db": "<pool>"}`. Returns a handle, or 0 with why in `pg_read`. |
| `pg_query(handle: u64, ptr, len) -> u32` | One statement, `{"db", "q", "p"}`, on a handle, or pooled with handle 0. Returns the answer's length. A request can also be in [Postgres's own bytes](https://github.com/jtwebman/combd/blob/main/sdk/rust/src/pg.rs), and then the answer is too. |
| `pg_open`, `pg_query` on a [Redis pool](redis.md) | The same calls. The request is `{"db", "cmds": [["SET", "k", "v"]], "atomic"}`, and the answer `{"results": [...]}` or `{"error", "sent"}`. Bytes that aren't text are `{"b64"}`, both ways. A request can also be in [Redis's own protocol](https://github.com/jtwebman/combd/blob/main/sdk/rust/src/redis.rs), and then the answer is too. |
| `pg_close(handle: u64) -> u32` | Done with a handle. It rolls back, releases its locks, and goes back. |
| `pg_read(ptr, cap) -> u32` | Copy the last answer of `pg_*`, `call`, `fetch`, or `fetch_*`, at most `cap` bytes. Returns how many. |

`env.abort` crashes the cell, as does a trap.

A small slice of WASI preview 1, from `wasi_snapshot_preview1`:

- `fd_write` to stdout and stderr only. Each line goes to combd's
  [log](stats.md#what-apps-print) as it's written. The end of it is also in
  a crash's own line. One call takes at most 32 KB and says how much it took.
- `fd_read`. Stdin is always empty.
- `clock_time_get` and `clock_res_get`, rounded to 1 ms on purpose.
- `random_get`.
- `environ_sizes_get` and `environ_get`, with the app's vars and secrets,
  and `COMBD_ORG`, `COMBD_APP`, `COMBD_PROCESS`,
  `COMBD_NODE`, `COMBD_TIMEOUT_MS`, and `NO_COLOR`.
- `args_sizes_get`, with no args, and `sched_yield`.
- `proc_exit`, which crashes the cell.

Anything else answers "not supported", or "not capable" for files. There
are no files, no sockets, and no sleeping.

### Event cells

An `http` process whose module exports `on_request` is an event cell. One
instance takes many requests at once. So does a `durable` one with
[`max_concurrent`](processes.md#many-requests-at-once), which has the calls
of an object too, but for those that wait.

- `on_request(id: u64, ptr, len)` is a new request, its text at `ptr`
  from `alloc`.
- `respond(req: u64, ptr, len) -> u32` answers request `req`, now or
  later. Work may go on after it.
- `timer_async(req, ms)`, `pg_open_async(req, ptr, len)`,
  `pg_query_async(req, handle, ptr, len)`, `call_async(req, ptr, len)`,
  and `fetch_async(req, ptr, len)`
  each return a ticket at once, 0 for an unknown request. Timers max out
  at 30 s.
- `on_event(ticket: u64, len)` says a ticket's wait is done.
  `ev_read(ptr, cap)` reads its data.
- `cancel_async(req, ticket)` says nobody waits for a ticket any more, so
  its place is free.
- `pg_close_async(req, handle)` and `send_async(req, ptr, len)` don't wait.

With [`stream_mb`](processes.md#streams), bodies are streams:

- `body_read_async(req, cap)` and `answer_write_async(req, ptr, len)`, up to
  1 MiB at once, each return a ticket. A request can have one of each at a
  time. The first byte of a ticket's data says how it went. 0: it's done, and
  a read's bytes follow. 1: that was all of the body. 2: the client is gone,
  or the call came out of order. 3: this request has no streams, so its bodies
  are whole.
- `answer_start_async(req, ptr, len)` sends the status and headers now,
  written as an answer is, with no body. `respond` then ends the answer, and
  what it's given is ignored.
- `answer_cut_async(req)` says the answer won't be whole, so its end breaks
  the connection off. So does `respond` while a write waits, and
  `cancel_async` on one. A read that's cancelled leaves its bytes for the
  next.

A [fetch whose bodies come as they go](fetch.md#bodies-as-they-come) has the
calls of the table above with the request first and `_async` after their
names:

- `fetch_open_async(req, ptr, len)` returns its handle at once.
- `fetch_write_async(req, handle, ptr, len)` and
  `fetch_read_async(req, handle, cap)` return tickets, whose data starts with
  the same byte as a client's body and answer.
- `fetch_answer_async(req, handle)` returns a ticket. Its data is the answer's
  status and headers.
- `fetch_end_async`, `fetch_close_async`, `pipe_body_async`, and
  `pipe_answer_async`, each `(req, handle)`, don't wait.

[`guest-ev/`](https://github.com/jtwebman/combd/tree/main/guest-ev) is a
whole one in Rust, by hand. The SDK does this for an
[`async` handler](rust-sdk.md#async-handlers-task).

## Hand-written modules in the repo

These use the ABI directly, from before the SDK had WebSockets, or where it
doesn't reach yet (`handle_batch`):

- [`examples/million`](https://github.com/jtwebman/combd/tree/main/examples/million),
  a `ws` process with `hibernate = "app"`, `handle_batch`, `tick_every`
- [`examples/arena`](https://github.com/jtwebman/combd/tree/main/examples/arena),
  WebSockets on durable objects, ticks, `call` with `"node"`
