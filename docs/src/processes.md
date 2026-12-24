# Processes

Every process in an app runs cells, small sandboxed instances of one of
its modules. What differs is how many there are, how long they live, and
what they keep.

## Requests and answers

A cell gets one line of text, and gives back one:

```text
<kind> <METHOD> <path>[ <body>]
```

- `kind` is `api` for an `http` process and `do` for a durable object or a
  WebSocket session.
- `METHOD` is the HTTP method or an event. combd takes `GET`, `HEAD`,
  `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`, and refuses others. The
  events are `ALARM`, `TICK`, `WSOPEN`, `WSMSG`, `WSBIN`, `WSCLOSE`,
  `HIBERNATE`, `WAKE`.
- For an `http` process, `path` is the whole path, with its query string.
  For a durable object, it's what comes after the id in its route, with
  the query string. `/counter/:id/*` and `/counter/demo/incr?n=2` give
  `/incr?n=2`.
- `body` is the request's body, if any. It can be any bytes if the module
  says it takes them, by exporting `combd_bytes`. Otherwise it's text, and
  what isn't UTF-8 is replaced.

### Request headers

A module that exports `combd_headers` gets a request from the internet with
its headers, between the path and the body:

```text
api POST /login
combd-client-ip: 203.0.113.9
combd-scheme: https
cookie: sid=81f2
content-type: application/json

{"name":"ann"}
```

- Names are in lower case, in the order they came. A header sent twice is
  there twice.
- The headers about the connection are combd's, and left out: `connection`,
  `transfer-encoding`, `upgrade`, `expect`, `proxy-*`, `sec-websocket-*`,
  and the like.
- `combd-client-ip` is the address the request came from, and
  `combd-scheme` is `http` or `https`. A client can't set either: what it
  sends as `combd-...` is dropped. Behind a proxy, the address is the
  proxy's. `x-forwarded-for` is whatever the client wrote, so trust it only
  if nothing but your proxy can reach the node.
- A WebSocket handshake (`WSOPEN`) has them too: check its cookie, and its
  `origin`, because a browser lets any site open a socket to yours.
- A `call`, a `send`, an alarm, and the other events have none.

