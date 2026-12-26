// SPDX-License-Identifier: GPL-3.0-or-later
//
// Logo ngân hàng (nhãn hiệu của từng ngân hàng; ảnh lấy từ bộ logo công khai của VietQR), nhúng sẵn PNG 96px trong
// `assets/banks/<BIN>.png` → hiện ngay, dùng được khi mất mạng và không lộ ra ngoài mình lưu ngân hàng nào.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use gpui::{AnyElement, App, FontWeight, Image, ImageFormat, ObjectFit, SharedString, div, img, prelude::*, px, rgb};

use crate::theme;
use crate::ui::images;

macro_rules! logos {
    ($($bin:literal),* $(,)?) => {
        &[$(($bin, include_bytes!(concat!("../../assets/banks/", $bin, ".png")) as &[u8])),*]
    };
}

const LOGOS: &[(&str, &[u8])] = logos![
    "970436", "970415", "970418", "970405", "970422", "970407", "970416", "970432", "970423", "970403",
    "970437", "970441", "970443", "970431", "970426", "970448", "970454", "970429", "970440", "970425",
    "970427", "970452", "970449", "970409", "970430", "970412", "970433", "970419", "970438", "970400",
    "970428", "970406", "970414", "970439", "970424", "970457", "970458", "970410", "963388", "971005",
    "971011",
];

fn embedded(bin: &str) -> Option<Arc<Image>> {
    static TABLE: OnceLock<HashMap<&'static str, Arc<Image>>> = OnceLock::new();
    TABLE
        .get_or_init(|| LOGOS.iter().map(|(b, png)| (*b, Arc::new(Image::from_bytes(ImageFormat::Png, png.to_vec())))).collect())
        .get(bin)
        .cloned()
}

/// Logo tròn đường kính `size`: logo nhúng sẵn theo BIN → `remote` (link logo kèm thẻ ngân hàng của Zalo) → chữ viết tắt
/// của `label` trên nền màu.
pub fn bank_logo(bin: &str, remote: &str, label: &str, size: f32, cx: &mut App) -> AnyElement {
    if let Some(image) = embedded(bin) {
        return img(image).size(px(size)).flex_none().rounded_full().object_fit(ObjectFit::Fill).into_any_element();
    }
    if !remote.is_empty() {
        return div()
            .size(px(size))
            .flex_none()
            .rounded(px(8.))
            .bg(rgb(theme::WHITE))
            .p(px(3.))
            .child(images::cover(remote, size - 6.0, size - 6.0, 4.0, cx))
            .into_any_element();
    }
    let initials: String = label.split_whitespace().filter_map(|w| w.chars().next()).take(2).collect::<String>().to_uppercase();
    div()
        .size(px(size))
        .flex_none()
        .rounded_full()
        .bg(theme::avatar_color(bin))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(size * 0.36))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(theme::WHITE))
        .child(SharedString::from(if initials.is_empty() { "₫".to_string() } else { initials }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_bank_has_a_logo() {
        for (bin, name, _) in crate::bridge::bankcard::BANKS {
            assert!(LOGOS.iter().any(|(b, png)| b == bin && png.starts_with(b"\x89PNG")), "{name} ({bin}) thiếu logo");
        }
    }
}
