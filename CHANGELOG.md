# Changelog

## 0.2.1 (not released yet)

- Update every node before an app uses anything new here. A node on 0.2.0 can't
  run such an app. A fleet with its bucket on Google can't go back to 0.2.0.
- Postgres in its own bytes: `pg::exec`, `task::pg::exec`, and a session's
  `exec` in `combd-sdk` pass parameters and rows in Postgres's binary format.
  Every type goes through exact, and the node doesn't read the values.
  `examples/ledger`.
- sqlx runs in a cell, on a Postgres pool: the real crate, version 0.8, with
  its queries, derives, transactions, streams, macros, and migrations. An app
  adds three lines to its `Cargo.toml` and names the pool in the URL. What
  doesn't work, or works in another way, is in the docs. `sdk/sqlx` and
  `examples/bookings`.
- axum runs in a cell: a `Router` of version 0.8, with its extractors, state,
  middleware, and layers, served by one line, `combd_axum::serve!`. Uploads and
  answers stream. `tokio::spawn`, `tokio::time`, and `tokio::sync` work, and so
  do crates that use them, such as tower-http. An app adds one line under
  `[patch.crates-io]`. WebSockets don't work in it yet. What else doesn't, or
  works in another way, is in the docs. `sdk/axum` and `examples/parcels`.
- `combd-sdk`: `task::stream::any` says if a request has streams, for code that
  takes either kind. For other languages, `body_read_async` and
  `answer_write_async` say 3 when it doesn't. `task::request` is a number for
  the running task's request.
- `combd build` builds only the library of an app that has a `[lib]`, so a
  `main.rs` can sit beside it.
- When a build fails because of the real tokio, an old `Cargo.lock`, or sqlx's
  `runtime-tokio`, `combd build` says so, and what to do.
- A guide to moving an axum and sqlx backend: `docs/src/move-a-backend.md`.
- reqwest 0.12's async API runs in a cell, on combd's own fetch. An app, and
  the crates it uses, add one line to `Cargo.toml` and name the hosts in
  `combd.toml`. The `fetch` list, the address checks, private CAs, and limits
  hold for it, on each redirect too. A client that asks for what a cell can't
  have, like skipping the check of certificates, isn't built, and the error
  says why. `sdk/reqwest` and `examples/links`.
- The `redis` crate 1.x runs in a cell, on a Redis pool: its async commands,
  pipelines, transactions, scripts, and types. An app adds two lines to its
  `Cargo.toml` and names the pool in the URL. One connection can be shared by
  every request, and a `WATCH` belongs to the request that made it.
  Subscribing, clusters, and `SELECT` give an error that says what to use.
  `sdk/redis` and `examples/scores`.
- A fleet's bucket can be on Google Cloud Storage, with an HMAC key. Google's
  conditions on a write go by an object's generation, and it slows down more
  than one write a second to one object, so combd speaks its own form of the
  API there. S3 and R2 work as before. It was tried on a real bucket.
- On Google's machines a fleet's bucket needs no key: `COMBD_S3_KEY=host` uses
  the machine's own service account, by tokens that last an hour. It's only for
  a bucket on Google Cloud Storage, and never the default. It's tested on a
  server that acts as Google's metadata server, and not yet on a real machine.
