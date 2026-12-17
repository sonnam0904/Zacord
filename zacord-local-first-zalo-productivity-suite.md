# Zacord -- Local-first Productivity Suite for Zalo 

## 1. Tổng quan ý tưởng

Xây dựng một hệ sinh thái ứng dụng mở rộng cho **Zalo Chat** mà
không cần truy cập database hoặc backend của Zalo.

Định hướng sản phẩm:

**Local-first Zalo Productivity Suite** -- một lớp ứng dụng chạy trên
trình duyệt, bổ sung các tính năng quản lý công việc, ghi chú, tìm kiếm,
AI và tự động hóa cho Zalo.

### Nguyên tắc thiết kế

-   Không cần truy cập database của Zalo.
-   Không cần backend riêng cho các tính năng local.
-   Đọc dữ liệu đang hiển thị trên giao diện Zalo Web (DOM) hoặc dữ liệu
    do người dùng chủ động chọn/cung cấp.
-   Dữ liệu do extension tạo ra được lưu trên máy người dùng.
-   Có thể backup/restore bằng file; đồng bộ nhiều thiết bị là tính năng
    tùy chọn, cần cơ chế riêng.
-   Không can thiệp trái phép vào API nội bộ, cookie, session hoặc cơ
    chế xác thực của Zalo.
-   Người dùng kiểm soát dữ liệu được thu thập, lưu trữ và xóa.

------------------------------------------------------------------------

## 2. Danh sách ứng dụng và tính năng đề xuất

Các tính năng được chia thành sáu nhóm.

### A. Quản lý hội thoại và công việc

#### 1. Chat Task Manager

Biến tin nhắn thành công việc cá nhân.

-   Lưu một tin nhắn thành task.
-   Gắn tiêu đề, mô tả, deadline và độ ưu tiên.
-   Theo dõi trạng thái: To do / Doing / Done.
-   Hiển thị task theo người liên hệ hoặc nhóm chat.
-   Nhắc việc theo thời gian.
-   Có chế độ Kanban và danh sách.

#### 2. Chat Notes

Hệ thống ghi chú riêng cho từng người hoặc nhóm chat.

-   Ghi chú thông tin khách hàng hoặc nội dung trao đổi.
-   Lưu các quyết định và cam kết.
-   Gắn tag, phân loại và tìm kiếm.
-   Liên kết ghi chú với tin nhắn đã bookmark hoặc task.
-   Lưu hoàn toàn trong local database.

#### 3. Mini CRM

Biến danh sách hội thoại thành CRM cá nhân.

-   Phân loại khách hàng.
-   Lưu thông tin do người dùng nhập: số điện thoại, email, công ty, nhu
    cầu.
-   Ghi chú chăm sóc khách hàng.
-   Theo dõi lịch sử tương tác do người dùng lưu.
-   Nhắc lịch follow-up.
-   Quản lý trạng thái khách hàng và cơ hội bán hàng.

#### 4. Smart Follow-up

Theo dõi các cuộc hội thoại cần phản hồi.

-   Đánh dấu cuộc hội thoại đang chờ phản hồi.
-   Đặt thời điểm nhắc lại.
-   Danh sách khách hàng cần liên hệ.
-   Trạng thái Waiting / Replied / Follow-up.
-   Gắn lý do hoặc ghi chú cho lần follow-up tiếp theo.

### B. Tìm kiếm và quản lý dữ liệu

#### 5. Zalo Universal Search

Tìm kiếm trong dữ liệu cá nhân mà extension đã lưu.

-   Tìm tin nhắn đã bookmark.
-   Tìm ghi chú, task và liên hệ.
-   Tìm theo từ khóa hoặc khoảng thời gian.
-   Tìm kiếm trên toàn bộ dữ liệu local.
-   Có thể mở rộng sang tìm kiếm ngữ nghĩa bằng embedding.

Lưu ý: đây không mặc nhiên là công cụ tìm kiếm toàn bộ lịch sử tin nhắn
trên máy chủ Zalo.

