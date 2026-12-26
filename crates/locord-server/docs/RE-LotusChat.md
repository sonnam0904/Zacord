# Phân tích Setup_LChat_v4.0.0.exe (Lotus Chat 4.0.0)

Phân tích **tĩnh** — không chạy installer hay ứng dụng. Mọi kết luận dưới đây đều kèm bằng chứng lấy
từ binary; phần chưa xác định được ghi rõ ở mục "Chưa biết".

> Ghi chú công cụ: skill REA (`morluto/rea`) cần chạy `npx rea-agents` — lệnh này bị chặn quyền
> trong phiên làm việc, nên phân tích được làm tay theo đúng lộ trình của skill (xác định loại
> artifact → bóc lớp đóng gói → đọc lớp ứng dụng) bằng `strings`, `radare2` và script Python trong
> `re/scripts/`. Chưa có bước dịch ngược (decompile) hàm nào.

## 1. Bóc installer

| Bước | Kết quả |
|---|---|
| Loại file | PE32, Inno Setup **6.4.2** (`Inno Setup Setup Data (6.4.2)`) |
| `innoextract` 1.9 và bản master | Không đọc được header 6.4.2 |
| `re/scripts/inno_hdr.py` | Giải nén header (LZMA1) → tên app, đường dẫn cài |
| `re/scripts/inno_data.py` | Giải nén luồng dữ liệu `zlb\x1a` (LZMA1, solid) → 97 724 000 byte |
| `re/scripts/unfilter.py` | Đảo bộ lọc CALL/JMP của Inno, tách 2 file PE |

File thu được (`re/extracted/`):

- `Lotus.exe` — 97 591 856 byte, PE32 x86 GUI, sha256 `09d0e2b0…4a6c0273`
- `Updater.exe` — 132 144 byte

Header installer: tên **Lotus Chat**, hãng **VCCorp**, `http://www.lotus.vn/`, cài vào
`{autopf}\Lotus Chat`, dữ liệu ở `%APPDATA%\Lotus Chat\{ldata,lcache,lupdates,ldumps,log.txt}`.

## 2. Lotus Chat là gì

**Bản fork của Telegram Desktop** (Qt 5.12.8, C++), không phải Electron.

- Đường dẫn build: `D:\BuildPath\ldesktopProduct\Lotus\SourceFiles\mtproto\…`, `…\boxes\…`, `…\api\…`
  (cây thư mục của tdesktop), `D:\BuildPath\Libraries\tg_owt` (WebRTC của Telegram), `Qt-5.12.8`.
- Bố cục dữ liệu `ldata/lupdates/ldumps` = `tdata/tupdates/tdumps` của Telegram đổi chữ cái đầu.
- 976 tên kiểu `MTP…` trong RTTI (danh sách: `docs/lotus-mtp-type-names.txt`).

## 3. Thông số giao thức (MTProto)

Bảng DC dựng sẵn — mảng `{id, ip, port}` trong `.rdata`, đứng cạnh chuỗi
`MTP Info: adding built in DC %1 connect option: %2:%3`:

| DC | Địa chỉ |
|---|---|
| 1–4 | `45.124.92.190` … `45.124.92.193`, cổng 443 |
| 5–8 | cùng 4 IP đó, cổng 80 |

Hai khoá RSA công khai của máy chủ nằm ngay trước chuỗi log của `mtproto_dc_options.cpp` — đã chép
vào `locord-server/src/lotus.rs`.

## 4. Khác biệt so với Telegram gốc (theo tên kiểu TL)

- **Đăng nhập riêng**: `auth.checkInformation`, `auth.loginNative`, `auth.loginOtpNative`,
  `auth.sendOtpNative`, `auth.reSendOTPNative`, `auth.confirmOtpNative`,
  `auth.confirmRegistrationNative`, `auth.setPasswdNative`, `auth.updateUserInfoNative`,
  `auth.quickLogin`, `auth.getHotLineOTP`, `auth.recoveryPass`; QR: `auth.loginToken`,
  `messages.genQRCode`. Lớp UI: `Intro::details::LotusAdminWidget`.
