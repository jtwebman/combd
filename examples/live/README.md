# live: streams in async handlers

Every open page here holds an answer that never ends. With `cell_async!`, one
instance keeps a thousand of them, and a slow one holds up none of the others.

```sh
cd examples/live
combd dev                                       # http://live.localhost:8080
curl -N http://live.localhost:8080/events
curl -T some-book.txt -X POST http://live.localhost:8080/shout
```

[`examples/files`](../files) is the same with `cell!`, which takes a cell for
each request.
