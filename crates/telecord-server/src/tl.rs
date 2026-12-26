// SPDX-License-Identifier: GPL-3.0-or-later
//
// TL của Telegram, chạy theo schema chính thức (schema/api.tl — bản của Telegram Desktop, số layer ở dòng
// cuối tệp).
//
//   Writer / Reader — ghi / đọc thô (int, long, string…) cho lớp MTProto.
//   encode(v)       — JSON {"_": "tên constructor / hàm", trường…} → byte, đúng thứ tự + cờ trong schema.
//   decode(b)       — byte → JSON cùng dạng. `long` là chuỗi (JSON không giữ đủ 64 bit), `bytes` là chuỗi hex.
//
// Nhờ vậy bridge.rs gọi RPC bằng tên (`messages.getHistory`) thay vì mã constructor ghi tay.

use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;

use serde_json::{json, Map, Value};

pub const VECTOR: u32 = 0x1cb5c415;
pub const GZIP_PACKED: u32 = 0x3072cfa1;
pub const BOOL_TRUE: u32 = 0x997275b5;
pub const BOOL_FALSE: u32 = 0xbc799737;

// ---- ghi ------------------------------------------------------------------------------------

#[derive(Default, Clone)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn new(ctor: u32) -> Writer {
        let mut w = Writer::default();
        w.u32(ctor);
        w
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn raw(&mut self, b: &[u8]) -> &mut Self {
        self.0.extend_from_slice(b);
        self
    }
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        if b.len() < 254 {
            self.0.push(b.len() as u8);
        } else {
            self.0.push(254);
            self.0.extend_from_slice(&(b.len() as u32).to_le_bytes()[..3]);
        }
        self.0.extend_from_slice(b);
        while self.0.len() % 4 != 0 {
            self.0.push(0);
        }
        self
    }
    pub fn string(&mut self, s: &str) -> &mut Self {
        self.bytes(s.as_bytes())
    }
    pub fn vec_i64(&mut self, v: &[i64]) -> &mut Self {
        self.u32(VECTOR).i32(v.len() as i32);
        for x in v {
            self.i64(*x);
        }
        self
    }
}

// ---- đọc thô --------------------------------------------------------------------------------

pub struct Reader<'a> {
    pub b: &'a [u8],
    pub i: usize,
}

#[derive(Debug)]
pub struct TlError(pub String);

impl std::fmt::Display for TlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

pub type TlResult<T> = Result<T, TlError>;

fn err<T>(m: impl Into<String>) -> TlResult<T> {
    Err(TlError(m.into()))
}

impl<'a> Reader<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Reader { b, i: 0 }
    }
    pub fn take(&mut self, n: usize) -> TlResult<&'a [u8]> {
        if n > self.b.len() - self.i {
            return err(format!("hết dữ liệu: cần {n} byte ở {}/{}", self.i, self.b.len()));
        }
        let v = &self.b[self.i..self.i + n];
        self.i += n;
        Ok(v)
    }
    pub fn u32(&mut self) -> TlResult<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn i32(&mut self) -> TlResult<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn i64(&mut self) -> TlResult<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn f64(&mut self) -> TlResult<f64> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn bytes(&mut self) -> TlResult<&'a [u8]> {
        let first = self.take(1)?[0] as usize;
        let (len, hdr) = if first == 254 {
            let l = self.take(3)?;
            (l[0] as usize | (l[1] as usize) << 8 | (l[2] as usize) << 16, 4)
        } else {
            (first, 1)
        };
        let v = self.take(len)?;
        let pad = (4 - (hdr + len) % 4) % 4;
        self.take(pad)?;
        Ok(v)
    }
}

// ---- schema ---------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Int,
    Long,
    Double,
    Str,
    Bytes,
    Int128,
    Int256,
    Bool,
    /// `flags.N?true` — không có byte nào trên dây, chỉ là một bit cờ.
    True,
    /// `#` — trường cờ, tự tính khi ghi.
    Flags,
    /// Đối tượng boxed (mã constructor đứng trước).
    Object,
    Vector(Box<Ty>),
    /// `!X` — truy vấn lồng (invokeWithLayer…): byte thô, JSON là chuỗi hex.
    Raw,
}

