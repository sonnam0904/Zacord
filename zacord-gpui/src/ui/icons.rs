// SPDX-License-Identifier: GPL-3.0-or-later
//
// Bộ icon đơn sắc theo PHONG CÁCH Discord (khối đặc, khung logic 24×24) — tự vẽ lại, không sao chép
// file icon gốc của Discord (tài sản có bản quyền). Thay cho các glyph QPainter của bản Qt. Nhúng dưới dạng SVG qua `AssetSource`; tô màu bằng `text_color`.
//
//   icon("pin", 20.0, theme::TEXT_MUTED)

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString, Svg, prelude::*, px, rgb, svg};

/// (tên, phần thân SVG). Mặc định tô đặc; icon dạng nét tự bọc trong <g fill="none" stroke=…>.
const ICONS: &[(&str, &str)] = &[
    ("wallet", r#"<path fill-rule="evenodd" d="M4 4h13a2 2 0 0 1 2 2v1h1a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2zm0 2v1h13V6zm11 6.5a1.5 1.5 0 1 0 0 3h5v-3z"/>"#),
    ("calendar", r#"<path fill-rule="evenodd" d="M7 2h2v2h6V2h2v2h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2zM5 9v11h14V9zm2 2h3v3H7zm5 0h3v3h-3zm-5 5h3v3H7zm5 0h3v3h-3z"/>"#),
    ("split", r#"<path fill-rule="evenodd" d="M4 3h16a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2zm0 2v14h7V5zm9 0v14h7V5z"/>"#),
    ("bookmark", r#"<path d="M6 2h12a1 1 0 0 1 1 1v19l-7-4.5L5 22V3a1 1 0 0 1 1-1z"/>"#),
    ("calendar-send", r#"<path fill-rule="evenodd" d="M7 2h2v2h6V2h2v2h2a2 2 0 0 1 2 2v6.5a6.5 6.5 0 0 0-9.5 9.5H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2zM5 9v10h5.1A6.5 6.5 0 0 1 19 10.1V9z"/><path fill-rule="evenodd" d="M17 12a5 5 0 1 1 0 10 5 5 0 0 1 0-10zm-.8 2v3.4l2.6 1.6.8-1.3-1.8-1.1V14z"/>"#),
    ("check-all", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M2 12.5l4.5 4.5L15 8.5"/><path d="M11.5 16l1 1L21 8.5"/></g>"#),
    ("person-wave", r#"<path d="M9 3a4 4 0 1 1 0 8 4 4 0 0 1 0-8zM2 20c0-3.9 3.1-7 7-7s7 3.1 7 7v1H2z"/><path d="M17.5 4.5l1.4-1.4 2.6 2.6-1.4 1.4zM19 9h3v2h-3zM16 1h2v3h-2z"/>"#),
    ("smiley", r#"<path fill-rule="evenodd" d="M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20zM8.5 8.5a1.5 1.5 0 1 1 0 3 1.5 1.5 0 0 1 0-3zm7 0a1.5 1.5 0 1 1 0 3 1.5 1.5 0 0 1 0-3zM7 14h10a5 5 0 0 1-10 0z"/>"#),
    ("reply", r#"<path d="M10 8.5V4.5L2.5 11.5 10 18.5v-4.2c5 0 8.5 1.6 11 5.2-1-5-4-10-11-11z"/>"#),
    ("forward", r#"<path d="M14 8.5V4.5l7.5 7-7.5 7v-4.2c-5 0-8.5 1.6-11 5.2 1-5 4-10 11-11z"/>"#),
    ("copy", r#"<path d="M8 2h9a2 2 0 0 1 2 2v11h-2V4H8z"/><path d="M5 6h9a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2z"/>"#),
    ("pin", r#"<g transform="rotate(45 12 12)"><path d="M8.5 2.5h7v2h-1v5.5l2.5 2.8v2.2H13v5.5l-1 1.5-1-1.5V15H7v-2.2l2.5-2.8V4.5h-1z"/></g>"#),
    ("clock", r#"<path fill-rule="evenodd" d="M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20zm-1 5h2v4.6l3.2 3.2-1.4 1.4L11 12.4z"/>"#),
    ("bubble", r#"<path d="M4 3h16a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2h-8l-5 4v-4H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z"/>"#),
    ("link", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><g transform="rotate(-45 12 12)"><rect x="2.5" y="8.6" width="10.5" height="6.8" rx="3.4"/><rect x="11" y="8.6" width="10.5" height="6.8" rx="3.4"/></g></g>"#),
    ("info", r#"<path fill-rule="evenodd" d="M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20zm-1.2 4.8h2.4v2.4h-2.4zm0 4.2h2.4v6.2h-2.4z"/>"#),
    ("person", r#"<circle cx="12" cy="7.5" r="4.5"/><path d="M3 21c0-4 4-7 9-7s9 3 9 7z"/>"#),
    ("trash", r#"<path d="M9 2h6l1 2h4v2H4V4h4z"/><path d="M5.5 8h13l-1 12a2 2 0 0 1-2 2h-7a2 2 0 0 1-2-2z"/>"#),
    ("phone", r#"<path d="M8.6 3.4 Q5.6 3.6 4.4 6.4 Q3.2 12.4 9 18.2 Q14.8 24 20.6 22.2 Q22.6 21 22.6 18.2 L17.4 15.4 Q16.2 14.9 15.3 16 L14 17.5 Q11.4 16 9.4 14 Q7.4 12 6 9.4 L7.5 8.2 Q8.6 7.3 8.1 6.1 Z" transform="translate(-0.8 -1.2)"/>"#),
    ("video", r#"<path d="M4 5h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2z"/><path d="M17.5 10.2l3.7-2.5a.6.6 0 0 1 .8.5v7.6a.6.6 0 0 1-.8.5l-3.7-2.5z"/>"#),
    ("search", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><circle cx="10.5" cy="10.5" r="6"/><path d="M15 15 L20 20"/></g>"#),
    ("addmember", r#"<circle cx="9" cy="7.5" r="4"/><path d="M1.5 20c0-3.3 3.3-6 7.5-6 1.7 0 3.2.4 4.4 1.2V20z"/><path d="M18 9h2.2v3H23v2.2h-2.8v3H18v-3h-2.8V12H18z"/>"#),
    ("members", r#"<circle cx="9" cy="8" r="3.7"/><path d="M2.5 19.5c0-3 2.9-5.5 6.5-5.5s6.5 2.5 6.5 5.5z"/><circle cx="16.8" cy="8.6" r="3"/><path d="M17.4 19.5c0-2-.8-3.8-2.2-5.1.5-.1 1-.2 1.6-.2 3 0 5.4 2.3 5.4 5.3z"/>"#),
    // Hai người + dấu cộng: thêm người đang chat vào một nhóm (khác "addmember" = kết bạn / thêm thành viên).
    ("addgroup", r#"<g transform="translate(-1 3.4) scale(0.85)"><circle cx="9" cy="8" r="3.7"/><path d="M2.5 19.5c0-3 2.9-5.5 6.5-5.5s6.5 2.5 6.5 5.5z"/><circle cx="16.8" cy="8.6" r="3"/><path d="M17.4 19.5c0-2-.8-3.8-2.2-5.1.5-.1 1-.2 1.6-.2 3 0 5.4 2.3 5.4 5.3z"/></g><path d="M18 1h2.2v3H23v2.2h-2.8v3H18v-3h-2.8V4H18z"/>"#),
    ("inbox", r#"<path fill-rule="evenodd" d="M5.4 4h13.2l3.4 9.2V18a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2v-4.8zm1.4 2.2L4.4 13H9a3 3 0 0 0 6 0h4.6l-2.4-6.8z"/>"#),
    ("close", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M6 6 L18 18"/><path d="M18 6 L6 18"/></g>"#),
    ("block", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round"><circle cx="12" cy="12" r="8.5"/><path d="M6 6 L18 18"/></g>"#),
    ("check", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.5 L10 17.5 L19 7"/></g>"#),
    ("select", r#"<g fill="none" stroke="white" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="3.5" width="17" height="17" rx="3.5"/><path d="M8 12.2 L11 15.2 L16.2 9.2"/></g>"#),
    ("plus", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 5 L12 19"/><path d="M5 12 L19 12"/></g>"#),
    // Đám mây có dấu ✓ khoét rỗng (evenodd) — "đã lưu về máy", kiểu Google Photos.
    ("cloud-done", r#"<path fill-rule="evenodd" d="M6.5 19.5a4.5 4.5 0 0 1-.9-8.9 6.5 6.5 0 0 1 12.6-1.6A5.3 5.3 0 0 1 17.7 19.5zM10.4 17.1l-3.2-3.2 1.4-1.4 1.8 1.8 4.8-4.8 1.4 1.4z"/>"#),
    // Icon thư mục hội thoại (ui::chat_folders).
    ("folder", r#"<path d="M3 6a2 2 0 0 1 2-2h4.6l2 2.4H19a2 2 0 0 1 2 2V18a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>"#),
    // "#" — nhóm (cùng ký hiệu với tiêu đề khung chat nhóm).
    ("hash", r#"<g fill="none" stroke="white" stroke-width="2.4" stroke-linecap="round"><path d="M10 3.5 L7.5 20.5"/><path d="M16.5 3.5 L14 20.5"/><path d="M4.5 8.8 L20.5 8.8"/><path d="M3.5 15.2 L19.5 15.2"/></g>"#),
    ("briefcase", r#"<path d="M9 3h6a2 2 0 0 1 2 2v1h3a2 2 0 0 1 2 2v4H2V8a2 2 0 0 1 2-2h3V5a2 2 0 0 1 2-2zm0 2v1h6V5z"/><path d="M2 13.5h8V15h4v-1.5h8V19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2z"/>"#),
    ("heart", r#"<path d="M12 21l-1.4-1.3C5.4 15 2 11.9 2 8.1 2 5 4.4 2.6 7.5 2.6c1.7 0 3.4.8 4.5 2.1 1.1-1.3 2.8-2.1 4.5-2.1C19.6 2.6 22 5 22 8.1c0 3.8-3.4 6.9-8.6 11.6z"/>"#),
    ("home", r#"<path d="M12 3l9.5 8.5H18.5V21H14v-6h-4v6H5.5v-9.5H2.5z"/>"#),
    ("book", r#"<path d="M3 4.5C3 3.7 3.7 3 4.5 3c2.7 0 5 .7 6.5 2v15.5c-1.5-1.3-3.8-2-6.5-2-.8 0-1.5-.7-1.5-1.5z"/><path d="M21 4.5c0-.8-.7-1.5-1.5-1.5-2.7 0-5 .7-6.5 2v15.5c1.5-1.3 3.8-2 6.5-2 .8 0 1.5-.7 1.5-1.5z"/>"#),
    ("school", r#"<path d="M12 3L1 9l11 6 9-4.9V17h2V9z"/><path d="M5 13.2v4L12 21l7-3.8v-4L12 17z"/>"#),
    ("gamepad", r#"<path fill-rule="evenodd" d="M7 6h10a5 5 0 0 1 4.9 6l-1 5a2.5 2.5 0 0 1-4.3 1.2L14.5 16h-5l-2.1 2.2A2.5 2.5 0 0 1 3.1 17l-1-5A5 5 0 0 1 7 6zM7 9v1.5H5.5v2H7V14h2v-1.5h1.5v-2H9V9zm9 0a1.2 1.2 0 1 0 0 2.4A1.2 1.2 0 0 0 16 9zm2 2.6a1.2 1.2 0 1 0 0 2.4 1.2 1.2 0 0 0 0-2.4z"/>"#),
    ("bell", r#"<path d="M12 2a1.5 1.5 0 0 1 1.5 1.5v.7a6.5 6.5 0 0 1 5 6.3V15l2 2.5v1h-17v-1l2-2.5v-4.5a6.5 6.5 0 0 1 5-6.3v-.7A1.5 1.5 0 0 1 12 2z"/><path d="M9.5 19.5h5a2.5 2.5 0 0 1-5 0z"/>"#),
    ("megaphone", r#"<path d="M3 9h4l9-5v16l-9-5H3z"/><path d="M18 9a3 3 0 0 1 0 6z"/><path d="M5.5 16h3.2l1.6 5H7.4z"/>"#),
    ("clipboard", r#"<path d="M9 2h6a1 1 0 0 1 1 1v1h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2V3a1 1 0 0 1 1-1zm1 2v2h4V4zM8 10v2h8v-2zm0 4v2h6v-2z"/>"#),
    ("download", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 4 L12 14.5"/><path d="M7.5 10.5 L12 15 L16.5 10.5"/><path d="M5 19.5 L19 19.5"/></g>"#),
    ("upload", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 15.5 L12 5"/><path d="M7.5 9 L12 4.5 L16.5 9"/><path d="M5 19.5 L19 19.5"/></g>"#),
    ("refresh", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M19 12 A7 7 0 1 1 16.9 7"/><path d="M19.5 4 L19.5 8.5 L15 8.5"/></g>"#),
    ("chevron-left", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M14.5 6 L8.5 12 L14.5 18"/></g>"#),
    ("chevron-right", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M9.5 6 L15.5 12 L9.5 18"/></g>"#),
    ("arrow-up", r#"<g fill="none" stroke="white" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><path d="M12 19 L12 5"/><path d="M5.5 11.5 L12 5 L18.5 11.5"/></g>"#),
    ("arrow-down", r#"<g fill="none" stroke="white" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><path d="M12 5 L12 19"/><path d="M5.5 12.5 L12 19 L18.5 12.5"/></g>"#),
    ("chevron-down", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M6 9.5 L12 15.5 L18 9.5"/></g>"#),
    ("external", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M13 5 L19 5 L19 11"/><path d="M19 5 L11 13"/><path d="M17 14 L17 19 L5 19 L5 7 L10 7"/></g>"#),
    ("more", r#"<circle cx="5" cy="12" r="2"/><circle cx="12" cy="12" r="2"/><circle cx="19" cy="12" r="2"/>"#),
    ("gear", r#"<path fill-rule="evenodd" d="M12 5a7 7 0 1 0 0 14 7 7 0 0 0 0-14zm0 4a3 3 0 1 1 0 6 3 3 0 0 1 0-6z"/><rect x="10.3" y="1.6" width="3.4" height="4.6" rx="1" transform="rotate(0 12 12)"/><rect x="10.3" y="1.6" width="3.4" height="4.6" rx="1" transform="rotate(45 12 12)"/><rect x="10.3" y="1.6" width="3.4" height="4.6" rx="1" transform="rotate(90 12 12)"/><rect x="10.3" y="1.6" width="3.4" height="4.6" rx="1" transform="rotate(135 12 12)"/><rect x="10.3" y="1.6" width="3.4" height="4.6" rx="1" transform="rotate(180 12 12)"/><rect x="10.3" y="1.6" width="3.4" height="4.6" rx="1" transform="rotate(225 12 12)"/><rect x="10.3" y="1.6" width="3.4" height="4.6" rx="1" transform="rotate(270 12 12)"/><rect x="10.3" y="1.6" width="3.4" height="4.6" rx="1" transform="rotate(315 12 12)"/>"#),
    ("file", r#"<path fill-rule="evenodd" d="M6 2h8l6 6v12a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2zm7 1.8V9h5.2z"/>"#),
    ("image", r#"<path fill-rule="evenodd" d="M4 4h16a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2zm4 3.5a2 2 0 1 0 0 4 2 2 0 0 0 0-4zM4.5 18h15l-5-7-3.6 4.8-2.4-2.6z"/>"#),
    ("image-off", r#"<g fill="none" stroke="white" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15.5V6a2 2 0 0 0-2-2H8.5"/><path d="M3.6 4.6A2 2 0 0 0 3 6v12a2 2 0 0 0 2 2h14a2 2 0 0 0 1.4-.6"/><path d="M3 16l5-5 3 3"/><path d="M15.5 10.5l.5-.5 5 5"/><path d="M3 3l18 18"/></g>"#),
    ("win-min", r#"<path fill="none" stroke="white" stroke-width="1.6" d="M6 12.5h12"/>"#),
    ("win-max", r#"<rect x="6.5" y="6.5" width="11" height="11" rx="1" fill="none" stroke="white" stroke-width="1.6"/>"#),
    ("win-restore", r#"<g fill="none" stroke="white" stroke-width="1.6"><rect x="5.5" y="8.5" width="10" height="10" rx="1"/><path d="M8.5 8.5V6.5a1 1 0 0 1 1-1h8a1 1 0 0 1 1 1v8a1 1 0 0 1-1 1h-2"/></g>"#),
    ("play", r#"<path d="M8 5 L19 12 L8 19 Z"/>"#),
    ("pause", r#"<rect x="6" y="5" width="4.5" height="14" rx="1"/><rect x="13.5" y="5" width="4.5" height="14" rx="1"/>"#),
    ("next", r#"<path d="M5 5 L15.5 12 L5 19 Z"/><rect x="16.5" y="5" width="3" height="14" rx="1"/>"#),
    ("prev", r#"<path d="M19 5 L8.5 12 L19 19 Z"/><rect x="4.5" y="5" width="3" height="14" rx="1"/>"#),
    ("volume", r#"<path d="M3 9h4l5-4.5v15L7 15H3z"/><g fill="none" stroke="white" stroke-width="2" stroke-linecap="round"><path d="M15.5 9a4.2 4.2 0 0 1 0 6"/><path d="M18 6.2a8 8 0 0 1 0 11.6"/></g>"#),
    ("volume-mute", r#"<path d="M3 9h4l5-4.5v15L7 15H3z"/><g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round"><path d="M16 9.5 L21 14.5"/><path d="M21 9.5 L16 14.5"/></g>"#),
    ("music", r#"<path d="M9 4.5 20 2.5v13.2a3.3 3.3 0 1 1-2-3V7.2L11 8.5v9.2a3.3 3.3 0 1 1-2-3z"/>"#),
    ("spinner", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3.5 A8.5 8.5 0 1 1 3.5 12"/></g>"#),
    ("zoom-in", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><circle cx="10.5" cy="10.5" r="6"/><path d="M15 15 L20 20"/><path d="M10.5 8 L10.5 13"/><path d="M8 10.5 L13 10.5"/></g>"#),
    ("zoom-out", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><circle cx="10.5" cy="10.5" r="6"/><path d="M15 15 L20 20"/><path d="M8 10.5 L13 10.5"/></g>"#),
    ("gift", r#"<path d="M3 8h18v4H3z"/><path d="M4.5 13.2H11V21H6.5a2 2 0 0 1-2-2zM13 13.2h6.5V19a2 2 0 0 1-2 2H13z"/><path fill-rule="evenodd" d="M8.5 2.3c1.6 0 2.8 1 3.5 2.6.7-1.6 1.9-2.6 3.5-2.6a2.7 2.7 0 0 1 0 5.4h-7a2.7 2.7 0 0 1 0-5.4zm0 2a.75.75 0 0 0 0 1.5h1.9c-.4-.9-1-1.5-1.9-1.5zm7 0c-.9 0-1.5.6-1.9 1.5h1.9a.75.75 0 0 0 0-1.5z"/>"#),
    ("mic", r#"<rect x="9" y="2" width="6" height="12" rx="3"/><path d="M5 11h2a5 5 0 0 0 10 0h2a7 7 0 0 1-6 6.9V20.5h3v2H8v-2h3v-2.6A7 7 0 0 1 5 11z"/>"#),
    ("headset", r#"<path d="M12 3a9 9 0 0 0-9 9v6a2.5 2.5 0 0 0 2.5 2.5H7a1 1 0 0 0 1-1v-6a1 1 0 0 0-1-1H5V12a7 7 0 0 1 14 0v.5h-2a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h1.5A2.5 2.5 0 0 0 21 18v-6a9 9 0 0 0-9-9z"/>"#),
    ("sticker", r#"<path fill-rule="evenodd" d="M5 3h14a2 2 0 0 1 2 2v9l-7 7H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2zm3.5 5a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3zm7 0a1.5 1.5 0 1 0 0 3 1.5 1.5 0 0 0 0-3zM7.5 13.5a4.6 4.6 0 0 0 9 0z"/>"#),
    ("lock", r#"<path fill-rule="evenodd" d="M12 2a5 5 0 0 0-5 5v3H6a2 2 0 0 0-2 2v8a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-8a2 2 0 0 0-2-2h-1V7a5 5 0 0 0-5-5zm-3 8V7a3 3 0 1 1 6 0v3zm3 4a1.8 1.8 0 0 1 1 3.3V19h-2v-1.7a1.8 1.8 0 0 1 1-3.3z"/>"#),
    ("logout", r#"<path d="M4 3h9a1 1 0 0 1 1 1v4h-2V5H5v14h7v-3h2v4a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1z"/><path d="M16.5 7.5 21 12l-4.5 4.5-1.4-1.4 2.1-2.1H9v-2h8.2l-2.1-2.1z"/>"#),
    ("star", r#"<path d="M12 2.5l2.9 6 6.6.8-4.9 4.5 1.3 6.5L12 17.1l-5.9 3.2 1.3-6.5-4.9-4.5 6.6-.8z"/>"#),
    ("at", r#"<g fill="none" stroke="white" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3.6"/><path d="M15.6 8.4v5a2.4 2.4 0 0 0 4.8 0V12a8.4 8.4 0 1 0-3.4 6.8"/></g>"#),
];

/// Nguồn asset nhúng: `icons/<tên>.svg`.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let name = path.strip_prefix("icons/").and_then(|p| p.strip_suffix(".svg"));
        let Some(body) = name.and_then(|n| ICONS.iter().find(|(k, _)| *k == n)).map(|(_, b)| *b) else {
            return Ok(None);
        };
        let doc = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24" fill="white" stroke="none">{body}</svg>"#
        );
        Ok(Some(Cow::Owned(doc.into_bytes())))
    }

    fn list(&self, _path: &str) -> Result<Vec<SharedString>> {
        Ok(ICONS.iter().map(|(k, _)| SharedString::from(format!("icons/{k}.svg"))).collect())
    }
}

/// Icon `name` cỡ `size` px, màu `color` (0xRRGGBB). Tên không tồn tại → ô trống cùng cỡ.
pub fn icon(name: &str, size: f32, color: u32) -> Svg {
    svg().path(format!("icons/{name}.svg")).size(px(size)).flex_none().text_color(rgb(color))
}
