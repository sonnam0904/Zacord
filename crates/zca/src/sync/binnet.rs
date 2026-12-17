//! Pure-Rust port of Zalo's native `parseBinNet` (db-cross-v4 addon).
//!
//! The `BinNet` BLOB on each backup `ChatContent` row carries the rich attachment payload
//! (photo/file/video URLs, thumbnails, dimensions) that the plain `MsgContent` column lacks.
//! The original app parses it with a native addon; this is a byte-compatible reimplementation.
//!
//! **Wire format** (reverse-engineered against the native parser as oracle, see
//! `scripts/binnet_probe*.js`): a flat sequence of TLV entries, each
//!
//! ```text
//!   tag:   u32
//!   len:   u32
//!   value: `len` bytes
//! ```
//!
//! Endianness is NOT fixed: real Zalo backups encode big-endian (Java/Android TlvBox), while some
//! payloads are little-endian. The native parser auto-detects; so do we — parse under both and keep
//! the interpretation that tiles the buffer with recognized tags (see [`parse_bin_net`]).
//!
//! Nested objects (`attachs`, `property`, …) are themselves a TLV box in the entry value, using the
//! SAME endianness as the top level. Integer fields read the first 4 bytes as `u32` (values shorter
//! than 4 bytes are dropped, matching the native parser). Strings are UTF-8 (trailing NULs trimmed).
//! Duplicate tags keep the FIRST occurrence.

use serde_json::{Map, Value};

fn rd_u32(b: &[u8], i: usize, be: bool) -> u32 {
    let a = [b[i], b[i + 1], b[i + 2], b[i + 3]];
    if be { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) }
}

/// Read a SIGNED `i32` at the start of `v` (native reads ints as int32; needs ≥4 bytes).
fn as_int(v: &[u8], be: bool) -> Option<i64> {
    if v.len() >= 4 { Some(rd_u32(v, 0, be) as i32 as i64) } else { None }
}

/// Decode a TLV string value (UTF-8, drop trailing NUL padding).
fn as_str(v: &[u8]) -> String {
    String::from_utf8_lossy(v).trim_end_matches('\0').to_string()
}

/// Iterate `tag len value[len]` entries under the given endianness. `f` returns nothing; the
/// return value is `(entries_seen, consumed_all)` so the caller can score an endian guess.
fn read_entries<F: FnMut(u32, &[u8])>(bytes: &[u8], be: bool, mut f: F) -> (usize, bool) {
    let mut i = 0usize;
    let mut n = 0usize;
    while i + 8 <= bytes.len() {
        let tag = rd_u32(bytes, i, be);
        let len = rd_u32(bytes, i + 4, be) as usize;
        i += 8;
        if len > bytes.len() - i {
            return (n, false); // truncated — wrong endian or partial payload
        }
        f(tag, &bytes[i..i + len]);
        i += len;
        n += 1;
    }
    (n, i == bytes.len())
}

const TOP_TAGS: [u32; 7] = [5, 6, 7, 8, 9, 10, 11];

/// One attachment object (BinNet tag 6). Tag map recovered from the oracle.
fn parse_attach(bytes: &[u8], be: bool) -> Map<String, Value> {
    let mut m = Map::new();
    // Native keeps the FIRST occurrence of a duplicate tag — insert only if absent.
    let put_str = |m: &mut Map<String, Value>, k: &str, v: &[u8]| {
        m.entry(k.to_string()).or_insert_with(|| Value::String(as_str(v)));
    };
    let put_int = |m: &mut Map<String, Value>, k: &str, v: &[u8]| {
        if let Some(n) = as_int(v, be) {
            m.entry(k.to_string()).or_insert_with(|| n.into());
        }
    };
    read_entries(bytes, be, |tag, v| match tag {
        40 => put_str(&mut m, "type", v),
        41 => put_int(&mut m, "catId", v),
        42 => put_int(&mut m, "id", v),
        43 => put_str(&mut m, "extInfo", v),
        44 => put_int(&mut m, "childNumber", v),
        45 => put_str(&mut m, "action", v),
        46 => put_str(&mut m, "params", v),
        47 => put_str(&mut m, "title", v),
        48 => put_str(&mut m, "href", v),
        49 => put_str(&mut m, "thumb", v),
        50 => put_str(&mut m, "description", v),
        51 => put_str(&mut m, "size", v),
        52 => put_str(&mut m, "ext", v),
        53 => put_str(&mut m, "subType", v),
        54 => put_str(&mut m, "color", v),
        55 => put_str(&mut m, "property", v),
        64 => put_str(&mut m, "dataSource", v),
        65 => put_str(&mut m, "data", v),
        66 => put_str(&mut m, "remains", v),
        67 => put_str(&mut m, "zinstantData", v),
        68 => put_str(&mut m, "zinstantMsg", v),
        _ => {}
    });
    m
}

/// `property` object (BinNet tag 5).
fn parse_property(bytes: &[u8], be: bool) -> Map<String, Value> {
    let mut m = Map::new();
    let put_int = |m: &mut Map<String, Value>, k: &str, v: &[u8]| {
        if let Some(n) = as_int(v, be) {
            m.entry(k.to_string()).or_insert_with(|| n.into());
        }
    };
    read_entries(bytes, be, |tag, v| match tag {
        30 => put_int(&mut m, "size", v),
        31 => put_int(&mut m, "subType", v),
        32 => put_int(&mut m, "type", v),
        33 => { m.entry("ext".to_string()).or_insert_with(|| Value::String(as_str(v))); }
        34 => put_int(&mut m, "color", v),
        _ => {}
    });
    m
}

