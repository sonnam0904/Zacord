// SPDX-License-Identifier: GPL-3.0-or-later
//
// Mật mã MTProto 2.0 cho Telegram: AES-256-IGE, SHA-1/256, RSA_PAD (bước req_DH_params), phân tích pq
// (Pollard-Brent), khoá AES từ msg_key, kiểm tra số nguyên tố Diffie-Hellman.

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes256;
use num_bigint::BigUint;
use sha1::Sha1;
use sha2::{Digest, Sha256};

pub fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n];
    getrandom::getrandom(&mut out).expect("không lấy được số ngẫu nhiên của hệ điều hành");
    out
}

fn xor16(a: &mut [u8], b: &[u8]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x ^= y;
    }
}

/// AES-256-IGE. `iv` 32 byte. `data` phải chia hết cho 16.
pub fn ige(data: &[u8], key: &[u8; 32], iv: &[u8; 32], encrypt: bool) -> Vec<u8> {
    assert!(data.len() % 16 == 0, "IGE: độ dài không chia hết 16");
    let cipher = Aes256::new(key.into());
    let (mut x, mut y) = if encrypt {
        (iv[..16].to_vec(), iv[16..].to_vec())
    } else {
        (iv[16..].to_vec(), iv[..16].to_vec())
    };
    let mut out = Vec::with_capacity(data.len());
    for blk in data.chunks(16) {
        let mut b = [0u8; 16];
        b.copy_from_slice(blk);
        xor16(&mut b, &x);
        let mut ga = aes::Block::from(b);
        if encrypt {
            cipher.encrypt_block(&mut ga);
        } else {
            cipher.decrypt_block(&mut ga);
        }
        let mut o: [u8; 16] = ga.into();
        xor16(&mut o, &y);
        x = o.to_vec();
        y = blk.to_vec();
        out.extend_from_slice(&o);
    }
    out
}

/// Khoá + IV AES từ msg_key (MTProto 2.0). `x` = 0 khi client gửi, 8 khi nhận.
pub fn msg_key_aes(auth_key: &[u8; 256], msg_key: &[u8], x: usize) -> ([u8; 32], [u8; 32]) {
    let a = sha256(&[msg_key, &auth_key[x..x + 36]]);
    let b = sha256(&[&auth_key[40 + x..76 + x], msg_key]);
    let mut key = [0u8; 32];
    key[..8].copy_from_slice(&a[..8]);
    key[8..24].copy_from_slice(&b[8..24]);
    key[24..].copy_from_slice(&a[24..]);
    let mut iv = [0u8; 32];
    iv[..8].copy_from_slice(&b[..8]);
    iv[8..24].copy_from_slice(&a[8..24]);
    iv[24..].copy_from_slice(&b[24..]);
    (key, iv)
}

/// Khoá công khai RSA của máy chủ (n, e) + fingerprint MTProto.
pub struct RsaKey {
    pub n: BigUint,
    pub e: BigUint,
    pub fingerprint: i64,
}