- Google Pub/Sub as a [source](docs/src/sources.md#google-pubsub): a source with
  a `subscription`, and a service account's `key` as a secret. Messages come at
  least once, and those with the same ordering key one at a time and in order.
  It was tried on Google's own. `examples/sales`.
- `sources_down` in the stats: sources that should read on this node and can't.
  It counts Redis's and Postgres's too.
- A listing of the bucket that says there's more, but not from where, is an
  error. It was taken for the whole list.
- A cloud's metadata service can't be reached from an app, whatever
  `COMBD_FETCH_ALLOW`, `COMBD_POOL_ALLOW`, or a manifest lists: by `fetch`, a
  sidecar, or a pool. A wide list opened it before, and pools let Google's IPv6
  one through. Azure's `168.63.129.16`, a public address, is closed too.
  Everything else in those lists is open as it was.
- `redis::resp` in `combd-sdk`, and a session's `resp`: commands and answers in
  Redis's own protocol, for a library that speaks it. The same commands are
  allowed, and the same limits hold.
- `Fetch::connect_timeout_ms`, and `connect_timeout_ms` for other languages: a
  limit for connecting alone, with DNS and TLS.
- `combd-sdk`: `task::pg::describe` says what a statement takes and gives. A
  session has `pages`, for a result of any size, and `script`, for many
  statements at once.
- A statement with its values, and a request to Redis, may be 10 MB. It was
  1 MB. An app can have 64 MB of requests over 16 KB on their way from one
  node. On a node from before, a larger one ends the instance, so update
  every node first.
- `combd dev` runs a module with `engine = "compiled"` interpreted, and says so.
  It refused the app before. A node still runs a module only the way it asks.
- `examples/orders`, an axum and sqlx backend that ran on a server, moved to
  combd, with a list of every line that changed.
- A cell has `NO_COLOR=1` in its environment, unless the app sets its own, so
  libraries print no color codes to combd's log.
- `sslmode=verify-full` and `sslmode=verify-ca` in a pool's URL mean what
  `require` does: TLS, with the certificate and the host checked. The pool
  didn't start with them before.
- Fixed: one slow statement on a Postgres or Redis pool could hold up quick
  ones, with room for more connections under `max`. A statement that has waited
  20 ms gets one more connection now, if there's room.
- Fixed: a pooled `SELECT` with a result far over 16 MB was read to its end
  before it failed. It fails as soon as it's over, and its connection closes.
- `pg::query`, and `pg_query` for other languages, learned more types:
  `numeric`, `date`, `time`, `timestamp`, `timestamptz`, `bytea`, `uuid`,
  enums, domains, arrays, and pgvector's `vector`. A parameter can be of any
  type, as text.
- A Postgres error has its `detail`, `hint`, `constraint`, `table`, and
  `column`, when Postgres gives them.
- Private CAs: a `ca` for a Postgres or Redis pool, and for a host or a
  sidecar in a `fetch` list, `{ host = "...", ca = "$X" }`. It's trusted for
  that connection only. A new type of var and secret, `certificate`, holds it.
  A node on 0.2.0 can't load an app that uses one, so update every node first.
- Fixed: in `combd-sdk`, a task that was started while its request was being
  dropped could stay for good, with what it held. All of a request's tasks go
  with it now.
- Changed: a float that is `NaN` or infinite reads as `"NaN"`, `"Infinity"`,
  or `"-Infinity"`. It read as `null`.
- Changed: `json` and `jsonb` come as Postgres writes them, with their spaces
  and their keys in order. A number in one that's too big for 64 bits stays
  whole. It was rounded.
- Fixed: when the bucket's server closed a connection in the middle of an
  answer, combd could take what came as all of it. A node that took over an
  object at that moment could start it from an older state, or from none, and
  lose writes. It took a server that closes cleanly over plain HTTP. Any answer
  that's cut off, or that doesn't say how long it is, is an error now.
- Fixed: a hostile Postgres server that an app's pool names could end the node.
  It could say that a message of 2 GB was coming, and the node kept all of it.
  Or it could make up types without end, over many statements, and use up a
  stack. A message is 17 MB at most now, and types are forgotten in time.
- Fixed: text from an app or a database server could pass for combd's own lines
  in the log, when a message was refused or a pool couldn't connect. What an app
  makes combd log, crashes too, counts against that app's share of the log.
- Fixed: in a fleet, a request to a pool could fail after `wait_ms` with "no
  database connection free in time" though one was free. It could be the first
  request to the pool, or two nodes' first at the same moment. And after the
  pool's manager restarted, it was every request from the other nodes, until
  that node used the pool itself. A node on 0.2.0 does this until it's updated.
- Fixed: after a `COPY` through a pool, its connection could give each
  statement the answer of the one before. It closes now.
- Fixed: a server that isn't Postgres could end the node, with types made of
  other types without end.
- What an app prints (stdout and stderr) goes to combd's log as it runs, a
  line at a time, marked with its app and process. 256 KB a second for each
  app on a node, and the log says how many lines were dropped. Time the log
  takes to write them isn't the app's. Before, they showed only beside a crash.
- `combd new` makes apps for `wasm32-wasip1`, where Rust's clocks and
  `println!` work, and crates that use them. `combd build` builds for the
  target an app's `Cargo.toml` names (`[package.metadata.combd] target`).
  An app that names none builds for `wasm32-unknown-unknown`, as before.
  You need the new target for a new app: `rustup target add wasm32-wasip1`.
- Async handlers stream (`cell_async!` with `stream_mb`): request and answer
  bodies as they come and go, many at once on an instance, and a slow client
  holds up none of the others. A stream may last as long as its client keeps
  up. In `combd-sdk`: `task::stream`, and `examples/live`. The calls:
  `body_read_async`, `answer_start_async`, `answer_write_async`, and
  `answer_cut_async`. Before, every request to such a process got a 500.
- A `fetch` can stream, both ways: the request's body as it's written, the
  answer's status and headers first, then its body as it comes, of any size,
  holding 256 KB each way. A body that's cut off never looks whole. In
  `combd-sdk`: `Fetch::open` and `open_async`. The calls: `fetch_open`,
  `fetch_write`, `fetch_end`, `fetch_answer`, `fetch_read`, and `fetch_close`,
  and the same with `_async`. `send` and `wait` hold bodies whole, as before.
  A node on 0.2.0 can't load an app that uses these, so update every node
  first.
- A client's body can go straight to a `fetch`, and the answer straight to the
  client, without passing through the cell: `pipe_body`, `pipe_answer`, and
  `examples/front`.
- A `fetch` that nobody waits for any more stops: one that's dropped, or whose
  request timed out, was stopped, or crashed. Its connection closes and its
  place is free. Before, it ran until its time was up.
- Changed: a `fetch`'s connection is kept a few seconds for the same process's
  next request to the same place, and requests no longer say
  `connection: close`. A server that closes a connection as a request goes out
  on it fails that request. It isn't sent again, and `sent` is true.
- Fixed: an async handler could ask for things that came back at once faster
  than it took them, and fill the node's memory. They count towards the
  10,000 an instance may have in flight now, past which it crashes.
- Opening a file on `wasm32-wasip1` is an error. Before, it ended the cell.

## 0.2.0 (2026-12-24)

- Bodies are bytes. A request's body reaches a module as it came if the
  module exports `combd_bytes` (others get text, as before), and an
  answer's body can be any bytes. Between processes, `body_b64` carries what
  isn't text.
- While a fleet moves from 0.1 to 0.2, a request or answer that isn't text
  and has to cross to a node still on 0.1 gets a 503 to try again.
- Bodies can be streams: a worker with `stream_mb` reads a request's body as
  it arrives (chunked ones too) and writes its answer as it goes, holding
  256 KB each way at most (`body_read`, `answer_start`, `answer_write`). In
  `combd-sdk`: `stream`, and `examples/files`.
- `combd-sdk`: a body can be any bytes (`Request::bytes`, `Response::bytes`).
  `Response::body` is a `Vec<u8>` now, and `Request::body` is empty when the
  body isn't text.
- Async handlers in `combd-sdk` (`cell_async!`, `task`): one instance of an
  HTTP worker takes many requests at once, each going on where the others
  wait. Timers, pooled Postgres statements, Postgres sessions (closed when
  dropped), and `call` are awaitable, one after another or joined, and work
  can go on after the answer. `examples/quotes` asks three slow services at
  once.
- HTTP requests to the outside (`fetch`, `fetch_async`): a process reaches
  the hosts its `fetch` list names, `*` for the whole internet, and none by
  default. Private networks and cloud metadata take the node's owner too
  (`COMBD_FETCH_ALLOW`), checked after DNS and on every redirect. Capped in
  time, size, number, and rate. In `combd-sdk`: `fetch::Fetch`, and
  `examples/preview`.
- Redis pools (`module = "combd:redis"`): the host keeps the connections and
  the password, and `max` is for the whole fleet, as with Postgres. Single
  commands, batches, `MULTI`, Lua, bytes, TLS, and a connection of your own
  for `WATCH` and `BLPOP`. Commands that would change a shared connection or
  the server are refused, and nothing that may have run is sent twice. In
  `combd-sdk`: `redis`.
- Request headers: a module that exports `combd_headers` gets them, WebSocket
  handshakes' too, with the client's address as combd saw it
  (`combd-client-ip`). In `combd-sdk`: `header`, `cookie`, `client_ip`.
- An answer can have any header but the few that are combd's own. By its
  `etag`, combd answers `if-none-match` with a 304; with `accept-ranges:
  bytes`, it answers a `range` with that part. Static files take ranges too.
- `body_kb`: the most a process's requests from the internet may carry.
- Fixed: a `HEAD` to a cell was answered with its body, which a client on a
  kept connection took for the next answer.
- Fixed: a request combd couldn't read was logged with its headers, cookies
  and keys among them. Only its first line is now, without the query.
- TLS asks for post-quantum key exchange first (X25519MLKEM768): from
  clients, between nodes, and to the bucket, Postgres, Redis, and the hosts
  apps `fetch` from. `COMBD_TLS_PQ` refuses whoever lacks it, and `tls_pq` in
  the stats counts who has it. The crypto library is `aws-lc-rs` now, not
  `ring`; keys and secrets made before still work.
- `COMBD_POOL_ALLOW` is the new name of `COMBD_PG_ALLOW`, which still works.
- A wait an async handler drops is cancelled (`cancel_async`), where it held
  its request's place until it ran out.
- WebSockets in `combd-sdk` (`ws`): open, text, binary, and close as typed
  events; accept or refuse; send, close, list, and broadcast, to all or all
  but one. And `tick_every`. `examples/chat` is a chat, one object per room.
- Fixed: a WebSocket message its object couldn't take (a full queue, a move
  between nodes) was dropped, and nobody was told. The socket closes with
  1013 now, "try again later".
