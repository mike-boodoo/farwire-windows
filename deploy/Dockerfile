# farwire relay in a container. Build from the repository root:
#
#   docker build -f deploy/Dockerfile -t farwire-relay .
#   docker run -d --name farwire-relay -p 7447:7447 -v farwire:/data farwire-relay
#
# With TLS, mount the certificate and add the options, e.g.:
#
#   docker run -d -p 7447:7447 -p 443:443 -v farwire:/data \
#     -v /etc/letsencrypt:/etc/letsencrypt:ro farwire-relay \
#     0.0.0.0:7447 --data /data --tls 0.0.0.0:443 \
#     --cert /etc/letsencrypt/live/relay.example.com/fullchain.pem \
#     --key /etc/letsencrypt/live/relay.example.com/privkey.pem

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p farwire --bin relay

FROM debian:bookworm-slim
RUN useradd --system --home /data farwire && mkdir -p /data && chown farwire /data
COPY --from=build /src/target/release/relay /usr/local/bin/farwire-relay
USER farwire
VOLUME /data
EXPOSE 7447 443
ENTRYPOINT ["/usr/local/bin/farwire-relay"]
CMD ["0.0.0.0:7447", "--data", "/data"]