- **Phòng họp / gọi nhóm**: `phoneRoom*` (Created, Joined, Left, Invited, Waiting, SentRecord…),
  `phone.roomCalls`, `phone.records`, `messageActionRoomCall`, `documentAttributeRoomCall`.
- **Thư mục bí mật**: `secureFolderPassword`, `updateSecretArchive`, `inputPeerSecretArchived`,
  `popupDialogSecretArchive`.
- **Nhãn tin nhắn**: `messageEntityLabelMessage`, `messageLabelEntity`,
  `messages.statisticLabelEntities`.
- **Ghim nhiều tin**: `multiplePinnedMessage`, `messageActionPinMessageLayer139`,
  `updatePinnedMessages`.
- **Cảm xúc & bình chọn**: `messageReactions`, `messageUserReaction`, `messagePeerVote*`,
  `messages.votesList`.
- **Quick chat**: `chatFromQuickChat`, `messageActionQuickChatCreate`, `updateQuickChatDialogs`.
- **Bán hàng**: `shop*`, `product*`, `orderProductItem`, `messageMediaProduct`,
  `messageMediaOrderProduct`.
- **Upload qua CDN riêng**: `upload.tokenCdn`, `upload.tokenMultiPart`, `inputFileCDN`,
  `photoCdn`, `documentCDN`, `stickerSetCDN`.
- **Gợi ý mời nhóm**: `messages.suggestInvite`, `suggestInviteFilter`.
- Thư mục hội thoại (`dialogFilter`, `folder`), tin hẹn giờ (`messages.getScheduledMessages`),
  sticker/GIF, passport — giữ từ Telegram.

Dịch vụ HTTP ngoài MTProto (chuỗi trong binary):

- Cập nhật: `http://lotuspc.mediacdn.vn/LotusUpdater/win/lupdates`
- Từ cấm: `https://api-lcid.kingtalk.vn/1.0/tool/getOffensiveWords`
- Log/QoS: `https://api-logdev.sohatv.vn/api/logging/file/lotus_chat_pc`, `…/qos_meeting_test`
- Khác: `https://a-api.lotus.vn/api/v1/kingtalk/post/like`,
  `https://ovc-router.sohatv.vn/check_user_exist?userId=`, `https://lotus.vn/w/profile/`
- Telemetry OpenTelemetry (`CustomLotusOtelLogHandler`).

## 5. Chưa biết — cần làm trước khi Locord nói chuyện được với máy chủ thật

1. **`api_id` / `api_hash`** — hằng số trong code, chưa tìm.
2. **Số layer** của schema (tên kiểu có hậu tố `Layer129`, `Layer139` → schema nội bộ ít nhất 139).
3. **Mã constructor (CRC32) và thứ tự trường** của mọi kiểu/RPC bị thêm hoặc sửa. Binary không chứa
   file `.tl`; phải dịch ngược các hàm `read`/`write` của từng kiểu (mỗi hàm so sánh/ghi hằng 32-bit
   ở đầu). Không có phần này thì không thể đăng nhập (`auth.loginNative`) hay đọc `messages.getDialogs`.
4. Giao thức tải file qua CDN (`upload.tokenCdn`).

Hướng đi đề xuất: mở `re/extracted/Lotus.exe` bằng Ghidra/IDA, lần từ chuỗi
`Unexpected: Type in MTP<kiểu>::match` để tới hàm của từng kiểu, xuất bảng `tên → constructor id →
trường`, sinh code Rust từ bảng đó, rồi viết lớp MTProto trong `locord-server` (đầu ra vẫn là REST +
SSE mà GUI đang dùng).

## 6. Tính năng "Kho bảo mật" (secure folder) — đã dựng lại trong Locord

