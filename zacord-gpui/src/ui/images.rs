// SPDX-License-Identifier: GPL-3.0-or-later
//
// Tải + cache ảnh từ URL (avatar, ảnh tin nhắn, sticker…) — tương đương Avatar.cpp của bản Qt.
//
//   - `remote_image(url, cx)`  → Some(Arc<Image>) nếu đã tải xong; None trong lúc tải (tự kích hoạt
//     tải nền, dedupe theo URL, retry). Tải xong → `cx.refresh_windows()` để mọi view vẽ lại.
//   - `avatar(url, seed, size, cx)` → avatar tròn; luôn có fallback chữ cái đầu trên nền màu hash.
//   - `photo(...)`, `cover(...)`, `contain(...)` → các kiểu hiển thị ảnh (giữ tỉ lệ / lấp đầy ô).
//
// Mọi hàm nhận `&mut App` nên gọi được thẳng trong `render` (Context<T> deref ra App).

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ElementId, Global, Image, ImageFormat, RenderImage, ObjectFit, SharedString, Size, div, img, prelude::*, px, rgb,
};

use crate::bridge::fetch_bytes;
use crate::theme;

enum Entry {
    Loading,
    Ready(Arc<Image>, Size<u32>),
    Failed,
}

enum CropEntry {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

#[derive(Default)]
struct ImageStore {
    entries: HashMap<String, Entry>,
    /// Ảnh đã CROP GIỮA + thu nhỏ theo (url, tỉ lệ, cỡ) — xem `cropped`.
    crops: HashMap<(String, u32, u32), CropEntry>,
}

impl Global for ImageStore {}

/// Ảnh Zalo mặc định phục vụ JPEG XL (path `/jxl/`, đuôi .jxl) — không decode được. CDN hỗ trợ
/// convert: đổi segment `/jxl/`→`/jpg/` (+ đuôi) thì trả JPEG thật (token nằm ở path, không cần auth).
pub fn jxl_to_jpg(url: &str) -> String {
    let mut u = url.replace("/jxl/", "/jpg/");
    if u.ends_with(".jxl") {
        u.truncate(u.len() - 4);
        u.push_str(".jpg");
    }
    u
}

/// Đoán định dạng theo magic bytes (URL Zalo không đáng tin về đuôi).
pub fn sniff_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF8") {
        Some(ImageFormat::Gif)
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else if bytes.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else if bytes.starts_with(b"<svg") || bytes.starts_with(b"<?xml") {
        Some(ImageFormat::Svg)
    } else {
        None
    }
}

/// Dựng `Arc<Image>` từ bytes thô (None nếu không nhận ra định dạng).
pub fn image_from_bytes(bytes: Vec<u8>) -> Option<Arc<Image>> {
    let format = sniff_format(&bytes)?;
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

/// Kích thước pixel của ảnh (đọc header, không decode toàn bộ).
fn dimensions(bytes: &[u8]) -> Size<u32> {
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok())
        .unwrap_or((0, 0));
    Size { width, height }
}

fn is_http(url: &str) -> bool {
    url.starts_with("http")
}

fn lookup(url: &str, cx: &mut App) -> Option<(Arc<Image>, Size<u32>)> {
    if url.is_empty() || !is_http(url) {
        return None;
    }
    let url = jxl_to_jpg(url);
    if !cx.has_global::<ImageStore>() {
        cx.set_global(ImageStore::default());
    }
    match cx.global::<ImageStore>().entries.get(&url) {
        Some(Entry::Ready(image, size)) => return Some((image.clone(), *size)),
        Some(_) => return None,
        None => {}
    }
    cx.global_mut::<ImageStore>().entries.insert(url.clone(), Entry::Loading);
    let fetch_url = url.clone();
    let task = cx.background_spawn(async move {
        // Có bản lưu trong thư viện trên máy → đọc file (link Zalo hết hạn vẫn hiện được).
        // File không phải ảnh (vd .mp4 của video) → bỏ qua, tải từ mạng.
        let local = crate::bridge::local_media::path_for(&fetch_url)
            .and_then(|p| std::fs::read(p).ok())
            .filter(|b| sniff_format(b).is_some());
        let bytes = match local {
            Some(b) => b,
            None => fetch_bytes(&fetch_url, 3)?,
        };
        let size = dimensions(&bytes);
        image_from_bytes(bytes).map(|image| (image, size))
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            let entry = match result {
                Some((image, size)) => Entry::Ready(image, size),
                None => Entry::Failed,
            };
            cx.global_mut::<ImageStore>().entries.insert(url, entry);
            cx.refresh_windows();
        })
    })
    .detach();
    None
}