- Fixed: a plain `send` from an event module said it was queued and was
  dropped, and after 16 MB of them every one was refused. And a crash in one
  logs its reason and what it printed, as other modules' crashes do.
- `combd watch` warns when the TLS certificate a node serves is near its
  end: 21 days before, then daily, urgently from 7 days, and once when a
  new one is there. A webhook's alert has a `severity` now.
- CPU workers (`cpu = true` on an `http` process): jobs that compute for a
  long time run on threads of their own (`COMBD_CPU_THREADS`), so the event
  loops keep serving. A line with a limit (`queue`), turns between
  organizations, no time limit, and a job whose client hangs up is stopped.
  `examples/render`.
- `"stop_on_timeout": true` on a `call`: when its time is up, the request
  stops, whatever kind of process has it and on whichever node. By default
  it goes on, as before.
- Fixed: a request whose client hung up while it waited in line for an
  object with `batch` could still run, as part of a batch. And an async
  worker's extra instance could stay for good after its last request ran
  out of time, or after a deploy.
- Durable sends: `send_durable` keeps an object's message with its writes and
  sends it until it's answered with a 2xx, across crashes, restarts, and
  moves. A receiving object does each one once. With a delay, retries that
  back off, and an `UNSENT` request if it's given up on. The protocol is
  model-checked (`spec/Jobs.tla`).
