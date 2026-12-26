# combd: plan

Status: hardening before we tell people about it. A working runtime,
live on a three-node fleet of $6 droplets (the arena and million).
Updated: 2026-10-31

This plan was written before we built anything. Most of it held up. Where
building taught us something, the section below says what changed and why,
and the rest of the plan is updated to match.

**What's open is in [`backlog.md`](backlog.md), in order.** This file keeps the
design, the decisions, and what happened. Where a section here says "left" or
"next", the backlog has the current word.

## Where we were at 0.1.0 (2026-10-26, history)

**Done in the hardening round** (the order we agreed: 1, 2, 4, then 3):
1. **Updates that never take an app down.** A node moves to a new combd
   only once that combd's builds of every compiled module are in the
   bucket (`builds-ready`; it asks for them early). Nodes waiting on
   builds ask for all of them, and try again every 15 s. Frozen bundles
   in the tests keep old deploys loading. Builders are documented
   (examples/arena/README.md, "Builders"); the Windows builder is still
   pulled by hand: tell JT when combd's runtime changes (the pin: rustc,
   `combd/aot`, `combd/mem`), or he sets up Watchtower.
2. **Overload turns people away instead of collapsing.** The whole
   machine's memory is watched; at most `COMBD_MAX_AWAKE` cells at work a
   loop (sleeping sessions wait their turn); a full node refuses new
   connections (a TLS one is closed), never this machine itself. Measured:
   ~30,000 active users held on a 1 GB node, the rest refused, the node
   answering; ~58,000 idle (combd/RESULTS.md, "Overload, without Docker").
3. **Security.** A review (Fable 5.1, high effort) and its fixes: signed
   releases (ed25519, `examples/arena/cloud/release.pub`; the private key
   is the `ARENA_RELEASE_KEY` secret and `cloud/.secrets/release.key`),
   builds named by SHA-256, Postgres `sslmode=require`, gitleaks and
   `cargo audit` in check.sh, Rust 1.99.1 (`rust-toolchain.toml`). The
   leaked DigitalOcean token is rotated. The emSign CA compromise is
   covered (webpki-roots 1.0.10, rustls-webpki 0.103.16; Ubuntu distrusts
   the root); the nodes are patched and on kernel 6.8.0-147.
4. **Nodes without Docker**: systemd, the `combd` user, sandboxed
   (`examples/arena/cloud/combd.service`). kTLS, io_uring and jsc removed.

**Next, in order:**
1. **The soak test: passed** (2026-10-23 04:45 to 10-24 07:30 PDT,
   26.7 h, 3,000 pages; combd/bench/soak/README.md). No swap, no growth
   between chaos events (flat for the 8 h after the last), the only
   restart the chaos kill, nothing refused. The n0 reboot: combd up in
   27 s, its 1,000 connections back within 10 minutes. The outside probe:
   6,234 checks, one not 200 (arena, an instant `000` at 23:19:40, no node
   logged anything; the probe didn't keep curl's error). Before the next
   soak: `report.py` measures growth only after the last chaos event (each
   one moves objects, a step it reads as a slope), and `probe.sh` logs
   `%{errormsg}`. What it showed: after a failure, objects never go home
   (n0 held none for 8 h, its users forwarded across an ocean); see
   "Placement: where an object lives".
2. **Overload, the follow-ups:** a full node refusing at TCP: built
   (2026-10-24; it stops listening while memory is short, at
   `max_conns`, or every loop is behind, a second at least each way; a
   127.0.0.1 listener stays; `tcp_refusing` in stats). Seen on the fleet
   (2026-10-25, RESULTS.md, "On the fleet"): n0 at ~29,500 clicking pages
   refused at TCP and stayed up, and 439 of 441 requests to the name went
   to another node by themselves. Left: a full node listening again after
   `REFUSE_MIN` takes one more and hangs up on it (1 in ~440 failed). The 503 helper moved to `@combd/js`. Then
   decide whether idle sessions may live in swap (105,000 held that way,
   in Docker) or the node refuses first (58,000, as now).
3. **Security review loops: done** (Fable 5.1, 2026-10-24; three rounds,
   "Security review, in rounds"): fixed and live, the unit hardened,
   policy between tenants left to a service's hooks (`policy.rs`).
