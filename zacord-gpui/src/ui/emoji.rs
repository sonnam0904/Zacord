// SPDX-License-Identifier: GPL-3.0-or-later
//
// Emoji màu kiểu Discord: Discord dùng bộ Twemoji (CC-BY 4.0, © Twitter & contributors —
// https://github.com/jdecked/twemoji). Các emoji UI dùng (cảm xúc, thẻ tin nhắn) được nhúng dạng
// PNG 72px trong `assets/emoji/`; phần còn lại lấy từ gói Twemoji đầy đủ (`emoji_data::BLOB`, dùng cho
// bảng chọn emoji); emoji ngoài cả hai → vẽ bằng font hệ thống.
//
// Vì sao không vẽ bằng font: fallback của cosmic-text chọn DejaVu Sans (glyph ĐEN TRẮNG) cho khối
// Emoticons trước Noto Color Emoji; còn gọi thẳng family "Noto Color Emoji" thì GPUI gỡ luôn font đó
// khỏi database (font không có glyph 'm') → mọi emoji thành ô vuông.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use gpui::{AnyElement, Image, ImageFormat, ObjectFit, SharedString, div, img, prelude::*, px};

macro_rules! twemoji {
    ($($emoji:literal => $file:literal),* $(,)?) => {
        &[$(($emoji, include_bytes!(concat!("../../assets/emoji/", $file, ".png")) as &[u8])),*]
    };
}

const TWEMOJI: &[(&str, &[u8])] = twemoji![
    "❤️" => "2764", "👍" => "1f44d", "👎" => "1f44e", "👌" => "1f44c", "😂" => "1f602", "😆" => "1f606",
    "😍" => "1f60d", "😘" => "1f618", "😎" => "1f60e", "😮" => "1f62e", "😢" => "1f622", "😡" => "1f621",
    "🙏" => "1f64f", "🌹" => "1f339", "💔" => "1f494", "🍺" => "1f37a", "⏰" => "23f0", "📄" => "1f4c4",
    "📞" => "1f4de", "📹" => "1f4f9", "🚫" => "1f6ab", "🕐" => "1f552",
];

fn table() -> &'static HashMap<&'static str, Arc<Image>> {
    static TABLE: OnceLock<HashMap<&'static str, Arc<Image>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        TWEMOJI.iter().map(|(e, bytes)| (*e, Arc::new(Image::from_bytes(ImageFormat::Png, bytes.to_vec())))).collect()
    })
}

/// Ảnh Twemoji của `e`: bảng nhúng nhỏ trước, rồi gói đầy đủ (giải nén lười, cache theo emoji).
pub fn image(e: &str) -> Option<Arc<Image>> {
    if let Some(image) = table().get(e) {
        return Some(image.clone());
    }
    static INDEX: OnceLock<HashMap<&'static str, (u32, u32)>> = OnceLock::new();
    static CACHE: OnceLock<Mutex<HashMap<&'static str, Arc<Image>>>> = OnceLock::new();
    let index = INDEX.get_or_init(|| {
        crate::ui::emoji_data::GROUPS
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|&(emoji, _, offset, len)| (emoji, (offset, len)))
            .collect()
    });
    let (&key, &(offset, len)) = index.get_key_value(e)?;
    let mut cache = CACHE.get_or_init(Default::default).lock().ok()?;
    if let Some(image) = cache.get(key) {
        return Some(image.clone());
    }
    let bytes = crate::ui::emoji_data::BLOB.get(offset as usize..(offset + len) as usize)?;
    let image = Arc::new(Image::from_bytes(ImageFormat::Png, bytes.to_vec()));
    cache.insert(key, image.clone());
    Some(image)
}

/// Emoji `e` cỡ `size` px: ảnh Twemoji nếu có, không thì chữ (font hệ thống).
pub fn emoji(e: &str, size: f32) -> AnyElement {
    match image(e) {
        Some(image) => img(image).size(px(size)).flex_none().object_fit(ObjectFit::Contain).into_any_element(),
        None => div().flex_none().text_size(px(size * 0.9)).child(SharedString::from(e.to_string())).into_any_element(),
    }
}

/// Ảnh Twemoji cho một grapheme, thử cả biến thể có/không có VS16 (U+FE0F).
fn image_for_grapheme(g: &str) -> Option<Arc<Image>> {
    if g.len() == 1 {
        return None; // ASCII (kể cả '#', '*', chữ số) không vẽ thành emoji
    }
    image(g).or_else(|| {
        if g.contains('\u{FE0F}') {
            image(&g.replace('\u{FE0F}', ""))
        } else {
            image(&format!("{g}\u{FE0F}"))
        }
    })
}

