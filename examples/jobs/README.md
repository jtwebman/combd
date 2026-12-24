# jobs: work that outlives its request

Hand in a job, get an answer at once, and ask later what came of it. Jobs are
kept through crashes: kill combd in the middle of one, start it again, and it
gets done (once the try that was cut off has had its time, 30 seconds:
`timeout_ms`).

```sh
cd examples/jobs
combd dev                                              # http://jobs.localhost:8080
curl -X PUT http://jobs.localhost:8080/api/jobs/a -d '{"text": "how many words is this", "ms": 5000}'
curl http://jobs.localhost:8080/api/jobs/a             # {"state":"running",...}
curl http://jobs.localhost:8080/api/jobs/a             # {"state":"done","result":{"words":5},...}
```

A job counts the words in `text`. `ms` makes it slow, and `fail` makes that
many of its tries fail, to see it tried again (4 tries, then it's `failed`).

How it holds together:

- **`job`, one object per job**, saves it and puts it in the queue with
  `send_durable`: both happen or neither does. The client picks the id, so
  handing a job in twice, because an answer got lost, is still one job.
- **`work`, a queue**, brings it to `runner` until `runner` says it's done.
- **`runner`** may do a job twice, as when its node dies between the work and
  the answer. The job takes the first result and keeps it.
- **`lost`** gets jobs that failed every time, and `runner` marks them.
- A job forgets itself after a day, with a timer: a message to itself.
