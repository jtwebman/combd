# combd: backlog

What's open, in order. `plan.md` has the design, the decisions, and the
history; this file has only what's left to do. A finished item leaves this
file: its note goes to `CHANGELOG.md`, and its design to `plan.md`.

## 0.1.0, left over

- Publish the draft release `v0.1.0` once its four binaries look right (JT).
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
  - A second node with the same id can start: `node_id_free` takes one window
    with no reply (a third of a lease) as "the id is free". `deploys_reach_every_node`
    can fail on a busy machine because of it, and is left strict.
  - A WebSocket message can vanish: if the object's owner refuses it or
    answers late, it's dropped and the socket stays open, so the sender never
    knows (read in `http.rs`, not yet shown).
  - The limits on a statement (100 ms) and on a request's host time (1 s) are
    wall time, so a busy machine can stop a request that did little.
    `a_big_wal_is_checkpointed_once` may fail there for this reason.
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

1. **Bytes and streams inside combd.** Bodies are text today, from the edge to the cell. Outbound calls and uploads both need this. Old modules keep working.
2. **Outbound HTTP.** The node makes the call and the cell sleeps, as with Postgres. The manifest lists allowed hosts; private, loopback, and metadata addresses are refused after DNS and on every redirect. Caps on time, size, concurrency, and rate. `fetch` in the SDK.
   - **Many requests in one cell, in the SDK.** HTTP workers can already do this (event cells: one instance, 32 requests by default, each yielding while it waits), but only through the low-level calls. Wrap it as `async` handlers, with `fetch`, Postgres, Redis, timers, and `call` all awaitable.
   - **`*` in the allow list** lets an app call any host on the internet, for apps that shouldn't be locked down (`*.example.com` works too). Private addresses and cloud metadata stay closed under `*`: those are the machine's and its neighbors', not the internet. An app that needs one names it, as `10.0.0.5` or `10.0.0.0/8`, and the node's owner has to allow it.
3. **Redis pool.** A `combd:redis` module set up like `combd:postgres`: the node holds the connections and password, the cell sleeps, `max` counts for the whole fleet, and the same address rules apply. Single commands, pipelines, `MULTI`, and Lua `EVAL`, with binary values and TLS (`rediss://`). Caps on time and answer size.
   - Commands that change a shared connection (`SELECT`, `WATCH`, blocking reads) need a leased one, as in a Postgres session. Admin commands are refused.
   - A command that times out may still have run, so combd never retries a write by itself.
   - Subscribing is its own piece (8). Redis Cluster is not in the first version.
4. **Full HTTP at the edge.** Request headers, more response headers, streamed answers, ranges, ETags, and an upload cap per route.
5. **Post-quantum TLS.** Our TLS library (`ring`) has no X25519MLKEM768, so the edge and outbound calls both move to `aws-lc-rs`, with a setting to require it. Measure handshake cost, memory, and binary size first.
6. **CPU trial.** Run AAC, FLAC, and image resizing in the compiled tier against native. The result decides whether codecs run in cells or in a sidecar (10).
   - **CPU workers.** A process can say `cpu = true`: its cells run on threads of their own, away from the loops that serve everyone else, one job per thread from start to finish, with a cap on how many at once, a queue with a limit, and a hard time limit. A job is still stoppable, so an endless loop can't hold a core. The trial measures what the yield checks cost in compiled code, and so whether they're worth removing here.
   - Then, if it pays: nodes set aside for CPU workers, so encoding never shares a machine with live traffic.