- If an object's commit fails on a single node, what its request would have
  sent (WebSocket messages, `send`s) is no longer sent.
- Sidecars: a process may call a service that runs beside the node, by name
  (`fetch = ["sidecar:recommender"]`). Only the node's owner says where it is
  and which apps may use it (`COMBD_SIDECARS`). It has the limits of any
  other request, and its redirects stay there. In `combd-sdk`:
  `Fetch::sidecar`.
- Shared SQL databases: `module = "combd:sql"` on a `durable` process is an
  SQLite database the app's processes query by name, with batches that are
  all or nothing. Its tables come from `migrations/<name>/*.sql`, each
  applied once, in order, before the new version's first query. It's one
  object, and as fast as one. In `combd-sdk`: `db` and `task::db`
  (`docs/src/sql.md`). A node older than 0.2 refuses a deploy with
  migrations in it.
- Blobs in an object's SQL, as `{"b64": "..."}` both ways (`sql::blob` and
  `sql::bytes`). They were refused.
- Fixed: after a table got a new column, a query an object had run before
  could leave that column out. And `changes` is 0 for a statement that
  changed nothing; it was the last write's.
- **Security fix:** an object whose app was taken down (or whose process was
  removed) ran on the node's first process instead, which can be another
  app's: a leftover alarm was enough. Now nothing runs on it, its storage
  stays as it was, and its alarm fires once the app is back.