/// Ảnh đã tải của `url` (None trong lúc tải / lỗi). Lần gọi đầu tự kích hoạt tải nền.
pub fn remote_image(url: &str, cx: &mut App) -> Option<Arc<Image>> {
    lookup(url, cx).map(|(image, _)| image)
}

/// Như `remote_image` kèm kích thước pixel gốc.
pub fn remote_image_sized(url: &str, cx: &mut App) -> Option<(Arc<Image>, Size<u32>)> {
    lookup(url, cx)
}

/// URL đã tải THẤT BẠI (link hết hạn / bị xoá trên Zalo, không phải ảnh, mất mạng sau mọi lần retry).
/// Ảnh tải xong nhưng không decode/crop được cũng tính là lỗi (xem `crop_failed`).
pub fn is_failed(url: &str, cx: &App) -> bool {
    if url.is_empty() || !is_http(url) {
        return false;
    }
    matches!(cx.try_global::<ImageStore>().and_then(|s| s.entries.get(&jxl_to_jpg(url))), Some(Entry::Failed))
}

fn crop_failed(url: &str, cx: &App) -> bool {
    let url = jxl_to_jpg(url);
    cx.try_global::<ImageStore>()
        .is_some_and(|s| s.crops.iter().any(|((u, _, _), e)| *u == url && matches!(e, CropEntry::Failed)))
}

/// Ô thay thế cho ảnh không tải được: icon ảnh gạch + chú thích (ẩn chữ nếu ô quá nhỏ).
pub fn broken(w: f32, h: f32, radius: f32) -> AnyElement {
    let small = w.min(h) < 90.0;
    div()
        .w(px(w))
        .h(px(h))
        .flex_none()
        .rounded(px(radius))
        .bg(rgb(0x202225))
        .border_1()
        .border_color(rgb(theme::LINE))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .px(px(8.))
        .child(super::icons::icon("image-off", if small { 20.0 } else { 28.0 }, theme::TEXT_MUTED))
        .when(!small, |d| {
            d.child(
                div()
                    .text_size(px(12.))
                    .text_color(rgb(theme::TEXT_MUTED))
                    .text_center()
                    .child("Ảnh đã hết hạn hoặc không tải được"),
            )
        })
        .into_any_element()
}

/// Bỏ một URL khỏi cache (để thử tải lại sau lỗi).
pub fn forget(url: &str, cx: &mut App) {
    if cx.has_global::<ImageStore>() {
        let url = jxl_to_jpg(url);
        let store = cx.global_mut::<ImageStore>();
        store.entries.remove(&url);
        store.crops.retain(|(u, _, _), _| *u != url);
    }
}

/// Chữ cái đầu (viết hoa) của seed — "?" nếu rỗng.
pub fn initial(seed: &str) -> SharedString {
    seed.chars().next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_else(|| "?".into()).into()
}

/// Crop GIỮA ảnh về đúng tỉ lệ w:h rồi thu nhỏ (tối đa 2× cỡ hiển thị, đủ nét cho HiDPI).
/// Trả frame BGRA như GPUI yêu cầu.
fn crop_cover(bytes: &[u8], out_w: u32, out_h: u32) -> Option<Arc<RenderImage>> {
    let decoded = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?.decode().ok()?;
    let (iw, ih) = (decoded.width(), decoded.height());
    if iw == 0 || ih == 0 || out_w == 0 || out_h == 0 {
        return None;
    }
    // Vùng crop lớn nhất có tỉ lệ out_w:out_h, canh giữa.
    let (cw, ch) = if (iw as u64) * (out_h as u64) > (ih as u64) * (out_w as u64) {
        ((ih as u64 * out_w as u64 / out_h as u64).max(1) as u32, ih)
    } else {
        (iw, (iw as u64 * out_h as u64 / out_w as u64).max(1) as u32)
    };
    let cropped = decoded.crop_imm((iw - cw) / 2, (ih - ch) / 2, cw, ch);
    // Không phóng to ảnh nhỏ.
    let (tw, th) = if cw > out_w { (out_w, out_h) } else { (cw, ch) };
    let mut rgba = if (tw, th) == (cw, ch) {
        cropped.to_rgba8()
    } else {
        image::imageops::resize(&cropped.to_rgba8(), tw, th, image::imageops::FilterType::Triangle)
    };
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2); // RGBA → BGRA
    }
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])))
}

