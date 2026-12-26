# links: reqwest in a cell

Give it a page, and it says which of the page's links still work. It asks ten
at once. The code is reqwest's own: a shared `Client`, timeouts, a body read in
chunks, and errors by their kind. One line in `Cargo.toml` puts it on combd's
fetch.

```sh
rustup target add wasm32-wasip1
cd examples/links
combd dev                                              # http://links.localhost:8080
curl "http://links.localhost:8080/?page=https://www.iana.org/help/example-domains"
```

`fetch = ["*"]` lets it ask anyone on the internet, and no one on the node's
own network. Try `?page=http://127.0.0.1:8080/`.

[The docs](https://docs.combd.dev/reqwest.html) say what works in another way
than reqwest does.
