FROM rust:1.93-bookworm AS builder

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY web/static ./web/static
COPY web/templates ./web/templates

RUN cargo build --locked --release -p cinerecord-server

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/config /app/data

COPY --from=builder /src/target/release/cinerecord-server /usr/local/bin/cinerecord

# Same folders, port and user as the Python image, so existing volumes keep working
# (their files are owned by root).
WORKDIR /app
ENV CINERECORD_HOME=/app \
    CINERECORD_HOST=0.0.0.0 \
    CINERECORD_PORT=8000 \
    RUST_LOG=info,tower_http=warn

VOLUME ["/app/config", "/app/data"]
EXPOSE 8000

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl --fail --silent http://127.0.0.1:${CINERECORD_PORT}/api/v2/health || exit 1

ENTRYPOINT ["/usr/local/bin/cinerecord"]