/// Ảnh của `url` đã crop giữa để LẤP ĐẦY ô w×h. `ObjectFit::Cover` của GPUI không cắt phần tràn (ảnh
/// khác tỉ lệ sẽ vẽ đè ra ngoài ô), nên phải crop thật. None trong lúc tải/crop hoặc khi lỗi.
fn cropped(url: &str, w: f32, h: f32, cx: &mut App) -> Option<Arc<RenderImage>> {
    let (image, _) = lookup(url, cx)?;
    // Khoá cache: tỉ lệ (lượng tử 1/64) + cỡ (bậc 64px) → kéo splitter không sinh vô số bản crop.
    let bucket = ((w.max(h) * 2.0 / 64.0).ceil().max(1.0) as u32) * 64;
    let (out_w, out_h) = if w >= h {
        (bucket, ((bucket as f32 * h / w / 4.0).round().max(1.0) as u32) * 4)
    } else {
        (((bucket as f32 * w / h / 4.0).round().max(1.0) as u32) * 4, bucket)
    };
    let key = (jxl_to_jpg(url), out_w, out_h);
    match cx.global::<ImageStore>().crops.get(&key) {
        Some(CropEntry::Ready(render)) => return Some(render.clone()),
        Some(_) => return None,
        None => {}
    }
    cx.global_mut::<ImageStore>().crops.insert(key.clone(), CropEntry::Loading);
    let task = cx.background_spawn(async move { crop_cover(&image.bytes, out_w, out_h) });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            let entry = match result {
                Some(render) => CropEntry::Ready(render),
                None => CropEntry::Failed,
            };
            cx.global_mut::<ImageStore>().crops.insert(key, entry);
            cx.refresh_windows();
        })
    })
    .detach();
    None
}

/// Avatar tròn đường kính `size`: ảnh nếu đã tải, không thì chữ cái đầu của `seed` trên nền màu hash.
pub fn avatar(url: &str, seed: &str, size: f32, cx: &mut App) -> AnyElement {
    if let Some(image) = cropped(url, size, size, cx) {
        return img(image).size(px(size)).flex_none().rounded_full().object_fit(ObjectFit::Fill).into_any_element();
    }
    div()
        .size(px(size))
        .flex_none()
        .rounded_full()
        .bg(theme::avatar_color(seed))
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(theme::WHITE))
        .font_weight(gpui::FontWeight::BOLD)
        .text_size(px((size * 0.4).max(11.0)))
        .child(initial(seed))
        .into_any_element()
}

/// Bất kỳ bản crop vuông đã sẵn sàng của `url` (mọi cỡ), lớn nhất trước.
fn any_square_crop(url: &str, cx: &App) -> Option<Arc<RenderImage>> {
    let url = jxl_to_jpg(url);
    cx.try_global::<ImageStore>()?
        .crops
        .iter()
        .filter(|((u, w, h), _)| *u == url && w == h)
        .filter_map(|((_, w, _), e)| match e {
            CropEntry::Ready(render) => Some((*w, render.clone())),
            _ => None,
        })
        .max_by_key(|(w, _)| *w)
        .map(|(_, render)| render)
}

/// Như `avatar` nhưng thử lần lượt nhiều URL (ưu tiên trước), vẽ cái ĐẦU TIÊN đã sẵn sàng. Dùng khi
/// "nâng cấp" avatar (URL nhỏ → URL nét hơn): giữ ảnh cũ trên màn hình cho tới khi ảnh mới tải + crop
/// xong, tránh nháy qua chữ cái fallback. Mọi URL đều được kích hoạt tải nền.
pub fn avatar_any(urls: &[&str], seed: &str, size: f32, cx: &mut App) -> AnyElement {
    let mut ready = None;
    for url in urls.iter().filter(|u| !u.is_empty()) {
        let image = cropped(url, size, size, cx); // gọi cho mọi URL để kích hoạt tải
        if ready.is_none() {
            ready = image;
        }
    }
    // Chưa có bản crop đúng cỡ (đang crop nền) → mượn bản crop VUÔNG cỡ khác của cùng URL (vd avatar
    // 40px trong khung chat) để không nháy chữ cái trong lúc chờ.
    if ready.is_none() {
        ready = urls.iter().filter(|u| !u.is_empty()).find_map(|url| any_square_crop(url, cx));
    }
    match ready {
        Some(image) => img(image).size(px(size)).flex_none().rounded_full().object_fit(ObjectFit::Fill).into_any_element(),
        None => avatar("", seed, size, cx),
    }
}

