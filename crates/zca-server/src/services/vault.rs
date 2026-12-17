// SPDX-License-Identifier: GPL-3.0-or-later
//
// Vault — mã hoá dữ liệu nhạy cảm trước khi ghi vào SQLite (không lưu raw):
//   * credentials (cookie đăng nhập Zalo, imei) + imei thiết bị trong `meta`
//   * lịch sử Clipboard Manager
//
// Thuật toán: AES-256-GCM (mã hoá + xác thực, nonce ngẫu nhiên 96 bit mỗi lần ghi). Khoá con cho
// từng mục đích được dẫn xuất bằng HKDF-SHA-512 từ một KHOÁ CHÍNH; mã băm chống trùng clipboard dùng
// HMAC-SHA-512 (không lộ nội dung). AAD gắn bản mã với vị trí của nó (vd "credentials:<session>:cookie")
// → không chép bản mã từ dòng này sang dòng khác được.
//
// Khoá chính (ưu tiên):
//   1. biến môi trường ZCA_MASTER_KEY (chuỗi bí mật bất kỳ, đủ dài)
//   2. file ZCA_MASTER_KEY_FILE, mặc định ~/.config/Zacord/vault.key (64 byte ngẫu nhiên, quyền 0600,
//      tự tạo lần đầu). Cố ý để NGOÀI thư mục data/ → chép riêng zca.db / file sao lưu .7z không giải mã được.
//   Mất khoá chính ⇒ không đọc lại được cookie (phải đăng nhập QR lại) và lịch sử clipboard.
//
// Bản sao lưu .7z mang lịch sử clipboard sang máy khác bằng MẬT KHẨU: nội dung được giải mã bằng khoá
// máy này rồi mã hoá lại bằng khoá sinh từ mật khẩu — PBKDF2-HMAC-SHA-512 (salt ngẫu nhiên, 210 000 vòng)
// → AES-256-GCM (`BackupCipher`). Máy mới nhập đúng mật khẩu → giải mã rồi mã hoá lại bằng khoá của nó.
//
// Định dạng lưu: "enc:v1:" + base64(nonce ‖ ciphertext ‖ tag). Giá trị không có tiền tố = dữ liệu cũ
// chưa mã hoá (đọc được để chuyển đổi, rồi được mã hoá lại khi khởi động — xem Store::encrypt_legacy).

use std::path::PathBuf;
use std::sync::OnceLock;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha512;

const PREFIX: &str = "enc:v1:";

/// Mục đích dùng khoá — mỗi mục đích một khoá con riêng.
#[derive(Clone, Copy, Debug)]
pub enum Purpose {
    Credentials,
    Clipboard,
}

struct Keys {
    credentials: Aes256Gcm,
    clipboard: Aes256Gcm,
    hash_key: [u8; 64],
}

static KEYS: OnceLock<Keys> = OnceLock::new();

fn derive(master: &[u8]) -> Keys {
    let hk = Hkdf::<Sha512>::new(Some(b"zacord-vault-v1"), master);
    let mut k_cred = [0u8; 32];
    let mut k_clip = [0u8; 32];
    let mut hash_key = [0u8; 64];
    hk.expand(b"zacord/credentials/aes-256-gcm", &mut k_cred).expect("hkdf");
    hk.expand(b"zacord/clipboard/aes-256-gcm", &mut k_clip).expect("hkdf");
    hk.expand(b"zacord/clipboard/hmac-sha512", &mut hash_key).expect("hkdf");
    Keys {
        credentials: Aes256Gcm::new_from_slice(&k_cred).expect("key 32B"),
        clipboard: Aes256Gcm::new_from_slice(&k_clip).expect("key 32B"),
        hash_key,
    }
}