#### 6. Message Bookmark Manager

Quản lý các tin nhắn quan trọng.

-   Lưu tin nhắn do người dùng chọn.
-   Phân nhóm theo collection.
-   Lưu nội dung trích dẫn, thời điểm và thông tin hội thoại phù hợp.
-   Lưu tham chiếu tới ảnh, file hoặc đường dẫn nếu người dùng chủ động
    lưu.
-   Gắn nhãn, ghi chú và tìm kiếm.

#### 7. Personal Knowledge Base

Biến nội dung được người dùng chọn từ các cuộc trò chuyện thành kho tri
thức cá nhân.

-   Lưu nội dung quan trọng.
-   Liên kết người, nhóm, dự án và chủ đề.
-   Tạo knowledge graph.
-   Tìm kiếm toàn văn và ngữ nghĩa.
-   Có thể dùng embedding local để giảm phụ thuộc dịch vụ bên ngoài.

### C. AI Assistant

#### 8. AI Reply Assistant

Trợ lý soạn thảo câu trả lời.

-   Đề xuất câu trả lời dựa trên nội dung hội thoại được cung cấp.
-   Viết lại tin nhắn chuyên nghiệp hơn.
-   Điều chỉnh giọng điệu: thân thiện, trang trọng, ngắn gọn, thuyết
    phục.
-   Dịch Việt -- Anh -- Trung và các ngôn ngữ khác.
-   Tóm tắt nội dung hội thoại đang mở.
-   Người dùng duyệt và gửi thủ công; không tự ý gửi tin nhắn.

#### 9. Conversation Summarizer

Tóm tắt nội dung hội thoại.

-   Tóm tắt các tin nhắn đang hiển thị hoặc được người dùng chọn.
-   Trích xuất quyết định.
-   Nhận diện công việc cần thực hiện.
-   Trích xuất thông tin khách hàng.
-   Tạo báo cáo trao đổi.
-   Đánh dấu nội dung nào là dữ liệu trích xuất, nội dung nào là suy
    luận của AI.

#### 10. AI Chat Memory

Tạo trí nhớ cá nhân cho từng liên hệ hoặc nhóm.

Ví dụ câu hỏi có thể trả lời từ dữ liệu đã lưu:

-   Người này là ai?
-   Đã lưu những nội dung trao đổi quan trọng nào?
-   Đang quan tâm sản phẩm hoặc dịch vụ nào?
-   Lần trước đã hứa điều gì?
-   Vấn đề nào còn chưa giải quyết?

Trí nhớ chỉ dựa trên dữ liệu người dùng đã lưu hoặc cho phép xử lý; cần
có khả năng xem, chỉnh sửa và xóa.

### D. Cá nhân hóa giao diện Zalo

#### 11. Chat Color & Theme

-   Đổi màu từng cuộc hội thoại ở lớp giao diện extension.
-   Đặt background riêng.
-   Tùy chỉnh font và kích thước chữ.
-   Dark mode nâng cao.

#### 12. Conversation Organizer

-   Tạo thư mục cá nhân.
-   Phân nhóm theo công việc, gia đình, khách hàng hoặc dự án.
-   Gắn màu cho hội thoại.
-   Ẩn hoặc thu gọn hội thoại trong giao diện cá nhân của extension,
    không xóa hay thay đổi dữ liệu Zalo.

#### 13. Custom Profile

-   Ghi chú riêng về từng người.
-   Gắn nhãn VIP, Khách hàng, Đồng nghiệp.
-   Hiển thị thông tin bổ sung cạnh tên liên hệ.
-   Lưu thông tin do người dùng nhập hoặc xác nhận.

#### 14. Message Translator

-   Dịch nội dung tin nhắn được chọn.
-   Dịch nhiều tin nhắn cùng lúc trong phạm vi nội dung có sẵn.
-   Hiển thị song ngữ.
-   Cho phép sao chép bản dịch.

