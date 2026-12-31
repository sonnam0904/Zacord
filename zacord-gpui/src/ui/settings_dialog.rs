// SPDX-License-Identifier: GPL-3.0-or-later
//
// SettingsDialog — popup Cài đặt kiểu Discord: menu trái + nội dung phải. Mục "Dữ liệu" chứa tính
// năng đồng bộ tin nhắn cũ từ điện thoại (SSE qua zca-server /sync-messages).

use crate::ui::backup_password::{BackupPassword, BackupPasswordDialog, Mode};
use futures::StreamExt;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, ScrollHandle, SharedString, Window, div,
    prelude::*, px, rgb,
};

use crate::bridge::{AccountKind, CancelFlag, SyncEvent, ZcaClient, telegram_backup};
use crate::theme;
use crate::ui::text_input::TextInput;
use crate::ui::{self, AppEvent, icons};
use serde_json::Value;

/// Mục menu trái: (nhãn, là tiêu đề nhóm — không chọn được).
const MENU: [(&str, bool); 7] = [
    ("CÀI ĐẶT ỨNG DỤNG", true),
    ("Dữ liệu", false),
    ("Lưu trữ ảnh / video", false),
    ("Tra cứu tài khoản", false),
    ("Tiện ích", false),
    ("NHÀ PHÁT TRIỂN", true),
    ("Debug", false),
];
const PAGE_DATA: usize = 1; // index khớp vị trí trong MENU (tiêu đề nhóm không chọn được)
const PAGE_LIB: usize = 2;
const PAGE_BANK: usize = 3;
const PAGE_UTIL: usize = 4;
const PAGE_DEBUG: usize = 6;

pub struct SettingsDialog {
    /// zca-server (dữ liệu, thư viện ảnh, sao lưu đều nằm ở đây, dù mở Cài đặt từ kênh nào).
    client: ZcaClient,
    telegram: ZcaClient,
    /// Đang tìm bản sao lưu mới nhất trên Telegram.
    finding_backup: bool,
    focus_handle: FocusHandle,
    page: usize,
    // ---- trang Dữ liệu ----
    log: Vec<SharedString>,
    log_scroll: ScrollHandle,
    status: SharedString,
    status_color: u32,
    /// Some = đang đồng bộ (cờ huỷ luồng SSE).
    sync_cancel: Option<CancelFlag>,
    /// Thế hệ của lượt đồng bộ: sự kiện của lượt cũ (đã huỷ) bị bỏ qua.
    sync_gen: u64,
    // ---- trang Debug ----
    dump_busy: bool,
    dump_status: SharedString,
    dump_color: u32,
    /// File dump vừa xuất (để "Mở thư mục").
    dump_path: Option<std::path::PathBuf>,
    // ---- trang Tra cứu tài khoản ----
    vietqr_id: Entity<TextInput>,
    vietqr_key: Entity<TextInput>,
    bank_busy: bool,
    bank_status: SharedString,
    bank_color: u32,
    // ---- trang Lưu trữ ảnh / video ----
    /// GET /media-library (None = chưa tải / server lỗi).
    lib: Option<Value>,
    lib_error: Option<SharedString>,
    lib_polling: bool,
    // ---- trang Tiện ích ----
    /// Đang chờ người dùng nhấn tổ hợp phím mới cho clipboard.
    hotkey_recording: bool,
    hotkey_status: SharedString,
    hotkey_color: u32,
}

impl EventEmitter<AppEvent> for SettingsDialog {}

impl Focusable for SettingsDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Drop for SettingsDialog {
    fn drop(&mut self) {
        // Dừng SSE đang stream khi đóng dialog.
        if let Some(cancel) = self.sync_cancel.take() {
            cancel.cancel();
        }
        // Đóng dialog lúc đang ghi phím tắt → bật lại phím tắt toàn hệ thống (đã tạm ngưng).
        if self.hotkey_recording
            && let Some(hk) = crate::clip_hotkey::get()
        {
            hk.set_enabled(crate::clip_history::global_hotkey_enabled());
        }
    }
}

impl SettingsDialog {
    pub fn new(client: ZcaClient, telegram: ZcaClient, cx: &mut Context<Self>) -> Self {
        use crate::bridge::bankcard::{KEY_API_KEY, KEY_CLIENT_ID};
        let vietqr_id = cx.new(|cx| {
            TextInput::new("Client ID", cx).with_text(crate::settings::get_str(KEY_CLIENT_ID))
        });
        if let Some(hub) = crate::clip_history::hub(cx) {
            cx.observe(&hub, |_, _, cx| cx.notify()).detach();
        }
        let vietqr_key = cx.new(|cx| TextInput::new("API Key", cx).with_text(crate::settings::get_str(KEY_API_KEY)));
        Self {
            vietqr_id,
            vietqr_key,
            bank_busy: false,
            lib: None,
            lib_error: None,
            lib_polling: false,
            hotkey_recording: false,
            hotkey_status: SharedString::default(),
            hotkey_color: theme::TEXT_MUTED,
            bank_status: SharedString::default(),
            bank_color: theme::TEXT_MUTED,
            client,
            telegram,
            finding_backup: false,
            focus_handle: cx.focus_handle(),
            page: PAGE_DATA,
            log: Vec::new(),
            log_scroll: ScrollHandle::new(),
            dump_busy: false,
            dump_status: SharedString::default(),
            dump_color: theme::TEXT_MUTED,
            dump_path: None,
            status: SharedString::default(),
            status_color: theme::TEXT_DIM,
            sync_cancel: None,
            sync_gen: 0,
        }
    }

    /// Mở thẳng trang "Lưu trữ ảnh / video".
    pub fn with_library_page(mut self) -> Self {
        self.page = PAGE_LIB;
        self
    }

    // ----- Trang "Lưu trữ ảnh / video" -----

    /// Nạp trạng thái thư viện; khi trang đang mở thì tự cập nhật mỗi 2 giây (tiến độ tải / chuyển / nén).
    fn poll_library(&mut self, cx: &mut Context<Self>) {
        if self.lib_polling {
            return;
        }
        self.lib_polling = true;
        let client = self.client.clone();
        ui::api(cx, move || client.media_library(), |this, result, cx| {
            this.lib_polling = false;
            match result {
                Ok(v) => {
                    // Vừa khôi phục xong (job import chuyển running → xong) → nạp lại danh sách hội thoại.
                    let was_import = this.lib.as_ref().is_some_and(|o| o["job"]["running"] == true && o["job"]["kind"] == "import");
                    if was_import && v["job"]["running"] == false {
                        cx.emit(AppEvent::RefreshConversations);
                    }
                    this.lib = Some(v);
                    this.lib_error = None;
                }
                Err(e) => this.lib_error = Some(format!("Không đọc được trạng thái thư viện: {}", e.message).into()),
            }
            cx.notify();
            if matches!(this.page, PAGE_LIB | PAGE_DATA) {
                ui::after(cx, std::time::Duration::from_secs(2), |this, cx| {
                    if matches!(this.page, PAGE_LIB | PAGE_DATA) {
                        this.poll_library(cx);
                    }
                });
            }
        });
    }

