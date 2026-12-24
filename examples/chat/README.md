# chat: a room is an object

A chat room is one durable object: it holds everyone's WebSocket, saves
each message in its own SQLite, and sends it to the room once it's safe.
The page (`static/index.html`) is a static file. The WebSockets are
`combd-sdk`'s `ws` module.

```sh
cd examples/chat
combd dev            # http://chat.localhost:8080/?room=tea
```

Open it twice. A room nobody types in leaves memory, and its sockets stay
open; the next message brings it back. There's no sign-in: a name is
whatever the page says.
