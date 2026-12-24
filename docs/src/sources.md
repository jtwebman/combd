# Sources

A source subscribes to a broker you already run, Redis or Postgres, and
hands each message to a process of the app, its consumer. It needs no
request to start, and in a fleet it runs on one node, and on another if that
one dies.

```toml
[http.worker]                    # no routes: only its source calls it
module = "worker"

[pool.cache]
module = "combd:redis"
url = "$REDIS_URL"
max = 10
callers = ["api"]

[durable.orders]                 # a stream: done at least once
module = "combd:source"
pool = "cache"
stream = "orders"
consumer = "worker"

[durable.news]                   # channels: at most once
module = "combd:source"
pool = "cache"
channels = ["news"]
patterns = ["news.*"]
consumer = "worker"
```

| Setting | Default | What it does |
|---|---|---|
| `pool` | required | The app's [Redis](redis.md) or [Postgres](postgres.md) pool to connect through. |
| `consumer` | required | The process that gets the messages: an http one, or a durable one with `id`. |
| `id` | none | Which object of a durable consumer gets them. |
| `channels` | none | Channels to hear: Redis `SUBSCRIBE`, or Postgres `LISTEN`. Up to 100. |
| `patterns` | none | Redis `PSUBSCRIBE`. Up to 100. |
| `stream` | none | A Redis Stream to read, in place of channels. |
| `group` | the source's name | The stream's consumer group. |
| `max_concurrency` | 10 | Calls at once, up to 250. |

It also takes a durable object's [placement](fleet.md). Neither the pool nor
the consumer has to list it in `callers`.

A source keeps one of the pool's connections for as long as it runs, and it
counts in the pool's `max`. An app has at most 20 sources.

## What the consumer gets

A `SOURCE` request for each message:

```json
{"source": "orders", "id": "1766560000000-0", "attempts": 1, "fields": {"sku": "a1"}}
{"source": "news", "channel": "news.eu", "pattern": "news.*", "message": "hello"}
{"source": "news", "missed": true}
```

```rust
("SOURCE", _) => {
    let m = req.json();
    if m["missed"] == true {
        reload();                          // look again at what the messages are about
    } else {
        handle(&m["message"]);
    }
    Response::text(200, "")
}
```

A value that isn't text is `{"b64": "..."}`. Nothing else can send a `SOURCE`
request: not a client, whatever the routes, nor another process.

With `max_concurrency = 1`, messages go one at a time, in the order they came,
except those that failed and come again, and around a reconnect or a move.

## Streams: at least once

combd acknowledges a message to Redis (`XACK`) only once the consumer
answered with a 2xx. After any other answer, a crash, no answer in time, or
the death of the node, **it comes again**, 5 to 10 seconds after the consumer's
`timeout_ms` would have run out. So make the work safe to repeat; the `id` is
the same each time.

- **It comes again until it's done.** Redis has no dead letters. `attempts`
  says how often it came: to give up on one, put it elsewhere and answer 2xx.
- When `max_concurrency` calls are at work, combd stops reading, and the rest
  waits in Redis. While the consumer fails, it reads less often, down to once
  in 10 seconds.
- A message over 1 MB (as JSON) comes with `"too_big": true` and no `fields`.
  Read it by its `id` through the pool, or answer 2xx to be rid of it.
- If the group isn't there, combd makes it, from the start of the stream. To
  start elsewhere, make it first (`XGROUP CREATE`). Two sources with one
  group share its messages, in two apps too.
- combd never trims the stream. That's for whoever writes to it
  (`XADD ... MAXLEN`).
- If a message has the same field twice, the last one counts.

It needs Redis 6.2 or newer.

## Channels: at most once, and you're told of gaps

Redis and Postgres send a channel's message once, to whoever is connected,
and keep nothing. **So messages can be lost**: while combd reconnects, while
the source moves to another node, when a call fails, and when more than 1,000
messages (or 8 MB) wait for the consumer, or one is over 1 MB.

After any of these the consumer gets `{"missed": true}`: it may have missed
some, so it should look again at whatever the messages are about. It comes

- each time the source connects, **the first time too**, once it's
  subscribed. So a consumer that loads what it needs on `missed` needs no
  other start;
- until the consumer answers it with a 2xx, and at most once a second. Several
  gaps may come as one.

If you can't afford to lose a message, use a stream, or in Postgres write a row
in a table and `NOTIFY` that it's there.

A Postgres channel is named exactly as you write it. `NOTIFY News` without
quotes goes to `news`. `LISTEN` needs a real connection: a pooler that shares
them between transactions (PgBouncer's transaction mode) breaks it.

## In a fleet

One node reads for each source. It has to prove every few seconds that the
source's object is still its own, and each proof is good for one lease
(`COMBD_LEASE_MS`, 10 seconds).

- When a node dies, another takes over once its lease has run out, and
  usually a few seconds after.
- **Two nodes can read at once, for up to a lease**, when one is cut off from
  the fleet but not from the broker. Then a stream's messages are shared
  between them, and a channel's may come twice. The calls already at work
  when the time runs out are finished.

If the broker is down, or refuses the password, combd tries again after 1
second, then 2, up to every 30, and the log says why. The rest of the app
goes on.
