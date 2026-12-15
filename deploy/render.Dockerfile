# farwire relay on Render (or any host that puts HTTPS in front of a web service).
# Render terminates TLS and forwards WebSocket connections to $PORT; DAWs connect as
#   wss://<service>.onrender.com
# See render.yaml at the repository root, and deploy/README.md.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p farwire --bin relay

FROM debian:bookworm-slim
RUN useradd --system --home /data farwire && mkdir -p /data && chown farwire /data
COPY --from=build /src/target/release/relay /usr/local/bin/farwire-relay
USER farwire
# The relay replaces $PORT itself (Render sets PORT; 10000 when unset).
CMD ["/usr/local/bin/farwire-relay", "--no-plain", "--ws", "0.0.0.0:$PORT", "--trust-forwarded", "--data", "/data"]