- Environments (`[env.staging]`, and `--env staging` on `combd deploy` and
  the rest): one manifest, and for each environment its own domains, vars,
  secrets, objects, pools, versions, and token scopes. It's an app of its
  own to combd, `shop@staging`. Domains, vars' defaults, secrets, and pool
  URLs written out are never inherited, and a deploy that lacks one says
  which. The default environment keeps its name and data. Update every node
  first.
- Fixed: in a fleet, a request to an object whose cell couldn't start (its
  module's start crashed, or its storage failed) was never answered, and the
  object couldn't move. It's a 500 at once now, as on one node.
- Queues: `module = "combd:queue"` keeps messages and gives them to a consumer
  in batches, with Cloudflare's settings: batch size and wait, retries with a
  delay, batches at once, and a dead letter queue. The consumer says for each
  message if it's to be tried again. No other service needed.
- Cron: `cron = ["0 3 * * *"]` on an http process runs it on a schedule, once
  in the whole fleet for each time, never over itself, and once after downtime.
- Topics: `module = "combd:topic"` is pub/sub with no broker. Http processes,
  queues, and objects that join a channel each get every message, in order,
  at their own pace, and are told if they missed any. `keep = false` saves
  nothing, for traffic that may be lost.
- Fixed: a `call` refused for its target's sake (no `id` for an object) could
  be answered a second time, with a timeout.
- An object's SQL refuses a whole number SQLite can't hold (over
  9223372036854775807), where it was quietly kept as a float. Send it as text.
- Timers: an object can send itself durable messages for later (`"self":
  true` with `delay_ms`), as many as it likes, and take one back (`unsend`).
- `examples/jobs`: background jobs that outlive a killed node.
- `examples/aws`: messages from Amazon SQS and SNS, handed to a process.
- An object can ask for its own id (`object_id`), and the SDK has
  `topic::publish`, `join`, and `leave`.
- `examples/channels`: a chat channel too big for one object, spread over
  several, with a topic between them.
- Fixed: a node could start with an id another running node has, if its peers
  were slow to answer. It now waits until half of them say the id is free, or
  for a lease if none answer.
- Sources: `module = "combd:source"` subscribes to Redis or Postgres through
  one of the app's pools, and hands each message to a process as a `SOURCE`
  request, with no request needed to start it and on one node of the fleet. A
  Redis Stream's messages are acknowledged once the consumer answered 2xx,
  and come again until then. Channels (`SUBSCRIBE`, `PSUBSCRIBE`, `LISTEN`)
  are at most once, and the consumer is told when it may have missed some.
- Fixed: when a node died that held some of a pool's connections and wasn't
  the one managing the pool, those counted against `max` for good, until that
  node was back. With all of them on it, no query got a connection. Now
  they're given up once the node was quiet for a lease.