4. **Placement: objects move to their home** ("Placement: where an object
   lives"): `nearest`, `spread`, `pin`, one hand-off, the target may say
   no. Built (2026-10-24): the hand-off (`own.rs`, the simulator), and on
   the node `nearest` (the default) and `spread` going home, with the
   target's yes (`_combd/take`) and its claim at once (`_combd/claim`);
   then `pin` with areas and a fallback, and `policy::home`, the hook a
   fork writes its own placement in. Seen on the fleet (2026-10-25):
   million's chunks moved to the node their traffic came through, 16 at
   a window (`MOVES_IN`). Cold starts in a storm (all of a node's objects
   restored at once ran it out of memory, and pressure's 1 s eviction made
   it churn): built (2026-10-25), restores 4 at a time
   (`COMBD_RESTORES_AT_ONCE`), 10 s idle before an object is let go for
   memory, a trap's reason in the log. Left: see it on the fleet (the
   local bucket is too fast to reproduce it; RESULTS.md, "The memory guard
   under a burst").
5. **Getting ready to tell people:** a real `combd` binary (not
   `combd-spike`), releases for Linux and Mac, a 10-minute quickstart,
   and the race against celld, workerd, and Cloudflare (queued below,
   under "Compile on deploy") as the launch post.
   **Done (2026-10-25):** the binary is `combd` (package `combd`; the
   folder was `spike/` until 2026-10-26, now `combd/`), with `combd help`, and `combd new`, `build`,
   `dev` for an app. The nodes run it as `combd` (their unit and update
   script moved over 2026-10-25, and to `combd/` paths 2026-10-26, one at
   a time), and so does the Windows builder (2026-10-27): no `spike` or
   `combd-spike` links are left in the images. `combd-sdk`
   (`sdk/rust/`): a Rust crate for apps (`cell!`, `Request`, `Response`,
   `sql::run`, alarms, `call`, `send`, `env`), with no proc macro.
   `docs/src/quickstart.md`, each step run as written (new, dev, change it,
   serve-apps). `.github/workflows/release.yml`: Linux x86_64 and arm64,
   macOS arm64 and x86_64; a `v*` tag makes a draft release (all four
   built and ran on GitHub's runners). The race (`bench/click/`, one
   command; RESULTS.md, "The click race"): on one CPU and 1 GB, combd
   held ~156,000 idle pages to workerd's and celld's 3,000 to 6,000, and
   20,000 clicking pages with none lost, where they were killed for memory
   by 5,000 to 10,000. The post: `launch/post.md`, a draft for JT. Left: a
   first tag (JT), `combd-sdk` on crates.io, the `spike/` folder's name (done 2026-10-26: `combd/`),
   and what the race found in combd: pages arriving ~14,000 a second
   outran the memory guard (killed for memory, 2 of 4 tries): fixed
   (2026-10-25: measured on accept, sessions freeze at once under
   pressure, reclaim at 80% and refuse at 90%; 0 kills in 6 bursts, the
   cgroup's peak never at its limit; RESULTS.md, "The memory guard under a
   burst").
6. **The X clone on Postgres**, v0.1's last item. Scope (JT, 2026-10-26):
   posts and a home timeline, follows, likes; no live updates, no auth.
   **Done (2026-10-26):**
   - Compiled cells in release builds (aot-lite) wait on Postgres and
     `call`: a call of a module that imports them runs on a fiber
     (`combd-load`'s `fiber`); million's page is compiled now too
     (`/api/count` 37,000 to 101,000 req/s). `combd_sdk::pg::query`.
   - `examples/x` (+ `check.sh`), `examples/x-phoenix`,
     `examples/x-workers`; the race, `bench/x/` (README: how it's kept
     apples to apples). combd leads Phoenix by 12% to 40% at every level
     (RESULTS.md, "The X race on Postgres"); the Workers are held by a
     connection per request, even with PgBouncer in Hyperdrive's place.
   - What it found in combd, fixed: the pool slowed as it grew; every ask
     went to the manager and was cancelled; the SDK's JSON went through
     `Display`; pooled statements were reset after each (now not, as
     Postgrex, Rails, PgBouncer: JT's call, documented in pg.rs, the SDK,
     the CHANGELOG); one agent thread passed every statement along (now a
     line per pool, `work.rs`, database-agnostic, that members take from;
     a waiting session goes first). Loop wakers write once per wake-up.
     Threads are named by role (`loop-N`, `pg-agent`, `pg-conn`).
   Left:
   - Whether the X race goes in the launch post (JT).
   - **A second wall around the engine** (JT, 2026-10-29: before release).
     See "Before release: a wall that holds when the engine doesn't".
     Steps 1 to 4 done (2026-10-31): the cells in a locked-down child,
     which starts again when it dies (C4c). Step 5, cordons, deferred
     (JT). Seen on x86-64 (the droplets, 2026-11-12), late: the arena's
     systemd unit refused landlock and seccomp, so from 2026-10-31 no node
     started, for 11 days, and each try ran the bucket's storage test
     (1.8 million PUTs a day, about $90 of R2 writes). The unit allows
     `@sandbox` now and waits longer between failed starts. A restart
     writes nothing to the bucket now (the storage test runs once per
     bucket, noted in `data/bucket-ok`; a node's records are written only
     when they change). And nothing told us: `combd watch` does now
     (alert.rs: each node checks the next from cron, and says down, hourly,
     and back up by Forward Email, Slack, PagerDuty, or a webhook). Live
     on the arena's nodes (2026-11-12): `/etc/combd/alerts` and the cron
     line, copied by hand. More to alert on later, through the same
     `alert::tell`: a disk nearly full, a cells' process
     that keeps dying. (A certificate near its end: done, 2026-12-23.)
   - Phoenix keeps the shorter p99 at 100 connections (23 ms to 29 to 37).
   - Show the agent's ceiling gone on a big machine (here Postgres runs out
     first): a many-core box, combd and Postgres apart.
   - `processes_call_and_send_on_aot` and `an_app_of_processes_on_aot` fail
     on aot-guard (their apps' modules are interpreted on an AOT-only
     engine); nothing runs them.
7. **JavaScript: `@combd/js`**, a Workers-compatible library over
   combd's host (`fetch` handler, Request/Response, `DurableObject`,
   `storage.sql`, WebSockets; it answers to `cloudflare:workers`), on a
   JS-to-Wasm compiler: try scriptc (vercel-labs/scriptc) first: can its
   Wasm import combd's host calls, what does its runtime cost a cell, and
   how fast is it on `langs/js/app.js`. With it, a browser-side helper
   (`@combd/js/client`): on a 503, or a WebSocket that can't connect, try
   another node from `/_combd/nodes` (see "JavaScript").
8. **A billion checkboxes** and the four things it needs first (per-IP
   limits, a bucket-write budget with push-back, cheap cold wakes, hot
   chunks): under "Compile on deploy", queued.

## The one-line idea

Durable Objects, rebuilt from scratch in Rust, with an Erlang-style runtime.
Every cell is a tiny sandboxed process. The scheduler pauses any cell that runs
too long, so no one cell can take over a CPU. A cell that breaks just crashes
and restarts clean. State lives in SQLite and a bucket you own.

## Decisions so far

- **Ground up.** Inspired by celld and workerd. We use none of their code.
- **No V8. No Node.js.** Not in the first build, maybe never.
- **Rust first.** User code is Rust compiled to a Wasm component
  (`wasm32-wasip2`). Other languages can come later through the same API.
- **Erlang ideas.** Preemptive fair scheduling, let it crash, supervisors.
- **Security is not a later phase.** Built in from the first commit.
- **Correctness is proven, not hoped for.** Formal spec and deterministic
  simulation come before features.

## What building taught us

Each of these started as a line in this plan, met real code or a real test,
and changed. Numbers and details are in [combd/RESULTS.md](combd/RESULTS.md).

**Our own engine was the right bet, with one gap.** We planned our own Wasm
interpreter and kept it: against Wasmtime it won load time (about 85x),
cell start (about 25x), crash restart (about 3x), memory, and binary size.
It lost raw compute badly (15x to 39x), so we added an ahead-of-time tier
that turns Wasm into safe Rust. Over HTTP, a combd cell beat Bun by 1.3x to
1.6x per core.

**JavaScript: compile it, don't interpret it.** A QuickJS spike showed
interpreted JS can't beat Bun, not even native QuickJS. So we dropped
QuickJS and wrote jsc, which compiles JS to a normal Wasm cell. It beats
Node on every route; it's still 9% to 32% behind Bun.

**Capturing writes: SQLite's own WAL, not a custom VFS.** The plan left this
open. Reading the WAL's committed frames (the Litestream and LiteFS way)
covers everything, schema changes too, with no VFS to maintain.

**fsync was 90% of the cost of a write.** So answers now wait on a group
commit (one fsync covers many writes): hot writes went up 8.3x. The event
loop never fsyncs, and checkpoints run off the loop too.

**"S3-compatible" isn't one thing.** MinIO stopped publishing images, so we
use Silo (a MinIO fork). SeaweedFS passed one-at-a-time tests but let 2 to 6
of 16 racing writers win one conditional write, which would let two nodes
own one object. So every node runs a 16-writer race against its bucket at
startup, and refuses to serve on one that fails.

**The fleet must not hit Erlang's walls.** Asking "what about 100, 1,000,
10,000 nodes, or worldwide?" gave us the scaling rules below: no full mesh,
no chatty heartbeats, no global registry, small frames, timeouts measured
per peer.

**D3 came sooner than planned, because the scaling rules demand it.** The
plan said "fast fleet writes, only after D2 is solid." D2 was solid, and a
bucket round trip per write can't scale in cost or speed. So we built D3
right after, the same careful way: spec, then simulator, then real nodes.
- **Every peer must confirm, not "1 or 2".** One fenced peer is what stops
  an old owner, and that only works if an acknowledgement needs them all.
- **A dead peer slows writes, it doesn't stop them.** A write the bucket
  already has can be acknowledged the D2 way.
- **TLA+ found a real bug in the first design.** A new owner skipped the
  fence because the old epoch had no manifest yet; the old owner then wrote
  one late and served writes that were lost. Fix: fence unless the old
  epoch was sealed.
- **The spec asked for something a node can't do.** It read "which epoch has
  a manifest" at the instant of the fence. Now the peer hands back every
  epoch's tail, and the owner picks after listing the bucket.
- **The simulator found a bug the spec couldn't,** because the cleanup that
  caused it wasn't in the spec: peers drop old epochs' logs, which broke an
  owner that froze and woke late. Fix: stop when a newer manifest exists.
  Both are in the spec now.
- **The result:** on the cluster, about 1.6x the writes and half the p50
  (14 ms vs 28 ms), every object correct.

**A peer that loses its disk forgets two things, not one.** It forgets what
it held, and, worse, whom it fenced, which could let an old owner get writes
confirmed again. Now a wiped peer relearns its fence from the bucket before it
answers anything, and speaks only for epochs that began after it came back.
TLC found that our first rule ("it has a log of that epoch since the wipe")
was wrong, because a log being re-sent can be partial. Checked in the spec,
the simulator, and the cluster (kill a node and delete its disk).

**Network splits found three ways we held clients too long.** Safety held
through every split, in the simulator and on the cluster. But an owner cut
off from the bucket gave its objects up on the first lost upload; a node
that couldn't reach the bucket kept clients waiting forever; and one cut
off from everything but its clients held them until they timed out. Fixed
all three: D3 keeps serving on its peers, cut-off nodes say "retry" fast,
and nothing waits longer than a lease. With the owner cut off from the
bucket, D3's typical stall went from 4.7 s to 1.3 s.

**The official Wasm testsuite: 30,497 checks pass, 0 fail.** It found that we
loaded modules using instructions we don't run and only trapped when one ran,
and that a module with two memories silently got memory 0's answers. Both
are refused at load now, by name. What we don't support is counted, not
hidden (SIMD, imported memories and tables, memory64, GC, table copy).

**Differential fuzzing found real bugs in both engine tiers.** Random valid
modules run on our interpreter and Wasmtime (and on the AOT tier against the
interpreter); results, traps, and every byte of memory must match.
- **The interpreter gave a wrong answer:** `big == extend(0)` said "equal".
  A compare swapped its operands for an immediate, and a constant too big for
  one landed in the slot holding the other operand. Wrong, but it only
  touched the cell's own frame.
- **The guard-page AOT build missed traps.** LLVM deletes loads whose value
  is never used, so an out-of-bounds load that should trap never happened.
  No memory outside the cell was touched (the load was removed, not done),
  but Wasm says it must trap. Fixed the way wasm2c does: an empty asm keeps
  every load. It costs 2% to 5%.

**The host API was the weak wall.** Fuzzing it found that one cell could
panic the host (a wrongly typed import), burn seconds of host CPU
(`fd_write`), or take gigabytes of host memory and disk (SQL). The fix
pattern every time: a cell's fuel only counts its own instructions, so
everything the host does for a cell needs its own cap. Values are now 2 MB
(as Cloudflare's), statements 100 ms, objects 1 GiB, and host time 1 s per
request. Fuzzing HTTP found that any client could crash the event loop with
a huge `Content-Length`.

**Benchmarks on a busy laptop lie.** Runs of the same build swung 2x to 5x
while other work ran on the machine. Only runs that alternate A and B can
be compared. Honest totals need quiet Linux machines.

## What happened (the news)

- **Oct 9, 2026:** Cloudflare bought Deno. Deno gets one more year of fixes,
  then development ends. Deno Deploy shuts down in six months.
- The prize was **celld** (Aug 2026, Apache-2.0, now v0.6.2). Cloudflare plans
  to fold its ideas into workerd. Ryan Dahl and Bert Belder lead that work.

## What we learned reading celld

The repo is in `reference/celld` (read only, never built). About 116k lines of
Rust plus 35k lines of JS.

### Where the size really is

| Part | Lines | What it means for us |
|---|---|---|
| V8 executor (`js.rs`, `js/`, runtime pool) | ~27k Rust | We skip this. Wasmtime does the hard part. |
| JS harness and Node polyfills | ~34k JS | We skip this entirely. |
| Durability core (logic, ltx, node log, replication, ownership, bucket) | ~41k | **This is the real work.** |
| Everything else (KV, D1, Queues, R2, Workflows, containers, CLI, telemetry) | ~48k | Mostly later or never. |

V8 was well contained in celld, behind one enum (`CellHost`). The hard,
valuable part is the distributed storage layer, and that is what we must
rebuild with great care.

### Ideas worth copying (as ideas, not code)

1. **A pure decision core.** All coordination logic is one function:
   `on_event(state, event) -> Vec<Effect>`. No I/O, no clock, no randomness
   inside. A real executor and a simulator both drive it. This is what lets
   you test millions of crash and race schedules.
2. **The bucket is the only coordinator.** One record per cell
   (`{node, epoch}`), claimed by conditional write (compare-and-swap). One
   record per node with a lease expiry. No consensus, no control plane.
3. **Every activation takes a new epoch.** Data goes under
   `cells/<cell>/e<epoch>/`. A stale owner can keep writing, but only into a
   dead prefix. That is the fence.
4. **The output gate.** Nothing leaves the cell (response, fetch, socket write,
   stream chunk) until the writes it could reveal are durable. A client never
   sees a value a crash could still lose.
5. **Self-fencing.** A node that can't renew its lease stops serving and exits.
   A supervisor restarts it. (Very Erlang already.)
6. **Startup storage test.** Every node proves the bucket really honors
   conditional writes before serving. Some S3 clones silently ignore them.

### Lessons from their mistakes

- **Review and tests missed a split-brain that lost writes.** TLA+ model
  checking found it, plus four other bugs. Their simulator and specs are
  **not** in the public repo, so we must build our own.
- **Bucket-only writes are slow.** Their lab measured ~600 ms to prove a write
  through the bucket, and ~25 ms when 1 to 2 peer nodes fsync a copy. The
  peer path is fast but is where most of the complex recovery code lives.
- **Subtle rules a rewrite must keep** (from their code comments and issues):
  - A same-node wake still takes a new epoch, or two histories mix.
  - A bucket proof re-reads the ownership record before saying "done".
  - A failed lease write is followed by a read-back, never a blind retry or an
    instant fence. (It might have actually succeeded.)
  - A remote lease is aged from when the read was *sent*, not when it came back.
  - A peer's HTTP error never proves its data is gone.
  - Old epoch cleanup must follow a strict order, or a fenced node can delete
    its successor's base.

### Security gaps we must not repeat

celld says plainly it is single-tenant and trusts the app code. Reading the
code showed why:

| celld gap | What we do instead |
|---|---|
| Worker `fetch` and TCP can dial anything, including `127.0.0.1` (the internal admin port) and `169.254.169.254` (cloud metadata, which can leak bucket keys) | Default-deny egress through one broker. Resolve DNS, check the IP against loopback, private, link-local, CGNAT, and metadata ranges, then connect to that exact IP. Re-check on redirects. |
| Most admin routes have no auth | Admin API on its own listener, mTLS only, scoped roles. |
| One shared HMAC key for all nodes and the CLI. Only the tunnel handshake is signed. No encryption. | mTLS between every node, a cert per node from a fleet CA. Authenticate before reading any body. |
| Up to 1 GiB buffered before auth is checked | Auth first, then small body limits that stream. |
| TCP socket ids are plain integers any isolate can guess | Unforgeable handles in a per-instance table (Wasmtime `ResourceTable`). |
| No default CPU limit | Every cell always has a CPU budget (see scheduler). |
| Secrets are plain text in the bucket | Secrets are their own type, envelope-encrypted at rest. |
| 94 `unsafe` sites, pre-1.0 C extension reachable from user SQL | `#![forbid(unsafe_code)]` everywhere except one small, audited FFI crate. No SQLite extensions. Fuzz the SQL layer. |

**Rule: a cell never sees another cell's bytes.** Every byte of a new cell's
memory starts as zero, as the Wasm spec requires. Today that comes from
`calloc` (kernel zero pages or glibc `memset`). If we ever pool and reuse
memory buffers to make spawn faster, the used part must be wiped before reuse.
The test `fresh_cells_never_see_old_memory` guards this.

## The sandbox: what Wasm gives us, and what it doesn't

**Free with Wasm:**
- No system calls. A cell can only call the imports we hand it. No import, no
  access.
- Memory is one bounds-checked block per cell. A cell can't even address host
  memory or another cell's memory.
- Growing memory asks Wasmtime, not the OS. Our `ResourceLimiter` decides.
- No jumping to random addresses, no rewriting code, no reaching the call
  stack. Overflow tricks can't escape the box.

**Not free:**
1. **Wasmtime bugs.** Its compiler (Cranelift) has had a sandbox-escape bug
   before (2023). Stay current, and don't make Wasm the only wall.
2. **Our host functions.** Every import is a door we wrote. Keep them few and
   small, no `unsafe`, fuzz them all. This is where celld's real gaps were.
3. **Timing side channels (Spectre).** Cells in one process can leak through
   timing. No high-precision timers for cells. Separate tenants by process.
4. **Hogging CPU and memory.** Covered by the scheduler limits below.

**Four walls:**
1. Wasm sandbox
2. Capability-only host API with unforgeable handles
3. One OS process per tenant, locked with seccomp and landlock, no direct
   network (only through our egress broker)
4. Later, for hostile code: a microVM (like Firecracker) per tenant group

## Stateless Workers too

combd can run plain Workers (Cloudflare-style stateless handlers) as well as
Durable Objects. A Worker is just a cell with no name and no storage:

| | Durable Object cell | Worker |
|---|---|---|
| Identity | a name, like `chat/room-42` | none |
| Where it runs | exactly one owner node | any node, many copies |
| Storage | its own SQLite | none (talks to cells, or out via fetch) |
| Needs leases, epochs, the bucket | yes | no, only to fetch the deploy |

Workers skip the hardest part of combd (ownership and durability), so they are
the easy half. A Worker reaches a Durable Object through a binding, like a DO
stub on Cloudflare.

**Warm instances are reused across requests,** like Cloudflare reuses
isolates. Globals, caches, parsed config, and connection pools survive between
requests, and init work runs once. Each node keeps a small pool of instances
per Worker and grows it with load (one instance runs one handler at a time,
unless the guest SDK interleaves requests with async).

An instance is replaced, not reused, when it:
- crashes (let it crash: the next request gets a fresh one),
- goes over its memory limit,
- belongs to an old deploy,
- sits idle long enough to be evicted.

Cheap spawning (3 to 9 us in phase 0) makes all of those fast, but it is not a
reason to throw instances away on every request.

## Levers and visibility (more than Cloudflare gives)

Cloudflare must treat every customer the same and hide its internals. combd
runs on your machines, so it can hand you the controls and show you
everything. Our own interpreter makes the data cheap: it already sees every
slice, every host call, and every byte of memory.

### Levers you can set (per Worker or cell class)

| Lever | What it does |
|---|---|
| `concurrency` | Max requests in flight per instance. 1 = strictly one at a time. Higher only helps guests that interleave async I/O. |
| `min_warm` / `max_instances` | Instances kept warm, and a ceiling per node and per fleet. |
| `recycle` | Replace an instance after N requests, an age, or a memory high-water mark (before it hits the hard limit). |
| `cpu_per_request` | Reduction budget per request. Over it = trap. |
| `slice` | Reductions per slice. Smaller = lower tail latency for neighbors, larger = more throughput. |
| `weight` | Fair share of CPU against other Workers, like BEAM process priority. |
| `memory_max` | Hard memory cap per instance. |
| `snapshot_after_init` | Run init once, snapshot the instance, and start every new instance from that snapshot. New instances come up already warm. Only our engine can do this. |
| `placement` | `nearest` (the default), `spread`, or `pin` to regions or an area. See "Placement: where an object lives". |
| egress | Allowlist of hosts the Worker may call. |

### Auto mode: set a target, not a number

Most people should not hand-tune these. In auto mode you set a goal, like
"p99 under 50 ms" and maybe a cost cap ("at most 2 GB"), and a controller
adjusts concurrency and instance counts in near real time (every 100 ms to
1 s).

What it watches, per Worker: arrival rate, queue wait, CPU (reductions) per
request, time spent waiting on host calls (SQL, fetch), memory per instance,
and crash rate.

How it decides:
- **Little's law:** requests in flight = arrival rate x latency. Divide by
  concurrency to get the instances needed.
- **I/O-bound** (most time waiting on host calls): raise concurrency per
  instance, so one instance handles many waiting requests.
- **CPU-bound:** keep concurrency at 1 and add instances, up to the cores.
- Scale up when queue wait threatens the target. Scale down slowly when idle
  (hysteresis, so it doesn't flap).
- Respect `max_instances` and the cost cap, and say so when the target can't
  be met.

The controller is a pure function, `on_tick(stats) -> actions`, like the
ownership decision core. So it gets tested in the simulator against bursty,
spiky, and slow-host-call traffic before it ever runs for real.

### What you can see

- **Per request:** CPU (reductions) used, wall time, queue wait, time per host
  call type (SQL, fetch, cell RPC), how often it was preempted, memory high
  water, and which instance served it.
- **Per instance:** age, requests served, memory now and peak, crashes.
- **Live view:** `combd top`, like `htop`, or like Erlang's Observer. Every
  Worker and hot cell, with its rates, latency, CPU, memory, and what the
  auto controller is doing and why.
- **Crash snapshots you can replay.** A cell is plain data, so when one
  crashes combd can save it as it was at the crash and replay that exact run on
  your laptop. Opt-in only: snapshots hold user data, so they are encrypted
  and access-controlled.

Each Worker only sees its own numbers, never another tenant's.

## Bring your own database

Cells and Workers need to reach Postgres, MySQL, and friends, not just their
own SQLite. Cloudflare solves this with Hyperdrive. combd builds it in.

### Why the host owns the pools

There can be thousands of instances, and they come and go. If each one opened
its own connection, 10,000 cells would mean 10,000 connections and a dead
database. So the **host keeps the pools**: a few connections per node per
database, shared by every instance on that node. A cell never holds a socket.
It holds a `db` binding.

**Update: no per-node pools. One pool per database, for the whole fleet.**
1000 nodes with a pool of 4 each is 4,000 connections, and Postgres defaults
to 100 (each costs it 5 to 10 MB). So a pool is one manager per database
(`pg-main`, `max = 100`), and Postgres never sees more than `max`:
- **A member** is one connection, started on the node of the caller who
  asked, so a holder's queries stay on its node. **A lease** is a member
  checked out by one holder (a request, an event-cell request, an object).
- **The manager** keeps the books: who holds what, the line, the count.
  Asked with none free, it starts a member, up to `max`; at max, the ask
  waits in line and fails after its wait time. A member resetting (just
  released) is waited for, not doubled: a reset is ~0.2 ms, a connect 2 to
  5 ms.
- **At max, the nearest free member is reused.** The asker sends its round
  trips to other nodes, and the manager picks the closest. Members never move:
  in a busy fleet (1000 nodes, 100 members) moving would mean a reconnect on
  almost every lease.
- **Release:** the member resets (`ROLLBACK`, then `DISCARD ALL`) and tells
  the manager it's free. A lease held past its time is taken back by the
  member itself (it rolls back, and the holder's next call gets an error),
  so that works even when the manager is unreachable. Members free past the
  idle time stop.
- **A manager takeover** can briefly overshoot (the old members are still
  finishing), so "too many clients" from Postgres means "wait in line", not
  "fail". The new manager tells every node to stop members from older
  epochs; no heartbeat needed. Per pool, `on_manager_loss`: `finish` (the
  default: finish the current lease, then stop) or `stop` (die now, like a
  linked process in an Elixir supervisor tree).
- **An ask before its manager is ready.** Another node can see a claim before
  the node that made it does, and a manager that restarts is named for an
  epoch it no longer has books for. Nobody sends an ask twice, so the node
  keeps it, and claims the pool if it has to.
- **General:** the manager is `pool.rs`, with no I/O and nothing Postgres in
  it. Postgres is the first member kind (in Rust); users' own kinds (Redis,
  a rate-limited API client) come later on the same core.

### How a query flows

1. The cell calls `db.query(sql, params)`, a host import.
2. The engine returns `HostCall`, and the cell is simply paused. A paused cell
   costs ~21 KB and no CPU, so waiting on the database is nearly free.
3. The host borrows a pooled connection, runs the query, returns the
   connection, and resumes the cell with the rows.

```wit
interface db {
  /// A pinned connection. Lives as long as the handle, across many calls and
  /// many requests. Session features all work here.
  resource session {
    query: func(sql: string, params: list<value>) -> result<rows, db-error>;
    begin: func() -> result<transaction, db-error>;
    listen: func(channel: string) -> result<_, db-error>;  // NOTIFY arrives as an event
    close: func();
  }
  resource transaction {
    query: func(sql: string, params: list<value>) -> result<rows, db-error>;
    commit: func() -> result<_, db-error>;
    rollback: func();
  }
  query: func(binding: string, sql: string, params: list<value>) -> result<rows, db-error>;
  begin: func(binding: string) -> result<transaction, db-error>;
  session: func(binding: string) -> result<session, db-error>;
}
```

### Rules

- **Two modes.**
  - **Pooled (default), like PgBouncer's transaction mode.** A connection is
    lent for one query, or held for one transaction. A `transaction` handle
    can span many calls within a request. Best for most Workers.
  - **Pinned session, which PgBouncer can't pool at all.** `db.session()` pins
    one connection to the cell for as long as the handle lives, across many
    calls and many requests. Everything session-scoped works:
    - transactions that span requests (`BEGIN` in one request, `COMMIT` in a
      later one),
    - session advisory locks (`pg_advisory_lock`),
    - `SET`, temp tables, cursors, session prepared statements,
    - `LISTEN` / `NOTIFY`, delivered to the cell as events.

    Durable Objects are the natural home for this. A DO has one name, one
    owner, and runs one thing at a time, so it can own a connection the way
    an Erlang process owns a resource. A Worker can hold a session for one
    request, and reaches longer-lived sessions through a DO.
- **Crash = rollback.** If a cell traps mid-transaction, the host rolls back
  and returns the connection. Let it crash, and the database stays clean.
- **Locks.** Row locks (`SELECT ... FOR UPDATE`) and transaction advisory
  locks (`pg_advisory_xact_lock`) work in both modes and end with the
  transaction. Session advisory locks need a pinned session. A cell waiting on
  a lock is just paused, so waiting costs no CPU. `lock_timeout` is a lever,
  and deadlocks come back as normal errors.
- **Sessions end cleanly, and that releases the locks.** A session closes
  when its handle is dropped, when the cell crashes, hibernates, or is
  evicted, and when its node fences itself or loses the cell. Postgres
  releases session locks when the connection closes, so a lock can never
  outlive its owner. When a cell moves to another node, the new owner simply
  waits for the old connection to close before it gets the lock: mutual
  exclusion holds, and the ownership epoch and the database agree.
- **Open sessions keep a cell resident.** A cell holding a session or an open
  transaction doesn't hibernate until `session_idle_timeout` passes. Then the
  host rolls back, closes the session, and lets it sleep.
- **Sessions can't starve the pool.** Pinned sessions count against the
  fleet-wide cap, and `max_sessions` per binding keeps room for pooled
  queries. When no session is free, `db.session()` waits until its deadline,
  then fails.
- **Clean before reuse.** Before any connection goes back to the pool, the
  host rolls back anything open and runs `DISCARD ALL`. That resets `SET`,
  drops temp tables, unlistens, deallocates statements, and releases every
  advisory lock. If anything about the connection looks off, it is closed
  instead of reused. Nothing leaks between Workers that share a binding.
- **Prepared statements are cached by the host** per connection, so cells
  get the speed without managing names.
- **Credentials never reach the cell.** They are an encrypted secret that only
  the host decrypts. The database host must be in the binding config; the
  egress broker blocks everything else.
- **Fleet-wide connection cap.** You set "at most 200 connections" for the
  whole fleet. Each node takes its share, using the live node count from the
  bucket leases it already reads. No new coordination service.
- **Backpressure, not pileups.** When the pool is busy, requests wait in a
  queue with a deadline. If the database is down, a circuit breaker fails fast
  instead of piling up.
- **Timeouts:** per query, and a max transaction time, so a stuck cell can't
  hold a connection forever.

### Levers and visibility

- Levers per binding: `max_connections` (fleet-wide), `max_sessions`,
  `min_idle`, query timeout, `lock_timeout`, max transaction time,
  `session_idle_timeout`, queue deadline, and read-replica routing.
- Lever per cell class: a scheduling boost for cells holding a database lock,
  so a lock holder is never starved behind busy neighbors.
- Query caching for reads, opt-in per binding with a TTL. Off by default,
  because stale data is a correctness risk.
- You can see: open, idle, and busy connections, pinned sessions and which
  cell holds each, locks held and lock wait time, pool wait time, query
  latency p50 and p99, slow queries, and errors, per binding and per Worker. Auto mode
  uses "time waiting on the database" to raise concurrency per instance.

### Also: raw TCP

For drivers or protocols we don't pool, a cell can open a TCP socket through
the egress broker (like Cloudflare's `connect()`). No pooling help there, and
it still obeys the allowlist.

### Order

Postgres first (most common), then MySQL. The host uses a well-tested Rust
driver for the wire protocol. Each cell's own SQLite stays the default for
per-cell state. A shared database is for data many cells need.

## JavaScript

**Now (2026-10-22): jsc is retired** (git keeps it; `langs/js` stays as
the yardstick). JS comes back as `@combd/js`, a Workers-compatible library
over combd's host, on a JS-to-Wasm compiler that isn't ours to maintain:
scriptc first (see "Where we are, and what's next"). Compatibility with
Cloudflare comes from the library, not the compiler. What follows is the
plan as it stood, kept for the reasoning.

**The browser side too: `@combd/js/client`** (2026-10-24), plain JS in the
page, not compiled. A full node refuses at TCP so a browser tries the
name's next address by itself, but that misses a node that answers 503
over plain HTTP, a page already loaded whose fetch or WebSocket meets a
full node, and a name with one address (a load balancer). The helper
wraps `fetch` and `WebSocket`: on a 503 (or a socket that can't open) it
asks `/_combd/nodes` once, then tries the others in order of its measured
round trip (the arena's game already measures), with backoff, and
remembers the one that worked. Small, no dependencies, and it works with
any combd app, Rust or JS.

Most Workers code is JS and TypeScript, so combd needs it to grow past Rust
developers. No V8, no JS engine in the host, and (decided 2026-10-13) **no
QuickJS either**: the JS spike showed an interpreted JS can't beat Bun, so
combd compiles JS instead.

**How: our own JS-to-Rust compiler (`jsc`).** JS → Rust → Wasm → our AOT
tier. The compiled app is an ordinary Rust cell, so it gets the sandbox,
yielding, let it crash, guard pages, and snapshots for free.
- Parse with `oxc`, an existing Rust JS parser.
- A small runtime in Rust: a dynamic `Value`, insertion-ordered objects (so
  `JSON.stringify` key order matches), and a JS-compatible regex engine
  (`regress`).
- Built by need: start with the subset `app.js` uses, and grow with real apps.
  Node is the byte-for-byte oracle (`langs/js/expected.txt`). Bun and Node are
  the speed bar.

**Scope: the JS language plus a web platform layer, not Node.js.** Workers
apps use web-standard APIs (`fetch`, `Request`, `Response`, `URL`, `Headers`,
`crypto.subtle`, `TextEncoder`), a much smaller surface than Node's. Node
compatibility, if ever, is a library of shims on top, as Cloudflare and Deno
did it.

**Status (2026-10-13): step 1 works.** jsc compiles `app.js`, matches Node
byte for byte, beats Node over HTTP on every route, and trails Bun by 9% to
32%. Under a heavy neighbor it keeps 35x to 56x Bun's throughput. Numbers in
`combd/RESULTS.md`. Next for speed: per-request memory regions instead of
refcounts, shapes, and cheaper AOT checks.

**What we support, in steps:**
1. The `app.js` subset, behind our cell interface (`handle(request)`).
2. Workers APIs: `fetch` handlers, `Request` / `Response` / `Headers` / `URL`,
   streams, WebCrypto, and the Durable Object class with `storage.sql`,
   alarms, and WebSockets. Hono, itty-router, and web-standard npm packages
   should work then.
3. Type-directed speed: TypeScript types and inferred shapes compile to plain
   Rust structs where possible.

## Our own JS engine

Bun did not write a JS engine (it runs on JavaScriptCore). But the old rule
that a fast engine "takes big teams a decade" assumed humans write the code.
With AI writing it, the bottleneck moves to checking it, and JS has excellent
checkers. So we treat this as an experiment with a scoreboard, like phase 0.

**Why ours could win where it counts:**
- **Compile JS straight to our engine's own bytecode,** not to Wasm. One
  interpreter, not two stacked.
- **Yielding, let it crash, `snapshot_after_init`, mid-call snapshots, and
  replayable crashes built in from day one.** V8 can't retrofit these.
- **A narrower target than V8:** no browser, no DOM, fewer legacy web quirks,
  and no `eval` / `new Function` (Cloudflare Workers ban them too).
- **Workers traffic is mostly short requests.** V8's peak speed comes from its
  optimizing JIT, which only kicks in once code runs hot. A strong interpreter
  (shapes, inline caches) plus warm snapshots can beat V8 on startup, memory
  per instance, tail latency, and short requests, even where V8 still wins
  long-running compute.

**Measured (2026-10-13): QuickJS can't get us there.** Native QuickJS is 3x to
9x behind Node per request, and 15x on compute. So our engine must be a
compiler, not an interpreter. combd already compiles at deploy, so the best
shot is **compiling the app's own JS/TypeScript ahead of time** to the same
safe-Rust target the AOT tier uses. It would use TypeScript types where they
exist (like Meta's Static Hermes), with shapes and inline caches for dynamic
code. The bar: the Rust version of the same routes already runs at 0.46 to
4.7 us on our AOT tier.

**The harness comes first, before the engine:**
- test262 runner (50,000+ conformance tests), tracked as a pass rate.
- Differential runner: every program on our engine, Node (V8), and Bun (JSC).
  Outputs must match.
- Performance suite: startup, short Hono-style requests, JSON, templating,
  memory per instance, p99 under load, plus long compute benchmarks.
- Fuzzer: random JS programs, run everywhere, outputs compared. Runs nonstop.
- Nightly scoreboard against Node (V8) and Bun (JSC).

**Then build, and let the AI loop grind against the harness:**
1. First: `jsc` compiles the `app.js` subset to Rust, matching Node byte for
   byte on every route.
2. Then grow by real apps: Hono, itty-router, real Workers code. Track the
   test262 pass rate as we go.
3. Type-directed speed: TypeScript types and inferred shapes become plain
   Rust structs where possible.
4. The bar at every step: the same routes on Node and Bun, in-process, over
   HTTP, and in the fairness race. Measured, never assumed.

**Security rules for any JIT:** tests prove an engine gives right answers.
They can't prove a speculative optimizing JIT is safe against a hostile
program, and that is where V8's worst security bugs come from. So:
- the safe-Rust interpreter is always the default,
- any JIT tier is opt-in, for trusted code, in its own locked-down process,
- the fuzzer runs against the JIT before and after every change.

## The runtime: Erlang ideas on Wasmtime

### A cell is a process

| Erlang | combd |
|---|---|
| process | cell (a Wasm component instance) |
| pid / registered name | cell name, like `chat/room-42` |
| mailbox | per-cell request queue (bounded) |
| one message at a time | one handler at a time per cell |
| no shared memory | Wasm gives every instance its own memory |
| reductions | Wasmtime fuel or epoch ticks |
| crash | Wasm trap |
| supervisor | the cell host |
| hibernate | drop the instance, keep SQLite |

### Event cells: many requests per instance (opt-in)

Most Worker requests spend their time waiting on I/O, and one instance per
request wastes memory. A Worker that exports `on_request(id, ptr, len)` and
`on_event(ticket, len)` is an **event cell**, like a Node process: one
instance holds up to `COMBD_EV_MAX` (32) requests at once. It still runs one
callback at a time; requests interleave only where the cell waits.
- Anything that waits returns a ticket at once (`timer_async`,
  `pg_open_async`, `pg_query_async`); `on_event` brings the data back.
- `respond(id, answer)` answers a request, now or later. Work may go on after
  it: that's waitUntil. A request is done when it has answered and has
  nothing open; then its database handles close.
- **The price of sharing:** a crash fails every unanswered request on that
  instance, not just one. Work after `respond` is best effort: if the
  instance crashes, it's lost and nothing retries it. Anything that must
  happen goes before the answer, or into a Durable Object.
  `COMBD_EV_MAX=1` brings back strict one-request let-it-crash.
- Limits: 30 s to answer (then 504), 60 s in all.
- Durable Objects stay one at a time, so a failure never leaves ordering in
  doubt. Batching comes next: an object that exports `on_batch` gets up to N
  queued requests at once (N is its choice: ask for 10 with 2 waiting, get
  2), for one transaction and one fsync, with an answer for each.

### Socket processes: one per WebSocket (2026-10-19)

A WebSocket is long-lived and stateful, so it gets a process of its own,
the way Erlang gives every connection one. A `[ws.*]` process with a
route (`/ws`) starts a new instance, a **session**, for each socket
that connects there. The client never names it, and it ends when the socket
closes. It gets the same events an object does (`WSOPEN`, `WSMSG`, `WSBIN`,
`WSCLOSE`) and runs the app's code for that one user: what they watch,
their rate limit, later their auth.

**Why it's cheap here.** An object claims ownership in the bucket because
two nodes could both try to run it. A session can't have that problem: its
id is the socket's (`<org>/<app>/<process>/~<socket>`), made fresh, and it
lives only on the loop that holds the connection. So it needs no bucket, no
ownership, and no forwarding of its own messages, and it starts at once. It
has no SQLite: what must last goes to an object.

**Reaching one.** Other processes `call` or `send` it by id, where its
`callers` allow. The socket id says which node and loop hold it (the bits
are already there), so the host sends straight there, with no lookup. A
message to a session that's gone is dropped (a call gets 410); it never
starts one. Only a socket can.

**Hibernation: memory follows what it keeps.** Most sockets sit idle, and a
live cell costs tens of KB. A session idle for `hibernate_ms` is asked for
its state (`HIBERNATE`, answered `200 <state>`), and its cell goes; the
host keeps only those bytes. The next event starts a fresh cell and hands
them back first (`WAKE`, read with `ws_msg`). A viewer that keeps a socket
id and two ints costs about 24 bytes plus the socket; one that answers
anything but 200 stays warm. That's the goal of a BEAM process (about
2.7 KB). Each process sets how it works:

| Setting | What it does | Default |
|---|---|---|
| `hibernate_ms` | idle time before the cell goes; `0`: after every event (a state machine: state in, event, state out) | 5000 |
| `hibernate` | `auto`: the host freezes the cell (what it changed against the image), no app code; `app`: `HIBERNATE`/`WAKE`; `off` | `auto` |
| `state_kb` | the most a hibernating session keeps | 4 |
| `memory_kb` | the ceiling its memory may grow to (any process; past it, the cell crashes) | the engine's |

**Push straight to the socket.** Waking a session just to pass bytes along
wastes a cell start per message. So `send` with `"ws": text` (no path)
writes to a session's socket without running it: the session does the
control (what to watch, the client's own messages), its sources do the data.
A watching viewer never runs. That's Phoenix's fastlane, in our shape. The
same `callers` rule decides who may.

**Subscriptions are the app's.** An object that pushes to sessions keeps
their ids, and sessions renew what they watch on a beat; the object forgets
ids that stop renewing, so a node that dies without closing its sessions
leaves nothing behind. combd adds no topics.

**What Cloudflare and celld do instead.** Both send an upgrade to a
stateless Worker, which picks an object (`stub.fetch`) that takes the
socket; a socket belongs to one object. Per-user logic means an object per
user (a full one, with its cost) or a Worker pinned for the socket's life
(no hibernation). celld pipes the bytes to the owner node; neither has
pub/sub. Phoenix does what we do (a process per socket and per channel),
and learned that sending every broadcast through every subscriber's
process is slow at large fan-out ("fastlane": encode once, write to the
sockets).

**Next, once it works:** one message per node, not per subscriber (an
object sending one change to 500 sessions on 3 nodes sends 3 wire frames;
each node fans out to its own), and a load test that holds N idle
connections and measures memory per connection.

### Lighter cells: toward a BEAM process (2026-10-19)

A real app's cell is 74 to 81 KB on Linux x86 (the arena's). Most of it is
copied, not used: each cell starts by copying the module's static data
(35 to 60 KB in our examples) into its own memory, and Wasm memory never
shrinks, so a cell keeps whatever its worst request needed. An Erlang
process starts at 2.7 KB because code and constants are shared and its
heap grows and shrinks. The plan:
1. **Pools shrink.** Warm worker cells idle past `COMBD_IDLE_MS` go (the
   newest stays). Built 2026-10-19.
2. **Caps.** `memory_kb` on a process: past it, a grow fails; one under
   the module's start is refused at deploy. Built 2026-10-19 (interpreter).
3. **A shared starting image.** Each cell maps the module's starting
   memory copy-on-write, so static data costs once per module, not once
   per cell, and a cell starts by mapping, not copying. Built 2026-10-19
   (`combd-mem`): a new cell is about 1 KB, down from 21 to 65.
4. **A fresh cell per request, opt-in** (`fresh = true` on http): nothing
   one request left can reach the next. Built 2026-10-19; measured at 4x
   to 25x the time of a warm cell (page faults, and caches rebuilt), so
   warm stays the default and idle trimming bounds the creep.
5. **One reserved region** for every cell's memory, past Linux's map limit.

3 to 5 need `mmap`, so they go in one small audited FFI crate. A live
cell's floor is a page or two of stack and heap plus the interpreter's
state, so about 8 to 12 KB; a hibernated session is under 1 KB of host
state. Measured before and after, every step.

### Settings: the manifest, environments, vars, and secrets

An app's settings live in one manifest shipped with its code: `combd.toml`,
`combd.yaml`, or `combd.json` (all three read the same; humans like TOML
or YAML, AI writes JSON fast). It describes the app's shape, the same in
every environment:
- `[vars]` and `[secrets]` declare every env var, typed. No default means
  required; `?` means optional. Secrets map to a secret's name and never
  have defaults. Processes read both as normal env vars.
- A process's type is its table (`[http.*]`, `[ws.*]`, `[durable.*]`,
  `[pool.*]`), and each type declares and types its settings; `module`
  names its code (or a built-in, `combd:postgres`). `"$NAME"`
  references must match types exactly. Any mismatch and nothing starts.

**Environments live in the control plane, not the file.** Teams make one
per pull request: `combd env create pr-123 --from staging --ttl 7d`. An env
inherits values from the one it came from and overrides what differs.
`combd var set` and `combd secret put` work only on declared names, and
check the type when the value is set. A deploy fails early if an env is
missing a required name. Each env has its own Durable Object namespace,
storage, and pools, so a preview can never touch production's objects;
deleting an env deletes its data. Secrets are encrypted at rest (a data key
per app, sealed by a KMS master key; AES-256-GCM with the app, env, and
name bound in), write-only in the API, and scrubbed from logs. Local dev is
an env named `dev`, backed by a gitignored file.

### Everything is a process

Workers, event cells, Durable Objects, pool managers, and pool members are
all processes, told apart by placement (anywhere, or one owner), state
(none, or its own SQLite), and concurrency (one event at a time, or many).
What they hold (a pool lease, a WebSocket, a database session, a timer) is
a **handle**: an owner, a release, a timeout, and cleanup when the owner
crashes. A per-node ingress pool owns the TCP sockets, parses HTTP, and
routes by domain and path to a process as an event. A WebSocket is a handle
the node keeps: the process gets events and can hibernate or crash while
the socket lives on. Users can write their own member kinds (a MySQL
connection, a rate-limited API client); a member implements `on_start`,
`on_call`, `on_release`, and `on_stop`, and the pool does the rest.

### Supervisors: let it crash, then tell someone

The control plane supervises everything (it already restarts what crashes)
and can kill anything at any time: an object, an instance, a pool member, by
id. Users may add their own supervisor: a Durable Object that gets a crash
event (what crashed, why, how many requests failed) for everything it
watches, saved and in order. It can post to Slack, count crashes, or ask the
control plane to stop or restart a group (one_for_all, with a cap on
restarts per minute so a crash loop doesn't flap). Needs outbound `fetch`
from cells first.

### Fair scheduling (no cell hogs a core)

- One worker thread per core (Tokio multi-thread runtime).
- Each cell runs on its own small stack (Wasmtime async fibers), so the host
  can **pause it mid-loop** and resume it later. Rust `async` alone can't do
  that. A Rust loop with no `.await` would block the thread forever.
- **Soft limit (the reduction count):** every ~1 ms of guest time, an epoch
  tick makes the guest yield back to the scheduler. Other cells get a turn.
  (`epoch_deadline_async_yield_and_update` in Wasmtime.)
- **Hard limit:** a per-request CPU budget (say 50 ms default, set per cell).
  Over budget = trap = crash. The request fails, the cell restarts.
- **Memory limit:** `ResourceLimiter` caps each instance's memory, tables, and
  instance count. Over the cap = trap.
- **SQL can hog the CPU too.** A host-side SQLite call can't be paused by Wasm
  fuel. Use SQLite's progress handler to count steps and abort long queries,
  plus `sqlite3_limit` and an authorizer (no ATTACH, no raw pragmas).

### Let it crash

- A trap kills only that instance. Host memory is never touched.
- An open SQLite transaction rolls back. The last committed state is safe.
- The supervisor makes a fresh instance on the next message. Wasmtime's pooling
  allocator makes that take microseconds.
- **Restart intensity, like Erlang:** if a cell crashes more than N times in T
  seconds, stop restarting it, back off, and report it. One bad cell can't burn
  the node.
- **Monitors (later):** a cell can ask to be told when another cell crashes.

### The host API (one WIT file)

```wit
package combd:cell@0.1.0;

interface storage {
  // sync, because a cell runs one handler at a time
  exec: func(sql: string, params: list<value>) -> result<rows, sql-error>;
  transaction: func(body: ...) -> result<_, sql-error>;
}
interface alarm   { set: func(at-ms: u64); clear: func(); }
interface cells   { call: func(name: string, msg: list<u8>) -> result<list<u8>, call-error>; }

world cell {
  import storage;
  import alarm;
  import cells;
  import wasi:http/outgoing-handler@0.3.0;   // goes through the egress broker
  export wasi:http/handler@0.3.0;
  export on-alarm: func();
}
```

A cell only gets the imports it was granted. No ambient access to anything.
WASI 0.3 (June 2026) added native async streams and futures, so HTTP
handlers and streaming work cleanly.

What a user writes, roughly:

```rust
#[cell]
struct ChatRoom;

impl Cell for ChatRoom {
    fn fetch(&mut self, req: Request, ctx: &Ctx) -> Result<Response> {
        ctx.sql("INSERT INTO msgs(body) VALUES (?)", [req.text()?])?;
        Ok(Response::ok("saved"))
    }
}
```

## Durability, built in steps

Each step is its own safe system. We only move up when the step below has
passed its spec and simulator.

| Step | Ack a write when... | Speed | What can be lost |
|---|---|---|---|
| **D1: single node** | local fsync done. No bucket, no backup (a fleet of one has the bucket: D2). | very fast (~1 ms) | everything on it, if the disk dies |
| **D2: fleet, bucket proof** | the bucket has it and ownership is re-checked | slow (~hundreds of ms, many writes share one upload) | nothing acknowledged |
| **D3: fleet, peer proof** | every peer of the object (`COMBD_REPLICAS`: 0 by default, which is D2; the arena runs 2) has it on disk; if one is down, the D2 proof instead | fast (~14 ms p50 on our Docker cluster, vs ~28 ms for D2) | nothing acknowledged, as long as a peer's disk survives |

All three are built. D1 is honest and simple, and good for many apps. D3 is
where celld's hardest code lives (node logs, sealing, takeover recovery). We
planned to earn it last; we built it right after D2, because the scaling
rules need it, and gave it the same spec, simulator, and kill tests first.

**Capturing writes (decided):** read the WAL's committed frames, Litestream
style. A custom VFS turned out not to be needed.

## Fuzzing: catch the bugs normal tests miss

The TinyGo bug (an `if` right after a stack op left the stack pointer one
slot high) was found by luck: one compiler happened to emit that pattern.
Fuzzers find those on purpose.

**Status, 2026-10-14:** item 1 runs (`combd-spike fuzz`, `aot-fuzz.sh`), along
with the official spec testsuite (`spectest.sh`), and both found real bugs
(see "What building taught us"). The AOT tier handles multi-value now too.
Item 4 (the host API) and the HTTP parser and wire are fuzzed too
(`fuzz-host`, and tests). Still to do: Wasmtime against the AOT tier
directly, and items 2, 3, and 5.

The list:

1. **Differential fuzzing of every engine.** `wasm-smith` makes random valid
   Wasm modules. Each one runs on our interpreter, our AOT tier, and
   Wasmtime. Results, traps, and final memory must match exactly. Any
   difference is a bug in one of them. Shrink the module to the smallest one
   that still disagrees, and keep it as a regression test.
2. **Translator fuzzing.** Mix register ops and stack ops in random orders,
   with random block shapes, branch depths, and `local.tee` chains, to stress
   the virtual stack, lazy `sp`, and fused branches.
3. **Pause and resume fuzzing.** Run the same module with random slice sizes
   (1, 7, 100, ...) and random snapshots mid-call. The answer must not change.
4. **Host API fuzzing.** Random arguments to every WASI and combd import:
   bad pointers, huge lengths, overlapping buffers. The host must never panic
   or read outside the cell.
5. **Security properties as fuzz targets:**
   - a new cell never sees an old cell's bytes,
   - memory limits always hold,
   - a trap never leaks into a neighbor.
6. **Races and crashes:** the deterministic simulator below, for the
   distributed parts.

Fuzzers run nonstop in CI on a spare machine. Every failure they find becomes
a permanent regression test.

## How we prove it's correct

1. **TLA+ (or Quint) spec first** for ownership, epochs, leases, and the output
   gate. Two invariants: one writer per epoch, no lost acknowledged write.
   Keep known-bad versions of the spec that must fail, to prove the checker
   works.
2. **Pure decision core** like celld's: events in, effects out.
3. **Deterministic simulator** in the repo from day one. Fake bucket that adds
   latency, CAS races, and lost replies. Clocks that drift. A crash at every
   await. Seeded, so any failure replays exactly. Wasm is deterministic enough
   to include real cells in the sim, which celld couldn't do with V8.
4. **Kill tests on real machines:** SIGKILL mid-write, freeze a node, cut it
   off from the bucket, from the other nodes, or both (all done, every
   object correct). Still to do: delete a node's disk (today it must come
   back as a new node), one-way splits on real machines, and a bucket that
   throttles with 429s.
5. **Fuzzing** for the HTTP parser edge, the SQL layer, and the peer protocol.

## The engine: our own Wasm interpreter (bold option)

Instead of Wasmtime, write our own interpreter in safe Rust. This fits the
Erlang idea better than a JIT does. BEAM itself started as an interpreter and
only added a JIT (BeamAsm) in 2021.

**Why it fits:**
- **True reductions.** Count instructions and pause a cell at any instruction.
  No epoch ticks, no fibers.
- **A paused cell is plain data:** value stack, call frames, program counter,
  and linear memory. No 2 MB fiber stack per cell, so many more paused cells
  fit in RAM.
- **Powers Wasmtime can't give:** snapshot a cell mid-request, move a running
  cell to another node, and replay it exactly in the simulator. Native machine
  code state can't be saved like that.
- **Smaller attack surface.** No JIT means no codegen bugs (the 2023 Cranelift
  sandbox escape is a whole class that goes away) and no writable+executable
  memory. `#![forbid(unsafe_code)]` in the whole engine.
- **Light and instant.** Tiny binary, no compile step on deploy.
- **Strong test oracles.** The official Wasm spec test suite, plus
  differential fuzzing: random modules from `wasm-smith`, run on ours and on
  Wasmtime, results must match.

**The costs:**
- Pure compute runs roughly 3 to 10x slower than Wasmtime. Most cell time is in
  SQLite and the network, which run native in the host. Heavy work (crypto,
  compression) becomes host functions.
- The core interpreter is the small part. The component model, WIT, and WASI
  0.3 async are the big part. For Rust first, skip them: plain core Wasm
  modules plus our own small import API. Add components later.
- Decoding and validating Wasm is the front door, and a bug there is a
  security bug. Use the Bytecode Alliance `wasmparser` crate for that (a
  heavily fuzzed library, not a runtime). Everything after it is ours.

**Design sketch:**
- Translate each validated function once into our own compact internal
  bytecode (register-based, with fused common ops). Don't interpret raw Wasm.
- Every loop back-edge and call costs reductions. At zero, save state and
  return `Yield` to the scheduler.
- Explicit bounds checks on every memory access. Memory grows only through
  our limiter.
- Trap = return an error value. The host never panics because of guest code.

**Prior art:** wasmi (Rust, fuel and resumable calls), wasm3 (fastest C
interpreter, mostly in maintenance), Stitch (fast Rust interpreter), Pulley
(Wasmtime's own interpreter mode), Wizard (research engine, in-place
interpreter).

**Keeping the JIT door open.** Interpreter first, JIT later is the BEAM, V8,
JVM, and CPython path. Rules from day one so a JIT can slot in:
1. One internal bytecode. The interpreter runs it, a future JIT compiles it.
2. Pauses only at fixed safe points (loop back-edges, calls). Any tier must
   write its state out in interpreter format at those points. This keeps
   snapshot, migration, and exact replay working with a JIT.
3. One reduction counter, same place, same meaning in every tier.
4. One memory layout and host-call ABI, so interpreted and compiled functions
   call each other freely.
5. Per-function hot counters from the start, to pick what to compile.

The interpreter stays the JIT's test oracle forever (differential fuzzing).

JIT costs: it brings back `unsafe`, writable+executable memory, and the codegen
bug class. So it is opt-in per deployment, off for untrusted tenants, and the
compiler runs in its own locked process. Use Cranelift as a codegen library
rather than writing our own backends.

Speed ladder, stop when good enough: (1) faster interpreter (register
bytecode, fused ops), (2) copy-and-patch baseline JIT like CPython's,
(3) Cranelift optimizing tier for hot cells only.

**Engine interface.** Worth having from day one, because the spike already
has two engines (ours and Wasmtime), and tiers come later.

```rust
trait Engine {
    fn load(&self, wasm: &[u8]) -> Result<Program>;   // validate + translate, once per deploy
    fn spawn(&self, p: &Program, limits: Limits) -> Result<CellVm>;
}

trait CellVm {
    fn run(&mut self, reductions: u32) -> Outcome;   // run until something happens
    fn resume(&mut self, host_result: HostValue);
    fn snapshot(&self) -> Option<Snapshot>;          // None if the engine can't
}

enum Outcome { Done(Value), Yield, HostCall(HostCall), Trap(Trap) }
```

- The engine never does I/O. It returns `HostCall` and waits for `resume`.
  Same events-in, effects-out idea as the decision core, so engines stay
  deterministic and simulator-friendly.
- `snapshot` is optional so Wasmtime can still plug in.
- Rule: nothing engine-specific ever reaches disk or the wire. (celld stores
  KV values in V8's serialization format, which ties its data to V8 forever.)

**Expected scoreboard vs celld (guesses until measured):**

| Measure | Guess | Why |
|---|---|---|
| Memory per cell | big win | V8 isolates cost MBs; ours is a struct + linear memory |
| Cells per GB | big win | follows from memory |
| Cold start | win | no isolate setup, no compile |
| Fairness, p99 under load | win | celld cells share isolate turn lanes, no default CPU limit |
| Binary size | win | celld v0.6.2 ships ~22 MB gzipped, mostly V8 |
| Raw compute | loss | V8 JIT vs our interpreter; Rust's leanness closes some gap |
| Durable writes | tie | disk and network bound (~25 ms fleet, ~600 ms bucket in celld's lab) |
| Warm request latency | tie or small win | celld p50 ~1.1 ms, mostly HTTP + SQLite |

The spike measures every row against a real celld node on the same machine.

**Decision (after the phase 0 race):** our own interpreter is the default
engine. Wasmtime stays behind the engine interface as a fast-compute option.
See [combd/RESULTS.md](combd/RESULTS.md). If we ever need raw speed, add a JIT tier for
hot cells later, the way BEAM did.

## AOT tier: compile once per CPU, cache it, run it everywhere

Our interpreter is 6x to 15x behind Wasmtime on compute, and about 20x behind
on JS. The interpreter alone won't close that, so cells that need speed get a
machine-code tier, compiled ahead of time instead of while requests run.

**How it works:**
1. At `combd deploy`, the tool (or a build node) compiles each module to
   machine code for each CPU target the fleet uses: x86-64 at a couple of
   feature levels, and ARM64.
2. The artifacts go into the bucket next to the deploy, keyed by
   `hash(wasm) + target + CPU features + compiler version`.
3. A node picks the artifact that matches its CPU. If there isn't one, the cell
   starts on the interpreter at once (no compile needed), and the node compiles
   in the background, then switches. That's V8's tier-up idea, but done at
   deploy time, so there's no warm-up stutter and no compiler in the serving
   process.
4. The auto controller decides per cell: CPU-heavy cells and JS cells run the
   AOT tier; idle-heavy cells stay on the interpreter (no compile, smallest
   memory).

**Security rules (it's executable code):**
- Compile in a separate locked-down process: no network, seccomp.
- Sign every artifact. A node verifies the signature before mapping it as
  executable, and memory is never writable and executable at once.
- Only artifacts from our own compiler are ever loaded, never from tenants.
  (Wasmtime warns that loading precompiled code is unsafe for untrusted
  input.)

**Keeping our superpowers:**
- Preemption: generated code counts reductions at loop heads and calls, the
  same safe points as the interpreter.
- Pausing mid-function needs one of two things:
  - (a) a native stack per running cell, like Wasmtime's async fibers. Simple
    and proven, but each paused cell costs a stack.
  - (b) at a safe point, compiled code writes its live values into the
    interpreter's frame format, and the cell continues as plain data. This
    keeps mid-call snapshots and live migration, but needs stack maps.

  Start with (a), add (b) later.
- `snapshot_after_init` keeps working either way. It's taken when no frames are
  on the stack.

**No tier-up (decided 2026-10-20).** A module runs compiled or
interpreted, chosen in its manifest, never both and never switching while
it runs: a cell that ran compiled under load and fell back to the
interpreter (or the other way) would be a different program to the
operator. A compiled module's deploy waits for its builds; see "Compile on
deploy" below.

**Compile runtimes once, apps at deploy.** The `jsc` runtime (values, JSON,
regex, Workers APIs) is the same for every JS app, so it is compiled once per
version per CPU and shared. Only the app's own code compiles at deploy,
whatever language it was written in.

**Built (2026-10-13): Wasm to safe Rust.** Our own compiler (`aot-gen`)
turns a Wasm module into plain safe Rust, and rustc + LLVM produce the machine
code for any CPU. No Wasmtime. rustc guarantees the generated code can't
escape its sandbox, so a generator bug can't become a security bug. It beat
Wasmtime on fib, sieve, and every JS API route, and cold starts a JS cell from
a snapshot in 53 us. See [combd/RESULTS.md](combd/RESULTS.md).

**Racing Bun (2026-10-13):** a sandboxed, preemptible Rust cell on this
tier ties or beats Bun on two of three API routes and beats Node on all three.
Native QuickJS loses to Node and Bun, so JS throughput needs a JS compiler,
not a faster QuickJS (see "Our own JS engine"). Details in
[combd/RESULTS.md](combd/RESULTS.md).

Done: 1-byte traps (results in registers), memory as its own argument, a stack
budget in a register, fuel in a register, one bounds check per access, lazy
zero-skipping snapshot copies.

Done (2026-10-13): **guard pages** behind `aot-guard` (`guard.rs` +
`trap.c`, the only `unsafe` code). JSON route 3.54 us in-process, and 1.32x to
1.38x Bun's throughput over HTTP.

Next for this tier, biggest first:
1. **A JS-to-Rust pipeline** for the simple routes (JS → Rust → Wasm → this
   tier). See "Our own JS engine".
2. **Pausing mid-call:** a stack per cell first, deopt to the interpreter
   later.
3. **SDK: an opt-in per-request arena allocator** for Rust cells (bump
   allocation, reset per request). It could beat native code that uses
   malloc.
4. **Wasm SIMD** in the generator.
5. Maybe a Zig or C backend if rustc compile time hurts. The safe Rust
   backend stays the reference.

## Compile on deploy: builders, the admin panel, and CPU targets (2026-10-20)

The AOT tier is 15 to 39x the interpreter, but today only modules built
into the combd binary run compiled, so every deployed app (million, the
arena) runs interpreted. The platform should work like Cloudflare's:
upload the manifest and the Wasm, and it comes back running fast.

**Each module picks its engine** (`[modules.<name>] engine = "compiled"`,
the default, or `"interpreted"`), and runs that way only.

**A deploy goes live when it's built.** Uploading still goes through the
admin API, and the bucket holds it, but nodes don't take it yet:
1. The cluster lists the builds it needs: each compiled module, for each
   CPU target its nodes have.
2. Builders take those jobs, compile, sign, and upload the artifacts.
3. When every build is there, the deploy is ready; nodes fetch the
   artifacts for their own target and move to it as deploys move today
   (an object at its next idle moment, so nothing in play is cut off).
4. A build that fails fails the deploy: the version that's running keeps
   running, and the panel says why. There is no interpreted fallback.

**Builders are their own machines.** Compiling Rust takes cores and
minutes; a 1 vCPU node can't spare either. A builder is `combd builder
<cluster admin URL>` with a build token: it asks for jobs, runs `aot-gen`
(Wasm to safe Rust) and rustc, and uploads. The first one is a machine we
own (the Windows box, under WSL); later the platform can start them on
demand. Any number can run; a job is leased to one at a time.

**Targets come from the cluster.** Each node reports what it is: x86-64 at
a feature level (v2, v3, v4: AVX2 and so on) or ARM64, and builds are per
target, so a mixed cluster (x64 and ARM, older and newer x64) gets a build
for each kind it has. Tuning for one CPU model (`znver4`, `icelake`) can be
an option per cluster later; for this code it's usually a few percent.

**Loading one: the one new `unsafe`.** An artifact is the generated Rust
built as a library, loaded into the running node (`dlopen`). Rust has no
stable ABI, so it must be built by the same rustc and the same combd-aot
sources as the node's own binary: the node publishes that pin (rustc
version, combd-aot hash, target), the builder uses that toolchain, the
library carries the pin, and the node refuses one that doesn't match.
The code inside is safe Rust (`forbid(unsafe_code)`), so the sandbox comes
from rustc on the builder, which is why nodes trust only signed artifacts:
each builder has a key the cluster lists, and a node checks the signature
before loading. The loader is a small crate of its own, like combd-mem.

**The admin API and panel.** On the admin port, for operators, not apps:
- `/v1/nodes`: each node, its version, target, region, and stats;
- `/v1/procs`: per process, CPU time (counted by the loop around every
  slice), cells, sessions awake and asleep, mailbox refusals, batches;
- `/v1/deploys`: each deploy, its builds per target (wanted, building,
  done, failed) and which nodes have moved to it;
- `/v1/builders`: who's building what.
And a page at `/` that shows them: what I've been doing by hand with SSH
and perf, without either.

**Later: GPUs.** Wasm can't touch a GPU itself, so it would be host calls
(as wasi-nn does), and placement: a node says what it has, a process says
what it needs, and it runs only where that is.

**Build order:**
1. Per-process CPU accounting, and `/v1/nodes` and `/v1/procs`, and the
   panel. (Needed to see what the rest does.)
2. `[modules]` and `engine`, with compiled modules that are already in the
   binary (the tests' guest): the plumbing, and deploys that wait.
3. The artifact: generated Rust as a library, the pin, the loader.
4. `combd builder`, build jobs, signing, artifacts in the bucket, and
   `/v1/deploys` and `/v1/builders`.
5. Node targets (x86-64 levels, ARM64), and a build per target.
6. Million and the arena compiled, and the click test again.

**Queued after it:**
- **The click test against celld and workerd** (and Cloudflare, for cost
  and latency): a Workers version of million, `ws-click` against each on
  the same droplet size, sessions per GB and changes per second side by
  side. After AOT, so combd isn't measured on its interpreter against
  their JITs.
- **Million: hot chunks split.** On the real site most people land at box
  1, so chunk 0 is hot while the rest idle. A supervisor holds the chunk
  map; a chunk that runs big batches or refuses work asks to split, and
  its halves (new ids, spread in the region) take its bits; viewers get
  the map with their next renewal. Pays only where the halves can run on
  different cores or nodes, and it doesn't cut pushes (a viewer of both
  halves gets every change); it spreads them. Test it with most viewers
  at the top, not spread evenly.
- **A billion checkboxes** (2026-10-22): million times a thousand, on the
  same three $6 nodes. The bits are only 125 MB (64,000 chunks at million's
  size), so it works only if almost every chunk sleeps, and it has to hold
  against someone who writes to every chunk as fast as we allow. That
  needs four things, each good for every app; measure first (waking cost
  when every write lands on a cold chunk, bucket writes per click), then
  build them, then the billion:
  1. **Memory.** Every write wakes its chunk: 64,000 awake at ~50 KB is
     ~3 GB, more than the fleet has. The whole-machine memory check helps
     (under pressure, idle chunks sleep again within a second), but how
     fast can a node wake chunks when every write hits a sleeping one?
     Not measured yet.
  2. **Writes per client.** Million caps a socket at 20 changes a second,
     but an attacker opens thousands of sockets. combd needs per-IP limits
     at the edge, since it does what Cloudflare would do in front.
  3. **The bucket bill.** Each awake chunk uploads its changes to R2 in
     batches, and R2 charges per write: a script touching every chunk is
     millions of bucket writes an hour. combd needs a floor on how often
     one object uploads, and a fleet-wide budget.
  4. **Hot chunks.** Everyone piles onto the first screen: the splitting
     above.

## Cheaper sends: kernel TLS, then io_uring (2026-10-21)

The one-node ramp (million, every page clicking) put the ceiling at
~10,000 active users on a 1 vCPU node: past it the CPU is gone, and most
of it isn't ours. At the peak: kernel 43%, combd's host code 24%, libc
24% (allocating, copying), the compiled apps 8%. The kernel's share is a
small TLS record and a write per socket per frame: TCP's send path, the
virtio NIC kicked per packet (`iowrite16`, ~6%), and each system call's
entry and exit with AMD's SRSO mitigation (`srso_safe_ret`). Encryption
itself was ~0.5% (rustls on AES-NI). So it's the count of sends and the
work around each, more than the crypto.

**First, measure where the kernel's 43% goes** (a load droplet set, perf
with call graphs on a node at 10,000 and 20,000 active users): system
call entry/exit, `tcp_sendmsg` and transmit, the NIC kicks, receiving
the ACKs (softirq), epoll. That decides the order below; it's a day, not
a guess.

**1. Kernel TLS (kTLS).** After the handshake, rustls hands over the
session keys (`UnbufferedServerConnection::dangerous_into_kernel_connection`,
in the version we use) and the kernel encrypts and decrypts on the
socket (`TCP_ULP` "tls", `SOL_TLS`). What it buys:
- **Memory:** a connection drops its rustls state once the keys are in
  the kernel: most of the ~9 KB an idle TLS connection costs today, for
  every app (105,000 idle users on a node was mostly that).
- **CPU:** a frame is written once, plain, to the socket: no copy into
  an outgoing buffer, no record framing in combd. The kernel's crypto
  is the same AES-GCM.
- What it doesn't: the system call per socket per frame stays.
- The work: a small crate for the socket options (`unsafe`, like
  combd-mem and combd-load); the kernel connection rustls returns for
  what comes after the handshake (key updates; session tickets are off);
  TLS 1.3 and 1.2 with AES-GCM (ChaCha20 where the kernel has it); a
  node without the `tls` module, or a cipher it can't do, keeps
  rustls as now (a node, not an app, so this isn't a tier-up).
- Risk: an alert or record the kernel hands back as a control message
  must be read right, or a connection hangs; the Autobahn and testssl
  runs cover it.

**2. io_uring for the sends.** The loop keeps mio for readiness, and
only the flush (every socket with frames waiting, `flush_unsent`) goes
through one io_uring submission: one system call for all the sockets a
turn writes, not one each, and the NIC driver sees them together (one
kick for many packets). With kTLS the frames are plain bytes, so a send
is a single submission entry. Linux 5.6+; the ring and its buffers in
the same kind of small `unsafe` crate. Without io_uring (another OS, or
it's off), the flush writes as now.

**Measure after each:** the same ramp (10,000 to 40,000 active users on
one node), and the idle hold (105,000 before: how many now).

**Measured (2026-10-21), and the order changed.** The whole system on one
1 vCPU node, 10,000 active users (20,000 alike): kernel 75% of all CPU;
`sendto` 45% (TCP transmit 27%, the device queue 13%), receiving 24%
(network interrupts and softirq, mostly the ACKs for those packets), the
NIC kicks 4%, system call entry with SRSO 3%, copying data in 0.3%. So
the ceiling is packets a second on a small VM, not the system calls and
not the crypto. kTLS saves almost no CPU, but it's still the memory win
(TLS is ~8 KB of an idle connection's ~10), so it goes first, measured
by the idle hold. io_uring would save maybe 5 to 10%: later, if at all.
More active users per node means fewer packets per user (an app's
choice, as million's beat) or bigger machines.

**io_uring, built and measured (2026-10-21): no gain.** `COMBD_URING=1`
(Docker needs `--security-opt seccomp=unconfined`). At 10,000 active
users, kTLS on, two rounds each, the ring carried 98% of the frames and
the node's CPU didn't move: 66% and 65% without, 67% and 63% with, the
same latency. The cost is TCP itself, per packet, not the system calls.
It stays in, off by default; the arena's nodes don't run it (not worth
dropping Docker's seccomp for).

**Both removed (2026-10-22).** kTLS turned out to move memory into the
kernel rather than save it (`combd/RESULTS.md`), and io_uring saved no CPU:
Linux-only unsafe code for nothing, so out. Git has both (`combd-ktls`,
`combd-ring`) if NIC offload or bigger sends make them worth measuring again.

**A hold under load, measured (2026-11-11): no gain.** A busy loop that
waits 1 or 5 ms so more arrives for one turn: plain requests fell hard, and
WebSocket frames to a write didn't move (1.04), since a page rarely gets
two pushes in one hold. Out. Its runs found an object checkpointing in a
loop after its WAL got big, fixed (`combd/RESULTS.md`, "A hold under load").

## The edge: TLS in combd, or edge nodes in front (2026-10-20)

combd gets an idle connection down to 2.24 KB, but in front of it on each
node sits Caddy: it ends TLS and proxies every socket to combd on
localhost. So a client is three sockets on the node (client to Caddy,
Caddy to combd, and combd's end), plus Caddy's own state for it (TLS,
buffers, two goroutines), by estimate tens of KB. On a 1 GB node that's
the limit, not combd. Two modes, one code path:

**Single (small fleets, like the arena's three droplets).** combd ends TLS
itself (rustls, already used on the wire), on 443, and connections go
straight into its loops: one socket per client, no hop. Certificates come
from files (what `tls.sh` already ships) and reload when they change; port
80 redirects. A restart hands the port over (`SO_REUSEPORT`: the new
process listens before the old one stops), so new connections never fail;
open sockets reconnect, as they do now. Idle connections give back their
TLS buffers, as they do their WebSocket buffers.

**Edge (big fleets).** Machines of their own run `combd edge`: the same
binary, holding only client sockets and TLS, no cells, near users. They
carry every client over a few multiplexed connections on the wire we
already have, to compute nodes that run combd as usual. A client is one
socket at the edge; compute restarts without one client's TCP connection
dropping; and later the edge can hold hibernated sessions' state, so even
those survive a compute restart. This is fleet mode's rule made general:
a socket stays on the node that took it, and its events go to the owner.

**Order:** measure first (Caddy, HAProxy, and combd with no proxy on a
1 GB box: "Results", "What a node holds"), then single mode, so the arena
drops Caddy (built 2026-10-20: ~14 KB a connection over TLS, 7.5x less than
behind Caddy; limits and timeouts at the edge; Autobahn and testssl.sh
clean; then rustls's unbuffered API, ~10 KB a connection; next, the socket
kept open across a restart, and HTTP/2 and HTTP/3 behind settings); edge mode after v0.1, when a fleet needs it. HAProxy (C,
buffers only while there's data, TLS buffers freed when idle) is the
stopgap if it gets close to the floor.

## Scaling the fleet: rules that keep it quiet

The fleet must not hit the walls Erlang distribution hits:

| Erlang's wall | Why | combd's rule |
|---|---|---|
| The full mesh forms by itself | connecting to one node connects to all, transitively | Connect only to the node you forward to. Close idle links. |
| Heartbeats grow as N² | every link ticks | Nothing chats on the wire. Liveness is a bucket lease now, SWIM gossip at scale (constant work per node). |
| `global` names need cluster-wide locks | one registry for everything | No registry. Each object's owner is one record, claimed by CAS on that key alone. |
| Head-of-line blocking | one TCP link carries everything | Small frames. Bulk data (D3 replication) is chunked or gets its own stream, or QUIC. |
| All-or-nothing trust | any node can run code anywhere | mTLS with node identities, and a fixed set of message types. |

What changes as the fleet grows:
- **About 100 nodes:** lease timing becomes a cost. A node writes its lease
  every third of `COMBD_LEASE_MS`; 1 s leases at 100 nodes would be 500 S3
  PUTs a second.
- **1,000 to 10,000 nodes:**
  - **Liveness moves to SWIM gossip.** The bucket is touched only when
    ownership changes.
  - **Placement uses rendezvous hashing** over live members, and the edge
    routes straight to an object's home, so forwarding is rare.
  - **Membership is dynamic**, by gossip, bootstrapped from a bucket record.
  - **Writes take the D3 path:** peers confirm, the bucket gets batches.
    A bucket proof per write doesn't scale in cost or in S3's per-prefix
    limits.
  - **The fleet splits into cells** of a few hundred nodes, each with its own
    bucket prefix, to bound blast radius.
- **Worldwide:**
  - **Regional cells with regional buckets.** A node in Sydney can't pay
    a round trip to a bucket in Virginia on every write.
  - **Objects live near their traffic,** like Cloudflare's location hints,
    and can move.
  - **One cross-region hop at most.**
  - **Timeouts are measured per peer**, in TCP's way (smoothed round trip
    plus 4x its variation), never fixed. Safety never depends on a timeout;
    only availability does.

## Security review, in rounds (2026-10-24)

Reviewers (Fable 5.1, one per surface, each in its own worktree, proving
what it finds with a failing test) attack; we fix what's confirmed; the
next round attacks the fixes. The surfaces: the compile-to-native path
against ten years of Wasm runtime exploits (V8, SpiderMonkey, JSC,
Wasmtime/Cranelift, Wasmer, WAMR), the compiler and builder, the
interpreter and host calls with SQLite, the public edge and admin, and
the fleet wire and bucket.

**What holds, and why.** A module can't run machine code of its own: Wasm
has no instruction that executes data, linear memory is mapped
read/write and never executable, every load and store is a checked slice
(no `addr + offset` overflow: the Cranelift 2023 class can't happen),
`call_indirect` goes through a dispatcher per signature, and the
generated Rust is `forbid(unsafe_code)`, so a compiler bug gives a wrong
answer or a failed build, not memory unsafety. A module has no file,
process, or network calls; SQLite denies `ATTACH`, `PRAGMA`, `VACUUM
INTO`, `load_extension`, and the host's tables. Builds are signed
(ed25519 over the build's hash, module, pin and CPU) and verified before
a node loads them. HTTP: no smuggling (Transfer-Encoding refused), no
response splitting, admin tokens hashed and compared in constant time,
the panel all `textContent`.

**Round 1, fixed** (32a418d, 7f77a2b): a module's function names went
raw into a `//` comment in the generated Rust, so a line break injected
code the builder compiled (`compile_error!(include_str!(..))` would put a
builder's key file in the deploy's error: with that key, signed native
code on every node); tables weren't capped in the compiled tier (16 GB
per cell from one line of WAT); a panic in a compiled cell wasn't
contained, and a crafted module could panic or overflow the builder; an
event cell's callback could queue gigabytes, and never got a fresh
host-time budget; a peer's catalog push was applied unchecked (one
compromised node could rewrite every node's catalog and knock it out of
step: a push is now only news, the bucket is the truth); vars and
secrets didn't check org and app names.

**Round 2, fixed:** objects filled a node's disk (a client naming a new
object per request: memory stayed bounded by eviction, files didn't, ~25
KB each; a $6 node full in 10 to 30 minutes): a node takes no new objects
with less free than a tenth of its disk or 2 GB, and in a fleet an
object's file goes when the object does (the bucket has it). Spread
objects off their home answered 503 through every other node, and two
nodes' move hints could bounce a request between them: a forward's hops
now ride in its frame id's top byte (no wire change; an older node's 0
reads as one hop), three at most, moves included. `_combd/claim` took any
peer's word: now only for an object the node said yes to taking (that
stops a stray claim, not a compromised node, which can offer and claim 16
a window, or just forward a request for any name: see below). An event
cell's instance holds at most 10,000 things in flight (its timers could
each ask for 10,000 more). The admin `remove` checks names too (an app
`blog#vars` was blog's vars).

**Round 3** (attacking round 2's fixes) found the disk floor covered only
a single node (a fleet makes files restoring): a new object, nothing to
restore, is refused there too. The hop byte, deleting files on drop (no
race with a restore or a checkpoint; nothing acknowledged lost), the
tickets cap, and the admin name checks held.

**Still open (for later rounds):** no bucket-write budget yet (each object
made is bucket writes, and storage forever: an app that lets anyone name
objects pays for that).

**Decided (JT, 2026-10-24): combd runs your own apps; a service is a
fork.** No built-in policy between tenants: which org may claim which
domain (any org with a deploy token can claim any domain not taken), and
quotas per tenant (objects, bytes, awake cells), are a service's rules,
written into the hooks in `combd/src/policy.rs` (`catalog_write`: every
deploy, vars, secret, removal; `new_object`: every object about to start
on a node), which allow everything as shipped. combd keeps only what
keeps a node up: two apps can't hold one domain, the disk floor, the
memory guard. Placement went the same way: `policy::home` gets each
object's built-in home (nearest, spread, pin) and its traffic, and has
the last word; the hand-off, the target's "no", and the two-window guard
stay combd's.

**Decisions it left (JT's):**
- **One compromised node is the whole fleet** today: every node holds the
  bucket's credentials, and mTLS proves "a fleet member", not which one
  (a node's id is what its heartbeat says). It can also make any node
  claim any object, by forwarding it a request: that's how requests
  reach owners. Binding a connection to its
  certificate's node pays only with per-node bucket credentials.
- **The unit's backstop: done (2026-10-24, on all three nodes).**
  `MemoryDenyWriteExecute=yes` (no memory both writable and executable:
  combd has no JIT, its builds load from files), `SystemCallFilter=
  @system-service ~@privileged` (others fail with EPERM; denying execve
  there stopped systemd starting combd at all), and `NoExecPaths=` every
  place it can write (`/`, `/tmp`, `/var/tmp`, `/dev/shm`, its data: each
  is a mount of its own that `/` doesn't cover, found by running a
  program from each), `ExecPaths=` its binary, libraries, and builds.
  Checked on each node: nothing runs from /usr/bin or anywhere it writes
  but builds; builds map and load. `systemd-analyze security`: 3.3 -> 1.8.
  And a build on disk loads only if its signature, kept beside it, still
  checks against a trusted builder's key (it was checked once, fetching:
  anything that could write the folder could plant one for the next
  restart). Left, as the kernel sees it: builds is writable and
  runnable, so code already loose in combd could drop a program there and
  start it (the kernel checks no signatures).
- **Maybe: a syscall filter combd installs itself once it has started**
  (seccomp, e.g. `seccompiler`, in a small crate of its own: the main one
  forbids `unsafe`), refusing `execve` outright, which the unit can't do
  (systemd needs it to start combd). Closes the last way to run another
  program; little to gain while that already takes code loose in combd.
- **Builders isolated:** a builder runs rustc over Rust made from a
  stranger's module; it should hold no bucket credentials it doesn't
  need, and its key in a file rustc can't name.

## Placement: where an object lives (2026-10-24)

Today the first node to get a request for an idle object claims it, and
keeps it until it dies or goes idle. Nothing moves an object back. The
soak showed the cost: after n0 rebooted, its 63 objects went to Frankfurt
and Singapore and stayed there, and every message from n0's 1,000
connections crossed an ocean twice for the next 8 hours.

**The author picks a placement per process class** (the manifest):

| Placement | Home is | Its home is down | Its home is back |
|---|---|---|---|
| `nearest` (default) | the node most of its requests come in through | it stays where it is | |
| `spread` | its rendezvous hash over the live nodes: even by count, nothing shared between nodes | the next node by hash | it moves back |
| `pin = "fra1,ams3"` or `pin = "eu"` (areas: `COMBD_AREAS=eu=fra1+ams3`) | a live node in those regions (its hash pick) | `fallback = "nearest"`: it runs elsewhere; `"none"`: refused (503) until one is up, and never runs elsewhere | it moves back |

**One loop for all three.** Every window (30 minutes to start), each owner
works out each object's home. Not this node: it asks the home to take it.
`nearest` asks only when one node sent most of the requests (about 2/3,
with a minimum count) two windows running, so an object doesn't bounce.

**The target may say no,** from what it knows of itself, so no load goes
over the wire: below its free-memory floor (30% to start, so a move never
trips the overload guard), under pressure, sessions waiting their turn, or
N moves already taken this window. The cap matters after a failure: n0
back from its reboot would have had 63 objects ask at once. Refused, the
object stays and asks again next window.

**The hand-off.** `Release` already does most of it (flush, mark the epoch
sealed, drop), but only for an idle object. New: hold new requests, let
the running ones finish, flush, drop, tell the target to claim at once,
and send the held requests there. No new safety proof: the ownership spec
lets anyone claim at any time, so a hand-off is a polite claim. The
simulator gets a step that moves objects, and its checks must still hold
(nothing lost, nothing answered twice). A move costs one cold restore,
for that object's users once; "cheap cold wakes" makes it cheaper.

**There already** (found 2026-10-24): every node knows where every node
is (`COMBD_REGIONS`: `0=nyc3/a,...`, region/zone), and `placement =
"spread"` (with `scope`: zone, region, or fleet) starts a new object on
its rendezvous pick (`Core::place`). So `spread`'s start and `pin`'s
regions need nothing new; what's missing is moving a live object.

**Built (2026-10-24): the hand-off, in the core and the simulator.**
`Event::Move { obj, to }`: new requests wait, what's in hand settles and
uploads, then the object drops and the record is sealed (with no peers
too: sealed is what lets `to` claim at once), and what waited is
answered `Moved(to)`, which the node forwards there even past the usual
hop. A move that hasn't settled in a lease is given up (the waiting
requests run here). A request that came over the wire is `Forwarded`: it
reads the record, never a routing hint, which after a move points
straight back. The simulator moves objects at random under every fault
(`moves`), and every check holds (`moves_keep_every_invariant`; ~650
moves per 300 seeds; a move costs a request or two a failure under that
load). Next: what moves (per object, requests counted by the node they
came in through; the policy, `nearest`/`spread`/`pin`), the target's
"yes" (a `_combd/` request, as "who has node N?" is: no wire change),
and what the executor does with an object's sessions and sockets.

**Needs:** areas as named sets of regions in the fleet config, and, for
`nearest` to mean near the users, people landing on their nearest node:
the arena's game does (it measures); million's name is round robin until
the load balancer is on, or the client picks from `/_combd/nodes`.

**Not yet:** a full node pushing objects out (the overload guard refuses
new connections instead; add it if that isn't enough), and a `spread`
that weighs by memory, not count (it needs load in the heartbeat).

## The finish lines (set 2026-10-15)

The plan grew fast: a process model, supervisors, user pools, environments
per pull request, KMS secrets, an ingress router. Each is a good idea, and
together they're a platform nobody can use yet. So: **no new concepts until
v0.1 runs.** Two finish lines.

**v0.1: one real app, deployed to a fleet.**
1. One app and its manifest: routes by domain and path, a Worker process,
   a Durable Object, and a Postgres pool.
2. `combd deploy` to a 3-node fleet on one bucket.
3. Durable Objects with their own storage, WebSockets, and the pool capped
   across the whole fleet (one manager, members near their callers). (Done
   2026-10-15.)
4. `callers` and `owners` enforced; `call` and `send` between processes.
5. Secrets set with the CLI, encrypted in the bucket. (Done 2026-10-15.)

Waits until after v0.1: supervisors, user-written pool kinds, `enqueue`,
per-PR environments, `fetch` beyond what the JS line needs.

**Languages: any that compiles to Wasm. JS is paused.** (Decided
2026-10-15.) With agents writing most code, the language matters less than
strict config, clear errors, and a small API, and backend JS may have seen
its best days. So apps are Wasm, run by our interpreter or compiled to Rust
by the AOT tier, and the docs cover the popular languages. `jsc/` stays in
the repo, unmaintained; the docs say "JS support coming soon". If JS comes
back, the target is Workers at launch (2017-2018): the `fetch` handler,
`Request`/`Response`/`Headers`, `fetch()`, `URL`, text encoding, base64,
`crypto.subtle` basics, timers, `waitUntil`; not Node.

Where each language stands (what its compiler needs from us):
- **Today:** Rust, C, Go, Zig, AssemblyScript (`langs/`, all three engines).
- **Next, plain linear-memory Wasm:** Swift (official WASI SDK) and C#
  (.NET's WASI build runs Mono inside Wasm: likely 10+ MB and slow cold
  starts; test before promising).
- **With work:** Python. CPython builds for WASI but reads its stdlib from
  disk, and cells have no filesystem, so bundle it or give apps a
  read-only one. An interpreter inside our engine: AOT tier only, tens of
  MB per instance.
- **Blocked on Wasm GC (and exception handling):** Kotlin and Java (Kotlin/
  Wasm, GraalVM, newer TeaVM). That's a managed heap, struct and array
  types, and subtyping in both engines: its own track, after v0.1.

## The catalog: app state in the bucket, a copy on every node (2026-10-15)

Per-request bucket fees were the real cost of running a fleet: every node
renewed its lease in the bucket every 3.3 s (a read and a write), about
$0.14 a node a day on S3 ($14 a day at 100 nodes), and checking deploys by
polling every app's pointer would have been far worse. And the first deploy
design had a real bug (two deploys on two nodes could claim one domain).

So, designed with the user:
- **The bucket is the source of truth, written before anything is
  acknowledged.** The catalog (apps, versions, vars, secrets, encrypted) is
  an append-only log: slot n+1 is written only if empty, so every change
  gets one place in one order with no leader needed for safety. Checks run
  against the log's head and are retried if the slot was taken.
- **Every node keeps a copy in SQLite** (in memory, or on disk for a fast
  restart on the same machine), applies pushes in order, and fetches gaps.
- **Heartbeats go over the wire, not the bucket.** Leases were never part
  of the safety proofs (the ownership spec lets any process claim at any
  time), so this changes no proof: a node wrongly judged dead just loses
  its objects at the next check. A leader (one conditional lease in the
  bucket for the whole fleet) takes the heartbeats and fans out pushes.
- **Object ownership stays per object in the bucket**, touched only on a
  claim or takeover. No node keeps every app or object: nodes load apps on
  demand, and a very large fleet splits into cells (each its own catalog
  and leader) with a small map from tenant to cell.
- **No user data in it.** It's one ordered log: one writer's worth of
  throughput, and every node holds it. User data lives in Durable Objects
  (sharded, with SQLite each) or Postgres. A small capped app KV (flags,
  config) may come later.

Spec: `spec/Catalog.tla` (14.6 million states with snapshots and trimming;
six known-bad versions caught, one of them the first deploy design, and
one the trap that trimming sets: a deleted slot is empty again). The
simulator found a seventh (a reader meeting a trimmed slot); the spec has
it now (58.2 million states). **In the nodes (2026-10-15):** deploys and
vars are on it, a deploy reaches every node in about 25 ms, and two
racing deploys can't share a domain. Heartbeats are over the wire now (no
per-node bucket writes), with a liveness check and a lost node in the
simulator. Secrets are on it too, sealed (a data key per app under a
master key file; write-only API; opened only in a node's memory). Uploads
are batched (10 s or 1 MB while every peer is up: 12 to 56x fewer bucket
writes on the Docker cluster). Postgres pools are fleet-wide (one manager,
named by the catalog; members near their callers; at max the nearest free
one over the wire; tested on three nodes with a real database). The
multi-region demo runs on DigitalOcean (Terraform, continuous deploy).
Reads take a lease from their peers (spec, simulator, and fleet), so a read
no longer waits a round trip to the farthest peer. Next: deploys that never
end a running game (old objects finish on the old version), then
snapshot-and-restore for hot upgrades and moving objects.
ponytail: heartbeats go all to all; a leader or gossip
if fleets get very large.

**The data path's cost, found while pricing this:** D3 uploads a busy
object's writes as fast as the bucket answers (one upload in flight at a
time, 20 to 30 a second), about $10 to $13 a day per object busy all day on
S3. The peers already hold every write before it's acknowledged, so
uploads can wait: per object every 10 s or 1 MB (about $0.04 a day per busy
object), or one combined upload per node every 5 to 30 s (cost by node, not
object). **Done 2026-10-15** (per object; see RESULTS.md, "Upload
batching"). The longer the wait, the longer the newest writes live only on
the two peers. Comes right after the catalog, with the replication spec's
timing checked again. **The node's operator decides:** `COMBD_UPLOAD_MS`
(default 10 s; no cap, but a warning in the logs above 5 minutes; 0 is
today's as-fast-as-it-answers) and `COMBD_UPLOAD_BYTES` (upload early at this much, default 1 MB).
Maybe later a per-app setting in the manifest, shorter than the node's,
never longer. "Never upload" (memory only, durable in the peers alone,
across data centers) is a different mode, not a big number: peers drop
entries only once the bucket has them, so with no uploads they'd keep
every write forever, and a takeover would replay all of it. It needs
snapshots and compaction among the peers, more peers (3 to 5 across
zones), its own spec check, and a loud warning. Later, if wanted.

**Storage behind a small interface, two roles.** The cores only ask for
get, put-if-unchanged, put-if-absent, delete, and list; only the S3 client
under them is hard-wired. Split it: a coordination store (the catalog log,
ownership records, the leader lease: tiny, needs compare-and-swap) and a
data store (object segments and snapshots: big, append-only, cheap bulk
writes). Each gets a backend: S3 or R2 for both by default, Postgres for
coordination, and at very large scale whatever the operator runs. The
startup storage test runs against any backend, so a store that can't
really do compare-and-swap is never used. The catalog code is built on
this from the start; the bucket code moves behind it then.

## The contract: a spec anyone can build, combd one way to run it (2026-10-19)

The patterns here aren't combd's; they're what most backends already are.
A durable object is a service with one owner and its own state, reached by
HTTP, gRPC, or a WebSocket. A ws process is a connection with its own
logic. A pool is shared access to a database. Events can ride SQS,
Postgres, Redis, or anything with at-least-once delivery. So the contract
gets written down on its own, and combd is the reference runtime, not the
only one. An app written to it runs on any runtime that passes the suite.

**What the contract is:**
- **The manifest:** the types (`http`, `ws`, `durable`, `pool`), their
  settings, `callers`, routes, domains, vars, and secrets. Already strict
  and typed: it becomes a published schema.
- **What each type promises:** `durable` has one owner at a time, its
  writes are on disk before anything it said leaves (the output gate), and
  an acknowledged write is never lost; `ws` is one instance per socket,
  events in order, gone when the socket is; `http` keeps nothing between
  requests; `call` answers once, `send` goes only if the sender succeeds.
- **The host API:** `sql`, `call`, `send`, `ws_send`, alarms, ticks,
  `pg_query`, `now_ms`, hibernation. Today it's raw imports with JSON;
  for the contract it becomes one WIT file, so any language's bindings
  come from it.
- **The conformance suite:** black-box tests over HTTP and WebSockets,
  plus the crash and split tests (kill the owner, cut the network), that
  any runtime can run. Most of our integration tests already only talk to
  a server; they're the start of it. The TLA+ specs state the promises
  formally.

**Other ways to run it**, for whoever wants to build them: on AWS, http as
Lambda, a durable object as an ECS task that holds a DynamoDB lease (the
owner), events on SQS; on plain VMs, Docker containers, Postgres advisory
locks for ownership, and Redis streams for events. Each trades something
(a Lambda can't hold a socket, so ws needs a connection service like API
Gateway's), and the suite says what still holds.

**When:** after v0.1. The WIT file and the suite come out of what we
already have; the schema is the manifest code written down.

## Maybe later: combd's own OS, for a hosted combd (an idea, 2026-10-21)

Not for adoption: the open-source combd stays a binary and a container on
any Linux (and a Mac or WSL for development), using what each kernel has
(kTLS, io_uring) where it has it. But a hosted combd, sold as a service,
could boot nodes from an image of our own: a stripped Linux kernel with
combd as its only process, no shell, no Docker, no package manager, read-
only and replaced whole to update (as Talos or Bottlerocket do).
- **Why:** on a 1 GB node, Ubuntu and Docker take ~390 MB before combd
  starts; an image like this needs maybe 30 to 60 MB: ~350 MB more for
  users (tens of thousands more idle ones a node). Boots in a second, has
  little to attack, and nothing to patch but the image.
- **No local disk:** writes are on peers before they're acknowledged and
  in the bucket for good, so an object's SQLite can live in memory and a
  restarted node recovers from its peers and the bucket (the takeover
  path). Fits small-state apps.
- **Admin over SSH,** as `erl -remsh`: the admin API on localhost (or
  mTLS), reached through an SSH tunnel, maybe an SSH server inside combd;
  a terminal view (`combd top`) in place of the web panel.
- **Not a unikernel:** the CPU goes to TCP per packet, not to system
  calls (3%), so leaving Linux would cost its network stack, kTLS, and
  drivers for little.
- **The moat:** if a big cloud runs the open-source combd, we'd still run
  it cheaper per user. (Whether the license should also stop that, as
  Elastic's and Mongo's did, is its own question.)

## Maybe later: realtime objects (guaranteed ticks)

combd is fair, not realtime: every request gets a slice (about 50 us) in
turn, so a due tick waits behind whatever is runnable on its loop (100
ahead is about 5 ms). The arena's run on a shared laptop: 1.4% of ticks
more than 75 ms apart, worst gap 271 ms (most likely the OS pausing us
under a load average near 10, not our scheduler, which would need about
5,000 runnable requests ahead; not yet proven: measure on a quiet Linux
box).

Compiling without yields wouldn't fix it: it only shortens the tick's own
run (already microseconds), and a neighbor that never yields could hold
the loop, and the tick, without limit. Preemption is what caps a
neighbor's delay. If guaranteed ticks are ever wanted, a realtime class:
- `realtime = true` and `tick_budget_ms` on a process in the manifest;
- its objects on their own event loop, pinned to a reserved core (Linux:
  an isolated CPU, maybe `SCHED_FIFO`), never sharing a run queue with
  ordinary requests or other tenants;
- due ticks checked between every slice, not once a round, and first;
- a budget instead of "no yields": a tick past its budget is cut off and
  its object demoted, so a buggy game can't take the core;
- AOT for speed (15 to 39x the interpreter), which needs compile-on-deploy
  first (today only modules built into the binary run compiled).

On a quiet Linux box that typically holds jitter well under 1 ms. Not
needed for the arena, which says plainly it isn't a game engine.

**Stretch: microseconds.** Doable on Linux with the whole stack tuned: an
isolated core (`isolcpus`, `nohz_full`, `rcu_nocbs`); busy-waiting on the
cycle counter instead of sleeping (waking alone can cost 50+ us); no page
faults or allocation in the tick (`mlockall`, cells touched before the
match, per-tick arenas); no system calls in the tick (sends batched
after it); compiled code; `PREEMPT_RT`, and no CPU frequency scaling or
deep sleep states. Tuned machines show worst cases in the low tens of us
(`cyclictest`), single digits with busy polling on isolated cores. Not on
macOS. It doesn't help players over the internet (their round trips wobble
by milliseconds); it pays off for deterministic simulation, fairness
between many matches on one core, and latency-critical work. Proof: a
jitter histogram of tick start times (p50, p99, p99.99, worst) on a quiet
Linux VM, with and without load on the other cores; aim for p99.99 under
10 us.

## Build order (when we do build)

0. **DONE 2026-10-13. Spike: the engine race.** Results in
   [combd/RESULTS.md](combd/RESULTS.md). Our interpreter beat Wasmtime on load
   (~85x), spawn (~25x), crash restart (~3x), memory per cell, latency, binary
   size (~5.5x smaller), and can snapshot mid-call. It lost on raw compute
   (15x to 39x slower). Preemption works: a stuck neighbor costs ~40 us, versus
   ~146 ms with preemption off. Verdict: keep our interpreter, and close the
   compute gap to within 5x of Wasmtime in phase 1. Still to do: add celld
   itself to the scoreboard.
0a. **DONE 2026-10-13. Languages right away.** A small, safe WASI preview 1
   shim, plus the test cell in AssemblyScript, TinyGo, C, and Zig
   (`langs/`). All five languages, including Rust, pass all checks on both
   engines. See [combd/RESULTS.md](combd/RESULTS.md).
0b. **DONE 2026-10-13. JS spike.** QuickJS in Wasm, a Hono-style app, on our
   engine, Wasmtime, Node, and Bun. Interpreted JS can't beat Bun, even native
   QuickJS. **Decision: compile JS instead, and drop QuickJS.** See
   [combd/RESULTS.md](combd/RESULTS.md).
0c. **DONE 2026-10-13. HTTP race against workerd, celld, Bun, and Node.** Per
   core, a Rust cell on combd beat Bun on every route (1.3x to 1.6x), celld by
   2.7x to 5.3x, and workerd by 3.9x to 6.8x, with sub-millisecond p99. See
   [combd/RESULTS.md](combd/RESULTS.md). Still to race: Durable Objects with
   state, cold start over HTTP, and memory per object at scale.
1. **Spec + decision core + simulator** for ownership and the output gate. No
   network yet. **Done 2026-10-14:** TLC checks 4.9 million states, and four
   known-bad versions fail; the core runs 100,000 simulator seeds (10.4M
   acknowledged writes, 167k crashes, 167k freezes) with every invariant
   holding. See [combd/RESULTS.md](combd/RESULTS.md) and [spec/](spec/).
2. **Single node (D1).** HTTP in, route to cell, SQLite, alarms, supervisor,
   hibernation, egress broker, mTLS admin port.
   **Started 2026-10-14:** objects, host SQLite with an authorizer, the output
   gate, crash rollback, and the race against workerd and celld are done (see
   [combd/RESULTS.md](combd/RESULTS.md)). Then alarms (with retries, and
   found again after a restart), eviction of idle objects, one owner per
   object across event loops, and `/_combd/stats`. Then a group commit (one
   fsync for many writes, answers held until covered): hot writes 8.3x
   faster. Then checkpoints off the event loop (the loop never fsyncs now;
   the remaining p99 tail is slow fsyncs on Docker's disk). Next: the spec
   and simulator for D2. Real Linux VMs for honest disk numbers soon; a worldwide set for
   soak tests once D3 works in the simulator.
3. **Fleet (D2).** Bucket leases, CAS ownership, epochs, routing between nodes
   over mTLS. Kill tests.
   **Running 2026-10-14:** three nodes on Silo in Docker; SIGKILL and freeze
   tests keep every object correct, over mTLS, with alarms and eviction.
   **D3, 2026-10-14:** spec (TLC, 39.9M states), core and simulator
   (50,000 seeds), and real nodes (peer wire, on-disk peer store). On the
   cluster D3 roughly doubles writes through a node kill and halves p50.
   **Network splits, 2026-10-14:** 80,000 simulator seeds with splits, and
   cluster cuts (bucket, nodes, both) keep every object correct; three
   availability fixes came out of it.
   Next: handle a peer that lost its disk (spec first), then quiet Linux
   machines for honest numbers. See
   [combd/RESULTS.md](combd/RESULTS.md).
4. **WebSockets** with hibernation. **Done 2026-10-14** on one node: the
   host holds the sockets, idle objects leave memory, a message wakes them.
   Then binary messages and fleet mode: connections stay on the node they
   reached, events go to the owner, and the socket list lives in the
   object's storage, so it survives a takeover. Next: numbers. See
   [combd/RESULTS.md](combd/RESULTS.md).
5. **Bring your own database.** Host-owned pools, Postgres first.
   **Started 2026-10-15:** pooled statements, and pinned handles: a Worker's
   lasts its request, a Durable Object's lasts across messages, with
   transactions, row locks, and advisory locks. Cells wait paused (both
   engines). Then the per-node pools were scrapped for one pool per
   database (above): single node done (growth to max, a line with a wait
   time, lease timeouts, idle stop). Then the manifest replaced env vars
   (typed vars and secrets, process and pool settings, strict checks).
   Next: the process model, then the fleet pool (nearest member,
   cross-node calls, takeover), then TLS, LISTEN/NOTIFY. See
   [combd/RESULTS.md](combd/RESULTS.md).
6. **Fast fleet writes (D3).** Done early, as part of step 3 (see "What
   building taught us").
7. **JavaScript** (our JS-to-Rust compiler, Workers APIs next), then **more
   languages** (Python, Go) using the same cell interface. Not before the core
   is proven.

(Queues and a shared SQL database are planned since 2026-12-23, in
Cloudflare's shapes but not its JavaScript: `backlog.md`, 7.)
Not planned: Node.js, V8, KV, R2, Queues, D1 (the Cloudflare product), Workflows,
containers. Most can be built later as cells on top of the core.

## Open questions

- **Stack memory per paused cell.** Each async fiber needs its own stack.
  Reserved virtual memory is cheap but real. How many resident cells per GB?
  The spike answers this.
- **Host SQLite or SQLite inside the guest?** Host is faster and makes write
  capture easy. Guest puts SQLite's C code inside the sandbox too, at some
  speed and memory cost. Start with host, keep guest as a hardening option.
- **Multi-tenant from day one, or single-tenant first?** Recommend: design
  every boundary for hostile tenants, but ship single-tenant first. Later, run
  a separate process per tenant with seccomp/landlock as a second wall.
- **A peer that loses its disk.** Answered (2026-10-28, `spec/README.md`,
  "Peer sets, and a node replaced"): it rejoins under its own number, knows
  its disk is new, speaks for every epoch that began after it came back, and
  its owners reseat (a new epoch it sees whole). An owner is never its own
  peer. The drill: `combd/bench/drill/replace-node.sh`.
- **Lease and hint tuning under splits.** A node cut off from everything but
  its clients still costs about 3 s, mostly one lease plus routing hints.
- **Message format between cells.** Plain bytes (simple) or WIT types (safer,
  typed). Lean toward WIT types.
## Bodies as streams (0.2, piece 1; designed 2026-12-23)

A body is held whole today, at most `max_body` (1 MiB), and an answer at most
16 MB. That's right for JSON and wrong for a photo, a song, or a download.

**Where: `http` processes only, at first.** A worker runs on the node its
connection is on, so a stream never crosses the wire between nodes. A
durable object keeps whole bodies: it runs one request at a time in one
transaction, and a slow phone sending 20 MB would hold both for minutes. A
worker takes the upload, and tells the object when it's done.

**How a cell sees it.** Reading and writing are host calls that wait, as a
Postgres query does: the cell is paused, and costs no CPU.
- `body_read(ptr, cap) -> i32`: the next bytes of the request, 0 at its end,
  -1 if it was cut off. A process with
  `stream_mb` in the manifest (its limit too) starts when the request's head
  is in; any other gets the whole body, by the same code as before.
- `answer_start(ptr, len)`: the status and headers, sent now.
  `answer_write(ptr, len) -> i32`: more of the body; it waits while the
  client is behind, and says -1 when the client has gone.
- Event cells get the same as tickets.

**Limits.** Each stream holds at most 256 KB on the node and in the cell's
process each; past it, the socket isn't read (TCP slows the sender) or the
cell waits. A process says how much it takes (`stream_mb`), counted as it
arrives. A stream that moves no bytes for 30 s ends. The bytes held by all
streams count in the memory guard.

**What can go wrong, each with a test:**
- The client goes away in the middle: the cell hears it (-1), and is let go
  even if it never asks again.
- The body is shorter than its length says, or a chunked one ends early:
  never read as a whole one.
- The cell answers without reading the rest: the rest is dropped up to a
  limit, then the connection closes, and it's never read as the next request.
- The cell crashes after its answer began: the connection breaks off, so the
  client can tell; it's never ended as if whole.
- A slow reader, or thousands of them, hold only their windows.
- The cells' process dies: every stream on it ends as cut off.
- The cells' process lies (more than its window, a stream it doesn't have, a
  second start): refused, and nothing of another request's is touched. This
  is the fuzzer's part (`fuzz-ipc`).
- `Transfer-Encoding` beside `Content-Length`, and a bad chunk size: refused
  (request smuggling), with a fuzzer for the chunk parser.

The window's bookkeeping is one small state machine with no I/O, played by a
test in every order of read, write, end, and loss.

### Event cells stream too (0.2.1, piece 3; designed 2026-12-25)

One instance has many requests at once, so its streams are tickets, as its
queries are: `body_read_async(req, cap)`, `answer_write_async(req, ptr, len)`.
What comes back starts with a byte that says how it went: 0, done (a read's
bytes follow); 1, the body's end; 2, the client is gone. Two calls don't wait:
`answer_start_async` sends the status and headers, and `answer_cut_async` says
the answer won't be whole. `respond` ends an answer that has begun.

The node's side doesn't change. The same windows, the same messages on the
line, the same checks.

**What can go wrong, each with a test:**
- **A slow client holds up the others on its instance.** Nothing in an
  instance waits for a client: a read or a write that can't be done yet is
  kept by the host, and the instance goes on.
- A client hangs up in the middle: what its handler waits on says so, and so
  does everything it asks after. The others on the instance never notice.
- A handler reads and writes at once, from two tasks: each has its own
  place to wait. (A plain worker had one for both.)
- A read is given up halfway (a `select`, a timeout), and its bytes arrive
  after all: the next read gets them. Lost, an upload with a hole in it would
  look whole.
- A write is given up halfway: a hole in the answer. What the host has still
  goes, before the next one's, and if any never got there, or it answers
  before they've gone, the answer is cut off.
- An answer that began and wasn't finished: the handler returned something
  else, or the instance crashed, or ran out of time, or answered with a write
  still waiting. The connection breaks off, never ends as if whole.
- A stream lasts longer than a request may (30 s): time spent waiting on the
  client doesn't count, as the node gives up on a client that does nothing.
  The time starts again when bytes move. An instance that neither reads,
  writes, nor answers for 30 s is still given up on.
- A request ends with a read still open: it's let go, and so is its place on
  the instance.
- Memory: one read and one write for each request, so its two windows and one
  write of 1 MB at most.
- An object asks (`max_concurrent`): it's told the client is gone, as when a
  plain one asks. Its bodies are whole.
- Calls that come back at once, faster than the instance takes them (found in
  this piece's review, and there before it with timers of 0 ms): what waits
  in its queue counts towards its 10,000 in flight.

`cells/streams.rs` plays all of it in any order, a few seeds with the tests
and `COMBD_STREAMS=<n>` of them for a release.

## A fetch that streams (0.2.1, piece 4; designed 2026-12-25)

A `fetch` is whole today: 10 MB each way, a connection for each, and one that
nobody waits for any more runs on to its time. Four steps: it stops when it's
dropped, it streams both ways, connections are kept, and bodies pass between
a client and a fetch without the cell.

**One thread for each fetch, as now, but it never blocks on the socket.** The
socket doesn't block, and the thread sleeps in a poll that the socket or a
message from the loop wakes. So the code still reads from top to bottom
(connect, TLS, send, read, redirect), one slow server holds up only its own
thread, and any wait can be cut short: a stop, a body's next bytes, more room.
One loop for all would hold more than 256 at once, which nobody has asked for,
and one TLS handshake would hold up the rest. A whole fetch and a stream run
the same code, so every check is there once.

**On the line** a streaming fetch is a stream like a client's, the other way
round: the same windows (256 KB each way) and the same messages, with an
id the cells pick, marked by its top bit. New are `FetchOpen`, `FetchClose`,
and `Fetched` (the answer's head).

**For cells:** `fetch_open` gives a handle, then `fetch_write`, `fetch_end`,
`fetch_answer`, `fetch_read`, `fetch_close`, and `pipe_body` and
`pipe_answer`. Each has an `_async` form with the request first, whose data
starts with the byte that `body_read_async`'s has. A handle is one request's,
as a Postgres handle is, and closes when the request ends.

**Time.** A whole fetch has `timeout_ms` in all, as now. A stream has it for
each wait on the server: to connect, for the answer's head, for the next
bytes. What the cell or its client takes isn't counted.
Once the request is all sent, an answer's head has it in all, or a server
could send one header a minute for good. And what a request waits for its
server isn't its own time, unless it waits for the answer to something it
never finished asking.

**Connections are kept** for one app, one process's list (the very list: a
deploy brings new ones), one scheme, host and port, one CA, one sidecar. The
address is checked when it's made. It's kept for 4 s idle, less if the server
says so (Node and Apache close after 5), and 60 s in all, so a change in DNS
is followed within a minute. At most 8 for an app and 128 on a node.

Two things no client can rule out, both only between an app and a server it
chose. A server that closes an idle connection just as a request goes out
fails that request, and it says it may have been sent. 4 s is below what
common servers wait, so it's rare. And a server that sends an answer nobody
asked for, a moment after its last, has it taken for the next one's.

**A pipe** runs in the cells' process, from one stream's window to the other's.
The bytes never enter the cell's memory, and the cell may be done and gone.
(They do cross the line twice. Handing the two sockets to each other in the
node would save that, and needs a way to take back what's already on the line.)

**What can go wrong, each with a test:**
- A fetch nobody waits for goes on: cancelled, its request over, stopped, or
  out of time, its cell crashed, its object gone, the cells' process dead.
  Not a list of places to remember: each turn, the cells look whether the one
  who waits for each fetch is still there.
- An answer that breaks off looks whole, or a request body does that we
  stopped sending. A body without a length is chunked, and only a whole one
  gets its last chunk. One with a length that ends short, or runs over, fails.
- One request gets another's answer on a kept connection: an answer before
  its request, bytes after an answer, `100` and `103`, a HEAD, 204 and 304,
  trailers, lengths that disagree or repeat. Only a connection whose request
  went out whole and whose answer was read to its end, with nothing after it,
  is kept, and it must be silent when it's taken.
- A kept connection crosses from one app to another, one list to another, one
  CA or host to another.
- A request goes twice. A kept connection that turns out dead is replaced
  only if not one byte of the request went out. Else it fails, and says it
  was sent.
- A redirect whose body can't be sent again. A body that was streamed is
  gone, so a redirect that wants it (or any but a 303) is an error.
- A private address gets in on a new path. All go through one function.
- A slow server or client holds up others, or holds more than its windows.
- The cells' process lies: more than a window, a second end, an id that
  isn't there. As for a client's stream.
- A pipe that can't be made looks like one that ended. What was to get the
  rest breaks off. And a fetch outlives its cell only while its answer goes to
  a client that's there.
- A cell uses another request's handle, or one that's closed.
- The client goes away while its request's fetch is at work. A stream
  stops. A whole one goes on, as the request does: it may be a payment.

## Postgres in binary (0.2.1, piece 1; designed 2026-12-25)

A row is JSON today, so the pool reads every value and the app reads it
again. Most types can't cross at all (numeric, timestamps, uuid, bytea,
arrays), a NaN reads as null, and a big number inside `json` is rounded.

**How: Postgres's own bytes, both ways.** A request on `pg_query` whose
first byte is 1 is binary (JSON never starts so). It has the statement, a
type for each parameter (0: as the statement wants), and each value as
Postgres reads it. The answer starts with 1 too: each column's name, type,
and type's name, then the rows as they came. The node copies lengths and
bytes, and never reads a value. `sdk/rust/src/pg.rs` has the format, for
both sides. No new host call, so nothing changes in the engines or the line.

**JSON stays** for `pg::query` and for other languages, and learns the same
types. A parameter goes to Postgres as text, which it reads for any type.

**What can go wrong, each with a test:**
- A Rust `i32` for a `bigint` parameter: four bytes where eight are read.
  The app says its types when the statement is prepared, so Postgres casts
  or refuses, and they're part of the cached statement's key.
- One statement with other types gets the statement prepared for the first.
- A NULL in an array, an enum, a domain, a type from an extension.
- An answer that lies: a length past its end, an array that says it has a
  billion elements, a number of eight bytes that takes 130,000 digits to
  write. Whoever reads it fails, and nothing grows past its limit.
- A cell from before gets what it always got. A cell that asks in binary on
  a node from before is told so, and so is one whose connection is on
  another node, from before.
- An error says too much. The app hears what its own database said about
  its own statement: the code, message, detail, hint, constraint, table,
  and column. Not the server's file and line, or the function it was in.
- A server that isn't Postgres, but a tenant's own: types made of types
  without end, which would run the node out of stack.

## Private CAs (0.2.1, piece 2; designed 2026-12-25)

Every server's certificate is checked against the public roots, so a
database or a service with a certificate from a company's own CA can't be
reached at all.

**How: a `ca` where the connection is named.** A pool has a `ca` setting. An
entry of a `fetch` list can be a table, `{ host = "...", ca = "$X" }`, and
its host can be a sidecar. The value is a `certificate`, a new type of var
and secret, so one that can't be read is refused before it's kept.

- It replaces the public roots for that connection, and adds nothing to any
  other. An app that names its CA wants that server, not anyone with a
  certificate from the internet.
- With a `ca`, a connection is TLS or nothing. The URL can't turn that off,
  and `http://` to such a host is refused.
- There's no way to skip the check, and the errors don't suggest one.
- No client certificates yet. They'd need a certificate and a key in all
  three places, with checks and tests of their own, and nobody has asked.
  They'd be two more settings, so nothing here has to change for them.

**What can go wrong, each with a test:**
- The wrong CA, a certificate for another name, and one that has ended: no
  connection, and nothing of the request is sent.
- One app's CA is trusted for another app, or for the same app's other
  hosts. No list of trusted CAs is shared: each connection has its own.
- TLS sessions kept for later: one made under one CA, taken up again under
  another, would skip the check. So `fetch` keeps none for a host with a
  `ca`, and a pool keeps its own.
- A redirect from a host with a `ca` to one without, and back. Each hop is
  looked up again, as its address is.
- A `ca` opens a private address. It doesn't: the network still has to be in
  the list, and allowed by the node's owner.
- A private key pasted in with the certificate. It's refused.
- The CA changes while the pool is up. The pool starts again with it.

**Known, not closed:** nodes lend each other connections by the pool's name
and epoch, not by its settings. So a node that still runs the app's version
from before can lend one made without the `ca`. That's a moment on each
deploy, but as long as a node stays on 0.2.0, which can't load the new
version. Closing it means the settings' hash in the messages between nodes.

## sqlx on combd's pools (0.2.1, piece 5; designed 2026-12-25)

Code written for sqlx should run in a cell with as few changed lines as
possible, and act as it does elsewhere.

**Tried first: a driver of ours under sqlx's core.** It doesn't fit.
- sqlx-core's pool needs a runtime for its time limits and its tasks. With
  none it panics, and `begin` and `&pool` are the pool's. The two runtimes it
  knows, tokio's network and async-std, don't build for `wasm32-wasip1`.
- `Pool`, `Transaction`, and `Acquire` are tied to a driver's connection, and
  the derives name `sqlx::postgres` types. So a driver of ours would need its
  own pool, transactions, arguments, rows, and every type again.

**What fits: all of sqlx, unchanged, on a connection that isn't one.** sqlx
0.8.6 with its own Postgres driver, pool, macros, and migrations builds for
`wasm32-wasip1` if three crates below it are swapped with Cargo's `[patch]`:
`async-std` (time limits and tasks, now combd's), `async-io` (the socket),
and `home` (one function). The socket is a small Postgres server inside the
cell. It reads what sqlx's driver writes, asks the node over `pg_query`, and
answers in Postgres's own messages. No line of sqlx is copied or changed. It
lives in `sdk/sqlx`.

**Its connections cost nothing.** One takes a pool connection only while it
runs a statement. `BEGIN` leases one, until `COMMIT` or `ROLLBACK`, and so
does a statement that changes the session (`SET`, a temp table, an advisory
lock), until sqlx gives its connection back. So a hundred instances with a
pool each don't use up the database.

**The node learns three things,** on the same `pg_query`, for any app:
- Describe a statement: its parameters' types and its columns. sqlx asks
  that of every statement before it binds. The answer is kept per instance.
- Run a script, several statements with no parameters. Migrations need it.
- On a session, give a result in pages, so it isn't held to 16 MB. A read
  has a cursor, and a page is one `FETCH`.

**What can go wrong, each with a test:**
- It looks like sqlx but acts differently. One suite runs natively against
  real sqlx on tokio, and in a cell, on the same Postgres, and the results
  must be the same. What differs is listed in the docs.
- A transaction dropped halfway isn't rolled back, or its connection goes to
  someone else before it is. A failed statement in one is forgotten.
- What a statement left in the session (a `SET`, a lock) reaches the next.
- A table changes under a cached description: the rows would be read as the
  wrong types. It's an error, and that connection isn't used again.
- A result over 16 MB outside a transaction. The statement is run again, on
  a session, so it must be one that can't write: in a read-only transaction.
- A page left unread (the client hung up on an export) keeps a connection
  busy with rows nobody wants. That connection is closed, or if they're in a
  cursor, reset.
- A slow client's time counts as the statement's. The first try left the rows
  waiting in the connection, with the statement still running, so an export
  that took over 5 s was cut off. (Found in review.) With a cursor nothing
  runs between two pages. How many rows a `FETCH` asks for comes from the size
  of those before, since Postgres can't be asked for a megabyte.
- What can't have a cursor (a write with `RETURNING`, a read that locks rows)
  is asked for one and fails its transaction. So a statement with a word like
  `update` in it never is. It's read 16 MB at a time.
- The next holder of a connection reads on in the last one's cursor.
- A pooled read of far over 16 MB is read to its end only to be thrown away,
  and times out first. That connection is closed instead.
- Many statements of 10 MB at once take the node's memory. An app's big ones
  are held to 64 MB on a node.
- A request ends, and its lease with it, while sqlx still keeps the
  connection for the next one.
- `LISTEN` and `COPY`, which would wait forever. They're refused at once.
- An answer or a statement that makes the server in the cell loop or panic.
  Both sides are the app's own, so it could only hurt itself, but it says so.

**As built.** The suite has 28 cases. A cell gives what real sqlx gives, but
for the list in `sdk/sqlx/differences.txt`, which the check holds it to. A
changed table turned out better than planned: the server tells sqlx its new
columns before the rows, so there's no error. The other checks: 100 requests
at once on one pool of sqlx's, transactions dropped with the request, and an
instance that crashes in one. `LISTEN`, `COPY`, a statement over 10 MB, and a
row over 16 MB are errors.

sqlx 0.9 needs `async-io` 2 and two more crates in place of `async-std`. It
isn't done. The server in the cell wouldn't change.

## axum in a cell (0.2.1, piece 5; designed 2026-12-25)

An axum `Router`, with its state, extractors, middleware, and layers, should
serve a `cell_async!` process with one line, and answer as it does under
`axum::serve`.

**The router is called, not served.** A `Router` is a tower service: an
`http::Request` in, an `http::Response` out. `combd-axum` (`sdk/axum`) makes
the one from combd's request, and sends the other. hyper has nothing to do
here, since the node has read the request already. The app keeps `axum::serve`
in its `main.rs`, for tests and other hosts.

**tokio is the same trick as sqlx's.** axum's default features need tokio with
its network, which doesn't build for `wasm32-wasip1`, and so do most crates
beside it. A crate named `tokio` stands in for it, by `[patch.crates-io]`:
- On any other target it's all of the real tokio, passed on.
- In a cell, what needs no machine is the real one: `sync`, the `io` traits,
  `select!`, `join!`, task locals. Tasks and time are combd's: `spawn`,
  `JoinHandle`, `JoinSet`, `sleep`, `timeout`, `interval`. The network's types
  are there so that crates compile, and opening a socket is an error.

It depends on the real one by its git tag, as a patch hides the registry's.

**Bodies stream**, both ways, by `task::stream`. The request's is read when the
app polls it. An answer that's ready at once goes whole, so that combd still
does ETags and ranges for it. One that isn't goes a piece at a time.

**Without `stream_mb`** (or by a `call`) the same router works with whole
bodies, held to the limits those have. The host has to say which it is. A read
where there's no stream comes back with a 3, no longer with a 2 as if the
client was gone. (No release had those calls yet, so no app counts on it.)

**What can go wrong, each with a test:**
- It looks like axum but acts differently. One router runs under `axum::serve`
  and in a cell, one client asks both the same things over a plain socket, and
  what it gets must be the same. What differs is listed.
- An upload that's cut off looks whole, and half a file is saved. The body
  ends in an error.
- An answer whose body fails halfway looks whole. The connection breaks off.
- In a process without `stream_mb`, a body that fails halfway: the client gets
  a 500, as nothing has gone yet. One that never ends, or is over the limit,
  must not take the instance's memory.
- A client that hangs up: the body it was getting is dropped, so what's behind
  it (a query, a file) is let go.
- One slow client holds up the others.
- A client forges what combd says of it: `combd-client-ip` in its own headers,
  which `ConnectInfo` would show. The host leaves those out.
- A header the app sets splits the answer. The host drops one with a line break.
- Two requests come first, at once, and the app is built twice, or a client
  that hangs up while it's built leaves it half done.
- A panic. Under `axum::serve` one connection breaks. In a cell the instance
  goes, with all its requests, and `CatchPanic` can't help. It's a 500, and
  documented.
- A task is thought to live on, and doesn't: it belongs to its request. So a
  background job in `main` needs a durable object's alarm.
- `spawn_blocking` has no thread to run on. It runs at once, and holds up the
  instance.
- The stand-in has a bug of its own: an aborted task that goes on, a waiter
  that's never woken, a timer that's early. The suite runs the same tasks on
  real tokio.
- A body goes to another request's task, as `tower::buffer`'s worker does with
  every one. A read is always for the running task's request, so it would get
  that one's upload: one client's file in another's hands. (Found in review.)
  It's an error.

**As built.** `sdk/axum/suite` asks one router the same things three times:
under `axum::serve`, in a cell with streams, and in one with whole bodies.
What differs is in `sdk/axum/differences.txt`, and the check holds it to that.
Every line of what tokio's tasks, timers, and channels do is the same. axum's
`ws`, `http2`, and `multipart`, `axum-extra`, all of `tower`, `tokio-util`, and
tower-http but for its `fs` build with the stand-in. An app with axum and sqlx
both is `examples/parcels`.

**WebSockets: to decide.** axum's own `ws` builds now, all of it. What it needs
at run time is a real upgraded connection, and that it could have: hyper's
server over a pipe in memory, given the handshake and then the bytes. The
trouble is where the handler's loop would run. A WebSocket session, as it is,
is one instance for each socket, called once for each message, and it has none
of what such a loop is made of:
- No timers, so no `interval` for a ping, no `timeout`, no `sleep`.
- No async calls, so no sqlx, no transaction, and no `select!` between a
  message and anything else but memory.
- No memory shared with the others, so a `broadcast` channel in the router's
  state, which most axum chats and `examples/orders` have, reaches nobody.

So code written for `WebSocket` would build, open, and then not work. The ways
on:
1. **A socket as a stream (what fits best).** A handshake to an `http` process
   with `stream_mb` is a request like any other, on an instance with others. A
   101 begins its answer, and then the bytes go both ways, as bodies do now
   (`body_read_async`, `answer_write_async`). hyper and tungstenite in the cell
   do the rest. Timers, sqlx, `select!`, and `broadcast` on an instance all
   work, and nothing of axum's is rewritten. The host changes in one place,
   what a stream's route does with an upgrade, and has to leave a quiet socket
   alone for over 30 s. An open socket keeps its instance in memory, it counts
   towards `max_concurrent` (1,000 at most), and it never hibernates.
2. **Sessions that can wait.** Timers and async calls for a session's cell. It
   hibernates between messages, but not with a timer or a query open. Still no
   shared memory, so `broadcast` has to become a topic. More to change in the
   host than 1.
3. **An object with `max_concurrent`** for each room. Its sockets share memory,
   and it has timers. But the app has to choose an object for each socket, so
   it's another way to write it, not axum's.

## reqwest and redis in a cell (0.2.1, piece 5; designed 2026-12-25)

Code written for reqwest 0.12 and for the `redis` crate should run in a cell
with as few changed lines as possible, as sqlx's does.

**reqwest: tried first, the real crate on swapped parts.** It doesn't fit. On
any wasm the real one is its browser client. It calls JavaScript, which a cell
doesn't have, and lacks timeouts, redirect policies, `chunk`, and
`wrap_stream`, so native code doesn't compile. That's decided in its own
source, not in a crate under it.

**What fits: a library of ours with its names,** in the place of the real one
by one `[patch.crates-io]` line, so crates that use reqwest get it too. On
other targets the same package passes the real crate through, from its
repository, so an app's own tests run on the real one. It isn't a fork: none
of its code is copied, and 0.12's API no longer changes, as 0.13 is out. It
lives in `sdk/reqwest`, on `combd_sdk`'s streaming fetch.

**What can go wrong, each with a test:**
- It's a way around the node's checks. It has no socket: each request is a
  `fetch`. It follows redirects itself, so a policy can see each, and asks the
  node for none. So every hop is a request with every check: the list, the
  address after DNS, the CA of its host.
- A redirect carries a key to another origin. Only headers known to be
  harmless go along, which is combd's rule and stricter than reqwest's.
- An app says to skip the check of certificates, or to go through a proxy, and
  the client is quietly made without. It's an error at `build()` that names
  the setting and what to use.
- A half-sent body looks whole to the server, or a cut-off answer looks whole
  to the app. Chunked, with a length, packed, and in an object.
- Something is sent twice. A request that failed isn't sent again, and one
  whose stream is gone gives the redirect as its answer.
- An error's kind differs, and the app's retry does the wrong thing.
  `is_connect` means nothing was sent.
- A time limit that counts wrong: in all, between reads, or to connect, which
  the node learned for this (`connect_timeout_ms`).
- It looks the same but acts differently. One suite runs on the real one and
  in a cell, on the same server, and `differences.txt` holds every difference.

**As built.** 30 cases. The differences are in the docs. Three crates from
crates.io that use reqwest 0.12 (`reqwest-middleware`, `oauth2`, and
`elasticsearch`) compile on it. They call its browser methods on wasm, so it
has those, and they do nothing. reqwest 0.13 isn't done. It no longer takes
`wasm32-wasip1` for a browser, and stops at tokio's sockets, which don't build
there.

**redis: the real crate, but for its connections.** Tried first: the real one
unchanged, 1.8. It connects through `std::net` and sets options that WASI
doesn't have, so it can't connect. Even with a socket it wouldn't do: a shared
connection has a task that reads for everyone, and in a cell a task ends with
the request that made it. So `Client`, `MultiplexedConnection`, and
`ConnectionManager` are ours (`sdk/redis`, about 500 lines), and they are the
crate's own `ConnectionLike`. All that's built on that is the real code. It
needs tokio with no sockets, which is the stand-in made for axum
(`sdk/axum/tokio`), with `TcpStream::into_std` and `from_std` and
`lookup_host`. They're never reached.

It speaks Redis's own protocol to the pool (`combd_sdk::redis::resp`), so the
crate reads what Redis wrote, not a JSON of it. The node reads the commands,
checks each by name as before, and writes them again, so nothing is passed on
unread.

**What can go wrong, each with a test:**
- A command gets past the pool's list, hidden in bytes the node doesn't read.
  It takes only whole commands, of a count and lengths that add up.
- Two requests on one connection see each other's `WATCH` or `MULTI`. Leases
  are by request. 30 requests at once each read, wait, and add one, and the sum
  is right.
- A `MULTI` runs without a command the pool refused. Redis never saw that one,
  so its `EXEC` is failed here.
- A `WATCH` on a connection that died. It starts over on a new one.
- Two `WATCH`es at once in one request, and one is lost. The first makes the
  lease, and the other joins it.
- A request ends, or its cell dies, while it watches. The pool has its
  connection back, and the next `EXEC` isn't tied to it.
- A command is given up on, and the next one reads its answer.
- An error has another kind, and the app's retry does the wrong thing. A pool
  that isn't there is a mistake in the settings, not a lost connection.
- An answer that isn't whole passes for one. It ends the connection.

**As built.** 32 cases, natively and in a cell on the same Redis 7.2.
`deadpool-redis` and `bb8-redis` compile on it. A private CA was tried on
2026-12-26 with a real Redis 7.2 that takes only TLS: the right CA works, and
none, another one, and a certificate for another name are refused. Redis
counted no `AUTH` from those. A Redis that wants the client's certificate can't
be used yet.

## A fleet's bucket on Google Cloud Storage (0.2.1, piece 7; designed 2026-12-26)

A fleet should run on Google's buckets as it does on S3 and R2, with the same
promise: a conditional write is never taken when it shouldn't be.

**What Google documents**, and what it means here:

| | Google's page | So |
|---|---|---|
| `If-Match` and `If-None-Match` | "requests that retrieve data" only ([preconditions](https://docs.cloud.google.com/storage/docs/request-preconditions), [headers](https://docs.cloud.google.com/storage/docs/xml-api/reference-headers)) | We never send them on a write there. What a write does with them isn't said. |
| A condition on a write | `x-goog-if-generation-match: <generation>`, or `0` for "nothing is there". 412 if it doesn't hold. Not in multipart uploads, which we don't use. | Both our conditions map to it. |
| Generation | A positive 64-bit number, new with each write of an object, in the `x-goog-generation` header of an answer ([headers](https://docs.cloud.google.com/storage/docs/xml-api/reference-headers)) | It's our tag. The ETag isn't: it can be the same for the same bytes. |
| Signature | HMAC keys work with `AWS4-HMAC-SHA256` and `x-amz-*` headers, or `GOOG4-HMAC-SHA256` and `x-goog-*` ([signatures](https://docs.cloud.google.com/storage/docs/authentication/signatures), [from S3](https://docs.cloud.google.com/storage/docs/aws-simple-migration)) | The condition is an `x-goog-*` header, so we sign in the second form. It's SigV4 with other names. |
| Writes to one object | About one a second. Above it, 429 ([quotas](https://docs.cloud.google.com/storage/quotas)) | We hit it: a claim and its seal, and the start test. |
| What to send again | 408, 429, and 5xx, with growing waits. A write with a generation is safe to send again ([retries](https://docs.cloud.google.com/storage/docs/retry-strategy), [errors](https://docs.cloud.google.com/storage/docs/xml-api/reference-status)) | Safe means it isn't done twice. It doesn't say who won. See below. |
| Reads and lists | See every finished write at once ([consistency](https://docs.cloud.google.com/storage/docs/consistency)). A public object may be cached for an hour. | As we need. The bucket must not be public. |
| Deleted and overwritten objects | Kept 7 days by default, and billed ([soft delete](https://docs.cloud.google.com/storage/docs/soft-delete)) | The owner turns it off. The docs say so. |

**Conditions and tags.** `Cond` stays as it is, and only `s3.rs` knows:

| `Cond` | S3, R2 | Google |
|---|---|---|
| `Any` | nothing | nothing |
| `IfAbsent` | `If-None-Match: *` | `x-goog-if-generation-match: 0` |
| `IfMatch(tag)` | `If-Match: <etag>` | `x-goog-if-generation-match: <tag>` |

A tag is kept as text in memory only: in the ownership core (`own.rs`), the
catalog's snapshot (`catalog.rs`), and a build's claim (`builds.rs`). It isn't
in an object's record, the catalog's copy on disk, the peers' stores, or a
frame between nodes. **So no format changes, on disk or between nodes.** A tag
that isn't a number above 0 is an error before anything is sent, since `0`
would ask for "nothing is there". An answer to a read or a write that has no
generation is an error too.

It's Google's by its host's name (`*.googleapis.com`). A wrong guess isn't
unsafe. A bucket that ignores the conditions it's asked with fails the start
test, so Google's spoken to as S3 is refused if it ignores `If-Match` on a
write, and is safe if it doesn't.

**A 429 or a 503.** On Google only, `send` tries again up to 3 times, after
about 1, 2, and 4 seconds, each give or take half. A 412 after such a try is
an error and not a "no": our own first try may be what's there. Every caller
treats an error on a conditional write as "it may have landed", as today:

| Path | After the tries, or with no answer | A 412 after a try |
|---|---|---|
| Claim an object | Reads the record back. Ours if it names us and this epoch, or else it's given up. | The same |
| Seal it (a move, a stop) | What waited is routed again, from the record. If it isn't sealed, the next owner waits a lease, as for a node that died. | The same |
| Upload | With peers, sent again on a tick, where "already there" means it landed: only this epoch's owner writes its keys. With none, the object is given up, and nothing was acknowledged. | The same |
| A new owner's manifest, and a peer's tail | The claim is given up. An epoch nobody serves. | The same |
| An object's image | Not written, and a later one is | The same |
| A read or a list | An error. The claim is given up, or the catalog asks again. | |
| The catalog's log | Reads the slot back. Ours by the entry's id, or else it tries the next slot. | The same |
| The catalog's snapshot | Left for the next time | The same |
| A build's job | The deploy asks again | The same |
| A build's claim | Not ours. If it was, it goes stale after 15 minutes, and a builder takes the job then. | The same |

The rest (408, 500, 504, a dead connection) isn't sent again by `send`, as on
S3. The callers do what the table says.

**The start test** is as strict, and slower on Google. Writers that are
slowed down go on until they have an answer, so a bucket never passes because
it sent the others away. If one of the 16 has none after a minute, the test
fails. It reads back whose write is there. The winner is the one that was told
so, or, if none was, the one whose write it is and whose answer couldn't be
told. A writer that was refused at once, and whose write is there all the
same, fails the bucket. The note in `data/bucket-ok` says `google`, so a bucket
that passed as S3 is tested again.

**combd doesn't make the bucket** on Google. The names are shared by everyone,
its place can't be changed later, and it would keep what's deleted for a week.

**What can go wrong, each with a test** (`gcs_test.rs`, on a small server that
does what the pages above say, unless it says otherwise):
- A bucket ignores conditions, or its compare and its write aren't one step,
  or it doesn't say the generation: refused, also when it slows writers down.
  So is one that ignores them only in the race and turns the other writers
  away, which looks like one winner to a test that doesn't ask again.
- Google is spoken to as S3, whose conditions it may ignore: refused.
- A write is sent again after a 429, a 503, or no answer, and "someone else
  won" turns into "I won", or the other way round. Every pair of what came
  first and who had it, for both conditions.
- A write with a condition is sent twice on a kept connection that died. The
  same test, with no answer.
- The tag is empty, `0`, or an ETag: never sent.
- The same bytes are written twice, and the old tag still matches.
- The signature is wrong for a key with spaces or other letters, or for a
  query. The server works it out from what came.
- A listing stops at a page, and an object loses part of its history. A
  listing that says there's more, but not from where, is an error (on every
  bucket).
- The catalog loses a change, or has one twice, with two nodes writing and
  answers lost.
- A fleet doesn't work at one write a second for each object. The whole test
  suite runs on that server (`serve_google`).

**As built.** `s3.rs`, with no new crate and no change in any caller. Each
safeguard was taken out in turn, and a test failed each time. The whole suite
ran on the server that takes one write a second to an object, the fleet tests
too (takeovers, moves, the catalog, builds, alarms): all of it passes there,
with about 1,500 writes slowed down. A real binary hasn't run on it, since only
a test build can be told that a local server is Google's.

**What only a real bucket can show.** Google's pages don't say that the answer
to a write has `x-goog-generation`, how many writes in a burst it lets through,
or whether it answers 429 before it looks at the condition. If a write doesn't
say its generation, the start test refuses the bucket, so a wrong guess stops a
fleet and doesn't break one. To run once there's a project and a bucket, on a
machine that's logged in to that project:

```sh
P=<project> B=<bucket> SA=combd-test@$P.iam.gserviceaccount.com
gcloud storage buckets create gs://$B --project=$P --location=us-east1 \
  --uniform-bucket-level-access --soft-delete-duration=0
gcloud iam service-accounts create combd-test --project=$P
gcloud storage buckets add-iam-policy-binding gs://$B \
  --member=serviceAccount:$SA --role=roles/storage.objectUser
gcloud storage hmac create $SA --project=$P        # accessId and secret

# From here on, only the bucket's key. In combd/, after a minute:
export COMBD_S3=https://storage.googleapis.com COMBD_S3_BUCKET=$B
export COMBD_S3_KEY=<accessId> COMBD_S3_SECRET=<secret>

# 1. The start test, by a real binary, ten times: it passes each time, and how long.
cargo build --release
for i in 1 2 3 4 5 6 7 8 9 10; do time ./target/release/combd bucket-check || break; done
# 2. A write says its generation, old ones are refused, 20 quick writes to one
#    object, a delete is seen at once, a list goes past a page, and a wrong
#    secret is an error.
cargo test --release --bin combd -- --ignored googles_own --nocapture
# 3. How long a call takes, on a kept connection and a fresh one.
cargo test --release --bin combd -- --ignored bucket_round_trips --nocapture

# 4. Spoken to as S3, what does it do with If-Match on a write? Only to know:
#    combd never sends it. 200 means that it's ignored, 412 that it isn't.
curl -s -o /dev/null -D - -X PUT --aws-sigv4 aws:amz:auto:s3 \
  --user "$COMBD_S3_KEY:$COMBD_S3_SECRET" -H 'If-Match: "nope"' -d x \
  $COMBD_S3/$B/_combd/as-s3

# Afterwards
gcloud storage rm --recursive gs://$B
gcloud storage hmac update <accessId> --deactivate --project=$P
gcloud storage hmac delete <accessId> --project=$P
gcloud iam service-accounts delete $SA --project=$P
```

**What a real bucket showed (2026-12-26, us-east1, from a Mac in a home):**
- The start test passed 5 times of 5, in 6 to 7 s. `googles_own` passed: a write
  says its generation, and an old one is refused.
- **Spoken to as S3, Google takes a write with a wrong `If-Match`: a 200.** So a
  fleet there with S3's conditions would have two owners. The start test
  refuses that, and `x-goog-if-generation-match` is the only way.
- 20 writes to one object, one after another, took 7.7 s, and none was refused.
- A call took 128 ms on a kept connection, 149 ms on a fresh one.
- Three nodes, 12 objects written all the while through all of them, one node
  killed with `kill -9`, one stopped, both back. With 2 peers: 4,999 writes
  acknowledged. With none: 1,460. All were there. No node panicked.
- Not tried: a day at rest, to see what the bucket costs.

**Known, and the same as on S3.** A delete that got no answer may still arrive
later. If the same key was written again in between, it's gone. The keys that
can come back are a build's claim (then two builders do one job) and an alarm's
key at the same time (then the alarm waits until its object is next used).
Google could close it with a generation on the delete, but we don't keep one
for those.

### Credentials from the host (built 2026-12-26)

An HMAC key is a secret that lasts until someone deletes it. On Google's
machines the node can ask the metadata server for a token that lasts an hour,
and the XML API takes it as `Authorization: Bearer`
([signatures](https://docs.cloud.google.com/storage/docs/authentication/signatures),
[tokens](https://docs.cloud.google.com/compute/docs/access/authenticate-workloads)).

- **Turned on by name**, never by default: `COMBD_S3_KEY=host`, with no
  secret. A forgotten key is then still an error, and not another identity.
  With a bucket that isn't Google's, with a secret beside it, or without TLS,
  the node says so and doesn't start. (A user named `host` on another server,
  with a password, works as it did.)
- **The node asks** (`Lent` in `s3.rs`), in the process that has the bucket's
  keys otherwise, the one that `combd serve-fleet` starts. It runs no app code.
  The cells' process starts with an empty environment and has no way to ask:
  on Linux it can't open a socket. One fixed URL,
  `http://169.254.169.254/computeMetadata/v1/instance/service-accounts/default/token`,
  with `Metadata-Flavor: Google`. It follows no redirect, and nothing an app
  sends is in it. The answer must have the same header. No setting changes the
  address: only a test build reads one.
- **The token is kept in memory** and asked for again when under 3 minutes 45
  are left. Compute Engine hands out the same one until 5 minutes before its
  end, and GKE until 3:45
  ([lifetime](https://docs.cloud.google.com/kubernetes-engine/docs/concepts/workload-identity)).
  One caller asks, and the others go on with the old one.
- The conditions, tags, and tries are as above. Only the `Authorization` line
  is another, and the two headers that only a signature needs are left out.

**How an app is kept from the metadata server.** Whoever reaches it has the
node's rights on the bucket, which is every app's data. Today:
- `fetch`, sidecars, and pools refuse the metadata addresses of every cloud we
  know, whatever a list or a manifest says. They check the address that they
  connect to, after DNS and on each redirect. One list and one function,
  `fetch::metadata`.
- Native processes (planned next) have sockets of their own, so no check of
  ours is in their way. They must have no route to that address, from a network
  namespace or a firewall rule. Until that's there, a node with credentials
  from the host must refuse to run them (backlog.md).
- A sidecar in the same Kubernetes pod has the pod's identity. The docs say it.

**What can go wrong, each with a test** (`gcs_test.rs`, `s3.rs`, and for the
first one `tests/fetch.rs` and `pg.rs`):
- An app gets a token through `fetch`, a redirect, a name that resolves there,
  the address dressed as IPv6, a pool, a sidecar, or a list that's too wide.
- Something else answers at that address, on a machine that isn't Google's.
  Without the header, it's refused. So is an answer that isn't whole, or a
  token that would break out of its header.
- The metadata server is slow or down. The old token works until its end, and
  nobody waits more than 3 seconds for it. It's asked again at most every 10
  seconds. Past the token's end every call is lost, as with a bucket out of
  reach, until it's back.
- The token ends in the middle of a call. Google's pages have that as a 401, or
  as a 400 with `ExpiredToken`, `InvalidToken`, or `TokenRefreshRequired`. It's
  answered by one new token and one more try. A write with a condition wasn't
  done then, but it's still treated as "may have landed".
- The clock is wrong. The life of a token is counted from before it was asked
  for, by the steady clock. Nothing reads the other one.
- The token ends up in a log, an error, or the environment of a child. The
  bucket's own words are in errors, so the token is taken out of those.
- The machine's account can do much more than read one bucket. The docs ask for
  an account of its own, with `roles/storage.objectUser` on this bucket only.

Google only, for now. AWS's roles are in backlog.md. IPv4 only too: a machine
with nothing but IPv6 has the server at `fd20:ce::254`.

**What a real machine showed** (2026-12-26, a c4a-standard-1 with Debian 12):
- The storage test passed in 4.7 seconds, and so did all that the bucket's test
  above checks.
- A write and a read every 5 seconds for 70 minutes: 823 of each, and none
  failed. The second token came after 56 minutes, before the first one's end.
- The test itself could reach the metadata server. An app's fetch, a sidecar,
  and a pool couldn't, by its addresses or its names, though every list allowed
  it.
- With the bucket's role taken away, the storage test failed within a minute, on
  a 403 that names the account. No token was in any log.
- The three mistakes below are each said.

That machine had no public address and no ssh: a network of its own with private
access to Google, and a startup script that took the programs from the bucket and
put its log there. The commands below are the simpler way, by ssh. It takes one
machine for an hour and a half, about 10 cents. First build for its kind of CPU,
here with Docker on an ARM Mac, in the repository's folder:

```sh
docker run --rm -v "$PWD:/src" -v combd-gce-target:/target -w /src/combd \
  -e CARGO_TARGET_DIR=/target rust:1-bookworm sh -c '
  cargo build --release && cargo test --release --bin combd --no-run &&
  mkdir -p /src/gce && cp /target/release/combd /src/gce/ &&
  cp $(ls -t /target/release/deps/combd-* | grep -v "\.d$" | head -1) /src/gce/combd-test'

P=<project> B=<bucket> Z=us-east1-b SA=combd-test@$P.iam.gserviceaccount.com
# The bucket and the account are those of the test above, with no HMAC key.
gcloud compute instances create combd-test --project=$P --zone=$Z \
  --machine-type=c4a-standard-1 --image-family=debian-12-arm64 --image-project=debian-cloud \
  --service-account=$SA --scopes=cloud-platform
gcloud compute scp gce/combd gce/combd-test combd-test: --project=$P --zone=$Z
gcloud compute ssh combd-test --project=$P --zone=$Z

# On the machine. Nothing secret is typed here.
export COMBD_S3=https://storage.googleapis.com COMBD_S3_BUCKET=<bucket> COMBD_S3_KEY=host
# 1. The start test, by a real binary.
./combd bucket-check
# 2. All that the bucket's test above checks, with the machine's credentials.
./combd-test --ignored googles_own_bucket --nocapture
# 3. An app's fetch and pool are refused, by address and by Google's names. Then
#    a call every 5 seconds for 70 minutes, past the first token's end: none fails.
COMBD_MINUTES=70 ./combd-test --ignored on_googles_machine --nocapture
# 4. The mistakes are said: another bucket, a secret beside it, and no TLS.
COMBD_S3=https://s3.amazonaws.com ./combd bucket-check
COMBD_S3_SECRET=x ./combd bucket-check
COMBD_S3=http://storage.googleapis.com ./combd bucket-check
exit

# 5. An account that may not use the bucket: a 403 that says who was refused.
gcloud storage buckets remove-iam-policy-binding gs://$B \
  --member=serviceAccount:$SA --role=roles/storage.objectUser
# (After a minute or two, run 1 again, and see that no token is in what it prints.)

# Afterwards
gcloud compute instances delete combd-test --project=$P --zone=$Z --quiet
gcloud storage rm --recursive gs://$B
gcloud iam service-accounts delete $SA --project=$P
docker volume rm combd-gce-target
rm -r gce
```

GKE is the same address and protocol, and isn't tried.

### Google Pub/Sub as a source (piece 7; designed and built 2026-12-26)

It fits the contract of a stream ([sources](docs/src/sources.md)): one reader
in the fleet, a `SOURCE` request for each message, and an acknowledgment only
after a 2xx.

```toml
[durable.orders]
module = "combd:source"
subscription = "projects/acme/subscriptions/orders"
key = "$GOOGLE_KEY"              # a service account's key, from [secrets]
consumer = "worker"
```

- **Pull, over REST**: [`pull`](https://docs.cloud.google.com/pubsub/docs/reference/rest/v1/projects.subscriptions/pull),
  `acknowledge`, and [`modifyAckDeadline`](https://docs.cloud.google.com/pubsub/docs/reference/rest/v1/projects.subscriptions/modifyAckDeadline).
  It's HTTP and JSON, so it needs no gRPC and no new crate. Google recommends
  its streaming pull, which is gRPC, for the most messages at the lowest delay.
  One pull at a time may be slower, and we haven't measured it.
- **Not push.** An app can take [push](https://docs.cloud.google.com/pubsub/docs/push)
  with a public route that checks Google's token, and no work in combd.
- **Settled:** the key is a service account's, as the app's secret, and no
  `"host"` in 0.2.1. Messages with the same ordering key go one at a time and in
  order. `attempts` is left out where Google doesn't count.

**What the design had wrong, or not at all:**
- A pull waits at Google for as long as it likes, and can't be told how long.
  With one request at a time, nothing could be acknowledged or held meanwhile.
  So the pull waits on a request of its own, and the reader makes the others
  beside it.
- "Moves the deadline to its call's limit" doesn't work for a consumer with
  `timeout_ms` over Google's 10 minutes, and keeps a dead node's messages away
  for as long. A message is held for 30 seconds, again every 10, for as long as
  it's here. That's done before the call is made, and if it fails, there's no
  call.
- When one of a key's messages fails, those that wait behind it must be given
  back with it. Google sends them all again from the first that isn't done.
- When Google gives a key's messages again, what's here of them doesn't count
  any more. What's done or at work at the start of the new batch isn't done
  again. From the first that is, all of them are, in the batch's order: also one
  that's at work, whose call then counts for nothing, one that's done and not
  told yet, and one that failed. Otherwise the consumer sees 1, 2, 1 and keeps
  an old value. They're not given back for that, so there's nothing to go round
  in: each batch is worked through as it came.
- One that's refused as a batch is taken in comes again, and those behind it
  with its key wait for it. They may wait until their 30 seconds are over.
- With exactly-once delivery, Google refuses a whole request for one
  acknowledgment ID that isn't good any more. Then they're said one at a time.
- "Refused, unless the owner listed it" was for `"host"`. An app's own key opens
  what its owner at Google gave it, and nothing of the node's.
- The key's file says where to ask for a token (`token_uri`), and the app writes
  that file. It's never read.
- A pull that's out when the source stops could take what's just been given
  back. It's closed first.

**As built.** `combd/src/pubsub.rs`, and small changes in `source.rs`. Requests
go through the fetcher (`fetch.rs`), with a list of Google's two hosts and
nothing else, so DNS, the address check, and TLS are what an app's fetch has. The
sources have a fetcher of their own: a pull that waits takes a place, and 256 of
them would have used up what all apps on a node may fetch. Each of 19 safeguards was
taken out in turn, and a test failed each time.

Four answers over 1 MB may come at once on a node, and such a place is free
again when its answer is here, though the messages still wait in memory. Holding
it until they're done was looked at and left. Four slow consumers would then keep
every other source's big answers away. If one waits for another source's work,
neither goes on until a time runs out.

**What can go wrong, and its test** (`combd/src/tests/pubsub.rs`, on a server
that does what Google's pages say; `tests/sources.rs` for whole nodes):

| What | Test |
|---|---|
| Acknowledged before the consumer is done | `a_message_is_acknowledged_once_its_done` |
| The consumer takes longer than the deadline | `a_consumer_may_take_longer_than_the_deadline` |
| Google gives a message again while it's at work | `one_that_comes_while_its_at_work_isnt_done_twice` |
| The node dies, or the source moves | `what_a_dead_reader_held_comes_again`, `one_that_leaves_gives_back_what_it_hasnt_begun`, `a_source_outlives_its_node` |
| An acknowledgment is lost, or refused | `an_acknowledgment_thats_lost_is_said_again`, `exactly_once_refuses_what_isnt_ours` |
| `attempts` where Google doesn't count | `a_message_is_acknowledged_once_its_done`, `one_that_failed_comes_again` |
| A key's messages out of order | `an_ordering_keys_messages_keep_their_order`, `a_batch_that_comes_again_keeps_its_order`, `a_batch_thats_cut_short_keeps_its_order` |
| An earlier one comes again, and an old one is done last | `a_batch_from_further_back_goes_first`, `whats_done_after_one_that_comes_again_is_done_again`, `whats_done_after_one_at_work_is_done_again` |
| A new one goes before those that failed, or before one that's refused | `a_new_one_waits_for_those_that_failed`, `whats_behind_one_thats_refused_waits_for_it` |
| An empty answer taken for "nothing left", or asked for without end | `an_empty_answer_is_only_that` |
| More pulled than the consumer can take | `no_more_is_pulled_than_may_be_at_work` |
| A bad key or a missing right looks like a quiet topic | `whats_wrong_is_said_and_no_secret_is`, `a_subscription_feeds_the_app` |
| A token runs out | `a_token_that_ran_out_is_replaced` |
| The node is led to another host | `it_goes_to_google_and_nowhere_else` |
| A key or a token in a log or an error | `whats_wrong_is_said_and_no_secret_is` |
| A key in `combd.toml`, or a subscription's name that's more than a name | `a_manifest_says_what_a_source_takes` |
| Very large messages and answers | `big_ones` |

**What the real one showed** (2026-12-26). Google's pages don't say these, so a
test asked, and it passed (`googles_own_pubsub`, about 2 minutes):
- A pull with nothing to give is answered after 20 seconds, with `{}`. We give
  up after 120.
- A message published after we closed a pull came to the next one 11 seconds
  later, the deadline of that subscription.
- One bad ID in an acknowledgment refuses the whole request, with a 400. The
  good one is taken when it's sent alone, which is what we do.
- One that failed came again after 11 seconds. With a dead-letter topic
  `attempts` was 1, then 2. With a key, the second of four failing once gave
  1, 2, 2, 3, 4.
- A subscription that isn't there and one the key may not read both give a 403.

`examples/sales` ran on it too, with `combd dev`: two sales came in, and their
sum was right. What wasn't seen on the real one is Google sending a key's
messages again by itself, as its deadlines had no reason to pass.

To do it again, on a machine that's logged in to the project
(`COMBD_PUBSUB_NAMES` is for other names than `combd-test`):

```sh
P=<project> SA=combd-test-pubsub@$P.iam.gserviceaccount.com
N=$(gcloud projects describe $P --format='value(projectNumber)')
gcloud iam service-accounts create combd-test-pubsub --project=$P
for t in combd-test combd-test-ordered combd-test-once combd-test-dead combd-test-lost combd-test-closed; do
  gcloud pubsub topics create $t --project=$P; done
gcloud pubsub subscriptions create combd-test --topic=combd-test --ack-deadline=10 --project=$P
gcloud pubsub subscriptions create combd-test-ordered --topic=combd-test-ordered --ack-deadline=10 \
  --enable-message-ordering --project=$P
gcloud pubsub subscriptions create combd-test-once --topic=combd-test-once --ack-deadline=10 \
  --enable-exactly-once-delivery --project=$P
gcloud pubsub subscriptions create combd-test-dead --topic=combd-test-dead --ack-deadline=10 \
  --dead-letter-topic=combd-test-lost --max-delivery-attempts=5 --project=$P
gcloud pubsub subscriptions create combd-test-closed --topic=combd-test-closed --project=$P

# The reader may read four of them, and publish to their topics. Not the fifth.
for t in combd-test combd-test-ordered combd-test-once combd-test-dead; do
  gcloud pubsub subscriptions add-iam-policy-binding $t --project=$P \
    --member=serviceAccount:$SA --role=roles/pubsub.subscriber
  gcloud pubsub topics add-iam-policy-binding $t --project=$P \
    --member=serviceAccount:$SA --role=roles/pubsub.publisher; done
# Google counts tries only if its own account may use the dead-letter topic.
G=serviceAccount:service-$N@gcp-sa-pubsub.iam.gserviceaccount.com
gcloud pubsub topics add-iam-policy-binding combd-test-lost --project=$P --member=$G --role=roles/pubsub.publisher
gcloud pubsub subscriptions add-iam-policy-binding combd-test-dead --project=$P --member=$G --role=roles/pubsub.subscriber
umask 077; K=$(mktemp -d)/combd-test-key.json
gcloud iam service-accounts keys create $K --iam-account=$SA --project=$P

# 1. From here on, only that key. In combd/, after two minutes (roles take a while):
COMBD_PUBSUB_PROJECT=$P COMBD_PUBSUB_KEY=$K \
  cargo test --release --bin combd -- --ignored googles_own_pubsub --nocapture

# 2. A real binary, whole: examples/sales, with "projects/$P/subscriptions/combd-test"
#    in its combd.toml (don't commit that).
(umask 077; printf "[secrets]\ngoogle-key = '''\n%s\n'''\n" "$(cat $K)" > ../examples/sales/combd.dev.toml)
cargo build --release && (cd ../examples/sales && ../../combd/target/release/combd dev) &
gcloud pubsub topics publish combd-test --message='{"customer": "ann", "cents": 1200}' --project=$P
curl http://sales.localhost:8080/api/customers/ann     # {"cents":1200,"sales":1}

# Afterwards
kill %1; rm -r "$(dirname $K)" ../examples/sales/combd.dev.toml; git checkout ../examples/sales/combd.toml
for t in combd-test combd-test-ordered combd-test-once combd-test-dead combd-test-closed; do
  gcloud pubsub subscriptions delete $t --project=$P; done
for t in combd-test combd-test-ordered combd-test-once combd-test-dead combd-test-lost combd-test-closed; do
  gcloud pubsub topics delete $t --project=$P; done
gcloud iam service-accounts delete $SA --project=$P   # and its keys with it
```

An organization may forbid keys for service accounts
(`iam.disableServiceAccountKeyCreation`). Then the first version can't be
tried there, and `"host"` matters sooner.

## Name and shipping

**Name: combd** (say "comb-dee"). Like a honeycomb: tiny cells packed tight,
light but very strong. The `d` means daemon, like `celld` and `workerd`.
Picked 2026-10-13, replacing the working name "openworkerd" (too close to
Cloudflare's workerd).

Checked free on 2026-10-13. Grab these before anything goes public:

| Where | Name | Status |
|---|---|---|
| Domain | combd.dev | unregistered (.dev registry RDAP: 404) |
| npm | `combd` | free |
| npm org | `@combd` | could not check from a script, try when creating |
| crates.io | `combd` | free |
| GitHub | `combd` org | free |
| PyPI | `combd` | free (for a future Python SDK) |

Still to do: a USPTO trademark search.

**License: Apache-2.0** (decided 2026-10-13). Same as Wasmtime, celld, and
workerd. Includes a patent grant.

### Shipping through npm

npm can ship a Rust binary. esbuild, Biome, and Turborepo all do it this way:

- `combd`: a tiny package with a short JS launcher. It lists the platform
  packages as `optionalDependencies`.
- `@combd/darwin-arm64`, `@combd/linux-x64`, `@combd/linux-arm64`: each holds
  one prebuilt binary and sets `os` and `cpu`, so npm only downloads the one
  that matches.
- `npx combd dev` just works. No Rust toolchain needed.

npm is a supply-chain target, so publish with care:
- Only from CI, using npm trusted publishing (OIDC) with `--provenance`. No
  long-lived npm tokens.
- 2FA on every maintainer account.
- No `postinstall` scripts. The launcher only picks the right binary.
- Sign the same binaries for GitHub Releases (with attestations), so
  `curl combd.dev/install.sh | sh` and a container image get the exact same
  bytes.

The Rust SDK for writing cells (the `#[cell]` macro and WIT bindings) goes on
crates.io as `combd`.

## Prior art

- **celld** (Deno, now Cloudflare): the storage and coordination design.
- **workerd** (Cloudflare): input and output gates, the Durable Objects model.
- **Erlang/OTP and the BEAM:** reductions, supervisors, let it crash.
- **Lunatic:** an Erlang-style runtime on Wasm. Activity slowed in recent years. Worth reading for
  what worked and what didn't.
- **Golem (Golem Cloud):** durable Wasm workers on a Wasmtime fork, Rust,
  open source. Closest thing to this idea. It makes whole executions durable
  by logging every host call and replaying it. We differ: SQLite state per
  cell, a bucket as the only coordinator, and BEAM-style scheduling. Study it
  closely before building.
- **Spin (Akamai), wasmCloud:** Wasm serving, no Durable Objects.
- **Litestream / LTX:** SQLite replication to a bucket.

## Sources

- Cloudflare blog: https://blog.cloudflare.com/deno-joins-cloudflare/
- Deno blog: https://deno.com/blog/cloudflare
- Simon Willison: https://simonwillison.net/2026/Oct/9/deno-is-joining-cloudflare/
- celld repo: https://github.com/denoland/celld (read at commit 90b4301, 2026-10-07)
- celld guarantees, testing, security docs: `reference/celld/docs/`
- WASI 0.3: https://wasi.dev/releases/wasi-p3
- Fermyon joins Akamai: https://www.fermyon.com/blog/fermyon-joins-akamai

## To look at: Lust (github.com/t3dotgg/lust-lang)

JT (2026-10-28): look at [Lust](https://github.com/t3dotgg/lust-lang) and see whether we
can compile our apps with it; if not, see whether we can help its author
make it so. It might speed the project up a great deal. First steps: what
it compiles to (Wasm we can load, or native), what it needs from a host,
and how far its output is from what combd runs (`modules/*.wasm`, the host
ABI in `docs/src/languages.md`).

## To do: telemetry in the bucket, with our own Parquet writer

JT (2026-10-28), after Ryan Dahl's post on celld's version: one setting
turns on a whole observability stack. celld does it with `CELLD_OTEL=1`
(`reference/celld/docs/telemetry.md`, `crates/celld/telemetry.rs`). Each
node buffers a span per request and a record per log line, then writes a
Parquet file to `telemetry/` in the fleet bucket every 5 minutes or 5 MB.
DuckDB queries the bucket directly, and old files are deleted after 30 days.
`CELLD_OTEL=http://...` sends the same data to an OTLP collector instead.

Ours: `COMBD_TELEMETRY=1`, with the same layout
(`telemetry/<traces|logs>/<node>/<yyyy>/<mm>/<dd>/<hh>/<id>.parquet`), so
the same DuckDB queries work. celld uses the `parquet` crate (59, no arrow).
We write our own instead. Our rows are flat, so the subset we need is small:

- The file is `PAR1`, one row group of column chunks, the footer, the
  footer's length, and `PAR1` again.
- Each column chunk is one data page, v1, PLAIN encoded. Strings that repeat
  (app, process, node, route) also get a dictionary page, with RLE indexes.
  Nullable columns get RLE definition levels.
- The page headers and the footer (FileMetaData: schema, row groups, column
  chunk offsets, min and max stats) are Thrift compact protocol. That's
  varints, zigzag, and field headers, about 150 lines for the encoder.
- Types: INT64 (times in µs, durations, sizes), INT32 (status), BYTE_ARRAY
  with the STRING logical type, BOOLEAN.
- No compression at first (codec UNCOMPRESSED). Dictionaries already shrink
  the repeated strings. Add zstd or gzip later if files get too big.

All of that is maybe 500 lines with its tests. Check it by writing files and
reading them back with DuckDB and pyarrow in a test (skipped if neither is
installed), plus a fixed file checked byte for byte.

What to record: per request, the time, node, org/app/process, object, route,
method, status, duration, queue wait, bytes in and out, forwarded or not,
and the trace and span ids (W3C `traceparent` in, and passed on to outbound
fetches and forwards). Also a cell's log lines, with their span. Telemetry
sheds before requests do, and the node's stats count what it drops.

Later: an OTLP/HTTP sink behind the same setting, for Grafana or Honeycomb,
and alerts as scheduled DuckDB queries.

## For the marketing site: how celld's author pitches it

**Built (2026-12-23):** `site/`, at combd.dev: a home page and a blog,
static files on the fleet as the app `combd/site` (`site/build.mjs`, posts
in `site/posts/*.md`, `.github/workflows/site.yml`, a token for that app
alone). `apps` in the arena's Terraform takes `"@"` for the domain itself.

What changed around us: celld was archived on 2026-12-10 (no more releases;
it's merging into workerd), and workerd runs an experimental cluster over a
bucket. So "nobody else does this" is out, and the race should run again
against today's workerd before the launch post. Articles next: the 11 days
down and the $90 of writes; moving off celld.

JT (2026-10-28): Ryan Dahl's post (@rough__sea, 2026-10-01) is a good
model for how to pitch combd. His words:

> i feel like people do not grok how important celld is.
>
> it's scalable applications of arbitrary complexity. the only dependency is s3.
>
> once you see it, you'll realize there's no point to traditional javascript runtimes in serving applications - only for build processes (eg bundling) and scripting.
>
> the networking and scaleability are deeply rooted not only in the distributed runtime (celld), but in the programming model itself (largely kenton's design)
>
> I wasn't quite sure when I started celld how well this could be made to work, but we've been running it in bigger capacities and getting user reports over the last months. Actually handles load surprisingly well. (any experience in the comments to share?)
>
> because the programming model does not expose the underlying linux system, you can actually think of celld as a distributed operating system - running in user space of linux. it only runs one program / doesn't support multi-tenant, but it has system services like an operating system. it's all about networking - i like to think of it as the practical modern version of plan9 or even erlang beam.

What we can say the same way, since it's true of combd too:

- The only dependency is a bucket. One binary, any S3-compatible store
  that passes `bucket-check`.
- A distributed system in user space. Apps see objects, requests, SQL,
  and sockets, never the machine.

Where combd differs, to lead with:

- Many tenants. celld "only runs one program". combd runs many orgs and
  apps on one fleet, each with its own tokens, domains, and limits.
- Any language that compiles to Wasm, not only JavaScript.
- Every acked write on three machines with D3, and how it's checked (the
  spec, the simulator, the drills), shown with the numbers.

## Before release: a wall that holds when the engine doesn't

JT (2026-10-29), after the V8 Sandbox became a real security boundary
(Samuel Groß, OffensiveCon; https://v8.dev/blog/sandbox). V8's idea:
assume the engine already has a bug that gives an attacker read and write
inside it, and make sure that bug alone can't reach the rest of the
process.

What we took from it (done, 2026-10-29): the guard-page wall tested as V8
tests its sandbox (`aot/src/guard.rs` tests: a fault in the running cell's
reservation traps, any other kills the process, each case seen to fail
against a broken `trap.c` or `fiber.rs`; the reservation's bound checked
when combd builds), and `fuzz-host` rewriting the cell's memory between
calls. Both run in `check.sh`.

What's left is the wall itself. combd's engine is safe Rust, and compiled
cells are generated safe Rust, so its bugs should give wrong answers, not
memory access. But rustc, LLVM, and our unsafe code (`combd-mem`,
`combd-load`, `guard.rs`, `trap.c`, the fibers, about 50 sites) can still
be wrong. Today one process holds every app on the node, their opened
secrets, Postgres passwords, the master key, the bucket's keys, the wire's
key, and the TLS key. A cell that gets out of its sandbox has all of it.

### What one process holds today (mapped 2026-10-29)

- **Keys.** The master key lives in the admin and deploy-sync threads, not
  the loops, but in the same address space. The bucket's keys are copied
  into every loop (`sh.fleet.cfg.s3`), 32 bucket threads, the catalog,
  builds, and the peer store, and `COMBD_S3_SECRET` stays in the
  environment. The TLS key sits in `Shared.tls`, which every loop reads.
- **Tenants mixed on every loop.** One `App` holds every tenant. Objects go
  to loops by a hash of their name, so one loop runs cells of every
  tenant on one heap. Each loop has its own ownership `Core` for all its
  objects. Opened secrets are in `Tenant.environ`, readable by every loop.
- **Node-wide, not per tenant:** leases, heartbeats, the wire, the peer
  store (`peers/peers.log`), `alarms.sqlite`, `catalog.snap` (every
  tenant's sealed secrets), the fsync pool, Postgres pools (threads
  holding passwords), stats.
- **Bucket keys carry no tenant.** `own/<h>`, `obj/<h>/...`,
  `alarm/<h>/...` are a hash of the object's name.
- **Same uid for everything.** Any code running as `combd` can read
  `/etc/combd/*` (the master key, the bucket keys) and, while the process
  is dumpable, `/proc/<pid>/environ` and `/mem`.
- No seccomp or landlock in the code. The systemd unit locks the process
  down well (no new privileges, read-only system, `@system-service`
  syscalls, no W+X memory), but around all tenants at once.

### Found while mapping it

- **Fixed (2026-10-29):** a cell could write WebSocket frames to another
  app's socket, even another org's. A push through a socket process
  (`"ws"` with `"id"` or `"ids"`) found the socket by id alone, and ids are
  a counter per loop. Now a socket is reached only for the object or
  session it belongs to (`ws_frame`), and
  `a_socket_push_reaches_only_its_own_sessions` failed before the fix.
- **Fixed (2026-10-29):** a Postgres pool's URL comes from the tenant's
  vars or secrets, and the node dialed it with no check: `127.0.0.1` (the
  admin port), `169.254.169.254`. Now a fleet's pools reach public and
  private networks but not loopback, link-local, or metadata addresses,
  unless `COMBD_PG_ALLOW` lists them (JT: private networks allowed by
  default, so a database in the VPC needs no setting), resolved once and
  pinned (`hostaddr`), and never a Unix socket. One
  node (`dev`, `serve-apps`) runs the operator's own apps and isn't
  checked.
- **Fixed (2026-10-30):** a fleet could lose an alarm. The index in the
  bucket lets a node find a due alarm of an object nobody runs, and a key
  was deleted as soon as a commit moved the alarm, before that commit was
  acknowledged. A crash then restored the old state with no key, and the
  alarm never fired until a request woke the object. A seal also read the
  alarm mid transaction, and keys were reused, so a delete that timed out
  could remove a later put. `spec/Alarms.tla` models it (five known-bad
  versions fail), and `alarm_keys.rs` holds the rules, with a random test
  that catches each old one.

### The line: cells in the child, everything else in the parent

Cloudflare's design is the model ("Mitigating Spectre and other security
threats", 2020). Each machine runs several copies of the runtime
("cordons"), with tenants grouped by trust. Each copy is locked down before
it loads any code: an empty filesystem, seccomp, and no network but Unix
sockets. A supervisor holds the code and the keys. Proxies end TLS and
carry traffic in and out.

For combd, the child (one per cordon) runs code and keeps files. The
parent proves durability and talks to the world:

| Child (a cordon: one org by default) | Parent (one per node, as today) |
|---|---|
| Event loops, the scheduler, cells (interpreter and compiled builds) | TLS, HTTP parsing, routing by domain |
| Its tenants' SQLite files, fsync, checkpoints | The ownership core, leases, epochs, the output gate |
| Host calls that stay local: `sql`, alarms, `call` and `send` inside the cordon | The bucket, the wire and peers, the peer store |
| Its tenants' opened env vars and secrets, sent by the parent | The catalog, the master key, opening secrets |
| | Postgres pools (passwords), egress |
| | WebSocket connections (frames carried to the child) |
| | Admin, deploys, builds, stats |

Why here: the ownership core, the wire, and the bucket are per node by
design (a node is one owner with one lease). Splitting them per tenant
would mean a node is many owners, with a new spec. Keeping them in the
parent leaves the protocol as it is: to the core, a cordon is a set of
loops, like today's. The output gate stays where the answer leaves, in the
parent, so a child can't answer before a write is safe.

The cost: each request crosses a Unix socket twice, and each commit's WAL
frames cross once, for the parent to send to peers and the bucket. To
measure before deciding it's worth it. Budget: at most 10% on the arena
and million benches at p50, and say what p99 does.

### The child, locked down

In order, after it starts and before it loads any module:

- Started with an empty environment and only its socket pair open. The
  parent reads the bucket's keys and clears them from its own environment
  (`remove_var`), and sets itself non-dumpable (`PR_SET_DUMPABLE=0`), so
  a process with the same uid can't read its memory or environment.
- **landlock** (Linux 5.13 and up; the arena's 6.8 has ABI 4): read and
  write only its cordon's data folder, read only its tenants' unpacked
  bundles and builds. Nothing in `/etc/combd`. With ABI 4, no TCP bind or
  connect at all.
- **seccomp**, an allowlist: memory, futexes, epoll,
  its socket pair, file calls on already-open folders, `mprotect`
  without exec on anything but loading a signed build. No `socket`,
  `connect`, `execve`, `ptrace`, or `process_vm_*`.
- Its own uid per cordon would be stronger still. It needs the parent to
  start with `CAP_SETUID`, so it's a later step, not the first.
- On macOS (`combd dev`), there's no landlock or seccomp: the child runs
  unsandboxed and says so. The wall is a Linux feature.

### What the parent must not trust

V8's lesson again: the new boundary is the messages between child and
parent, and the child is hostile. Every message is checked like a host
call today:

- An object, session, or socket a child names must belong to one of its
  tenants. The parent keeps the map from object to tenant, since bucket
  keys don't carry one.
- A child's WAL frames go only to its own objects' files and segments.
- Sizes and counts are capped, as for cells.
- `fuzz-ipc`: random and malformed messages from a fake child, checked
  like `fuzz-host` (the parent never panics, never touches another
  tenant, never stalls).

### Failure

A child that dies takes only its cordon's cells. Its in-flight requests get
503, as when a cell crashes. Alone, a node's objects reopen from their
files, as after a crash. In a fleet they can't: what ran since the last
seal is in a file and in no entry (the WAL's tail, kept in the child's
memory, is gone), so the core gives up what the child held and claims it
again, as after a crash of the node (`own::Event::Lost`, C4c). The
simulator's `cells` fault checks that.

### Testing it like V8

- A test-only build (`sandbox-testing`) where a cell has a host call that
  reads and writes any address in its process: V8's memory corruption
  API. Tests then try, from inside a child, to read the master key, the
  bucket's keys, another cordon's files and memory, the parent's memory,
  `/etc/combd`, and to open a socket or run a program. Each must fail.
  Each test is seen to pass against a child with its lockdown turned off,
  as with the guard tests.
- `fuzz-ipc` in `check.sh`.

### Steps

1. **Now, small (done, 2026-10-29):** the WebSocket owner check, the
   bucket's keys out of the environment at start (`s3::take_keys`), the
   process non-dumpable on Linux, and the Postgres egress check
   (`pg::Egress`, `COMBD_PG_ALLOW`, `a_fleet_pool_connects_only_where_allowed`;
   `deploys_reach_every_node` fails without the allow list).
2. **The line, in one process.** Loops talk to the parent side only
   through messages: no `Shared`, no `App`, no bucket keys across the
   line. All tests still pass, and the cost is measurable before any
   process exists.
   In pieces, each one green before the next (2026-10-30):
   - S0: benches before anything moves (done: `bench/line/run.sh`,
     `bench/line/results/`). Arena, 8 bots, a ping every 100 ms through
     the match: p50 0.22 ms, p99 0.45 ms. Million, `GET /api/count` from
     10, 100, and 1000 connections: p50 117 us, 1.00 ms, 14.22 ms (p99 232
     us, 1.56 ms, 18.29 ms); 1000 clicking pages, echo p50 151 ms, none
     lost. A laptop with other work on it, so for the budget, run both
     commits back to back.
   - S1: the alarm index (done, see "Found while mapping it").
   - S2: builds fetched where deploys land (`sync_apps`, `deploy_bundle`),
     not in `Both::load_as`, so the engine holds no bucket keys (done:
     the engine gets the builds folder, `http::Config` the `Builds`).
   - S3: what the child shares across its loops in one place (`cells.rs`:
     the fsync pool, the local alarm index; done). Settings stay in
     `http::Config` until the child gets its own over the socket.
   - S4: stats split (done in one process: the cells' counters are
     `cells::Stats`). Once it's a child, it sends its counts before each
     answer, and its health on a timer.
   - S5: an app's code travels as bytes. `App` keeps the Wasm, opened env
     vars move to the child, and a deploy is a message. (Done in one
     process: `App` holds each module's bytes and is no longer generic;
     `cells::Code` holds the loaded programs and each app's env vars, made
     from the `App` at each deploy, before it goes live. The parent keeps
     the env vars too, to send a child that restarts.)
   - S6: sockets as messages (open, gone, lost, frames, broadcast). Bench.
     (Done in one process: `line.rs`, `Down` and `Up`. The cells keep
     their own set of open sockets, told by `SockOpen` and `SockGone`;
     a lost socket and an object's close that went out come down as
     messages, and a session's own close goes up. Broadcast (`"ids"`)
     is the node's already, in `start_call`, which moves with calls in
     S8. The bench waits for S11, when the line is a socket.)
   - S7: Postgres as messages. The parent keeps the handles. (Done in
     one process: `Up::Db` and `Down::Db`, for parked cells and event
     cells alike. The node checks the binding and the pool's callers,
     holds every lease, and gives the cells a handle number; the cells
     keep which object or request owns each handle, and when one has
     sat unused too long.)
   - S8: requests and answers by token, and calls between processes.
     (Done in one process: where the node hands a request to the cells,
     a connection's, a socket's, another loop's or node's, or a call's
     origin becomes `Origin::Token`; its answer goes up as `Up::Answer`.
     A connection that closes cancels its waiting request (`Cancel`).
     A cell's `call` and `send` go up as `Up::Call`; the node routes them
     and keeps the calls' timeouts. The core's requests already carry its
     own token, `Origin::Fleet`.)
   - S9: the fleet. Run and ran (with the committed alarm, for
     `AlarmKeys`, which stays in the parent), seals and images, restores
     and drops. (Done in one process: the node keeps each object's
     activation, alarm keys, held seal, and image (`Owned`); `Ran`,
     `Skipped`, `Seal`/`Sealed`, `Restore`/`Restored`, and `Drop` cross
     the line. Eviction: the cells name idle objects (`Idle`) and the node
     decides. Placement reads the node's own list of objects and which
     hold a beat or a database session (`Anchor`). Beats, local alarms,
     and lost sockets go up as `Submit`. The mailbox is checked at the
     cells' door: in a fleet, a core's request that's refused there runs
     as a 503 that changed nothing.)
   - S10: the child side moves into `cells.rs`, its messages into
     `line.rs`, and `check.sh` greps that nothing else crosses. (Each
     loop is two structs now: `Loop`, the node's, holds `CellLoop`, the
     cells'. Each side queues what it sends, and the loop hands it over
     between turns (`exchange`), never inside the other's turn, as a
     socket will. The cells know the node's memory pressure and disk by
     `Health`. `check.sh` fails if `impl CellLoop` reaches `Shared`
     past the cells' own state and settings, or names a node's origin.)
   - S11: every message encoded and decoded as it will be on the socket.
     Bench against S0. (Done: `line.rs` encodes each message by hand,
     and decoding never panics or trusts a length (a test feeds it cut,
     padded, and mangled messages). Bench, back to back with S0
     (`bench/line/results/2026-10-30-s11.txt`): million's page was 16%
     slower at 1000 connections, because a round's answers waited on the
     line until it ended, out of cache by then. Handed over every 32
     slices (`LINE_BATCH`): at 1000 connections, p50 13.91 ms against
     13.70 for the page (+1.5%) and 13.63 against 13.55 for
     `/api/count`, within the noise; the arena's pings and million's
     clicks unchanged.)

   Where things land: the local (D1) fsync gate stays with the child,
   next to its files. The fleet's output gate stays in the parent, where
   the answer leaves. Only the child loads programs.
3. **The child process,** over a socket pair. Measure against the budget.

   In pieces, each one green before the next:
   - C1: what the cells still read from the node's memory comes as
     messages. Their settings (`Down::Start`), and each deploy: the
     `App` as bytes, its programs loaded by the cells, which answer
     whether it loaded (`Down::Deploy`, `Up::Deployed`). A deploy goes
     live only once the cells say so; the admin API waits for that.
     (Done in one process: the cells get `cells::Settings` and their
     `Cells`, never `Shared` or `Live`, and start with nothing; each loop
     sends its cells every deploy, the first included, as
     `app::ForCells`: the programs they don't have yet, and the process
     and app tables. A request for a process they don't have gets 500.
     The node still loads a deploy first, to check it (`load_code`);
     asking the child instead is C4's, with `Up::Deployed`.)
   - C2: stats as messages: the cells' counts (`cells::Stats`) go up on
     a timer, and the stats page adds them in (S4's second half). (Done:
     not on a timer: the stats page asks (`Down::Stats`) and answers
     when the counts come (`Up::Stats`), so they're never stale. The
     node counts a fleet's evictions and alarms fired itself.)
   - C3: the cells get a loop of their own, on a thread, and each node
     loop talks to its cells' loop over a Unix socket pair, framed. Both
     ways in one process, so tests reach both. (Done: `line::End`, and
     `CellLoop::run`, with its own poll; fsyncs report to the cells. A
     bug the bench found: a socket that never empties under steady load
     kept every byte ever sent, and a 1 GB node ran out in seconds
     (`the_line_keeps_order_and_lets_go_of_what_it_sent`). Natively, on
     many cores, no slower (69,000 page requests a second against
     67,000). In the bench's container, `--cpus=1`, much worse: 47,000
     against 74,000 for the page, p99 61 ms against 17. That limit is a
     quota of one CPU's time, not one CPU: two busy threads spend a
     period's quota on two CPUs in half of it, then wait out the rest. A
     1 vCPU droplet is one CPU (`PIN=1` in `bench/click/run.sh` now); a
     container with a CPU limit, Kubernetes's included, is a quota.
     Pinned, with a copy that was quadratic fixed (27% of the time:
     `End::flush` moved the unsent rest on every short write), the whole
     bench back to back with S0 (`bench/line/results/2026-10-30-c3.txt`),
     p50: the page +30% at 10 connections, +20% at 100, +15% at 1000;
     `/api/count` +27%, +3%, +13%; the arena's pings +18% (0.23 ms);
     million's clicks the same. At 10 connections each request waits on
     two thread switches, and on one CPU no line between two processes
     avoids them: under 10% there isn't likely on a 1 vCPU node.)
   - C4: the child process. `combd cells`, started with an empty
     environment and only its socket pairs; settings and deploys come
     over them. A child that dies: its requests in flight get 503, it
     starts again, and gets the deploys again (C4c says what becomes of
     its objects). In pieces:
     - C4a (done): `cells::spawn` and `combd cells`. The child gets a
       control socket as stdin, its loops' sockets over it
       (`SCM_RIGHTS`), then a `line::Start`: the parent's build (a hash
       of the binary; on Linux the child is `/proc/self/exe`, the binary
       running even after an update replaced its file), the engine
       (`Engine::child`), and the settings. `COMBD_CELLS=threads` keeps
       them on threads, as the tests do (their binary is the test
       runner); `tests/child.rs` runs the built binary. A child that
       died stopped the node then (until C4c).
     - C4b (done): the parent loads no program. `cells::start` makes a
       `Link` first, and a deploy's check (`Link::check`, `line::Ctl`)
       goes to the cells, which load programs once each (`Progs`) for
       their loops and their checks alike. With threads (tests), the
       cells run the same code on threads here, from the same `Start`, so
       `Live` holds only the `App` and the node is engine-free. A deploy
       reaches all three test nodes in 31 to 59 ms, against 22 to 26
       before (the cells' check). `check.sh` fails if `http.rs` loads a
       program. Two tests fixed that read too soon on a loaded machine
       (`a_full_node_refuses_at_tcp`, `stats_count_each_process_time`).
     - C4c (done, 2026-10-31): a child that dies starts again, and the
       node goes on. JT asked for it before cordons. `http::keep_cells`
       waits on the cells (`cells::Link::wait`) and starts them again
       (`Link::again`), each loop getting its new line (`Msg::Cells`).
       One that dies again within 30 s of its start waits longer each
       time (100 ms doubling, up to 30 s). A loop that finds its line
       closed, or broken (what doesn't decode, more than `MAX_UP`), stops
       the cells (`Link::kill`, only the start of them it talked to, so a
       late loop can't kill new ones). `Loop::cells_down` answers 503 for
       every token, lets go of database handles (a lease that comes back
       later, for cells now gone, goes straight back: `inst`), `call`s,
       `Behind`, and anchors, and closes `ws` sessions with 1012 (their
       state was the child's). Object WebSockets stay: `cells_up` sends
       the new cells every `SockOpen` again, with the app, the health,
       and the files to drop. While there are none, what needs cells gets
       503 at once (`submit`, `no_cells`), and the stats page has the
       node's counts. In a fleet, the files can't be trusted: the WAL's
       tail since the last seal (`Db::tail`) was the child's memory, so
       what ran since is in a file and in no entry. `own::Event::Lost`
       gives up every object served or being restored, as `drop_obj`
       does (in hand: `Failed`; waiting: `NotRun`), and the next request
       claims it again: a new epoch, fenced, from the peers' tails and
       the bucket, as after a node's crash, which the specs cover (any
       process may claim at any time). A fetch for a restore given up is
       for nobody (`Core::wants_restore`). The simulator's `cells` fault:
       now and then a process's executor dies and its core goes on, its
       data and every answer it hadn't sent gone (answers carry the
       executor's generation), answers taking 0 to 3 ms. 600 runs and 300
       with moves, splits, beats, a lost disk and a lost node: no
       problem. A core that ignores `Lost` (`ignore_lost`) is caught, and
       one that forgets restores in flight never takes a write again (the
       probe). Found on the way: executor answers that overtook each
       other let a read's answer show a write not yet sealed (seed 8);
       the line keeps order, so the simulator does too, and the core
       relies on it. And on macOS a restarted child's lines read as
       closed at once: its sockets, sent with `SCM_RIGHTS` and closed in
       the parent, were only in flight when another socket closed (the
       old control socket), and the kernel flushed them. The parent
       keeps them now until the child says it has them. Tests:
       `cells_that_die_start_again`, `a_session_closes_when_its_cells_die`,
       `a_fleet_node_whose_cells_die_loses_no_write` (fails, hung,
       without `Lost`), `a_cells_process_that_dies_is_started_again`
       (SIGKILL, the built binary, Linux locked too), and fuzz-ipc checks
       that junk closes only the line it came on.
   - C5 (done, 2026-10-31): bench against S0, back to back, million's
     server pinned to one CPU (`bench/line/results/2026-10-31-c5.txt`,
     S0, child, child, S0, each pair averaged). Arena (native, many
     cores): ping p50 0.22 ms both, p99 0.44 to 0.40. Million,
     `GET /api/count`, p50 at 10, 100, and 1000 connections: 116 us to
     153 (+32%), 1.00 ms to 1.06 (+5%), 13.3 ms to 14.9 (+11%); p99 303
     us to 426, 1.92 ms to 1.93, 19.3 ms to 21.7. `GET /` (the page):
     81 us to 107 (+32%), 1.00 ms to 1.41 (+40%), 13.6 ms to 17.6 (+29%);
     p99 226 us to 319, 1.71 ms to 2.51, 20.1 ms to 27.9. 1000 clicking
     pages: echo p50 151 ms both, none lost. So on one CPU it's over the
     10% budget, about what threads cost (C3), the page a little worse:
     each request is two switches between processes on the one CPU. Per
     the decision, it gets faster before it ships: profile first (where
     the page's extra goes: its body crosses twice).
   - C6, faster (2026-10-31). perf on the pinned CPU (`perf record -C 0`
     from a privileged container beside the server), S0 against the
     child, 20 s of wrk:
     - `GET /api/count`, 10 connections: S0 makes 1,200 context switches
       a second, the child 53,000 (one a request: the node and the cells
       take turns on the one CPU). CPU a request 14.5 us to 19.8: 2 us in
       user code (encode, decode, copies), 2.6 in the kernel (the line's
       reads and writes, epoll, the switches). No one hot spot.
     - `GET /`, 100 connections: 7,000 switches a second (batched), but
       3.6 us more a request: the 8 KB page crossing. The node's line
       read was a fresh buffer each round (past glibc's mmap threshold, a
       new mapping: page faults and zeroing, 2%), a copy of every byte
       through a 64 KB buffer on the stack, and a UTF-8 check of a body
       it only writes out (1.9%).
     - Now: reads go straight into the line's buffer, which keeps its
       room (two buffers, swapped: `take_whole`, `recycle`); one read a
       round (a short read means the socket is empty, and mio's edge
       wakes the loop for what comes next) instead of one more to hear
       it would block, but read to the end when the wake-up says the
       other end closed (a message and the close in one edge: else a
       child outlives its node; `a_close_right_after_a_message_is_heard`); an answer for a connection goes out as bytes, only
       its header lines checked as text. The page at 100 connections:
       71,200 requests a second to 89,500 (S0 95,800), p50 1.38 ms to 1.08
       (S0 0.98). Count at 10: 147 us to 138 (S0 about 113). What's left
       at low concurrency is the switch between processes itself, one a
       request on one CPU, which no transport removes.
     - The whole bench again, back to back (`2026-10-31-c6.txt`), p50
       against S0, each pair averaged, C5's in brackets. `/api/count` at
       10, 100, 1000 connections: +24% (+32), +3% (+5), +10% (+11). The
       page: +25% (+32), +13% (+40), -4% (+29). p99, count: +54%, +5%,
       +12%; page: +16%, +9%, -14%. Clicks: echo p50 151 ms, none lost.
       Arena pings (native): 0.22 ms against 0.19, though S0 alone has
       ranged 0.18 to 0.24 over the day's runs. Over budget still: low
       concurrency on one CPU (a switch a request), and the page at 100.
4. **The lockdown** and its V8-style tests, and `fuzz-ipc`.
   - L1: `combd/wall`, a crate of its own for the `unsafe` (as combd-mem
     and combd-load), with no crate but libc (JT: stay light on
     dependencies; take what's needed from the landlock and seccompiler
     projects, not the crates). Written from the kernel's headers.
     `lock(Walls { rw, ro, exec })`: no new privileges, then landlock
     (every right the kernel knows held back; `rw` and `ro` folders
     given theirs; with ABI 4 no TCP bind or connect; with ABI 6 no
     abstract Unix sockets and no signals out), then a seccomp allowlist
     on every thread (`TSYNC`). Off the list kills the process
     (`SIGSYS`), loud, not a quiet error; `clone3` answers `ENOSYS`
     (its flags are behind a pointer) and glibc falls back to `clone`,
     which must have `CLONE_THREAD`; `prctl` only names things; `ioctl`
     only `FIONBIO`, `FIOCLEX`, `FIONCLEX`; `tgkill` only to itself; no
     `PROT_EXEC` in `mmap` or `mprotect` unless `exec`. It refuses a
     process with more than one thread (landlock holds the thread that
     asks and the ones it starts after).
   - L2: the child locks before it makes its engine: rw its objects'
     folder, ro `COMBD_AOT_DIR` and a fleet's builds, `exec` for any
     engine but the interpreter (compiled builds are `dlopen`ed).
     `COMBD_LOCKDOWN=off` runs it without (a kernel with no landlock);
     missing walls are otherwise an error. The node says when the child
     died of `SIGSYS`.
   - L3: the walls tested as V8 tests its sandbox (`combd/wall/tests`,
     its own main: each case a process locked as the cells are). 25
     cases: its folders read and written, a given file read but not
     written, a memfd image mapped, a thread started; and refused (by
     landlock) builds written, a file beside the data, `/etc`, the
     parent's `environ`, the same from a thread; and killed (by seccomp)
     a TCP connect, any socket, running a program, `fork`, `ptrace`,
     `process_vm_readv`, signalling the parent, memory made executable
     at once or later (allowed with `exec`), a second lockdown, moving a
     file. Each case also gets through with no walls. On Linux in Docker
     (kernel 7.0, landlock ABI 8, under Docker's own seccomp profile):
     all pass. `check.sh` runs them, and `tests/child.rs`, in Docker.
   - L4: the allowlist from `strace -f` of the cells' process (lockdown
     off) under plain objects coming and going, the arena with 8 bots,
     and million compiled with 50 clicking pages: 43 calls, all on the
     list once `fchown` was added (SQLite, as root, gives a new `-wal` its
     database's owner). Then trimmed what nothing uses (`dup`, `rename`,
     `getdents64`, `sendmsg`, `poll`, ...) and kept what a rare path needs
     (`abort`'s `tgkill`, a guard page's `rt_sigreturn`, SQLite's busy
     sleep and `faccessat`, `mremap` for a big `realloc`). The same three
     workloads locked: nothing killed. On x86-64 (the droplets,
     2026-11-12) a node says `cells locked down: landlock 4 and seccomp`,
     once its systemd unit lets it (`SystemCallFilter=@system-service
     @sandbox`: `@system-service` has neither landlock nor seccomp).
   - L5: `fuzz-ipc` (`combd fuzz-ipc N [seed [fleet]]`, in `check.sh`):
     a node whose cells are fake, sent messages built from what it said
     (tokens, names, sockets, calls, requests, activations) or made up,
     while clients ask it for things; a fleet of one on the bucket too.
     Even seeds start with no app (a fleet node before its first
     deploy). Found and fixed: a message naming a process past the app's
     (`Call`'s `from`, `Db`'s `proc`) panicked the loop, and so did a
     socket's `send` to a process with no app yet (`apply_ws` asks
     `start_call` for the object's process, which is 0 when there are
     none): `start_call` and `db_ask` now check the process themselves,
     for every caller. A fleet's message to a node in none (`Sealed`,
     `Ran`, ...) panicked on the missing fleet: dropped with a line. And,
     reading the handlers, `submit` indexed past the processes for a
     session with no app. Since: 160,000 messages over 8 seeds alone and
     60,000 in a fleet, no panic, and junk on one line stops only its
     loop. The node's check, bounded at 500 ms: 4 to 11 ms worst on a
     quiet machine, up to 440 ms with this one at load 7 and a flood of
     `call`s (real work for the node, each). For step 5: what a cordon
     may name (its tenants' objects, sockets, Postgres handles,
     `Submit`'s object) is checked with cordons, as today one process
     holds every tenant; and `Behind(true)`, which stops the node taking
     connections, must stop only its cordon's share, or one cordon could
     say it forever.
   - The child is non-dumpable too (`main` does it for every combd
     process), so `tests/child.rs` can't read its `environ`: it checks
     that it can't, or, for a reader that may trace anyone, that it's
     empty. The cells' side reads three experiment knobs from the
     environment (`COMBD_CPU_LIMIT_TICKS`, `COMBD_NO_YIELD`,
     `COMBD_EXPERIMENT_NO_FSYNC`), which a child, with none, ignores.
   - Found on the way: the child would have had read and write on the
     whole data folder, which holds the node's `catalog.snap` (loaded at
     start) and `peers/peers.log` (its durability state). A hostile child
     could rewrite them and the node would trust them after a restart.
     Objects now live in `data/objects/` (`store::objects_dir`), and a
     node moves what it kept at the top into it when it starts (each a
     rename, so a crash part way is finished by the next start; a name in
     both places is an error, not a guess). It also ends a clash: an org
     named `apps`, `scratch`, `peers`, or `builds` had its objects in the
     node's folders of those names. Left there by the move: such an org's
     old files (pre-release, none known).
   - Seen on the way, and not a bug: with `COMBD_IDLE_MS=2000`, million's
     clicking pages lose echoes (50 pages, 30 s: S0 lost 31, 10, 8; cells
     on threads 6, 11; in a child 1 to 14), and at 30 or 60 s none. Every
     run that lost some evicted chunks (10 to 35), and runs with none
     evicted lost none. A chunk keeps its watchers in memory, and they
     renew every 20 s: idle 2 s, a quiet chunk leaves memory between
     renewals and forgets them. At the default idle a watched chunk hears
     from each watcher every 20 s and stays.
   - Step 5 must keep builds out of every cordon's `rw` (a planted `.so`
     loaded by another cordon would cross the wall): today they're
     `data/builds`, beside `objects/`, so they are.
5. **Cordons: deferred** (JT, 2026-10-31). With one company on a fleet,
   a cordon per org changes nothing (one org, one process, as now), and
   the walls that matter to it are up: the keys, TLS, the bucket, and
   Postgres passwords are out of the process that runs code. Cordons pay
   off for a host of many tenants, or (per app) to keep one app's
   compromised dependency from another app's secrets and objects. Built
   when someone needs that. `security.md` says what holds until then:
   one cells' process for every app on a node.
   How, when it's built (worked out 2026-10-31):
   - The policy is a hook beside `policy::home`: `policy::cordon(org,
     app) -> String`, the key of the process an app's cells run in. The
     default and the config (`COMBD_CORDONS`) decide per app, per org, or
     in groups, as Cloudflare groups by trust. Environments, when built,
     are part of the app's key.
   - A cordon is a child with a cell loop for each of the node's loops
     (loop i talks to loop i of each), so `owner()` is unchanged. It
     starts when its first app is checked, and the loops pick up a new
     cordon's lines before a new `App`.
   - It's sent only its apps' programs, processes, and env vars: others'
     keep their slot (an empty program, a retired process with no name,
     an app with no name), so indices match on both sides
     (`App::for_cordon`; `cells::Code` holds `Option` programs).
   - Walls: read and write only its apps' folders (`objects/<org>/<app>`;
     the node makes them first), and each app's alarm index in its own
     folder (`store::split_alarms` moves the shared one).
   - The node routes each message by the name's org and app, or the
     process's tenant, and checks every message a cordon sends: names,
     processes, tokens, calls, and database handles must be its own
     apps' (a handle also its own app's: today the cells side checks
     that, not the node). Another's is dropped, logged, and counted.
   - Behind per cordon: a cordon behind gets its new sockets refused
     (503); the node stops listening only when all are.
   - A cordon's fsync threads start as needed, so an idle one is cheap.
   - `fuzz-ipc` with two cordons: the hostile one replays the other's
     names, tokens, and handles, and the honest one's clients must only
     ever get its own answers.
   - Spectre: Cloudflare (2020) takes away precise timers and moves a
     Worker that looks like an attack to a process of its own. Look at
     what our clocks give a cell.

### Decided (JT, 2026-10-29)

- Cordons come from config, and the default is one per org.
- A node with one tenant runs its cells in a child too, so the keys stay
  out of the process that runs code.
- The budget is 10% at p50 on the arena and million benches, with p99
  reported. Over it, we make it faster before it ships.
- (2026-10-31) Restated: 10% at p50 at 100 connections or more, or on 2
  CPUs or more. One CPU at 10 connections pays one process switch a
  request (about 25 us, +24% at p50, C6), which no transport removes: the
  price of keeping the keys out of the process that runs code. Shown as
  is in the docs.

A bug bounty (V8's VRP) waits until someone backs the project.
