// SPDX-License-Identifier: GPL-3.0-or-later
//
// Kho bảo mật ("secure folder") — bản demo của tính năng Lotus Chat 4.0.0 cùng tên.
//
// Bằng chứng trong Lotus.exe (xem docs/RE-LotusChat.md mục 6):
//   RPC   messages.getSecureFolderPassword / setSecureFolderPassword / changeSecureFolderPassword /
//         deleteSecureFolderPassword / resetSecureFolderPassword, messages.setSecretArchived,
//         ApiWrap::getDialogSecretArchive (→ messages.peerDialogs), ApiWrap::getArchivedPasscode
//   Kiểu  secureFolderPassword / secureFolderPasswordEmpty, inputPeerSecretArchived, updateSecretArchive,
//         update{Change,Delete,Reset}SecureFolderPassword
//   UI    ArchivedPasscodeBox, PasswordChats::details::ChatPassSubmit::getOTPchangePasscode,
//         "Mã khóa kho bảo mật", "Mật khẩu gồm 6 số, không nhận chữ hoặc ký tự đặc biệt.",
//         "Bạn đã nhập sai quá nhiều. Vui lòng thử lại sau", "Đặt lại mã khóa kho bảo mật" (qua OTP).
//
// Quy tắc ở đây là của Locord (Lotus không lộ số lần thử / thời gian khoá trong binary):
// 5 lần sai → khoá 5 phút; OTP 6 số, sống 5 phút; mã khóa lưu dạng SHA-256 lặp có muối.

use std::collections::HashSet;

pub const PIN_LEN: usize = 6;
pub const MAX_FAILS: u32 = 5;
pub const LOCKOUT_MS: i64 = 5 * 60_000;
pub const OTP_TTL_MS: i64 = 5 * 60_000;
const KDF_ROUNDS: u32 = 20_000;

#[derive(Default)]
pub struct Vault {
    salt: [u8; 16],
    hash: Option<[u8; 32]>,
    /// convId đang nằm trong kho (ẩn khỏi GET /conversations).
    pub hidden: HashSet<String>,
    fails: u32,
    locked_until: i64,
    otp: Option<(String, i64)>, // (mã, hết hạn lúc)
}

#[derive(Debug, PartialEq)]
pub enum VaultError {
    /// Mã khóa phải gồm đúng 6 chữ số.
    BadFormat,
    /// Chưa đặt mã khóa (thao tác cần mã khóa).
    NoPin,
    /// Đã có mã khóa (đặt mới phải đi qua đổi / đặt lại).
    HasPin,
    /// Sai mã — còn `left` lần thử trước khi bị khoá.
    Wrong { left: u32 },
    /// Sai quá nhiều — thử lại sau `retry_ms`.
    LockedOut { retry_ms: i64 },
    /// OTP sai / hết hạn / chưa xin.
    BadOtp,
}

impl VaultError {
    /// (mã HTTP, thông điệp tiếng Việt — câu chữ lấy theo Lotus Chat khi có).
    pub fn http(&self) -> (&'static str, String) {
        match self {
            VaultError::BadFormat => ("400 Bad Request", "Mật khẩu gồm 6 số, không nhận chữ hoặc ký tự đặc biệt.".into()),
            VaultError::NoPin => ("409 Conflict", "Chưa đặt mã khóa kho bảo mật.".into()),
            VaultError::HasPin => ("409 Conflict", "Kho bảo mật đã có mã khóa.".into()),
            VaultError::Wrong { left } => ("403 Forbidden", format!("Sai mã bảo vệ (còn {left} lần thử).")),
            VaultError::LockedOut { retry_ms } => (
                "429 Too Many Requests",
                format!("Bạn đã nhập sai quá nhiều. Vui lòng thử lại sau {} giây.", (retry_ms + 999) / 1000),
            ),
            VaultError::BadOtp => ("403 Forbidden", "Mã OTP không đúng hoặc đã hết hạn.".into()),
        }
    }
}

pub fn valid_pin(pin: &str) -> bool {
    pin.len() == PIN_LEN && pin.bytes().all(|b| b.is_ascii_digit())
}

impl Vault {
    pub fn has_pin(&self) -> bool {
        self.hash.is_some()
    }

    /// Còn bị khoá do sai nhiều lần tới lúc nào (0 = không khoá).
    pub fn locked_until(&self, now: i64) -> i64 {
        if self.locked_until > now { self.locked_until } else { 0 }
    }

    fn derive(salt: &[u8; 16], pin: &str) -> [u8; 32] {
        let mut buf = Vec::with_capacity(16 + 32 + PIN_LEN);
        buf.extend_from_slice(salt);
        buf.extend_from_slice(pin.as_bytes());
        let mut h = sha256(&buf);
        for _ in 0..KDF_ROUNDS {
            buf.clear();
            buf.extend_from_slice(salt);
            buf.extend_from_slice(&h);
            buf.extend_from_slice(pin.as_bytes());
            h = sha256(&buf);
        }
        h
    }

    fn store(&mut self, pin: &str) {
        self.salt = random_bytes();
        self.hash = Some(Self::derive(&self.salt, pin));
        self.fails = 0;
        self.locked_until = 0;
    }

    /// Kiểm tra mã khóa, có đếm số lần sai + khoá tạm.
    pub fn verify(&mut self, pin: &str, now: i64) -> Result<(), VaultError> {
        let Some(hash) = self.hash else { return Err(VaultError::NoPin) };
        if self.locked_until > now {
            return Err(VaultError::LockedOut { retry_ms: self.locked_until - now });
        }
        if valid_pin(pin) && ct_eq(&Self::derive(&self.salt, pin), &hash) {
            self.fails = 0;
            return Ok(());
        }
        self.fails += 1;
        if self.fails >= MAX_FAILS {
            self.fails = 0;
            self.locked_until = now + LOCKOUT_MS;
            return Err(VaultError::LockedOut { retry_ms: LOCKOUT_MS });
        }
        Err(VaultError::Wrong { left: MAX_FAILS - self.fails })
    }