/// Ảnh LẤP ĐẦY ô w×h (cover + crop giữa), bo góc `radius` — ô lưới album, banner, thumbnail.
/// Chưa tải xong → ô nền tối cùng cỡ.
pub fn cover(url: &str, w: f32, h: f32, radius: f32, cx: &mut App) -> AnyElement {
    match cropped(url, w, h, cx) {
        Some(image) => img(image)
            .w(px(w))
            .h(px(h))
            .flex_none()
            .rounded(px(radius))
            .object_fit(ObjectFit::Fill)
            .into_any_element(),
        None if is_failed(url, cx) || crop_failed(url, cx) => broken(w, h, radius),
        None => div().w(px(w)).h(px(h)).flex_none().rounded(px(radius)).bg(rgb(0x202225)).into_any_element(),
    }
}

/// Như `cover` nhưng chỉ bo 2 góc TRÊN (ảnh đầu thẻ: GPUI không cắt ảnh theo góc bo của khung cha).
pub fn cover_top(url: &str, w: f32, h: f32, radius: f32, cx: &mut App) -> AnyElement {
    match cropped(url, w, h, cx) {
        Some(image) => img(image)
            .w(px(w))
            .h(px(h))
            .flex_none()
            .rounded_t(px(radius))
            .object_fit(ObjectFit::Fill)
            .into_any_element(),
        _ => div().w(px(w)).h(px(h)).flex_none().into_any_element(),
    }
}

/// Id cho `img` của ảnh có thể ĐỘNG: gắn id của phần tử với id của chính ảnh đang vẽ. GPUI giữ số thứ tự khung hình
/// theo id phần tử và không kiểm lại khi ảnh đổi — ảnh động nhường chỗ cho ảnh ít khung hơn dưới cùng một id (vd rời
/// chuột khỏi sticker trong bảng chọn) thì nó đọc quá số khung và cả app sập.
pub fn frame_id(id: impl Into<ElementId>, image_id: u64) -> ElementId {
    (id.into(), image_id.to_string()).into()
}

/// Ảnh GIỮ TỈ LỆ vừa trong ô w×h (sticker, QR…), không nền. Chưa tải xong → ô trống cùng cỡ.
pub fn contain(url: &str, w: f32, h: f32, cx: &mut App) -> AnyElement {
    match remote_image(url, cx) {
        Some(image) => {
            img(image).w(px(w)).h(px(h)).flex_none().object_fit(ObjectFit::Contain).into_any_element()
        }
        None => div().w(px(w)).h(px(h)).flex_none().into_any_element(),
    }
}

/// Kích thước hiển thị của ảnh gốc `size` khi scale GIỮ TỈ LỆ vừa trong max_w×max_h (không phóng to).
pub fn fit_size(size: Size<u32>, max_w: f32, max_h: f32) -> (f32, f32) {
    if size.width == 0 || size.height == 0 {
        return (max_w.min(240.0), max_h.min(180.0));
    }
    let (w, h) = (size.width as f32, size.height as f32);
    let s = (max_w / w).min(max_h / h).min(1.0);
    ((w * s).round().max(1.0), (h * s).round().max(1.0))
}

/// Ảnh trong hội thoại kiểu Discord: scale giữ tỉ lệ vừa max_w×max_h (không phóng to quá ảnh gốc),
/// CHIỀU CAO ĐỘNG theo tỉ lệ, bo góc `radius`. Chưa tải xong → khung giữ chỗ.
pub fn photo(url: &str, max_w: f32, max_h: f32, radius: f32, cx: &mut App) -> AnyElement {
    match remote_image_sized(url, cx) {
        Some((image, size)) => {
            let (w, h) = fit_size(size, max_w, max_h);
            img(image).w(px(w)).h(px(h)).flex_none().rounded(px(radius)).object_fit(ObjectFit::Cover).into_any_element()
        }
        None if is_failed(url, cx) => broken(max_w.min(240.0), max_h.min(160.0), radius),
        None => div()
            .w(px(max_w.min(240.0)))
            .h(px(max_h.min(160.0)))
            .flex_none()
            .rounded(px(radius))
            .bg(rgb(theme::BG_SIDEBAR))
            .into_any_element(),
    }
}

