#!/usr/bin/env bash
# Zacord launcher — khởi động backend zca-server rồi mở GUI.
#
# Dùng chung cho cả gói .deb (/usr/bin/zacord) lẫn .AppImage (AppRun). Tự dò vị trí 2 binary
# (zca-server + zacord-bin) quanh chỗ đặt script, nên không phụ thuộc đường cài tuyệt đối.
set -euo pipefail

SELF="$(readlink -f "$0")"
HERE="$(dirname "$SELF")"

# AppImage: nạp các hook env (LD_LIBRARY_PATH…) do linuxdeploy sinh, nếu có.
# Vô hại với .deb (không có thư mục này).
if [ -d "$HERE/apprun-hooks" ]; then
    export APPDIR="${APPDIR:-$HERE}"
    for h in "$HERE"/apprun-hooks/*.sh; do [ -r "$h" ] && . "$h"; done
fi

# Dò thư mục chứa binary thật (zca-server). Hỗ trợ layout .deb và AppDir.
LIBDIR=""
for d in \
    "$HERE/../lib/zacord" \
    "$HERE/usr/lib/zacord" \
    "$HERE/usr/bin" \
    "$HERE/bin" \
    "$HERE"; do
    if [ -x "$d/zca-server" ]; then LIBDIR="$(readlink -f "$d")"; break; fi
done
if [ -z "$LIBDIR" ]; then
    echo "zacord: không tìm thấy zca-server quanh $HERE" >&2
    exit 1
fi
GUI="$LIBDIR/zacord-bin"
SERVER="$LIBDIR/zca-server"

# Cổng: mặc định 29467 (đổi bằng ZACORD_PORT). Cổng đã bị chương trình khác chiếm → tự dò cổng trống kế
# tiếp (tối đa ZACORD_PORT_TRIES cổng) và GUI dùng đúng cổng đó. Server vừa khởi động lưu cổng + pid
# vào thư mục dữ liệu: mở thêm cửa sổ khi server của chính Zacord còn chạy → dùng lại, không mở server
# thứ hai trên cùng DB (hai server cùng phiên Zalo sẽ đá nhau: "Another connection is opened").
BASE_PORT="${ZACORD_PORT:-29467}"
TRIES="${ZACORD_PORT_TRIES:-50}"
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/zacord"
PORT_FILE="$DATA_DIR/server.port"
PID_FILE="$DATA_DIR/server.pid"
mkdir -p "$DATA_DIR"

health() { curl -s -m 1 "http://127.0.0.1:$1/healthz" >/dev/null 2>&1; }

# Có tiến trình nào đang LẮNG NGHE cổng $1 (mọi địa chỉ, IPv4/IPv6)?
port_busy() {
    if command -v ss >/dev/null 2>&1; then
        [ -n "$(ss -Hltn "sport = :$1" 2>/dev/null)" ]
    else
        (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null
    fi
}

# pid $1 còn sống và đúng là zca-server của gói này?
is_our_server() {
    [ -n "${1:-}" ] && kill -0 "$1" 2>/dev/null &&
        [ "$(readlink -f "/proc/$1/exe" 2>/dev/null)" = "$(readlink -f "$SERVER")" ]
}

PORT=""
STARTED_SERVER=0

# pid $1 là zca-server của gói này nhưng binary đã bị THAY (vừa cài bản .deb mới khi app cũ còn chạy)?
is_stale_server() {
    [ -n "${1:-}" ] && kill -0 "$1" 2>/dev/null &&
        [ "$(readlink "/proc/$1/exe" 2>/dev/null)" = "$(readlink -f "$SERVER") (deleted)" ]
}

# 1) Server Zacord đã chạy sẵn (cửa sổ khác) → dùng lại cổng của nó.
#    Server của bản CŨ (sau khi nâng cấp gói) → tắt nó rồi chạy bản mới, không để 2 server cùng DB.
if [ -r "$PORT_FILE" ] && [ -r "$PID_FILE" ]; then
    old_port="$(cat "$PORT_FILE")"
    old_pid="$(cat "$PID_FILE")"
    if is_our_server "$old_pid" && health "$old_port"; then
        PORT="$old_port"
    elif is_stale_server "$old_pid"; then
        echo "zacord: tắt zca-server của phiên bản cũ (pid $old_pid) sau khi nâng cấp" >&2
        kill "$old_pid" 2>/dev/null || true
        for _ in $(seq 1 20); do kill -0 "$old_pid" 2>/dev/null || break; sleep 0.25; done
        kill -9 "$old_pid" 2>/dev/null || true
    fi
fi

# 2) Chưa có → khởi động server ở cổng trống đầu tiên từ BASE_PORT.
if [ -z "$PORT" ]; then
    rm -f "$PORT_FILE" "$PID_FILE"
    p="$BASE_PORT"
    last=$((BASE_PORT + TRIES - 1))
    while [ "$p" -le "$last" ] && [ "$p" -le 65535 ]; do
        if port_busy "$p"; then
            p=$((p + 1))
            continue
        fi
        SQLITE_PATH="$DATA_DIR/zca.db" \
            "$SERVER" --port "$p" >"$DATA_DIR/server.log" 2>&1 &
        SERVER_PID=$!
        ok=0
        for _ in $(seq 1 60); do
            # Server thoát sớm: thường do vừa bị chương trình khác giành cổng → thử cổng kế.
            kill -0 "$SERVER_PID" 2>/dev/null || break
            if health "$p"; then ok=1; break; fi
            sleep 0.5
        done
        if [ "$ok" = "1" ]; then
            PORT="$p"
            STARTED_SERVER=1
            echo "$PORT" >"$PORT_FILE"
            echo "$SERVER_PID" >"$PID_FILE"
            break
        fi
        if kill -0 "$SERVER_PID" 2>/dev/null; then
            # Còn sống mà 30s chưa trả /healthz → treo; không thử tiếp kẻo mở nhiều server.
            kill "$SERVER_PID" 2>/dev/null || true
            echo "zacord: zca-server không phản hồi trên cổng $p, xem $DATA_DIR/server.log" >&2
            exit 1
        fi
        if ! grep -qiE "address (already )?in use|addrinuse|os error 98" "$DATA_DIR/server.log" 2>/dev/null; then
            echo "zacord: zca-server thoát sớm, xem $DATA_DIR/server.log" >&2
            exit 1
        fi
        p=$((p + 1))
    done
    if [ -z "$PORT" ]; then
        echo "zacord: không tìm được cổng trống trong $BASE_PORT–$last (đặt ZACORD_PORT=<cổng> để chọn dải khác)" >&2
        exit 1
    fi
fi
BASE="http://127.0.0.1:${PORT}"
[ "$PORT" != "$BASE_PORT" ] && echo "zacord: cổng $BASE_PORT đang bận → dùng cổng $PORT" >&2

# Dọn server (chỉ cái do ta khởi động) khi GUI đóng.
cleanup() {
    if [ "$STARTED_SERVER" = "1" ] && kill -0 "${SERVER_PID:-0}" 2>/dev/null; then
        kill "$SERVER_PID" 2>/dev/null || true
        rm -f "$PORT_FILE" "$PID_FILE"
    fi
}
trap cleanup EXIT INT TERM

# Chạy GUI ở foreground (KHÔNG exec) để trap cleanup còn chạy được khi GUI đóng.
"$GUI" "$BASE"
