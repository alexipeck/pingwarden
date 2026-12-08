# Runtime image only: the binary is compiled outside Docker as a fully static
# executable with the x86_64-unknown-linux-musl target
#   cargo build --release --locked --target x86_64-unknown-linux-musl
# and copied into an empty image. Nothing else is in it: no shell, no libc,
# no package manager. Build context = repo root (or the unpacked deploy kit,
# which uses the same layout).
FROM scratch

ARG VERSION=dev
COPY target/x86_64-unknown-linux-musl/release/pingwarden /pingwarden
COPY LICENSE-MIT LICENSE-APACHE web/vendor/uPlot.LICENSE /licenses/

ENV DATA_DIR=/data \
    PORT=7717

LABEL org.opencontainers.image.title="Pingwarden" \
      org.opencontainers.image.description="Internet uptime monitor: probes public DNS resolvers and charts outages, latency and packet loss" \
      org.opencontainers.image.version="${VERSION}" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.source="https://github.com/alexipeck/pingwarden"

EXPOSE 7717
VOLUME /data
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 CMD ["/pingwarden", "healthcheck"]
# Starts as root only to open ICMP sockets and fix /data ownership, then
# drops to PUID:PGID (default 99:100, Unraid's nobody:users).
ENTRYPOINT ["/pingwarden"]
