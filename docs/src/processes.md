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

[Event cells](#event-cells) stream too, with calls of their own. In Rust that's
[`task::stream`](rust-sdk.md#streams-stream). For other languages, see
[the ABI](languages.md#event-cells). Use them for answers that stay open, such as
server-sent events. One instance has many, and a slow client holds up none of
the others. A stream may last as long as its client keeps up. Only time its
handler spends on something else counts towards the 30 s (or `timeout_ms`) a
request has.

An answer that's still open when you deploy goes on with the old version
until it ends.

A body that only goes on to another service, or comes from one, can
[pass through](fetch.md#passing-a-body-on) without the cell.

Durable objects and `call` have whole bodies only. In a
request that came by `call`, these calls say -1 at once: the body is in the
line, and what `handle` returns is the answer. An object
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
queue = 50
```

- A job has its thread from start to finish, in a fresh cell. The loops
  serve everyone else meanwhile, and on Linux they go first when there isn't
  enough CPU for both.
- A node runs `COMBD_CPU_THREADS` jobs at once, half its cores by default.
  More wait in line, up to `queue` for each process (default 100). Past it, a
  request gets `503 {"error":"overloaded"}` at once. Organizations take
  turns, so one with a thousand jobs doesn't hold up one with a single job.
- A job runs until it's done. There's no time limit, so one stuck in a loop
  has its thread until its client hangs up, a caller that asked for it
  (`stop_on_timeout`) runs out of time, or the node restarts. The 100 ms
  of CPU a compiled module gets elsewhere isn't its limit.
- It's stopped, or taken out of the line, when its client hangs up. A client
  that closes only its sending side counts as gone too.
- A `call`, queue, schedule, or source waits for it for `timeout_ms`, 30 s by
  default and at most 15 minutes. After that the job keeps going, but its
  answer is dropped, and a queue sends the message again, so the same work
  can run twice at once. Raise `timeout_ms` for long jobs, and make them safe
  to repeat. A `call` with `"stop_on_timeout": true` stops the job instead.
- `fetch`, `call`, the pools, and [streams](#streams) work as in any worker.
  The job keeps its thread while it waits, so do long waits elsewhere. Never
  `call` a CPU worker from a CPU worker: with every thread waiting for
  another, none moves until a `call` runs out of time.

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
- A request gets 30 s to be answered, or `timeout_ms` if that's longer, then
  a `504`. Work after the answer has 30 s more.
- The cost: a crash fails every unanswered request on that instance, and
  work after an answer is best effort.

In Rust, write an `async` handler with
[`cell_async!`](rust-sdk.md#async-handlers-task). The calls under it are in
[Other languages](languages.md#event-cells).

## Durable objects

A `durable` process has one object per id. The id comes from the route's
`:id` segment, or from a `call` that names it. Each object:

- runs **one request at a time**, in a warm cell, with its own SQLite
  database. It can [take others while one waits](#many-requests-at-once),
  if you ask.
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

### Many requests at once

An object that waits for a `call`, a `fetch`, or a database holds up
everyone behind it. With `max_concurrent` over 1, it takes other requests
while one waits, up to that many:

```toml
[durable.room]
module = "app"
max_concurrent = 32
```

Its module must have `on_request`, as an [event cell](#event-cells) does: in
Rust, an [async handler](rust-sdk.md#in-a-durable-object). A module without
it is refused at the deploy. Only one request computes at a time, so two
never touch memory or storage at once. What changes is this:

- **Each stretch between two waits is a transaction.** What a request wrote
  is committed when it waits. Others then run, and may change what it read,
  so read it again after the wait.
- **A crash undoes only the stretch it's in**, and what the request
  committed before stays. The cell's memory goes, so every request that's
  part-way fails with it, a `500` each: `{"error":"the cell crashed"}`.
  Some of the work may be done. Write each stretch so that a client can ask
  again.
- **Nothing leaves early.** A `call`, a `fetch`, a query, or a message to a
  socket goes out once all the object wrote until then is safe, the same as
  an answer. So a wait after a write costs what an answer does: an fsync, or
  in a fleet, a round trip to the peers or the bucket.
- **An alarm** is kept until its handler answers. If the handler crashes, or
  its node dies halfway, it fires again, from the top. The next alarm waits
  for it, and so does a tick for the tick before.
- **A durable send** is done when its handler answers with a 2xx. One that's
  cut off halfway comes again, from the top, so its first stretches may run
  twice. The last runs once. While one is part-way, a repeat of it is
  answered `503`, and comes later.
- **WebSocket messages** can pass each other: a second one starts while the
  first waits. What's sent to a socket before its handshake is answered
  goes out after the `101`.
- **Time.** A request gets 30 s to be answered, or `timeout_ms` if that's
  longer, then a `504`, and 30 s more in all. Work after the answer is best effort: a crash, a move, or a restart
  ends it.
- **A deploy** lets the requests that are part-way finish on the old code.
  New ones wait for the new code.
- **Moves.** An object with requests part-way isn't put out of memory for
  being idle. If its node dies, those requests are cut off, and what they
  committed before anything of it left is there on the next node.
- `call`, `fetch`, `pg_query`, and the rest that wait in place would hold
  the transaction open, so they crash the request here. `handle_batch` isn't
  used.

Leave it off if you can: one request, one transaction is easier to get
right. In a fleet, turn it on once every node runs 0.2.

### Alarms

An object can set one alarm, a time in ms since the epoch. (For more, see
[timers](#timers).) Setting it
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

### Timers

For more than one alarm, an object sends itself messages for later: a
[durable send](#durable-sends) with `"self": true` and a `delay_ms`. Each has
its own request and body, comes once, and outlives restarts. It can have
10,000 of them, and its process needn't be in its own `callers`.

```rust
let id = combd_sdk::send_durable(&json!({
    "self": true, "path": "/remind", "body": "call Ann", "delay_ms": 3_600_000,
}));
combd_sdk::unsend(id.unwrap());   // changed its mind: true, it will never come
```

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
| `stop_on_timeout` | With `true`, the request is [stopped](#stopping-a-call) when that time is up. By default it goes on. |
| `node` | For a durable object in a fleet, start it on that node, or reach it there. |
| `ws`, `ids` | For a `ws` process, text straight to sockets. |

### Stopping a call

When a `call` runs out of time, its caller gets `timeout`, and the request
goes on by itself: a slow job still finishes. With `"stop_on_timeout": true`
it's stopped then, on whichever node it runs. This works for every kind of
process. One that hasn't begun never runs. For one at work:

| Its process | What a stop does |
|---|---|
| An `http` worker | Its cell goes. The next request gets another. |
| An async worker | Only that request goes. The others on its instance go on. |
| A CPU worker | Its job stops, and its thread is free. |
| A durable object | As in a crash: what the request wrote is undone, the object's memory goes, and its next request starts a fresh cell. |
| A durable object with `max_concurrent` | Only that request goes, where it waits. What it wrote before that wait stays. |
| A durable object with `batch` | A batch is one transaction, so it stops only if every request in it is to stop. |
| A `ws` process | As in a crash: the session ends, and its socket closes with 1011. |

- A stop may come too late: the request may be done, and its answer on its
  way. So `timeout` never says that nothing happened.
- A stop doesn't follow the `call`s the stopped request made itself. Give
  those the option too, if they should end.
- Code that computes without waiting stops at its next pause. A CPU worker
  has one about every 10 ms. Other compiled code has one only where it
  waits, or at its 100 ms limit.
- A node or link that fails takes the stop with it, and a node still on 0.1
  doesn't know the option: the request may go on there.


`call` gets back `{"status", "body"}`, or `{"error"}` if denied or timed
out. If the answer isn't text, `body_b64` has its bytes too. A waiting cell is paused and costs no CPU.

`send` goes out only if the request that sends it succeeds. For an
object, that's once its writes are safe. It's refused when too much is
queued, past 1 MB a message or 16 MB a request in all. A process may list
itself in its own `callers`, to send itself a message after it answers.

### Durable sends

A `send` is in memory until it goes out, so a crash can lose it. An object
can send one for certain, with `send_durable`. The message is the same JSON,
and is kept in the object's storage:

- It commits with the request's writes. A request that fails sends nothing.
- It's sent until it's answered with a 2xx. An error, a timeout, or a dead
  node, and it goes again: after 1 s, then twice as long each time, up to 5
  minutes between tries. It outlives restarts, and in a fleet, its node.
- **A receiving object does each message once.** The host notes its id in the
  same commit as the work, and answers a repeat by itself. An answer that
  isn't a 2xx means "not done": its writes are kept, as always, and the
  message comes again.
- **A worker may see a message twice**, as it has nowhere to note it. It gets
  `combd-message-from` and `combd-message-id`, the same each time, and
  `combd-message-try`. No client can make these up.
- Messages can pass each other. Don't count on their order.

| Setting | Default | What it does |
|---|---|---|
| `delay_ms` | 0 | Go this much later, up to a year. |
| `max_retries` | 20 (about an hour) | Tries after the first, up to 1000. |
| `timeout_ms` | the process's | How long to wait for each answer. |

After the last try, the sender gets an `UNSENT` request, `do UNSENT /<id>`,
with the message as its body and the last `status` (0: no answer), `error`,
and `tries` added. The work may still have been done, if only the answer was
lost.

An object can have 10,000 messages waiting, of up to 1 MB each. Past that,
`send_durable` says no. Nobody waits for an answer: a receiver that has one
to give sends a message back.

While a fleet updates from 0.1, a node still on 0.1 sends no durable
messages, and an object there can't tell a repeat.