/// Đường dẫn file khoá chính mặc định.
pub fn key_file() -> PathBuf {
    if let Some(p) = std::env::var_os("ZCA_MASTER_KEY_FILE") {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("Zacord").join("vault.key")
}

fn load_or_create_master() -> anyhow::Result<Vec<u8>> {
    if let Ok(k) = std::env::var("ZCA_MASTER_KEY") {
        let k = k.trim().to_string();
        anyhow::ensure!(k.len() >= 16, "ZCA_MASTER_KEY quá ngắn (cần ≥16 ký tự)");
        return Ok(k.into_bytes());
    }
    let path = key_file();
    if let Ok(text) = std::fs::read_to_string(&path) {
        let key = B64.decode(text.trim()).map_err(|e| anyhow::anyhow!("File khoá {} hỏng: {e}", path.display()))?;
        anyhow::ensure!(key.len() >= 32, "File khoá {} quá ngắn", path.display());
        return Ok(key);
    }
    let mut key = vec![0u8; 64];
    rand::thread_rng().fill_bytes(&mut key);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    write_private(&path, &B64.encode(&key))?;
    tracing::info!("Đã tạo khoá mã hoá mới: {}", path.display());
    Ok(key)
}

#[cfg(unix)]
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(text.as_bytes())
}

#[cfg(not(unix))]
fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text)
}

/// Nạp khoá (gọi trước khi đọc/ghi dữ liệu mã hoá; gọi lại nhiều lần không sao).
pub fn init() -> anyhow::Result<()> {
    if KEYS.get().is_some() {
        return Ok(());
    }
    // Test: khoá cố định, không đụng file của người dùng.
    let master = if cfg!(test) { b"zacord-test-master-key-0123456789".to_vec() } else { load_or_create_master()? };
    let _ = KEYS.set(derive(&master));
    Ok(())
}

fn keys() -> &'static Keys {
    if KEYS.get().is_none() {
        if let Err(e) = init() {
            panic!("Không nạp được khoá mã hoá: {e}");
        }
    }
    KEYS.get().unwrap()
}

fn cipher(purpose: Purpose) -> &'static Aes256Gcm {
    let k = keys();
    match purpose {
        Purpose::Credentials => &k.credentials,
        Purpose::Clipboard => &k.clipboard,
    }
}

pub fn is_encrypted(stored: &str) -> bool {
    stored.starts_with(PREFIX)
}

/// Mã hoá `plain`; `aad` = ngữ cảnh (vị trí lưu) — phải trùng khi giải mã.
pub fn encrypt(purpose: Purpose, aad: &str, plain: &str) -> String {
    seal(cipher(purpose), aad, plain)
}

fn seal(cipher: &Aes256Gcm, aad: &str, plain: &str) -> String {
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: plain.as_bytes(), aad: aad.as_bytes() })
        .expect("AES-GCM encrypt");
    let mut out = nonce.to_vec();
    out.extend_from_slice(&ct);
    format!("{PREFIX}{}", B64.encode(out))
}

/// Giải mã. Giá trị cũ chưa mã hoá (không có tiền tố) được trả nguyên văn.
pub fn decrypt(purpose: Purpose, aad: &str, stored: &str) -> Result<String, String> {
    open(cipher(purpose), aad, stored)
}

fn open(cipher: &Aes256Gcm, aad: &str, stored: &str) -> Result<String, String> {
    let Some(b64) = stored.strip_prefix(PREFIX) else { return Ok(stored.to_string()) };
    let raw = B64.decode(b64).map_err(|e| format!("bản mã hỏng: {e}"))?;
    if raw.len() < 12 + 16 {
        return Err("bản mã quá ngắn".into());
    }
    let (nonce, ct) = raw.split_at(12);
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: aad.as_bytes() })
        .map_err(|_| "sai khoá hoặc dữ liệu bị sửa".to_string())?;
    String::from_utf8(plain).map_err(|e| e.to_string())
}

/// Số vòng PBKDF2-HMAC-SHA-512 cho mật khẩu sao lưu (mức OWASP khuyến nghị).
pub const BACKUP_KDF_ITERS: u32 = 210_000;
/// Chuỗi kiểm tra mật khẩu (mã hoá sẵn trong bản sao lưu) — sai mật khẩu thì giải mã thất bại.
const BACKUP_CHECK: &str = "zacord-backup-v1";

