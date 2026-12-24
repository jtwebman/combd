# render: work that takes a lot of CPU

`/mandelbrot.bmp` computes a picture, in a CPU worker (`cpu = true`): on a
thread of its own, so the page keeps answering however many are drawn. A
picture that takes over 20 s is stopped, and so is one whose client leaves.

```sh
cd examples/render
combd dev                                              # http://render.localhost:8080
curl "http://render.localhost:8080/mandelbrot.bmp?size=800&detail=2000" -o m.bmp
```
