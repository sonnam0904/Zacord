#!/usr/bin/env bash
# Zacord (GPUI) — build + chạy (TRONG TERMINAL CỦA BẠN, cần desktop/display thật).
#
#   ./zacord-gpui/run.sh
#
# Tự: build zca-server + locord-server + telecord-server → RESTART server :29467 (Zalo), :3003 (Lotus Chat) và
# :3004 (Telegram) → build Zacord GPUI → mở app. LOTUS_DEMO=1 → locord-server chạy dữ liệu mẫu (không nối máy
# chủ Lotus thật). TELEGRAM_API_ID / TELEGRAM_API_HASH → dùng cặp khác thay cho cặp có sẵn.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"   # .../zca-rs/zacord-gpui
ROOT="$(cd "$HERE/.." && pwd)"                          # .../zca-rs
PORT="${PORT:-29467}"
LOTUS_PORT="${LOTUS_PORT:-3003}"
TELEGRAM_PORT="${TELEGRAM_PORT:-3004}"

echo "▶ Build zca-server..."
( cd "$ROOT" && cargo build -p zca-server )

# LUÔN restart server để chạy đúng binary vừa build (nếu không, server cũ còn sống sẽ dùng code cũ).
echo "▶ Restart zca-server trên :$PORT..."
pkill -f "zca-server --port $PORT" 2>/dev/null || true
# Chờ server cũ thoát HẲN (tối đa 5s) rồi mới chạy bản mới — còn sót một tiến trình là hai server
# tranh nhau cùng phiên Zalo ("Another connection is opened"), kết nối bị đá liên tục.
for _ in $(seq 1 10); do pgrep -f "zca-server --port $PORT" >/dev/null || break; sleep 0.5; done
pkill -9 -f "zca-server --port $PORT" 2>/dev/null || true
sleep 0.5
( cd "$ROOT" && ./target/debug/zca-server --port "$PORT" >/tmp/zacord-server.log 2>&1 & )
for _ in $(seq 1 30); do curl -s -m 1 "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break || sleep 0.5; done
echo "  server UP (log: /tmp/zacord-server.log)"

echo "▶ Build locord-server (Lotus Chat)..."
( cd "$ROOT/crates/locord-server" && env -u CARGO_TARGET_DIR cargo build )
echo "▶ Restart locord-server trên :$LOTUS_PORT..."
pkill -f "locord-server --port $LOTUS_PORT" 2>/dev/null || true
sleep 0.3
LOTUS_ARGS=(--port "$LOTUS_PORT")
[ -n "${LOTUS_DEMO:-}" ] && LOTUS_ARGS+=(--demo)
"$ROOT/crates/locord-server/target/debug/locord-server" "${LOTUS_ARGS[@]}" >/tmp/locord-server.log 2>&1 &
for _ in $(seq 1 30); do curl -s -m 1 "http://127.0.0.1:$LOTUS_PORT/healthz" >/dev/null 2>&1 && break || sleep 0.2; done
echo "  server UP (log: /tmp/locord-server.log)"

echo "▶ Build telecord-server (Telegram)..."
( cd "$ROOT/crates/telecord-server" && env -u CARGO_TARGET_DIR cargo build )
echo "▶ Restart telecord-server trên :$TELEGRAM_PORT..."
pkill -f "telecord-server --port $TELEGRAM_PORT" 2>/dev/null || true
sleep 0.3
"$ROOT/crates/telecord-server/target/debug/telecord-server" --port "$TELEGRAM_PORT" >/tmp/telecord-server.log 2>&1 &
for _ in $(seq 1 30); do curl -s -m 1 "http://127.0.0.1:$TELEGRAM_PORT/healthz" >/dev/null 2>&1 && break || sleep 0.2; done
echo "  server UP (log: /tmp/telecord-server.log)"

echo "▶ Build Zacord (GPUI)..."
( cd "$HERE" && cargo build )
echo "  OK: $HERE/target/debug/zacord-gpui"

echo "▶ Mở Zacord → quét QR bằng Zalo để đăng nhập; bấm icon Lotus / Telegram trên rail để đăng nhập thêm."
exec "$HERE/target/debug/zacord-gpui" "http://127.0.0.1:$PORT" "http://127.0.0.1:$LOTUS_PORT" "http://127.0.0.1:$TELEGRAM_PORT"