#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub cond: Option<(String, u32)>, // (tên trường cờ, bit)
    pub ty: Ty,
}

#[derive(Debug, Clone)]
pub struct Ctor {
    pub id: u32,
    pub name: String,
    pub fields: Vec<Field>,
    /// Kiểu kết quả (chỉ có nghĩa với hàm): cần cho kết quả `Vector<int>` / `Vector<long>` trần.
    pub result: Ty,
}

pub struct Schema {
    pub by_id: HashMap<u32, Ctor>,
    pub by_name: HashMap<String, u32>,
    pub layer: i32,
}

const SCHEMA_TXT: &str = include_str!("../schema/api.tl");

fn parse_ty(s: &str) -> Ty {
    match s {
        "int" => Ty::Int,
        "long" => Ty::Long,
        "double" => Ty::Double,
        "string" => Ty::Str,
        "bytes" => Ty::Bytes,
        "int128" => Ty::Int128,
        "int256" => Ty::Int256,
        "Bool" => Ty::Bool,
        "true" => Ty::True,
        "#" => Ty::Flags,
        _ => {
            if let Some(inner) = s.strip_prefix("Vector<").or_else(|| s.strip_prefix("vector<")).and_then(|r| r.strip_suffix('>')) {
                return Ty::Vector(Box::new(parse_ty(inner)));
            }
            if s.starts_with('!') {
                return Ty::Raw;
            }
            Ty::Object
        }
    }
}

fn parse_schema(text: &str) -> Schema {
    let mut by_id = HashMap::new();
    let mut by_name = HashMap::new();
    let mut layer = 0;
    for line in text.lines() {
        let line = line.trim();
        if let Some(l) = line.strip_prefix("// LAYER ") {
            layer = l.trim().parse().unwrap_or(0);
        }
        if line.is_empty() || line.starts_with("//") || line.starts_with("---") {
            continue;
        }
        let Some((left, result)) = line.trim_end_matches(';').split_once(" = ") else { continue };
        let mut parts = left.split_whitespace();
        let Some((name, id)) = parts.next().and_then(|h| h.split_once('#')) else { continue };
        let Ok(id) = u32::from_str_radix(id, 16) else { continue };
        // vector#1cb5c415 {t:Type} # [ t ] — kiểu dựng sẵn, xử lý riêng.
        if name == "vector" {
            continue;
        }
        let fields = parts
            .filter(|p| !p.starts_with('{'))
            .filter_map(|f| {
                let (fname, rest) = f.split_once(':')?;
                let (cond, ty) = match rest.split_once('?') {
                    Some((c, t)) => {
                        let (flag, bit) = c.split_once('.')?;
                        (Some((flag.to_string(), bit.parse().ok()?)), t)
                    }
                    None => (None, rest),
                };
                Some(Field { name: fname.to_string(), cond, ty: parse_ty(ty) })
            })
            .collect();
        by_name.insert(name.to_string(), id);
        by_id.insert(id, Ctor { id, name: name.to_string(), fields, result: parse_ty(result.trim()) });
    }
    Schema { by_id, by_name, layer }
}

pub fn schema() -> &'static Schema {
    static S: OnceLock<Schema> = OnceLock::new();
    S.get_or_init(|| parse_schema(SCHEMA_TXT))
}

pub fn ctor(name: &str) -> TlResult<&'static Ctor> {
    let s = schema();
    s.by_name.get(name).and_then(|id| s.by_id.get(id)).ok_or_else(|| TlError(format!("schema không có {name}")))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// Số 64 bit trong JSON: số hoặc chuỗi thập phân.
