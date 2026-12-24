# channels: a channel too big for one object

In [`examples/chat`](../chat), a room is one object, which holds everyone's
WebSocket. That's as big as a room gets: one object, on one node. Here a
channel's people are spread over **halls**, each an object that may be on
any node, and a [topic](https://docs.combd.dev/topics.html) takes what's said
in one hall to all of them.

```sh
cd examples/channels
combd dev
# In two terminals, with any WebSocket client:
websocat ws://channels.localhost:8080/hall/news.1/ws
websocat ws://channels.localhost:8080/hall/news.2/ws
```

What you type in one shows up in both.

- **The client picks its hall**, by a number at random, 0 to 99 here. That's all
  the balancing there is. A channel with few people needs few numbers.
- **A hall joins the channel with its first person.** Once it's empty, it leaves
  at the next message.
- **Everyone sees the same order**: the topic's. A person's own message comes
  back to them that way too.
- **A hall that was cut off is told how many it missed**, and tells its people
  (`{"missed": 3}`), so a page can load the past from wherever you keep it.
