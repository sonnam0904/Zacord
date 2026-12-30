// SPDX-License-Identifier: GPL-3.0-or-later
//
// Sticker ĐỘNG của Zalo. Zalo không phát GIF/WebP mà một "sprite": ảnh PNG nằm ngang gồm N khung
// vuông nối nhau (N = rộng / cao), mỗi khung hiện `duration` ms rồi lặp lại (app chính dịch
// background-position). Ở đây cắt sprite thành các khung của một `RenderImage` nhiều frame — GPUI tự
// chạy khung hình cho `img` có id, đúng nhịp từng khung nên chuyển động mượt.
//
// Sticker động của Telegram / Lotus là tệp .tgs (Lottie nén gzip, vẽ bằng `tlottie`) hoặc .webm (VP9 nền trong
// suốt, giải mã bằng mpv đi kèm app) → cũng dựng thành `RenderImage` nhiều frame, giữ trong bộ nhớ có giới hạn.
//
//   sticker_anim::sticker(id, &info, size, cx)   sticker (động nếu có sprite, không thì ảnh tĩnh)

use std::collections::HashMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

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

/// Cạnh (px) của khung hình đã vẽ = cỡ sticker trong khung chat.
pub const SIDE: u32 = 160;
const MAX_FRAMES: u32 = 180;
/// Tổng bộ nhớ cho các sticker động; vượt thì bỏ những cái không còn hiện trên màn hình, cũ nhất trước.
const MOTION_BUDGET: usize = 128 * 1024 * 1024;
const MOTION_IDLE: Duration = Duration::from_secs(5);

enum Motion {
    Loading,
    Ready { image: Arc<RenderImage>, bytes: usize, used: Instant },
    /// Không đọc được → hiện ảnh tĩnh.
    Failed,
}

#[derive(Default)]
struct MotionStore(HashMap<String, Motion>);

impl Global for MotionStore {}

type Frames = Vec<image::Frame>;

/// Tệp hoạt ảnh → các khung BGRA. Nhận dạng theo nội dung (Lotus không cho biết chắc kiểu tệp).
fn decode_motion(bytes: &[u8]) -> Option<Frames> {
    let frames = if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut json = Vec::new();
        flate2::read::GzDecoder::new(bytes).take(16 << 20).read_to_end(&mut json).ok()?;
        lottie_frames(&json)?
    } else if bytes.trim_ascii_start().starts_with(b"{") {
        lottie_frames(bytes)?
    } else if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        webm_frames(bytes)?
    } else {
        return None;
    };
    (!frames.is_empty()).then_some(frames)
}

fn lottie_frames(json: &[u8]) -> Option<Frames> {
    let options = tlottie::ParseOptions { channel_order: tlottie::ChannelOrder::Bgra, ..Default::default() };
    let composition = tlottie::Composition::parse_with_options(json, &tlottie::Limits::default(), &options).ok()?;
    let fps = if composition.frame_rate.is_finite() { composition.frame_rate.clamp(1.0, 120.0) } else { 30.0 };
    let count = composition.frame_count().max(1);
    // Tối đa 30 khung / giây: đủ mượt, đỡ một nửa bộ nhớ so với 60.
    let step = ((fps / 30.0).round() as u32).max(1).max(count.div_ceil(MAX_FRAMES));
    let delay = Duration::from_secs_f32(step as f32 / fps);
    let mut renderer = tlottie::CPURenderer::new(composition);
    let mut pixels = vec![0u32; (SIDE * SIDE) as usize];
    let mut out = Vec::new();
    for ix in (0..count).step_by(step as usize) {
        renderer.render(ix as f32, &mut pixels, SIDE, SIDE, Default::default()).ok()?;
        out.push(frame(pixels.iter().flat_map(|p| p.to_le_bytes()).collect(), delay)?);
    }
    Some(out)
}

