# Zacord (GPUI)

**Zalo + Discord** — app desktop với giao diện Discord
## Chạy

```bash
./zacord-gpui/run.sh      # build server + Zacord, mở app (cần desktop/display thật)
```

Hoặc thủ công:
```bash
cargo run -p zca-server &                           # backend :29467 (từ thư mục zca-rs)
cd zacord-gpui && cargo run -- http://localhost:29467
```

Mở app → **quét QR bằng Zalo** để đăng nhập → danh sách hội thoại + chat. Phiên được lưu ở
`~/.config/Zacord/zacord-gpui.json`; lần chạy đầu sẽ nhập phiên của bản Qt (`Zacord.conf`) nếu có,
nên không phải quét QR lại.

### Yêu cầu build

- rustc **1.93** (GPUI được ghim vào commit zed `14f37ed`, toolchain 1.93). `Cargo.lock` đã căn
  theo lock của zed — đừng `cargo update` bừa (libc/rustix mới hơn không build được với 1.93).
- Vulkan ICD hoạt động (GPUI render qua wgpu/Vulkan).
- `libxkbcommon-x11`: nếu chưa cài `libxkbcommon-x11-dev`, `.cargo/config.toml` trỏ linker tới
  `.linkshim/` (symlink tới runtime `.so.0`). Đường dẫn trong file đó là **tuyệt đối** — sửa lại nếu
  chuyển thư mục, hoặc cài gói dev rồi xoá `.cargo/config.toml` + `.linkshim/`.
- Font: giao diện dùng **Noto Sans** (font mặc định của GPUI đặt lệch dấu tiếng Việt); emoji màu cần
  `fonts-noto-color-emoji`.
- Xem trước file (FileViewer): `pdftoppm` (poppler-utils) cho PDF, LibreOffice cho Word/Excel.
- Gửi file/ảnh: backend đọc thẳng đường dẫn file cục bộ (GUI và `zca-server` phải chạy cùng máy).
- Nghe âm thanh trong app (file mp3/wav/… và tin nhắn thoại): cần `mpv` lúc chạy (`sudo apt install mpv`).

## Telegram (tài khoản thứ ba)

**Telegram** chạy qua `../crates/telecord-server` (cổng 3004, tham số thứ 3 của `zacord-gpui` hoặc
`$ZACORD_TELEGRAM_URL`). Bấm icon Telegram trên rail → quét QR → mật khẩu hai lớp nếu có. Khoá settings của Telegram có tiền tố `telegram.`. Tin của Telegram dùng cùng
định dạng phẳng với Lotus (`bridge::lotus_content`); `AccountKind::is_mtproto()` gom các hành vi chung của hai
kênh này (số chưa đọc do máy chủ báo, lọc ảnh / file / link trên máy chủ).

Chia đôi màn hình hiện hai kênh bất kỳ (`splitPanes` trong settings). Bấm kênh thứ ba trên rail → kênh đó thế
chỗ khung đang dùng (`panes_with` trong `ui/main_window.rs`).

## Lotus Chat (tài khoản thứ hai)

Zacord chạy song song hai tài khoản: **Zalo** (qua `zca-server`) và **Lotus Chat** (qua `../crates/locord-server`,
hợp nhất từ dự án Locord). Icon Lotus nằm ngay dưới icon Zacord trên rail; bấm vào để chuyển sang hội
thoại Lotus (chưa đăng nhập → hiện QR Lotus). Mỗi tài khoản có danh sách, thư mục, ghim, biệt danh, ghi chú,
đánh dấu, hộp thư riêng (khoá settings của Lotus có tiền tố `lotus.`). Riêng Lotus có thêm **Kho bảo mật**.

- `./run.sh` tự build + chạy `locord-server` ở cổng 3003 (`LOTUS_PORT`, `LOTUS_DEMO=1` = dữ liệu mẫu).
- Chạy tay: `zacord-gpui <zalo_url> <lotus_url>` hoặc đặt `ZACORD_LOTUS_URL`. Không truyền gì → dùng
  `locord-server` đi kèm cạnh file chạy (nếu có), không thì `http://127.0.0.1:3003`.