Lotus cho phép **ẩn đoạn chat vào một kho khoá bằng mã 6 số**. Đây là tính năng riêng của Lotus,
Telegram gốc không có. Bằng chứng trong `re/extracted/Lotus.exe`:

| Lớp | Bằng chứng (chuỗi trong binary) |
|---|---|
| RPC (TL) | `messages_getSecureFolderPassword`, `messages_setSecureFolderPassword`, `messages_changeSecureFolderPassword`, `messages_deleteSecureFolderPassword`, `messages_resetSecureFolderPassword`, `messages_setSecretArchived` (trường `old_peer`), `messages_setAchivedSecureDialog` |
| Kiểu (TL) | `secureFolderPassword` / `secureFolderPasswordEmpty`, `inputPeerSecretArchived`, `peerSecretArchived`, `popupDialogSecretArchive`, `updateSecretArchive`, `update{Change,Delete,Reset}SecureFolderPassword`, `updateAchivedSecureDialog` |
| Mã C++ (RTTI) | `ApiWrap::getArchivedPasscode`, `ApiWrap::getDialogSecretArchive` (→ `MTPmessages_peerDialogs`), `ApiWrap::requestAchivedSecureDialogs(Data::Folder*)`, `ArchivedPasscodeBox::prepare/save`, `PasswordChats::details::ChatPassSubmit::getOTPchangePasscode` |
| Chuỗi UI (UTF-16, `0x4c0f740`) | "Mã khóa kho bảo mật", "Bật mã bảo vệ", "Đổi mã bảo vệ", "Xóa mã bảo vệ", "Nhập mã khóa hiện tại", "Nhập mã khóa mới", "Nhập lại mã khóa", "Mật khẩu gồm 6 số, không nhận chữ hoặc ký tự đặc biệt.", "Sau khi mã khóa được kích hoạt, đoạn chat bảo mật sẽ được khóa lại.", "…quên mật khẩu… OTP kích hoạt được gửi về số điện thoại…", "Mã bảo vệ không trùng khớp", "Sai mã bảo vệ", "Mã bảo vệ không được thay đổi" |
| Chuỗi UI (`0x4bf3e60`) | "Nhập mã khóa kho bảo mật", "Bạn đã nhập sai quá nhiều. Vui lòng thử lại sau", "Quên mật khẩu", "Nhập mã OTP", "Đặt lại mã khóa kho bảo mật", "Mã xác nhận không trùng khớp" |
| Chuỗi UI (`0x4c12a90`) | "Ẩn đoạn chat bảo mật", "Đoạn chat này sẽ được ẩn vào kho bảo mật. Chỉ bạn mới có thể mở bằng mã khóa kho bảo mật.", "Bạn không thể trò chuyện trong mạch chat bảo mật bị ẩn." |

Tái lập: `python3 -I re/scripts/u16grep.py re/extracted/Lotus.exe 'mã khóa'`.

**Đã nối với máy chủ thật (2026-12-14)** — constructor lấy từ `docs/lotus-tl-schema.txt`:
`messages.getSecureFolderPassword#d05df620` trả `secureFolderPassword{password}` = **mã 6 số dạng thô**
(máy khách tự so mã), `messages.getAchivedSecureDialogsWithOffset#f2d055a7 flags offset_id limit` →
`messages.peerDialogs` (hội thoại trong kho; `getDialogs` vẫn trả chúng kèm cờ `achive_secure_dialog`),
`messages.setAchivedSecureDialog#51809a1e` (ẩn/bỏ ẩn), `set#e2bac7e6` / `change#11c9c680` /
`delete#6bbfbacf` SecureFolderPassword. Đặt lại qua OTP (`resetSecureFolderPassword` cần
`phone_code_hash` của luồng SMS) chưa làm. Phần REST `secure-folder/*` giữ nguyên hợp đồng của bản demo
bên dưới; `--demo` vẫn dùng kho giả lập.

Bản trong Locord:

