# HTTP requests to the outside

A process can call other services over HTTP: a payment provider, a mail
service, an AI model. The node makes the request and the cell sleeps until
the answer is in, so waiting costs no CPU.

## The allow list

A process reaches nothing until its `fetch` list says so:

```toml
[http.api]
module = "shop"
routes = ["/api/*"]
fetch = ["api.stripe.com", "*.example.com"]
```

| Entry | What it allows |
|---|---|
| `api.example.com` | That host, on ports 80 and 443. |
| `api.example.com:8443` | That host, on that port only. |
| `*.example.com` | Every host under it, not `example.com` itself. |
| `*` | Any host on the internet, on any port. |
| `10.0.0.5`, `10.0.0.0/8` | An address or a network, on any port. |
| `sidecar:recommender` | A [sidecar](#sidecars), by its name. |

`http`, `ws`, and `durable` processes each have their own list.

## A private CA

A server's certificate is checked against the public roots. For one whose
certificate is from a CA of your own, write the entry as a table, with that
CA's certificate in PEM:

```toml
[secrets]
BILLING_CA = { secret = "billing-ca", type = "certificate" }

[http.api]
module = "shop"
routes = ["/api/*"]
fetch = ["api.stripe.com", { host = "billing.example.com", ca = "$BILLING_CA" }]
```

- `host` is any entry from the table above but `*`. A
  [sidecar](#sidecars) works too: `{ host = "sidecar:recommender", ca = "$REC_CA" }`.
- Only that CA is trusted for that host, not the public roots. Nothing else
  trusts it, neither the list's other hosts nor other apps.
- Only `https://` goes to that host. A request over `http://` is `Denied`.
- If two entries with a `ca` cover the same host, the first is used.
- It doesn't open a [private network](#private-networks). That still takes the
  network in the list, and the node's owner.
- The value can have more than one certificate, one after the other, up to
  16 KB. If it's an optional secret that isn't set, the public roots are used.

There's no way to skip the check.

## Private networks

`*` means the internet. An address on the node's own machine, on a private
network, or a cloud's metadata service (`169.254.169.254`) is refused, so an
app that fetches links people give it can't be turned against its host.

To reach one, two people have to agree:

- the app names the network in its `fetch` list, and the host too if it goes
  by a name: `fetch = ["search.internal:9200", "10.0.0.0/8"]`
- the node's owner allows it, in `COMBD_FETCH_ALLOW=10.0.0.0/8`

The address is checked after DNS, and that same address is connected to. All
of it is checked again on every redirect. On the node's own public address,
only ports 80 and 443 are open to cells.

A cloud's metadata service stays closed, whatever the two lists say. It gives
whoever asks the machine's own rights in that cloud. That's
`169.254.169.254`, and the others that AWS, Google, Azure, Oracle, Alibaba,
Tencent, Scaleway, and Akamai use. A wide list, like `169.254.0.0/16`, opens
everything else in it.

## Sidecars

A sidecar is a service that runs beside the node, on the same machine or a
private network, for apps to use: a recommender, a codec, a model. The
node's owner says where it is and which apps may use it. An app knows only
its name.

The owner sets `COMBD_SIDECARS`, each as `<name>=<address> <app>...`, with
`;` between:

```sh
COMBD_SIDECARS="recommender=http://127.0.0.1:9000 acme/shop acme/blog; codec=http://10.0.0.7:9100 acme/*"
```

An app is `org/app`, `org/*` for all of an organization's, or `*` for every
app. (`combd dev` runs yours as `local/<app>`.) A name starts with a
lowercase letter. An address is `http://` or `https://`, a host, and a port,
with no path. One with a mistake is left out, with a warning in the log.

The process lists it:

```toml
fetch = ["sidecar:recommender"]
```

and asks by name, with only a path for a URL:

```rust
let answer = Fetch::post("/rank").sidecar("recommender").json(&query).send()?;
```

- Everything else is as for any other request: the same
  [limits](#limits), timeouts, and errors. `*` in a `fetch` list doesn't
  cover sidecars, and a sidecar in it doesn't open its address.
- The name isn't part of the URL, so a link that people give your app can't
  lead to a sidecar, and neither can a redirect from another site.
- Redirects are followed only within the sidecar. One to anywhere else is
  `Denied`; with `redirects(0)` you get it as the answer.
- combd's errors name the sidecar, never its address. What the sidecar
  itself writes in an answer reaches the app, less its own address in a
  `location`.
- Each node has its own `COMBD_SIDECARS`. An app's processes run on any
  node, so set it on every one. On a node without the sidecar, or where the
  app may not use it, the request fails with `Denied`, `this node has no
  sidecar recommender for acme/shop`.

For the owner: an app can send a sidecar any path, header, and body, so
don't choose one that trusts whoever reaches it with more than the app
should have. combd doesn't tell it which app is asking. One app can have
`COMBD_FETCH_PER_APP` requests there at once from each node, so a sidecar
that does few at a time needs a line of its own. If the address is a name,
DNS says where it goes, each time.

## In Rust

```rust
use combd_sdk::{fetch::Fetch, json};

let answer = Fetch::post("https://api.example.com/v1/charges")
    .header("authorization", &format!("Bearer {key}"))
    .json(&json!({ "amount": 500 }))
    .timeout_ms(10_000)
    .send()?;
```

In an [async handler](rust-sdk.md#async-handlers-task), end with
`.wait().await?` instead, and other requests run meanwhile. Join several to
ask them all at once. Keep keys in [secrets](apps.md#secrets).

Code written for the `reqwest` crate runs as it is: see [reqwest](reqwest.md).

`answer` has `status`, `headers`, `body` (bytes), `url`, `text()`, and
`json()`. A 404 or a 500 is an answer, not an error.

### Bodies as they come

`send` and `wait` hold both bodies whole, 10 MB each. A bigger one, or an
answer that goes on (events, a feed), goes a piece at a time with `open`,
however big it is:

```rust
fn send_on(url: &str) -> Result<u64, String> {
    let up = Fetch::new("PUT", url).streamed(None).open();
    // The client's body, say. If that's cut off, this returns, `up` is
    // dropped, and the server knows it didn't get it all.
    while let Some(bytes) = stream::read().map_err(|_| "cut off")? {
        if up.write(&bytes).is_err() {
            break; // the server takes no more: `answer` says why
        }
    }
    // That was all of it. The answer's status and headers:
    let head = up.answer().map_err(|e| e.message)?;
    let mut size = 0;
    while let Some(bytes) = up.read().map_err(|_| "cut off")? {
        size += bytes.len() as u64; // up to 64 KB of its body
    }
    if head.status == 200 { Ok(size) } else { Err(format!("it said {}", head.status)) }
}
```

In an async handler, use `.open_async().await`, and `.await` on the rest.

- `streamed(length)` is for a body you write. Say how long it will be if you
  know. Some servers, S3 among them, take no body without that. A body that
  turns out shorter or longer than you said fails. With `streamed(None)`, it
  goes in chunks. A `GET` has no body, so it goes without `streamed`.
- `write` waits while the server is behind, and `read` until more is here.
  About 256 KB is held each way.
- `read` gives `None` at the end, and `Err(Gone)` if the answer was cut off:
  what came isn't all of it. The server can tell the same of your body. If
  you drop it in the middle, or your handler crashes, the connection breaks
  off and the body doesn't look whole. `answer` is what says it's all there,
  so don't call it if what you were sending was cut off.
- `connect_timeout_ms` is for connecting alone, with DNS and TLS. It works
  with `send` and `wait` too. A server that's gone is known soon, and a slow
  answer still has its time.
- `timeout_ms` is for each wait on the server: to connect, for the status, for
  the next bytes. The time your handler or its client takes isn't counted,
  and neither is time spent waiting on the server counted as your handler's.
- It stops when you drop it, when the request ends, and when the request's
  client hangs up. A client that closes only its sending side counts as gone.
  A `send` or `wait` goes on when a client leaves, as its request does. A
  `wait` stops when you drop it.
- A request may have 100 open at once. Each counts as one of the app's
  [requests at once](#limits) until it's closed.
- [Durable objects](#in-a-durable-object) can't open one. Do it in a worker.

### Passing a body on

When a body only passes through, the cell needn't see it:

```rust
async fn web(req: Request<'_>) -> Response {
    let up = Fetch::new("PUT", &url).streamed(None).open_async().await;
    up.pipe_body().await.ok();                      // the client's body goes there
    match up.answer().await {
        Ok(a) => up.pipe_answer(Response::text(a.status, "")).await, // and its answer comes back
        Err(e) => Response::text(502, &e.message),
    }
}
```

- `pipe_body` sends the rest of the client's body to the server, and its end
  too. What you've read already is yours to `write` first.
- `pipe_answer` starts the client's answer with the status and headers you
  give it, and sends the rest of the server's body after them. Return what it
  gives you. The body goes on when your handler is done.
- If either side breaks off, so does the other, and nothing cut off looks
  whole.
- The process needs [`stream_mb`](processes.md#streams).

[`examples/front`](https://github.com/jtwebman/combd/tree/main/examples/front)
does this in front of another service.

### When there's no answer

`Error::kind` is `Denied`, `Busy` (a limit below), `Timeout`, `Failed` (no
connection, a bad certificate, an answer cut short), or `Bad`.

`Error::sent` says whether some of the request went out. If it did, the
other end may have acted on it. combd never sends a request twice by itself.
Before you do, for one that changes something, use the service's idempotency
key.

### Redirects

Up to 5 are followed (`redirects(n)`, at most 10; 0 gives you the redirect
itself). One to another origin takes only harmless headers along, so your
keys stay with the service you sent them to. One from `https` to `http` is
refused.

A body you wrote with `streamed` is gone once it's sent, so it can't be sent
again. A 303 is followed, as it asks for no body. Any other redirect is an
error, `Failed`. With `redirects(0)` you get it as the answer.

### Connections

After an answer, its connection is kept for the next request to the same
place, up to 4 seconds, or less if the server says so. That saves the time
it takes to connect.

- Only the same process of the same app uses it again. A deploy starts with
  new ones.
- An address is checked when its connection is made. None is kept for more
  than a minute, so a change in DNS is followed by then.
- An app keeps 8 on a node at most, and a node 128.
- A server that closes a connection without a word, just as your request
  goes out on it, fails that request, with `sent` true. It's rare, because
  most servers wait longer than 4 seconds. One that always closes after an answer
  should say `connection: close`.

## Amazon SQS and SNS

[`examples/aws`](https://github.com/jtwebman/combd/tree/main/examples/aws)
brings their messages to a process: SQS by asking, with one reader in the whole
fleet, and SNS by checking who signed what comes in.

## In a durable object

An object handles one request at a time, so while it waits for an answer,
its other requests wait too. Its writes commit when the request ends. If it
fails after the `fetch`, the writes are undone and the request to the
outside isn't. Where that matters, let a worker make the request and call the
object with the result. Or give the object
[`max_concurrent`](processes.md#many-requests-at-once): it takes others
meanwhile, and what it wrote before the `fetch` stays.

## Limits

| Limit | Default | Set by |
|---|---|---|
| A body held whole, each way | 10 MB | fixed |
| A body [as it comes](#bodies-as-they-come) | none | |
| Time in all, or for each wait of one as it comes | 30 s, at most 5 minutes, and never past the process's `timeout_ms` | `timeout_ms` |
| Requests at once, per app on a node | 64 | `COMBD_FETCH_PER_APP` |
| Requests at once, per node | 256 | `COMBD_FETCH_MAX` |
| New requests a second, per app on a node | 100 (bursts of 200) | `COMBD_FETCH_RATE`, 0 for no limit |
| Bodies in memory, per node | 64 MB, half of it for one app | `COMBD_FETCH_MB` |

Past a limit, a request fails at once with `Busy`.

A body that comes as it goes counts as 512 KB in memory. An answer comes as
it was sent, so ask for `accept-encoding` only if you can unpack it.

[`examples/preview`](https://github.com/jtwebman/combd/tree/main/examples/preview)
fetches the title of any link.
