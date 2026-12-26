// SPDX-License-Identifier: GPL-3.0-or-later
//
// Thông số kết nối Telegram (máy chủ chính thức): bảng DC, khoá RSA, số nguyên tố Diffie-Hellman.
// Nguồn: Telegram Desktop `mtproto_dc_options.cpp` và telegram-tt (GramJS) — hai client mã nguồn mở
// chính thức. Layer lấy từ dòng cuối schema/api.tl.
//
// `api_id` / `api_hash`: ứng dụng có sẵn một cặp (profile.rs). Thay bằng cặp khác qua biến môi trường
// TELEGRAM_API_ID / TELEGRAM_API_HASH; Telegram từ chối cặp có sẵn thì màn đăng nhập hỏi cặp riêng.

pub mod bridge;
pub mod convert;
pub mod media;
pub mod mtproto;
mod profile;
pub mod srp;

/// DC mặc định trước khi biết tài khoản ở DC nào (đăng nhập QR sẽ báo chuyển DC nếu cần).
pub const MAIN_DC: i32 = 2;

/// Bảng DC dựng sẵn (kBuiltInDcs của Telegram Desktop): (dc_id, ip, port). help.getConfig trả bảng mới hơn.
pub const BUILT_IN_DCS: &[(i32, &str, u16)] = &[
    (1, "149.154.175.50", 443),
    (2, "149.154.167.51", 443),
    (3, "149.154.175.100", 443),
    (4, "149.154.167.91", 443),
    (5, "149.154.171.5", 443),
];

/// Khoá RSA công khai của máy chủ Telegram (kPublicRSAKeys), fingerprint 0xd09d1d85de64fd85.
pub const RSA_PUBLIC_KEYS: &[&str] = &["-----BEGIN RSA PUBLIC KEY-----\n\
MIIBCgKCAQEA6LszBcC1LGzyr992NzE0ieY+BSaOW622Aa9Bd4ZHLl+TuFQ4lo4g\n\
5nKaMBwK/BIb9xUfg0Q29/2mgIR6Zr9krM7HjuIcCzFvDtr+L0GQjae9H0pRB2OO\n\
62cECs5HKhT5DZ98K33vmWiLowc621dQuwKWSQKjWf50XYFw42h21P2KXUGyp2y/\n\
+aEyZ+uVgLLQbRA1dEjSDZ2iGRy12Mk5gpYc397aYp438fsJoHIgJ2lgMv5h7WY9\n\
t6N/byY9Nw9p21Og3AoXSL2q/2IJ1WRUhebgAdGVMlV1fkuOQoEzR7EdpqtQD9Cs\n\
5+bfo3Nhmcyvk5ftB0WkJ9z6bNZ7yxrP8wIDAQAB\n\
-----END RSA PUBLIC KEY-----"];

/// Số nguyên tố an toàn 2048 bit mà Telegram dùng cho Diffie-Hellman (tạo auth key và SRP). Số khác vẫn
/// được nhận nếu qua kiểm tra Miller-Rabin (crypto::good_dh_prime).
pub const KNOWN_DH_PRIME: &str = "C71CAEB9C6B1C9048E6C522F70F13F73980D40238E3E21C14934D037563D930F\
48198A0AA7C14058229493D22530F4DBFA336F6E0AC925139543AED44CCE7C37\
20FD51F69458705AC68CD4FE6B6B13ABDC9746512969328454F18FAF8C595F64\
2477FE96BB2A941D5BCD1D4AC8CC49880708FA9B378E3C4F3A9060BEE67CF9A4\
A4A695811051907E162753B56B0F6B410DBA74D8A84B2A14B3144E0EF1284754\
FD17ED950D5965B4B9DD46582DB1178D169C6BC465B0D6FF9CA3928FEF5B9AE4\
E418FC15E83EBEA0F87FA9FF5EED70050DED2849F47BF959D956850CE929851F\
0D8115F635B105EE2E4E15D04B2454BF6F4FADF034B10403119CD8E3B92FCC5B";