- `locord-server/src/vault.rs`: mã khóa 6 số được lưu dạng SHA-256 có muối, lặp 20 000 vòng. Sai
  5 lần thì khoá 5 phút. OTP sống 5 phút và chỉ dùng được một lần. Có unit test.
- `locord-server/src/main.rs` (`secure_folder`): REST `secure-folder/*`. Hội thoại trong kho không
  xuất hiện ở `GET /conversations`. `GET /messages` và `POST /send` vào hội thoại ẩn trả **403** nếu
  thiếu token phiên (`X-Vault-Token`, cấp khi mở khóa, sống 15 phút). Mọi thay đổi phát SSE
  `secure_folder_changed`.
- GUI: `src/ui/secure_vault.rs` là hộp thoại đặt / mở / đổi / xoá / đặt lại mã qua OTP. Mục
  "Kho bảo mật" nằm dưới "Bạn bè". Menu chuột phải có "Ẩn vào / Bỏ khỏi kho bảo mật". Kho tự khoá
  khi chọn thư mục khác hoặc sau 10 phút. Tin realtime của hội thoại trong kho đang khoá không tạo
  badge, preview hay thông báo.
- Giới hạn của bản demo: SSE `message` vẫn gửi tin của hội thoại ẩn cho client, client tự lọc.
  OTP in ra log `locord-server` thay vì gửi SMS.

![Kho đang khoá](screenshots/vault-locked.png) ![Mở khoá](screenshots/vault-unlock.png)
![Kho đang mở](screenshots/vault-open.png) ![Menu](screenshots/vault-menu.png)

## 7. Kết nối máy chủ thật (2026-12-02)

Đã kiểm chứng với `45.124.92.190:443`. Tham số dưới đây được máy chủ chấp nhận:

| Tham số | Giá trị | Nguồn trong Lotus.exe |
|---|---|---|
| Transport | MTProto 2.0, TCP abridged (`0xef`) | — |
| Khoá RSA | khoá thứ nhất, fingerprint `0x0e889663905c9081` | đã có ở mục 3 |
| Mã hoá RSA lúc tạo key | **kiểu cũ** `sha1(data)+data+đệm` (RSA_PAD bị bỏ qua, máy chủ không trả lời) | thử thực tế |
| `p_q_inner_data` | dạng `_dc` (`0xa9f55f95`), `dc = 1` | thử thực tế |
| `api_id` | **87487539** (`0x0536f433`) | `mov [ebp-0x20c], 0x536f433` tại `0x11cc9dc`, trường thứ 2 của initConnection |
| `api_hash` | **`4f53ab9b5e5065446cb210724d719b81`** | chuỗi tham chiếu cạnh api_id tại `0x1081250`, `0x10aa120` |
| Layer | **145** | `MTPint` tĩnh tại `0x4c3a2a0`, đẩy ngay sau `invokeWithLayer` (`0x11cd014`) |
| QR đăng nhập | `kt://login?token=<base64url CÓ dấu =>` (Telegram là `tg://`, không `=`) | chuỗi tại `0x4c24a18`; `QByteArray::toBase64(Base64UrlEncoding)` tại `0x10814c1` |
| Khoá tạm (PFS) | **bắt buộc**: khoá tạm `p_q_inner_data_temp_dc` + `auth.bindTempAuthKey`; mọi RPC (kể cả QR login) đi qua khoá tạm | đăng nhập trên khoá vĩnh viễn trần → điện thoại báo lỗi, sau đó `401 AUTH_KEY_INVALID` (thử 2026-12-02) |

**Schema TL** (`docs/lotus-tl-ids.tsv`, `docs/lotus-tl-schema.txt`): **1705 constructor** cùng danh sách
trường, trích tự động từ bảng `CreateTextSerializers()` của tdesktop.

- `re/scripts/tl_ids.py` ghép mỗi cặp `mov [ebp-X], hàm` / `mov [ebp-X-4], id` với chuỗi `"{ tên"` mà
  hàm đó in ra.
