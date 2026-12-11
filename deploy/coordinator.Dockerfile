# Coordinator: landing page, downloads, registry API.
# Build from the repository root:  docker build -f deploy/coordinator.Dockerfile .
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p swarmshare-server \
 && cp target/release/swarmshare-server /swarmshare-server \
 && mkdir -p /data-dir

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /swarmshare-server /usr/local/bin/swarmshare-server
# Owned by the distroless "nonroot" user so a fresh named volume is writable.
COPY --from=build --chown=65532:65532 /data-dir /var/lib/swarmshare
ENV BIND=0.0.0.0:8080 DOWNLOADS_DIR=/srv/downloads DATA_DIR=/var/lib/swarmshare RUST_LOG=info
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/swarmshare-server"]
