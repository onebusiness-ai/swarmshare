# iroh-relay, pinned to the iroh version the client uses.
FROM rust:1-bookworm AS build
ARG IROH_RELAY_VERSION=1.6.0
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo install iroh-relay --version ${IROH_RELAY_VERSION} --features server --locked --root /out

FROM gcr.io/distroless/cc-debian12
COPY --from=build /out/bin/iroh-relay /usr/local/bin/iroh-relay
EXPOSE 80 443 7842/udp
ENTRYPOINT ["/usr/local/bin/iroh-relay"]
CMD ["--config-path", "/etc/iroh-relay/relay.toml"]
