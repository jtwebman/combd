# Sources

A source subscribes to a broker you already have, Redis, Postgres, or Google
Pub/Sub, and hands each message to a process of the app, its consumer. It needs
no request to start, and in a fleet it runs on one node, and on another if that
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

[durable.sales]                  # Google Pub/Sub: done at least once
module = "combd:source"
subscription = "projects/acme/subscriptions/sales"
key = "$GOOGLE_KEY"
consumer = "worker"
```

| Setting | Default | What it does |
|---|---|---|
| `pool` | required, but for Google | The app's [Redis](redis.md) or [Postgres](postgres.md) pool to connect through. |
| `consumer` | required | The process that gets the messages: an http one, or a durable one with `id`. |
| `id` | none | Which object of a durable consumer gets them. |
| `channels` | none | Channels to hear: Redis `SUBSCRIBE`, or Postgres `LISTEN`. Up to 100. |
| `patterns` | none | Redis `PSUBSCRIBE`. Up to 100. |
| `stream` | none | A Redis Stream to read, in place of channels. |
| `group` | the source's name | The stream's consumer group. |
| `subscription` | none | A [Google Pub/Sub](#google-pubsub) subscription to read, in place of channels. |
| `key` | none | The key that opens it, from the app's `[secrets]`. |
| `max_concurrency` | 10 | Calls at once, up to 250. |

It also takes a durable object's [placement](fleet.md). Neither the pool nor
the consumer has to list it in `callers`.

With a pool, a source keeps one of its connections for as long as it runs, and
it counts in the pool's `max`. An app has at most 20 sources.

## What the consumer gets

A `SOURCE` request for each message:

```json
{"source": "orders", "id": "1766560000000-0", "attempts": 1, "fields": {"sku": "a1"}}
{"source": "news", "channel": "news.eu", "pattern": "news.*", "message": "hello"}
{"source": "news", "missed": true}
{"source": "sales", "id": "11720", "message": "{\"customer\": \"ann\"}", "attributes": {"to": "eu"}, "ordering_key": "ann", "published": "2026-12-26T10:00:00.5Z"}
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

## Google Pub/Sub

combd reads a **pull** subscription, over HTTPS. The messages come at least
once, as a Redis stream's do. combd acknowledges one only after a 2xx. One that
isn't done comes again with the same `id`.

```toml
[secrets]
GOOGLE_KEY = "google-key"
```

`key` is a service account's key: the whole JSON file that Google gives you, as
a secret (`combd secret put acme/shop google-key <url> < key.json`). It can't be
written in `combd.toml`. Give the
account the role Pub/Sub Subscriber on this one subscription. combd uses
nothing else of the file than the account's name and its key. It asks Google's
own address for a token and reads from Google's own address, whatever the file
says. Neither the key nor a token is in a log or an error.

| Field | What it is |
|---|---|
| `id` | Google's `messageId`. |
| `message` | The data, as text, or `{"b64": "..."}` if it isn't text. |
| `attributes` | The attributes. `{}` for none. |
| `ordering_key` | The ordering key, if it has one. |
| `published` | When it was published. |
| `attempts` | How often it came, as Google counts. Google counts only for a subscription with a dead-letter topic. For the others the field isn't there. |

- **A slow consumer is fine.** The subscription's acknowledgment deadline
  doesn't have to fit your work. combd moves it for as long as it holds the
  message.
- **One that failed comes again** after 10 seconds, or later if the
  subscription has a retry policy. If the node dies, its messages come again
  after 30 seconds at most.
- **To give up on a message**, give the subscription a dead-letter topic, or
  put the message elsewhere yourself and answer 2xx. Without either it comes
  until Google drops it, after 7 days by default.
- **Order.** Messages with the same ordering key go to the consumer one at a
  time, in the order Google gives them. For the order they were published in,
  turn on message ordering in the subscription. When one fails, those after it
  with its key wait, and come again with it. So with a dead-letter topic, their
  `attempts` go up too. When Google gives an earlier one again, those after it
  are done again too, also what was done or at work. So the last one your
  consumer gets is the newest. Messages without a key go at once.
- **A message can still come twice**, even from a subscription that delivers
  exactly once. That happens when the consumer did its work but its answer got
  lost. Keep the `id` of what's done. [`examples/sales`](https://github.com/jtwebman/combd/tree/main/examples/sales)
  does.
- combd takes no more messages than it has free calls for
  (`max_concurrency`). The rest waits at Google. While the consumer fails, it
  takes none. A message that waits for another with its key has a place too, so
  if a few keys have most of the messages, raise `max_concurrency`.
- A message over 1 MB (as JSON) comes with `"too_big": true` and no `message`.
  It has its attributes, so put a link to the data there, or answer 2xx to be
  rid of it.
- Two sources on one subscription share its messages. So give each app, and
  each environment, a subscription of its own.
- combd asks for one pull at a time. That's simple, but not the fastest. For the
  most messages Google recommends its streaming pull, which combd doesn't have
  yet.

A wrong key, a missing role, or a subscription that isn't there looks like a
quiet topic to the app. The node's log says what Google said, and
`sources_down` in the [stats](stats.md) is above 0.

The nodes must reach `oauth2.googleapis.com` and `pubsub.googleapis.com` on
port 443, at addresses on the internet. The app's `fetch` list doesn't need
them, and what a source asks doesn't count in the app's `fetch` limits.

If you'd rather have Google call you, its push subscriptions work with any
public route, with no source. Then your app must check the token that comes
with each request.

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

If the broker is down, or refuses the password or key, combd tries again after 1
second, then 2, up to every 30, and the log says why. The rest of the app
goes on.