- `re/scripts/tl_fields.py` đi theo bảng nhảy của từng hàm để lấy tên trường, bit cờ và mã kiểu.
- Ví dụ `auth.loginNative#62b051fa access_token:string url_confirm:string url_confirm_root:string`.
  `messages.sendMessage#520c3870` có thêm `as_alias`, `anonymous_message`, `extra_key`… so với Telegram.
- Kiểu trường boxed chỉ ghi `Object`, vì tên kiểu khai báo không có trong code dump. Bộ giải mã đọc mã
  constructor ngay trên dây nên vẫn giải được.

**Bản cài trong Locord** (`locord-server/src/lotus/`):

- `crypto.rs` lo AES-IGE, RSA kiểu cũ và Pollard-Brent.
- `mtproto.rs` lo auth key, mã hoá, gửi lại khi gặp bad salt hoặc lệch giờ, ack và ping.
- `tl.rs` là bộ giải mã tổng quát theo schema, xuất JSON.
- `bridge.rs` chuyển REST cũ của GUI sang Lotus:
  - QR login → `auth.exportLoginToken`
  - danh sách hội thoại → `messages.getDialogs`
  - lịch sử tin → `messages.getHistory`
  - gửi tin văn bản → `messages.sendMessage`
  - đánh dấu đã đọc → `messages.readHistory`
  - tin mới realtime từ updates → SSE `message`
- Phiên lưu ở `~/.config/Locord/lotus-session.json` (quyền 600). Ai có file này là dùng được tài khoản.

**Sau khi quét QR (thử với tài khoản thật, 2026-12-02 11:54) — CHƯA chạy được.** Máy chủ trả
`auth.loginTokenSuccess` (có `user`), nhưng RPC kế tiếp trên chính kết nối đó (`updates.getState`,
`messages.getDialogs`) bị `401 AUTH_KEY_INVALID`; nối lại bằng khoá vĩnh viễn đã lưu + khoá tạm mới thì
`401 AUTH_KEY_UNREGISTERED` (đăng nhập không còn gắn với khoá). Đã loại trừ: bind một khoá tạm thứ hai vào
cùng khoá vĩnh viễn KHÔNG làm khoá tạm cũ bị `AUTH_KEY_INVALID`. `Lotus.exe` không có chuỗi
`AUTH_KEY_INVALID` → client chính thức không gặp lỗi này, tức Locord còn thiếu/sai một bước quanh lúc đăng
nhập (nghi vấn: `auth.authorizationVietID.viva_session_id` + `auth.verifyNewVivaSessionId`, hoặc
`auth.signInVietid`). `locord-server` giờ ghi `[đăng nhập] …` vào `/tmp/locord-server.log` (kiểu kết quả,
update máy chủ đẩy về, ba bước thử lại) để lần quét sau xác định.

Lần quét 12:38 xác nhận kết quả là `auth.authorization` thường (không có `viva_session_id`) và điện thoại
nhận thông báo "Đăng nhập thiết bị mới" → loại nghi vấn VietID. Phát hiện tiếp: `help.getConfig` trả mọi
`dc_option` với **id = 2** và `pfs_enabled = false`, trong khi Locord tạo auth key với `dc = 1` (hiểu nhầm
cột số thứ tự trong bảng DC của binary). Đã đổi sang `MAIN_DC = 2` và gửi `help.getConfig` làm RPC đầu
tiên như tdesktop — **chưa quét lại để kiểm chứng**.

Lần quét 16:21 với `dc = 2` + `help.getConfig` trước: **vẫn** `AUTH_KEY_INVALID` → DC id không phải nguyên
nhân. Thử tiếp: vì `pfs_enabled = false`, `mtproto.rs` giờ mặc định mã hoá thẳng bằng khoá vĩnh viễn, không
tạo/bind khoá tạm (`LOTUS_PFS=1` để bật lại) — **chưa quét lại để kiểm chứng**. Dòng "khoá tạm bắt buộc"
trong bảng trên dựa vào một lần thử có thể bị lẫn với lỗi QR thiếu dấu `=`.