    fn update_library(&mut self, body: Value, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(cx, move || client.update_media_library(body), |this, result, cx| {
            match result {
                Ok(v) => {
                    this.lib = Some(v);
                    this.lib_error = None;
                }
                Err(e) => this.lib_error = Some(e.message.into()),
            }
            cx.notify();
        });
    }

    fn library_action(&mut self, action: &'static str, path: String, password: Option<String>, cx: &mut Context<Self>) {
        telegram_backup::clear();
        let client = self.client.clone();
        ui::api(cx, move || client.media_library_action(action, &path, password.as_deref()), |this, result, cx| {
            if let Err(e) = result {
                this.lib_error = Some(e.message.into());
            }
            this.poll_library(cx);
        });
    }

    fn change_library_dir(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Chọn thư mục lưu ảnh / video / file".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(dir) = paths.into_iter().next() else { return };
            let _ = this.update(cx, |this, cx| {
                this.update_library(serde_json::json!({ "dir": dir.to_string_lossy() }), cx);
                this.poll_library(cx);
            });
        })
        .detach();
    }

    fn export_library(&mut self, cx: &mut Context<Self>) {
        let name = format!("zacord-sao-luu-{}.7z", chrono::Local::now().format("%Y%m%d-%H%M"));
        let chosen = cx.prompt_for_new_path(&super::file_viewer::download_dir(), Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let path = if path.extension().is_none() { path.with_extension("7z") } else { path };
            let _ = this.update(cx, |this, cx| this.ask_backup_password(Mode::Export, path.to_string_lossy().into_owned(), cx));
        })
        .detach();
    }

    /// Hỏi mật khẩu bảo vệ lịch sử clipboard rồi mới xuất / nhập (bấm Huỷ = không làm gì).
    fn ask_backup_password(&mut self, mode: Mode, path: String, cx: &mut Context<Self>) {
        let dialog = cx.new(|cx| BackupPasswordDialog::new(mode, cx));
        cx.subscribe(&dialog, move |this, _, ev: &BackupPassword, cx| {
            let action = if mode == Mode::Export { "export" } else { "import" };
            this.library_action(action, path.clone(), ev.0.clone(), cx);
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Hỏi mật khẩu rồi nén + gửi lên Tin nhắn đã lưu của Telegram.
    fn backup_to_telegram(&mut self, cx: &mut Context<Self>) {
        let dialog = cx.new(|cx| {
            BackupPasswordDialog::new(Mode::Export, cx)
                .with_note("Bản sao lưu sẽ được gửi vào Tin nhắn đã lưu (Saved Messages) của tài khoản Telegram đang đăng nhập.")
        });
        cx.subscribe(&dialog, |this, _, ev: &BackupPassword, cx| {
            this.lib_error = None;
            telegram_backup::start_backup(this.client.clone(), this.telegram.clone(), ev.0.clone());
            cx.notify();
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Tìm bản mới nhất → cho biết là bản nào + hỏi mật khẩu → tải về và khôi phục.
    fn restore_from_telegram(&mut self, cx: &mut Context<Self>) {
        self.finding_backup = true;
        self.lib_error = None;
        telegram_backup::clear();
        cx.notify();
        let telegram = self.telegram.clone();
        ui::api(cx, move || telegram_backup::latest(&telegram), |this, result, cx| {
            this.finding_backup = false;
            cx.notify();
            let found = match result {
                Ok(Some(found)) => found,
                Ok(None) => {
                    this.lib_error = Some("Không thấy bản sao lưu Zacord nào trong Tin nhắn đã lưu của Telegram.".into());
                    return;
                }
                Err(e) => {
                    this.lib_error = Some(format!("Không tìm được bản sao lưu trên Telegram: {}", e.message).into());
                    return;
                }
            };
            let sent = chrono::DateTime::from_timestamp_millis(found.date_ms)
                .map(|t| t.with_timezone(&chrono::Local).format("%H:%M ngày %d/%m/%Y").to_string())
                .unwrap_or_default();
            let note = format!("Bản mới nhất trên Telegram: {} ({}), gửi lúc {sent}.", found.name, telegram_backup::mb(found.size));
            let dialog = cx.new(|cx| BackupPasswordDialog::new(Mode::Import, cx).with_note(note));
            cx.subscribe(&dialog, move |this, _, ev: &BackupPassword, cx| {
                telegram_backup::start_restore(this.client.clone(), this.telegram.clone(), found.clone(), ev.0.clone());
                cx.notify();
            })
            .detach();
            ui::open_modal(dialog, cx);
        });
    }

    /// Nút gắn với Telegram: chưa đăng nhập → mờ, rê vào có chú thích, bấm thì mở hộp đăng nhập Telegram.
    fn telegram_button(
        &self,
        id: &'static str,
        label: &'static str,
        ready: bool,
        action: fn(&mut Self, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        if !self.telegram.is_signed_in() {
            return ui::disabled_button(id, label)
                .cursor_pointer()
                .tooltip(ui::tip("Cần đăng nhập tài khoản Telegram"))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::Login(AccountKind::Telegram))));
        }
        if !ready {
            return ui::disabled_button(id, label);
        }
        ui::secondary_button(id, label).on_click(cx.listener(move |this, _, _, cx| action(this, cx)))
    }

    fn import_library(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Chọn file sao lưu Zacord (.7z)".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(file) = paths.into_iter().next() else { return };
            let _ = this.update(cx, |this, cx| this.ask_backup_password(Mode::Import, file.to_string_lossy().into_owned(), cx));
        })
        .detach();
    }

    fn render_library_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let card = || {
            div().flex().flex_col().gap(px(10.)).px(px(20.)).py(px(16.)).bg(rgb(theme::BG_SIDEBAR)).rounded(px(8.))
        };
        let title = |t: &'static str| {
            div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_BRIGHT)).child(t)
        };
        let muted = |t: String| div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(SharedString::from(t));
        let header = div()
            .flex_none()
            .text_size(px(20.))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(theme::TEXT_BRIGHT))
            .child("Lưu trữ ảnh / video");
        let mut page = div().id("settings-lib").flex().flex_col().size_full().overflow_y_scroll().gap(px(14.)).px(px(40.)).py(px(28.)).child(header);
        let Some(lib) = self.lib.clone() else {
            return page.child(muted(self.lib_error.as_ref().map(|e| e.to_string()).unwrap_or_else(|| "Đang tải…".into())));
        };
        let cfg = &lib["config"];
        let enabled = cfg["enabled"].as_bool().unwrap_or(true);
        let include_files = cfg["includeFiles"].as_bool().unwrap_or(true);
        let max_mb = cfg["maxFileMb"].as_u64().unwrap_or(200);
        let dir = cfg["dir"].as_str().unwrap_or("").to_string();
        let job = &lib["job"];
        let job_running = job["running"].as_bool().unwrap_or(false);
        let n = |k: &str| lib["kinds"][k]["count"].as_i64().unwrap_or(0);
        let mb = |b: i64| {
            if b >= 1 << 30 { format!("{:.2} GB", b as f64 / (1u64 << 30) as f64) } else { format!("{:.1} MB", b as f64 / 1_048_576.0) }
        };

        let toggle = |id: &'static str, on: bool, label: &'static str| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap(px(10.))
                .cursor_pointer()
                .child(
                    div()
                        .size(px(20.))
                        .flex_none()
                        .rounded(px(4.))
                        .border_2()
                        .border_color(rgb(if on { theme::BLURPLE } else { theme::TEXT_DIM }))
                        .when(on, |d| d.bg(rgb(theme::BLURPLE)))
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(on, |d| d.child(icons::icon("check", 14.0, theme::WHITE))),
                )
                .child(div().text_size(px(14.)).text_color(rgb(theme::TEXT)).child(label))
        };

        // --- tự động tải ---
        let presets: [(u64, &str); 4] = [(50, "50 MB"), (200, "200 MB"), (1024, "1 GB"), (0, "Không giới hạn")];
        let mut chips = div().flex().flex_wrap().items_center().gap(px(6.)).child(muted("Bỏ qua file lớn hơn:".into()));
        for (ix, (v, label)) in presets.iter().enumerate() {
            let selected = *v == max_mb;
            let v = *v;
            chips = chips.child(
                div()
                    .id(("lib-max", ix))
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(12.))
                    .text_size(px(12.))
                    .cursor_pointer()
                    .map(|d| if selected { d.bg(rgb(theme::BLURPLE)).text_color(rgb(theme::WHITE)) } else { d.bg(rgb(theme::BG_INPUT)).text_color(rgb(theme::TEXT)) })
                    .child(*label)
                    .on_click(cx.listener(move |this, _, _, cx| this.update_library(serde_json::json!({ "maxFileMb": v }), cx))),
            );
        }
        let auto = card()
            .child(title("Tự động tải về máy"))
            .child(muted(
                "Zalo chỉ giữ ảnh / video / file trên máy chủ một thời gian rồi xoá. Zacord tự tải mọi ảnh, video và \
                 file trong các hội thoại về thư mục trên máy để xem lại được mãi — kể cả khi link Zalo đã hết hạn."
                    .into(),
            ))
            .child(toggle("lib-enabled", enabled, "Tự động tải ảnh / video / file về máy").on_click(
                cx.listener(move |this, _, _, cx| this.update_library(serde_json::json!({ "enabled": !enabled }), cx)),
            ))
            .child(toggle("lib-files", include_files, "Tải cả file đính kèm (tài liệu, nén, âm thanh…)").on_click(
                cx.listener(move |this, _, _, cx| this.update_library(serde_json::json!({ "includeFiles": !include_files }), cx)),
            ))
            .child(chips);

        // --- thư mục + thống kê ---
        let reveal = dir.clone();
        let pending = lib["pending"].as_i64().unwrap_or(0);
        let failed = lib["failed"].as_i64().unwrap_or(0) + lib["skipped"].as_i64().unwrap_or(0);
        let folder = card()
            .child(title("Thư mục lưu trữ"))
            .child(
                div()
                    .p(px(8.))
                    .bg(rgb(theme::BG_RAIL))
                    .rounded(px(6.))
                    .text_size(px(13.))
                    .font_family(theme::FONT_MONO)
                    .text_color(rgb(theme::TEXT))
                    .child(SharedString::from(dir.clone())),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(if job_running {
                        ui::disabled_button("lib-dir", "Đổi thư mục…")
                    } else {
                        ui::primary_button("lib-dir", "Đổi thư mục…").on_click(cx.listener(|this, _, _, cx| this.change_library_dir(cx)))
                    })
                    .child(ui::secondary_button("lib-open", "Mở thư mục").on_click(move |_, _, cx| {
                        let _ = std::fs::create_dir_all(&reveal);
                        cx.open_with_system(std::path::Path::new(&reveal));
                    })),
            )
            .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(
                "Đổi thư mục → toàn bộ ảnh / video / file đã lưu được chuyển sang thư mục mới.",
            ))
            .child(muted(format!(
                "Đã lưu: {} ảnh · {} video · {} file — {}",
                n("photo"),
                n("video"),
                n("file"),
                mb(lib["bytes"].as_i64().unwrap_or(0))
            )))
            .when_some(lib["freeBytes"].as_i64(), |d, free| {
                d.child(muted(format!("Ổ đĩa còn trống: {}", mb(free))))
            })
            .child(muted(if lib["lowDisk"].as_bool().unwrap_or(false) {
                format!("Tạm dừng tải: ổ đĩa còn dưới 2 GB ({pending} mục chưa tải)")
            } else if !enabled {
                format!("Đang tắt tự động tải ({pending} mục chưa tải)")
            } else if pending > 0 {
                format!("Đang tải nền… còn {pending} mục")
            } else {
                "Đã tải hết".to_string()
            }))
            .when(failed > 0, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(muted(format!("{failed} mục không tải được (link Zalo đã hết hạn / quá lớn)")))
                        .child(ui::secondary_button("lib-retry", "Thử lại").on_click(
                            cx.listener(|this, _, _, cx| this.library_action("retry", String::new(), None, cx)),
                        )),
                )
            });

        // Đổi thư mục đang chạy / kết quả (sao lưu – khôi phục nằm ở tab "Dữ liệu").
        let folder = folder.when(job["kind"] == "move", |d| d.when_some(self.render_job_view(), |d, v| d.child(v)));
        page = page.child(auto).child(folder);
        if let Some(e) = &self.lib_error {
            page = page.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(e.clone()));
        }
        page
    }

    /// Tiến độ / kết quả tác vụ dài của server (đổi thư mục, sao lưu, khôi phục).
    fn render_job_view(&self) -> Option<gpui::Div> {
        let job = &self.lib.as_ref()?["job"];
        let job_running = job["running"].as_bool().unwrap_or(false);
        let job_msg = job["message"].as_str().unwrap_or("").to_string();
        let (done, total) = (job["done"].as_u64().unwrap_or(0), job["total"].as_u64().unwrap_or(0));
        let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
        let color = if job["error"].as_bool().unwrap_or(false) {
            theme::RED
        } else if job_running {
            theme::TEXT
        } else {
            theme::GREEN
        };
        let text = if job_running && total > 0 && job["kind"] == "move" { format!("{job_msg} {done}/{total}") } else { job_msg };
        Self::progress_view(text, color, job_running.then_some(frac))
    }

    /// Một dòng trạng thái + thanh tiến độ (`frac` = Some khi đang chạy). Chữ rỗng → None.
    fn progress_view(text: String, color: u32, frac: Option<f32>) -> Option<gpui::Div> {
        if text.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(div().text_size(px(13.)).text_color(rgb(color)).child(SharedString::from(text)))
                .when_some(frac, |d, frac| {
                    d.child(
                        div().h(px(6.)).w_full().rounded(px(3.)).bg(rgb(theme::BG_RAIL)).child(
                            div().h_full().rounded(px(3.)).bg(rgb(theme::BLURPLE)).w(gpui::relative(frac.clamp(0.02, 1.0))),
                        ),
                    )
                }),
        )
    }

    /// Card "Sao lưu / khôi phục toàn bộ (.7z)" ở tab Dữ liệu.
    fn render_backup_card(&self, cx: &mut Context<Self>) -> gpui::Div {
        let muted = |t: &'static str| div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(t);
        let card = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .px(px(20.))
            .py(px(18.))
            .bg(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Sao lưu / khôi phục toàn bộ (.7z)"),
            )
            .child(muted(
                "Xuất TOÀN BỘ dữ liệu thành một file .7z: tin nhắn, danh bạ, nhóm, cảm xúc, Ví QR cùng mọi ảnh / video / file đã lưu. Nhập file đó ở máy khác (hoặc máy này) để khôi phục.",
            ))
            .child(muted(
                "Khôi phục là GỘP: chỉ thêm tin nhắn còn thiếu, tin đã có giữ nguyên, không bao giờ bị trùng. Có thể dùng kết hợp với “Đồng bộ từ điện thoại” theo thứ tự bất kỳ để hai nguồn bù tin thiếu cho nhau.",
            ))
            .child(muted(
                "Đặt mật khẩu lúc sao lưu thì lịch sử clipboard được đưa vào, cùng Ví QR được mã hoá bằng mật khẩu đó \
                 (PBKDF2-HMAC-SHA-512 → AES-256-GCM); khôi phục ở máy mới cần nhập đúng mật khẩu.",
            ))
            .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(
                "Bản sao lưu không chứa phiên đăng nhập Zalo — ở máy mới cần đăng nhập (quét QR) như bình thường.",
            ));
        let Some(lib) = self.lib.as_ref() else {
            return card.child(muted("Đang tải…"));
        };
        let seven = lib["sevenZip"].as_bool().unwrap_or(false);
        let remote = telegram_backup::status();
        let job_running = lib["job"]["running"].as_bool().unwrap_or(false) || telegram_backup::running() || self.finding_backup;
        let ready = seven && !job_running;
        let card = card
            .when(!seven, |d| {
                d.child(div().text_size(px(12.)).text_color(rgb(theme::YELLOW)).child("Cần cài 7-Zip: sudo apt install 7zip"))
            })
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(if job_running || !seven {
                        ui::disabled_button("lib-export", "Sao lưu (.7z)…")
                    } else {
                        ui::primary_button("lib-export", "Sao lưu (.7z)…").on_click(cx.listener(|this, _, _, cx| this.export_library(cx)))
                    })
                    .child(if job_running || !seven {
                        ui::disabled_button("lib-import", "Khôi phục từ .7z…")
                    } else {
                        ui::secondary_button("lib-import", "Khôi phục từ .7z…").on_click(cx.listener(|this, _, _, cx| this.import_library(cx)))
                    }),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(self.telegram_button("lib-tg-export", "Sao lưu lên Telegram", ready, Self::backup_to_telegram, cx))
                    .child(self.telegram_button("lib-tg-import", "Khôi phục từ Telegram", ready, Self::restore_from_telegram, cx)),
            )
            .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(
                "Bản trên Telegram nằm trong Tin nhắn đã lưu của bạn, tối đa 2 GB. Mật khẩu chỉ bảo vệ clipboard và Ví QR: tin nhắn và ảnh trong file không được mã hoá.",
            ))
            .when(self.finding_backup, |d| d.child(muted("Đang tìm bản sao lưu mới nhất trên Telegram…")));
        // Đang / vừa làm với Telegram → hiện tiến độ của lượt đó thay cho bước nén / giải nén lẻ của máy chủ.
        if let Some(s) = remote {
            let color = if s.error { theme::RED } else if s.running { theme::TEXT } else { theme::GREEN };
            return card.when_some(Self::progress_view(s.message, color, s.running.then(|| s.progress.unwrap_or(0.0))), |d, v| d.child(v));
        }
        // Bước nén / giải nén của lượt Telegram trước: câu kết quả chỉ tới tệp tạm đã xoá → không hiện.
        let for_telegram = lib["job"]["message"].as_str().is_some_and(|m| m.contains(telegram_backup::WORK_DIR));
        let backup_job = matches!(lib["job"]["kind"].as_str(), Some("export" | "import")) && !for_telegram;
        card.when(backup_job, |d| d.when_some(self.render_job_view(), |d, v| d.child(v)))
            .when_some(self.lib_error.clone(), |d, e| d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(e)))
    }

    /// Mở thẳng trang "Tra cứu tài khoản".
    pub fn with_bank_page(mut self) -> Self {
        self.page = PAGE_BANK;
        self
    }

    /// Lưu key VietQR rồi thử một lượt tra cứu (STK giả) để kiểm tra key.
    fn save_bank_keys(&mut self, cx: &mut Context<Self>) {
        use crate::bridge::bankcard::{self, KEY_API_KEY, KEY_CLIENT_ID};
        let id = self.vietqr_id.read(cx).text().trim().to_string();
        let key = self.vietqr_key.read(cx).text().trim().to_string();
        crate::settings::set(KEY_CLIENT_ID, Value::String(id.clone()));
        crate::settings::set(KEY_API_KEY, Value::String(key.clone()));
        bankcard::clear_failed_lookups();
        cx.emit(AppEvent::BankLookupKeysChanged);
        if id.is_empty() || key.is_empty() {
            self.bank_status = "Đã xoá key — tên chủ tài khoản sẽ không được tra cứu.".into();
            self.bank_color = theme::TEXT_MUTED;
            cx.notify();
            return;
        }
        self.bank_busy = true;
        self.bank_status = "Đang kiểm tra key…".into();
        self.bank_color = theme::TEXT_MUTED;
        cx.notify();
        ui::api(cx, move || bankcard::check_keys(&id, &key), |this, result, cx| {
            this.bank_busy = false;
            match result {
                Ok(msg) => {
                    this.bank_status = format!("Đã lưu. {msg}").into();
                    this.bank_color = theme::GREEN;
                }
                Err(msg) => {
                    this.bank_status = format!("Đã lưu nhưng key chưa dùng được: {msg}").into();
                    this.bank_color = theme::RED;
                }
            }
            cx.notify();
        });
    }

    // ----- Trang "Tra cứu tài khoản" -----
    fn render_bank_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let button = if self.bank_busy {
            ui::disabled_button("settings-bank-save", "Đang kiểm tra…")
        } else {
            ui::primary_button("settings-bank-save", "Lưu & kiểm tra")
                .on_click(cx.listener(|this, _, _, cx| this.save_bank_keys(cx)))
        }
        .px(px(18.))
        .py(px(9.));
        let label = |t: &'static str| div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(theme::TEXT_MUTED)).child(t);
        let card = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .px(px(20.))
            .py(px(18.))
            .bg(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Tên chủ tài khoản ngân hàng"),
            )
            .child(div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(
                "Thẻ \"Tài khoản ngân hàng\" của Zalo chỉ có ngân hàng + số tài khoản. Zacord tra tên chủ tài khoản \
                 thật từ ngân hàng (NAPAS) qua dịch vụ VietQR.io — cần Client ID và API Key, đăng ký tại \
                 vietqr.io / casso.vn.",
            ))
            .child(div().text_size(px(12.)).text_color(rgb(theme::YELLOW)).child(
                "Khi tra cứu, BIN ngân hàng + số tài khoản được gửi tới api.vietqr.io. Tên đã tra được lưu lại \
                 trên máy để không tra lại.",
            ))
            .child(label("CLIENT ID"))
            .child(ui::input_box(&self.vietqr_id))
            .child(label("API KEY"))
            .child(ui::input_box(&self.vietqr_key))
            .child(div().flex().items_center().gap(px(8.)).pt(px(4.)).child(button))
            .when(!self.bank_status.is_empty(), |d| {
                d.child(div().text_size(px(13.)).text_color(rgb(self.bank_color)).child(self.bank_status.clone()))
            });
        div()
            .flex()
            .flex_col()
            .size_full()
            .gap(px(14.))
            .px(px(40.))
            .py(px(28.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Tra cứu tài khoản"),
            )
            .child(card)
    }

    fn busy(&self) -> bool {
        self.sync_cancel.is_some()
    }

    fn append_log(&mut self, line: impl Into<SharedString>) {
        self.log.push(line.into());
        self.log_scroll.scroll_to_bottom();
    }

    fn start_sync(&mut self, cx: &mut Context<Self>) {
        if self.busy() {
            return; // đang chạy
        }
        self.log.clear();
        self.append_log("→ Bắt đầu. Mở Zalo trên điện thoại để xác nhận…");
        self.status_color = theme::TEXT_DIM;
        self.status = "Đang chờ xác nhận trên điện thoại…".into();

        self.sync_gen += 1;
        let generation = self.sync_gen;
        let (mut events, cancel) = self.client.sync_messages(0);
        self.sync_cancel = Some(cancel);
        // Nếu dialog đã bị huỷ (đóng) mà SSE vẫn còn stream thì `this.update` lỗi → dừng vòng lặp.
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |this, cx| this.on_sync_event(generation, event, cx)).is_err() {
                    return;
                }
            }
            // Stream đóng mà chưa có done/error → coi như lỗi để không kẹt ở trạng thái "đang đồng bộ".
            this.update(cx, |this, cx| {
                this.on_sync_event(generation, SyncEvent::Error("Kết nối đồng bộ bị đóng.".into()), cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn on_sync_event(&mut self, generation: u64, event: SyncEvent, cx: &mut Context<Self>) {
        if generation != self.sync_gen || !self.busy() {
            return; // lượt cũ / đã huỷ / đã xong
        }
        match event {
            SyncEvent::Progress(message) => {
                let stamp = chrono::Local::now().format("%H:%M:%S");
                self.append_log(format!("[{stamp}] {message}"));
            }
            SyncEvent::Done { conversations, messages } => {
                self.sync_cancel = None;
                self.status_color = theme::GREEN;
                self.status = format!("Hoàn tất: {conversations} hội thoại, {messages} tin").into();
                self.append_log(format!("✓ Xong: {conversations} hội thoại, {messages} tin."));
                // Để MainWindow tải lại /conversations.
                cx.emit(AppEvent::RefreshConversations);
            }
            SyncEvent::Error(err) => self.fail(&err),
        }
        cx.notify();
    }

    fn fail(&mut self, err: &str) {
        self.sync_cancel = None;
        self.status_color = theme::RED;
        self.status = "Lỗi".into();
        self.append_log(format!("✗ Lỗi: {err}"));
    }

    fn cancel_sync(&mut self, cx: &mut Context<Self>) {
        let Some(cancel) = self.sync_cancel.clone() else {
            return;
        };
        cancel.cancel();
        // Bản Qt: abort() → callback lỗi "Operation canceled". Ở đây luồng SSE dừng im lặng nên tự báo.
        self.fail("Đã hủy đồng bộ.");
        cx.notify();
    }

    /// Chọn nơi lưu rồi dựng + ghi file dump ở luồng nền.
    fn export_dump(&mut self, cx: &mut Context<Self>) {
        if self.dump_busy {
            return;
        }
        let dir = super::file_viewer::download_dir();
        let chosen = cx.prompt_for_new_path(&dir, Some(&ui::debug_dump::suggested_name()));
        let client = self.client.clone();
        let compositor = crate::platform::compositor_name();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else { return };
            let path = if path.extension().is_none() { path.with_extension("dump") } else { path };
            let _ = this.update(cx, |this, cx| {
                this.dump_busy = true;
                this.dump_status = "Đang thu thập log…".into();
                this.dump_color = theme::TEXT_MUTED;
                cx.notify();
            });
            let target = path.clone();
            let result = cx
                .background_spawn(async move {
                    let text = ui::debug_dump::build(&client, &compositor);
                    std::fs::write(&target, &text).map(|_| text.len())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.dump_busy = false;
                match result {
                    Ok(bytes) => {
                        this.dump_status = format!("Đã xuất {} ({:.1} MB)", path.display(), bytes as f64 / 1_048_576.0).into();
                        this.dump_color = theme::GREEN;
                        this.dump_path = Some(path);
                    }
                    Err(e) => {
                        this.dump_status = format!("Không ghi được file: {e}").into();
                        this.dump_color = theme::RED;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ----- Trang "Debug" -----
    fn render_debug_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let button = if self.dump_busy {
            ui::disabled_button("settings-dump", "Đang xuất…")
        } else {
            ui::primary_button("settings-dump", "Xuất log (.dump)").on_click(cx.listener(|this, _, _, cx| this.export_dump(cx)))
        }
        .px(px(18.))
        .py(px(9.));
        let paths = format!(
            "Log app: {}\nLog server: <thư mục dữ liệu server>/logs/zca-server.log",
            crate::debug_log::log_path().display()
        );
        let card = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .px(px(20.))
            .py(px(18.))
            .bg(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Xuất log để debug"),
            )
            .child(div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(
                "Gộp toàn bộ log của zca-server và Zacord (lần chạy hiện tại + lần trước), thông tin hệ thống, \
                 trạng thái server và cấu hình app vào một file .dump để gửi cho nhà phát triển.",
            ))
            .child(div().text_size(px(12.)).text_color(rgb(theme::YELLOW)).child(
                "Lưu ý: log có thể chứa tên người/nhóm và một phần nội dung tin nhắn. Cookie, IMEI, token, \
                 API key và ghi chú riêng được che. Chỉ gửi file cho người bạn tin tưởng.",
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .pt(px(4.))
                    .child(button)
                    .when_some(self.dump_path.clone().filter(|_| !self.dump_busy), |d, path| {
                        d.child(ui::secondary_button("settings-dump-reveal", "Mở thư mục").on_click(move |_, _, cx| {
                            cx.reveal_path(&path);
                        }))
                    }),
            )
            .when(!self.dump_status.is_empty(), |d| {
                d.child(div().text_size(px(13.)).text_color(rgb(self.dump_color)).child(self.dump_status.clone()))
            })
            .child(
                div()
                    .mt(px(4.))
                    .p(px(8.))
                    .bg(rgb(theme::BG_RAIL))
                    .rounded(px(6.))
                    .text_size(px(12.))
                    .font_family(theme::FONT_MONO)
                    .text_color(rgb(theme::TEXT_DIM))
                    .child(paths),
            );
        div()
            .flex()
            .flex_col()
            .size_full()
            .gap(px(14.))
            .px(px(40.))
            .py(px(28.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Debug"),
            )
            .child(card)
    }

    // ----- Trang "Tiện ích" -----
    fn update_clip_config(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut crate::clip_history::Config)) {
        let Some(hub) = crate::clip_history::hub(cx) else { return };
        hub.update(cx, |h, cx| {
            let mut cfg = h.config().clone();
            f(&mut cfg);
            h.set_config(cfg, cx);
        });
    }

    /// Bắt đầu / dừng chờ tổ hợp phím mới. Trong lúc chờ, phím tắt toàn hệ thống tạm ngưng để tổ hợp
    /// đang dùng cũng tới được dialog.
    fn set_hotkey_recording(&mut self, on: bool, cx: &mut Context<Self>) {
        self.hotkey_recording = on;
        if let Some(hub) = crate::clip_history::hub(cx) {
            hub.read(cx).suspend_hotkey(on);
        }
        cx.notify();
    }

    fn apply_hotkey(&mut self, spec: &str, cx: &mut Context<Self>) {
        self.set_hotkey_recording(false, cx);
        let Some(hub) = crate::clip_history::hub(cx) else { return };
        match hub.update(cx, |h, cx| h.set_hotkey(spec, cx)) {
            Ok(()) => {
                self.hotkey_status = format!("Đã đổi phím tắt thành {}.", crate::clip_hotkey::label(spec)).into();
                self.hotkey_color = theme::GREEN;
            }
            Err(e) => {
                self.hotkey_status = e.into();
                self.hotkey_color = theme::RED;
            }
        }
        cx.notify();
    }

    /// Phím nhấn lúc đang ghi phím tắt. Trả về true nếu đã xử lý.
    fn on_hotkey_key(&mut self, ks: &gpui::Keystroke, cx: &mut Context<Self>) -> bool {
        if !self.hotkey_recording {
            return false;
        }
        let m = &ks.modifiers;
        if ks.key == "escape" && !(m.control || m.alt || m.shift || m.platform) {
            self.hotkey_status = "Đã huỷ, giữ nguyên phím tắt cũ.".into();
            self.hotkey_color = theme::TEXT_MUTED;
            self.set_hotkey_recording(false, cx);
            return true;
        }
        let spec = ui::keystroke_spec(ks);
        match crate::clip_hotkey::parse(&spec) {
            Ok(_) => self.apply_hotkey(&spec, cx),
            Err(e) => {
                // Chưa hợp lệ (thiếu Ctrl/Alt/Super, phím không hỗ trợ) → báo và chờ tiếp.
                self.hotkey_status = format!("{e}. Hãy nhấn tổ hợp khác, hoặc Esc để huỷ.").into();
                self.hotkey_color = theme::YELLOW;
                cx.notify();
            }
        }
        true
    }

    fn render_util_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use super::clipboard_manager::checkbox;
        let cfg = crate::clip_history::hub(cx).map(|h| h.read(cx).config().clone()).unwrap_or_default();
        let global_ok = crate::clip_hotkey::get().is_some();
        let recording = self.hotkey_recording;
        let key_box = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .min_w(px(150.))
            .h(px(36.))
            .px(px(14.))
            .rounded(px(6.))
            .border_1()
            .border_color(rgb(if recording { theme::BLURPLE } else { theme::BORDER }))
            .bg(rgb(theme::BG_RAIL))
            .text_size(px(14.))
            .font_family(theme::FONT_MONO)
            .text_color(rgb(if recording { theme::TEXT_MUTED } else { theme::TEXT_BRIGHT }))
            .child(SharedString::from(if recording {
                "Nhấn tổ hợp phím…".to_string()
            } else {
                crate::clip_hotkey::label(&cfg.hotkey)
            }));
        let record_button = if recording {
            ui::secondary_button("util-hotkey-cancel", "Huỷ").on_click(cx.listener(|this, _, _, cx| {
                this.hotkey_status = SharedString::default();
                this.set_hotkey_recording(false, cx);
            }))
        } else {
            ui::primary_button("util-hotkey-record", "Đổi phím tắt").on_click(cx.listener(|this, _, window, cx| {
                this.hotkey_status = SharedString::default();
                // Đưa focus về dialog để phím nhấn tới được on_key_down.
                window.focus(&this.focus_handle, cx);
                this.set_hotkey_recording(true, cx);
            }))
        }
        .px(px(14.))
        .py(px(8.));
        let is_default = cfg.hotkey == crate::clip_hotkey::DEFAULT_HOTKEY;
        let title = |t: &'static str| div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_BRIGHT)).child(t);
        let note = |t: &'static str| div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(t);

        let hotkey_card = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .px(px(20.))
            .py(px(18.))
            .bg(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .child(title("Phím tắt mở Clipboard"))
            .child(note(
                "Trong Zacord: mở hộp thoại Clipboard. Ở ứng dụng khác: mở popup clipboard tại con trỏ chuột — gõ để \
                 tìm, ↑/↓ + Enter (hoặc 1–9) để dán vào ứng dụng đang dùng.",
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .pt(px(2.))
                    .child(key_box)
                    .child(record_button)
                    .when(!recording && !is_default, |d| {
                        d.child(
                            ui::secondary_button("util-hotkey-reset", "Về mặc định (Ctrl+Shift+V)")
                                .px(px(14.))
                                .py(px(8.))
                                .on_click(cx.listener(|this, _, _, cx| this.apply_hotkey(crate::clip_hotkey::DEFAULT_HOTKEY, cx))),
                        )
                    }),
            )
            .when(recording, |d| {
                d.child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(
                    "Nhấn tổ hợp mới (kèm Ctrl, Alt hoặc Super), hoặc một phím đơn lẻ: F1–F12, Pause, Scroll Lock · Esc để huỷ.",
                ))
            })
            .when(!self.hotkey_status.is_empty(), |d| {
                d.child(div().text_size(px(13.)).text_color(rgb(self.hotkey_color)).child(self.hotkey_status.clone()))
            })
            .child(
                checkbox(
                    "util-clip-global",
                    "Dùng phím tắt này ở cả ứng dụng khác (toàn hệ thống)",
                    Some("Tắt đi thì phím tắt chỉ có tác dụng khi đang ở Zacord, tổ hợp phím trả lại cho ứng dụng khác."),
                    cfg.global_hotkey,
                )
                .on_click(cx.listener(|this, _, _, cx| this.update_clip_config(cx, |c| c.global_hotkey = !c.global_hotkey))),
            )
            .when(!global_ok, |d| {
                d.child(div().text_size(px(12.)).text_color(rgb(theme::YELLOW)).child(
                    "Phím tắt toàn hệ thống cần phiên X11; phiên hiện tại không hỗ trợ nên phím tắt chỉ dùng trong Zacord.",
                ))
            });

        let clip_card = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .px(px(20.))
            .py(px(18.))
            .bg(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .child(title("Lịch sử Clipboard"))
            .child(
                checkbox("util-clip-enabled", "Ghi lịch sử clipboard", None, cfg.enabled)
                    .on_click(cx.listener(|this, _, _, cx| this.update_clip_config(cx, |c| c.enabled = !c.enabled))),
            )
            .child(
                checkbox(
                    "util-clip-external",
                    "Ghi cả nội dung copy từ ứng dụng khác",
                    Some("Trình duyệt, trình soạn thảo, terminal… (X11)"),
                    cfg.external,
                )
                .on_click(cx.listener(|this, _, _, cx| this.update_clip_config(cx, |c| c.external = !c.external))),
            )
            .child(
                checkbox(
                    "util-clip-sensitive",
                    "Bỏ qua nội dung nhạy cảm",
                    Some("Mã OTP, mật khẩu, số thẻ, token / API key, khoá bí mật, mục từ trình quản lý mật khẩu"),
                    cfg.skip_sensitive,
                )
                .on_click(cx.listener(|this, _, _, cx| this.update_clip_config(cx, |c| c.skip_sensitive = !c.skip_sensitive))),
            )
            .child(note(
                "Từ khoá loại trừ và thời gian tự xoá: mở hộp thoại Clipboard rồi bấm biểu tượng bánh răng.",
            ));

        use crate::desktop_notify::{KEY_SOUND, KEY_SYSTEM};
        let sound_on = crate::settings::get_bool(KEY_SOUND, true);
        let system_on = crate::settings::get_bool(KEY_SYSTEM, true);
        let notify_card = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .px(px(20.))
            .py(px(18.))
            .bg(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .child(title("Thông báo"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        checkbox("util-notify-sound", "Phát âm báo khi có tin nhắn / đề cập / lời mời kết bạn", None, sound_on)
                            .on_click(cx.listener(move |_, _, _, cx| {
                                crate::settings::set(KEY_SOUND, Value::Bool(!sound_on));
                                cx.notify();
                            })),
                    )
                    .child(
                        ui::secondary_button("util-notify-test", "Nghe thử")
                            .px(px(12.))
                            .py(px(6.))
                            .on_click(|_, _, _| crate::desktop_notify::play_sound()),
                    ),
            )
            .child(
                checkbox(
                    "util-notify-system",
                    "Hiện thông báo của hệ thống khi đang dùng ứng dụng khác",
                    Some("Như Telegram: Zacord vẫn chạy nhưng không phải cửa sổ đang dùng → thông báo hiện ở góc màn hình; bấm vào để mở Zacord."),
                    system_on,
                )
                .on_click(cx.listener(move |_, _, _, cx| {
                    crate::settings::set(KEY_SYSTEM, Value::Bool(!system_on));
                    cx.notify();
                })),
            )
            .child(note("Hội thoại đã tắt thông báo thì không báo, kể cả âm thanh."));

        div()
            .id("settings-util")
            .flex()
            .flex_col()
            .size_full()
            .overflow_y_scroll()
            .gap(px(14.))
            .px(px(40.))
            .py(px(28.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Tiện ích"),
            )
            .child(notify_card)
            .child(hotkey_card)
            .child(clip_card)
    }

    // ----- Menu trái -----
    fn render_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(px(220.))
            .h_full()
            .flex()
            .flex_none()
            .flex_col()
            .bg(rgb(theme::BG_SIDEBAR))
            .px(px(8.))
            .py(px(24.))
            .children(MENU.iter().enumerate().map(|(ix, (label, is_header))| {
                if *is_header {
                    // tiêu đề nhóm (không chọn được)
                    return div()
                        .mx(px(6.))
                        .pt(px(14.))
                        .pb(px(4.))
                        .px(px(10.))
                        .text_size(px(11.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(0x87898c))
                        .child(*label)
                        .into_any_element();
                }
                let selected = self.page == ix;
                div()
                    .id(("settings-menu", ix))
                    .mx(px(6.))
                    .my(px(1.))
                    .pl(px(18.))
                    .pr(px(10.))
                    .py(px(8.))
                    .rounded(px(4.))
                    .text_size(px(14.))
                    .cursor_pointer()
                    .map(|d| {
                        if selected {
                            d.bg(rgb(theme::BG_SELECTED)).text_color(rgb(theme::WHITE))
                        } else {
                            d.text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::TEXT)))
                        }
                    })
                    .child(*label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.hotkey_recording {
                            this.set_hotkey_recording(false, cx);
                        }
                        this.page = ix;
                        if ix == PAGE_LIB || ix == PAGE_DATA {
                            this.poll_library(cx);
                        }
                        cx.notify();
                    }))
                    .into_any_element()
            }))
            // Chân menu: số phiên bản (SemVer) + commit/ngày build; bấm → sao chép.
            .child(div().flex_1())
            .child({
                let full = crate::version::full();
                let build = match (crate::version::GIT_HASH, crate::version::BUILD_DATE) {
                    ("", date) => format!("build {date}"),
                    (hash, date) => format!("build {hash} · {date}"),
                };
                let copy = format!("Zacord {full} ({})", crate::version::BUILD_DATE);
                div()
                    .id("settings-version")
                    .mx(px(6.))
                    .px(px(10.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_HOVER)))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(format!("Zacord v{}", crate::version::VERSION)),
                    )
                    .child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child(build))
                    .tooltip(ui::tip(format!("Phiên bản {full} — bấm để sao chép")))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        crate::clip_history::copy_text(copy.clone(), cx);
                    }))
            })
    }

    // ----- Trang "Dữ liệu" -----
    fn render_data_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.busy();

        let sync_button = if busy {
            // #PrimaryButton:disabled
            ui::disabled_button("settings-sync", "Đang đồng bộ…")
        } else {
            ui::primary_button("settings-sync", "Bắt đầu đồng bộ")
                .on_click(cx.listener(|this, _, _, cx| this.start_sync(cx)))
        }
        .px(px(18.))
        .py(px(9.));

        // Card: đồng bộ tin nhắn cũ từ điện thoại.
        let card = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(10.))
            .px(px(20.))
            .py(px(18.))
            .bg(rgb(theme::BG_SIDEBAR))
            .rounded(px(8.))
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Đồng bộ tin nhắn cũ từ điện thoại"),
            )
            .child(div().text_size(px(13.)).text_color(rgb(theme::TEXT_MUTED)).child(
                "Kéo lịch sử tin nhắn từ điện thoại của bạn về máy (qua Zalo). Hãy MỞ Zalo trên điện \
                 thoại và xác nhận yêu cầu đồng bộ khi được hỏi. Quá trình có thể mất vài phút.",
            ))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .pt(px(4.))
                    .child(sync_button)
                    .when(busy, |d| {
                        d.child(
                            ui::secondary_button("settings-cancel", "Hủy")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_sync(cx))),
                        )
                    })
                    .child(div().flex_1())
                    .child(div().text_size(px(13.)).text_color(rgb(self.status_color)).child(self.status.clone())),
            )
            .child(
                div()
                    .id("settings-log")
                    .flex()
                    .flex_col()
                    .h(px(110.))
                    .p(px(8.))
                    .bg(rgb(theme::BG_RAIL))
                    .rounded(px(6.))
                    .text_size(px(12.))
                    .font_family(theme::FONT_MONO)
                    .text_color(rgb(0xc7ccd1))
                    .overflow_y_scroll()
                    .track_scroll(&self.log_scroll)
                    .when(self.log.is_empty(), |d| {
                        d.child(
                            div().text_color(rgb(theme::TEXT_FAINT)).child("Nhật ký đồng bộ sẽ hiển thị ở đây…"),
                        )
                    })
                    .children(self.log.iter().map(|line| div().flex_none().w_full().child(line.clone()))),
            );

        div()
            .id("settings-data")
            .flex()
            .flex_col()
            .size_full()
            .overflow_y_scroll()
            .gap(px(14.))
            .px(px(40.))
            .py(px(28.))
            .child(
                div()
                    .flex_none()
                    .text_size(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child("Dữ liệu"),
            )
            .child(card)
            .child(self.render_backup_card(cx))
    }
}