fn tl_bytes(b: &[u8]) -> Vec<u8> {
    let mut out = if b.len() < 254 {
        vec![b.len() as u8]
    } else {
        let mut v = vec![254u8];
        v.extend_from_slice(&(b.len() as u32).to_le_bytes()[..3]);
        v
    };
    out.extend_from_slice(b);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

fn b64decode(s: &str) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes() {
        let Some(v) = T.iter().position(|&t| t == c) else { continue };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

impl RsaKey {
    /// PEM "BEGIN RSA PUBLIC KEY" (PKCS#1, n 2048 bit, e 65537).
    pub fn from_pem(pem: &str) -> RsaKey {
        let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let der = b64decode(&body);
        // 30 82 LL LL 02 82 01 01 00 <256 byte n> 02 03 <e>
        let mut i = 4;
        assert_eq!(der[i], 2);
        let (nlen, hdr) = match der[i + 1] {
            0x82 => (u16::from_be_bytes([der[i + 2], der[i + 3]]) as usize, 4),
            0x81 => (der[i + 2] as usize, 3),
            l => (l as usize, 2),
        };
        let n = &der[i + hdr..i + hdr + nlen];
        i += hdr + nlen;
        assert_eq!(der[i], 2);
        let elen = der[i + 1] as usize;
        let e = &der[i + 2..i + 2 + elen];
        let n_trim: Vec<u8> = n.iter().skip_while(|&&b| b == 0).copied().collect();
        let e_trim: Vec<u8> = e.iter().skip_while(|&&b| b == 0).copied().collect();
        let mut ser = tl_bytes(&n_trim);
        ser.extend(tl_bytes(&e_trim));
        let h = sha1(&[&ser]);
        let fingerprint = i64::from_le_bytes(h[12..20].try_into().unwrap());
        RsaKey { n: BigUint::from_bytes_be(&n_trim), e: BigUint::from_bytes_be(&e_trim), fingerprint }
    }

    /// RSA_PAD (https://core.telegram.org/mtproto/auth_key#presenting-proof-of-work-server-authentication):
    /// đệm `data` tới 192 byte, đảo ngược, kèm SHA-256, mã hoá AES-IGE bằng khoá tạm rồi RSA. Cùng cách
    /// telegram-tt (GramJS Authenticator) và Telegram Desktop làm.
    pub fn encrypt_pad(&self, data: &[u8]) -> Vec<u8> {
        assert!(data.len() <= 144);
        let mut padded = data.to_vec();
        padded.extend(random_bytes(192 - data.len()));
        let reversed: Vec<u8> = padded.iter().rev().copied().collect();
        loop {
            let temp_key: [u8; 32] = random_bytes(32).try_into().unwrap();
            let mut with_hash = reversed.clone();
            with_hash.extend_from_slice(&sha256(&[&temp_key, &padded]));
            let aes = ige(&with_hash, &temp_key, &[0u8; 32], true);
            let digest = sha256(&[&aes]);
            let mut blob: Vec<u8> = temp_key.iter().zip(digest).map(|(a, b)| a ^ b).collect();
            blob.extend_from_slice(&aes);
            let m = BigUint::from_bytes_be(&blob);
            if m < self.n {
                return left_pad(&m.modpow(&self.e, &self.n).to_bytes_be(), 256);
            }
        }
    }
}

pub fn left_pad(b: &[u8], n: usize) -> Vec<u8> {
    let mut out = vec![0u8; n.saturating_sub(b.len())];
    out.extend_from_slice(b);
    out
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

fn mulmod(a: u64, b: u64, m: u64) -> u64 {
    ((a as u128 * b as u128) % m as u128) as u64
}

/// Phân tích pq (< 2^63) thành p < q bằng Pollard-Brent.
pub fn factor_pq(pq: u64) -> (u64, u64) {
    if pq % 2 == 0 {
        return (2, pq / 2);
    }
    let mut seed = u64::from_le_bytes(random_bytes(8).try_into().unwrap());
    loop {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let c = seed % (pq - 1) + 1;
        let mut y = seed % pq;
        let m = 128u64;
        let (mut g, mut r, mut q) = (1u64, 1u64, 1u64);
        let (mut x, mut ys) = (0u64, 0u64);
        while g == 1 {
            x = y;
            for _ in 0..r {
                y = (mulmod(y, y, pq) + c) % pq;
            }
            let mut k = 0;
            while k < r && g == 1 {
                ys = y;
                for _ in 0..m.min(r - k) {
                    y = (mulmod(y, y, pq) + c) % pq;
                    q = mulmod(q, x.abs_diff(y), pq);
                }
                g = gcd(q, pq);
                k += m;
            }
            r *= 2;
        }
        if g == pq {
            loop {
                ys = (mulmod(ys, ys, pq) + c) % pq;
                g = gcd(x.abs_diff(ys), pq);
                if g > 1 {
                    break;
                }
            }
        }
        if g != pq && g != 1 {
            let (p, q) = (g, pq / g);
            return (p.min(q), p.max(q));
        }
    }
}

/// Miller-Rabin 16 vòng với cơ số ngẫu nhiên.
pub fn is_probable_prime(n: &BigUint) -> bool {
    let (one, two) = (BigUint::from(1u32), BigUint::from(2u32));
    if *n < two {
        return false;
    }
    if (n % &two) == BigUint::from(0u32) {
        return *n == two;
    }
    let n1 = n - &one;
    let (mut d, mut r) = (n1.clone(), 0u32);
    while (&d % &two) == BigUint::from(0u32) {
        d >>= 1;
        r += 1;
    }
    'witness: for _ in 0..16 {
        let a = BigUint::from_bytes_be(&random_bytes(n.to_bytes_be().len())) % (n - &two - &one) + &two;
        let mut x = a.modpow(&d, n);
        if x == one || x == n1 {
            continue;
        }
        for _ in 1..r {
            x = x.modpow(&two, n);
            if x == n1 {
                continue 'witness;
            }
        }
        return false;
    }
    true
}

/// `dh_prime` máy chủ gửi phải là số nguyên tố an toàn 2048 bit và `g` sinh nhóm con bậc (p-1)/2
/// (https://core.telegram.org/mtproto/auth_key#dh-key-exchange-complete). Telegram luôn dùng một số đã
/// biết → so thẳng; số khác thì kiểm tra bằng Miller-Rabin.
pub fn good_dh_prime(p: &BigUint, g: u32) -> bool {
    if p.bits() != 2048 {
        return false;
    }
    let rem = |m: u32| (p % m).to_u32_digits().first().copied().unwrap_or(0);
    let g_ok = match g {
        2 => rem(8) == 7,
        3 => rem(3) == 2,
        4 => true,
        5 => matches!(rem(5), 1 | 4),
        6 => matches!(rem(24), 19 | 23),
        7 => matches!(rem(7), 3 | 5 | 6),
        _ => false,
    };
    if !g_ok {
        return false;
    }
    if BigUint::parse_bytes(crate::telegram::KNOWN_DH_PRIME.as_bytes(), 16).is_some_and(|known| known == *p) {
        return true;
    }
    is_probable_prime(p) && is_probable_prime(&((p - 1u32) / 2u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factor() {
        assert_eq!(factor_pq(1724114033281923457), (1229739323, 1402015859));
        assert_eq!(factor_pq(0x17ED48941A08F981), (0x494C553B, 0x53911073));
    }

    #[test]
    fn ige_roundtrip() {
        let key = [7u8; 32];
        let iv = [9u8; 32];
        let data: Vec<u8> = (0..64).collect();
        let enc = ige(&data, &key, &iv, true);
        assert_ne!(enc, data);
        assert_eq!(ige(&enc, &key, &iv, false), data);
    }

    #[test]
    fn telegram_key_fingerprint() {
        let k = RsaKey::from_pem(crate::telegram::RSA_PUBLIC_KEYS[0]);
        assert_eq!(k.fingerprint as u64, 0xd09d1d85de64fd85);
        assert_eq!(k.encrypt_pad(&[7u8; 100]).len(), 256);
    }

    #[test]
    fn dh_prime_checks() {
        let p = BigUint::parse_bytes(crate::telegram::KNOWN_DH_PRIME.as_bytes(), 16).unwrap();
        assert!(good_dh_prime(&p, 3));
        // Số nguyên tố an toàn khác với số đã biết → đi nhánh Miller-Rabin.
        assert!(is_probable_prime(&p) && is_probable_prime(&((&p - 1u32) / 2u32)));
        assert!(!is_probable_prime(&(&p + 2u32)));
        assert!(!good_dh_prime(&BigUint::from(23u32), 3));
    }
}
