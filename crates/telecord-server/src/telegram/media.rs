// SPDX-License-Identifier: GPL-3.0-or-later
//
// Tệp gửi đi: đọc nguồn (đường dẫn cục bộ / URL) và chọn cách gửi — ảnh (JPEG, Telegram tự tạo các cỡ thu
// nhỏ) hay tệp nguyên bản. Phần đẩy lên máy chủ (upload.saveFilePart) và tải về (upload.getFile) ở bridge.rs.
// Phần chuẩn bị ảnh dùng chung cách làm với locord-server (Lotus Chat).

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use serde_json::Value;

/// Ảnh gửi dạng ảnh tối đa 10 MB (giới hạn của Telegram); lớn hơn gửi dạng tệp.
pub const PHOTO_MAX: u64 = 10 << 20;
/// Tệp tối đa 2 GB (tài khoản thường).
const FILE_MAX: u64 = 2000 << 20;
/// Cỡ một phần khi tải lên (upload.saveFilePart): 512 KB — bội của 1 KB, 524 288 chia hết cho nó.
pub const PART_SIZE: u64 = 512 << 10;
/// Tệp lớn hơn mức này phải dùng upload.saveBigFilePart.
pub const BIG_FILE: u64 = 10 << 20;
/// Cạnh dài tối đa của ảnh gửi dạng ảnh; lớn hơn thì thu nhỏ.
const PHOTO_SIDE: u32 = 2560;
/// Tệp ảnh nặng hơn mức này gửi nguyên bản dạng tệp, không nén.
const PHOTO_SRC_MAX: u64 = 40 << 20;

pub enum Body {
    Bytes(Vec<u8>),
    File(PathBuf),
}

/// Kiểu gửi: ảnh (JPEG) hay tệp, kèm kích thước khi biết.
#[derive(Debug, PartialEq)]
pub enum Media {
    Photo { w: i32, h: i32 },
    Gif { w: i32, h: i32 },
    ImageFile { w: i32, h: i32 },
    File,
}

pub struct Outgoing {
    pub body: Body,
    pub size: u64,
    pub name: String, // tên hiển thị
    pub mime: &'static str,
    pub media: Media,
}

impl Outgoing {
    /// Số phần khi tải lên.
    pub fn parts(&self) -> u64 {
        self.size.div_ceil(PART_SIZE)
    }

    /// Đọc phần thứ `ix` (từ 0).
    pub fn part(&self, ix: u64) -> Result<Vec<u8>, String> {
        let (offset, len) = (ix * PART_SIZE, PART_SIZE.min(self.size - ix * PART_SIZE));
        match &self.body {
            Body::Bytes(b) => Ok(b[offset as usize..(offset + len) as usize].to_vec()),
            Body::File(p) => {
                let mut f = File::open(p).map_err(|e| format!("không đọc được tệp: {e}"))?;
                f.seek(SeekFrom::Start(offset)).map_err(|e| format!("không đọc được tệp: {e}"))?;
                let mut buf = vec![0u8; len as usize];
                f.read_exact(&mut buf).map_err(|e| format!("không đọc được tệp: {e}"))?;
                Ok(buf)
            }
        }
    }
}

/// Phần tử của `attachments`: chuỗi (đường dẫn / URL) hoặc {url, name}.
pub fn source(v: &Value) -> Option<(String, String)> {
    let (src, name) = match v {
        Value::String(s) => (s.as_str(), ""),
        _ => (v["url"].as_str()?, v["name"].as_str().unwrap_or("")),
    };
    let src = src.trim();
    if src.is_empty() {
        return None;
    }
    let name = if name.is_empty() {
        let path = if is_url(src) { src.split(['?', '#']).next().unwrap_or(src) } else { src };
        path.rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).unwrap_or("tep").to_string()
    } else {
        name.to_string()
    };
    Some((src.to_string(), name))
}

fn is_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

pub fn mime_of(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "doc" => "application/msword",
        "xls" => "application/vnd.ms-excel",
        "ppt" => "application/vnd.ms-powerpoint",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(90))
        .timeout_write(Duration::from_secs(90))
        .build()
}

/// Lỗi HTTP không kèm URL (URL có thể chứa token, không đưa ra log / GUI).
fn http_err(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, r) => {
            let body = r.into_string().unwrap_or_default();
            format!("HTTP {code} {}", body.chars().take(200).collect::<String>())
        }
        ureq::Error::Transport(t) => format!("{} {}", t.kind(), t.message().unwrap_or("")),
    }
}

