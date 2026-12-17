// SPDX-License-Identifier: GPL-3.0-or-later
//
// TL của Lotus Chat.
//   Writer  — ghi tay các request cần dùng (int/long/string/vector…).
//   Schema  — 1468 kiểu trích từ Lotus.exe (docs/lotus-tl-schema.txt, sinh bởi re/scripts/tl_fields.py).
//   decode  — đọc MỌI đối tượng boxed theo schema thành serde_json::Value: {"_": "tên", trường…}.
//             Số 64-bit (long) để dạng chuỗi để không mất chính xác trong JSON.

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
    pub fn vec_i32(&mut self, v: &[i32]) -> &mut Self {
        self.u32(VECTOR).i32(v.len() as i32);
        for x in v {
            self.i32(*x);
        }
        self
    }
    pub fn vec_i64(&mut self, v: &[i64]) -> &mut Self {
        self.u32(VECTOR).i32(v.len() as i32);
        for x in v {
            self.i64(*x);
        }
        self
    }
    pub fn finish(&self) -> Vec<u8> {
        self.0.clone()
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
        if self.i + n > self.b.len() {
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
    pub fn peek_u32(&self) -> Option<u32> {
        self.b.get(self.i..self.i + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()))
    }
}

// ---- schema ---------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Ty {
    Int,
    Long,
    Double,
    Str,
    Int128,
    Int256,
    True,
    Object,
    Vector(Box<Ty>),
    Bare(u32), // kiểu bare theo id (vd future_salt trong Vector<future_salt>)
}

#[derive(Debug, Clone)]
pub struct Field {
    pub name: String,
    pub cond: Option<(String, u32)>, // (tên trường cờ, bit)
    pub ty: Ty,
}

#[derive(Debug, Clone)]
pub struct Ctor {
    pub name: String,
    pub fields: Vec<Field>,
}

pub struct Schema {
    pub by_id: HashMap<u32, Ctor>,
    pub by_name: HashMap<String, u32>,
}

const SCHEMA_TXT: &str = include_str!("../../docs/lotus-tl-schema.txt");

fn parse_ty(s: &str, by_name: &HashMap<String, u32>) -> Ty {
    match s {
        "int" => Ty::Int,
        "long" => Ty::Long,
        "double" => Ty::Double,
        "string" | "bytes" => Ty::Str,
        "int128" => Ty::Int128,
        "int256" => Ty::Int256,
        "true" => Ty::True,
        "Object" | "Bool(false)" => Ty::Object,
        _ => {
            if let Some(inner) = s.strip_prefix("Vector<").and_then(|r| r.strip_suffix('>')) {
                return Ty::Vector(Box::new(parse_ty(inner, by_name)));
            }
            if let Some(id) = by_name.get(s) {
                return Ty::Bare(*id);
            }
            if let Some(h) = s.strip_prefix("0x") {
                if let Ok(id) = u32::from_str_radix(h, 16) {
                    return Ty::Bare(id);
                }
            }
            Ty::Object
        }
    }
}

pub fn schema() -> &'static Schema {
    static S: OnceLock<Schema> = OnceLock::new();
    S.get_or_init(|| {
        let mut by_name = HashMap::new();
        let mut lines = Vec::new();
        for line in SCHEMA_TXT.lines() {
            let mut parts = line.split_whitespace();
            let Some(head) = parts.next() else { continue };
            let Some((name, id)) = head.split_once('#') else { continue };
            let Ok(id) = u32::from_str_radix(id, 16) else { continue };
            // tên trong file là "auth.loginToken"; tên bare trong kiểu field là "future_salt"
            by_name.insert(name.to_string(), id);
            by_name.insert(name.replacen('.', "_", 1), id);
            lines.push((id, name.to_string(), parts.map(str::to_string).collect::<Vec<_>>()));
        }
        let mut by_id = HashMap::new();
        for (id, name, fields) in lines {
            let fields = fields
                .iter()
                .filter_map(|f| {
                    let (fname, rest) = f.split_once(':')?;
                    let (cond, ty) = match rest.split_once('?') {
                        Some((c, t)) => {
                            let (flag, bit) = c.split_once('.')?;
                            (Some((flag.to_string(), bit.parse().ok()?)), t)
                        }
                        None => (None, rest),
                    };
                    Some(Field { name: fname.to_string(), cond, ty: parse_ty(ty, &by_name) })
                })
                .collect();
            by_id.insert(id, Ctor { name, fields });
        }
        Schema { by_id, by_name }
    })
}

pub fn id_of(name: &str) -> u32 {
    *schema().by_name.get(name).unwrap_or_else(|| panic!("schema thiếu {name}"))
}

// ---- giải mã theo schema ---------------------------------------------------------------------

fn bytes_value(b: &[u8]) -> Value {
    match std::str::from_utf8(b) {
        Ok(s) => Value::String(s.to_string()),
        Err(_) => json!({ "_bytes": b.iter().map(|x| format!("{x:02x}")).collect::<String>() }),
    }
}

