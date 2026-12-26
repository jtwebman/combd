# reqwest

Code written for [reqwest](https://github.com/seanmonstar/reqwest) 0.12, the
async API, runs in a cell. Your clients, requests, and error checks stay as
they are. Crates that use reqwest 0.12 work the same way.

In a cell it's a library of combd's with reqwest's names, on combd's own
[fetch](fetch.md). On your own machine it's the real crate.

## Set it up

Add one line to `Cargo.toml` under `[patch.crates-io]`. The dependency itself
stays as it is, with its features:

```toml
[dependencies]
combd-sdk = { git = "https://github.com/jtwebman/combd" }
reqwest = { version = "0.12", features = ["json"] }

[patch.crates-io]
reqwest = { git = "https://github.com/jtwebman/combd" }

[package.metadata.combd]
target = "wasm32-wasip1"
```

If your app has a `Cargo.lock` already, run
`cargo update reqwest --precise 0.12.999` once.

Then name the hosts in `combd.toml`, as for any request to the outside:

```toml
[http.web]
module = "shop"
routes = ["/*"]
fetch = ["api.example.com"]
```

```rust
use combd_sdk::{cell_async, Request, Response};
use reqwest::Client;
use std::sync::OnceLock;
use std::time::Duration;

static HTTP: OnceLock<Client> = OnceLock::new();

async fn handle(_: Request<'_>) -> Response {
    let http = HTTP.get_or_init(|| Client::builder().timeout(Duration::from_secs(5)).build().unwrap());
    match http.get("https://api.example.com/rates").query(&[("for", "EUR")]).send().await {
        Ok(r) if r.status().is_success() => Response::text(200, &r.text().await.unwrap_or_default()),
        Ok(r) => Response::text(502, &format!("it said {}", r.status())),
        Err(e) if e.is_timeout() => Response::text(504, "too slow"),
        Err(e) => Response::text(502, &e.to_string()),
    }
}

cell_async!(handle);
```

It works in async handlers, `cell_async!`, and not in `cell!`.

## What the node still checks

Every request goes through the node's fetch, so all of this holds, and no
setting of a `Client` changes it:

- The process's `fetch` list, and the check on
  [private addresses](fetch.md#private-networks). Each redirect is a request
  of its own, and is checked the same way.
- The server's certificate. For a CA of your own, give the host a
  [`ca`](fetch.md#a-private-ca) in `combd.toml`.
- The [limits](fetch.md#limits), and the time the process has for a request.

A request the node refuses is an error with `is_connect()` true, as nothing
was sent. `source()` says why.

## Connections

A `Client` holds settings, not connections. The node keeps the
[connections](fetch.md#connections), and every client in the process uses the
same ones. So a new client costs nothing, and one shared client is fine too.

A cookie store belongs to its client, so to one instance. Other instances
don't see its cookies.

## Redirects

Up to 10 are followed, or what your `redirect::Policy` says. `none`, `limited`,
and `custom` work, and a custom policy sees each redirect first. Three things
are always so, whatever the policy says:

- One from `https` to `http` is an error.
- One to another origin takes only `accept`, `accept-language`,
  `accept-encoding`, `content-type`, and `user-agent` along. reqwest itself
  drops the headers it knows are secret, and passes on others, like
  `x-api-key`.
- One to a host that isn't in the `fetch` list is an error.

As with reqwest, a redirect also sends a `referer`, with the last URL's query
in it. If your URLs hold keys, turn it off with `referer(false)`.

## Bodies

- A body can be bytes or a stream, each way, of any size. `bytes()`, `text()`,
  and `json()` hold all of it in the cell's memory.
- A body that breaks off is an error on both sides. The server sees that it
  isn't whole.
- The answer comes after your whole body is sent, or when the server refuses
  it.
- In a [durable object](fetch.md#in-a-durable-object), a body can't be a
  stream, and each way holds at most 10 MB.
- `gzip`, `deflate`, and `br` answers are unpacked, with those features on.

## Timeouts

`timeout`, `read_timeout`, `connect_timeout`, and a request's own `timeout`
work. Without them, a wait on the server is at most 5 minutes. The process's
[`timeout_ms`](processes.md) can end it sooner.

## What a client can't have

`build()` gives an error for these. It says which one it is, and what to use
if there's something. The client is never quietly made without it.

| | |
|---|---|
| `danger_accept_invalid_certs(true)`, `danger_accept_invalid_hostnames(true)` | There's no way to skip the check. Use a [`ca`](fetch.md#a-private-ca). |
| `add_root_certificate`, `tls_built_in_root_certs(false)` | Use a [`ca`](fetch.md#a-private-ca). |
| `identity` (a client's certificate) | It can't be sent yet. |
| `proxy` | Requests go straight from the node. `HTTP_PROXY` and the like aren't read. |
| `resolve`, `local_address` | The node connects to the address DNS gives. |
| `http2_prior_knowledge` | Requests go over HTTP/1.1. A server that takes only HTTP/2 can't be reached. |
| `min_tls_version` over 1.2, `max_tls_version` under 1.3, `tls_sni(false)` | The node does TLS its own way. |

Settings that only tune a connection, like `pool_idle_timeout` and
`tcp_nodelay`, are taken and change nothing.

These aren't there, so code that uses them doesn't build: `blocking`, a DNS
resolver of your own, `retry`, HTTP/3, Unix sockets, `upgrade`, a
`tokio::fs::File` as a body, `Client` as a tower `Service`, and the lists of
revoked certificates. `multipart::Form::file` gives an error, as a cell has no
files. For a [sidecar](fetch.md#sidecars), use combd's own `Fetch`.

## What acts in another way

| | reqwest | In a cell |
|---|---|---|
| No user agent set | None is sent | `combd` is sent |
| A method other than `GET`, `HEAD`, `POST`, `PUT`, `PATCH`, `DELETE`, and `OPTIONS` | It's sent | An error |
| A `POST`, `PUT`, or `PATCH` with no body | No `content-length` | `content-length: 0` |
| A `GET` with a stream as its body | It's sent without the body | An error |
| A `host` header that isn't the URL's | It's sent | An error |
| `te`, `connection` headers | They're sent | They're left out |
| `zstd` | Unpacked | Not asked for |
| A status in the server's own words, `404 Gone fishing` | Those words | `404 Not Found` |
| `remote_addr()` | The server's address | `None` |
| `version()` | What was used | HTTP/1.1 |

Everything else in our tests gives the same result, from the same server, as
the real crate.
[`sdk/reqwest`](https://github.com/jtwebman/combd/tree/main/sdk/reqwest) has
the tests.

## Other versions

It's for reqwest 0.12. An app or a crate that needs 0.13 gets the real one, and
doesn't build for a cell.

[`examples/links`](https://github.com/jtwebman/combd/tree/main/examples/links)
checks a page's links, many at once.