/// mpv đọc tệp từ stdin, trả các khung BGRA thô qua stdout. `libvpx-vp9` vì bộ giải mã VP9 mặc định bỏ kênh trong suốt.
fn webm_frames(bytes: &[u8]) -> Option<Frames> {
    const FPS: u32 = 25;
    let filter = format!(
        "--vf=lavfi=[fps={FPS},scale={SIDE}:{SIDE}:force_original_aspect_ratio=decrease,format=bgra,pad={SIDE}:{SIDE}:-1:-1:color=black@0]"
    );
    let mut command = Command::new(super::file_viewer::find_executable("mpv")?);
    command
        .args(["--no-config", "--really-quiet", "--no-audio", "--vd=libvpx-vp9", &filter, "--ovc=rawvideo", "--of=rawvideo", "--o=-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = crate::platform::no_console(&mut command).spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let input = bytes.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let size = (SIDE * SIDE * 4) as usize;
    let mut raw = Vec::new();
    let read = child.stdout.take()?.take((size * MAX_FRAMES as usize) as u64).read_to_end(&mut raw);
    let _ = child.kill();
    let _ = child.wait();
    let _ = writer.join();
    read.ok()?;
    raw.chunks_exact(size).map(|f| frame(f.to_vec(), Duration::from_millis(1000 / FPS as u64))).collect()
}

/// `pixels`: BGRA, màu đã nhân sẵn độ trong suốt → GPUI cần màu gốc.
fn frame(mut pixels: Vec<u8>, delay: Duration) -> Option<image::Frame> {
    for p in pixels.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = (*c as u32 * 255 / a).min(255) as u8;
            }
        }
    }
    let buffer = image::RgbaImage::from_raw(SIDE, SIDE, pixels)?;
    Some(image::Frame::from_parts(buffer, 0, 0, image::Delay::from_saturating_duration(delay)))
}

fn motion(url: &str, cx: &mut App) -> Option<Arc<RenderImage>> {
    if !url.starts_with("http") {
        return None;
    }
    if !cx.has_global::<MotionStore>() {
        cx.set_global(MotionStore::default());
    }
    match cx.global_mut::<MotionStore>().0.get_mut(url) {
        Some(Motion::Ready { image, used, .. }) => {
            *used = Instant::now();
            return Some(image.clone());
        }
        Some(_) => return None,
        None => {}
    }
    let url = url.to_string();
    cx.global_mut::<MotionStore>().0.insert(url.clone(), Motion::Loading);
    let fetch_url = url.clone();
    let task = cx.background_spawn(async move {
        let bytes = fetch_bytes(&fetch_url, 2)?;
        // Tệp do người khác gửi: thư viện vẽ có lỗi thì chỉ mất hoạt ảnh.
        let frames = std::panic::catch_unwind(|| decode_motion(&bytes)).ok().flatten();
        if frames.is_none() {
            log::info!("sticker động không đọc được ({} byte, đầu tệp {:02x?})", bytes.len(), &bytes[..bytes.len().min(4)]);
        }
        frames
    });
    cx.spawn(async move |cx| {
        let entry = match task.await {
            Some(frames) => {
                let bytes = frames.len() * (SIDE * SIDE * 4) as usize;
                Motion::Ready { image: Arc::new(RenderImage::new(frames)), bytes, used: Instant::now() }
            }
            None => Motion::Failed,
        };
        cx.update(|cx| {
            cx.global_mut::<MotionStore>().0.insert(url, entry);
            for image in evict(&mut cx.global_mut::<MotionStore>().0, Instant::now()) {
                cx.drop_image(image, None);
            }
            cx.refresh_windows();
        })
    })
    .detach();
    None
}

/// Bỏ bớt sticker lâu không vẽ tới khi vừa `MOTION_BUDGET` → các ảnh cần gỡ khỏi card đồ hoạ.
fn evict(store: &mut HashMap<String, Motion>, now: Instant) -> Vec<Arc<RenderImage>> {
    let mut total = 0;
    let mut idle = Vec::new();
    for (url, motion) in store.iter() {
        if let Motion::Ready { bytes, used, .. } = motion {
            total += bytes;
            if now.duration_since(*used) > MOTION_IDLE {
                idle.push((*used, url.clone(), *bytes));
            }
        }
    }
    idle.sort();
    let mut out = Vec::new();
    for (_, url, bytes) in idle {
        if total <= MOTION_BUDGET {
            break;
        }
        total -= bytes;
        if let Some(Motion::Ready { image, .. }) = store.remove(&url) {
            out.push(image);
        }
    }
    out
}