### E. Tiện ích nâng cao

#### 15. Clipboard Manager

Quản lý lịch sử nội dung người dùng chủ động copy, có tùy chọn loại trừ
nội dung nhạy cảm và tự động xóa sau một khoảng thời gian.

#### 16. Snippet Manager

-   Lưu các mẫu tin nhắn thường dùng.
-   Chèn nhanh bằng shortcut.
-   Phân loại theo mục đích: chăm sóc khách hàng, báo giá, hỗ trợ, nội
    bộ.
-   Hỗ trợ biến mẫu như tên khách hàng hoặc tên sản phẩm.

#### 17. File Manager

-   Quản lý danh sách file, link và tài liệu người dùng chủ động lưu từ
    Zalo.
-   Gắn tag và ghi chú.
-   Tìm kiếm theo tên, loại file hoặc hội thoại liên quan.
-   Không mặc định quét toàn bộ file hoặc dữ liệu riêng tư của Zalo.

#### 18. Chat Exporter

-   Xuất nội dung đang hiển thị hoặc được người dùng chọn.
-   Hỗ trợ Markdown, JSON và CSV.
-   Có tùy chọn ẩn thông tin nhạy cảm.
-   Hiển thị bản xem trước trước khi xuất.

#### 19. Message Formatter

-   Soạn tin nhắn theo template.
-   Hỗ trợ danh sách, cấu trúc nội dung và bảng biểu khi giao diện đích
    cho phép.
-   Chuẩn hóa nội dung trước khi người dùng gửi.

#### 20. Quick Launcher

-   Mở command palette bằng `Ctrl + K`.
-   Tìm liên hệ, ghi chú, task và bookmark đã lưu.
-   Thực hiện lệnh nhanh.
-   Có thể mở rộng bằng hệ thống command/plugin.

### F. Automation

#### 21. Auto Tagging

-   Phân loại nội dung được người dùng chọn theo từ khóa.
-   Đề xuất nhãn như Deadline, Báo giá, Hỗ trợ, Khách hàng.
-   Cho phép người dùng xác nhận trước khi lưu.

#### 22. Smart Notification

-   Theo dõi từ khóa quan trọng trong nội dung đang hiển thị hoặc sự
    kiện giao diện mà extension có thể quan sát.
-   Thông báo khi phát hiện nội dung phù hợp.
-   Không đảm bảo giám sát tin nhắn khi Zalo Web đóng hoặc khi nội dung
    chưa được tải.

#### 23. Scheduled Reminder

-   Nhắc lịch gửi tin nhắn hoặc follow-up.
-   Lưu nội dung nháp.
-   Thông báo vào thời điểm đã đặt.
-   Không tự động gửi tin nhắn qua API Zalo.

#### 24. Workflow Automation

Cho phép tạo quy tắc đơn giản, ví dụ:

-   Khi lưu tin nhắn có từ khóa "deadline" → đề xuất tạo task.
-   Khi gắn nhãn khách hàng VIP → thêm vào nhóm VIP cá nhân.
-   Khi bookmark một link → lưu vào Knowledge Base.
-   Khi ghi chú có ngày tháng → đề xuất tạo reminder.

Nên có màn hình lịch sử chạy workflow, cơ chế bật/tắt và yêu cầu xác
nhận với hành động có ảnh hưởng.

------------------------------------------------------------------------

## 3. Kiến trúc kỹ thuật đề xuất

### 3.1. Hình thức triển khai

Nên xây dựng bằng **Chrome Extension Manifest V3**, thay vì sửa trực
tiếp source code Zalo Web.

### 3.2. Sơ đồ kiến trúc

