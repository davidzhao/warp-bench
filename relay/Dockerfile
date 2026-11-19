# WebSocket baseline relay for warp-bench. Build from the repo root:
#   fly deploy --config relay/fly.toml --dockerfile relay/Dockerfile
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release -p ws-bench

FROM debian:bookworm-slim
COPY --from=build /src/target/release/ws-bench /usr/local/bin/ws-bench
ENV LISTEN=0.0.0.0:8080
EXPOSE 8080
CMD ["ws-bench", "relay"]
