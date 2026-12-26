// SPDX-License-Identifier: GPL-3.0-or-later
//
// Chuẩn bị ảnh / tệp để gửi và đẩy nội dung lên CDN của Lotus. Phần RPC (xin URL, gửi tin) ở bridge.rs.
//
// Trình tự của client chính thức (Storage::Uploader trong bản Linux 3.9.8, docs/RE-LotusChat.md mục 10):
//   ≤ 5 MB : upload.startUploadFile → upload.tokenCdn {presign_url…}      → PUT cả tệp
//   > 5 MB : upload.startUploadFileMultiPart → upload.tokenMultiPart {tokens[]} → PUT từng phần, giữ ETag
//   rồi messages.sendMedia với inputMediaPhotoCdn (ảnh) / inputMediaUploadDocumentCDN (tệp).

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use serde_json::Value;

/// Tệp lớn hơn mức này phải tải nhiều phần (hằng `0x500000` trong `Uploader::sendNext`).
pub const SINGLE_MAX: u64 = 0x50_0000;
/// `file_size` trong TL là int 32 bit.
const FILE_MAX: u64 = i32::MAX as u64;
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
    /// Ảnh động dạng MP4 không tiếng (kho ảnh động của Telegram).
    Animation { w: i32, h: i32 },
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
    /// Tên dùng trên CDN: client chính thức bỏ khoảng trắng và `#`; bỏ thêm các ký tự có nghĩa trong URL.
    pub fn cdn_name(&self) -> String {
        self.name.chars().map(|c| if c.is_whitespace() || c.is_control() || "#?%&+/\\\"'<>".contains(c) { '_' } else { c }).collect()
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

fn mime_of(name: &str) -> &'static str {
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

/// Lỗi HTTP không kèm URL (URL ký sẵn là thông tin nhạy cảm, không đưa ra log / GUI).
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
            Ok((bytes, Media::Photo { w, h })) if bytes.len() as u64 <= SINGLE_MAX => {
                let stem = name.rsplit_once('.').map(|(s, _)| s).filter(|s| !s.is_empty()).unwrap_or(name);
                out.name = format!("{stem}.jpg");
                out.size = bytes.len() as u64;
                out.body = Body::Bytes(bytes);
                out.mime = "image/jpeg";
                out.media = Media::Photo { w, h };
            }
            Ok((_, Media::Photo { w, h })) => out.media = Media::ImageFile { w, h },
            Ok((_, media)) => out.media = media,
            Err(e) => eprintln!("lotus: không đọc được ảnh, gửi dạng tệp: {e}"),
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
    if format == Some(ImageFormat::Jpeg) && upright && w.max(h) <= PHOTO_SIDE && raw.len() as u64 <= SINGLE_MAX {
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

/// Đếm byte đã đọc (= đã đẩy lên mạng) để báo tiến độ.
struct Counting<'a, R> {
    inner: R,
    on_read: &'a mut dyn FnMut(u64),
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        (self.on_read)(n as u64);
        Ok(n)
    }
}

/// PUT đoạn [`offset`, `offset + len`) của nội dung lên URL ký sẵn → ETag máy chủ trả về.
pub fn put(url: &str, body: &Body, offset: u64, len: u64, mime: &str, on_sent: &mut dyn FnMut(u64)) -> Result<String, String> {
    let reader: Box<dyn Read> = match body {
        Body::Bytes(b) => Box::new(&b[offset as usize..(offset + len) as usize]),
        Body::File(p) => {
            let mut f = File::open(p).map_err(|e| format!("không đọc được tệp: {e}"))?;
            f.seek(SeekFrom::Start(offset)).map_err(|e| format!("không đọc được tệp: {e}"))?;
            Box::new(f.take(len))
        }
    };
    let resp = agent()
        .put(url)
        .set("Content-Type", mime)
        .set("Content-Length", &len.to_string()) // có độ dài → không gửi kiểu chunked (URL ký sẵn không nhận)
        .send(Counting { inner: reader, on_read: on_sent })
        .map_err(|e| format!("tải lên CDN Lotus lỗi: {}", http_err(e)))?;
    Ok(resp.header("ETag").unwrap_or("").to_string())
}

/// Chia `size` byte thành `total` phần cỡ `part` (phần cuối là phần dư): [(offset, len)].
/// Số phần phải khớp số URL máy chủ cấp, lệch thì chia đều theo số URL.
pub fn split_parts(size: u64, part: u64, total: u64) -> Vec<(u64, u64)> {
    let part = if part > 0 && size.div_ceil(part) == total { part } else { size.div_ceil(total.max(1)) };
    (0..size.div_ceil(part)).map(|i| (i * part, part.min(size - i * part))).collect()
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

        let big = encode(DynamicImage::new_rgb8(5120, 100), ImageFormat::Png);
        assert_eq!(to_photo(big).unwrap().1, Media::Photo { w: 2560, h: 50 });
    }

    #[test]
    fn sources_names_and_parts() {
        assert_eq!(source(&json!("/tmp/a b.png")), Some(("/tmp/a b.png".into(), "a b.png".into())));
        assert_eq!(source(&json!("https://c/x/y.pdf?t=1")).unwrap().1, "y.pdf");
        assert_eq!(source(&json!({"url": "https://c/x", "name": "Bảng.xlsx"})).unwrap().1, "Bảng.xlsx");
        assert_eq!(source(&json!("")), None);
        assert_eq!(split_parts(12, 5, 3), vec![(0, 5), (5, 5), (10, 2)]);
        assert_eq!(split_parts(12, 100, 3), vec![(0, 4), (4, 4), (8, 4)]);
    }

    /// Máy chủ HTTP giả: kiểm tra PUT gửi đúng độ dài, đúng đoạn, và trả ETag nguyên văn.
    #[test]
    fn put_sends_exact_range_and_returns_etag() {
        use std::io::Write;
        let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/k?sig=1", srv.local_addr().unwrap());
        let t = std::thread::spawn(move || {
            let (mut s, _) = srv.accept().unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while !got.ends_with(b"\r\n\r\n3456") {
                let n = s.read(&mut buf).unwrap();
                assert!(n > 0, "thiếu nội dung: {}", String::from_utf8_lossy(&got));
                got.extend_from_slice(&buf[..n]);
            }
            s.write_all(b"HTTP/1.1 200 OK\r\nETag: \"abc\"\r\nContent-Length: 0\r\n\r\n").unwrap();
            String::from_utf8(got).unwrap().to_lowercase()
        });
        let mut sent = 0;
        let etag = put(&url, &Body::Bytes(b"0123456789".to_vec()), 3, 4, "image/jpeg", &mut |n| sent += n).unwrap();
        let req = t.join().unwrap();
        assert_eq!((etag.as_str(), sent), ("\"abc\"", 4));
        assert!(req.starts_with("put /k?sig=1") && req.contains("content-length: 4") && !req.contains("chunked"));
        assert!(req.contains("content-type: image/jpeg"));
    }
}
