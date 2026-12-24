# Topics (pub/sub)

Publish a message once, and everyone who subscribes gets it. No broker to run:
a topic is a durable object combd ships.

```toml
[durable.news]
module = "combd:topic"
subscribers = ["room", "indexer", "mail"]
callers = ["api", "room"]        # who may publish, and have objects join
```

`subscribers` lists who may get its messages, and each kind gets them its own
way:

| A subscriber that's | gets |
|---|---|
| an http process | every message, once for the whole fleet |
| a [queue](queues.md) | every message, put in it as its own |
| a durable process | what each of its objects has joined |

A topic has as many channels as you like, by `id`: a chat's rooms, a shop's
orders. Each is an object of its own, so channels don't slow each other.

## Publishing

`POST /` with 1 to 100 messages, in the shape a queue takes:

```rust
use combd_sdk::topic;

let msg = topic::publish("news", "match-7", &[json!({ "goal": "home" })]);
combd_sdk::call(&msg);           // or send, or send_durable
```

## Joining

An object joins a channel, or leaves it, with a `PUT` or `DELETE` to
`/subscribers`. It gets what's published from then on. Joining twice is joining
once.

```rust
let me = combd_sdk::object_id().unwrap();
combd_sdk::call(&topic::join("news", "match-7", "room", &me));
combd_sdk::call(&topic::leave("news", "match-7", "room", &me));
```

`GET /` answers who's there, how far each has got, and how many messages are
`kept` for those that are behind. A channel has up to 1000 subscribers.

## Getting them

A subscriber (not a queue) gets a `TOPIC` request, which nothing but combd can
send:

```json
{"topic": "news", "id": "match-7", "missed": 0, "messages": [{"id": 12, "time": 1766560000000, "body": {"goal": "home"}}]}
```

- **In order, one batch at a time.** A 2xx answer brings the next. A slow
  subscriber holds up no other.
- **An object does each batch once**; an http process may see one twice, as when
  a node dies (`id` tells).
- Anything but a 2xx, and the batch comes again, up to `max_retries` more times,
  waiting longer each time.
- **`missed` is how many it will never get**, before these: a batch it failed too
  often, or messages that went because it was too far behind (a channel keeps
  10,000, or 64 MB). If it isn't 0, read the current state from where it lives.
- An object that answers `{"unsubscribe": true}` leaves, unless it has joined
  again since it got them.

| Setting | Default | What it does |
|---|---|---|
| `subscribers` | required | The processes that may get its messages. |
| `max_batch_size` | 100 | The most messages at once. |
| `max_retries` | 10 | Tries after the first (about 15 minutes in all). |
| `keep` | true | `false`: save nothing. |

With `keep = false` a message goes straight to whoever has joined, with no wait
for the disk, and is lost if they can't take it just then. It suits cursors and
typing marks, not orders.

[`examples/channels`](https://github.com/jtwebman/combd/tree/main/examples/channels)
spreads one busy chat channel over several objects, with a topic between them.
