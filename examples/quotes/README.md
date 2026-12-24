# quotes: waiting on several things at once

An async worker (`cell_async!`, in `combd-sdk`): one request asks three
slow suppliers at once and answers when the slowest has, in 450 ms, not the
900 they take one after another. While it waits, the same instance runs
other requests. What it counts, it counts after the answer.

The suppliers are a process of the same app that sleeps, so there's nothing
to set up:

```sh
cd examples/quotes
combd dev                                              # http://quotes.localhost:8080
curl http://quotes.localhost:8080/api/quotes/kettle
curl http://quotes.localhost:8080/api/asked/kettle
```

`combd dev` runs one event loop per core, each with its own instance.