/// Đọc nguồn (đường dẫn cục bộ hoặc URL) và chọn cách gửi.
pub fn prepare(src: &str, name: &str) -> Result<Outgoing, String> {
    let (body, size) = if is_url(src) {
        let resp = agent().get(src).call().map_err(|e| format!("không tải được tệp nguồn: {}", http_err(e)))?;
        let mut buf = Vec::new();
        resp.into_reader().take(512 << 20).read_to_end(&mut buf).map_err(|e| format!("không tải được tệp nguồn: {e}"))?;
        let n = buf.len() as u64;
        (Body::Bytes(buf), n)
    } else {
        let path = Path::new(src.strip_prefix("file://").unwrap_or(src));
        let meta = std::fs::metadata(path).map_err(|e| format!("không đọc được tệp: {e}"))?;
        if !meta.is_file() {
            return Err("không phải là tệp".into());
        }
        (Body::File(path.to_path_buf()), meta.len())
    };
    if size == 0 {
        return Err("tệp rỗng".into());
    }
    if size > FILE_MAX {
        return Err("tệp quá lớn (tối đa 2 GB)".into());
    }
    let mime = mime_of(name);
    let mut out = Outgoing { body, size, name: name.to_string(), mime, media: Media::File };
    if mime.starts_with("image/") && size <= PHOTO_SRC_MAX {
        let raw = match &out.body {
            Body::Bytes(b) => b.clone(),
            Body::File(p) => std::fs::read(p).map_err(|e| format!("không đọc được tệp: {e}"))?,
        };
        // Ảnh hỏng / định dạng lạ → vẫn gửi được dạng tệp thường.
        match to_photo(raw) {
            Ok((bytes, Media::Photo { w, h })) if bytes.len() as u64 <= PHOTO_MAX => {
                let stem = name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(name);
                out.name = format!("{stem}.jpg");
                out.size = bytes.len() as u64;
                out.body = Body::Bytes(bytes);
                out.mime = "image/jpeg";
                out.media = Media::Photo { w, h };
            }
            Ok((_, Media::Photo { w, h })) => out.media = Media::ImageFile { w, h },
            Ok((_, media)) => out.media = media,
            Err(e) => eprintln!("telegram: không đọc được ảnh, gửi dạng tệp: {e}"),
        }
    }
    Ok(out)
}

/// Ảnh → JPEG đã xoay đúng chiều. JPEG vừa cỡ giữ nguyên byte gốc. GIF không đổi (trả `Media::Gif`).
fn to_photo(raw: Vec<u8>) -> Result<(Vec<u8>, Media), image::ImageError> {
    let reader = ImageReader::new(Cursor::new(&raw)).with_guessed_format()?;
    let format = reader.format();
    let mut dec = reader.into_decoder()?;
    let (w, h) = dec.dimensions();
    if format == Some(ImageFormat::Gif) {
        drop(dec);
        return Ok((raw, Media::Gif { w: w as i32, h: h as i32 }));
    }
    let orientation = dec.orientation()?;
    let upright = orientation == image::metadata::Orientation::NoTransforms;
    if format == Some(ImageFormat::Jpeg) && upright && w.max(h) <= PHOTO_SIDE && raw.len() as u64 <= PHOTO_MAX {
        drop(dec);
        return Ok((raw, Media::Photo { w: w as i32, h: h as i32 }));
    }
    let mut img = DynamicImage::from_decoder(dec)?;
    img.apply_orientation(orientation);
    if img.width().max(img.height()) > PHOTO_SIDE {
        img = img.resize(PHOTO_SIDE, PHOTO_SIDE, image::imageops::FilterType::CatmullRom);
    }
    // JPEG không có kênh trong suốt → trộn lên nền trắng.
    let rgb = if img.color().has_alpha() {
        let rgba = img.to_rgba8();
        image::RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            let mix = |c: u8| ((c as u32 * a as u32 + 255 * (255 - a as u32) + 127) / 255) as u8;
            image::Rgb([mix(r), mix(g), mix(b)])
        })
    } else {
        img.to_rgb8()
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90).encode_image(&rgb)?;
    Ok((out, Media::Photo { w: rgb.width() as i32, h: rgb.height() as i32 }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn encode(img: DynamicImage, f: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        img.write_to(&mut out, f).unwrap();
        out.into_inner()
    }

    #[test]
    fn png_becomes_jpeg_on_white_and_jpeg_is_kept() {
        let clear = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(40, 20, image::Rgba([0, 0, 0, 0])));
        let (jpg, media) = to_photo(encode(clear, ImageFormat::Png)).unwrap();
        assert_eq!(media, Media::Photo { w: 40, h: 20 });
        let back = image::load_from_memory_with_format(&jpg, ImageFormat::Jpeg).unwrap().to_rgb8();
        assert!(back.get_pixel(5, 5).0.iter().all(|&c| c > 250));

        let raw = encode(DynamicImage::new_rgb8(30, 10), ImageFormat::Jpeg);
        assert_eq!(to_photo(raw.clone()).unwrap(), (raw, Media::Photo { w: 30, h: 10 }));
    }

    #[test]
    fn sources_names_and_parts() {
        assert_eq!(source(&json!("/tmp/a b.png")), Some(("/tmp/a b.png".into(), "a b.png".into())));
        assert_eq!(source(&json!("https://c/x/y.pdf?t=1")).unwrap().1, "y.pdf");
        assert_eq!(source(&json!({"url": "https://c/x", "name": "Bảng.xlsx"})).unwrap().1, "Bảng.xlsx");
        assert_eq!(source(&json!("")), None);

        let size = PART_SIZE * 2 + 5;
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        let path = std::env::temp_dir().join(format!("telecord-part-test-{}", std::process::id()));
        std::fs::write(&path, &data).unwrap();
        for body in [Body::Bytes(data.clone()), Body::File(path.clone())] {
            let o = Outgoing { body, size, name: "a.bin".into(), mime: "application/octet-stream", media: Media::File };
            assert_eq!(o.parts(), 3);
            assert_eq!(o.part(1).unwrap(), data[PART_SIZE as usize..2 * PART_SIZE as usize]);
            assert_eq!(o.part(2).unwrap(), data[2 * PART_SIZE as usize..]);
        }
        let _ = std::fs::remove_file(path);
    }
}
