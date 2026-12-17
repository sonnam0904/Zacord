//! Cryptographic primitives — faithful port of the crypto helpers in `src/utils.ts`
//! (`crypto-js` AES-CBC, MD5 sign key, `ParamsEncryptor`) and the AES-GCM event
//! decryption in `decodeEventData`.
//!
//! crypto-js notes that matter for byte-exact parity:
//!   - `enc.Utf8.parse(k)`   → key bytes are the UTF-8 bytes of the string `k`.
//!   - `enc.Base64.parse(k)` → key bytes are the base64 decode of `k`.
//!   - AES variant (128/192/256) is chosen from the *key length*, like crypto-js.
//!   - IV is always 16 zero bytes here; mode CBC; padding PKCS#7.

use aes::{Aes128, Aes192, Aes256};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use md5::{Digest, Md5};

use crate::errors::{Error, Result};

const ZERO_IV: [u8; 16] = [0u8; 16];

/// AES-CBC/PKCS7 encrypt, dispatching on key length (16/24/32 bytes).
fn aes_cbc_encrypt(key: &[u8], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    macro_rules! enc {
        ($cipher:ty) => {{
            let c = cbc::Encryptor::<$cipher>::new_from_slices(key, iv)
                .map_err(|e| Error::Crypto(format!("aes enc init: {e}")))?;
            Ok(c.encrypt_padded_vec_mut::<Pkcs7>(data))
        }};
    }
    match key.len() {
        16 => enc!(Aes128),
        24 => enc!(Aes192),
        32 => enc!(Aes256),
        n => Err(Error::Crypto(format!("unsupported AES key length {n}"))),
    }
}

/// AES-CBC/PKCS7 decrypt, dispatching on key length.
fn aes_cbc_decrypt(key: &[u8], iv: &[u8; 16], data: &[u8]) -> Result<Vec<u8>> {
    macro_rules! dec {
        ($cipher:ty) => {{
            let c = cbc::Decryptor::<$cipher>::new_from_slices(key, iv)
                .map_err(|e| Error::Crypto(format!("aes dec init: {e}")))?;
            c.decrypt_padded_vec_mut::<Pkcs7>(data)
                .map_err(|e| Error::Crypto(format!("aes dec unpad: {e}")))
        }};
    }
    match key.len() {
        16 => dec!(Aes128),
        24 => dec!(Aes192),
        32 => dec!(Aes256),
        n => Err(Error::Crypto(format!("unsupported AES key length {n}"))),
    }
}

/// `getSignKey(type, params)` — MD5 of `"zsecure" + type + <param values sorted by key>`.
pub fn get_sign_key(sign_type: &str, params: &[(String, String)]) -> String {
    let mut keys: Vec<&(String, String)> = params.iter().collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    let mut a = format!("zsecure{sign_type}");
    for (_, v) in keys {
        a.push_str(v);
    }
    md5_hex(a.as_bytes())
}

/// Lowercase hex MD5 (crypto-js `MD5(x).toString()` default).
pub fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    hex::encode(h.finalize())
}

/// `encodeAES(secretKey, data)` — key = base64-decode(secretKey), zero IV, CBC/PKCS7 → base64.
pub fn encode_aes(secret_key: &str, data: &[u8]) -> Option<String> {
    let key = B64.decode(secret_key).ok()?;
    let ct = aes_cbc_encrypt(&key, &ZERO_IV, data).ok()?;
    Some(B64.encode(ct))
}

/// `decodeAES(secretKey, data)` — URI-decode `data`, key = base64-decode(secretKey),
/// zero IV, CBC/PKCS7, base64 ciphertext → UTF-8 string.
pub fn decode_aes(secret_key: &str, data: &str) -> Option<String> {
    let data = percent_decode(data);
    let key = B64.decode(secret_key).ok()?;
    let ct = B64.decode(data.as_bytes()).ok()?;
    let pt = aes_cbc_decrypt(&key, &ZERO_IV, &ct).ok()?;
    String::from_utf8(pt).ok()
}

/// `decryptResp(key, data)` — like [`decode_aes`] but the key is used as raw UTF-8 bytes.
pub fn decode_resp_aes(key: &str, data: &str) -> Option<String> {
    let data = percent_decode(data);
    let ct = B64.decode(data.as_bytes()).ok()?;
    let pt = aes_cbc_decrypt(key.as_bytes(), &ZERO_IV, &ct).ok()?;
    String::from_utf8(pt).ok()
}

/// Port of `ParamsEncryptor` — builds `zcid`, `zcid_ext`, `enc_ver` and derives the
/// per-request `encryptKey` used to AES-encrypt the login/getserverinfo params.
pub struct ParamsEncryptor {
    pub zcid: String,
    pub zcid_ext: String,
    pub enc_ver: String,
    pub encrypt_key: String,
}