Lần quét 16:26 không khoá tạm: vẫn `AUTH_KEY_INVALID`, và nối lại cùng khoá cũng `AUTH_KEY_INVALID`.
Đối chiếu với client chính thức bản Linux 3.9.8 (`~/lotuschat/Lotus`, chạy bản sao với hồ sơ trống): QR
của nó cùng định dạng `kt://login?token=base64url("<uuid>/<uuid>")` và đăng nhập QR chạy bình thường; log
của nó ghi `start session with dc: 2` → `Connecting to '45.124.92.191:443'` (bảng DC 1..8 trong binary là
dc_id thật). Locord trước giờ nối `.190:443`; đã đổi sang `.191:443` với `dc = 2` — **chưa quét lại để
kiểm chứng**. Client chính thức tắt log debug ngay sau khi hiện cửa sổ nên chưa thấy được RPC quanh lúc
đăng nhập; chỉ thấy một `400 BAD_REQUEST: Access Token không tồn tại hoặc hết hạn` ngay trước khi vào.

Đã kiểm chứng đến bước hiện QR. Các bước sau khi quét (danh sách hội thoại, lịch sử, gửi tin) **chưa
chạy với tài khoản thật**. Chưa làm: mật khẩu 2 lớp (SRP), file/ảnh (upload qua CDN riêng), avatar,
và kho bảo mật thật (các RPC ở mục 6).

![QR đăng nhập từ máy chủ Lotus](screenshots/lotus-qr-login.png)

## 8. Trình tự khoá và đăng nhập của client chính thức (2026-12-02, tối)

Nguồn: bản Linux 3.9.8 (`~/lotuschat/Lotus`) còn nguyên tên hàm C++ (156 nghìn symbol động), chạy bản sao
với hồ sơ trống dưới gdb. Client tự tắt log debug và không ghi `DebugLogs` ở chế độ nhiều instance, nên
`re/scripts/gdb_lotus_debuglog.py` đặt breakpoint ở `Logs::writeDebug/writeMtp/writeTcp` để chép nguyên
văn. Bản chép trước lúc đăng nhập: `re/captures/lotus-linux-3.9.8-prelogin.txt`.

**Khoá (khác Telegram gốc, và khác cả hai kiểu Locord đã thử):**

1. Kết nối A: tạo khoá vĩnh viễn (`p_q_inner_data_dc`, dc 2), rồi khoá tạm (`p_q_inner_data_temp_dc`,
   hạn 86400 giây).
2. Vẫn trên A, mã hoá bằng khoá **tạm**: `auth.bindTempAuthKey`. Trường `expires_at` bên ngoài là hằng
   cứng `0x80000000` (`mov $0x80000000,%ecx` trong `DcKeyBinder::prepareRequest`); `bind_auth_key_inner`
   bên trong vẫn mang hạn thật. Máy chủ trả `boolTrue`.
3. Client bỏ khoá tạm ("auth_key id for dc 2 changed, restarting"), mở kết nối B với session_id mới và
   mã hoá **thẳng bằng khoá vĩnh viễn**. Mọi RPC đi ở B.

Locord trước đó hoặc không bind (chỉ khoá vĩnh viễn), hoặc bind rồi ở lại trên khoá tạm. Cả hai đều bị
`401 AUTH_KEY_INVALID` sau khi quét QR. `mtproto.rs` giờ làm đúng ba bước trên (`LOTUS_BIND=0` /
`LOTUS_PFS=1` để quay lại hai kiểu cũ). Đã kiểm chứng với máy chủ thật tới bước hiện QR; **chưa quét lại
để biết có hết `AUTH_KEY_INVALID` không.**

