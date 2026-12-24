# The codec trial: the same Rust, native and as a compiled cell. Built and
# run in Docker, as a node is Linux. From the repo root:
#   docker build -f bench/codec/Dockerfile -t bench-codec .
FROM rust:1.99.1-slim-bookworm AS build
RUN rustup target add wasm32-unknown-unknown
RUN apt-get update && apt-get install -y --no-install-recommends cmake make gcc g++ && rm -rf /var/lib/apt/lists/*
ENV CARGO_HTTP_MULTIPLEXING=false CARGO_NET_RETRY=10
WORKDIR /combd
COPY guest guest
COPY sdk sdk
COPY combd combd
RUN cd guest && cargo build --locked --release --target wasm32-unknown-unknown
RUN cd combd && cargo build --locked --release --no-default-features --features aot-lite
COPY bench/codec bench/codec
RUN cd bench/codec && cargo build --release --target wasm32-unknown-unknown --lib && cargo build --release \
    && mkdir -p app/modules && cp target/wasm32-unknown-unknown/release/codec.wasm app/modules/
# The build a node loads, and one with no yield checks, to see what they cost.
RUN cd combd && w=../bench/codec/app/modules/codec.wasm && id=$(sha256sum $w | cut -c1-32) && mkdir -p /aot /aot-notick \
    && ./target/release/combd aot-build $w /aot/$id.so \
    && COMBD_AOT_EXPERIMENT=notick ./target/release/combd aot-build $w /aot-notick/$id.so && ls -la /aot /aot-notick

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends curl && rm -rf /var/lib/apt/lists/*
COPY --from=build /combd/combd/target/release/combd /combd/bench/codec/target/release/codec /usr/local/bin/
COPY --from=build /combd/bench/codec/app /app
COPY --from=build /aot /aot
COPY --from=build /aot-notick /aot-notick
