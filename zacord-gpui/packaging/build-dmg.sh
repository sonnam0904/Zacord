#!/usr/bin/env bash
# Build Zacord thành ứng dụng macOS (Zacord.app) đóng trong ảnh đĩa .dmg — CHẠY TRÊN macOS
# (GPUI dùng Metal + SDK của Xcode, không build chéo từ Linux được). CI: .github/workflows/release.yml.
#
#   ./zacord-gpui/packaging/build-dmg.sh            # bản universal (Apple Silicon + Intel)
#   ARCHS="aarch64" ./zacord-gpui/packaging/build-dmg.sh   # chỉ một kiến trúc (nhanh hơn)
#
# Không tự nâng phiên bản (khác build-deb.sh): dùng đúng `version` trong zacord-gpui/Cargo.toml.
# .app gồm GUI + backend zca-server (Zalo) + locord-server (Lotus Chat) + telecord-server (Telegram); GUI tự bật các server đi kèm khi
# mở (src/server_launch.rs).
# Công cụ ngoài ĐÓNG KÈM trong Contents/Resources/tools (app tự thêm vào PATH) → cài xong dùng ngay:
# mpv (video / âm thanh), pdftoppm (xem PDF), 7zz (sao lưu .7z) — lấy từ Homebrew, dylibbundler gom
# các .dylib phụ thuộc vào tools/lib. Cần Homebrew trên máy build (`brew` có sẵn trên runner GitHub).
# Công cụ theo kiến trúc của máy build (runner Intel → x86_64; Apple Silicon chạy qua Rosetta 2).
# Không ký số (ký ad-hoc) → lần đầu mở: chuột phải Zacord.app → Open.
set -euo pipefail

SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"   # .../zca-rs/zacord-gpui
ROOT="$(cd "$SRC/.." && pwd)"                            # .../zca-rs
OUT="${OUT:-$ROOT/dist}"
BUILD="${BUILD:-$ROOT/target/zacord-dmg}"
ARCHS="${ARCHS:-aarch64 x86_64}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"

[ "$(uname -s)" = "Darwin" ] || { echo "✗ build-dmg.sh phải chạy trên macOS" >&2; exit 1; }
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$SRC/Cargo.toml" | head -1)"
read -ra arch_list <<<"$ARCHS"
if [ "${#arch_list[@]}" -gt 1 ]; then SUFFIX=universal; else SUFFIX="${arch_list[0]/aarch64/arm64}"; fi
DMG="$OUT/Zacord-${VERSION}-macos-${SUFFIX}.dmg"

gui_bins=(); srv_bins=(); lotus_bins=(); telegram_bins=()
for arch in $ARCHS; do
	target="${arch}-apple-darwin"
	rustup target add "$target" >/dev/null
	echo "▶ Build zca-server ($target)..."
	( cd "$ROOT" && cargo build --release -p zca-server --target "$target" )
	echo "▶ Build locord-server ($target)..."
	( cd "$ROOT/crates/locord-server" && env -u CARGO_TARGET_DIR cargo build --release --target "$target" )
	lotus_bins+=("$ROOT/crates/locord-server/target/$target/release/locord-server")
	echo "▶ Build telecord-server ($target)..."
	( cd "$ROOT/crates/telecord-server" && env -u CARGO_TARGET_DIR cargo build --release --target "$target" )
	telegram_bins+=("$ROOT/crates/telecord-server/target/$target/release/telecord-server")
	echo "▶ Build GUI ($target)..."
	( cd "$SRC" && cargo build --release --target "$target" )
	srv_bins+=("$ROOT/target/$target/release/zca-server")
	gui_bins+=("$SRC/target/$target/release/zacord-gpui")
done

APP="$BUILD/Zacord.app"
rm -rf "$BUILD"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$OUT"
# Gộp các kiến trúc thành binary universal (một kiến trúc → chép thẳng).
lipo -create -output "$APP/Contents/MacOS/Zacord" "${gui_bins[@]}"
lipo -create -output "$APP/Contents/MacOS/zca-server" "${srv_bins[@]}"
lipo -create -output "$APP/Contents/MacOS/locord-server" "${lotus_bins[@]}"
lipo -create -output "$APP/Contents/MacOS/telecord-server" "${telegram_bins[@]}"
chmod 755 "$APP/Contents/MacOS/"*

echo "▶ Đóng kèm công cụ (mpv, pdftoppm, 7zz)..."
command -v brew >/dev/null || { echo "✗ Cần Homebrew (https://brew.sh) để đóng kèm công cụ" >&2; exit 1; }
brew install --quiet mpv poppler sevenzip dylibbundler >/dev/null
TOOLS="$APP/Contents/Resources/tools"
mkdir -p "$TOOLS/lib"
BREW="$(brew --prefix)"
for t in mpv pdftoppm 7zz; do
	cp "$BREW/bin/$t" "$TOOLS/$t"
	chmod 755 "$TOOLS/$t"
