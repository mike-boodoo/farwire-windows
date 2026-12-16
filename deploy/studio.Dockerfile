# farwire cloud studio on Render (or any host that puts HTTPS in front of a web service).
# The Nanofax website's Studio page sends recorded takes here for pitch correction:
#   https://<service>.onrender.com/v1/autotune
# See render.yaml at the repository root, and deploy/README.md.

FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p farwire --bin studio

FROM debian:bookworm-slim
RUN useradd --system farwire
COPY --from=build /src/target/release/studio /usr/local/bin/farwire-studio
USER farwire
# Listens on $PORT (Render sets it). FARWIRE_STUDIO_ORIGINS (comma separated) sets the
# web origins allowed to call it; the default is the Nanofax site and localhost.
CMD ["/usr/local/bin/farwire-studio"]
