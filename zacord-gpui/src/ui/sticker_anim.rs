// SPDX-License-Identifier: GPL-3.0-or-later
//
// Sticker ĐỘNG của Zalo. Zalo không phát GIF/WebP mà một "sprite": ảnh PNG nằm ngang gồm N khung
// vuông nối nhau (N = rộng / cao), mỗi khung hiện `duration` ms rồi lặp lại (app chính dịch
// background-position). Ở đây cắt sprite thành các khung của một `RenderImage` nhiều frame — GPUI tự
// chạy khung hình cho `img` có id, đúng nhịp từng khung nên chuyển động mượt.
//
//   sticker_anim::sticker(id, &info, size, cx)   sticker (động nếu có sprite, không thì ảnh tĩnh)

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{AnyElement, App, ElementId, Global, ObjectFit, RenderImage, img, prelude::*, px};

use crate::bridge::{StickerInfo, fetch_bytes};
use crate::ui::images;

enum Entry {
    Loading,
    Ready(Arc<RenderImage>),
    /// Không tải/giải mã được, hoặc sprite chỉ có 1 khung → dùng ảnh tĩnh.
    Static,
}

#[derive(Default)]
struct SpriteStore(HashMap<String, Entry>);

impl Global for SpriteStore {}

/// Cắt sprite ngang thành các khung vuông (BGRA như GPUI cần), mỗi khung trễ `frame_ms`.
fn decode_sprite(bytes: &[u8], frame_ms: u32) -> Option<RenderImage> {
    let strip = image::load_from_memory(bytes).ok()?.into_rgba8();
    let (width, side) = strip.dimensions();
    if side == 0 || width < side * 2 {
        return None;
    }
    let delay = image::Delay::from_saturating_duration(Duration::from_millis(frame_ms as u64));
    let frames: Vec<image::Frame> = (0..width / side)
        .map(|ix| {
            let mut frame = image::imageops::crop_imm(&strip, ix * side, 0, side, side).to_image();
            for pixel in frame.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            image::Frame::from_parts(frame, 0, 0, delay)
        })
        .collect();
    Some(RenderImage::new(frames))
}

fn animated(info: &StickerInfo, cx: &mut App) -> Option<Arc<RenderImage>> {
    if info.frame_ms == 0 || !info.sprite_url.starts_with("http") {
        return None;
    }
    if !cx.has_global::<SpriteStore>() {
        cx.set_global(SpriteStore::default());
    }
    match cx.global::<SpriteStore>().0.get(&info.sprite_url) {
        Some(Entry::Ready(image)) => return Some(image.clone()),
        Some(_) => return None,
        None => {}
    }
    let url = info.sprite_url.clone();
    let frame_ms = info.frame_ms;
    cx.global_mut::<SpriteStore>().0.insert(url.clone(), Entry::Loading);
    let fetch_url = url.clone();
    let task = cx.background_spawn(async move { decode_sprite(&fetch_bytes(&fetch_url, 3)?, frame_ms) });
    cx.spawn(async move |cx| {
        let entry = match task.await {
            Some(image) => Entry::Ready(Arc::new(image)),
            None => Entry::Static,
        };
        cx.update(|cx| {
            cx.global_mut::<SpriteStore>().0.insert(url, entry);
            cx.refresh_windows();
        })
    })
    .detach();
    None
}

/// Sticker cỡ `size` px: chạy hoạt ảnh nếu là sticker động (sprite đã tải), không thì ảnh tĩnh.
/// `id` phải duy nhất trong view — GPUI giữ trạng thái khung hình theo id.
pub fn sticker(id: impl Into<ElementId>, info: &StickerInfo, size: f32, cx: &mut App) -> AnyElement {
    match animated(info, cx) {
        Some(image) => {
            img(image).id(id).size(px(size)).flex_none().object_fit(ObjectFit::Contain).into_any_element()
        }
        None => images::contain(&info.url, size, size, cx),
    }
}