impl Render for SettingsDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if matches!(self.page, PAGE_LIB | PAGE_DATA) && self.lib.is_none() && self.lib_error.is_none() && !self.lib_polling {
            self.poll_library(cx);
        }
        ui::dialog_card(860.)
            .track_focus(&self.focus_handle)
            // Đang ghi phím tắt clipboard → nuốt phím (không để Esc đóng dialog / phím tắt cũ chạy).
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.on_hotkey_key(&event.keystroke, cx) {
                    cx.stop_propagation();
                }
            }))
            .h(px(580.))
            .flex_row()
            .child(self.render_menu(cx))
            // ----- Nội dung phải -----
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .bg(rgb(theme::BG_CHAT))
                    .when(self.page == PAGE_DATA, |d| d.child(self.render_data_page(cx)))
                    .when(self.page == PAGE_BANK, |d| d.child(self.render_bank_page(cx)))
                    .when(self.page == PAGE_LIB, |d| d.child(self.render_library_page(cx)))
                    .when(self.page == PAGE_UTIL, |d| d.child(self.render_util_page(cx)))
                    .when(self.page == PAGE_DEBUG, |d| d.child(self.render_debug_page(cx)))
                    // Nút đóng góc trên phải (bản Qt dùng nút đóng của cửa sổ).
                    .child(
                        div()
                            .id("settings-close")
                            .absolute()
                            .top(px(12.))
                            .right(px(12.))
                            .size(px(28.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                            .child(icons::icon("close", 18.0, theme::TEXT_MUTED))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                    ),
            )
    }
}
