// SPDX-License-Identifier: GPL-3.0-or-later
//
// Mật khẩu hai lớp của Telegram (SRP 2FA): từ `account.password` + mật khẩu người dùng gõ → tham số của
// `inputCheckPasswordSRP`. Mật khẩu không rời khỏi máy; máy chủ chỉ nhận bằng chứng M1.
// Thuật toán: https://core.telegram.org/api/srp (cùng các bước của GramJS `Password.ts` trong telegram-tt).

use num_bigint::BigUint;
use serde_json::{json, Value};
use sha2::Sha512;

use crate::crypto::{self, sha256};
use crate::tl::{hex, unhex};

fn pad256(n: &BigUint) -> Vec<u8> {
    crypto::left_pad(&n.to_bytes_be(), 256)
}

/// x = PH2(mật khẩu, salt1, salt2).
fn password_hash(password: &str, salt1: &[u8], salt2: &[u8]) -> [u8; 32] {
    let sh = |data: &[u8], salt: &[u8]| sha256(&[salt, data, salt]);
    let ph1 = sh(&sh(password.as_bytes(), salt1), salt2);
    let mut stretched = [0u8; 64];
    pbkdf2::pbkdf2_hmac::<Sha512>(&ph1, salt1, 100_000, &mut stretched);
    sh(&stretched, salt2)
}

/// Tính `inputCheckPasswordSRP` với số bí mật `a` cho trước (tách riêng để kiểm thử được).
fn check_with(pw: &Value, password: &str, a: &BigUint) -> Result<Value, String> {
    let algo = &pw["current_algo"];
    if algo["_"] != "passwordKdfAlgoSHA256SHA256PBKDF2HMACSHA512iter100000SHA256ModPow" {
        return Err("Telegram dùng thuật toán mật khẩu mà Zacord chưa hỗ trợ.".into());
    }
    let bytes = |v: &Value| v.as_str().and_then(unhex).filter(|b| !b.is_empty());
    let (Some(salt1), Some(salt2), Some(p_bytes), Some(b_bytes)) =
        (bytes(&algo["salt1"]), bytes(&algo["salt2"]), bytes(&algo["p"]), bytes(&pw["srp_B"]))
    else {
        return Err("Telegram không trả đủ tham số mật khẩu hai lớp.".into());
    };
    let g = algo["g"].as_u64().unwrap_or(0) as u32;
    let p = BigUint::from_bytes_be(&p_bytes);
    if !crypto::good_dh_prime(&p, g) {
        return Err("Tham số mật khẩu hai lớp từ máy chủ không an toàn.".into());
    }
    let g_b = BigUint::from_bytes_be(&b_bytes);
    let zero = BigUint::from(0u32);
    if g_b == zero || g_b >= p {
        return Err("Tham số mật khẩu hai lớp từ máy chủ không hợp lệ.".into());
    }
    let g_big = BigUint::from(g);
    let (p_pad, g_pad, gb_pad) = (pad256(&p), pad256(&g_big), pad256(&g_b));
    let x = BigUint::from_bytes_be(&password_hash(password, &salt1, &salt2));
    let v = g_big.modpow(&x, &p);
    let k = BigUint::from_bytes_be(&sha256(&[&p_pad, &g_pad]));
    let g_a = g_big.modpow(a, &p);
    let ga_pad = pad256(&g_a);
    let u = BigUint::from_bytes_be(&sha256(&[&ga_pad, &gb_pad]));
    if u == zero {
        return Err("Tham số mật khẩu hai lớp không hợp lệ.".into());
    }
    let k_v = (&k * &v) % &p;
    let t = if g_b >= k_v { &g_b - &k_v } else { &g_b + &p - &k_v };
    let s_a = t.modpow(&(a + &u * &x), &p);
    let k_a = sha256(&[&pad256(&s_a)]);
    let xored: Vec<u8> = sha256(&[&p_pad]).iter().zip(sha256(&[&g_pad])).map(|(a, b)| a ^ b).collect();
    let m1 = sha256(&[&xored, &sha256(&[&salt1]), &sha256(&[&salt2]), &ga_pad, &gb_pad, &k_a]);
    Ok(json!({ "_": "inputCheckPasswordSRP", "srp_id": pw["srp_id"], "A": hex(&ga_pad), "M1": hex(&m1) }))
}

/// `account.password` (kết quả account.getPassword) + mật khẩu → `inputCheckPasswordSRP`.
pub fn check(pw: &Value, password: &str) -> Result<Value, String> {
    let a = BigUint::from_bytes_be(&crypto::random_bytes(256));
    check_with(pw, password, &a)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Đóng vai máy chủ: có verifier v = g^x, chọn b, gửi B = k·v + g^b; nhận A và M1 thì phải tự tính ra
    /// cùng khoá phiên và cùng M1. Mật khẩu sai → M1 khác.
    #[test]
    fn proof_matches_server_side_computation() {
        let p = BigUint::parse_bytes(crate::telegram::KNOWN_DH_PRIME.as_bytes(), 16).unwrap();
        let g = BigUint::from(3u32);
        let (salt1, salt2) = (vec![1u8; 40], vec![2u8; 16]);
        let x = BigUint::from_bytes_be(&password_hash("mật khẩu", &salt1, &salt2));
        let v = g.modpow(&x, &p);
        let k = BigUint::from_bytes_be(&sha256(&[&pad256(&p), &pad256(&g)]));
        let b = BigUint::from_bytes_be(&[5u8; 256]);
        let big_b = (&k * &v + g.modpow(&b, &p)) % &p;
        let pw = json!({
            "current_algo": {
                "_": "passwordKdfAlgoSHA256SHA256PBKDF2HMACSHA512iter100000SHA256ModPow",
                "salt1": hex(&salt1), "salt2": hex(&salt2), "g": 3, "p": hex(&pad256(&p)),
            },
            "srp_B": hex(&pad256(&big_b)), "srp_id": "77",
        });
        let a = BigUint::from_bytes_be(&[9u8; 256]);
        let out = check_with(&pw, "mật khẩu", &a).unwrap();
        assert_eq!(out["srp_id"], "77");
        // Máy chủ: S = (A · v^u)^b, K = H(S), M1 tính như client.
        let big_a = BigUint::from_bytes_be(&unhex(out["A"].as_str().unwrap()).unwrap());
        let u = BigUint::from_bytes_be(&sha256(&[&pad256(&big_a), &pad256(&big_b)]));
        let s = (&big_a * v.modpow(&u, &p) % &p).modpow(&b, &p);
        let k_s = sha256(&[&pad256(&s)]);
        let xored: Vec<u8> = sha256(&[&pad256(&p)]).iter().zip(sha256(&[&pad256(&g)])).map(|(a, b)| a ^ b).collect();
        let m1 = sha256(&[&xored, &sha256(&[&salt1]), &sha256(&[&salt2]), &pad256(&big_a), &pad256(&big_b), &k_s]);
        assert_eq!(out["M1"], hex(&m1));
        assert_ne!(check_with(&pw, "sai", &a).unwrap()["M1"], hex(&m1));
    }

    #[test]
    fn rejects_unknown_algo_and_bad_params() {
        assert!(check(&json!({ "current_algo": { "_": "passwordKdfAlgoUnknown" } }), "x").is_err());
        let pw = json!({ "current_algo": { "_": "passwordKdfAlgoSHA256SHA256PBKDF2HMACSHA512iter100000SHA256ModPow",
            "salt1": "01", "salt2": "02", "g": 3, "p": "17" }, "srp_B": "05", "srp_id": "1" });
        assert!(check(&pw, "x").is_err());
    }
}