``` text
┌──────────────────────────────────────────────┐
│                  Zalo Web                     │
│      DOM · Current conversation · Messages    │
└──────────────────────┬───────────────────────┘
                       │
                       ▼
┌──────────────────────────────────────────────┐
│             Extension Core                    │
│                                              │
│  Content Script       DOM Observer             │
│  UI Injection         Message Parser           │
│  Event Handler        Command Palette          │
└──────────────────────┬───────────────────────┘
                       │
                       ▼
┌──────────────────────────────────────────────┐
│               Local Data Layer                │
│                                              │
│  IndexedDB                Chrome Storage       │
│  Tasks                    Settings             │
│  Notes                    Preferences          │
│  Bookmarks                Shortcuts            │
│  Contacts                 UI configuration     │
│                                              │
│  Optional local AI: Embedding / Search / AI    │
└──────────────────────┬───────────────────────┘
                       │
                       ▼
┌──────────────────────────────────────────────┐
│             Productivity UI                   │
│  Sidebar · Dashboard · Popup · Context Menu    │
└──────────────────────────────────────────────┘
```

### 3.3. Công nghệ đề xuất

  Thành phần       Công nghệ                  Vai trò
  ---------------- -------------------------- ------------------------------
  Extension        Chrome Manifest V3         Nền tảng extension
  UI               React + TypeScript         Giao diện
  DOM monitoring   MutationObserver           Theo dõi thay đổi DOM
  Local database   Dexie.js + IndexedDB       Lưu dữ liệu có cấu trúc
  Settings         chrome.storage.local       Cấu hình extension
  Search           MiniSearch / FlexSearch    Tìm kiếm toàn văn
  AI local         Transformers.js / Ollama   Xử lý AI cục bộ tùy cấu hình
  UI injection     Shadow DOM                 Cô lập CSS và UI extension
  Build            Vite                       Build và phát triển

### 3.4. Vai trò từng lớp

**Content Script** - Tương tác với DOM của Zalo Web. - Nhận diện hội
thoại và nội dung đang hiển thị. - Gắn các điểm tương tác như nút lưu,
nút tạo task. - Chỉ đọc dữ liệu cần thiết và trong phạm vi người dùng
cho phép.

**DOM Observer** - Dùng `MutationObserver` theo dõi thay đổi giao
diện. - Phát hiện khi người dùng chuyển hội thoại hoặc nội dung mới được
render. - Tránh quét DOM liên tục không cần thiết. - Có cơ chế
debounce/throttle và xử lý khi cấu trúc DOM thay đổi.

**Extension Core / Background** - Điều phối sự kiện giữa content script
và giao diện extension. - Quản lý notification và reminder. - Xử lý
command và workflow. - Không phụ thuộc backend Zalo.

**Local Data Layer** - IndexedDB lưu dữ liệu nghiệp vụ. - Chrome Storage
lưu cấu hình nhỏ. - Có versioning cho schema và cơ chế migration. - Có
backup/restore.

**Productivity UI** - Sidebar trong Zalo Web. - Popup của extension. -
Dashboard quản lý task, CRM và ghi chú. - Command palette và context
menu.

------------------------------------------------------------------------

## 4. Giới hạn và lưu ý kỹ thuật

  ------------------------------------------------------------------------
  Tính năng                    Có cần database Zalo? Giới hạn
  --------------------- ---------------------------- ---------------------
  Notes, Tasks, CRM                            Không Dữ liệu do người dùng
                                                     quản lý

  Bookmark tin nhắn                            Không Cần người dùng
                                                     chọn/lưu nội dung

  Theme, UI                                    Không Phụ thuộc DOM/CSS của
  customization                                      Zalo

  AI trả lời                                   Không Cần nội dung được
                                                     cung cấp cho AI

  Tìm kiếm dữ liệu đã                          Không Chỉ tìm trong kho
  lưu                                                local

  Tóm tắt tin nhắn đang                        Không Chỉ có nội dung được
  hiển thị                                           render/chọn

  Tìm kiếm toàn bộ lịch            Không thể đảm bảo Tin nhắn cũ có thể
  sử Zalo                                            chưa được tải

  Đồng bộ nhiều máy                Không cần DB Zalo Cần dịch vụ hoặc cơ
                                                     chế đồng bộ riêng
  ------------------------------------------------------------------------