    /// messages.setSecureFolderPassword — chỉ khi chưa có mã.
    pub fn set(&mut self, pin: &str) -> Result<(), VaultError> {
        if self.has_pin() {
            return Err(VaultError::HasPin);
        }
        if !valid_pin(pin) {
            return Err(VaultError::BadFormat);
        }
        self.store(pin);
        Ok(())
    }

    /// messages.changeSecureFolderPassword.
    pub fn change(&mut self, current: &str, new: &str, now: i64) -> Result<(), VaultError> {
        if !valid_pin(new) {
            return Err(VaultError::BadFormat);
        }
        self.verify(current, now)?;
        self.store(new);
        Ok(())
    }

    /// messages.deleteSecureFolderPassword — bỏ mã khóa; các hội thoại trong kho trả về danh sách
    /// chính (không còn gì bảo vệ chúng). Trả về các convId vừa được thả ra.
    pub fn delete(&mut self, current: &str, now: i64) -> Result<Vec<String>, VaultError> {
        self.verify(current, now)?;
        self.hash = None;
        self.otp = None;
        Ok(self.hidden.drain().collect())
    }

    /// "Quên mã khóa?" — sinh OTP (bản thật gửi SMS về số đăng ký; demo in ra log server).
    pub fn issue_otp(&mut self, now: i64) -> Result<String, VaultError> {
        if !self.has_pin() {
            return Err(VaultError::NoPin);
        }
        let r = random_bytes();
        let n = u32::from_le_bytes([r[0], r[1], r[2], r[3]]) % 1_000_000;
        let code = format!("{n:06}");
        self.otp = Some((code.clone(), now + OTP_TTL_MS));
        Ok(code)
    }

    /// messages.resetSecureFolderPassword — đặt mã mới bằng OTP; xoá cả khoá tạm do sai nhiều lần.
    pub fn reset(&mut self, otp: &str, new: &str, now: i64) -> Result<(), VaultError> {
        if !self.has_pin() {
            return Err(VaultError::NoPin);
        }
        if !valid_pin(new) {
            return Err(VaultError::BadFormat);
        }
        match &self.otp {
            Some((code, exp)) if *exp > now && ct_eq(code.as_bytes(), otp.trim().as_bytes()) => {}
            _ => return Err(VaultError::BadOtp),
        }
        self.otp = None;
        self.store(new);
        Ok(())
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn random_bytes() -> [u8; 16] {
    let mut out = [0u8; 16];
    if getrandom::getrandom(&mut out).is_err() {
        // Không lấy được số ngẫu nhiên của hệ điều hành (hiếm): trộn thời gian + địa chỉ stack — chỉ đủ cho bản demo.
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let seed = sha256(&[t.to_le_bytes().as_slice(), &(&out as *const _ as usize).to_le_bytes()].concat());
        out.copy_from_slice(&seed[..16]);
    }
    out
}

/// SHA-256 (FIPS 180-4) — đủ dùng cho bản demo, tránh kéo thêm crate vào locord-server.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn sha256_vectors() {
        assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            hex(&sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn pin_lifecycle() {
        let mut v = Vault::default();
        assert_eq!(v.set("12345"), Err(VaultError::BadFormat));
        assert_eq!(v.set("12a456"), Err(VaultError::BadFormat));
        v.set("123456").unwrap();
        assert_eq!(v.set("654321"), Err(VaultError::HasPin));
        assert!(v.verify("123456", 0).is_ok());
        assert_eq!(v.verify("000000", 0), Err(VaultError::Wrong { left: 4 }));
        v.change("123456", "222222", 0).unwrap();
        assert!(v.verify("222222", 0).is_ok());
        v.hidden.insert("2001".into());
        assert_eq!(v.delete("222222", 0).unwrap(), vec!["2001".to_string()]);
        assert!(!v.has_pin() && v.hidden.is_empty());
    }

    #[test]
    fn lockout_after_max_fails() {
        let mut v = Vault::default();
        v.set("123456").unwrap();
        for left in (1..MAX_FAILS).rev() {
            assert_eq!(v.verify("999999", 1000), Err(VaultError::Wrong { left }));
        }
        assert_eq!(v.verify("999999", 1000), Err(VaultError::LockedOut { retry_ms: LOCKOUT_MS }));
        // Đúng mã cũng bị chặn khi đang khoá.
        assert!(matches!(v.verify("123456", 2000), Err(VaultError::LockedOut { .. })));
        assert!(v.verify("123456", 1000 + LOCKOUT_MS).is_ok());
    }

    #[test]
    fn otp_reset() {
        let mut v = Vault::default();
        assert_eq!(v.issue_otp(0), Err(VaultError::NoPin));
        v.set("123456").unwrap();
        for _ in 0..MAX_FAILS {
            let _ = v.verify("000000", 0);
        }
        let code = v.issue_otp(0).unwrap();
        assert_eq!(v.reset("bad", "777777", 0), Err(VaultError::BadOtp));
        assert_eq!(v.reset(&code, "777777", OTP_TTL_MS + 1), Err(VaultError::BadOtp));
        v.reset(&code, "777777", 1).unwrap();
        assert!(v.verify("777777", 2).is_ok(), "reset clears lockout");
        assert_eq!(v.reset(&code, "888888", 3), Err(VaultError::BadOtp), "OTP is single-use");
    }
}
