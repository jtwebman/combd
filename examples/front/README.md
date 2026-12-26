# front: a fetch that streams

A worker in front of another service. It passes uploads on and answers back,
of any size, and holds none of them: `pipe_body` and `pipe_answer` join the
two connections, and the cell is done before the last byte is. `/loud` reads
an answer as it comes and changes it on the way.

The service here is [`examples/files`](../files), on another port. It's on
your own machine, so the node has to allow that (`COMBD_FETCH_ALLOW`).

```sh
combd dev examples/files 8081 &
COMBD_FETCH_ALLOW=127.0.0.0/8 combd dev examples/front    # http://front.localhost:8080
curl -T some-video.mp4 http://front.localhost:8080/files/some-video.mp4
curl "http://front.localhost:8080/rows.csv?n=1000000" -o rows.csv
curl "http://front.localhost:8080/loud/rows.csv?n=3"
```

If the service breaks off in the middle of an answer, so does this one, so
the client knows it isn't whole. If the client leaves, the service's
connection closes.
