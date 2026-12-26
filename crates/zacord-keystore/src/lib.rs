// SPDX-License-Identifier: GPL-3.0-or-later
//
// Khoá chính của Zacord — MỘT khoá ngẫu nhiên 64 byte, mọi secret khác (cookie Zalo, khoá phiên Telegram / Lotus,
// lịch sử clipboard, mã gọi máy chủ nội bộ) đều được mã hoá bằng / sinh ra từ nó. Nơi giữ khoá, theo thứ tự:
//
//   1. biến môi trường ZCA_MASTER_KEY (chuỗi bất kỳ ≥ 16 ký tự) — máy chủ không có màn hình, CI;
//   2. kho khoá của hệ điều hành:
//        Linux    Secret Service (GNOME Keyring, KWallet của Plasma 5.97+ / 6, KeePassXC…); không có thì gọi thẳng
//                 KWallet đời cũ qua D-Bus (org.kde.kwalletd6 / kwalletd5)
//        Windows  Credential Manager
//        macOS    Keychain
//   3. không có kho nào → tệp `vault.key` (quyền 0600) trong thư mục cấu hình như các bản trước, kèm cảnh báo.
//
// Bản cũ để khoá ở `vault.key`: lần chạy đầu khoá được chép vào kho, ĐỌC LẠI để kiểm tra rồi mới xoá tệp; để lại
// tệp đánh dấu `vault.key.moved` (không chứa bí mật). Đã có dấu mà kho không mở được (bị khoá, bị từ chối, mất
// dịch vụ) → báo lỗi, KHÔNG tự tạo khoá mới: khoá mới sẽ làm mọi dữ liệu đã mã hoá thành rác.
//
// Bốn tiến trình (giao diện + ba máy chủ) cùng gọi vào đây lúc khởi động → một tệp khoá (`keystore.lock`) bảo đảm
// chỉ một tiến trình tạo / chuyển khoá, các tiến trình còn lại đọc đúng khoá đó.
//
// ZACORD_KEYSTORE=file: bỏ qua kho hệ điều hành (chạy thử với thư mục cấu hình tạm, không đụng kho thật).

use std::path::PathBuf;
use std::sync::OnceLock;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use hkdf::Hkdf;
use sha2::Sha512;

mod os;

const PREFIX: &str = "enc:v1:";
/// Tên mục trong kho hệ điều hành.
pub(crate) const SERVICE: &str = "Zacord";
pub(crate) const ACCOUNT: &str = "master-key";

/// Nơi đang giữ khoá chính.
#[derive(Clone, Debug, PartialEq)]
pub enum Backend {
    /// Biến môi trường ZCA_MASTER_KEY.
    Env,
    /// Kho của hệ điều hành (tên để hiện cho người dùng).
    Os(&'static str),
    /// Tệp `vault.key` — máy không có kho khoá nào.
    File,
}

pub struct Keystore {
    master: Vec<u8>,
    backend: Backend,
}

static STORE: OnceLock<Result<Keystore, String>> = OnceLock::new();

/// Khoá chính (nạp một lần cho cả tiến trình). Lỗi = câu tiếng Việt hiện được cho người dùng.
pub fn get() -> Result<&'static Keystore, String> {
    STORE.get_or_init(load).as_ref().map_err(String::clone)
}

impl Keystore {
    pub fn master(&self) -> &[u8] {
        &self.master
    }

    pub fn backend(&self) -> &Backend {
        &self.backend
    }

    fn expand(&self, info: &str, out: &mut [u8]) {
        Hkdf::<Sha512>::new(Some(b"zacord-vault-v1"), &self.master).expand(info.as_bytes(), out).expect("hkdf");
    }

    /// Mã mà giao diện gửi kèm mọi request tới ba máy chủ nội bộ (header `X-Zacord-Token`). Sinh từ khoá chính nên
    /// tiến trình nào đọc được kho mới biết; không ghi ra đĩa.
    pub fn api_token(&self) -> String {
        let mut raw = [0u8; 32];
        self.expand("zacord/local-api/token-v1", &mut raw);
        raw.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Bộ mã hoá AES-256-GCM cho một mục đích (vd "telegram-session") — mỗi mục đích một khoá con.
    pub fn cipher(&self, purpose: &str) -> Cipher {
        let mut key = [0u8; 32];
        self.expand(&format!("zacord/{purpose}/aes-256-gcm"), &mut key);
        Cipher(Aes256Gcm::new_from_slice(&key).expect("key 32B"))
    }
}

pub struct Cipher(Aes256Gcm);

impl Cipher {
    /// Mã hoá → "enc:v1:" + base64(nonce ‖ bản mã ‖ thẻ). `aad` = nơi lưu, phải trùng khi giải mã.
    pub fn seal(&self, aad: &str, plain: &str) -> String {
        let mut nonce = [0u8; 12];
        getrandom::getrandom(&mut nonce).expect("số ngẫu nhiên của hệ điều hành");
        let ct = self.0.encrypt(Nonce::from_slice(&nonce), Payload { msg: plain.as_bytes(), aad: aad.as_bytes() }).expect("AES-GCM");
        let mut out = nonce.to_vec();
        out.extend_from_slice(&ct);
        format!("{PREFIX}{}", B64.encode(out))
    }

