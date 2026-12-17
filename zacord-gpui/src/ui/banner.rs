// SPDX-License-Identifier: GPL-3.0-or-later
//
// Ảnh bìa (banner) cho hồ sơ người dùng / sidebar phải: ảnh nền "Bing ảnh trong ngày" — mỗi người/nhóm
// một ảnh cố định (chọn theo hash id) trong ~16 ảnh gần nhất của Bing.
//   - Danh sách lấy một lần mỗi phiên từ API công khai HPImageArchive (không gửi thông tin người dùng).
//   - Ảnh chỉ nạp vào bộ nhớ đệm ảnh (`images::cover`), KHÔNG ghi ra đĩa.
//   - Chưa có danh sách / lỗi mạng → màu nền theo hash (như trước).
// Nhóm: thêm hàng avatar thành viên chồng nhau + số thành viên trên nền ảnh.

use std::sync::{Mutex, OnceLock};

use gpui::{AnyElement, App, Div, div, prelude::*, px, rgb};

use crate::theme;
use crate::ui::images;

enum State {
    Loading,
    Ready(Vec<String>),
    Failed,
}

fn state() -> &'static Mutex<Option<State>> {
    static S: OnceLock<Mutex<Option<State>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

/// Tải danh sách ảnh Bing (2 lượt × 8 ảnh) — chạy nền.
fn fetch_list() -> Option<Vec<String>> {
    let mut urls = Vec::new();
    for idx in [0, 8] {
        let url = format!("https://www.bing.com/HPImageArchive.aspx?format=js&idx={idx}&n=8&mkt=vi-VN");
        let Ok(resp) = ureq::get(&url).timeout(std::time::Duration::from_secs(15)).call() else { continue };
        let Ok(v) = resp.into_json::<serde_json::Value>() else { continue };
        for img in v.get("images").and_then(|i| i.as_array()).into_iter().flatten() {
            if let Some(base) = img.get("urlbase").and_then(|u| u.as_str()) {
                // Bản 800×480 đủ nét cho banner ~340px (HiDPI) mà nhẹ (~100 KB).
                let full = format!("https://www.bing.com{base}_800x480.jpg");
                if !urls.contains(&full) {
                    urls.push(full);
                }
            }
        }
    }
    (!urls.is_empty()).then_some(urls)
}

/// URL ảnh bìa cho `seed` (id người/nhóm). Lần gọi đầu kích hoạt tải danh sách ở nền; xong thì vẽ lại.
pub fn banner_url(seed: &str, cx: &mut App) -> Option<String> {
    let mut guard = state().lock().ok()?;
    match guard.as_ref() {
        Some(State::Ready(list)) => {
            let h = seed.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3));
            return list.get((h % list.len() as u64) as usize).cloned();
        }
        Some(State::Loading) | Some(State::Failed) => return None,
        None => *guard = Some(State::Loading),
    }
    drop(guard);
    let task = cx.background_spawn(async move { fetch_list() });
    cx.spawn(async move |cx| {
        let list = task.await;
        if let Ok(mut g) = state().lock() {
            *g = Some(match list {
                Some(list) => State::Ready(list),
                None => State::Failed,
            });
        }
        cx.update(|cx| cx.refresh_windows());
    })
    .detach();
    None
}

/// Khối banner w×h: ảnh Bing theo `seed` (lớp phủ tối nhẹ để chữ/avatar nổi), chưa có ảnh → màu theo hash.
pub fn banner(seed: &str, w: f32, h: f32, cx: &mut App) -> Div {
    let base = div().relative().w(px(w)).h(px(h)).flex_none().overflow_hidden().bg(theme::avatar_color(seed));
    match banner_url(seed, cx) {
        Some(url) => base
            .child(div().absolute().inset_0().child(images::cover(&url, w, h, 0.0, cx)))
            .child(div().absolute().inset_0().bg(theme::alpha(0x000000, 0.12))),
        None => base,
    }
}

/// Hàng avatar thành viên nhóm chồng nhau (tối đa `max`) + chip "+N" + nhãn "N thành viên" — đặt ở góc
/// dưới phải banner. `members`: (url avatar, tên).
pub fn member_stack(members: &[(String, String)], total: usize, max: usize, size: f32, cx: &mut App) -> AnyElement {
    let shown = members.iter().take(max);
    let mut row = div().flex().flex_row().items_center();
    for (i, (avatar, name)) in shown.enumerate() {
        row = row.child(
            div()
                .when(i > 0, |d| d.ml(px(-size * 0.32)))
                .rounded_full()
                .border_2()
                .border_color(rgb(theme::BG_SIDEBAR))
                .child(images::avatar(avatar, name, size, cx)),
        );
    }
    let extra = total.saturating_sub(max.min(members.len()));
    if extra > 0 {
        row = row.child(
            div()
                .ml(px(-size * 0.32))
                .h(px(size + 4.0))
                .min_w(px(size + 4.0))
                .px(px(6.))
                .rounded_full()
                .border_2()
                .border_color(rgb(theme::BG_SIDEBAR))
                .bg(rgb(theme::BG_RAIL))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT_BRIGHT))
                .child(format!("+{extra}")),
        );
    }
    div()
        .flex()
        .flex_col()
        .items_end()
        .gap(px(3.))
        .child(row)
        .child(
            div()
                .px(px(6.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(theme::alpha(0x000000, 0.55))
                .text_size(px(11.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(theme::WHITE))
                .child(format!("{total} thành viên")),
        )
        .into_any_element()
}