/// Sticker cỡ `size` px: chạy hoạt ảnh nếu là sticker động (sprite đã tải), không thì ảnh tĩnh.
/// `id` phải duy nhất trong view — GPUI giữ trạng thái khung hình theo id (xem `images::frame_id`).
pub fn sticker(id: impl Into<ElementId>, info: &StickerInfo, size: f32, cx: &mut App) -> AnyElement {
    let moving = if info.anim_url.is_empty() { animated(info, cx) } else { motion(&info.anim_url, cx) };
    if let Some(image) = moving {
        let id = images::frame_id(id, image.id.0 as u64);
        return img(image).id(id).size(px(size)).flex_none().object_fit(ObjectFit::Contain).into_any_element();
    }
    // Ảnh WebP / GIF có thể tự động (Lotus) → cần id để GPUI chạy khung hình.
    match images::remote_image(&info.url, cx) {
        Some(image) => {
            let id = images::frame_id(id, image.id());
            img(image).id(id).size(px(size)).flex_none().object_fit(ObjectFit::Contain).into_any_element()
        }
        None => images::contain(&info.url, size, size, cx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hình vuông đỏ đặc, 60 khung ở 60 khung / giây.
    const LOTTIE: &str = r#"{"v":"5.5.2","fr":60,"ip":0,"op":60,"w":512,"h":512,"layers":[{"ty":4,"ip":0,"op":60,"st":0,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":1,"k":[{"t":0,"s":[128,256],"i":{"x":[1],"y":[1]},"o":{"x":[0],"y":[0]}},{"t":59,"s":[384,256]}]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]}},"shapes":[{"ty":"gr","it":[{"ty":"rc","p":{"a":0,"k":[0,0]},"s":{"a":0,"k":[200,200]},"r":{"a":0,"k":0}},{"ty":"fl","c":{"a":0,"k":[1,0,0,1]},"o":{"a":0,"k":100}},{"ty":"tr","p":{"a":0,"k":[0,0]},"a":{"a":0,"k":[0,0]},"s":{"a":0,"k":[100,100]},"r":{"a":0,"k":0},"o":{"a":0,"k":100}}]}]}]}"#;

    #[test]
    fn tgs_becomes_moving_frames() {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(LOTTIE.as_bytes()).unwrap();
        let frames = decode_motion(&gz.finish().unwrap()).unwrap();
        assert_eq!(frames.len(), 30, "60 khung/giây → 30");
        let at = |ix: usize, x: u32| frames[ix].buffer().get_pixel(x, SIDE / 2).0;
        // BGRA: đỏ = [0, 0, 255, 255]; hình chạy từ trái sang phải.
        assert_eq!((at(0, 40), at(0, 120)), ([0, 0, 255, 255], [0, 0, 0, 0]));
        assert_eq!((at(29, 40), at(29, 120)), ([0, 0, 0, 0], [0, 0, 255, 255]));
        assert!(decode_motion(b"khong phai sticker").is_none() && decode_motion(&[0x1f, 0x8b, 1]).is_none());
    }

    #[test]
    fn straight_alpha() {
        let mut pixels = vec![0u8; (SIDE * SIDE * 4) as usize];
        pixels[..4].copy_from_slice(&[0, 64, 128, 128]);
        assert_eq!(frame(pixels, Duration::ZERO).unwrap().buffer().get_pixel(0, 0).0, [0, 127, 255, 128]);
    }

    /// Dev: ZACORD_STICKER_FILES=a.tgs,b.webm cargo test real_stickers -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_stickers() {
        for path in std::env::var("ZACORD_STICKER_FILES").unwrap().split(',') {
            let started = Instant::now();
            let frames = decode_motion(&std::fs::read(path).unwrap());
            let count = frames.as_ref().map(Vec::len);
            println!("{path}: {count:?} khung, {:?}", started.elapsed());
            if let (Ok(dir), Some(frames)) = (std::env::var("ZACORD_STICKER_OUT"), frames) {
                let name = std::path::Path::new(path).file_stem().unwrap().to_string_lossy().into_owned();
                std::fs::write(format!("{dir}/{name}.bgra"), frames[frames.len() / 2].buffer().as_raw()).unwrap();
            }
        }
    }
}
