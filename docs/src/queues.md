# Queues and cron

Work that shouldn't hold up a request, and work that runs on a schedule. Both
need no other service: each is a durable object combd ships, so it's kept
through crashes and restarts, and in a fleet it outlives its node.

## Queues

A queue keeps messages until a consumer, one of the app's http processes, has
done them. The settings are Cloudflare's, by name.

```toml
[http.api]
module = "shop"
routes = ["/api/*"]

[http.mailer]                    # no routes: only its queue calls it
module = "mailer"

[durable.mail]
module = "combd:queue"
consumer = "mailer"
callers = ["api"]                # who may put messages in
max_batch_size = 10
dead_letter_queue = "lost"

[durable.lost]
module = "combd:queue"
consumer = "mailer"
```

| Setting | Default | What it does |
|---|---|---|
| `consumer` | required | The process that gets the batches. |
| `max_batch_size` | 10 | Messages in a batch, up to 100 (and about 400 KB). |
| `max_batch_timeout` | 5 | Seconds a batch that isn't full waits for more, up to 60. |
| `max_retries` | 3 | Tries after the first, up to 100. |
| `retry_delay` | 0 | Seconds before a message is tried again. |
| `max_concurrency` | 10 | Batches at work at once, up to 250. |
| `dead_letter_queue` | none | The queue for messages out of tries. Without one they're dropped, and the log says so. |

It also takes a durable object's [placement](fleet.md), `timeout_ms`, and
`mailbox`.

### Putting messages in

`POST` a list of 1 to 100 messages. A `body` is any JSON, up to 128 KB, and
`delay_ms` keeps it back a while:

```rust
use combd_sdk::queue;

let put = queue::put("mail", &[json!({ "to": "ann@example.com" })]);
combd_sdk::call(&put);           // waits: {"status": 200, ...} means it's kept
combd_sdk::send_durable(&put);   // from an object, with its writes
```

In JSON, that's `{"to": "mail", "method": "POST", "path": "/", "body":
"{\"messages\": [{\"body\": ...}]}"}`. All of them are kept, or none: a 400 says
what's wrong, and a 507 that the queue is full (a million messages, or 1 GB).
`GET /` answers how many it has: `{"messages": 3, "bytes": 120}`.

### Taking them

The consumer gets a `QUEUE` request:

```json
{"queue": "mail", "messages": [{"id": 7, "time": 1766560000000, "attempts": 1, "body": {"to": "ann@example.com"}}]}
```

```rust
("QUEUE", _) => {
    let batch = req.json();
    let mut retry = vec![];
    for m in batch["messages"].as_array().unwrap() {
        if !mail(&m["body"]) {
            retry.push(json!({ "id": m["id"], "delay_ms": 30_000 }));
        }
    }
    Response::json(200, &json!({ "retry": retry }))
}
```

- A 2xx answer means they're all done, but for the ones in `retry`. Keep it
  under 256 KB: a longer one can't be read, and the batch comes again.
- Any other answer, a crash, or no answer in time, and the whole batch is
  tried again.
- **A message is done at least once.** If a node dies, or an answer is lost, it
  comes again, with the same `id`. Make the work safe to repeat.
  One cut off by its node comes again once `timeout_ms` is up, and that doesn't
  count in `attempts`.
- Messages mostly come in order, but a retry, or two batches at once, changes
  it.
- Nothing else can send a `QUEUE` request: not a client, whatever the routes,
  nor another process.

[`examples/jobs`](https://github.com/jtwebman/combd/tree/main/examples/jobs) is a
small app that hands jobs to a queue, tries them again, and tells how each is
going.

A queue is one object, so its speed is one object's. For more, use several
queues.

## Cron

A process runs on a schedule with `cron`:

```toml
[http.reports]
module = "reports"
cron = ["0 3 * * *", "*/15 9-17 * * mon-fri"]
```

It gets a `CRON` request, with which schedule and the time it was for:
`{"cron": "0 3 * * *", "time": 1766545200000}`. As with `QUEUE`, only combd
can send one.

- The fields are minute, hour, day, month, and weekday, **in UTC**. Each takes
  `*`, values, ranges, steps (`*/15`), and lists, and months and weekdays go by
  name too. If both a day and a weekday are given, either one will do. A
  process has at most 20.
- **Once in the whole fleet** for each time, whichever node it's on.
- **It never overlaps itself.** If a run is still going at its next time, that
  one starts once it's done (within 5 seconds).
- **After downtime there's one run, not one for each time missed.** A schedule
  that's new has missed none. (If an app drops all its schedules and later
  brings one back, that one may run once at once.)
- A run that fails (not a 2xx, or past `timeout_ms`) is tried 3 more times,
  after 1, 2, and 4 seconds, and then the log says so. So a run can come twice,
  as when a node dies in the middle of one. `time` tells.

For work that takes long, raise `timeout_ms`, or put messages in a queue.