- Durable objects can take other requests while one waits for a `call`, a
  `fetch`, or a database: `max_concurrent` on a durable process, off by
  default. Each stretch between two waits is a transaction of its own, and
  nothing leaves at a wait before what the object wrote is safe. In
  `combd-sdk`: `cell_async!(worker, async object)`.
- Fixed: in a fleet, what an object sent to a WebSocket before accepting it
  was lost, like the past messages `examples/chat` sends to who joins.
- Fixed: in a fleet, an object dropped and restored on the same node while an
  old request of it still waited (on a query, say) could be damaged by that
  request's end: a half-done transaction committed, and later writes going to
  the old, deleted file.
- Fixed: on one node, a failed fsync while the object's next request ran
  stopped its event loop's cells.
- Fixed: in a fleet, an object whose changes couldn't be read to upload them
  took requests and never answered.
- Security, from a review before the release: a cell that broke out of its
  process could name any new key in a fleet's bucket, the catalog's too (the
  node now uses only keys it chose). A hostile Redis could fill a node's
  memory through a source, or kill a pool's connection for good. A hostile
  Postgres's rows were all held before the size check. A cell could hold up
  its loop with a `fetch` of megabytes of JSON.
- In a fleet, a pool can't reach the node at any of its own addresses, as the
  docs said, not only loopback. If a database runs on the node itself, list
  its address in `COMBD_POOL_ALLOW`.
- An async handler (`cell_async!`) has its process's `timeout_ms` to answer,
  when that's over 30 s: it was cut off at 30 s whatever it said, and a long
  scheduled run was tried again beside itself.
- Fixed: on one node, an alarm or a due message whose object couldn't start
  just then (no file handles left, a full disk) was forgotten until a restart.
- Fixed: on one node, a power cut at the wrong moment could leave an alarm or
  a due message waiting until something else woke its object.
- Fixed: a queue whose dead letters have nowhere to go looks again by itself.

## 0.1.0 (2026-12-23)

The first release: Durable Objects on your own machines, as one binary.

**Run an app**
- `combd new`, `combd dev`, `combd build`: an app from nothing to running
  in a few commands (`docs/src/quickstart.md`).
- `combd-sdk`, a Rust crate for apps: a request in, a response out
  (`cell!`), each durable object's own SQLite (`sql::run`, one
  transaction a request), Postgres through the node's pool (`pg::query`),
  alarms, calls between processes, and its panics in the node's log.
- `examples/x`: an X clone on Postgres (users, posts, follows, likes, a
  home timeline), with a check of every route.
- `combd.toml`: stateless processes, durable objects (one per id), a
  process per WebSocket, event cells, Postgres pools, vars, and secrets.
- Static files: an app's `static/` folder rides in its bundle and is
  served where its routes aren't (a folder's `index.html`, a `404.html`),
  from memory, with ETags and any `.br` or `.gz` beside a file. An app can
  be static files alone.
- Postgres pools as most pools work (PgBouncer's transaction mode,
  Postgrex, Rails): a pooled statement's connection isn't reset after it,
  so what it changes in the session (a `SET`) stays for the statements
  after it on that connection; undo it in the app. A session (`pg_open`)
  is reset when it ends.
- A pooled statement waits in a line per pool on each node, and whichever
  connection is free takes the next: no thread between them, so a big
  machine isn't held to what one bookkeeping thread can pass along.
  A session waiting for a whole connection goes first. The line
  (`work.rs`) knows nothing of Postgres: another database's pool can use
  it as it is.

**The runtime**
- WebAssembly cells on combd's own engine: an interpreter, or compiled
  ahead of time to machine code through safe Rust, built by builders and
  signed. No JavaScript engine.
- Preemptive, fair scheduling: a cell stuck in a loop costs its neighbors
  microseconds. A compiled cell waiting on Postgres or another process is
  paused, not blocking its loop. A cell that crashes restarts clean; its request rolls
  back.
- Sessions that sleep: an idle WebSocket costs about 2 KB in combd.
- An overload guard: past 80% of its memory a node reclaims, past 90% it
  refuses new connections (at TCP, so a browser tries another node), and
  it never refuses its own machine's checks.