pub fn i64v(v: &Value) -> i64 {
    match v {
        Value::Number(n) => n.as_i64().unwrap_or(0),
        Value::String(s) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

// ---- ghi theo schema --------------------------------------------------------------------------

fn present(v: Option<&Value>, ty: &Ty) -> bool {
    match (v, ty) {
        (None | Some(Value::Null), _) => false,
        (Some(v), Ty::True) => v == &Value::Bool(true),
        _ => true,
    }
}

fn encode_ty(w: &mut Writer, v: &Value, ty: &Ty, at: &str) -> TlResult<()> {
    match ty {
        Ty::Int => {
            w.i32(i64v(v) as i32);
        }
        Ty::Long => {
            w.i64(i64v(v));
        }
        Ty::Double => {
            w.raw(&v.as_f64().unwrap_or(0.0).to_le_bytes());
        }
        Ty::Str => {
            w.string(v.as_str().unwrap_or(""));
        }
        Ty::Bytes | Ty::Raw | Ty::Int128 | Ty::Int256 => {
            let b = unhex(v.as_str().unwrap_or("")).ok_or_else(|| TlError(format!("{at}: cần chuỗi hex")))?;
            match ty {
                Ty::Bytes => {
                    w.bytes(&b);
                }
                Ty::Int128 if b.len() != 16 => return err(format!("{at}: int128 cần 16 byte")),
                Ty::Int256 if b.len() != 32 => return err(format!("{at}: int256 cần 32 byte")),
                _ => {
                    w.raw(&b);
                }
            }
        }
        Ty::Bool => {
            w.u32(if v.as_bool().unwrap_or(false) { BOOL_TRUE } else { BOOL_FALSE });
        }
        Ty::True | Ty::Flags => {}
        Ty::Object => encode_into(w, v).map_err(|e| TlError(format!("{at}: {}", e.0)))?,
        Ty::Vector(inner) => {
            let items = v.as_array().map(Vec::as_slice).unwrap_or_default();
            w.u32(VECTOR).i32(items.len() as i32);
            for item in items {
                encode_ty(w, item, inner, at)?;
            }
        }
    }
    Ok(())
}

fn encode_into(w: &mut Writer, v: &Value) -> TlResult<()> {
    let Some(name) = v["_"].as_str() else { return err(format!("thiếu \"_\" trong {v}")) };
    let c = ctor(name)?;
    w.u32(c.id);
    for f in &c.fields {
        let val = v.get(&f.name);
        if f.ty == Ty::Flags {
            let bits = c
                .fields
                .iter()
                .filter_map(|g| g.cond.as_ref().filter(|(flag, _)| *flag == f.name && present(v.get(&g.name), &g.ty)))
                .fold(0u32, |acc, (_, bit)| acc | 1 << bit);
            w.u32(bits);
            continue;
        }
        if f.cond.is_some() && !present(val, &f.ty) {
            continue;
        }
        let at = format!("{name}.{}", f.name);
        match val {
            Some(val) if !val.is_null() => encode_ty(w, val, &f.ty, &at)?,
            // Trường bắt buộc bỏ trống → giá trị rỗng (0, "", vector rỗng, false); đối tượng thì phải có.
            _ if f.ty == Ty::Object => return err(format!("{at}: thiếu đối tượng bắt buộc")),
            _ => encode_ty(w, &Value::Null, &f.ty, &at)?,
        }
    }
    Ok(())
}

/// JSON → byte của một đối tượng / lời gọi hàm.
pub fn encode(v: &Value) -> TlResult<Vec<u8>> {
    let mut w = Writer::default();
    encode_into(&mut w, v)?;
    Ok(w.0)
}

// ---- đọc theo schema --------------------------------------------------------------------------

fn decode_vector(r: &mut Reader, inner: &Ty, depth: usize) -> TlResult<Value> {
    let n = r.i32()?;
    if !(0..=1_000_000).contains(&n) {
        return err(format!("vector dài bất thường {n}"));
    }
    let mut out = Vec::with_capacity(n as usize);
    for _ in 0..n {
        out.push(decode_ty(r, inner, depth)?);
    }
    Ok(Value::Array(out))
}

fn decode_ty(r: &mut Reader, ty: &Ty, depth: usize) -> TlResult<Value> {
    Ok(match ty {
        Ty::Int => json!(r.i32()?),
        Ty::Flags => json!(r.u32()?),
        Ty::Long => Value::String(r.i64()?.to_string()),
        Ty::Double => json!(r.f64()?),
        Ty::Str => Value::String(String::from_utf8_lossy(r.bytes()?).into_owned()),
        Ty::Bytes => Value::String(hex(r.bytes()?)),
        Ty::Int128 => Value::String(hex(r.take(16)?)),
        Ty::Int256 => Value::String(hex(r.take(32)?)),
        Ty::True => Value::Bool(true),
        Ty::Bool | Ty::Object => decode_boxed(r, depth + 1)?,
        Ty::Raw => return err("không đọc được kiểu !X"),
        Ty::Vector(inner) => {
            let c = r.u32()?;
            if c != VECTOR {
                return err(format!("chờ Vector, gặp {c:#010x}"));
            }
            decode_vector(r, inner, depth)?
        }
    })
}

/// Đọc một đối tượng boxed (mã constructor + thân). Vector trần → mảng các đối tượng boxed.
pub fn decode_boxed(r: &mut Reader, depth: usize) -> TlResult<Value> {
    if depth > 64 {
        return err("lồng quá sâu");
    }
    let id = r.u32()?;
    match id {
        VECTOR => decode_vector(r, &Ty::Object, depth),
        GZIP_PACKED => {
            let packed = r.bytes()?;
            let mut plain = Vec::new();
            flate2::read::GzDecoder::new(packed).read_to_end(&mut plain).map_err(|e| TlError(format!("gzip: {e}")))?;
            decode_boxed(&mut Reader::new(&plain), depth + 1)
        }
        BOOL_TRUE => Ok(Value::Bool(true)),
        BOOL_FALSE => Ok(Value::Bool(false)),
        _ => {
            let Some(c) = schema().by_id.get(&id) else {
                return err(format!("constructor lạ {id:#010x} ở byte {}", r.i - 4));
            };
            let mut obj = Map::new();
            obj.insert("_".into(), Value::String(c.name.clone()));
            for f in &c.fields {
                if let Some((flag, bit)) = &f.cond {
                    if obj.get(flag).and_then(Value::as_u64).unwrap_or(0) & (1 << bit) == 0 {
                        continue;
                    }
                }
                let v = decode_ty(r, &f.ty, depth).map_err(|e| TlError(format!("{}.{}: {}", c.name, f.name, e.0)))?;
                obj.insert(f.name.clone(), v);
            }
            Ok(Value::Object(obj))
        }
    }
}

/// Giải mã một bản tin hoàn chỉnh (update máy chủ đẩy về).
pub fn decode(b: &[u8]) -> TlResult<Value> {
    decode_boxed(&mut Reader::new(b), 0)
}

/// Giải mã kết quả của hàm `method` (đã bỏ rpc_result và gzip). Kết quả `Vector<int>` / `Vector<long>`
/// không có mã constructor cho từng phần tử nên phải biết kiểu từ schema.
pub fn decode_result(method: &str, b: &[u8]) -> TlResult<Value> {
    let mut r = Reader::new(b);
    match &ctor(method)?.result {
        Ty::Vector(inner) if **inner != Ty::Object => {
            let c = r.u32()?;
            if c != VECTOR {
                return err(format!("chờ Vector, gặp {c:#010x}"));
            }
            decode_vector(&mut r, inner, 0)
        }
        _ => decode_boxed(&mut r, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_has_core_types() {
        let s = schema();
        assert!(s.layer >= 200, "layer {}", s.layer);
        assert!(s.by_id.len() > 2500);
        assert_eq!(s.by_name["inputPeerUser"], 0xdde8a54c);
        assert_eq!(s.by_name["invokeWithLayer"], 0xda9b0d0d);
        // Mã constructor ít hơn 8 chữ số hex.
        assert_eq!(s.by_name["inputMediaUploadedDocument"], 0x037c9330);
        for name in [
            "auth.exportLoginToken", "auth.importLoginToken", "auth.checkPassword", "account.getPassword", "users.getUsers",
            "messages.getDialogs", "messages.getPinnedDialogs", "messages.getHistory", "messages.sendMessage", "messages.sendMedia",
            "messages.readHistory", "channels.readHistory", "messages.getPeerDialogs", "messages.search", "messages.searchGlobal",
            "messages.sendReaction", "messages.toggleDialogPin", "messages.getFullChat", "channels.getFullChannel",
            "channels.getParticipants", "contacts.getContacts", "upload.getFile", "upload.saveFilePart", "upload.saveBigFilePart",
            "updates.getState", "updates.getDifference", "updates.getChannelDifference", "help.getConfig", "auth.exportAuthorization",
            "auth.importAuthorization", "auth.logOut", "messages.deleteMessages", "channels.deleteMessages", "messages.getMessages",
            "channels.getMessages", "messages.getCommonChats", "messages.setTyping",
        ] {
            assert!(s.by_name.contains_key(name), "schema thiếu {name}");
        }
    }

    #[test]
    fn encode_computes_flags_and_round_trips() {
        let q = json!({
            "_": "messages.sendMessage", "no_webpage": true, "silent": false,
            "peer": { "_": "inputPeerUser", "user_id": 5000000001i64, "access_hash": "-77" },
            "reply_to": { "_": "inputReplyToMessage", "reply_to_msg_id": 9 },
            "message": "chào", "random_id": "12345678901234",
        });
        let b = encode(&q).unwrap();
        let mut r = Reader::new(&b);
        assert_eq!(r.u32().unwrap(), schema().by_name["messages.sendMessage"]);
        assert_eq!(r.u32().unwrap(), 1 << 1 | 1 << 0); // no_webpage (bit 1) + reply_to (bit 0); silent = false → không đặt
        assert_eq!(r.u32().unwrap(), 0xdde8a54c);
        assert_eq!((r.i64().unwrap(), r.i64().unwrap()), (5000000001, -77));

        // Đối tượng: ghi rồi đọc lại phải ra đúng các trường (long → chuỗi, bytes → hex).
        let photo = json!({
            "_": "inputPhotoFileLocation", "id": "9007199254740993", "access_hash": "-5", "file_reference": "00ff10", "thumb_size": "x",
        });
        assert_eq!(decode(&encode(&photo).unwrap()).unwrap(), photo);
        let msg = json!({
            "_": "updateShortMessage", "out": true, "id": 7, "user_id": "42", "message": "xin chào 👋", "pts": 3, "pts_count": 1, "date": 1700000000,
            "entities": [{ "_": "messageEntityBold", "offset": 0, "length": 3 }],
        });
        let back = decode(&encode(&msg).unwrap()).unwrap();
        assert_eq!((&back["out"], &back["message"], &back["entities"][0]["length"]), (&json!(true), &json!("xin chào 👋"), &json!(3)));
        assert_eq!(back["flags"], json!(1 << 1 | 1 << 7));
        assert!(back.get("fwd_from").is_none());
    }

    #[test]
    fn required_object_must_be_present() {
        assert!(encode(&json!({ "_": "messages.readHistory", "max_id": 1 })).is_err());
        assert!(encode(&json!({ "_": "khong.co" })).is_err());
    }

    #[test]
    fn bare_vector_results() {
        // messages.getDialogs trả đối tượng; hàm trả Vector<long> thì phần tử không có mã constructor.
        let name = schema().by_id.values().find(|c| c.result == Ty::Vector(Box::new(Ty::Long))).map(|c| c.name.clone());
        let Some(name) = name else { return };
        let mut w = Writer::new(VECTOR);
        w.i32(2).i64(7).i64(-9);
        assert_eq!(decode_result(&name, &w.0).unwrap(), json!(["7", "-9"]));
    }
}
