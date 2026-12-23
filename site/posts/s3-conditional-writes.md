---
title: Test S3 conditional writes with a race, not one request
description: One S3-compatible server passed every one-at-a-time check, then let 2 to 6 of 16 racing writers win the same conditional write. Here's how to test yours.
date: 2026-12-23
---
If your system uses S3 conditional writes as a lock, test them with many writers at once. We tried three S3-compatible servers. All three passed when we sent one request at a time. Under a race, one of them let several writers win the same write.

## Why a bucket can be a lock

A conditional write says "save this only if nothing has changed". There are two useful forms:

- `If-None-Match: *` saves the object only if it doesn't exist yet.
- `If-Match: <etag>` saves it only if it's still the version you read.

If exactly one writer can win, you have compare-and-swap, and that's enough to decide who owns something. combd uses it to decide which node runs each durable object. There's no separate consensus service.

[Amazon S3](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html) and [Cloudflare R2](https://developers.cloudflare.com/r2/api/s3/conditional-operations/) both document these headers. Many S3-compatible servers accept them too. Accepting a header and being atomic under load are different things.

## What we found

In October 2026 we raced 16 writers on one `If-Match` and one `If-None-Match`. Exactly one should win each.

| Server | One request at a time | 16 writers at once |
|---|---|---|
| Silo, a MinIO fork | Pass | Pass |
| RustFS | Pass | Pass |
| SeaweedFS 3.97 | Pass | Fail: 2 to 6 writers won |

Newer versions may behave differently, so test the one you run.

For combd, that failure would mean two nodes both believing they own the same object, and both accepting writes. Nothing would log an error. You'd find out when data went missing.

## How to test yours

1. Write an object and keep its ETag.
2. Start 16 writers that each send a different body with `If-Match` set to that ETag. Release them at the same moment.
3. Count the successes. Exactly one should succeed, and the rest should fail with `412` or `409`.
4. Read the object back. Its body must be the winner's.
5. Do the same with `If-None-Match: *` on a key that doesn't exist.
6. Repeat it. A race that passes once hasn't proved much.

combd has this built in, and you can use it on a bucket even if you never run combd for anything else:

```sh
export COMBD_S3=https://s3.example.com COMBD_S3_BUCKET=test COMBD_S3_REGION=us-east-1
export COMBD_S3_KEY=... COMBD_S3_SECRET=...
combd bucket-check
```

## Test it where it matters

A check in your test suite covers the server you tested, not the one someone deploys on. Every combd node runs this race on a bucket before it first serves from it, and refuses to start if more than one writer wins.

Run it once per bucket, though, and remember the result. We ran ours at every start. When a bad config left our nodes restarting every five seconds for 11 days, the test itself sent 1.8 million writes a day.

[How combd's fleet uses the bucket](https://docs.combd.dev/fleet.html)
