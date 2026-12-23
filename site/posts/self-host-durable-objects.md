---
title: How to self-host Durable Objects in 2026
description: Your real options for running Durable Objects on your own servers now that celld is archived: workerd, its experimental clusters, and combd.
date: 2026-12-23
---
You can run Durable Objects on your own machines today. If you have JavaScript Workers already, start with workerd. If you're writing something new and can write Rust, look at combd, which we make. celld was the third choice, and it's now archived.

## What you're looking for

A Durable Object is a small server with a name and its own storage. There's one per chat room, document, or game, and every request for that name goes to the same one. That gives you two things that are hard to build yourself:

- **One owner.** Two machines must never both think they run room 42.
- **Storage that outlives the machine.** When a server dies, another one has to pick the object up without losing writes it already confirmed.

On one machine, both are easy. Across several, they're the whole problem. So the first question is whether you need more than one machine.

## The options

| | workerd | celld | combd |
|---|---|---|---|
| Status | Active, from Cloudflare | Archived December 10, 2026 | New, first release is 0.1 |
| You write | JavaScript, or Wasm in a Worker | JavaScript | Rust, or anything that compiles to Wasm |
| Runs existing Workers | Yes | Many | No |
| Several machines | Experimental, over a bucket | Over a bucket | Over a bucket |

### workerd

[workerd](https://github.com/cloudflare/workerd) is the open source runtime behind Cloudflare Workers. Its README lists Durable Objects with SQLite storage as supported. You can run it standalone, or point several processes at one object store bucket to make a cluster. The cluster mode is behind the `--experimental` flag.

Choose it if you have Workers code to keep. Its README also says workerd "is not a hardened sandbox", so put it inside a virtual machine if you run code you don't trust.

### celld

[celld](https://github.com/denoland/celld) came from the Deno team and showed that a bucket is enough to coordinate a fleet. Cloudflare has since acquired Deno. The repository was archived on December 10, 2026, and its README says there will be no more releases and that the work is merging into workerd.

If you run celld now, workerd is the shortest move, because your JavaScript comes with you.

### combd

[combd](https://github.com/jtwebman/combd) started from celld's best idea and dropped the JavaScript engine. Each object is a WebAssembly cell with its own SQLite database. The same binary runs one node or a fleet, and the only thing a fleet shares is a bucket on S3 or R2.

Leaving out the JavaScript engine makes it small. In our test with one CPU and 1 GB of memory, combd held about 152,000 idle WebSocket pages and workerd about 11,500. We wrote both apps and ran them on a laptop without TLS, so treat that as a direction, not a promise. [The results](https://github.com/jtwebman/combd/blob/main/combd/RESULTS.md) say how to run it yourself.

The cost is real too: it won't run your existing Workers, and it's young.

## Which one to pick

- **You have Workers code:** workerd.
- **You need Cloudflare's network or don't want servers:** stay on Cloudflare. Running this yourself is work.
- **You're starting fresh in Rust, and want many small stateful things on cheap machines:** combd.
- **One machine is enough:** run workerd or combd on a single node, and back up its disk. Without a bucket, that disk is the only copy.

## Try combd

```sh
rustup target add wasm32-unknown-unknown
cargo install --locked --git https://github.com/jtwebman/combd combd \
  --no-default-features --features aot-lite
combd new hello && cd hello && combd dev
```

That gives you a page and a counter, with one SQLite database per counter. The [quickstart](https://docs.combd.dev/quickstart.html) goes from there to a server.
