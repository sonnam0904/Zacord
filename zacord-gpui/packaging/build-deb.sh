#!/usr/bin/env bash
# Build Zacord (GPUI) thành một gói .deb (GUI + backend zca-server (Zalo) + locord-server (Lotus Chat)
# + telecord-server (Telegram) + launcher + icon). GUI tự bật locord-server / telecord-server đặt cạnh nó
# (src/server_launch.rs).
#
#   ./zacord-gpui/packaging/build-deb.sh [patch|minor|major|none|X.Y.Z[-pre]]
#
# Mỗi lần chạy TỰ NÂNG phiên bản (SemVer) trong zacord-gpui/Cargo.toml trước khi build:
#   patch (mặc định) 0.2.0 → 0.2.1   — sửa lỗi
#   minor            0.2.1 → 0.3.0   — thêm tính năng
#   major            0.3.0 → 1.0.0   — thay đổi phá vỡ
#   none             giữ nguyên      — build lại đúng bản hiện tại
#   X.Y.Z[-pre]      đặt số cụ thể (vd 1.0.0-rc.1)
# Có thể truyền qua env BUMP=... thay cho tham số. Build lỗi → trả Cargo.toml về số cũ.
#
# Yêu cầu: cargo, dpkg-deb. Không phụ thuộc Qt — GUI là một binary Rust (GPUI, render qua Vulkan).
set -euo pipefail

SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"   # .../zca-rs/zacord-gpui
ROOT="$(cd "$SRC/.." && pwd)"                            # .../zca-rs
BUILD="${BUILD:-/tmp/zacord-gpui-pkg}"
OUT="${OUT:-$ROOT/dist}"
# Phiên bản theo Semantic Versioning, nguồn DUY NHẤT: `version` trong zacord-gpui/Cargo.toml
# (app hiển thị cùng số này ở Cài đặt). Nâng: PATCH = sửa lỗi, MINOR = tính năng mới, MAJOR = thay đổi phá vỡ.
SEMVER_RE='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?$'
OLD_VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$SRC/Cargo.toml" | head -1)"
if ! [[ "$OLD_VERSION" =~ $SEMVER_RE ]]; then
	echo "✗ version \"$OLD_VERSION\" trong Cargo.toml không đúng SemVer (MAJOR.MINOR.PATCH[-pre])" >&2
	exit 1
fi
MAJOR="${BASH_REMATCH[1]}" MINOR="${BASH_REMATCH[2]}" PATCH="${BASH_REMATCH[3]}" PRE="${BASH_REMATCH[4]}"
BUMP="${1:-${BUMP:-patch}}"
case "$BUMP" in
	# Đang là pre-release (1.2.0-rc.1) → "patch" ra đúng bản chính 1.2.0 (như npm version).
	patch) if [ -n "$PRE" ]; then VERSION="$MAJOR.$MINOR.$PATCH"; else VERSION="$MAJOR.$MINOR.$((PATCH + 1))"; fi ;;
	minor) VERSION="$MAJOR.$((MINOR + 1)).0" ;;
	major) VERSION="$((MAJOR + 1)).0.0" ;;
	none)  VERSION="$OLD_VERSION" ;;
	*)
		if ! [[ "$BUMP" =~ $SEMVER_RE ]]; then
			echo "✗ tham số \"$BUMP\" không hợp lệ: dùng patch|minor|major|none hoặc X.Y.Z[-pre]" >&2
			exit 1
		fi
		VERSION="$BUMP" ;;
esac

set_version() { sed -i "0,/^version = \".*\"/s//version = \"$1\"/" "$SRC/Cargo.toml"; }
if [ "$VERSION" != "$OLD_VERSION" ]; then
	set_version "$VERSION"
	# Build hỏng giữa chừng → trả số cũ (không để Cargo.toml mang số của một gói không tồn tại).
	trap 'echo "✗ build lỗi → trả version về $OLD_VERSION" >&2; set_version "$OLD_VERSION"' ERR
	trap 'echo "✗ đã huỷ → trả version về $OLD_VERSION" >&2; set_version "$OLD_VERSION"; exit 130' INT TERM
	echo "▶ Phiên bản: $OLD_VERSION → $VERSION ($BUMP)"
else
	echo "▶ Phiên bản: $VERSION (giữ nguyên)"
fi
# Debian: pre-release phải xếp TRƯỚC bản chính → "1.2.0-rc.1" thành "1.2.0~rc.1".
DEB_VERSION="${VERSION/-/\~}"
ARCH="$(dpkg --print-architecture)"
PKG="$BUILD/zacord-gpui_${DEB_VERSION}_${ARCH}"

echo "▶ [1/5] Build backend zca-server — Zalo (release)..."
( cd "$ROOT" && cargo build --release -p zca-server )

echo "▶ [2/5] Build backend locord-server — Lotus Chat (release)..."
( cd "$ROOT/crates/locord-server" && env -u CARGO_TARGET_DIR cargo build --release )