fn decode_ty(r: &mut Reader, ty: &Ty, depth: usize) -> TlResult<Value> {
    Ok(match ty {
        Ty::Int => json!(r.i32()?),
        Ty::Long => Value::String(r.i64()?.to_string()),
        Ty::Double => json!(r.f64()?),
        Ty::Str => bytes_value(r.bytes()?),
        Ty::Int128 => Value::String(hex(r.take(16)?)),
        Ty::Int256 => Value::String(hex(r.take(32)?)),
        Ty::True => Value::Bool(true),
        Ty::Object => decode_boxed(r, depth + 1)?,
        Ty::Bare(id) => decode_body(r, *id, depth + 1)?,
        Ty::Vector(inner) => {
            let c = r.u32()?;
            if c != VECTOR {
                return err(format!("chờ Vector, gặp {c:#010x}"));
            }
            let n = r.i32()?;
            if !(0..=1_000_000).contains(&n) {
                return err(format!("vector dài bất thường {n}"));
            }
            let mut out = Vec::with_capacity(n as usize);
            for _ in 0..n {
                out.push(decode_ty(r, inner, depth)?);
            }
            Value::Array(out)
        }
    })
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Đọc một đối tượng boxed (id + thân). Vector boxed với phần tử boxed → mảng.
pub fn decode_boxed(r: &mut Reader, depth: usize) -> TlResult<Value> {
    if depth > 64 {
        return err("lồng quá sâu");
    }
    let id = r.u32()?;
    match id {
        VECTOR => {
            let n = r.i32()?;
            if !(0..=1_000_000).contains(&n) {
                return err(format!("vector dài bất thường {n}"));
            }
            let mut out = Vec::with_capacity(n as usize);
            for _ in 0..n {
                out.push(decode_boxed(r, depth + 1)?);
            }
            Ok(Value::Array(out))
        }
        GZIP_PACKED => {
            let packed = r.bytes()?;
            let mut plain = Vec::new();
            flate2::read::GzDecoder::new(packed)
                .read_to_end(&mut plain)
                .map_err(|e| TlError(format!("gzip: {e}")))?;
            decode_boxed(&mut Reader::new(&plain), depth + 1)
        }
        BOOL_TRUE => Ok(Value::Bool(true)),
        BOOL_FALSE => Ok(Value::Bool(false)),
        _ => decode_body(r, id, depth),
    }
}

fn decode_body(r: &mut Reader, id: u32, depth: usize) -> TlResult<Value> {
    let Some(ctor) = schema().by_id.get(&id) else {
        return err(format!("constructor lạ {id:#010x} ở byte {}", r.i - 4));
    };
    let mut obj = Map::new();
    obj.insert("_".into(), Value::String(ctor.name.clone()));
    for f in &ctor.fields {
        if let Some((flag, bit)) = &f.cond {
            let flags = obj.get(flag).and_then(Value::as_i64).unwrap_or(0);
            if flags & (1i64 << bit) == 0 {
                continue;
            }
        }
        let v = decode_ty(r, &f.ty, depth).map_err(|e| TlError(format!("{}.{}: {}", ctor.name, f.name, e.0)))?;
        obj.insert(f.name.clone(), v);
    }
    Ok(Value::Object(obj))
}

/// Giải mã một kết quả RPC hoàn chỉnh.
pub fn decode(b: &[u8]) -> TlResult<Value> {
    decode_boxed(&mut Reader::new(b), 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_has_core_types() {
        assert_eq!(id_of("auth.exportLoginToken"), 0xb1b41517);
        assert_eq!(id_of("messages.sendMessage"), 0x520c3870);
        assert_eq!(id_of("auth.loginNative"), 0x62b051fa);
        assert!(schema().by_id.len() > 1400);
    }

    #[test]
    fn decode_login_token() {
        let mut w = Writer::new(0x629f1980);
        w.i32(1700000000).string("abc/def");
        let v = decode(&w.finish()).unwrap();
        assert_eq!(v["_"], "auth.loginToken");
        assert_eq!(v["expires"], 1700000000);
        assert_eq!(v["token"], "abc/def");
    }

    #[test]
    fn decode_flags_and_vectors() {
        // updateShortMessage: flags=bit1(out) + bit7(entities: vector rỗng)
        let mut w = Writer::new(0x914fbf11);
        w.i32((1 << 1) | (1 << 7)).i32(5).i32(42).string("chào").i32(10).i32(1).i32(1700000000);
        w.u32(VECTOR).i32(0);
        let v = decode(&w.finish()).unwrap();
        assert_eq!(v["out"], true);
        assert_eq!(v["message"], "chào");
        assert_eq!(v["entities"], json!([]));
        assert!(v.get("fwd_from").is_none());
    }
}