done
# Chép mọi .dylib (ngoài thư viện hệ thống) vào tools/lib, sửa đường dẫn nạp → @executable_path/lib.
dylibbundler --overwrite-dir --bundle-deps --create-dir \
	-x "$TOOLS/mpv" -x "$TOOLS/pdftoppm" -x "$TOOLS/7zz" \
	-d "$TOOLS/lib" -p "@executable_path/lib/" -s "$BREW/lib" >/dev/null
# Đổi install name làm hỏng chữ ký → ký ad-hoc lại từng file.
find "$TOOLS" -type f \( -name '*.dylib' -o -perm -u+x \) -exec codesign --force --sign - {} \; 2>/dev/null
for t in mpv pdftoppm 7zz; do
	"$TOOLS/$t" --version >/dev/null 2>&1 || "$TOOLS/$t" -v >/dev/null 2>&1 || "$TOOLS/$t" i >/dev/null 2>&1 ||
		{ echo "✗ tools/$t không chạy được sau khi đóng kèm" >&2; otool -L "$TOOLS/$t" >&2; exit 1; }
done
echo "  tools/: $(du -sh "$TOOLS" | cut -f1)"

# Chỉ chạy thử được khi binary có kiến trúc của máy build (bản arm64 thuần build trên runner Intel
# thì không chạy được) → khi đó kiểm tra chuỗi phiên bản nhúng trong binary thay thế.
host_arch="$(uname -m)"; [ "$host_arch" = arm64 ] && host_arch=aarch64
if [[ " $ARCHS " == *" $host_arch "* ]]; then
	BUILT="$("$APP/Contents/MacOS/Zacord" --version)"
	echo "  GUI: $BUILT"
	[[ "$BUILT" == "zacord-gpui $VERSION"* ]] || { echo "✗ binary báo phiên bản khác Cargo.toml ($VERSION)" >&2; exit 1; }
else
	echo "  GUI: $(lipo -archs "$APP/Contents/MacOS/Zacord") (không chạy thử được trên máy $host_arch)"
	grep -aq "$VERSION" "$APP/Contents/MacOS/Zacord" || { echo "✗ không thấy phiên bản $VERSION trong binary" >&2; exit 1; }
fi

# Icon .icns từ bộ PNG có sẵn.
ICONSET="$BUILD/zacord.iconset"
mkdir -p "$ICONSET"
for sz in 16 32 128 256 512; do
	cp "$SRC/assets/zacord-icon-$sz.png" "$ICONSET/icon_${sz}x${sz}.png"
done
for sz in 16 128 256; do
	cp "$SRC/assets/zacord-icon-$((sz * 2)).png" "$ICONSET/icon_${sz}x${sz}@2x.png"
done
cp "$SRC/assets/zacord-icon-64.png" "$ICONSET/icon_32x32@2x.png"
iconutil -c icns -o "$APP/Contents/Resources/zacord.icns" "$ICONSET"

cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key><string>Zacord</string>
	<key>CFBundleDisplayName</key><string>Zacord</string>
	<key>CFBundleIdentifier</key><string>vn.zacord.app</string>
	<key>CFBundleExecutable</key><string>Zacord</string>
	<key>CFBundleIconFile</key><string>zacord</string>
	<key>CFBundlePackageType</key><string>APPL</string>
	<key>CFBundleShortVersionString</key><string>${VERSION}</string>
	<key>CFBundleVersion</key><string>${VERSION}</string>
	<key>LSMinimumSystemVersion</key><string>${MACOSX_DEPLOYMENT_TARGET}</string>
	<key>LSApplicationCategoryType</key><string>public.app-category.social-networking</string>
	<key>NSHighResolutionCapable</key><true/>
	<key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST

# Ký ad-hoc (bắt buộc với binary arm64; không phải chữ ký Developer ID → Gatekeeper vẫn hỏi lần đầu).
codesign --force --sign - "$APP/Contents/MacOS/zca-server"
codesign --force --sign - "$APP/Contents/MacOS/locord-server"
codesign --force --sign - "$APP/Contents/MacOS/telecord-server"
codesign --force --deep --sign - "$APP"

# Ảnh đĩa: Zacord.app + lối tắt tới /Applications (kéo-thả để cài).
STAGE="$BUILD/dmg"
mkdir -p "$STAGE"
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
hdiutil create -volname "Zacord $VERSION" -srcfolder "$STAGE" -ov -format UDZO "$DMG" >/dev/null
echo "✓ Xong: $DMG"