**initConnection của bản chính thức:** `device_model "PC 64bit"`, `system_version "Linux GNOME X11 glibc
2.39"`, `app_version "3.9.8"`, `system_lang_code "en"`, `lang_pack "pc"`, `lang_code "vi"`; layer 143 (bản
Windows 4.0.0 là 145). Locord đã đổi `lang_pack` sang `"pc"`, vẫn giữ `device_model "Locord (Linux)"`.
RPC đầu tiên trên B: `help.getConfig`, `help.getAppConfig`, `auth.chatIDGetHotLineOTP`,
`help.getNearestDc`, `auth.exportLoginToken`.

**Sau `auth.authorization`:** mọi luồng đăng nhập (8 chỗ gọi trong `Lotus.exe`, QR tại `0x1081b50`; bản
Linux: lambda `0x2abeb70` của `QrWidget::done`) gửi `auth.chatIdCountLogin(data)` rồi chuyển sang
`Intro::details::CompleteWidget`. `data` = `QString(QChar(user.id)).toUtf8()`: id bị cắt còn 16 bit thấp
rồi coi là một ký tự UTF-16. Không có hàm xử lý kết quả. `CompleteWidget::submit` gửi tiếp
`auth.chatIdCheckInformation` (nguồn của lỗi `400 … Access Token không tồn tại hoặc hết hạn` đã thấy), sau
đó `Step::finish` → `messages.getDialogFilters` → `createSession` như tdesktop. Locord giờ gửi
`auth.chatIdCountLogin` trước RPC đầu tiên sau khi quét.

**REA + Ghidra:** `.mcp.json` ở gốc repo đăng ký `rea --mcp` (Ghidra 12.1.4, JDK 25). Phân tích
`Lotus.exe` mất khoảng 36 phút mỗi lần mở vì project Ghidra của REA là tạm thời.


## 9. Hội thoại ghim và avatar (2026-12-04)

- **Ghim**: máy chủ Lotus KHÔNG trả hội thoại ghim trong `messages.getDialogs#a0ee3b73` (dù không đặt
  `exclude_pinned`). Phải gọi riêng `messages.getPinnedDialogs#d6b94df2 folder_id:int` (=0) → `messages.peerDialogs`
  (mỗi `dialog` có `pinned`). Locord gộp danh sách ghim lên trước, bỏ trùng, và trả trong `GET /pinned-conversations`.
- **Avatar**: `user.photo` / `chat.photo` thường là `userProfilePhotoCDN#4251e5a2` / `chatPhotoCdn#6153276b`
  với `link_cdn` https (`cdn-traffic-chat.lotus.vn`, 302 → JPEG 1024×1024). Locord dùng thẳng URL đó.
  Kiểu cũ `userProfilePhoto`/`chatPhoto` (FileLocation, phải tải qua `upload.getFile`) chưa hỗ trợ → GUI hiện chữ cái.
- `messages.getDialogs` gọi dồn dập bị `420 FLOOD_WAIT_5` → locord-server trả lại kết quả lần trước.

## 10. Gửi ảnh / tệp (2026-12-23)

Nguồn: disassembly `Storage::Uploader::*` và `ApiWrap::sendUploaded{Photo,Document}` trong bản Linux 3.9.8
(còn symbol động). Cài ở `locord-server/src/lotus/upload.rs` + `bridge.rs` (`send_media`).

- **Phiên riêng**: `upload.*` phải là lệnh ĐẦU TIÊN của một phiên MTProto mới (cùng auth key). Gọi trên
  phiên chính luôn bị `501 OTHER`, kể cả khi tham số đúng. Bọc `invokeWithoutUpdates` thì bị
  `METHOD_NOT_FOUND`. Một phiên phụ dùng được cho nhiều tệp. `messages.sendMedia` vẫn đi ở phiên chính.
  Đã kiểm chứng với máy chủ thật (ảnh, GIF, tệp nhỏ, tệp 6 MB nhiều phần; tải về khớp nội dung).
- **≤ 5 MB** (`0x500000`, `Uploader::sendNext`): `upload.startUploadFile#b304a510 file_id file_name file_size
  content_type` → `upload.tokenCdn {presign_url, bucket_name, auth_id}` → HTTP **PUT** nội dung lên
  `presign_url` kèm `Content-Type`.
