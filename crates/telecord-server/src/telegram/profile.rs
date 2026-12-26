// SPDX-License-Identifier: GPL-3.0-or-later
//
// Hồ sơ ứng dụng mặc định. Giá trị chỉ được dựng lại lúc chạy; không ghi giá trị gốc vào mã nguồn, test, log hay
// tệp cấu hình. Đây là làm rối, không phải mã hoá: ai chạy hoặc gỡ lỗi chương trình vẫn lấy được.
//
// Đổi khoá RSA / số nguyên tố trong telegram.rs → hai bảng dưới phải tạo lại (test `profile_opens` sẽ báo).

use std::hint::black_box;
use std::sync::OnceLock;

use crate::crypto::sha256;

const LEFT: [u64; 3] = [0x6665ff56d27cc2bb, 0xc91473300193bd09, 0x0c0f8562e01f5270];
const RIGHT: [u64; 3] = [0xe6ea0219e4b93eeb, 0xaab352852d3e736f, 0x7b2b3b6c1ba8b489];

fn open() -> Option<(i32, String)> {
    let mut seed: Vec<u8> = super::RSA_PUBLIC_KEYS[0].bytes().rev().collect();
    seed.extend_from_slice(super::KNOWN_DH_PRIME.as_bytes());
    let mut k = sha256(&[&seed]);
    for i in 0..6151u32 {
        k = sha256(&[&k, &(i ^ 0x5bd1_e995).to_le_bytes()]);
    }
    let (l, r) = (black_box(LEFT), black_box(RIGHT));
    let mut out = [0u8; 24];
    for i in 0..24 {
        let (word, shift) = (i / 8, 8 * (i % 8));
        out[(i * 7 + 5) % 24] = ((l[word] ^ r[word]) >> shift) as u8 ^ k[i];
    }
    let (body, tag) = out.split_at(20);
    if sha256(&[body, &k])[..4] != *tag {
        return None;
    }
    Some((i32::from_le_bytes(body[..4].try_into().ok()?), crate::tl::hex(&body[4..])))
}

/// None = bảng không khớp (người dùng sẽ được hỏi ở màn đăng nhập).
pub fn builtin() -> Option<(i32, String)> {
    static P: OnceLock<Option<(i32, String)>> = OnceLock::new();
    P.get_or_init(open).clone()
}

#[cfg(test)]
mod tests {
    #[test]
    fn profile_opens() {
        // Không in giá trị khi hỏng.
        assert!(super::builtin().is_some_and(|(id, hash)| id > 0 && hash.len() == 32));
    }
}