- Dev: `ZACORD_ACCOUNT=lotus` mở sẵn tài khoản Lotus.
- Tài liệu dịch ngược Lotus Chat: `../crates/locord-server/docs/RE-LotusChat.md`.

## Đóng gói (`.deb` / `.AppImage`)

Mỗi gói chứa **GUI + hai backend**: `zca-server` (Zalo) và `locord-server` (Lotus Chat), đặt cạnh nhau
(`.deb`: `/usr/lib/zacord/`, AppImage: `usr/bin/`, `.app`: `Contents/MacOS/`, Windows: thư mục cài).
Launcher (Linux) / GUI (macOS, Windows) tự khởi động `zca-server`; GUI tự bật `locord-server` đi kèm ở cổng
trống đầu tiên từ **3003** (`ZACORD_LOTUS_PORT` để đổi, log `lotus-server.log` trong thư mục dữ liệu) và tắt
nó khi đóng. Phiên Lotus lưu ở `~/.config/Locord/lotus-session.json`.
DB/log ghi vào `~/.local/share/zacord/` (qua env `SQLITE_PATH`).

Cổng backend: mặc định **29467** (`ZACORD_PORT=<cổng>` để đổi). Cổng đã bị chương trình khác chiếm →
launcher tự dò cổng trống kế tiếp (tối đa `ZACORD_PORT_TRIES`=50 cổng) và mở GUI với đúng cổng đó.
Cổng + pid của server đang chạy lưu ở `~/.local/share/zacord/server.{port,pid}`: mở Zacord lần nữa khi
server của nó còn sống → dùng lại server đó, không bật server thứ hai trên cùng DB.

```bash
./zacord-gpui/packaging/build-deb.sh        # → dist/zacord-gpui_<ver>_<arch>.deb  (dpkg-deb)
./zacord-gpui/packaging/build-appimage.sh   # → dist/Zacord-gpui-<arch>.AppImage   (linuxdeploy, cần internet lần đầu)
```

`build-deb.sh` **tự nâng phiên bản** mỗi lần chạy: mặc định PATCH (`0.2.0 → 0.2.1`); truyền
`minor` / `major` / `none` (giữ nguyên) / `X.Y.Z[-pre]` để chọn khác, vd `build-deb.sh minor`.
Build lỗi hoặc Ctrl+C → trả lại số cũ. Nhớ commit `Cargo.toml` + `Cargo.lock` sau khi build.