Modules built with `combd-sdk` ask for them:
[`header`, `cookie`, `client_ip`](rust-sdk.md#request).

### Answers

The answer is `<status> <body>`, or with headers:

```text
200
content-type: text/html; charset=utf-8
cache-control: no-store

<p>hello</p>
```

combd passes on any header but those that frame the message or belong to
the connection (`content-length`, `transfer-encoding`, `connection`...),
`alt-svc`, and `combd-*`, up to 32 KiB of them. [`combd-sdk`](rust-sdk.md)
reads and writes all of this.

For a whole answer (not a [stream](#streams)) with status 200, combd does
the rest:

- With an `etag`, a `GET` or `HEAD` whose `if-none-match` has it gets a 304
  and no body. The cell still ran; what's saved is the sending.
- With `accept-ranges: bytes`, a `GET` with a `range` gets that part, as a
  206, or a 416 if it's past the end. `if-range` is kept to. Several ranges
  at once get the whole answer.
- A `HEAD` gets the length and no body, even if the cell gave one.

A stream's cell sees `range` and `if-none-match` itself, and answers 206
with a `content-range`, or 304, as it likes.

## HTTP workers

An `http` process is stateless. Each request takes a warm cell from a pool
on its event loop, runs, and gives the cell back. A burst grows the pool,
which then shrinks to what's been needed lately. A cell that crashes is
dropped, and the next request gets a fresh one.

With `fresh = true`, every request gets a new cell, so nothing one
leaves in memory reaches the next.

### Streams

A body is held whole by default: a request's up to 1 MiB (`COMBD_MAX_BODY`),
an answer's up to 16 MB. For a photo, a song, or a download, give the process
`stream_mb`, the most a request's body may be:

```toml
[http.upload]
module = "upload"
routes = ["/files/*"]
stream_mb = 200
```

To take less than the node does instead, on a route for small requests, set
[`body_kb`](apps.md#settings).

Its module starts when the request's head is in, with no body in the line,
and these calls wait as a query does, at no CPU cost:

| Call | What it does |
| --- | --- |
| `body_read(cap) -> i32` | How many bytes came, up to `cap`; `pg_read(ptr, cap)` copies them out. 0: that was all of it. -1: it was cut off, so it isn't whole. |
| `answer_start(ptr, len) -> i32` | Sends the status and headers now, written as an answer is, with no body. |
| `answer_write(ptr, len) -> i32` | More of the body, up to 1 MiB at once. It waits while the client is behind. -1: the client is gone. |

Once an answer has begun, what `handle` returns is ignored. If the module
crashes in the middle, the connection breaks off, so the client knows the
answer isn't whole. A module that answers without reading the body is fine:
the connection closes after it.

About 256 KB each way is held per request, however big the body. A client
that sends or takes nothing for 30 s is given up on.

Durable objects, event modules, and `call` have whole bodies only. An object
runs one request at a time, so a slow phone's upload would hold up everyone
else's: take it in a worker, and tell the object when it's done.

### CPU workers

An event loop serves many requests by never staying long with one. Work that
computes for seconds, such as encoding, resizing, or rendering, gets threads
of its own:

```toml
[http.render]
module = "render"
routes = ["/render/*"]
cpu = true
run_ms = 20000
queue = 50
```

- A job has its thread from start to finish, in a fresh cell. The loops
  serve everyone else meanwhile, and on Linux they go first when there isn't
  enough CPU for both.
- A node runs `COMBD_CPU_THREADS` jobs at once, half its cores by default.
  More wait in line, up to `queue` for each process (default 100). Past it, a
  request gets `503 {"error":"overloaded"}` at once. Organizations take
  turns, so one with a thousand jobs doesn't hold up one with a single job.
- It's stopped when it has had its thread for `run_ms` (default 60000, at
  most an hour), waits included, and the request gets a 500. The 100 ms of
  CPU a compiled module gets elsewhere isn't its limit.
- It's stopped, or taken out of the line, when its client hangs up. A client
  that closes only its sending side counts as gone too.
- `fetch`, `call`, the pools, and [streams](#streams) work as in any worker.
  The job keeps its thread while it waits, so do long waits elsewhere. Never
  `call` a CPU worker from a CPU worker: with every thread waiting for
  another, none moves until `run_ms`.
- A `call` to one waits `timeout_ms`, 30 s by default. Raise that along with
  `run_ms`.

It's for modules with `handle` (`cell!`). A module with `on_request`
(`cell_async!`) is refused at the deploy.
[`examples/render`](https://github.com/jtwebman/combd/tree/main/examples/render)
draws a picture in one.

### Event cells

An `http` process whose module exports `on_request` is an event cell. One
instance takes many requests at once, like a Node process, and runs them
while they wait on timers, Postgres, or calls. Thirty requests that each
wait 400 ms finish in about 400 ms on one instance.

- `max_concurrent` (default 32) is how many requests one instance takes
  before combd starts another.
- A request may be answered early with `respond`, and work go on after
  it, like `waitUntil`.
- A request gets 30 s to be answered, then a `504`, and 60 s in all, work
  after the answer included.
- The cost: a crash fails every unanswered request on that instance, and
  work after an answer is best effort.

In Rust, write an `async` handler with
[`cell_async!`](rust-sdk.md#async-handlers-task). The calls under it are in
[Other languages](languages.md#event-cells).

## Durable objects

A `durable` process has one object per id. The id comes from the route's
`:id` segment, or from a `call` that names it. Each object:

- runs **one request at a time**, in a warm cell, with its own SQLite
  database.
- makes each request **one transaction**. If the cell crashes from a panic
  or a trap, the request's writes roll back and the cell is dropped. The
  next request gets a fresh one that loads from storage. An answer with an
  error status is still an answer, so its writes commit.
- answers only once its writes are safe. See
  [Storage and durability](storage.md).
- leaves memory when idle, and comes back from storage when needed.

Requests that arrive while an object is busy wait in its mailbox, up to
`mailbox` (default 1000). Past it, new ones get `503
{"error":"overloaded"}` at once. A busy object sheds load instead of
piling it up.

### Batches

A module that exports `handle_batch` gets the requests waiting behind the
first one all at once, up to `batch` (default 100). That is one run, one
transaction, and an answer each. Each request is framed as its length, a
newline, then itself. The answers come back framed the same way. Batches
form only from a queue, so they grow with the load. WebSocket events,
alarms, and ticks always go one at a time.

### Alarms

An object can set one alarm, a time in ms since the epoch. Setting it
changes the object's storage, so it commits with the request. A request
that crashes doesn't set it. When it's due, the object gets an `ALARM`
request, `do ALARM / <try>`. The alarm is cleared as it fires, and the
handler can set the next one.

An alarm whose handler crashes is tried again after 500 ms, then twice as
long each time, up to 6 tries. Then it's dropped. In a fleet, an index in
the bucket finds due alarms of objects that aren't running anywhere. The
fleet fires them as ordinary requests, routed to the object's owner. A
fire from the index that keeps failing backs off, up to a minute between
tries.

### Ticks

`tick_every(ms)` gives an object a beat, a `TICK` request every `ms`, from
10 ms to 60 s. 0 stops it. It's in memory only. A crash, or a move to
another node, stops it until the object asks again. It's for game loops.
Use an alarm for work that must happen.

### WebSockets on an object

A route to a durable object can take a WebSocket handshake. The object
gets `WSOPEN`, with the path and the new socket's id, and accepts it by
answering `101`. Then:

| Event | The request |
|---|---|
| a text message | `do WSMSG /<socket> <text>` |
| a binary message | `do WSBIN /<socket> <length>`, the bytes by `ws_msg` |
| the socket closed | `do WSCLOSE /<socket> <code>` |

The object holds many sockets, like a chat room. `ws_list` gives their
ids, `ws_send` and `ws_send_binary` send to one, and `ws_close` closes
one. What a request sends goes out only if the request succeeds, and only
once its writes are safe. The object's sockets are kept in its storage.
When it goes quiet and leaves memory, its sockets stay open, and the next
message wakes it. Pings never wake it.

If a message can't reach its object (its queue is full, it's moving to
another node) or isn't answered in time, combd closes that socket with 1013,
"try again later", so the client knows and can connect again. The messages
before it still run. Answering one with 503 does the same. A crash doesn't:
that message is lost, and the socket stays open.

In Rust, that's the SDK's [`ws` module](rust-sdk.md#websockets-ws).

## WebSocket sessions

A `ws` process has one session per WebSocket. It starts when a socket
connects on its route, lives in memory on the event loop that holds the
socket, and ends when the socket does. It has no storage.

It gets the same events: `WSOPEN`, `WSMSG`, `WSBIN`, `WSCLOSE`. Answering
`WSOPEN` with `101` accepts it. A crash ends the session and
closes its socket.

**Sleeping.** A session idle for `hibernate_ms` (default 5 s) sleeps:

- `hibernate = "auto"`, the default. The host keeps what its cell
  changed, and wakes the same cell where it was.
- `hibernate = "app"`. The session gets `do HIBERNATE /` and answers
  `200 <state>`, at most `state_kb`. Its cell goes. The next event first
  brings `do WAKE / <length>`, with the state by `ws_msg`.
- `hibernate = "off"`. It stays awake.

With `on_close = "drop"`, a closed socket's session ends without
waking. That's cheap when everyone leaves at once, as in a deploy or a
network blip.

**Reaching a session.** Another process reaches a session with `call` or
`send`, naming its socket id as `"id"`. With `"ws": "<text>"` instead of
a request, the text goes straight to the session's socket without waking
it. `"ids": [...]` sends one text to many sessions' sockets at once.
That's how One Million Checkboxes' chunks tell their watchers about a
change ([`examples/million`](https://github.com/jtwebman/combd/tree/main/examples/million)).

## Calls between processes

A cell can ask another process of its app and wait, with `call`, or tell
it and go on, with `send`. The message is JSON:

```json
{"to": "player", "id": "ann", "method": "POST", "path": "/won", "body": "{\"by\":3}"}
```

| Field | What it is |
|---|---|
| `to` | The process. It must list the caller in its `callers`. |
| `id` | The object's id (durable), or the session's socket id (`ws`). |
| `method` | Default `POST`. |
| `path` | Default `/`. |
| `body` | Text. |
| `body_b64` | Bytes, in base64, instead of `body`. |
| `timeout_ms` | How long to wait, at most the target's own `timeout_ms`. |
| `node` | For a durable object in a fleet, start it on that node, or reach it there. |
| `ws`, `ids` | For a `ws` process, text straight to sockets. |

`call` gets back `{"status", "body"}`, or `{"error"}` if denied or timed
out. If the answer isn't text, `body_b64` has its bytes too. A waiting cell is paused and costs no CPU.

`send` goes out only if the request that sends it succeeds. For an
object, that's once its writes are safe. It's refused when too much is
queued, past 1 MB a message or 16 MB a request in all. A process may list
itself in its own `callers`, to send itself a message after it answers.
