//! Giải mã container backup "ZDB4.0" của Zalo — port of `src/sync/zdb4.ts`.
//!
//! Định dạng (RE từ native `process_zdb4_v2`, đã verify):
//!   - Cả file (trừ 4 byte trailer nếu lệch) = MỘT khối AES-256-CBC: IV = 16 byte 0, chunk 64 KiB,
//!     no padding, IV KHÔNG chaining giữa chunk. Key = 32 ký tự ĐẦU của keyString VIẾT HOA.
//!   - Chọn vùng AES: nếu len%16==0 → [0,len]; nếu (len-4)%16==0 → thử [4,len-4] rồi [0,len-4];
//!     nhận vùng mà sau giải mã bắt đầu bằng "ZDB4.0".
//!   - Sau giải mã: header 18 byte = "ZDB4"+".0"+"M4.0"+reserved + count uint32 BE @14.
//!   - File-table: `count` entry, mỗi entry = [nameLen uint32 BE][name bytes][dataLen uint32 BE].
//!   - Sau bảng: MỘT stream `.xz` (nối tất cả file). Giải nén 1 lần rồi cắt theo thứ tự dataLen.

use std::io::Read;

use crate::errors::{Error, Result};
use crate::sync::crypto::{aes_decrypt_no_pad, derive_aes_key};

/// Một file trong container (đã giải nén; file `.db` bắt đầu bằng "SQLite format 3").
#[derive(Debug, Clone)]
pub struct Zdb4Entry {
    /// Tên file (vd "<convId>.db", "<convId>.db-wal", "group_<id>.db").
    pub name: String,
    /// Nội dung file đã giải nén.
    pub data: Vec<u8>,
}

/// Một mục trong file-table (tên + kích thước sau giải nén).
#[derive(Debug, Clone)]
pub struct Zdb4TableEntry {
    pub name: String,
    pub data_len: usize,
}

/// Kết quả parse container ZDB4.0 (AES xong, chưa giải nén).
#[derive(Debug, Clone)]
pub struct Zdb4Parsed {
    /// Toàn bộ buffer đã AES-decrypt (header + table + stream xz).
    pub dec: Vec<u8>,
    /// Danh sách file + kích thước sau giải nén, theo thứ tự trong stream.
    pub entries: Vec<Zdb4TableEntry>,
    /// Offset bắt đầu stream .xz trong `dec`.
    pub xz_start: usize,
    /// Offset kết thúc stream .xz (đã cắt rác AES-tail).
    pub xz_end: usize,
    /// Tổng byte sau giải nén = Σ dataLen.
    pub total_len: usize,
}

/// Đọc uint32 big-endian tại `off`.
fn read_u32_be(buf: &[u8], off: usize) -> Result<u32> {
    if off + 4 > buf.len() {
        return Err(Error::Crypto("ZDB4: read past end".into()));
    }
    Ok(u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]))
}

/// Tìm offset kết thúc của stream .xz ĐẦU TIÊN bắt đầu tại `start`, để cắt bỏ rác phía sau.
///
/// Stream .xz kết thúc bằng Footer 12 byte: [CRC32(4)][Backward Size(4)][Stream Flags(2)][magic "YZ"].
/// Stream Flags trong footer == Stream Flags trong header (`buf[start+6..start+8]`); tổng kích thước
/// stream chia hết cho 4. Quét xuôi, footer hợp lệ đầu tiên = cuối stream.
fn find_xz_stream_end(buf: &[u8], start: usize) -> usize {
    if start + 8 > buf.len() {
        return buf.len();
    }
    let f0 = buf[start + 6];
    let f1 = buf[start + 7];
    let mut i = start + 24;
    while i + 12 <= buf.len() {
        if buf[i + 10] == 0x59 && buf[i + 11] == 0x5a && buf[i + 8] == f0 && buf[i + 9] == f1 {
            let end = i + 12;
            if (end - start) % 4 == 0 {
                return end;
            }
        }
        i += 1;
    }
    buf.len()
}

/// AES-decrypt vùng ciphertext và kiểm tra magic "ZDB4.0".
fn try_decrypt_region(raw: &[u8], off: usize, len: usize, key: &[u8; 32]) -> Option<Vec<u8>> {
    let cand = aes_decrypt_no_pad(&raw[off..off + len], key).ok()?;
    if cand.len() >= 6 && &cand[0..6] == b"ZDB4.0" {
        Some(cand)
    } else {
        None
    }
}

