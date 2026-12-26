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
