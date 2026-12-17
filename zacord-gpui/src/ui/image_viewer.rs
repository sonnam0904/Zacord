// SPDX-License-Identifier: GPL-3.0-or-later
//
// ImageViewer — lightbox xem ảnh: ảnh lớn ở giữa + nút ‹ › + dải thumbnail dưới + đóng.
// Phím ←/→ chuyển ảnh; Esc do lớp modal của MainWindow xử lý.
// Thanh trên có "Tải về" (ảnh đang xem → hộp thoại lưu) và, với album, "Tải cả album" (chọn thư mục).

use std::path::{Path, PathBuf};

use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, ObjectFit, PathPromptOptions, ScrollHandle,
    SharedString, Stateful, Window, div, img, prelude::*, px, rgb, rgba,
};

use crate::bridge::fetch_bytes;
use crate::theme;
use crate::ui::file_viewer::download_dir;
use crate::ui::{self, AppEvent, icons, images, login};

/// Đuôi file theo nội dung thật (URL Zalo không đáng tin về đuôi; .jxl đã được đổi sang .jpg).
fn ext_for(bytes: &[u8]) -> &'static str {
    match images::sniff_format(bytes) {
        Some(gpui::ImageFormat::Png) => "png",
        Some(gpui::ImageFormat::Gif) => "gif",
        Some(gpui::ImageFormat::Webp) => "webp",
        Some(gpui::ImageFormat::Bmp) => "bmp",
        _ => "jpg",
    }
}

/// Tên file gợi ý cho ảnh thứ `index` (đếm từ 0): `zalo-anh-03` (chưa kèm đuôi).
fn base_name(index: usize) -> String {
    format!("zalo-anh-{:02}", index + 1)
}

/// Tải một ảnh (URL gốc, .jxl → .jpg) về bytes.
fn fetch_image(url: &str) -> Option<Vec<u8>> {
    fetch_bytes(&images::jxl_to_jpg(url), 3)
}

/// Đường dẫn chưa tồn tại trong `dir` cho `stem.ext` (thêm " (2)", " (3)"… nếu trùng) — không ghi đè.
fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let mut path = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    path
}

pub struct ImageViewer {
    focus_handle: FocusHandle,
    // full = ảnh gốc (href), thumb = ảnh nhỏ (để dải dưới).
    full: Vec<String>,
    thumb: Vec<String>,
    index: usize,
    strip_scroll: ScrollHandle,
    /// Dòng trạng thái tải về ("Đang tải 3/12…", "Đã lưu…", lỗi) + có phải lỗi không.
    status: Option<(SharedString, bool)>,
    saving: bool,
}

impl EventEmitter<AppEvent> for ImageViewer {}

impl Focusable for ImageViewer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ImageViewer {
    /// `full` = ảnh gốc, `thumb` = ảnh nhỏ (dải dưới), `index` = ảnh mở đầu.
    pub fn new(full: Vec<String>, thumb: Vec<String>, index: usize, cx: &mut Context<Self>) -> Self {
        let index = index.min(full.len().saturating_sub(1));
        let strip_scroll = ScrollHandle::new();
        strip_scroll.scroll_to_item(index);
        Self { focus_handle: cx.focus_handle(), full, thumb, index, strip_scroll, status: None, saving: false }
    }

    fn set_index(&mut self, i: isize, cx: &mut Context<Self>) {
        if self.full.is_empty() {
            return;
        }
        let index = i.clamp(0, self.full.len() as isize - 1) as usize;
        if index != self.index {
            self.index = index;
            self.strip_scroll.scroll_to_item(index);
            cx.notify();
        }
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.set_index(self.index as isize + delta, cx);
    }

    fn set_status(&mut self, text: impl Into<SharedString>, error: bool, cx: &mut Context<Self>) {
        self.status = Some((text.into(), error));
        cx.notify();
    }