/// Các emoji có ảnh Twemoji trong `text`: (byte range của grapheme, ảnh). Dùng để vẽ ảnh đè lên chỗ
/// glyph font (chữ ở đó được làm trong suốt) — emoji trong ô nhập/tin nhắn giống hệt bảng chọn.
pub fn emoji_ranges(text: &str) -> Vec<(std::ops::Range<usize>, Arc<Image>)> {
    use unicode_segmentation::UnicodeSegmentation;
    if text.is_ascii() {
        return Vec::new();
    }
    text.grapheme_indices(true)
        .filter_map(|(ix, g)| image_for_grapheme(g).map(|img| (ix..ix + g.len(), img)))
        .collect()
}

/// Tin chỉ gồm emoji (≤ 6, bỏ qua khoảng trắng) → danh sách grapheme để vẽ cỡ lớn. None = có chữ khác.
pub fn emoji_only(text: &str) -> Option<Vec<String>> {
    use unicode_segmentation::UnicodeSegmentation;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.is_ascii() {
        return None;
    }
    let mut out = Vec::new();
    for g in trimmed.graphemes(true) {
        if g.trim().is_empty() {
            continue;
        }
        image_for_grapheme(g)?;
        out.push(g.to_string());
        if out.len() > 6 {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Vẽ ảnh emoji đè lên vị trí glyph [x0, x1) trên dòng có đỉnh `top`, cao `line_h`, cỡ chữ `font_px`.
pub fn paint_over(
    window: &mut gpui::Window,
    cx: &mut gpui::App,
    image: &Arc<Image>,
    x0: gpui::Pixels,
    x1: gpui::Pixels,
    top: gpui::Pixels,
    line_h: gpui::Pixels,
    font_px: gpui::Pixels,
) {
    let Some(data) = image.clone().use_render_image(window, cx) else { return };
    let s = font_px * 1.2;
    let cx_mid = (x0 + x1) / 2.0;
    let bounds = gpui::Bounds::new(gpui::point(cx_mid - s / 2.0, top + (line_h - s) / 2.0), gpui::size(s, s));
    let _ = window.paint_image(bounds, gpui::Corners::default(), data, 0, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_emoji_ranges() {
        let t = "hi 😜 ok ❤️";
        let r = emoji_ranges(t);
        assert_eq!(r.len(), 2);
        assert_eq!(&t[r[0].0.clone()], "😜");
        assert_eq!(emoji_only(" 😜😂 "), Some(vec!["😜".to_string(), "😂".to_string()]));
        assert_eq!(emoji_only("😜 a"), None);
        assert!(emoji_ranges("abc #1").is_empty());
    }
}

/// Một đoạn chữ có emoji vẽ bằng Twemoji (glyph font trong suốt + ảnh đè lên). Không có emoji → chữ
/// thường. Kế thừa kiểu chữ từ phần tử cha (cỡ, màu, cắt "…"); `font_px` = cỡ chữ để canh cỡ ảnh.
pub fn rich_text(text: impl Into<SharedString>, font_px: f32) -> AnyElement {
    let text: SharedString = text.into();
    let list = emoji_ranges(&text);
    if list.is_empty() {
        return div().child(text).into_any_element();
    }
    let hidden = gpui::HighlightStyle { color: Some(gpui::transparent_black()), ..Default::default() };
    let styled = gpui::StyledText::new(text).with_highlights(list.iter().map(|(r, _)| (r.clone(), hidden)));
    let layout = styled.layout().clone();
    let overlay = gpui::canvas(
        |_, _, _| {},
        move |_, _, window, cx| {
            let line_h = layout.line_height();
            for (r, image) in &list {
                let Some(p0) = layout.position_for_index(r.start) else { continue };
                let x1 = match layout.position_for_index(r.end) {
                    Some(p1) if p1.y == p0.y => p1.x,
                    _ => p0.x + px(font_px * 1.2),
                };
                paint_over(window, cx, image, p0.x, x1, p0.y, line_h, px(font_px));
            }
        },
    )
    .absolute()
    .inset_0();
    div().relative().overflow_hidden().child(styled).child(overlay).into_any_element()
}
