#!/usr/bin/env bash
# Build Zacord (GPUI) thành một file .AppImage self-contained (GUI + backend + thư viện phụ thuộc).
#
#   ./zacord-gpui/packaging/build-appimage.sh
#
# Yêu cầu: cargo và INTERNET lần đầu (tải linuxdeploy + appimagetool).
# Không cần FUSE: chạy các tool bằng --appimage-extract-and-run.
set -euo pipefail

SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"   # .../zca-rs/zacord-gpui
ROOT="$(cd "$SRC/.." && pwd)"                            # .../zca-rs
BUILD="${BUILD:-/tmp/zacord-gpui-appimage}"
APPDIR="$BUILD/AppDir"
OUT="${OUT:-$ROOT/dist}"
TOOLS="${TOOLS:-$HOME/.cache/zacord-appimage-tools}"
export APPIMAGE_EXTRACT_AND_RUN=1
ARCH="$(uname -m)"

echo "▶ [1/5] Build backend + GUI (release)..."
( cd "$ROOT" && cargo build --release -p zca-server )
( cd "$ROOT/crates/locord-server" && env -u CARGO_TARGET_DIR cargo build --release )   # backend Lotus Chat
( cd "$ROOT/crates/telecord-server" && env -u CARGO_TARGET_DIR cargo build --release ) # backend Telegram
( cd "$SRC" && cargo build --release )

echo "▶ [2/5] Dựng AppDir..."
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin"
cp "$SRC/target/release/zacord-gpui"  "$APPDIR/usr/bin/zacord-bin"
cp "$ROOT/target/release/zca-server"  "$APPDIR/usr/bin/zca-server"
cp "$ROOT/crates/locord-server/target/release/locord-server" "$APPDIR/usr/bin/locord-server"
cp "$ROOT/crates/telecord-server/target/release/telecord-server" "$APPDIR/usr/bin/telecord-server"
# icon + desktop (linuxdeploy cần ở root AppDir)
cp "$SRC/assets/zacord-icon-256.png" "$APPDIR/zacord.png"
install -Dm644 "$SRC/assets/zacord-icon-256.png" \
	"$APPDIR/usr/share/icons/hicolor/256x256/apps/zacord.png"
cp "$SRC/packaging/zacord.desktop" "$APPDIR/zacord.desktop"

echo "▶ [3/5] Tải tool đóng gói (nếu chưa có)..."
mkdir -p "$TOOLS"
fetch() { # url dest
	[ -x "$2" ] && return 0
	echo "  tải $(basename "$2")"; curl -fL# -o "$2" "$1"; chmod +x "$2"
}
fetch "https://github.com/linuxdeploy/linuxdeploy/releases/download/continuous/linuxdeploy-$ARCH.AppImage" \
	"$TOOLS/linuxdeploy"

echo "▶ [4/5] Bundle deps (linuxdeploy)..."
# Vulkan loader/driver và GL là của hệ thống (linuxdeploy tự loại theo excludelist) — không bundle.
"$TOOLS/linuxdeploy" \
	--appdir "$APPDIR" \
	--executable "$APPDIR/usr/bin/zacord-bin" \
	--executable "$APPDIR/usr/bin/zca-server" \
	--executable "$APPDIR/usr/bin/locord-server" \
	--executable "$APPDIR/usr/bin/telecord-server" \
	--desktop-file "$APPDIR/zacord.desktop" \
	--icon-file "$APPDIR/zacord.png" \
	--custom-apprun "$SRC/packaging/zacord-launcher.sh"

echo "▶ [5/5] Tạo .AppImage..."
fetch "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$ARCH.AppImage" \
	"$TOOLS/appimagetool"
mkdir -p "$OUT"
ARCH="$ARCH" "$TOOLS/appimagetool" "$APPDIR" "$OUT/Zacord-gpui-$ARCH.AppImage"
echo "✓ Xong: $OUT/Zacord-gpui-$ARCH.AppImage"
echo "  Chạy: chmod +x $OUT/Zacord-gpui-$ARCH.AppImage && $OUT/Zacord-gpui-$ARCH.AppImage"