impl ParamsEncryptor {
    pub fn new(api_type: i64, imei: &str, first_launch_time: i64) -> Result<Self> {
        let zcid = Self::create_zcid(api_type, imei, first_launch_time)?;
        let zcid_ext = Self::random_string(None, None);
        let encrypt_key = Self::create_encrypt_key(&zcid, &zcid_ext)
            .ok_or_else(|| Error::Crypto("createEncryptKey failed".into()))?;
        Ok(Self { zcid, zcid_ext, enc_ver: "v2".into(), encrypt_key })
    }

    /// `createZcid` — AES-CBC(hex, uppercase) of `"{type},{imei},{firstLaunchTime}"` with the
    /// hard-coded key `3FC4F0D2AB50057BCE0D90D9187A22B1` (used as UTF-8 bytes → AES-256).
    fn create_zcid(api_type: i64, imei: &str, first_launch_time: i64) -> Result<String> {
        if api_type == 0 || imei.is_empty() || first_launch_time == 0 {
            return Err(Error::Crypto("createZcid: missing params".into()));
        }
        let msg = format!("{api_type},{imei},{first_launch_time}");
        Self::encode_aes_hex("3FC4F0D2AB50057BCE0D90D9187A22B1", &msg, true)
            .ok_or_else(|| Error::Crypto("createZcid: encodeAES failed".into()))
    }

    /// crypto-js `ParamsEncryptor.encodeAES(key, msg, "hex", uppercase)` — key as UTF-8 bytes,
    /// zero IV, CBC/PKCS7, ciphertext as (upper) hex.
    fn encode_aes_hex(key: &str, msg: &str, uppercase: bool) -> Option<String> {
        let ct = aes_cbc_encrypt(key.as_bytes(), &ZERO_IV, msg.as_bytes()).ok()?;
        let s = hex::encode(ct);
        Some(if uppercase { s.to_uppercase() } else { s })
    }

    /// `ParamsEncryptor.encodeAES(key, msg, "base64", false)` — UTF-8 key bytes, zero IV,
    /// CBC/PKCS7, ciphertext as base64. Used by the login param encryptor.
    pub fn encode_aes_base64(key: &str, msg: &str) -> Option<String> {
        let ct = aes_cbc_encrypt(key.as_bytes(), &ZERO_IV, msg.as_bytes()).ok()?;
        Some(B64.encode(ct))
    }

    /// Port of `createEncryptKey`: from `MD5(zcid_ext).toUpperCase()` (as `e`) and `zcid` (as `t`),
    /// take even chars of `e` (first 8) + even chars of `t` (first 12) + reversed odd chars of `t`
    /// (first 12). Retries up to 3 times (behaviour preserved; deterministic given inputs).
    fn create_encrypt_key(zcid: &str, zcid_ext: &str) -> Option<String> {
        let e = md5_hex(zcid_ext.as_bytes()).to_uppercase();
        let (even_e, _) = Self::process_str(&e);
        let (even_t, odd_t) = Self::process_str(zcid);
        if even_e.is_empty() || even_t.is_empty() || odd_t.is_empty() {
            return None;
        }
        let mut s = String::new();
        s.extend(even_e.iter().take(8));
        s.extend(even_t.iter().take(12));
        let mut rev_odd: Vec<char> = odd_t.clone();
        rev_odd.reverse();
        s.extend(rev_odd.iter().take(12));
        Some(s)
    }

    /// Split a string into (even-index chars, odd-index chars).
    fn process_str(e: &str) -> (Vec<char>, Vec<char>) {
        let mut even = Vec::new();
        let mut odd = Vec::new();
        for (i, c) in e.chars().enumerate() {
            if i % 2 == 0 {
                even.push(c);
            } else {
                odd.push(c);
            }
        }
        (even, odd)
    }

    /// Port of `ParamsEncryptor.randomString` — a hex string of random length in `[min,max]`.
    pub fn random_string(min: Option<usize>, max: Option<usize>) -> String {
        use rand::Rng;
        let n = min.unwrap_or(6);
        let a = match (min, max) {
            (Some(e), Some(t)) if t > e => t,
            _ => 12,
        };
        let mut rng = rand::thread_rng();
        let mut len = rng.gen_range(n..=a);
        if len > 12 {
            let mut out = String::new();
            while len > 0 {
                let take = if len > 12 { 12 } else { len };
                let frac: f64 = rng.gen();
                let s = format!("{:x}", (frac * (1u64 << 52) as f64) as u64);
                out.push_str(&s.chars().take(take).collect::<String>());
                len -= take;
            }
            out
        } else {
            let frac: f64 = rng.gen();
            let s = format!("{:x}", (frac * (1u64 << 52) as f64) as u64);
            s.chars().take(len).collect()
        }
    }

    pub fn get_params(&self) -> serde_json::Value {
        serde_json::json!({
            "zcid": self.zcid,
            "zcid_ext": self.zcid_ext,
            "enc_ver": self.enc_ver,
        })
    }
}

