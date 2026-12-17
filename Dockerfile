# zca-server — Rust port of zalo-personal. Multi-stage build.
#
# Storage is SQLite only (no MongoDB, no Kafka). rusqlite uses the "bundled" sqlite, so the
# builder just needs a C toolchain; no cmake/librdkafka.

# ---- builder ---------------------------------------------------------------------------
FROM rust:1.82-slim AS builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    gcc make pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Copy the whole workspace (zca-server depends on the sibling zca crate).
COPY Cargo.toml Cargo.lock* ./
COPY crates ./crates

RUN cargo build --release -p zca-server

# ---- runtime ---------------------------------------------------------------------------
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /build/target/release/zca-server /usr/local/bin/zca-server

# SQLite database directory (credentials + messages). Persist via a volume.
RUN mkdir -p /app/data
VOLUME ["/app/data"]
ENV SQLITE_PATH=/app/data/zca.db
# Nghe mọi địa chỉ TRONG container (mặc định của zca-server là 127.0.0.1 → port mapping không tới được).
# Khi chạy: publish ra loopback, vd `docker run -p 127.0.0.1:29467:29467 …` — API không có xác thực.
ENV ZCA_HOST=0.0.0.0

EXPOSE 29467

CMD ["zca-server"]