### Các giới hạn quan trọng

1.  Extension chỉ đọc được dữ liệu mà Zalo Web thực sự render hoặc dữ
    liệu người dùng chủ động cung cấp.
2.  Không mặc định truy xuất toàn bộ lịch sử chat, tin nhắn cũ chưa tải
    hoặc dữ liệu nằm trên server Zalo.
3.  DOM của Zalo có thể thay đổi; parser cần có kiểm thử và cơ chế
    fallback.
4.  Không nên phụ thuộc vào API nội bộ không được công khai hoặc cơ chế
    xác thực riêng của Zalo.
5.  Không lưu cookie, session, token hoặc thông tin xác thực Zalo.
6.  Dữ liệu cá nhân nên được mã hóa khi phù hợp, có chức năng backup,
    restore và xóa dữ liệu.
7.  AI bên ngoài có thể gửi nội dung ra dịch vụ của bên thứ ba; cần
    thông báo rõ và yêu cầu người dùng đồng ý. Ưu tiên xử lý local khi
    khả thi.

------------------------------------------------------------------------

## 5. Ba sản phẩm chủ lực nên ưu tiên

Không nên triển khai tất cả 24 tính năng cùng lúc. Có thể chia thành ba
module/sản phẩm chính.

### 5.1. Zalo CRM & Productivity

**Ưu tiên 1 -- nền tảng cốt lõi**

Bao gồm: - Mini CRM. - Chat Notes. - Chat Task Manager. - Smart
Follow-up. - Message Bookmark Manager.

Giá trị: - Có ích trong sử dụng hàng ngày. - Không cần AI để tạo ra giá
trị ban đầu. - Dữ liệu có thể lưu hoàn toàn local. - Phù hợp với người
bán hàng, tư vấn và chăm sóc khách hàng.

### 5.2. Zalo AI Copilot

**Ưu tiên 2 -- tạo khác biệt**

Bao gồm: - AI Reply Assistant. - Conversation Summarizer. - AI Chat
Memory. - Message Translator. - AI Search.

Giá trị: - Hỗ trợ soạn thảo và xử lý thông tin. - Có thể hỗ trợ nhiều
nhà cung cấp LLM. - Có thể chọn local model hoặc API bên ngoài. - Cần cơ
chế bảo vệ dữ liệu và kiểm soát nội dung gửi tới AI.

### 5.3. Zalo Power Tools

**Ưu tiên 3 -- mở rộng hệ sinh thái**

Bao gồm: - Quick Launcher. - Snippet Manager. - Clipboard Manager. -
Workflow Automation. - Chat Exporter. - Theme và UI customization.

Giá trị: - Tăng tốc thao tác. - Tạo trải nghiệm cá nhân hóa. - Có thể
phát triển thành hệ thống module/plugin độc lập.

------------------------------------------------------------------------

## 6. Ý tưởng nổi bật: Local-first Personal CRM

Đây là tính năng có tiềm năng trở thành điểm khác biệt chính của sản
phẩm.

Mỗi người hoặc nhóm chat trên Zalo có một hồ sơ riêng do extension quản
lý.

### Ví dụ hồ sơ liên hệ

``` text
Nguyễn Văn A
Khách hàng · VIP
Trạng thái: Đang hợp tác

Thông tin cá nhân
- Công ty: ABC Technology
- Quan tâm: Phần mềm CRM
- Ngân sách: 100 triệu

Ghi chú
- Đã trao đổi về báo giá.
- Muốn triển khai trong tháng 12.
- Cần gửi proposal.

Công việc
- Gửi proposal — Pending
- Follow-up khách hàng — Tomorrow
```

Toàn bộ thông tin trong hồ sơ do người dùng nhập, xác nhận hoặc chủ động
lưu. Dữ liệu nằm trong local database của extension, không ghi vào Zalo.

### Những chức năng nên có trong Personal CRM