    pub fn open(&self, aad: &str, stored: &str) -> Result<String, String> {
        let b64 = stored.strip_prefix(PREFIX).ok_or("không phải bản mã")?;
        let raw = B64.decode(b64).map_err(|e| format!("bản mã hỏng: {e}"))?;
        if raw.len() < 12 + 16 {
            return Err("bản mã quá ngắn".into());
        }
        let (nonce, ct) = raw.split_at(12);
        let plain = self
            .0
            .decrypt(Nonce::from_slice(nonce), Payload { msg: ct, aad: aad.as_bytes() })
            .map_err(|_| "sai khoá hoặc dữ liệu bị sửa".to_string())?;
        String::from_utf8(plain).map_err(|e| e.to_string())
    }
}

/// Đọc một tệp secret (vd tệp phiên) đã mã hoá bằng khoá con `purpose` → (nội dung, tệp còn ở dạng CHƯA mã hoá của bản
/// cũ?). `Ok(None)` = chưa có tệp. Lỗi = không giải mã được (sai khoá / tệp bị sửa) — tệp được giữ nguyên.
pub fn read_sealed_file(path: &std::path::Path, purpose: &str) -> Result<Option<(String, bool)>, String> {
    let Ok(text) = std::fs::read_to_string(path) else { return Ok(None) };
    let text = text.trim();
    if !is_sealed(text) {
        return Ok(Some((text.to_string(), true)));
    }
    get()?.cipher(purpose).open(purpose, text).map(|plain| Some((plain, false)))
}

/// Ghi tệp secret: mã hoá bằng khoá con `purpose`, quyền 0600, ghi tạm rồi đổi tên.
pub fn write_sealed_file(path: &std::path::Path, purpose: &str, plain: &str) -> Result<(), String> {
    let sealed = get()?.cipher(purpose).seal(purpose, plain);
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    write_private(&tmp, &sealed).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| format!("không ghi được {}: {e}", path.display()))
}

pub fn is_sealed(stored: &str) -> bool {
    stored.starts_with(PREFIX)
}

/// So hai chuỗi không lộ vị trí khác nhau qua thời gian chạy (kiểm tra mã gọi máy chủ).
pub fn same_token(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Thư mục cấu hình của Zacord: `$XDG_CONFIG_HOME/Zacord` hoặc `~/.config/Zacord` (Windows: hồ sơ người dùng).
pub fn config_dir() -> PathBuf {
    let home = || std::env::var_os("HOME").filter(|h| !h.is_empty()).or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home().map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Zacord")
}

fn key_file() -> PathBuf {
    std::env::var_os("ZCA_MASTER_KEY_FILE").map(PathBuf::from).unwrap_or_else(|| config_dir().join("vault.key"))
}

fn marker_file() -> PathBuf {
    config_dir().join("vault.key.moved")
}

/// Tệp khoá của các bản trước. Bản Windows cũ không thấy `HOME` nên ghi vào `./Zacord/vault.key` cạnh dữ liệu.
fn legacy_files() -> Vec<PathBuf> {
    let mut out = vec![key_file()];
    for dir in [std::env::current_dir().ok(), std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Zacord"))].into_iter().flatten() {
        let old = dir.join("Zacord").join("vault.key");
        if !out.contains(&old) {
            out.push(old);
        }
    }
    out
}

/// Khoá trong tệp (base64 của ≥ 32 byte) → (đường dẫn, chuỗi base64).
fn read_legacy() -> Result<Option<(PathBuf, String)>, String> {
    for path in legacy_files() {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let text = text.trim().to_string();
        decode(&text).map_err(|e| format!("Tệp khoá {} hỏng: {e}", path.display()))?;
        return Ok(Some((path, text)));
    }
    Ok(None)
}

fn decode(text: &str) -> Result<Vec<u8>, String> {
    let key = B64.decode(text.trim()).map_err(|e| e.to_string())?;
    if key.len() < 32 {
        return Err("khoá quá ngắn".into());
    }
    Ok(key)
}

fn new_key() -> String {
    let mut key = [0u8; 64];
    getrandom::getrandom(&mut key).expect("số ngẫu nhiên của hệ điều hành");
    B64.encode(key)
}

fn write_private(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(text.as_bytes())
}

fn load() -> Result<Keystore, String> {
    if let Ok(k) = std::env::var("ZCA_MASTER_KEY") {
        let k = k.trim().to_string();
        if k.len() < 16 {
            return Err("ZCA_MASTER_KEY quá ngắn (cần ≥ 16 ký tự)".into());
        }
        return Ok(Keystore { master: k.into_bytes(), backend: Backend::Env });
    }
    let dir = config_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Không tạo được thư mục {}: {e}", dir.display()))?;
    // Một tiến trình tạo / chuyển khoá tại một thời điểm; tệp khoá tự nhả khi đóng.
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("keystore.lock"));
    if let Ok(lock) = &lock {
        let _ = lock.lock();
    }
    let forced_file = std::env::var("ZACORD_KEYSTORE").is_ok_and(|v| v.eq_ignore_ascii_case("file"));
    let store = if forced_file { Err(os::Unavailable("ZACORD_KEYSTORE=file".into())) } else { os::open() };
    let (text, backend) = resolve(store, forced_file)?;
    Ok(Keystore { master: decode(&text).map_err(|e| format!("Khoá của Zacord hỏng: {e}"))?, backend })
}