7. **Durable jobs.** `call` and `send` between processes exist, but a `send` isn't saved, so a crash can lose it. Add a durable send: saved with the object's writes, retried until the target answers 2xx, to an object or an HTTP worker. `call` stays the one that waits; there is no durable call. For an answer later, the receiver sends a message back: each message says who sent it and carries an ID. A receiving object skips repeats by itself, and the sender is told if a message is given up on. Several timers per object, at-least-once sends with idempotency keys, fan-out with backpressure, retries, and dead letters. Spec and simulator first, then the job-processing example with kill tests.
   - **Queues**, in the shape Cloudflare and workerd use, so it's familiar: a consumer gets a batch, and each message is acknowledged or retried (with a delay) on its own. The settings keep their names: `max_batch_size`, `max_batch_timeout`, `max_retries`, `dead_letter_queue` (another queue). Each queue is a durable object, split by key when busy, and it works across the fleet.
   - **Cron:** a schedule in the manifest, run once per time across the fleet, never overlapping itself; after downtime, one missed run, not all of them. Built on alarms.
   - **A shared SQL database**, like D1: a named SQLite database any worker in the app can query, with batches in one transaction. It's a durable object with a module we ship, so storage, moves, and backups are what objects have. Migrations are applied at deploy, in order, once. Its write speed is one object's, and the docs say so.
8. **Pub/sub: one way to subscribe to anything.** Every source is its own dedicated durable object, of a new type, `source`. It brings messages in from one broker and passes them to the objects that subscribe, through the same handler whatever the broker.
   - **Why an object:** one owner in the fleet, takeover when a node dies, and its own SQLite for settings, subscribers, and position. All of that exists today.
   - **Pull, call, acknowledge (the default):** the source takes a message, calls the worker or object, and waits. A 2xx answer: acknowledge it to the broker. An error, a timeout, or a dead node: don't, and the broker sends it again. combd stores nothing per message; the broker's own retries and dead-letter queue do the work.
   - **Many at once, for durable objects too (opt-in):** an object runs one request at a time today, so waiting on a call blocks it. With this on, it takes other requests while one waits, as event cells do. Writes commit before each wait, so a request is no longer one transaction, and state can change across a wait. One at a time stays the default. Sources use it, up to a limit, and extend the broker's hold on slow messages. Spec and simulator first.
   - **Save first (only where needed):** combd topics, several subscribers for one message, and brokers that can't redeliver. The source commits the message, then delivers it with durable sends (7).
   - **Who gets the messages:** the manifest can point a source at one process, like the `api` worker, with no subscribing code; or objects subscribe while running. Deliveries to a worker run in parallel up to a limit, or in order by key.
   - **The contract:** connect, receive, acknowledge, resume, and whether the broker can redeliver.
   - **Always-on:** the fleet keeps the object running with no request needed. Any object can ask for this. Push sources don't need it.
   - **Built in:** combd topics (a queue per subscriber, no outside service), Redis (`SUBSCRIBE` and Streams), and Postgres (`LISTEN`/`NOTIFY`, plus an outbox table example). The node holds the connection for the object, from the pool, counted in `max`.
   - **Write your own, pull:** the source calls the broker over outbound HTTP (2) with long polling. Example: Amazon SQS.
   - **Write your own, push:** the broker calls a combd URL (4), which goes to the source object. It checks the signature, calls the worker, and answers 200 only if the worker did. Example: Amazon SNS, with only listed topics accepted, subscriptions confirmed automatically, and the certificate fetched only from Amazon's hosts.
   - **Sources that can't redeliver** (`SUBSCRIBE`, `LISTEN`): subscribers get a "you may have missed some" event after a gap. As a setting, a second node listens too and keeps recent messages for the source to replay after a crash. For chat-like traffic, a setting skips the save.
   - **Scale:** a busy source splits into several objects. Order by key is a setting. Measure one source's ceiling before the docs give a number.
   - **Later, not 0.2:** Google Pub/Sub (fits as is); RabbitMQ, Kafka, NATS, and MQTT, which need raw TCP from a cell and their own security design. Check the contract on paper against RabbitMQ now.
   - Caps on subscribers, message size, calls in flight, and stored backlog; at a cap, the source stops pulling. The simulator covers moves, crashes, and duplicates.
9. **WebSockets in the SDK**, with broadcast, and a small chat channel example that uses 8.
10. **Sidecars.** Same path as outbound HTTP, but the node's operator allows the address, never the app. Covers the recommender, and codecs if 6 says so.
11. **Environments.** Staging and production of one app, each with its own domains, vars, secrets, and objects.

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
