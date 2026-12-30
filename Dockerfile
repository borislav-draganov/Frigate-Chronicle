FROM rust:1-bookworm AS builder

WORKDIR /src

# Cache dependency compilation separately from source edits.
COPY Cargo.toml Cargo.lock* ./
RUN mkdir -p src && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
COPY assets ./assets
RUN cargo clean --release -p frigate-chronicle \
    && touch src/main.rs \
    && cargo build --release --locked \
    && ./target/release/frigate-chronicle --version | grep -q "^frigate-chronicle "

FROM rclone/rclone:1 AS rclone

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 app \
    && useradd --uid 1000 --gid 1000 --no-create-home --shell /usr/sbin/nologin app \
    && mkdir -p /app /data/queue /data/state \
    && chown -R app:app /app /data

COPY --from=rclone /usr/local/bin/rclone /usr/local/bin/rclone
COPY --from=builder /src/target/release/frigate-chronicle /usr/local/bin/frigate-chronicle

USER app:app
WORKDIR /app

ENV FRIGATE_CHRONICLE_CONFIG=/app/config.toml \
    STORAGE_QUEUE_DIR=/data/queue \
    STORAGE_STATE_DIR=/data/state

HEALTHCHECK --interval=60s --timeout=10s --start-period=30s --retries=3 \
    CMD test -n "$(find "${STORAGE_STATE_DIR:-/data/state}/heartbeat" -mmin -5 2>/dev/null)"

ENTRYPOINT ["frigate-chronicle"]