echo "▶ [3/5] Build backend telecord-server — Telegram (release)..."
( cd "$ROOT/crates/telecord-server" && env -u CARGO_TARGET_DIR cargo build --release )

echo "▶ [4/5] Build GUI (release)..."
( cd "$SRC" && cargo build --release )

BUILT="$("$SRC/target/release/zacord-gpui" --version)"
echo "  GUI: $BUILT"
[[ "$BUILT" == "zacord-gpui $VERSION"* ]] || { echo "✗ binary báo phiên bản khác Cargo.toml ($VERSION)" >&2; exit 1; }

echo "▶ [5/5] Đóng gói .deb (dpkg-deb)..."
# Layout: /usr/bin/zacord (launcher) · /usr/lib/zacord/{zacord-bin, zca-server, locord-server, telecord-server}
# · .desktop + icon hicolor.
rm -rf "$PKG"
install -Dm755 "$SRC/target/release/zacord-gpui"   "$PKG/usr/lib/zacord/zacord-bin"
install -Dm755 "$ROOT/target/release/zca-server"   "$PKG/usr/lib/zacord/zca-server"
install -Dm755 "$ROOT/crates/locord-server/target/release/locord-server" "$PKG/usr/lib/zacord/locord-server"
install -Dm755 "$ROOT/crates/telecord-server/target/release/telecord-server" "$PKG/usr/lib/zacord/telecord-server"
install -Dm755 "$SRC/packaging/zacord-launcher.sh" "$PKG/usr/bin/zacord"
install -Dm644 "$SRC/packaging/zacord.desktop"     "$PKG/usr/share/applications/zacord.desktop"
for sz in 16 24 32 48 64 128 256 512; do
	install -Dm644 "$SRC/assets/zacord-icon-$sz.png" "$PKG/usr/share/icons/hicolor/${sz}x${sz}/apps/zacord.png"
done
mkdir -p "$PKG/DEBIAN"
# Phụ thuộc chạy: cài .deb là dùng được ngay mọi tính năng, không phải cài thêm tay:
#   mpv (video / âm thanh / tin thoại) · poppler-utils (xem PDF) · Noto + emoji màu (chữ Việt, emoji)
#   · 7zip (sao lưu / khôi phục .7z). LibreOffice (xem Word / Excel / PowerPoint, ~300 MB) để ở
#   Recommends — apt vẫn cài mặc định, nhưng `--no-install-recommends` bỏ được khi cần máy gọn.
# postinst: tạo icon trên màn hình nền cho người dùng chạy lệnh cài; postrm: gỡ icon khi gỡ gói.
install -m755 "$SRC/packaging/deb/postinst" "$PKG/DEBIAN/postinst"
install -m755 "$SRC/packaging/deb/postrm"   "$PKG/DEBIAN/postrm"
cat > "$PKG/DEBIAN/control" <<CONTROL
Package: zacord-gpui
Version: $DEB_VERSION
Section: net
Priority: optional
Architecture: $ARCH
Maintainer: Zacord <noreply@local>
Installed-Size: $(du -sk "$PKG/usr" | cut -f1)
Depends: libc6, libgcc-s1, liblzma5, libxcb1, libxcb-xkb1, libxkbcommon0, libxkbcommon-x11-0, libvulkan1, curl, ca-certificates, mpv, poppler-utils, fonts-noto-core, fonts-noto-color-emoji, 7zip | p7zip-full
Recommends: gnome-keyring | kwalletmanager | kwalletd6 | kwalletd5 | keepassxc, libreoffice-writer-nogui | libreoffice-writer, libreoffice-calc-nogui | libreoffice-calc, libreoffice-impress-nogui | libreoffice-impress
Conflicts: zacord
Description: Zalo + Lotus Chat + Telegram client with a Discord-style UI (GPUI)
 Zacord — giao diện kiểu Discord cho Zalo, Lotus Chat và Telegram, viết bằng Rust + GPUI.
 Gói gồm GUI, backend zca-server (Zalo), locord-server (Lotus Chat), telecord-server (Telegram) và launcher
 tự khởi động backend.
 Build: $BUILT
CONTROL
mkdir -p "$OUT"
dpkg-deb --build --root-owner-group "$PKG" "$OUT/zacord-gpui_${DEB_VERSION}_${ARCH}.deb" >/dev/null
trap - ERR INT TERM
echo "✓ Xong: $OUT/zacord-gpui_${DEB_VERSION}_${ARCH}.deb"
echo "  Cài: sudo apt install $OUT/zacord-gpui_${DEB_VERSION}_${ARCH}.deb"
echo "  Chạy: zacord   (tự khởi động backend, DB ở ~/.local/share/zacord)"
[ "$VERSION" != "$OLD_VERSION" ] && echo "  Nhớ commit zacord-gpui/Cargo.toml (+ Cargo.lock) để lưu số phiên bản mới."
exit 0