    /// "Tải về": lưu ảnh ĐANG XEM qua hộp thoại chọn nơi lưu (mặc định thư mục Tải xuống).
    fn save_current(&mut self, cx: &mut Context<Self>) {
        let Some(url) = self.full.get(self.index).cloned() else { return };
        if self.saving {
            return;
        }
        self.saving = true;
        self.set_status("Đang tải ảnh…", false, cx);
        let index = self.index;
        let fetch = cx.background_spawn(async move { fetch_image(&url) });
        cx.spawn(async move |this, cx| {
            let Some(bytes) = fetch.await else {
                this.update(cx, |this, cx| {
                    this.saving = false;
                    this.set_status("Không tải được ảnh này.", true, cx);
                })
                .ok();
                return;
            };
            let suggested = format!("{}.{}", base_name(index), ext_for(&bytes));
            let chosen = cx.update(|cx| cx.prompt_for_new_path(&download_dir(), Some(&suggested)));
            let dst = match chosen.await {
                Ok(Ok(Some(dst))) => dst,
                _ => {
                    // Người dùng huỷ hộp thoại.
                    this.update(cx, |this, cx| {
                        this.saving = false;
                        this.status = None;
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let target = dst.clone();
            let written = cx.background_spawn(async move { std::fs::write(&target, bytes) }).await;
            this.update(cx, |this, cx| {
                this.saving = false;
                match written {
                    Ok(()) => this.set_status(format!("Đã lưu: {}", dst.display()), false, cx),
                    Err(err) => this.set_status(format!("Không lưu được ảnh: {err}"), true, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// "Tải cả album": chọn một thư mục rồi tải TẤT CẢ ảnh của album vào đó (không ghi đè file sẵn có).
    fn save_album(&mut self, cx: &mut Context<Self>) {
        if self.saving || self.full.is_empty() {
            return;
        }
        let urls = self.full.clone();
        let total = urls.len();
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Lưu album vào đây".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else { return };
            let Some(dir) = paths.into_iter().next() else { return };
            if this.update(cx, |this, _| this.saving = true).is_err() {
                return;
            }
            let mut saved = 0usize;
            for (ix, url) in urls.into_iter().enumerate() {
                // Viewer đã đóng → dừng tải.
                if this
                    .update(cx, |this, cx| this.set_status(format!("Đang tải {}/{total}…", ix + 1), false, cx))
                    .is_err()
                {
                    return;
                }
                let dir = dir.clone();
                let ok = cx
                    .background_spawn(async move {
                        let bytes = fetch_image(&url)?;
                        let path = unique_path(&dir, &base_name(ix), ext_for(&bytes));
                        std::fs::write(path, bytes).ok()
                    })
                    .await
                    .is_some();
                if ok {
                    saved += 1;
                }
            }
            this.update(cx, |this, cx| {
                this.saving = false;
                if saved == total {
                    this.set_status(format!("Đã lưu {saved} ảnh vào {}", dir.display()), false, cx);
                } else {
                    this.set_status(
                        format!("Đã lưu {saved}/{total} ảnh vào {} ({} ảnh lỗi)", dir.display(), total - saved),
                        true,
                        cx,
                    );
                }
            })
            .ok();
        })
        .detach();
    }

    /// Nút chữ ở thanh trên (cùng kiểu với FileViewer): nền xám, icon + nhãn.
    fn top_button(id: &'static str, icon: &str, label: impl Into<SharedString>) -> Stateful<gpui::Div> {
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .px(px(12.))
            .py(px(6.))
            .rounded(px(4.))
            .bg(rgb(theme::GREY_BTN))
            .text_color(rgb(theme::WHITE))
            .text_size(px(13.))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(theme::GREY_BTN_HOVER)))
            .child(icons::icon(icon, 16.0, theme::WHITE))
            .child(label.into())
    }

    /// Nút tròn ‹ › (#IvArrow): nền trắng mờ, sáng hơn khi hover.
    fn arrow(id: &'static str, icon: &str) -> Stateful<gpui::Div> {
        div()
            .id(id)
            .size(px(44.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(rgba(0xffffff1e))
            .cursor_pointer()
            .hover(|s| s.bg(rgba(0xffffff3c)))
            .child(icons::icon(icon, 24.0, theme::WHITE))
    }
}

impl Render for ImageViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Kích thước ~92% cửa sổ.
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) * 0.92).round();
        let height = (f32::from(viewport.height) * 0.92).round();
        let multi = self.full.len() > 1;

        // Ảnh lớn fit khung.
        let max_w = (width - 160.0).max(200.0);
        let max_h = (height - 180.0).max(200.0);
        let big = match self.full.get(self.index) {
            Some(url) => match images::remote_image_sized(url, cx) {
                Some((image, size)) => {
                    let (w, h) = if size.width == 0 || size.height == 0 {
                        (max_w, max_h)
                    } else {
                        let (w, h) = images::fit_size(size, max_w, max_h);
                        // Ảnh nhỏ (vd avatar 240px) → phóng lên tối đa 2× (không quá 480px, không tràn
                        // khung) cho dễ xem; ảnh thường giữ nguyên cỡ gốc.
                        let scale = (480.0 / w.max(h)).min(2.0).min(max_w / w).min(max_h / h);
                        if scale > 1.0 { ((w * scale).round(), (h * scale).round()) } else { (w, h) }
                    };
                    img(image).w(px(w)).h(px(h)).flex_none().object_fit(ObjectFit::Contain).into_any_element()
                }
                // Tải lỗi (link hết hạn / CDN cũ không còn) → báo rõ thay vì quay spinner mãi; cho thử lại.
                None if images::is_failed(url, cx) => {
                    let retry_url = url.clone();
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(12.))
                        .child(icons::icon("image-off", 56.0, theme::TEXT_DIM))
                        .child(
                            div()
                                .text_size(px(16.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_BRIGHT))
                                .child("Ảnh không còn tồn tại hoặc không đọc được"),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child("Ảnh có thể đã hết hạn lưu trữ trên Zalo hoặc bị xoá."),
                        )
                        .child(ui::secondary_button("iv-retry", "Thử lại").on_click(move |_, _, cx| {
                            images::forget(&retry_url, cx);
                            cx.refresh_windows();
                        }))
                        .into_any_element()
                }
                None => login::spinner(40.).into_any_element(),
            },
            None => div().into_any_element(),
        };

        let counter = if self.full.is_empty() {
            String::new()
        } else {
            format!("{} / {}", self.index + 1, self.full.len())
        };

        div()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| match e.keystroke.key.as_str() {
                "left" => this.step(-1, cx),
                "right" => this.step(1, cx),
                _ => {}
            }))
            .w(px(width))
            .h(px(height))
            .flex()
            .flex_col()
            .bg(rgba(0x000000eb))
            .rounded(px(8.))
            .overflow_hidden()
            .occlude()
            // Hàng trên: counter + trạng thái tải | Tải về | Tải cả album | đóng.
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.))
                    .pl(px(16.))
                    .pr(px(10.))
                    .pt(px(10.))
                    .child(div().flex_none().text_size(px(13.)).text_color(rgb(0xdcddde)).child(counter))
                    .child(match &self.status {
                        Some((text, error)) => div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .pl(px(8.))
                            .text_size(px(13.))
                            .text_color(rgb(if *error { theme::RED } else { theme::TEXT_MUTED }))
                            .child(text.clone()),
                        None => div().flex_1(),
                    })
                    .when(!self.full.is_empty(), |d| {
                        d.child(
                            Self::top_button("iv-save", "download", "Tải về")
                                .when(self.saving, |b| b.opacity(0.5))
                                .tooltip(ui::tip("Tải ảnh đang xem"))
                                .on_click(cx.listener(|this, _, _, cx| this.save_current(cx))),
                        )
                    })
                    .when(!self.full.is_empty(), |d| {
                        d.child(
                            Self::top_button("iv-reveal", "folder", "Mở thư mục chứa")
                                .tooltip(ui::tip("Mở thư mục chứa ảnh đang xem"))
                                .on_click(cx.listener(|this, _, _, _| {
                                    let Some(url) = this.full.get(this.index) else { return };
                                    let url = super::images::jxl_to_jpg(url);
                                    let (name, ext) = super::focus::media_name_from_url(&url, "jpg");
                                    super::focus::reveal_media(url, name, ext);
                                })),
                        )
                    })
                    .when(multi, |d| {
                        d.child(
                            Self::top_button("iv-save-all", "download", format!("Tải cả album ({})", self.full.len()))
                                .when(self.saving, |b| b.opacity(0.5))
                                .tooltip(ui::tip("Chọn thư mục để lưu toàn bộ ảnh"))
                                .on_click(cx.listener(|this, _, _, cx| this.save_album(cx))),
                        )
                    })
                    .child(
                        div()
                            .id("iv-close")
                            .size(px(32.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgba(0xffffff1e)))
                            .child(icons::icon("close", 22.0, theme::WHITE))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))),
                    ),
            )
            // Giữa: ‹ ảnh ›
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .items_center()
                    .px(px(16.))
                    .py(px(8.))
                    .when(multi, |d| {
                        d.child(
                            Self::arrow("iv-prev", "chevron-left")
                                .on_click(cx.listener(|this, _, _, cx| this.step(-1, cx))),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .items_center()
                            .justify_center()
                            .overflow_hidden()
                            .child(big),
                    )
                    .when(multi, |d| {
                        d.child(
                            Self::arrow("iv-next", "chevron-right")
                                .on_click(cx.listener(|this, _, _, cx| this.step(1, cx))),
                        )
                    }),
            )
            // Dưới: dải thumbnail (click → chuyển ảnh; ảnh đang xem viền trắng).
            .when(multi, |d| {
                let thumbs = self.thumb.clone();
                let current = self.index;
                d.child(
                    div().flex().flex_none().justify_center().pt(px(8.)).pb(px(16.)).px(px(16.)).child(
                        div()
                            .id("iv-strip")
                            .flex()
                            .max_w_full()
                            .gap(px(6.))
                            .overflow_x_scroll()
                            .track_scroll(&self.strip_scroll)
                            .children(thumbs.iter().enumerate().map(|(ix, url)| {
                                div()
                                    .id(("iv-thumb", ix))
                                    .flex_none()
                                    .border_2()
                                    .border_color(if ix == current { rgba(0xffffffff) } else { rgba(0x00000000) })
                                    .cursor_pointer()
                                    .child(images::cover(url, 56.0, 56.0, 0.0, cx))
                                    .on_click(cx.listener(move |this, _, _, cx| this.set_index(ix as isize, cx)))
                            })),
                    ),
                )
            })
    }
}