-   Hồ sơ riêng cho từng liên hệ/nhóm.
-   Nhãn và phân loại.
-   Ghi chú và lịch sử tương tác.
-   Task và deadline.
-   Follow-up reminder.
-   Liên kết bookmark/tin nhắn đã lưu.
-   Tóm tắt bằng AI từ nội dung được chọn.
-   Tìm kiếm theo tên, tag, công ty và ghi chú.
-   Export/import hồ sơ.

------------------------------------------------------------------------

## 7. Lộ trình phát triển đề xuất

### Phase 1 -- Extension Foundation

-   Khởi tạo Chrome Extension Manifest V3.
-   Thiết lập React + TypeScript + Vite.
-   Xây dựng content script và background service worker.
-   Tạo cơ chế inject UI bằng Shadow DOM.
-   Thiết lập IndexedDB với Dexie.js.
-   Xây dựng settings và backup/restore cơ bản.
-   Kiểm tra khả năng tương thích khi Zalo Web thay đổi DOM.

### Phase 2 -- Local Productivity

-   Chat Notes.
-   Message Bookmark Manager.
-   Chat Task Manager.
-   Mini CRM.
-   Smart Follow-up.
-   Dashboard và tìm kiếm local.

### Phase 3 -- AI Copilot

-   AI Reply Assistant.
-   Conversation Summarizer.
-   Message Translator.
-   AI Chat Memory.
-   Tích hợp local model hoặc API LLM tùy chọn.
-   Kiểm soát quyền chia sẻ nội dung với AI.

### Phase 4 -- Power Tools & Automation

-   Quick Launcher.
-   Snippet Manager.
-   Chat Exporter.
-   Workflow Automation.
-   Smart Notification.
-   Theme và UI customization.

### Phase 5 -- Mở rộng

-   Hệ thống module/plugin.
-   Import/export nâng cao.
-   Đồng bộ nhiều thiết bị tùy chọn.
-   Mã hóa dữ liệu backup.
-   Dashboard phân tích dữ liệu cá nhân.

------------------------------------------------------------------------

## 8. Định hướng sản phẩm

Định vị đề xuất:

**Zacord -- Personal Productivity Layer for Zalo**

Một lớp công cụ cá nhân hóa nằm trên Zalo Web, giúp người dùng quản lý
liên hệ, công việc, tri thức và AI ngay trong môi trường chat quen
thuộc.

### Nguyên tắc sản phẩm

-   Local-first: dữ liệu cá nhân được lưu trên máy người dùng.
-   Modular: mỗi tính năng có thể bật/tắt độc lập.
-   Privacy-first: người dùng kiểm soát dữ liệu.
-   No Zalo database dependency: không cần truy cập database Zalo.
-   AI optional: có thể dùng hoặc không dùng AI.
-   User-controlled actions: người dùng xác nhận trước khi gửi hoặc thực
    hiện hành động quan trọng.

### Đề xuất ưu tiên

Bắt đầu bằng **Zalo CRM & Productivity**, lấy Local-first Personal CRM
làm tính năng trung tâm. Sau khi nền tảng lưu trữ và quản lý dữ liệu ổn
định, phát triển AI Copilot và Power Tools thành các module mở rộng.

------------------------------------------------------------------------

## 9. Tài liệu tham khảo

-   Chrome Extensions -- Storage API:
    https://developer.chrome.com/docs/extensions/reference/api/storage
-   Chrome Extensions -- Manifest V3:
    https://developer.chrome.com/docs/extensions/develop/migrate/what-is-mv3
-   IndexedDB API:
    https://developer.mozilla.org/en-US/docs/Web/API/IndexedDB_API
-   MutationObserver:
    https://developer.mozilla.org/en-US/docs/Web/API/MutationObserver
-   Shadow DOM:
    https://developer.mozilla.org/en-US/docs/Web/API/Web_components/Using_shadow_DOM
-   Dexie.js: https://dexie.org/
-   Transformers.js: https://huggingface.co/docs/transformers.js/