/// Port of `decodeEventData` — decrypt a websocket/control payload.
///
/// `encrypt` selects the transform:
///   - 0: `data` is plain JSON.
///   - 1: `data` is base64 of raw bytes (no AES), zlib-inflated.
///   - 2: AES-GCM decrypt then zlib-inflate.
///   - 3: AES-GCM decrypt, NO inflate.
///
/// AES-GCM layout: `[iv(16)][aad(16)][ciphertext+tag]`, key = base64-decode(cipher_key).
pub fn decode_event_data(
    data: &str,
    encrypt: i64,
    cipher_key: Option<&str>,
) -> Result<serde_json::Value> {
    if encrypt == 0 {
        return Ok(serde_json::from_str(data)?);
    }

    let decoded = if encrypt == 1 {
        B64.decode(data.as_bytes()).map_err(|e| Error::Crypto(e.to_string()))?
    } else {
        B64.decode(percent_decode(data).as_bytes()).map_err(|e| Error::Crypto(e.to_string()))?
    };

    let decrypted: Vec<u8> = if encrypt == 1 {
        decoded
    } else {
        let key_b64 = cipher_key.ok_or_else(|| Error::Crypto("missing cipher key".into()))?;
        if decoded.len() < 48 {
            return Err(Error::Crypto("invalid data length".into()));
        }
        let key = B64.decode(key_b64).map_err(|e| Error::Crypto(e.to_string()))?;
        aes_gcm_decrypt(&key, &decoded[0..16], &decoded[16..32], &decoded[32..])?
    };

    let decompressed = if encrypt == 3 {
        decrypted
    } else {
        zlib_inflate(&decrypted)?
    };

    let text = String::from_utf8(decompressed).map_err(|e| Error::Crypto(e.to_string()))?;
    Ok(serde_json::from_str(&text)?)
}

/// AES-GCM decrypt with a 16-byte nonce and 16-byte AAD, dispatching on key length.
fn aes_gcm_decrypt(key: &[u8], iv: &[u8], aad: &[u8], ct_with_tag: &[u8]) -> Result<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use aes_gcm::{AesGcm, Nonce};
    use cbc::cipher::consts::U16;

    let payload = Payload { msg: ct_with_tag, aad };
    match key.len() {
        16 => {
            type G = AesGcm<Aes128, U16>;
            let c = G::new_from_slice(key).map_err(|e| Error::Crypto(e.to_string()))?;
            c.decrypt(Nonce::<U16>::from_slice(iv), payload)
                .map_err(|e| Error::Crypto(format!("gcm: {e}")))
        }
        32 => {
            type G = AesGcm<Aes256, U16>;
            let c = G::new_from_slice(key).map_err(|e| Error::Crypto(e.to_string()))?;
            c.decrypt(Nonce::<U16>::from_slice(iv), payload)
                .map_err(|e| Error::Crypto(format!("gcm: {e}")))
        }
        n => Err(Error::Crypto(format!("unsupported GCM key length {n}"))),
    }
}

/// Tolerant inflate (equivalent of `pako.inflate`).
///
/// Zalo's compressed payloads are not consistently zlib-wrapped — some are raw DEFLATE (no
/// 2-byte zlib header + Adler-32). `ZlibDecoder` would misread the first bytes as a header and
/// then fail with "corrupt deflate stream". So we try zlib, then raw DEFLATE, then gzip, and
/// return the first that fully decodes. `pako.inflate` is similarly lenient about the wrapper.
fn zlib_inflate(data: &[u8]) -> Result<Vec<u8>> {
    use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
    use std::io::Read;

    // zlib (header + deflate + adler32).
    {
        let mut out = Vec::new();
        if ZlibDecoder::new(data).read_to_end(&mut out).is_ok() {
            return Ok(out);
        }
    }
    // raw DEFLATE (no wrapper) — `pako.inflateRaw` equivalent.
    {
        let mut out = Vec::new();
        if DeflateDecoder::new(data).read_to_end(&mut out).is_ok() {
            return Ok(out);
        }
    }
    // gzip (10-byte header + deflate + crc32).
    {
        let mut out = Vec::new();
        if GzDecoder::new(data).read_to_end(&mut out).is_ok() {
            return Ok(out);
        }
    }
    Err(Error::Crypto("inflate: not zlib/deflate/gzip".into()))
}

/// `decodeURIComponent` equivalent for the subset Zalo emits (`%XX` sequences).
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `generateZaloUUID(userAgent)` — `uuidv4 + "-" + MD5(userAgent)`.
pub fn generate_zalo_uuid(user_agent: &str) -> String {
    format!("{}-{}", uuid::Uuid::new_v4(), md5_hex(user_agent.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_aes_matches_cryptojs() {
        // Reference vector computed with the original zca-js crypto-js.
        let secret_key = "MDEyMzQ1Njc4OWFiY2RlZg==";
        let msg = r#"{"imei":"abc","ts":123}"#;
        let enc = encode_aes(secret_key, msg.as_bytes()).unwrap();
        assert_eq!(enc, "SupRqm01fmftUCNQ6n80svxSFLuKkXb5HQaDQIn2pj4=");
        // round-trip
        let dec = decode_aes(secret_key, &enc).unwrap();
        assert_eq!(dec, msg);
    }
}
