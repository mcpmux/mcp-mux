# syntax=docker/dockerfile:1
FROM rust:bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends libdbus-1-dev
ENV CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --locked --release -p mcpmuxd -p mcpmux-cli && \
    mkdir /out && cp target/release/mcpmuxd target/release/mcpmux-cli /out/
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libssl3 libdbus-1-3 && \
    rm -rf /var/lib/apt/lists/* && useradd --uid 10001 --create-home mux && mkdir /data && chown mux /data
COPY --from=build /out/ /usr/local/bin/
ENV MCPMUX_DATA_DIR=/data
USER mux
ENTRYPOINT ["mcpmuxd"]
CMD ["--key-provider","file"]
