<div align="center">

<img src="zacord-gpui/assets/zacord-icon-128.png" width="112" alt="Zacord logo">

# Zacord

**Zalo, Lotus Chat và Telegram, theo cách của Discord.**<br>
Ứng dụng chat cho máy tính: ba kênh chat trong một cửa sổ, giao diện quen thuộc, dữ liệu nằm trên máy của bạn.  

[**⬇ Tải bản mới nhất**](../../releases/latest) · [Tính năng](#-tính-năng) · [Cài đặt](#-cài-đặt) · [Hướng dẫn sử dụng](#-hướng-dẫn-sử-dụng) · [Câu hỏi thường gặp](#-câu-hỏi-thường-gặp)

![Linux](https://img.shields.io/badge/Linux-.deb-FCC624?logo=linux&logoColor=black)
![macOS](https://img.shields.io/badge/macOS-.dmg-000000?logo=apple&logoColor=white)
![Windows](https://img.shields.io/badge/Windows-.exe-0078D6?logo=windows&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-GPUI-DEA584?logo=rust&logoColor=black)

</div>

---

## Vì sao là Zacord?

Bạn làm việc với khách hàng trên Zalo, với đồng nghiệp trên Lotus Chat, theo dõi các nhóm và kênh trên
Telegram, và phải mở ba ứng dụng, chuyển qua chuyển lại cả ngày. Bản Zalo cho máy tính lại chưa có trên
Linux. **Zacord** gom cả ba vào một giao diện kiểu **Discord**: chạy native, mượt, kèm những công cụ giúp bạn quản lý tin nhắn, lịch hẹn và
tài liệu trong cùng một cửa sổ.

- 👥 **Zalo + Lotus Chat + Telegram cùng lúc**: đăng nhập cả ba và chuyển tài khoản bằng một cú bấm. Bạn cũng
  có thể **chia đôi màn hình** để chat hai kênh song song.
- ⚡ **Nhanh và nhẹ**: viết bằng Rust, vẽ bằng GPU ([GPUI](https://gpui.rs), UI framework của trình soạn thảo Zed).
- 🖥️ **Chạy trên Linux, macOS và Windows**: một ứng dụng cho cả ba nền tảng.
- 🔒 **Dữ liệu của bạn ở trên máy bạn**: tin nhắn, ảnh, video được lưu cục bộ (SQLite + thư mục
  media), không đi qua máy chủ trung gian nào ngoài Zalo / Lotus / Telegram.
- 🧰 **Nhiều hơn một ứng dụng chat**: lịch âm dương, nhắc hẹn, ví QR ngân hàng, clipboard,
  thư mục hội thoại, xem tài liệu… có sẵn trong app.

---

## ✨ Tính năng

### 💬 Nhắn tin đầy đủ
- Đăng nhập bằng **mã QR**: quét bằng app Zalo / Lotus Chat / Telegram trên điện thoại.
- Tin nhắn **thời gian thực**: văn bản, ảnh, album, video, file, tin thoại, danh thiếp, link, vị trí, bình chọn, cuộc gọi.
- **Trả lời, chuyển tiếp, thu hồi, thả cảm xúc**, @nhắc tên, sticker, GIF và emoji (bảng chọn kiểu Discord).
- **Tin đã ghim** hiện trên thanh ở đầu hội thoại: bấm là nhảy thẳng tới tin đó, dù tin cũ cỡ nào. Có nhiều tin
  ghim thì mở được cả danh sách.
- **Hẹn giờ gửi tin**: soạn trước, Zacord tự gửi đúng giờ.
- **Đồng bộ tin nhắn cũ từ điện thoại** (Zalo): kéo lịch sử trò chuyện về máy tính, kể cả trạng thái ghim.

### 👥 Ba kênh chat trong một cửa sổ
- **Zalo**, **Lotus Chat** và **Telegram** đăng nhập song song. Avatar từng tài khoản nằm trên cột trái, có số
  tin chưa đọc riêng.
- **Chia đôi màn hình**: hai kênh cạnh nhau, mỗi bên có danh sách hội thoại và khung chat riêng. Bấm vào kênh
  thứ ba trên cột trái thì kênh đó **thế chỗ khung đang dùng**, khung còn lại giữ nguyên. Bạn kéo vách để chỉnh
  độ rộng 4 cột theo ý mình.
- **Một chỗ cho mọi kênh**: **Hộp thư đến**, **Lịch**, **Ví QR** và **ô tìm kiếm** gom dữ liệu của mọi kênh đang
  đăng nhập. Mỗi mục có nhãn kênh (Zalo xanh / Lotus tím / Telegram xanh nhạt); bấm vào là Zacord tự chuyển
  sang đúng tài khoản.
- Mỗi tài khoản giữ riêng ghim, thư mục, biệt danh, ghi chú và đánh dấu.
- **Đăng xuất không mất dữ liệu**: đăng nhập lại là dùng tiếp như cũ.

### ✈️ Telegram (mới từ bản 0.9.8)
Dùng Telegram ngay trong Zacord, cạnh Zalo và Lotus Chat, không cần cài thêm ứng dụng Telegram trên máy tính.

- Đăng nhập bằng **mã QR** (Telegram → Cài đặt → Thiết bị → Liên kết thiết bị), hỗ trợ **mật khẩu hai lớp**.
- Chat riêng, nhóm, siêu nhóm và kênh: văn bản, ảnh, album, video, file, tin thoại, sticker, link, vị trí;
  **trả lời, thu hồi, thả cảm xúc**, @nhắc tên, gửi ảnh / file.
- **Ảnh động**: tìm theo từ khoá, theo chủ đề gợi ý hoặc xem mục đang thịnh hành, bấm là gửi.
- **Thư mục chat** đã tạo trên Telegram tự hiện ở cột trái của Zacord. Chuột phải vào hội thoại để thêm / bỏ khỏi
  thư mục, thay đổi được ghi lên Telegram.
- **Nhắc hẹn từ tin nhắn Telegram** được lưu vào **Lịch**. Đang đăng nhập Lotus Chat thì **Lota** cũng nhắc bạn,
  kèm tên hội thoại Telegram.
- Số chưa đọc, ghim và **tắt thông báo** đồng bộ hai chiều với app Telegram. Hội thoại trong *Lưu trữ* tính như tắt âm.
- Ảnh / video / file tải trực tiếp từ máy chủ Telegram và được lưu đệm trên máy; video xem được ngay khi đang tải.

### 🪷 Dành riêng cho Lotus Chat
- Thư mục **Convo** (các cuộc thảo luận tách từ nhóm) và **Mặc kệ** (hội thoại bật *Không làm phiền*),
  giống các tab trên app Lotus.
- **Kho bảo mật**: mở bằng mã khoá 6 số của Lotus để xem các hội thoại đã ẩn, hoặc đưa / bỏ hội thoại khỏi kho.
- Cảm xúc ❤️ 👍 😆 😮 😢 😡 đồng bộ hai chiều với app Lotus. Tên người được tag hiện thành chip, bấm vào để xem hồ sơ.
- Thẻ **tạo nhóm / tạo Convo** với các nút *Thêm người*, *Sao chép link mời*, *Đặt tên Convo*.
- Biết nhóm **Private** hay **Public** (hiện ở khung thông tin nhóm). Ghim hội thoại đồng bộ với Lotus.
- **Nhắc hẹn qua Lota** (trợ lý nhắc lịch của Lotus): tạo cuộc hẹn trong **Lịch**, Zacord nhắn Lota đúng mẫu
  câu và lưu lại khi Lota xác nhận.
- **Hồ sơ người dùng**: nhóm chung, ngày tham gia, **mã QR kết bạn** (link `lotuschat.vn/w/<tên người dùng>`).

### 🗂️ Sắp xếp hội thoại
- **Ghim**, **yêu thích**, đặt **biệt danh** và **ghi chú riêng** cho từng hội thoại.
- **Thư mục hội thoại** kiểu Telegram: tự tạo thư mục theo người, theo loại (bạn bè / người lạ / nhóm /
  Official Account / Convo / Mặc kệ), gắn màu nhãn.
- Danh sách nhóm hiện **tên người nhắn cuối** ("Lan: đã gửi file…").
- **Hộp thư đến** gom mọi thứ cần xử lý của mọi kênh: tin *chưa đọc*, *được nhắc tên*, *tin đã lên lịch*,
  *nhắc hẹn*, *tin đã đánh dấu*, *lời mời kết bạn*.
- **Tìm kiếm toàn bộ** hội thoại và nội dung tin nhắn của mọi kênh (không cần gõ dấu), có tab
  **Tất cả | Zalo | Lotus Chat | Telegram**. `Ctrl+F` tìm trong hội thoại đang mở.

### 📅 Lịch & nhắc hẹn
- **Lịch tháng âm – dương**: ngày âm, can chi, ngày lễ Việt Nam.
- Mọi **nhắc hẹn** của bạn (Zalo, Lotus và Telegram, từ mọi hội thoại) hiện trên lịch, kể cả nhắc lặp hằng ngày / tuần / tháng.
- **Tạo cuộc hẹn ngay từ lịch**: chọn ngày, chọn hội thoại (của kênh nào cũng được), xong. Với Lotus, cuộc hẹn
  được tạo qua bot **Lota**.

### 📎 Xem tài liệu & media ngay trong app
- Xem **ảnh, video, PDF, Word, Excel, PowerPoint, JSON, Markdown** mà không cần mở app khác.
- Bảng tính hiển thị dạng lưới như Excel. Tài liệu dài có **minimap** để cuộn nhanh.
- Khung thông tin bên phải liệt kê **Ảnh / Video, File, Link** của hội thoại (Lotus: lấy từ toàn bộ lịch sử),
  bấm **Xem thêm** để tải tiếp.
  Chuột phải → *Mở thư mục chứa file* để tìm nhanh file trên máy.
- **Thư viện media trên máy** (Zalo): ảnh và video tự lưu về máy, vẫn xem được khi link Zalo đã hết hạn.
  Tính năng này bật sẵn; đổi thư mục trong Cài đặt → Lưu trữ ảnh / video.

### 🧰 Tiện ích tích hợp
- **Ví QR**: lưu tài khoản ngân hàng, tạo mã QR chuyển khoản, gửi thông tin chuyển khoản cho bạn bè ở Zalo,
  Lotus hoặc Telegram trong một chạm. Ví dùng được cả khi chưa đăng nhập kênh nào.
- **Clipboard**: lịch sử copy, ghim mục hay dùng. Bấm `Ctrl+Shift+V` (Linux, phím tắt toàn hệ thống) để mở
  popup gọn ngay chỗ đang gõ, kể cả trong Zacord. Chọn một mục là dán luôn.
- **Sao lưu / khôi phục** toàn bộ dữ liệu ra một file `.7z` có mật khẩu (mật khẩu bảo vệ clipboard và Ví QR), hoặc
  **sao lưu lên Telegram**: file nằm trong *Tin nhắn đã lưu* của bạn (tối đa 2 GB), máy khác bấm một nút là khôi phục.

---

## 📦 Cài đặt

Tải gói cho máy của bạn ở trang [**Releases**](../../releases/latest):

| Hệ điều hành | File | Cách cài |
|---|---|---|
| **Linux** (Ubuntu, Debian, Pop!_OS, Mint…) | `zacord-gpui_<phiên bản>_amd64.deb` | `sudo apt install ./zacord-gpui_*_amd64.deb` |
| **macOS** 11+ (Apple Silicon & Intel) | `Zacord-<phiên bản>-macos-universal.dmg` | Mở file `.dmg`, kéo **Zacord** vào **Applications** |
| **Windows** 10/11 (64-bit) | `Zacord-<phiên bản>-windows-x64-setup.exe` | Chạy file cài đặt (không cần quyền admin) |
| Windows (không cần cài) | `Zacord-<phiên bản>-windows-x64-portable.zip` | Giải nén, chạy `Zacord.exe` |

> **Lần đầu mở trên macOS / Windows:** Zacord chưa được ký số nên hệ điều hành sẽ hỏi lại.
> - **macOS:** chuột phải vào Zacord trong Applications → **Open** → **Open**.
>   Nếu báo *"damaged"*: chạy `xattr -dr com.apple.quarantine /Applications/Zacord.app` rồi mở lại.
> - **Windows:** ở màn hình SmartScreen chọn **More info** → **Run anyway**.

**Cài xong là dùng được ngay** cho Zalo, Lotus Chat và Telegram, không phải cài thêm gì. Mỗi gói đã kèm sẵn
ba máy chủ nội bộ (Zalo, Lotus và Telegram), Zacord tự bật chúng khi mở và tắt khi đóng. Công cụ phát video / âm thanh (mpv), xem PDF
(poppler) và sao lưu (7-Zip) được đóng kèm sẵn trong bản macOS / Windows. Bản Linux tự cài chúng qua
`apt`, cùng font chữ, emoji màu và LibreOffice để xem Word / Excel / PowerPoint.

**Cập nhật:** tải bản mới và cài đè lên bản cũ. Dữ liệu và phiên đăng nhập được giữ nguyên.

---

## 🚀 Hướng dẫn sử dụng

### 1. Đăng nhập
Mở **Zacord** (menu ứng dụng / icon trên màn hình nền / lệnh `zacord`):

- **Zalo:** cửa sổ đăng nhập hiện mã QR. Mở **Zalo trên điện thoại → Quét mã QR** và xác nhận.
- **Lotus Chat:** bấm avatar **Lotus** trên cột trái, rồi quét mã QR bằng **app Lotus Chat** trên điện thoại.
- **Telegram:** bấm icon **Telegram** trên cột trái.
  1. Quét mã QR: mở **Telegram trên điện thoại → Cài đặt → Thiết bị → Liên kết thiết bị**.
  2. Nếu tài khoản bật *Xác minh hai bước*, nhập mật khẩu (mật khẩu không được lưu lại).

Lần sau mở app không cần quét lại. Muốn đăng xuất: bấm nút **Đăng xuất** (mũi tên ra cửa) cạnh tên tài khoản ở góc dưới. Dữ liệu vẫn
được giữ, đăng nhập lại là dùng tiếp.

### 2. Làm quen giao diện

```
┌──────┬──────────────────┬──────────────────────────────────┬──────────────┐
│ Zalo │ Danh sách        │ Khung chat                       │ Thông tin    │
│ Lotus│ hội thoại        │                                  │ hội thoại    │
│ Tele │                  │                                  │ (ảnh, file,  │
│──────│                  │                                  │  link, thành │
│ Thư  │ 🔍 Tìm kiếm       │  Tin nhắn …                      │  viên…)      │
│ mục  │ 📌 Đã ghim        │                                  │              │
│ Nhóm │ 💬 Tin nhắn       │                                  │              │
│ Convo│    trực tiếp      │ ┌──────────────────────────────┐ │              │
│  ＋  │                  │ │ Nhắn tin…   😀 GIF 🎁          │ │              │
└──────┴──────────────────┴──────────────────────────────────┴──────────────┘
```

- **Cột trái:** avatar các tài khoản Zalo / Lotus / Telegram (bấm để chuyển), bên dưới là thư mục hội thoại của tài khoản đang
  xem. Bấm **＋** để tạo thư mục mới.
- **Thanh tiêu đề:** ô tìm kiếm, **Hộp thư đến**, **Ví QR**, **Lịch**. Nút **chia đôi màn hình** nằm ở cuối cột trái.
- **Chuột phải** vào hội thoại hoặc tin nhắn để xem mọi thao tác (ghim, đặt biệt danh, chuyển tiếp, hẹn nhắc…).

### 3. Chat hai kênh cùng lúc (chia đôi màn hình)

```
┌──────┬────────────┬─────────────────┬────────────┬─────────────────┐
│ Zalo │ Hội thoại  │ Chat Zalo       │ Hội thoại  │ Chat Lotus      │
│ Lotus│ Zalo       │                 │ Lotus      │                 │
│ ...  │            │                 │            │                 │
└──────┴────────────┴─────────────────┴────────────┴─────────────────┘
          ↔ kéo         ↔ kéo vách giữa      ↔ kéo
```

1. Đăng nhập **ít nhất hai kênh** (Zalo, Lotus Chat, Telegram), mở cửa sổ đủ rộng (toàn màn hình là vừa).
2. Bấm nút **chia đôi** (biểu tượng hai cột) ở **cuối cột trái**. Bấm lần nữa để tắt.
3. Bấm vào khung nào thì khung đó thành **khung đang dùng**, có vạch màu ở trên (xanh: Zalo, tím: Lotus, xanh
   nhạt: Telegram). Ô tìm kiếm, `Ctrl+F`, thư mục trên cột trái và nút *Thành viên* áp vào khung này.
4. Muốn xem **kênh thứ ba**: bấm icon của nó trên cột trái — kênh đó **thế chỗ khung đang dùng**, khung kia giữ
   nguyên. Ví dụ đang chia đôi Zalo | Lotus và khung Zalo đang dùng, bấm Telegram → Telegram | Lotus.
5. **Ghim kênh vào một bên**: kéo icon kênh trên cột trái, thả vào khung trái hoặc phải. Từ đó kênh chỉ hiện ở
   đúng bên đã ghim (icon có dấu hai cột nhỏ, cột sáng là bên được ghim). **Ghim được nhiều kênh
   chung một bên**: chúng thay phiên nhau ở bên đó, bấm icon kênh nào thì kênh đó hiện ra. Nếu mọi kênh đều ghim một
   bên thì bên kia để trống. Bấm **chuột phải** vào icon để ghim hoặc **Bỏ ghim vị trí**.
6. **Kéo các vạch dọc** giữa các cột để chỉnh độ rộng. Zacord nhớ bố cục và hai kênh đang chia đôi cho lần sau.

### 4. Những việc hay làm

| Muốn… | Làm thế này |
|---|---|
| Chuyển giữa Zalo, Lotus và Telegram | Bấm avatar tài khoản trên cột trái, hoặc bật **chia đôi màn hình** |
| Xem hội thoại trong Kho bảo mật (Lotus) | Bấm **Kho bảo mật** dưới *Bạn bè* → nhập mã khoá 6 số của Lotus |
| Ẩn một hội thoại vào Kho bảo mật | Chuột phải vào hội thoại → **Ẩn vào kho bảo mật** |
| Tạo nhóm mới (cả ba kênh) | Bấm **Tạo nhóm** cạnh **Bạn bè** → đặt tên, chọn người |
| Thêm người đang chat vào nhóm (cả ba kênh) | Bấm nút **Thêm vào nhóm** cạnh nút ghim ở đầu khung chat → chọn nhóm |
| Sửa nhanh tin vừa gửi (cả ba kênh) | Ô nhập đang trống, bấm phím **↑** → sửa → **Enter** (Esc để huỷ). Zalo không có chức năng sửa nên tin cũ được thu hồi rồi gửi lại |
| Chuyển tiếp nhiều tin cùng lúc (cả ba kênh) | Chuột phải vào một tin → **Chọn Nhiều Tin Nhắn**, bấm thêm các tin khác → **Chuyển tiếp** (Esc để thôi) |
| Sao chép link mời vào nhóm (Lotus) | Mở khung thông tin nhóm → **Sao chép link mời** (dưới mục *Thành viên*) |
| Đồng bộ tin nhắn cũ từ điện thoại (Zalo) | **Cài đặt** (⚙ góc dưới) → **Dữ liệu** → *Đồng bộ tin nhắn cũ*, rồi xác nhận trên điện thoại |
| Hẹn giờ gửi một tin | Bấm **＋** cạnh ô nhập → **Lên Lịch Tin Nhắn** → chọn thời điểm (xem lại ở **Hộp thư đến → Đã lên lịch**) |
| Tạo nhắc hẹn | Chuột phải vào tin → **Nhắc hẹn**, hoặc mở **Lịch** → chọn ngày → **＋ Tạo cuộc hẹn** (chọn hội thoại Lotus → nhắc qua bot Lota) |
| Tìm trong một kênh | Gõ vào ô tìm kiếm trên cùng → bấm tab **Zalo**, **Lotus Chat** hoặc **Telegram** |
| Kết bạn với người dùng Lotus | Bấm vào tên / avatar → **QR Code** → quét bằng app Lotus Chat |
| Tìm lại một tin | Gõ vào ô tìm kiếm trên cùng (không cần dấu); đang trong hội thoại thì `Ctrl+F` |
| Lưu tin quan trọng | Chuột phải → **Đánh dấu tin nhắn**, xem lại ở **Hộp thư đến → Đánh dấu** |
| Gửi số tài khoản ngân hàng | **Ví QR** → chọn tài khoản → **Gửi cho…** |
| Sao lưu dữ liệu | **Cài đặt → Dữ liệu → Sao lưu (.7z)** hoặc **Sao lưu lên Telegram** |
| Xem phiên bản đang dùng | **Cài đặt**: dòng phiên bản ở chân menu bên trái |

### Phím tắt

| Phím | Tác dụng |
|---|---|
| `Enter` · `Shift+Enter` | Gửi tin · xuống dòng trong ô nhập |
| `Ctrl+F` | Tìm trong hội thoại đang mở |
| `Ctrl+K` | Tìm trong mọi hội thoại |
| `Ctrl+Shift+V` | Mở popup Clipboard tại chỗ đang gõ (đổi được trong Cài đặt → Tiện ích) |
| `Esc` | Đóng cửa sổ / popup đang mở |
| `Space` · `←` `→` · `↑` `↓` | Khi xem video: dừng/phát · tua 5 giây · âm lượng |
| `←` `→` `↑` `↓` · `PgUp` `PgDn` · `Enter` | Trong Lịch: di chuyển ngày · đổi tháng · tạo cuộc hẹn |

---

## ❓ Câu hỏi thường gặp

<details>
<summary><b>Zacord có phải ứng dụng chính thức của Zalo, Lotus Chat hay Telegram không?</b></summary>

Không. Zacord là dự án độc lập, **không liên kết với Zalo / VNG, Lotus Chat / VCCorp hay Telegram**. Zacord kết nối
bằng tài khoản cá nhân của bạn, giống như bản web / máy tính của từng dịch vụ. Hãy dùng có trách nhiệm:
ứng dụng không chính thức có thể vi phạm điều khoản dịch vụ và ảnh hưởng tới tài khoản.
</details>

<details>
<summary><b>Dữ liệu của tôi được lưu ở đâu?</b></summary>

Hoàn toàn trên máy của bạn:

| | Linux | macOS | Windows |
|---|---|---|---|
| Tin nhắn, phiên đăng nhập Zalo | `~/.local/share/zacord/` | `~/Library/Application Support/Zacord/` | `%LOCALAPPDATA%\Zacord\` |
| Phiên đăng nhập + nhắc hẹn Lotus Chat | `~/.config/Locord/` | `~/.config/Locord/` | `.config\Locord\` trong thư mục người dùng |
| Phiên đăng nhập Telegram (`telegram-session.json`) | `~/.config/Zacord/` | `~/.config/Zacord/` | `.config\Zacord\` trong thư mục người dùng |
| Ảnh / file Telegram đã tải (bộ đệm, tự dọn sau 30 ngày) | `~/.cache/zacord/telegram-media/` | `~/Library/Caches/Zacord/telegram-media/` | `%LOCALAPPDATA%\Zacord\cache\telegram-media\` |
| Cài đặt giao diện | `~/.config/Zacord/` | `~/.config/Zacord/` | `%USERPROFILE%\.config\Zacord\` |
| Ảnh / video đã lưu | `~/Zacord/Media/` | `~/Zacord/Media/` | `%USERPROFILE%\Zacord\Media\` |

Thư mục ảnh / video đổi được trong **Cài đặt → Lưu trữ ảnh / video**. Lịch sử clipboard được mã hoá
trước khi ghi xuống ổ đĩa. Tin nhắn Lotus Chat và Telegram được đọc trực tiếp từ máy chủ của dịch vụ, Zacord
không lưu bản sao.

**Khoá đăng nhập được bảo vệ thế nào?** Cookie Zalo, khoá phiên Telegram / Lotus Chat, lịch sử clipboard và Ví QR đều được
mã hoá (AES-256-GCM) bằng một khoá chính. Khoá chính nằm trong kho khoá của hệ điều hành, không nằm trong tệp:

| Hệ điều hành | Kho khoá |
|---|---|
| Linux | Secret Service — GNOME Keyring, KWallet (Plasma 5.97+ / 6), KeePassXC; KDE đời cũ: gọi thẳng KWallet |
| Windows | Credential Manager |
| macOS | Keychain |

Máy Linux không có kho khoá nào thì Zacord vẫn chạy với tệp `~/.config/Zacord/vault.key` (chỉ bạn đọc được) và
nhắc bạn cài kho khoá. Ba máy chủ nội bộ chỉ nhận lệnh gọi mang mã sinh từ khoá chính, nên chương trình khác trên
máy không đọc / gửi được tin qua chúng. Chép riêng thư mục dữ liệu sang máy khác sẽ không đăng nhập được — phải
quét QR lại. Biến `ZCA_MASTER_KEY` (≥ 16 ký tự) để tự đặt khoá chính cho máy không có màn hình.
</details>

<details>
<summary><b>Đăng xuất có làm mất tin nhắn không?</b></summary>

Không. Đăng xuất chỉ ngắt phiên. Tin nhắn, ghim, thư mục, ghi chú… vẫn còn nguyên, đăng nhập lại
(quét QR) là dùng tiếp.
</details>

<details>
<summary><b>Nhắc hẹn tạo trên app Lotus không hiện trong Lịch của Zacord?</b></summary>

Lotus Chat chưa có cách đọc danh sách nhắc hẹn từ máy tính. Zacord chỉ biết các cuộc hẹn **tạo từ Zacord**
(qua bot Lota), lưu ở `~/.config/Locord/lotus-reminders.json`. Cuộc hẹn tạo trực tiếp với Lota trên điện thoại
vẫn nhắc bình thường, chỉ là không hiện trong Lịch của Zacord.
</details>

<details>
<summary><b>Không thấy nút chia đôi màn hình hoạt động?</b></summary>

Chia đôi chỉ bật khi **ít nhất hai kênh đã đăng nhập** và cửa sổ rộng từ khoảng 1100 px
trở lên.
Thu nhỏ cửa sổ thì Zacord tự quay về bố cục một tài khoản, mở rộng lại thì chia đôi tiếp.
</details>

<details>
<summary><b>Ảnh / video cũ báo "đã hết hạn hoặc không tải được"?</b></summary>

Zalo chỉ giữ ảnh và video trên máy chủ một thời gian. Những file đã bị Zalo xoá trước khi Zacord kịp lưu
về máy thì không lấy lại được. Từ khi dùng Zacord, ảnh và video mới sẽ được tự lưu vào thư viện trên
máy nên luôn xem được.
</details>

<details>
<summary><b>Tôi đã ghim hội thoại trên điện thoại nhưng Zacord không hiện ghim?</b></summary>

Zacord lấy danh sách ghim từ máy chủ (Zalo giống Zalo PC; Lotus Chat đồng bộ hai chiều) và cập nhật lại
sau mỗi lần đồng bộ. Nếu Zalo không đưa ghim từ điện thoại lên máy chủ, hãy ghim lại trong Zacord. Ghim
từ Zacord sẽ đồng bộ sang các thiết bị khác.
</details>

<details>
<summary><b>Mở Zacord báo cổng 29467 đang bận?</b></summary>

Không sao, Zacord tự tìm cổng trống khác cho máy chủ nội bộ và dùng cổng đó.
Muốn chọn cổng cụ thể: `ZACORD_PORT=4000 zacord`.
</details>

<details>
<summary><b>Báo lỗi hoặc góp ý ở đâu?</b></summary>

Tạo [Issue](../../issues) kèm mô tả và (nếu được) file **debug dump**: **Cài đặt → Debug → Xuất log (.dump)**.
File này tự ẩn cookie, token, mật khẩu, nhưng bạn vẫn nên mở xem lại trước khi gửi.
</details>

---

## 🛠️ Dành cho nhà phát triển

Zacord gồm các phần trong cùng repo:

| Thư mục | Vai trò |
|---|---|
| [`zacord-gpui/`](zacord-gpui/) | Ứng dụng desktop (Rust + GPUI): giao diện, đóng gói `.deb` / `.dmg` / `.exe` |
| [`crates/zca`](crates/zca/) | Thư viện Zalo client viết bằng Rust (port của `zca-js`): đăng nhập QR, realtime, đồng bộ |
| [`crates/zca-server`](crates/zca-server/) | Máy chủ nội bộ cho **Zalo**: REST + SSE (axum), lưu mọi thứ vào **SQLite** (cổng 29467) |
| [`crates/locord-server`](crates/locord-server/) | Máy chủ nội bộ cho **Lotus Chat**: nói giao thức MTProto với máy chủ Lotus, đưa ra cùng kiểu REST + SSE (cổng 3003) |
| [`crates/telecord-server`](crates/telecord-server/) | Máy chủ nội bộ cho **Telegram**: MTProto theo schema TL chính thức (`schema/api.tl`), đăng nhập QR + mật khẩu hai lớp (SRP), cùng kiểu REST + SSE (cổng 3004) |

```bash
./zacord-gpui/run.sh                    # build cả ba máy chủ + app rồi mở (môi trường dev)
(cd zacord-gpui && cargo run)           # chỉ mở app: tự bật các máy chủ đã build trong repo
cargo test -p zca-server                # test máy chủ Zalo
(cd crates/locord-server && cargo test) # test máy chủ Lotus
(cd crates/telecord-server && cargo test) # test máy chủ Telegram
(cd zacord-gpui && cargo test)          # test ứng dụng
```

Chạy riêng máy chủ Zalo: `cargo run -p zca-server -- --port 29467` (hoặc `docker compose up --build`);
`SQLITE_PATH` chọn file DB, `RUST_LOG=info` để xem log. Máy chủ Lotus: `locord-server --port 3003`
(`--demo` = dữ liệu mẫu, không cần tài khoản thật). Tài liệu dịch ngược giao thức Lotus:
[`crates/locord-server/docs/RE-LotusChat.md`](crates/locord-server/docs/RE-LotusChat.md).

Máy chủ Telegram: `telecord-server --port 3004`. Ứng dụng có sẵn `api_id` /
`api_hash`; muốn dùng cặp khác thì đặt biến môi trường `TELEGRAM_API_ID` / `TELEGRAM_API_HASH`. `TELEGRAM_DEBUG=1` để xem log chi tiết. Schema TL
(`crates/telecord-server/schema/api.tl`) là bản của Telegram Desktop; cập nhật layer = thay tệp này.

Chi tiết build, kiến trúc và quy ước code: [`zacord-gpui/README.md`](zacord-gpui/README.md).

### Phát hành

Phiên bản theo [Semantic Versioning](https://semver.org), **tự động** bằng GitHub Actions khi push lên
`main` theo [Conventional Commits](https://www.conventionalcommits.org):

| Commit | Kết quả |
|---|---|
| `feat: …` | nâng **MINOR** (0.3.0 → 0.4.0) |
| `fix: …` / `perf: …` | nâng **PATCH** (0.3.0 → 0.3.1) |
| `feat!: …` hoặc thân có `BREAKING CHANGE:` | nâng **MAJOR** (0.3.0 → 1.0.0) |
| `docs:` `chore:` `ci:` `refactor:` `test:` … | không phát hành |

CI ghi phiên bản mới, gắn tag `vX.Y.Z`, build `.deb` + `.dmg` + bộ cài Windows và tạo Release.
Sau mỗi lần phát hành nhớ `git pull` để lấy commit `chore(release)` của CI.

---

<div align="center">

Mã nguồn theo giấy phép **GPL-3.0-or-later** · Zacord không liên kết với Zalo / VNG, Lotus Chat / VCCorp hay Telegram · Discord là thương hiệu của Discord Inc.

</div>