/// Parse the top-level box under one endianness. Returns `(data, score)` where a higher score means
/// a more plausible interpretation: +1 per recognized top-level tag, +1 if the buffer tiled exactly.
fn parse_top(bytes: &[u8], be: bool) -> (Value, u32) {
    let mut out = Map::new();
    let mut attachs: Vec<Value> = Vec::new();
    let mut mentions: Vec<Value> = Vec::new();
    let mut known = 0u32;
    let (_, consumed_all) = read_entries(bytes, be, |tag, v| {
        if TOP_TAGS.contains(&tag) {
            known += 1;
        }
        match tag {
            5 => { out.entry("property".to_string()).or_insert_with(|| Value::Object(parse_property(v, be))); }
            6 => attachs.push(Value::Object(parse_attach(v, be))),
            // quote (7) / mention (8): nested boxes whose sub-tag schema isn't needed for rendering;
            // keep a placeholder so the shape matches without inventing wrong field names.
            7 => { out.entry("quote".to_string()).or_insert_with(|| Value::Object(Map::new())); }
            8 => mentions.push(Value::Object(Map::new())),
            9 => { if let Some(n) = as_int(v, be) { out.entry("quoteStatus".to_string()).or_insert_with(|| n.into()); } }
            10 => { out.entry("dataSource".to_string()).or_insert_with(|| Value::String(as_str(v))); }
            11 => { out.entry("data".to_string()).or_insert_with(|| Value::String(as_str(v))); }
            _ => {}
        }
    });
    if !attachs.is_empty() {
        out.insert("attachs".to_string(), Value::Array(attachs));
    }
    if !mentions.is_empty() {
        out.insert("mentions".to_string(), Value::Array(mentions));
    }
    let score = known + if consumed_all { 1 } else { 0 };
    (Value::Object(out), score)
}

/// Parse a `BinNet` BLOB into the `data` object (shape of the native parser's `.data`):
/// `{ attachs: [...], property, quoteStatus, dataSource, data, mentions }`. `None` if too short
/// to be a TLV box. Endianness is auto-detected by scoring both interpretations.
pub fn parse_bin_net(bytes: &[u8]) -> Option<Value> {
    if bytes.len() < 8 {
        return None;
    }
    let (le_data, le_score) = parse_top(bytes, false);
    let (be_data, be_score) = parse_top(bytes, true);
    Some(if be_score > le_score { be_data } else { le_data })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32le(n: u32) -> [u8; 4] { n.to_le_bytes() }
    fn u32be(n: u32) -> [u8; 4] { n.to_be_bytes() }
    fn entry_le(tag: u32, val: &[u8]) -> Vec<u8> {
        [u32le(tag).as_slice(), u32le(val.len() as u32).as_slice(), val].concat()
    }
    fn entry_be(tag: u32, val: &[u8]) -> Vec<u8> {
        [u32be(tag).as_slice(), u32be(val.len() as u32).as_slice(), val].concat()
    }

    #[test]
    fn parses_photo_attach_little_endian() {
        let attach = [
            entry_le(40, b"photo"),
            entry_le(48, b"https://host/full.jpg"),
            entry_le(49, b"https://host/thumb.jpg"),
            entry_le(46, br#"{"width":800}"#),
        ].concat();
        let a = &parse_bin_net(&entry_le(6, &attach)).unwrap()["attachs"][0];
        assert_eq!(a["href"], "https://host/full.jpg");
        assert_eq!(a["thumb"], "https://host/thumb.jpg");
        assert_eq!(a["type"], "photo");
    }

    #[test]
    fn parses_photo_attach_big_endian() {
        // Real Zalo backups are big-endian — must auto-detect.
        let attach = [
            entry_be(40, b"photo"),
            entry_be(48, b"https://host/full.jpg"),
            entry_be(49, b"https://host/thumb.jpg"),
        ].concat();
        let a = &parse_bin_net(&entry_be(6, &attach)).unwrap()["attachs"][0];
        assert_eq!(a["href"], "https://host/full.jpg");
        assert_eq!(a["thumb"], "https://host/thumb.jpg");
        assert_eq!(a["type"], "photo");
    }

    #[test]
    fn multiple_attachs_big_endian() {
        let b = [entry_be(6, &entry_be(48, b"URL1")), entry_be(6, &entry_be(48, b"URL2"))].concat();
        let d = parse_bin_net(&b).unwrap();
        assert_eq!(d["attachs"].as_array().unwrap().len(), 2);
        assert_eq!(d["attachs"][1]["href"], "URL2");
    }

    #[test]
    fn int_fields_need_four_bytes() {
        let ok = entry_be(6, &entry_be(42, &u32be(0x11223344)));
        assert_eq!(parse_bin_net(&ok).unwrap()["attachs"][0]["id"], 0x11223344);
        let short = entry_be(6, &entry_be(42, &[0x2a, 0x00]));
        assert!(parse_bin_net(&short).unwrap()["attachs"][0].get("id").is_none());
    }

    #[test]
    fn truncated_is_safe() {
        assert!(parse_bin_net(&[0u8; 3]).is_none());
        let bad = [u32be(6).to_vec(), u32be(999).to_vec()].concat();
        assert!(parse_bin_net(&bad).unwrap().get("attachs").is_none());
    }
}
