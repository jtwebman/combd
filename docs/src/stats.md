# Stats and monitoring

## `/_combd/stats`

Every node answers `GET /_combd/stats` on its main port with what it's
doing, as JSON. It isn't behind a token, so anyone who can reach the port
can read it. Counters count up from the node's start. The rest are now.

```sh
curl -s https://n0.arena.combd.dev/_combd/stats
```

**Objects**

| Field | What it is |
|---|---|
| `objects_live` | Durable objects in memory now. |
| `objects_opened` | Objects started or brought back from storage. |
| `evictions` | Objects that left memory, idle or squeezed. |
| `alarms_fired`, `alarms_failed` | Alarms that ran, and ones whose handler crashed. |
| `forwarded` | Requests sent to another loop or node that owns their object. |
| `mailbox_refused` | Requests refused because a mailbox was full, `503 overloaded`. |
| `batched` | Requests that ran in a `handle_batch` batch. |

**Writes (D1)**

| Field | What it is |
|---|---|
| `commits` | Commits that wrote something. |
| `fsyncs` | The fsyncs that made them durable. Far fewer than `commits` means the group commit is working. |
| `checkpoints` | WAL checkpoints. |
| `fsyncs_slow`, `fsync_max_us` | fsyncs of 10 ms or more, and the slowest, in µs. |

**A fleet**

| Field | What it is |
|---|---|
| `peer_acks` | Writes acknowledged by peers, for D3. |
| `bucket_acks` | Writes acknowledged by the bucket, for D2. |
| `uploads` | Segments sent to the bucket, retries too. |
| `fences` | Takeovers that fenced an older owner. |
| `fence_waits` | Fences told to wait out a peer's promise, when a read lease held off a takeover. |
| `tail_entries` | Entries recovered from peers in takeovers. |
| `lease_reads` | Reads answered under a read lease, with no round. |
| `gc_deleted` | Bucket keys deleted by compaction. |
| `moves` | Objects handed to another node by placement. |

**WebSockets and sessions**

| Field | What it is |
|---|---|
| `sockets_open` | WebSockets open now. |
| `ws_messages` | Messages in from them. |
| `ws_frames`, `ws_flushes` | Frames sent, and the writes that sent them. A socket's frames can share one write. |
| `ws_handoffs` | Handshakes one loop took and handed to the loop of their object. |
| `sessions_live` | `ws` sessions now. |
| `sessions_hibernated` | Of those, asleep. |
| `sessions_woken` | Times a session woke. |
| `sessions_ready` | Sleeping sessions with work, waiting for room under `COMBD_MAX_AWAKE`. |
| `sessions_waited` | Times one had to wait. |

**Connections and memory**

