# files: bodies as streams

A worker with `stream_mb` reads an upload as it arrives and writes a download
as it's made, holding a small piece of either, however big it is.

It checks each upload (its size and CRC-32) and tells a durable object about
it, but doesn't keep the file: that's for a bucket, which needs outbound HTTP.

```sh
cd examples/files
combd dev                                              # http://files.localhost:8080
curl -T some-video.mp4 http://files.localhost:8080/files/some-video.mp4
curl http://files.localhost:8080/files
curl "http://files.localhost:8080/rows.csv?n=1000000" -o rows.csv
```