fn resolve(store: Result<Box<dyn os::SecretStore>, os::Unavailable>, forced_file: bool) -> Result<(String, Backend), String> {
    let legacy = read_legacy()?;
    let moved = marker_file().exists();
    let store = match store {
        Ok(s) => s,
        Err(os::Unavailable(why)) => {
            // Không có kho khoá nào → tệp khoá như các bản trước.
            if let Some((_, text)) = legacy {
                return Ok((text, Backend::File));
            }
            if moved && !forced_file {
                return Err(format!(
                    "Khoá của Zacord đang nằm trong kho khoá của hệ điều hành nhưng không kết nối được kho ({why}). \
                     Hãy bật lại kho khoá (GNOME Keyring / KWallet) rồi mở lại Zacord."
                ));
            }
            let text = new_key();
            write_private(&key_file(), &text).map_err(|e| format!("Không ghi được tệp khoá {}: {e}", key_file().display()))?;
            return Ok((text, Backend::File));
        }
    };
    let name = store.name();
    let stored = match store.get() {
        Ok(v) => v.filter(|t| decode(t).is_ok()),
        Err(e) => {
            // Có kho nhưng không đọc được (đang khoá, người dùng từ chối…).
            return match legacy {
                Some((_, text)) => {
                    eprintln!("zacord: chưa chuyển được khoá vào {name} ({e}) — tạm dùng tệp khoá");
                    Ok((text, Backend::File))
                }
                None => Err(format!("Không mở được {name}, nơi giữ khoá của Zacord: {e}. Hãy mở khoá kho rồi mở lại Zacord.")),
            };
        }
    };
    let mark = || {
        let _ = std::fs::write(marker_file(), format!("Khoá của Zacord đã được chuyển vào {name}. Tệp này không chứa bí mật.\n"));
    };
    let put = |text: &str| -> Result<(), String> {
        store.set(text)?;
        // Ghi xong phải đọc lại được đúng giá trị mới coi là đã cất.
        match store.get() {
            Ok(Some(back)) if back == text => Ok(()),
            Ok(_) => Err("đọc lại không khớp".into()),
            Err(e) => Err(e),
        }
    };
    match (legacy, stored) {
        // Bản cũ còn tệp khoá: khoá trong tệp là khoá của dữ liệu đang có → cất vào kho rồi xoá tệp.
        (Some((path, text)), stored) => {
            if stored.as_deref() != Some(text.as_str()) {
                if let Err(e) = put(&text) {
                    eprintln!("zacord: chưa chuyển được khoá vào {name} ({e}) — tạm dùng tệp khoá");
                    return Ok((text, Backend::File));
                }
            }
            mark();
            if let Err(e) = std::fs::remove_file(&path) {
                eprintln!("zacord: đã cất khoá vào {name} nhưng chưa xoá được {}: {e}", path.display());
            } else {
                eprintln!("zacord: đã chuyển khoá vào {name} và xoá {}", path.display());
            }
            Ok((text, Backend::Os(name)))
        }
        (None, Some(text)) => {
            if !moved {
                mark();
            }
            Ok((text, Backend::Os(name)))
        }
        (None, None) => {
            if moved {
                eprintln!("zacord: {name} không còn khoá của Zacord — tạo khoá mới, các kênh sẽ phải đăng nhập lại");
            }
            let text = new_key();
            put(&text).map_err(|e| format!("Không cất được khoá vào {name}: {e}"))?;
            mark();
            Ok((text, Backend::Os(name)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Kho giả: giá trị + cờ "đang khoá".
    struct Fake(Arc<Mutex<(Option<String>, bool)>>);

    impl os::SecretStore for Fake {
        fn name(&self) -> &'static str {
            "kho thử"
        }
        fn get(&self) -> Result<Option<String>, String> {
            let s = self.0.lock().unwrap();
            if s.1 { Err("đang khoá".into()) } else { Ok(s.0.clone()) }
        }
        fn set(&self, value: &str) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            if s.1 {
                return Err("đang khoá".into());
            }
            s.0 = Some(value.to_string());
            Ok(())
        }
    }

    #[test]
    fn key_moves_into_os_store_and_never_regenerates_silently() {
        let dir = std::env::temp_dir().join(format!("zacord-keystore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // SAFETY: test duy nhất của crate đụng biến môi trường.
        unsafe {
            std::env::set_var("XDG_CONFIG_HOME", &dir);
            std::env::remove_var("ZCA_MASTER_KEY_FILE");
            std::env::remove_var("LOCALAPPDATA");
        }
        let cwd = dir.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        std::env::set_current_dir(&cwd).unwrap();
        let state = Arc::new(Mutex::new((None, false)));
        let store = || Ok(Box::new(Fake(state.clone())) as Box<dyn os::SecretStore>);
        let none = || Err(os::Unavailable("không có dịch vụ".into()));

        // Bản cũ: tệp khoá → chuyển vào kho, xoá tệp, để lại dấu.
        let old = new_key();
        write_private(&key_file(), &old).unwrap();
        assert_eq!(resolve(store(), false).unwrap(), (old.clone(), Backend::Os("kho thử")));
        assert!(!key_file().exists() && marker_file().exists());
        assert_eq!(state.lock().unwrap().0.as_deref(), Some(old.as_str()));
        // Lần sau đọc từ kho.
        assert_eq!(resolve(store(), false).unwrap().0, old);
        // Kho bị khoá / biến mất sau khi đã chuyển → lỗi, không tạo khoá mới, không sinh tệp.
        state.lock().unwrap().1 = true;
        assert!(resolve(store(), false).unwrap_err().contains("mở khoá"));
        assert!(resolve(none(), false).is_err());
        assert!(!key_file().exists());
        state.lock().unwrap().1 = false;
        assert_eq!(resolve(store(), false).unwrap().0, old);

        // Kho đang khoá lúc chuyển → dùng tạm tệp, giữ nguyên tệp.
        let _ = std::fs::remove_file(marker_file());
        *state.lock().unwrap() = (None, true);
        write_private(&key_file(), &old).unwrap();
        assert_eq!(resolve(store(), false).unwrap(), (old.clone(), Backend::File));
        assert!(key_file().exists());

        // Bản Windows cũ ghi khoá vào ./Zacord/vault.key.
        std::fs::remove_file(key_file()).unwrap();
        *state.lock().unwrap() = (None, false);
        let win = cwd.join("Zacord").join("vault.key");
        write_private(&win, &old).unwrap();
        assert_eq!(resolve(store(), false).unwrap().0, old);
        assert!(!win.exists());

        // Máy mới có kho: tạo khoá trong kho, không ghi tệp. Máy không có kho: tệp khoá.
        let _ = std::fs::remove_file(marker_file());
        *state.lock().unwrap() = (None, false);
        let (fresh, backend) = resolve(store(), false).unwrap();
        assert!(backend == Backend::Os("kho thử") && fresh != old && !key_file().exists());
        let _ = std::fs::remove_file(marker_file());
        let (file_key, backend) = resolve(none(), false).unwrap();
        assert_eq!(backend, Backend::File);
        assert_eq!(resolve(none(), false).unwrap().0, file_key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subkeys_tokens_and_sealing() {
        let ks = Keystore { master: vec![7u8; 64], backend: Backend::File };
        let (a, b) = (ks.cipher("telegram-session"), ks.cipher("lotus-session"));
        let sealed = a.seal("tệp", "{\"authKey\":\"abc\"}");
        assert!(is_sealed(&sealed) && !sealed.contains("authKey"));
        assert_eq!(a.open("tệp", &sealed).unwrap(), "{\"authKey\":\"abc\"}");
        assert!(a.open("tệp khác", &sealed).is_err() && b.open("tệp", &sealed).is_err());
        assert!(a.open("tệp", "{\"authKey\":1}").is_err());
        let token = ks.api_token();
        assert_eq!(token.len(), 64);
        let flipped = format!("{}{}", if token.starts_with('0') { '1' } else { '0' }, &token[1..]);
        assert!(same_token(&token, &ks.api_token()) && !same_token(&token, "") && !same_token(&token, &flipped));
        assert_ne!(Keystore { master: vec![8u8; 64], backend: Backend::File }.api_token(), token);
    }
}
