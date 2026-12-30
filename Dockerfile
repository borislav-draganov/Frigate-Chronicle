# syntax=docker/dockerfile:1

FROM rust:1-alpine AS builder

WORKDIR /src

# Cache dependency compilation separately from source edits.
COPY Cargo.toml Cargo.lock ./
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    mkdir -p src && printf 'fn main() {}\n' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
COPY assets ./assets
RUN --mount=type=cache,id=cargo-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=cargo-git,target=/usr/local/cargo/git,sharing=locked \
    cargo clean --release -p frigate-chronicle \
    && cargo build --release --locked \
    && cp /src/target/release/frigate-chronicle /usr/local/bin/frigate-chronicle \
    && /usr/local/bin/frigate-chronicle --version | grep -q "^frigate-chronicle "

FROM rclone/rclone:latest AS rclone

FROM alpine:latest AS runtime

RUN apk add --no-cache ca-certificates tzdata \
    && addgroup -g 1000 app \
    && adduser -u 1000 -G app -D -H -s /sbin/nologin app \
    && mkdir -p /app /data/queue /data/state \
    && chown -R app:app /app /data

COPY --from=rclone /usr/local/bin/rclone /usr/local/bin/rclone
COPY --from=builder /usr/local/bin/frigate-chronicle /usr/local/bin/frigate-chronicle

USER app:app
WORKDIR /app

ENV FRIGATE_CHRONICLE_CONFIG=/app/config.toml \
    STORAGE_QUEUE_DIR=/data/queue \
    STORAGE_STATE_DIR=/data/state

HEALTHCHECK --interval=60s --timeout=10s --start-period=30s --retries=3 \
    CMD test -n "$(find "${STORAGE_STATE_DIR:-/data/state}/heartbeat" -mmin -5 2>/dev/null)"

ENTRYPOINT ["frigate-chronicle"]