**Phiên bản** theo [Semantic Versioning](https://semver.org): nguồn duy nhất là `version` trong
`zacord-gpui/Cargo.toml` (PATCH = sửa lỗi, MINOR = tính năng mới, MAJOR = thay đổi phá vỡ; pre-release
`1.2.0-rc.1` → gói Debian `1.2.0~rc.1`). `build.rs` gắn thêm commit + ngày build (`0.2.0+2223fd5`);
xem trong **Cài đặt** (chân menu trái) hoặc `zacord-gpui --version`.

Layout cài của `.deb`: `/usr/bin/zacord` (launcher) · `/usr/lib/zacord/{zacord-bin, zca-server}` ·
`.desktop` + icon hicolor. Khi cài, `postinst` còn đặt icon Zacord lên **màn hình nền** của người dùng
chạy lệnh cài (theo `xdg-user-dir DESKTOP`; chỉ tạo một lần — tự xoá thì nâng cấp không tạo lại);
gỡ gói (`apt remove`) thì icon đó bị xoá theo. Gói `Conflicts: zacord` (bản Qt) vì dùng chung đường dẫn.

## macOS / Windows / phát hành tự động (GitHub Actions)

| Nền tảng | Script (chạy trên chính nền tảng đó) | Kết quả |
|---|---|---|
| Linux | `packaging/build-deb.sh` | `zacord-gpui_<ver>_amd64.deb` |
| macOS | `packaging/build-dmg.sh` | `Zacord-<ver>-macos-universal.dmg` (Apple Silicon + Intel); `ARCHS=aarch64` → chỉ một kiến trúc, nhanh hơn khi thử |
| Windows | `packaging/build-windows.sh` (Git Bash + Inno Setup 6) | `Zacord-<ver>-windows-x64-setup.exe` + `-portable.zip` |

Bản macOS / Windows: GUI tự bật `zca-server` đặt cạnh nó (`src/server_launch.rs` — cổng mặc định 29467,
bận thì dò cổng kế; dữ liệu ở `~/Library/Application Support/Zacord` / `%LOCALAPPDATA%\Zacord`).
Phần khác biệt giữa các hệ điều hành gom ở `src/platform.rs`. Tính năng chỉ có trên Linux (X11/AT-SPI:
phím tắt clipboard toàn hệ thống, nhúng video vào cửa sổ…) tự tắt ở macOS / Windows. Không ký số:
macOS lần đầu chuột phải → Open; Windows SmartScreen → More info → Run anyway.

**Phát hành tự động** (`.github/workflows/release.yml`): mỗi lần push lên `main`, CI đọc các commit
vừa push theo [Conventional Commits](https://www.conventionalcommits.org): `feat:` → MINOR,
`fix:`/`perf:` → PATCH, `type!:` hoặc `BREAKING CHANGE:` → MAJOR (`docs:`/`chore:`/`ci:`/`refactor:`…
→ không phát hành). Có nâng → ghi version mới vào `Cargo.toml`, commit `chore(release): vX.Y.Z`,
tag `vX.Y.Z`, build 3 nền tảng và tạo GitHub Release kèm các gói. Push lên nhánh `build/**` → chỉ
build thử. Chạy tay: Actions → Release → Run workflow.

## Kiến trúc

```
┌───────────────────────────────────────────────┐
│ Zacord (Rust + GPUI, UI kiểu Discord)          │
│  GuildRail │ ConversationList │ MessageView     │
└───────────────┬────────────────────────────────┘
                │ bridge/ (ZcaClient: REST + SSE, blocking ureq trên thread nền)
┌───────────────▼────────────────────────────────┐
│ zca-server (Rust) — login QR, conversations,    │
│  messages, send, /events (realtime SSE)         │
└─────────────────────────────────────────────────┘
```

### Ánh xạ Qt → GPUI

| Bản Qt (`../zacord`) | Bản GPUI (`src/`) |
|---|---|
| `bridge/zca_types.*` | `bridge/types.rs` |
| `bridge/zca_content.*` | `bridge/content.rs` |
| `bridge/zca_peer_map.*` | `bridge/peer_map.rs` |
| `bridge/zca_client.*` (QNetworkAccessManager + signal) | `bridge/client.rs` (ureq blocking + channel `ServerEvent`/`LoginEvent`/`SyncEvent`) |
| `src/main.cpp` | `main.rs` |
| `src/theme.qss` | `theme.rs` (hằng màu) + style viết thẳng trên element |
| `src/MainWindow.*` | `ui/main_window.rs` (kèm ngăn xếp modal thay `QDialog::exec`) |
| `src/LoginDialog.*` | `ui/login.rs` |
| `src/ConversationList.*`, `ElidedLabel.h` | `ui/conversation_list.rs` (`uniform_list`, `.truncate()`) |
| `src/MessageView.*` | `ui/message_view.rs` (trạng thái/logic) + `ui/message_render.rs` (dựng element) + `ui/message_dialogs.rs` (chi tiết tin, chọn hội thoại/bạn bè) |
| `src/MessageInput.*` | `ui/text_input.rs` (ô nhập 1 dòng, IME, chip mention) |
| `src/CompletionPopup.*` | `ui/completion_popup.rs` |
| `src/Avatar.*` | `ui/images.rs` (tải + cache ảnh, avatar, cover/contain/photo) |
| glyph vẽ bằng QPainter (`drawMenuGlyph`) | `ui/icons.rs` (SVG nhúng qua `AssetSource`) |
| `src/RemindersUi.*` | `ui/reminders.rs` |
| `src/ContactsDialog.*` / `AddFriendDialog.*` / `UserProfileDialog.*` / `GroupMembersDialog.*` | `ui/contacts.rs` / `add_friend.rs` / `user_profile.rs` / `group_members.rs` |
| `src/ConversationInfoPanel.*` | `ui/info_panel.rs` |
| `src/ImageViewer.*` / `FileViewer.*` | `ui/image_viewer.rs` / `file_viewer.rs` |
| (không có ở bản Qt) | `ui/audio_player.rs` — trình phát âm thanh toàn cục (mpv + JSON IPC), thanh mini dưới header, danh sách phát theo hội thoại |
| `src/SettingsDialog.*` | `ui/settings_dialog.rs` |
| `src/StickerPicker.*` | `ui/media_picker.rs` — bảng chọn 3 tab kiểu Discord: Ảnh động (kho GIF Zalo) / Sticker (theo bộ) / Emoji (`ui/emoji_data.rs`, sinh từ `emoji-test.txt` của Unicode) |
| `QSettings("Zacord","Zacord")` | `settings.rs` (JSON `~/.config/Zacord/zacord-gpui.json`) |
| `zacord.qrc`, `CMakeLists.txt` | `include_bytes!` + `Cargo.toml` |
| `packaging/*`, `run.sh` | `packaging/*`, `run.sh` |
| `preview/` (render offscreen ra PNG) | không có tương đương — xem "Dev" bên dưới |

### Quy ước trong code UI

- Lời gọi mạng là **blocking** → luôn chạy qua `ui::api(cx, work, done)` / `ui::api_detached`.
- Dialog = entity `impl Render + Focusable + EventEmitter<AppEvent>`, mở bằng `ui::open_modal(view, cx)`
  (không chặn); đóng bằng `cx.emit(AppEvent::CloseModal)`, Esc hoặc bấm ra ngoài. Kết quả riêng của
  dialog lấy qua `cx.subscribe` một kiểu sự kiện riêng (vd `ReminderEditResult`, `PickResult`).
- Điều hướng toàn cục (mở DM/nhóm/hồ sơ, lightbox, ghim…) đi qua `AppEvent`, MainWindow xử lý.

## Khác biệt so với bản Qt

- Dialog là lớp phủ trong cửa sổ chính (GPUI không có dialog modal hệ thống) → có thêm nút ✕.
- Text trong tin nhắn không bôi đen/chọn bằng chuột được (GPUI chưa có label selectable); dùng menu
  "Sao Chép Văn Bản" hoặc bấm vào giá trị ID trong "Chi tiết tin nhắn" để sao chép.
- Submenu "Thêm Biểu Cảm" / "Tạo Nhắc Hẹn" mở rộng tại chỗ trong menu thay vì bung sang bên.
- Sửa nhắc hẹn: nhập ngày/giờ bằng ô chữ (không có QDateTimeEdit).
- Tin realtime được thêm vào buffer nên trả lời/chuyển tiếp tin vừa nhận vẫn tra được nội dung gốc.
- Cache file xem trước dùng hash khác bản Qt (không dùng chung thư mục cache).

## Dev

Chưa có harness render offscreen như `zacord/preview`. Thay vào đó có 2 biến môi trường để mở sẵn
màn hình cần xem (rồi chụp cửa sổ, vd `import -window <id> out.png`):

```bash
ZACORD_OPEN_THREAD=<convId> cargo run                       # mở sẵn một hội thoại
ZACORD_OPEN_THREAD=<convId> ZACORD_OPEN_DIALOG=menu cargo run   # + settings | contacts | inbox | profile:<uid> | picker:emoji|sticker|gif | plus | attach:<path>
```

`cargo test` chạy unit test của `bridge/` (parse content, SSE, peer map).