- **> 5 MB**: `upload.startUploadFileMultiPart#12728882` → `upload.tokenMultiPart {tokens[{part_number,
  presign_url}], key, upload_id…}` → PUT từng phần (cỡ phần lấy từ serverConfig), giữ nguyên văn header
  `Etag` của mỗi phần cho `completedPart`.
- **Ảnh**: luôn khai `image/jpeg`; `inputMediaPhotoCdn` với `inputPhoto{id = file_id, access_hash = 1,
  file_reference = md5}`, `caption` rỗng (chữ nằm ở `message` của `messages.sendMedia`).
- **Tệp**: `inputMediaUploadDocumentCDN` với `inputDocument{id = file_id, access_hash = 1, ""}`; tệp nhỏ để
  `key` / `upload_id` / `completed_parts` rỗng.
- Chưa làm: gộp album (`messages.uploadMedia` + `sendMultiMedia`), ảnh thu nhỏ và thời lượng cho video.

## 11. Số chưa đọc (2026-12-23)

Máy chủ là nguồn duy nhất; GUI không tự cộng cho Lotus, chỉ hiện số trong SSE `unread {items:[{convId, unread}]}`.

- Nạp danh sách: `dialog.unread_count` (`unread_mark` → tính là 1).
- Đọc ở máy khác: `updateReadHistoryInbox` / `updateReadChannelInbox` (và biến thể Alias, WaitingGroup) mang
  `still_unread_count`.
- Tin mới: cộng tạm, sau ≤ 1,5 giây hỏi lại bằng `messages.getPeerDialogs#e470bcfd`.
- Mỗi phút: đối chiếu lại trang đầu `getDialogs` + hội thoại ghim + hội thoại còn chưa đọc.
- Đánh dấu đã đọc gửi `max_id` = id tin mới nhất (trước đây gửi 0).

## Ghim / bỏ ghim tin nhắn (`messages.multiplePinnedMessageLayer139`)

Đọc từ bản Linux (`Lotus`, còn ký hiệu động): `ApiWrap::updatePinnedMessage(bool pin, PeerData*, int id,
int pinType, int asAlias, PeerType, vector<int> listUserId, vector<PinData> unpinned, int timeAutoUnpin,
int pinnerId)` tại `0x3235f10` dựng request; mỗi cờ chỉ bật khi giá trị khác 0 / danh sách khác rỗng:
bit 0 `pin`, 1 `id`, 2 `pin_type`, 3 `as_alias`, 4 `list_user_id`, 5 `time_auto_unpin`,
6 `unpinned_message_list`, 7 `pinner_id`. Thiếu `pin_type` thì máy chủ không ghim.

| `pin_type` | Chat riêng | Nhóm thường | Siêu nhóm / kênh |
|---|---|---|---|
| Ghim cho mọi người | 3 | 8 | 15 |
| Bỏ ghim (ghim chung) | 4 | 11 | 11 |
| Ghim riêng cho tôi | 1 | 17 | 17 |
| Bỏ ghim (ghim riêng) | 2 | 12 | 12 |
| Ghim cho một số thành viên (`list_user_id`) | — | 5 | 5 |

Nguồn: bốn nút của `PinMessageBox` (các lambda quanh `0x1f8f2b9…0x1f8fb03`) và menu chuột phải của
`HistoryInner` (`0x27c13a2`: tin có ghim `type & ~0x10 == 1` → bỏ ghim bằng 2 / 12, không thì 4 / 11).
Việc gán "mọi người" = 3 / 8 / 15 và "riêng tôi" = 1 / 17 là suy luận từ cấu trúc mã (ba giá trị theo loại
hội thoại như `update{User,Chat,Channel}PinnedMessage`), chưa đối chiếu với nhãn nút. `time_auto_unpin`:
259200 / 604800 / 2592000 / 5184000 giây hoặc 0 (không tự gỡ).
