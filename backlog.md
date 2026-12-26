# combd: backlog

What's open, in order. `plan.md` has the design, the decisions, and the
history; this file has only what's left to do. A finished item leaves this
file: its note goes to `CHANGELOG.md`, and its design to `plan.md`.

## 0.1.0, left over

- The launch post (`launch/post.md`, JT): run the race against today's
  workerd first, and decide whether the X race goes in. Check its docs
  again then (2026-12-23: its cluster is experimental and runs one app, on
  one thread an instance; a write waits for the bucket; queues and KV don't
  work in it yet; a crashed instance's objects are gone for about 20 s; and
  Rust goes through a JavaScript shim).
- `combd-sdk` on crates.io (JT's account). A trademark search for the name.
- The TLS certificate renews by itself: it expires 2027-03-23.
  `combd watch` warns before a certificate ends.
- Suspected bugs, seen while making the tests steady (each needs a test that
  shows it first):
  - The limits on a statement (100 ms) and on a request's host time (1 s) are
    wall time, so a busy machine can stop a request that did little.
    `a_big_wal_is_checkpointed_once` may fail there for this reason.
- An object with a timer far off that also sends many durable messages: each
  receiver remembers all of them until that timer goes (the sender's lowest
  id on its list doesn't move). A delayed message could get its id as it goes.
- A `call`'s message is read as JSON on the event loop, up to its size limit.
- One row of a hostile Postgres can still be as big as its protocol allows:
  the client library reads it whole.
- Articles: the 11 days down and the $90 of writes; moving off celld.

## 0.2.0, in order: ready to host a real product

On the branch `0.2`, merged to `main` a finished piece at a time (a push to
`main` updates the live nodes). Each piece has tests, caps, docs, an
example, and a review. The first product to move gets nodes of
its own.

**How each piece is checked**
- Before the code, a list of what can go wrong (a crash, a move, a repeat, a
  reorder, hostile input, a full queue), and a test for each.
- Proofs: a TLA+ spec for anything with ordering, ownership, or delivery,
  with known-bad versions it must catch. The simulator runs the real code
  against the same rules.
- A fuzzer for every new parser or trust boundary, written with the piece.
  The full `check.sh` runs them, for a release; `check.sh quick`, on every
  push, doesn't.

1. **Bytes and streams inside combd.** Done on the branch `0.2` (CHANGELOG.md). Event modules (`cell_async!`) stream too since 0.2.1.
2. **Outbound HTTP.** Done on the branch `0.2` (CHANGELOG.md, `docs/src/fetch.md`). Bodies as streams, connections kept between requests, and stopping a request nobody waits for came in 0.2.1. Left for later, when something needs it: a `$VAR` in the `fetch` list, and counts in `/_combd/stats`.
3. **Redis pool.** Done on the branch `0.2` (CHANGELOG.md, `docs/src/redis.md`). Subscribing is its own piece (8). Left for later: Redis Cluster, and a session from a handler that isn't async.
4. **Full HTTP at the edge.** Done on the branch `0.2` (CHANGELOG.md, `docs/src/processes.md`). Left for later: several ranges in one answer, and trusting a proxy's `x-forwarded-for` by its address.
5. **Post-quantum TLS.** Done and measured on the branch `0.2` (CHANGELOG.md, `docs/src/fleet.md`, `combd/RESULTS.md`). Left for later: insisting on it for the bucket, Postgres, and Redis.
6. **CPU trial.** Done (`combd/RESULTS.md`): AAC, FLAC, and image resizing in the compiled tier against native.
   - **CPU workers.** Done on the branch `0.2` (CHANGELOG.md, `docs/src/processes.md`). The yield checks stay: without them it's 0 to 18% faster.
   - Encoding goes to native processes ("After 0.2.0"): the trial measured native at 1.8 to 8.6 times the speed. CPU workers stay for code that isn't trusted. Later, if it pays: nodes set aside for them, so encoding never shares a machine with live traffic.
7. **Durable jobs.** The durable send is done on the branch `0.2` (`combd/src/jobs.rs`, `spec/Jobs.tla`). So are queues and cron (`docs/src/queues.md`). Several timers per object are messages to itself. Left until it's measured: a queue split by key when one object is too slow (the job example is `examples/jobs`). It is: saved with the object's writes, retried until the target answers 2xx, to an object or an HTTP worker. `call` stays the one that waits; there is no durable call. For an answer later, the receiver sends a message back: each message says who sent it and carries an ID. A receiving object skips repeats by itself, and the sender is told if a message is given up on. Several timers per object, at-least-once sends with idempotency keys, fan-out with backpressure, retries, and dead letters. Spec and simulator first, then the job-processing example with kill tests.
   - **Queues**, in the shape Cloudflare and workerd use, so it's familiar: a consumer gets a batch, and each message is acknowledged or retried (with a delay) on its own. The settings keep their names: `max_batch_size`, `max_batch_timeout`, `max_retries`, `dead_letter_queue` (another queue). Each queue is a durable object, split by key when busy, and it works across the fleet.
   - **Cron:** a schedule in the manifest, run once per time across the fleet, never overlapping itself; after downtime, one missed run, not all of them. Built on alarms.
   - **A shared SQL database**, like D1: done on the branch `0.2` (`combd/src/db.rs`, `docs/src/sql.md`), on a durable object combd ships (`combd/src/builtin.rs`: a kind is one entry in a list, for cron and queues too). Left out: reads from copies on other nodes, and trying a deploy's migrations on a copy of the real database.
8. **Pub/sub: one way to subscribe to anything.** Sources from Redis (`SUBSCRIBE`, Streams) and Postgres (`LISTEN`) to one process or object are done on the branch `0.2` (CHANGELOG.md, `docs/src/sources.md`, `combd/src/source.rs`). Google Pub/Sub is done on the branch `0.2.1`. Left for later, when something needs it: counts in `/_combd/stats` (`sources_down` is there), a cap on a stream message's tries, retries sooner than the consumer's `timeout_ms`, order by key for the others, several consumers for one source, and the Postgres outbox example. The rest of the plan: every source is its own dedicated durable object, of a new type, `source`. It brings messages in from one broker and passes them to the objects that subscribe, through the same handler whatever the broker.
   - **Why an object:** one owner in the fleet, takeover when a node dies, and its own SQLite for settings, subscribers, and position. All of that exists today.
   - **Pull, call, acknowledge (the default):** the source takes a message, calls the worker or object, and waits. A 2xx answer: acknowledge it to the broker. An error, a timeout, or a dead node: don't, and the broker sends it again. combd stores nothing per message; the broker's own retries and dead-letter queue do the work.
   - **Many at once, for durable objects too (opt-in):** done on the branch `0.2` (`max_concurrent` on a durable process: CHANGELOG.md, `docs/src/processes.md`, `spec/Many.tla`). Left for sources: extending the broker's hold on slow messages.
   - **Save first (only where needed):** combd topics, several subscribers for one message, and brokers that can't redeliver. The source commits the message, then delivers it with durable sends (7).
   - **Who gets the messages:** the manifest can point a source at one process, like the `api` worker, with no subscribing code; or objects subscribe while running. Deliveries to a worker run in parallel up to a limit, or in order by key.
   - **The contract:** connect, receive, acknowledge, resume, and whether the broker can redeliver.
   - **Always-on:** the fleet keeps a source running with no request needed. An app's own object needs nothing new for it: a schedule (`cron`) starts it, and its alarm keeps it going, on another node too.
   - **Built in:** combd topics (a queue per subscriber, no outside service). Redis and Postgres are done.
   - **Write your own, pull:** the source calls the broker over outbound HTTP (2) with long polling. Example: Amazon SQS, done (`examples/aws`), and simpler: a schedule is already once in the fleet, so no source object is needed.
   - **Write your own, push:** the broker calls a combd URL (4), which goes to the source object. It checks the signature, calls the worker, and answers 200 only if the worker did. Example: Amazon SNS, with only listed topics accepted, subscriptions confirmed automatically, and the certificate fetched only from Amazon's hosts. Done (`examples/aws`).
   - **Sources that can't redeliver** (`SUBSCRIBE`, `LISTEN`): the "you may have missed some" event is done. As a setting, a second node listens too and keeps recent messages for the source to replay after a crash. For chat-like traffic, a setting skips the save.
   - **Scale:** a busy source splits into several objects. Order by key is a setting. Measure one source's ceiling before the docs give a number.
   - **combd's own topics** are done on the branch `0.2` (`combd/src/topic.rs`, `docs/src/topics.md`).
   - **Later, not 0.2:** RabbitMQ, Kafka, NATS, and MQTT, which need raw TCP from a cell and their own security design. Check the contract on paper against RabbitMQ now.
   - Caps on subscribers, message size, calls in flight, and stored backlog; at a cap, the source stops pulling. The simulator covers moves, crashes, and duplicates.
9. **WebSockets in the SDK**, with broadcast, and a small chat channel example that uses 8. Done on the branch `0.2` (`examples/channels`).
10. **Sidecars.** Done on the branch `0.2` (CHANGELOG.md, `docs/src/fetch.md`). Left for later, when something needs it: Unix sockets (std can't connect to one with a time limit, so a stuck one could hold a thread for good), a cap per sidecar, and telling a sidecar which app asks. What 2 left for later goes for these too.
11. **Environments.** Done on the branch `0.2` (CHANGELOG.md, `docs/src/apps.md`). Left for later: a scope for every environment of one app (`acme/shop@*`), environments with `serve-apps`, and a list of an app's environments from the admin API.

## 0.2.1: hosting a large Rust backend

In order. Each piece says what can go wrong first, then has tests, docs, an example, and a security review. Speed is measured before and after where it touches a hot path.

0. **A test app, native first**. Done on the branch `0.2.1` (`examples/orders` at 36f0eee, CHANGELOG.md). Plain axum and sqlx, with its tests, so the count of changed lines is honest. `combd build` and `combd new` move to `wasm32-wasip1`, where Rust's clocks work. What an app prints goes to combd's log, always, with a limit for each app and a count of the lines dropped.
1. **Postgres in binary, both ways**. Done on the branch `0.2.1` (CHANGELOG.md, `docs/src/postgres.md`). The pool passes Postgres's own bytes through and the app's library reads them. JSON stays for `pg::query` and other languages and learns the same types, NaN and infinity too. Errors carry everything Postgres says (constraint, table, column, detail).
2. **Private CAs** for pools, fetch, and sidecars, each for its own connection only. Done on the branch `0.2.1` (CHANGELOG.md, `docs/src/fetch.md`). Left for later: client certificates. No way to skip the check.
3. **Streams in async handlers**, requests and answers. Done on the branch `0.2.1` (CHANGELOG.md, `docs/src/rust-sdk.md`).
4. **A streaming fetch**: stops when dropped, streams both ways, reuses connections (never between apps), and pipes without passing through the cell. Done on the branch `0.2.1` (CHANGELOG.md, `docs/src/fetch.md`). Left for later: a durable object's, one with a body as it comes for `call`, and joining the two sockets in the node (a piped byte crosses to the cells' process and back).
5. **Libraries like axum and sqlx**, apart from `combd-sdk`.
   - sqlx: done on the branch `0.2.1` (`sdk/sqlx`, `docs/src/sqlx.md`). sqlx 0.9 is left for later.
   - axum: done on the branch `0.2.1` (`sdk/axum`, `docs/src/axum.md`), but for its WebSockets. Those are for a later release. plan.md has three ways to do them ("axum in a cell"): the first is recommended, and the way isn't decided.
   - reqwest 0.12 (`sdk/reqwest`, `docs/src/reqwest.md`) and redis 1.x (`sdk/redis`, `docs/src/redis-crate.md`): done on the branch `0.2.1`.
   - Left for later: a handler of its own for `CRON` in `combd_axum::serve!`. It comes to the router as a request to `/`, which an app may have a route for already.
   - Left for later: reqwest 0.13, a client's certificate (for a fetch, and for a pool), HTTP/2 to the outside.
6. **Move the test app**, and say how many lines changed and why. Done on the branch `0.2.1` (`examples/orders`), but for its live feed. The guide, with the list of what can't move, is `docs/src/move-a-backend.md`.
7. **Google Cloud**: the bucket, credentials from the host, Pub/Sub as a source. The bucket is done on the branch `0.2.1`, and was tried on a real one (plan.md, "A fleet's bucket on Google Cloud Storage"). Credentials from the host are built there, and not yet tried on a real machine: plan.md has the commands ("Credentials from the host"). Pub/Sub is built there too, and not yet tried on the real one: plan.md has the commands ("Google Pub/Sub as a source"). Left for later: for Pub/Sub, the node's own identity in place of a key (`"host"`), Google's streaming pull (gRPC), and more than one pull at a time. And **AWS's roles** for a bucket on S3, from a machine (IMDSv2), a container (ECS), or a pod (EKS). It's another protocol, with a session token in the signature, and three places to ask.

Left out of 0.2.1, so it isn't lost: **a pool's settings aren't in the messages between nodes.** During an update, a node on 0.2.0 may lend a connection that it made without the pool's new `ca`. Updating every node before the setting is used covers it, and the docs say so. A hash of the settings in those messages would close it: a node that has other settings says no.

Left out of 0.2.1 too: **a node that's asked to stop doesn't hand its objects over.** `SIGTERM` ends it as a crash does, so each object it has waits for the lease to run out (10 s unless set) at every update. Nothing acknowledged is lost. Seen in the drill on Google's bucket, and the same on S3: 3 to 5 s with a lease of 3 s. A move already seals an object and lets the next node claim it at once (`own.rs`, `try_leave`), so stopping could do that for each.

After it: native processes, then traces over OTLP.

## After 0.2.0

1. **Native processes: sidecars as part of combd.** An app ships a program for the machine itself, for work that Wasm is slow at (audio, video, images). combd starts it, restarts it, and stops it.

   ```toml
   [native.encoder]
   bin = "encoder"              # one per kind of machine, shipped with the app
   callers = ["api"]            # who may call it
   fetch = ["media.acme.com"]   # what it may reach
   ```

   - **Off unless the node's owner turns it on, app by app.** It's for one owner's own code. The sandbox is always on: there's no way to run one without it on Linux.
   - **Who calls it:** it has no port. combd starts it with one private connection, every request comes on that, and the node checks `callers`, as for any process.
   - **What it calls:** it can't open a network connection. It asks the node on the same connection (`call`, `fetch`, queries), and the node checks the manifest, as for a cell.
   - **No way to the metadata server.** A node with credentials from the host (`COMBD_S3_KEY=host`) must refuse to run native processes until they have no route to `169.254.169.254` and the like (`fetch::metadata`), and a test shows it. Whoever reaches that address has the node's rights on the bucket, which is every app's data.
   - **What it sees:** its own program, the system libraries it needs, and a scratch folder with a size limit. Not combd's data, keys, other apps, or other processes. Its environment holds only what its manifest gives it.
   - **How:** the cells' own lockdown (landlock, seccomp: `combd-wall`), a user and namespaces of its own, and a cgroup for memory and CPU. To settle: what a node may set up when it runs in a container, and what happens where it can't (refuse to start it, and say why).
   - **Stopping:** the process is killed, so `stop_on_timeout` and a client that hangs up work as for a CPU worker.
   - **Big bodies:** a request and its answer are 10 MB at most today, and a minute of stereo is more. Streams both ways, or files in the scratch folder.
   - **Mac:** the lockdown is Linux's. Under `combd dev` on a Mac it runs without one, and says so.
   - **Before the code:** the list of ways out to try (as `combd-wall`'s escape tests), a fuzzer for its line, and a security review.
   - **Later:** each in a Firecracker VM, so apps that don't trust each other can have them too. It needs KVM on the node. And GPUs, which need a hole in the sandbox made on purpose.

## 0.3.0

- **A Windows version** (JT, 2026-12-24: for sure in 0.3.0, even if it isn't as locked down). Until then it's WSL2 (`docs/src/quickstart.md`).
   - **The line:** the node and its cells talk over a pair of Unix sockets, handed to the cells' process as open files. Windows needs another pair (loopback TCP with a secret, or named pipes), behind `line.rs`'s `End`.
   - **The listener:** `SO_REUSEPORT` lets a new combd start before the old one stops. Windows has nothing like it, so a restart there refuses connections for a moment.
   - **The lockdown:** landlock and seccomp are Linux's. At first the cells' process runs without them and says so, as on a Mac. Then see what Windows gives for little: a restricted token, a job object, or an AppContainer.
   - **Compiled cells:** a build is a `.dll` there, so `combd-load` and the builders need that target. Compiled code checks its bounds itself, so guard pages (mmap and signals, an option) can stay out.
   - **Files:** key files are kept private by their mode (0600), which is an access list on Windows; and an open file can't be renamed over or deleted.
   - **CI:** `x86_64-pc-windows-msvc` in `release.yml`, and the test suite run on Windows, which nothing does today.

## Later

**Running a fleet**
- More for `combd watch` to say: a disk nearly full, a cells' process that
  keeps dying.
- A bucket-write budget: a floor on how often one object uploads, and a
  fleet-wide cap. Until then an app that lets anyone name objects pays for
  each. ("Security review, in rounds")
- Per-IP limits at the edge.
- A full node that listens again takes one connection and hangs up on it
  (1 in ~440). Decide whether idle sessions may live in swap.
- See restores after a crash (4 at a time) hold on the fleet under a storm.
- A full node pushing objects out, and a `spread` that weighs by memory.
  ("Placement")
- Edge mode, HTTP/2, and HTTP/3. ("The edge")
- Telemetry in the bucket, with our own Parquet writer. ("To do:
  telemetry")

**Security**
- Per-node bucket credentials, so one compromised node isn't the fleet.
- combd's own syscall filter refusing `execve` once it has started.
- Builders isolated from any credential a build could reach.

**Speed**
- The X race on a big machine, combd and Postgres apart; and the p99 at 100
  connections, where Phoenix is still ahead.
- `processes_call_and_send_on_aot` and `an_app_of_processes_on_aot` fail on
  `aot-guard`, which nothing runs.
- Million: split hot chunks. Then a billion checkboxes. ("Queued after it")

**Languages and apps**
- JavaScript, `@combd/js`, on a JS-to-Wasm compiler. ("JavaScript")
- Raw TCP from a cell, and with it sources for RabbitMQ, Kafka, NATS, and
  MQTT.
- Supervisors, and an environment per pull request.
- Workflows: steps that keep their results and run once, over durable sends
  and alarms, as an SDK library. After queues have been used for a while.
- Not planned: a KV service (the shared SQL database, or Redis), and an
  object store's API (outbound HTTP to the bucket, with streams).
- Shipping through npm. ("Shipping through npm")
- The contract as a spec others can build to. ("The contract")
