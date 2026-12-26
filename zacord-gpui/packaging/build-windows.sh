#!/usr/bin/env bash
# Build Zacord cho Windows x64 — CHẠY TRÊN Windows (Git Bash; CI: .github/workflows/release.yml).
#   → dist/Zacord-<ver>-windows-x64-setup.exe  (bộ cài Inno Setup: Start Menu + icon màn hình nền)
#   → dist/Zacord-<ver>-windows-x64-portable.zip (giải nén là chạy)
#
# Không tự nâng phiên bản: dùng đúng `version` trong zacord-gpui/Cargo.toml.
# Zacord.exe tự bật zca-server.exe đặt cạnh nó (src/server_launch.rs). Công cụ ngoài được ĐÓNG KÈM
# trong tools/ (app tự thêm vào PATH) → cài xong dùng được ngay: mpv (video / âm thanh), poppler
# pdftoppm (xem PDF), 7-Zip (sao lưu .7z). Không ký số → SmartScreen
# có thể cảnh báo lần đầu: "More info" → "Run anyway".
set -euo pipefail

SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"   # .../zca-rs/zacord-gpui
ROOT="$(cd "$SRC/.." && pwd)"                            # .../zca-rs
OUT="${OUT:-$ROOT/dist}"
STAGE="${STAGE:-$ROOT/target/zacord-windows}"
TARGET="x86_64-pc-windows-msvc"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$SRC/Cargo.toml" | head -1)"

echo "▶ Build zca-server ($TARGET)..."
( cd "$ROOT" && cargo build --release -p zca-server --target "$TARGET" )
echo "▶ Build locord-server — Lotus Chat ($TARGET)..."
( cd "$ROOT/crates/locord-server" && env -u CARGO_TARGET_DIR cargo build --release --target "$TARGET" )
echo "▶ Build telecord-server — Telegram ($TARGET)..."
( cd "$ROOT/crates/telecord-server" && env -u CARGO_TARGET_DIR cargo build --release --target "$TARGET" )
echo "▶ Build GUI ($TARGET)..."
( cd "$SRC" && cargo build --release --target "$TARGET" )

rm -rf "$STAGE"
mkdir -p "$STAGE" "$OUT"
cp "$SRC/target/$TARGET/release/zacord-gpui.exe" "$STAGE/Zacord.exe"
cp "$ROOT/target/$TARGET/release/zca-server.exe" "$STAGE/zca-server.exe"
cp "$ROOT/crates/locord-server/target/$TARGET/release/locord-server.exe" "$STAGE/locord-server.exe"
cp "$ROOT/crates/telecord-server/target/$TARGET/release/telecord-server.exe" "$STAGE/telecord-server.exe"
cp "$SRC/assets/zacord-icon.ico" "$STAGE/zacord.ico"

echo "▶ Đóng kèm công cụ (mpv, pdftoppm, 7-Zip)..."
TOOLS="$STAGE/tools"
DL="$ROOT/target/zacord-windows-dl"
mkdir -p "$TOOLS" "$DL"
SEVENZ="/c/Program Files/7-Zip/7z.exe"
[ -x "$SEVENZ" ] || { echo "✗ Cần 7-Zip (C:\\Program Files\\7-Zip) để giải nén công cụ" >&2; exit 1; }
# URL tải asset mới nhất của một release GitHub khớp regex (GH_TOKEN nếu có → tránh giới hạn API).
latest_asset() {
	local auth=()
	[ -n "${GH_TOKEN:-}" ] && auth=(-H "Authorization: Bearer $GH_TOKEN")
	curl -fsSL "${auth[@]}" "https://api.github.com/repos/$1/releases/latest" |
		grep -oE '"browser_download_url": *"[^"]+"' | sed 's/.*"\(https[^"]*\)"/\1/' | grep -E "$2" | head -1
}
# mpv (bản dựng tĩnh của shinchiro: một file mpv.exe, không cần DLL).
MPV_URL="$(latest_asset shinchiro/mpv-winbuild-cmake '/mpv-x86_64-[0-9]{8}-git-[0-9a-f]+\.7z$')"
[ -n "$MPV_URL" ] || { echo "✗ Không tìm được bản mpv cho Windows" >&2; exit 1; }
curl -fsSL -o "$DL/mpv.7z" "$MPV_URL"
"$SEVENZ" e -y -o"$(cygpath -w "$TOOLS")" "$(cygpath -w "$DL/mpv.7z")" mpv.exe >/dev/null
# poppler (pdftoppm + DLL của nó).
POP_URL="$(latest_asset oschwartz10612/poppler-windows '/Release-[0-9.]+-[0-9]+\.zip$')"
[ -n "$POP_URL" ] || { echo "✗ Không tìm được bản poppler cho Windows" >&2; exit 1; }
curl -fsSL -o "$DL/poppler.zip" "$POP_URL"
rm -rf "$DL/poppler" && "$SEVENZ" x -y -o"$(cygpath -w "$DL/poppler")" "$(cygpath -w "$DL/poppler.zip")" >/dev/null
cp "$(find "$DL/poppler" -path '*Library/bin' -type d | head -1)"/* "$TOOLS/"
# 7-Zip (LGPL) — cho sao lưu / khôi phục .7z của zca-server.
cp "/c/Program Files/7-Zip/7z.exe" "/c/Program Files/7-Zip/7z.dll" "$TOOLS/"
for t in mpv.exe pdftoppm.exe 7z.exe; do [ -f "$TOOLS/$t" ] || { echo "✗ thiếu tools/$t" >&2; exit 1; }; done
echo "  tools/: $(ls "$TOOLS" | wc -l) file, $(du -sh "$TOOLS" | cut -f1)"

echo "▶ Đóng gói portable .zip..."
ZIP="$OUT/Zacord-${VERSION}-windows-x64-portable.zip"
rm -f "$ZIP"
# PowerShell có sẵn trên mọi máy Windows (Git Bash không kèm `zip`).
powershell -NoProfile -Command "Compress-Archive -Path '$(cygpath -w "$STAGE")\\*' -DestinationPath '$(cygpath -w "$ZIP")'"

echo "▶ Đóng gói bộ cài (Inno Setup)..."
ISCC="${ISCC:-}"
if [ -z "$ISCC" ]; then
	for c in "/c/Program Files (x86)/Inno Setup 6/ISCC.exe" "/c/Program Files/Inno Setup 6/ISCC.exe"; do
		[ -x "$c" ] && ISCC="$c" && break
	done
fi
[ -n "$ISCC" ] || { echo "✗ Không thấy Inno Setup 6 (choco install innosetup)" >&2; exit 1; }
# MSYS2_ARG_CONV_EXCL: không để Git Bash đổi "/Q", "/D…" thành đường dẫn Windows (ISCC sẽ tưởng là thêm script).
MSYS2_ARG_CONV_EXCL='*' "$ISCC" /Q "/DAppVersion=$VERSION" "/DStageDir=$(cygpath -w "$STAGE")" "/DOutDir=$(cygpath -w "$OUT")" \
	"$(cygpath -w "$SRC/packaging/windows/zacord.iss")"

echo "✓ Xong:"
echo "  $OUT/Zacord-${VERSION}-windows-x64-setup.exe"
echo "  $ZIP"
