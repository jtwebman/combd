# Which way to send a message

combd has several ways for one process to reach another, or itself later.
They differ in who waits, and in what happens when something crashes.

| You want to | Use | If something crashes |
|---|---|---|
| Ask, and wait for the answer | [`call`](processes.md) | You get an error, and decide |
| Tell someone now, and it's fine if it's lost | `send` | It may be lost |
| Tell someone for certain, from an object | [`send_durable`](processes.md#durable-sends) | It's sent until it's taken |
| Do something later, for certain | [a timer](processes.md#timers) | It still comes |
| Give work to whoever is free, and retry what fails | [a queue](queues.md) | The work is tried again |
| Tell everyone who's interested | [a topic](topics.md) | Each still gets it, in order |
| Do something on a schedule | [cron](queues.md#cron) | Another node does it |
| Hear from Redis or Postgres | [a source](sources.md) | A stream: it comes again. A channel: you're told you may have missed some |
| Hear from Amazon SQS or SNS | [`examples/aws`](https://github.com/jtwebman/combd/tree/main/examples/aws) | Amazon sends it again |

Some rules of thumb:

- **Start with `call`.** Most requests need an answer, and an error the caller
  sees is the simplest kind of failure.
- **If the user shouldn't wait, use a queue.** The request puts the work in and
  answers. [`examples/jobs`](https://github.com/jtwebman/combd/tree/main/examples/jobs)
  does that, and lets the user ask how it's going.
- **If a change here must lead to a change there, use `send_durable`.** The
  message is saved with the object's own writes: both happen, or neither.
- **A queue gives each message to one consumer. A topic gives it to all of
  them.** A queue can subscribe to a topic, for both.

## What can come twice

"For certain" means at least once: when an answer is lost, the sender can't
tell the work was done, so it sends again.

- **An object that gets a durable send, or a topic's batch, does it once.**
  combd notes what it has done along with the writes it made.
- **Everything else may see a message twice**: an http process, and whoever
  gets a queue's batch or a stream's message. Each has an `id` that stays the
  same. Save by it, or make the work safe to repeat.