| Field | What it is |
|---|---|
| `conns_open` | Connections open now. |
| `conns_refused` | Connections accepted, then refused for being full or over `COMBD_MAX_CONNS`. |
| `tls_handshakes` | TLS handshakes done on the main port. |
| `tls_pq` | Those with [post-quantum key exchange](fleet.md#post-quantum-key-exchange). |
| `tcp_refusing` | 1 while the node is full and not listening. |
| `accept_failed` | Connections `accept` failed on, out of files. |
| `memory_used` | The node's memory, by its own count. With a cgroup, what the cgroup is charged, less file cache it would give back. |
| `memory_budget` | Its budget, `COMBD_MEMORY_BUDGET` or what it found. |
| `machine_available` | What the machine can still hand out without swapping. |
| `heap_in_use` | Bytes the allocator has handed out. glibc only, 0 elsewhere. |
| `pressure` | 0 fine, 1 reclaiming, 2 refusing. See [Overload](overload.md). |
| `disk_low` | 1 while the data disk is too full for new objects. |

**Event cells, and the rest**

| Field | What it is |
|---|---|
| `ev_instances`, `ev_requests` | Event-cell instances started, and the requests they took. |
| `cpu_waiting`, `cpu_running`, `cpu_jobs` | [CPU workers'](processes.md#cpu-workers) jobs in line and running now, and how many have ended. |
| `sources_down` | [Sources](sources.md) that should read on this node and can't now. The node's log says why. |
| `cells_restarts` | Times the cells' process died and the node started another ([Security](security.md#the-cells-own-process)). The cells' own counts, such as `objects_live`, `commits`, and the sessions', start over then. |
| `procs` | Per `org/app/process`: `cpu_us`, its cells' run time with host calls, `slices`, and `engine`, `compiled` or `interpreted`. |
| `node` | This node's number in a fleet, `null` on one node. |
| `version` | The combd version, `dev` for a build with none set. |

Watch these first: `pressure`, `tcp_refusing`, `sessions_ready`,
`mailbox_refused`, `conns_refused`, and `disk_low`. Any of them above 0
means the node is turning work away. `cells_restarts` above 0 means the
cells' process died: the node's log says why. `sources_down` that stays above 0
means an app gets no messages: its broker is down, or refuses it.

## `/v1/nodes`

On a fleet's admin API, `GET /v1/nodes`, with a `*/*:read` token, asks
every node in `COMBD_PUBLIC_URLS` for its `/_combd/stats` at once, 3 s
each at most.

```sh
curl -s -H "authorization: Bearer $COMBD_TOKEN" https://n0.arena.combd.dev:9443/v1/nodes
```

```json
{"nodes": [
  {"node": 0, "url": "https://n0.arena.combd.dev", "stats": {"objects_live": 65, "...": "..."}},
  {"node": 1, "url": "https://n1.arena.combd.dev", "error": "..."}
]}
```

A node that doesn't answer says why, and the rest still come.

## The panel

`GET /` on the admin port is the panel. Given a token, it shows
`/v1/nodes` and `/v1/deploys` as a page: every node, where each process's
CPU goes, and deploys waiting for builds.

## Logs

combd logs to stdout and stderr, the journal under systemd.
A cell that crashes is logged with the reason and the tail of what it
printed, so a Rust panic's message shows up beside it:

```text
object "acme/shop/cart/42" trapped: unreachable (panicked at src/lib.rs:12: ...)
```

### What apps print

What an app writes to stdout or stderr goes to the same log as it runs, a
line at a time, with its org, app, and process:

```text
app       acme/shop/web: order 42 paid
```

- Every line an app prints starts that way, so none can pass for one of
  combd's. Colors are left out, and other control characters are written
  out, like `\u{1b}`.
- A line over 16 KB goes in pieces, each marked the same way.
- An app may print 256 KB a second on each node, and 2 MB at once after a
  quiet time. Past that its lines are dropped, and combd says how many:

```text
combd     acme/shop: 1204 lines it printed were dropped: over 256 KB a second
```

- Anyone who can read the node's log can read what every app on it prints.
  Don't print secrets.
- A Rust app needs the `wasm32-wasip1` target, which `combd new` sets. See
  [The Rust SDK](rust-sdk.md).

## From outside

`GET /_combd/ping` answers `{}` and is cheap. The arena's scripts wait on
it to know a node is up.

## Alerts

`combd watch` tells you when a node is down. Run it every minute on each
node, from cron, with the node's own environment. It asks the next node
for `/_combd/ping` (the node after its own in `COMBD_PUBLIC_URLS`; a node
alone asks itself). So every node is watched by another, and a combd that
can't start is seen too.

- Three misses in a row, and it says the node is down.
- It says so again every hour while the node stays down.
- It says when the node answers again.

It also reads the TLS certificate the node serves there, checked as a
browser would check it:

- 21 days before it ends, it says so, and again every day.
- At 7 days it says so at once, marked urgent, and again every day, past
  its end too.
- It says when a new certificate is there.

Automatic renewal should have replaced a 90-day certificate by 30 days
before its end, so an alert at 21 means that failed. A `http://` URL in
`COMBD_PUBLIC_URLS` has no certificate to check.

Where alerts go is a file, named by `COMBD_ALERTS`, one place a line. It
holds keys, so keep it mode 600.

```text
# /etc/combd/alerts
forwardemail <api key> alerts@example.com you@example.com
slack https://hooks.slack.com/services/<...>
pagerduty <routing key>
webhook https://example.com/hook
```

| Line | Where it goes |
|---|---|
| `forwardemail <api key> <from> <to>` | An email through [Forward Email](https://forwardemail.net). `from` must be an alias of a domain set up there for sending. |
| `slack <webhook url>` | A Slack channel, by an incoming webhook. |
| `pagerduty <routing key>` | A PagerDuty incident (Events API v2). It opens when the node goes down and closes when it's back. A certificate near its end is a `warning`, and at 7 days an incident of its own, `critical`. |
| `webhook <url>` | A POST of `{"key", "state", "severity", "subject", "text"}` as JSON. `state` is `down`, or `up` once it's over. `severity` is `critical`, or `warning` for a certificate with more than 7 days left. `key` is the same for both, and a certificate's has `certificate` in it. |

`combd watch test` sends a test alert to every line and says which ones
failed. Run it once after you write the file.

The cron line, as the arena's nodes have it:

```text
* * * * * root [ -s /etc/combd/alerts ] && { set -a; . /etc/combd/env; set +a; COMBD_ALERTS=/etc/combd/alerts /opt/combd/current/combd/target/release/combd watch 2>&1 | logger -t combd-watch; }
```

It keeps what it knows in `COMBD_DATA/watch` and `COMBD_DATA/watch-cert`.
Without `COMBD_ALERTS` it does nothing.

If every machine is off at once, no node is left to say so. For that,
point an outside checker at `/_combd/ping` as well.