/// Khoá AES-256-GCM sinh từ mật khẩu sao lưu.
pub struct BackupCipher(Aes256Gcm);

impl BackupCipher {
    pub fn new(password: &str, salt: &[u8], iterations: u32) -> Self {
        let mut key = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha512>(password.as_bytes(), salt, iterations, &mut key);
        BackupCipher(Aes256Gcm::new_from_slice(&key).expect("key 32B"))
    }

    pub fn random_salt() -> Vec<u8> {
        let mut salt = vec![0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt);
        salt
    }

    pub fn encrypt(&self, aad: &str, plain: &str) -> String {
        seal(&self.0, aad, plain)
    }

    pub fn decrypt(&self, aad: &str, stored: &str) -> Result<String, String> {
        if !is_encrypted(stored) {
            return Err("dữ liệu sao lưu không được mã hoá".into());
        }
        open(&self.0, aad, stored)
    }

    /// Bản mã của chuỗi kiểm tra — lưu kèm bản sao lưu.
    pub fn check_token(&self) -> String {
        self.encrypt("backup:check", BACKUP_CHECK)
    }

    pub fn verify(&self, token: &str) -> bool {
        self.decrypt("backup:check", token).is_ok_and(|t| t == BACKUP_CHECK)
    }
}

/// HMAC-SHA-512 (hex) của nội dung clipboard — khoá chống trùng mà không lưu nội dung gốc.
pub fn clip_hash(text: &str) -> String {
    let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(&keys().hash_key).expect("hmac key");
    mac.update(text.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_tamper() {
        let enc = encrypt(Purpose::Credentials, "credentials:s1:cookie", "[{\"name\":\"zpw_sek\"}]");
        assert!(is_encrypted(&enc));
        assert!(!enc.contains("zpw_sek"));
        assert_eq!(decrypt(Purpose::Credentials, "credentials:s1:cookie", &enc).unwrap(), "[{\"name\":\"zpw_sek\"}]");
        // Sai ngữ cảnh / sai mục đích / bị sửa → lỗi.
        assert!(decrypt(Purpose::Credentials, "credentials:s2:cookie", &enc).is_err());
        assert!(decrypt(Purpose::Clipboard, "credentials:s1:cookie", &enc).is_err());
        let mut bad = enc.clone();
        bad.pop();
        bad.push('A');
        assert!(decrypt(Purpose::Credentials, "credentials:s1:cookie", &bad).is_err());
        // Mỗi lần mã hoá một nonce khác.
        assert_ne!(enc, encrypt(Purpose::Credentials, "credentials:s1:cookie", "[{\"name\":\"zpw_sek\"}]"));
        // Dữ liệu cũ chưa mã hoá đọc nguyên văn.
        assert_eq!(decrypt(Purpose::Credentials, "x", "plain").unwrap(), "plain");
        assert_eq!(clip_hash("a"), clip_hash("a"));
        assert_ne!(clip_hash("a"), clip_hash("b"));
        assert_eq!(clip_hash("a").len(), 128);
    }

    #[test]
    fn backup_password_cipher() {
        let salt = BackupCipher::random_salt();
        let c = BackupCipher::new("mật khẩu đúng", &salt, 1000);
        let token = c.check_token();
        assert!(c.verify(&token));
        assert!(!BackupCipher::new("sai", &salt, 1000).verify(&token));
        assert!(!BackupCipher::new("mật khẩu đúng", &BackupCipher::random_salt(), 1000).verify(&token));
        let enc = c.encrypt("backup:clipboard", "nội dung");
        assert_eq!(c.decrypt("backup:clipboard", &enc).unwrap(), "nội dung");
        // Khoá máy không giải mã được bản mã sao lưu và ngược lại.
        assert!(decrypt(Purpose::Clipboard, "backup:clipboard", &enc).is_err());
    }
}