**A fleet**
- Objects in your own bucket (S3, R2), owned by conditional write; writes
  confirmed by peers and uploaded in batches; a deploy reaches every node
  through the catalog.
- A dead node can be replaced by a new machine with its number and an
  empty disk: it knows its disk is new, and the owners it's a peer of start
  a new epoch it sees whole (`reseats` in stats). An owner is never its own
  peer, so with 2 peers a write is on three machines.
- Placement: objects move to the node their requests come in through
  (`nearest`), spread by hash (`spread`), or pinned to regions (`pin`);
  hooks for your own rules (`policy.rs`).
- mTLS between nodes; admin tokens; secrets sealed per app.
- A pool's Postgres URL is a tenant's, so in a fleet a pool can't reach
  the node itself, link-local addresses, or a cloud's metadata service,
  unless `COMBD_PG_ALLOW` lists them, and it connects to the address it
  checked. combd takes the bucket's keys out of its environment at
  start, and on Linux it's non-dumpable.
- Cells run in a process of their own, apart from the keys, TLS, the
  bucket, and the wire, with an empty environment. On Linux it locks
  itself down before it loads a module: landlock (only the objects'
  files, read only builds, no TCP) and seccomp (no socket, no new
  process, no program, no memory made executable unless it loads
  compiled builds). Objects' files move to `objects/` in the data folder.
  If that process dies, the node starts another and keeps its
  connections; what the cells had in hand gets 503. In a fleet, the
  node claims their objects again from its peers and the bucket, so no
  acknowledged write is lost.
- Builders hold no bucket credentials: one asks any node's admin API for
  work and sends back what it built (`COMBD_FLEET`), each request signed
  with its builder key, which the nodes must list.
- Or pushed to: `combd builder serve` builds each job while its request
  waits, so it can scale to zero and build many at once (Cloud Run). The
  node that claims a job sends it (`COMBD_BUILDER_PUSH`), signed with the
  nodes' push key, which the builder must list; a push that fails is sent
  again on the next ask.
- `combd deploy` (and status, rollback, vars, secrets) to a node with a
  public certificate needs only `COMBD_TOKEN`: the fleet's CA is for a
  fleet with its own.
- Cheap on a bucket that bills per request: an idle node lists its bucket
  once every 30 s (alarms are looked for when one is due, or when a peer
  goes quiet), and an idle builder backs off to 30 s. A restart writes
  nothing to the bucket: the storage test runs once per bucket, and a
  node's records are written only when they change.
- Alerts: `combd watch`, from cron on each node, checks the next node
  answers and says when it's down, every hour while it is, and when it's
  back: by email (Forward Email), Slack, PagerDuty, or a webhook
  (`COMBD_ALERTS`).

**Checked**
- TLA+ specs for ownership, replication, the catalog, and the alarm index;
  a deterministic simulator of crashes, splits, lost messages, and moves;
  the Wasm spec test suite; differential fuzzing; a fuzzer playing a
  hostile cells' process against the node; three rounds of security
  review, each finding proven with a failing test.
- The guard-page wall tested the way V8 tests its sandbox: a fault in the
  running cell's memory traps, and any other fault (another cell's memory,
  a paused cell's, no cell's) still kills the process. Each test was seen
  to fail against a deliberately broken wall. The host fuzzer rewrites the
  cell's memory between calls, with pointer-shaped values.

**Fixed before the release**
- An app that answered with a visitor's own text and no headers of its own
  could be made to send headers it never set, or a split response: a body
  beginning with a NUL was read as headers. A body is always a body now, a
  header's name is letters, digits, and dashes only, and the SDK leaves
  line breaks out of a header's value.

**Known limits** (more in `plan.md`)
- Apps in Rust for now (other languages that compile to Wasm work at the
  ABI level, without the SDK).
- One compromised node can act for the fleet: every node holds the
  bucket's credentials.