/// AES-decrypt toàn bộ container + parse header/file-table (chưa giải nén xz).
pub fn parse_zdb4(raw: &[u8], key_string: &str) -> Result<Zdb4Parsed> {
    let key = derive_aes_key(key_string);
    let l = raw.len();

    let regions: Vec<(usize, usize)> = if l % 16 == 0 {
        vec![(0, l)]
    } else if l >= 4 && (l - 4) % 16 == 0 {
        vec![(4, l - 4), (0, l - 4)]
    } else {
        return Err(Error::Crypto(format!(
            "ZDB4: độ dài {l} không căn AES (len%16={}, (len-4)%16={})",
            l % 16,
            (l.wrapping_sub(4)) % 16
        )));
    };

    let mut dec: Option<Vec<u8>> = None;
    for (off, len) in regions {
        if let Some(d) = try_decrypt_region(raw, off, len, &key) {
            dec = Some(d);
            break;
        }
    }
    let dec = dec.ok_or_else(|| {
        Error::Crypto("ZDB4: không thấy magic sau giải mã — sai key hoặc blob hỏng".into())
    })?;

    let count = read_u32_be(&dec, 14)?; // header 18 byte; count uint32 BE @14
    let mut p = 18usize;
    let mut entries = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if p + 4 > dec.len() {
            return Err(Error::Crypto("ZDB4: truncated file table".into()));
        }
        let name_len = read_u32_be(&dec, p)? as usize;
        p += 4;
        if p + name_len + 4 > dec.len() {
            return Err(Error::Crypto("ZDB4: truncated file table names".into()));
        }
        // latin1 → mỗi byte là một code point.
        let name: String = dec[p..p + name_len].iter().map(|&b| b as char).collect();
        p += name_len;
        let data_len = read_u32_be(&dec, p)? as usize;
        p += 4;
        entries.push(Zdb4TableEntry { name, data_len });
    }

    let xz_end = find_xz_stream_end(&dec, p);
    let total_len: usize = entries.iter().map(|e| e.data_len).sum();
    tracing::debug!(count, xz_start = p, xz_end, total_len, "parsed ZDB4 container");
    Ok(Zdb4Parsed { dec, entries, xz_start: p, xz_end, total_len })
}

/// Giải nén một stream `.xz` đã được cắt đúng (không kèm rác), dừng ở `expected_len` byte.
pub fn xz_decompress(xz: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut decoder = xz2::read::XzDecoder::new(xz);
    let mut out = Vec::with_capacity(expected_len);
    decoder
        .read_to_end(&mut out)
        .map_err(|e| Error::Crypto(format!("xz decompress: {e}")))?;
    if out.len() > expected_len {
        out.truncate(expected_len);
    }
    Ok(out)
}

/// Giải mã + giải nén container ZDB4.0 → danh sách {name, data} (giữ TẤT CẢ trong RAM).
pub fn decrypt_zdb4(raw: &[u8], key_string: &str) -> Result<Vec<Zdb4Entry>> {
    let parsed = parse_zdb4(raw, key_string)?;
    let all = xz_decompress(&parsed.dec[parsed.xz_start..parsed.xz_end], parsed.total_len)?;
    let mut out = Vec::with_capacity(parsed.entries.len());
    let mut q = 0usize;
    for e in &parsed.entries {
        let end = (q + e.data_len).min(all.len());
        out.push(Zdb4Entry { name: e.name.clone(), data: all[q..end].to_vec() });
        q += e.data_len;
    }
    Ok(out)
}

/// Giải mã + giải nén container ZDB4.0 theo kiểu STREAMING: phát lần lượt từng file qua `on_file`,
/// KHÔNG giữ toàn bộ dữ liệu giải nén trong RAM (chỉ giữ tối đa 1 file tại một thời điểm).
///
/// Trả về danh sách tên file theo thứ tự phát ra.
pub fn decrypt_zdb4_stream<F>(raw: &[u8], key_string: &str, mut on_file: F) -> Result<Vec<String>>
where
    F: FnMut(&str, &[u8]) -> Result<()>,
{
    let parsed = parse_zdb4(raw, key_string)?;
    let xz_slice = &parsed.dec[parsed.xz_start..parsed.xz_end];
    let mut decoder = xz2::read::XzDecoder::new(xz_slice);

    let mut names = Vec::new();
    let mut idx = 0usize;
    let mut acc: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 0x10000];

    loop {
        if idx >= parsed.entries.len() {
            break; // đã đủ tất cả file; bỏ phần dư (rác)
        }
        let n = decoder
            .read(&mut buf)
            .map_err(|e| Error::Crypto(format!("xz stream read: {e}")))?;
        if n == 0 {
            break;
        }
        acc.extend_from_slice(&buf[..n]);
        // Khi đủ dataLen của entry hiện tại → phát, chuyển entry tiếp theo.
        while idx < parsed.entries.len() && acc.len() >= parsed.entries[idx].data_len {
            let need = parsed.entries[idx].data_len;
            on_file(&parsed.entries[idx].name, &acc[..need])?;
            names.push(parsed.entries[idx].name.clone());
            acc.drain(..need);
            idx += 1;
        }
    }
    Ok(names)
}
