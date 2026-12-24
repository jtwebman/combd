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

`http`, `ws`, and `durable` processes each have their own list.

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

`answer` has `status`, `headers`, `body` (bytes), `url`, `text()`, and
`json()`. A 404 or a 500 is an answer, not an error.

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

## In a durable object

An object handles one request at a time, so while it waits for an answer,
its other requests wait too. Its writes commit when the request ends. If it
fails after the `fetch`, the writes are undone and the request to the
outside isn't. Where that matters, let a worker make the request and call the
object with the result.

## Limits

| Limit | Default | Set by |
|---|---|---|
| A body, each way | 10 MB | fixed |
| Time in all | 30 s, at most 5 minutes, and never past the process's `timeout_ms` | `timeout_ms` |
| Requests at once, per app on a node | 64 | `COMBD_FETCH_PER_APP` |
| Requests at once, per node | 256 | `COMBD_FETCH_MAX` |
| New requests a second, per app on a node | 100 (bursts of 200) | `COMBD_FETCH_RATE`, 0 for no limit |
| Bodies in memory, per node | 64 MB, half of it for one app | `COMBD_FETCH_MB` |

Past a limit, a request fails at once with `Busy`.

Bodies are held whole, not streamed, and each request opens a connection of
its own. An answer comes as it was sent: ask for `accept-encoding` only if
you can unpack it.

[`examples/preview`](https://github.com/jtwebman/combd/tree/main/examples/preview)
fetches the title of any link.
