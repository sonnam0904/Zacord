// SPDX-License-Identifier: GPL-3.0-or-later
//
// Thông số kết nối Lotus Chat, trích tĩnh từ Lotus.exe 4.0.0 (xem docs/RE-LotusChat.md).
// Đã kiểm chứng với máy chủ thật (2026-12-02): api_id/api_hash/layer dưới đây + khoá RSA thứ nhất.
#![allow(dead_code)]

pub mod bridge;
pub mod crypto;
pub mod mtproto;
pub mod tl;
pub mod upload;

/// `api_id` — hằng 0x0536f433 ghi vào initConnection (Lotus.exe 0x11cc9dc).
pub const API_ID: i32 = 87_487_539;
/// `api_hash` — chuỗi tham chiếu ngay cạnh api_id ở chỗ dựng auth.exportLoginToken.
pub const API_HASH: &str = "4f53ab9b5e5065446cb210724d719b81";
/// Layer — MTPint tĩnh tại 0x4c3a2a0, đẩy sau invokeWithLayer.
pub const LAYER: i32 = 145;

/// DC chính = 2 (kDefaultMainDc của tdesktop). Log debug của client Lotus chính thức (Linux 3.9.8,
/// 2026-12-02): "Session: start session with dc: 2" rồi "dc:2 - Connecting to '45.124.92.191:443'".
pub const MAIN_DC: i32 = 2;
/// Bảng DC dựng sẵn trong binary (mtproto_dc_options.cpp): (dc_id, ip, port) — client chính thức in đúng
/// bảng này ("adding built in DC 1 connect option: 45.124.92.190:443" …).
pub const BUILT_IN_DCS: &[(u32, &str, u16)] = &[
    (1, "45.124.92.190", 443),
    (2, "45.124.92.191", 443),
    (3, "45.124.92.192", 443),
    (4, "45.124.92.193", 443),
    (5, "45.124.92.190", 80),
    (6, "45.124.92.191", 80),
    (7, "45.124.92.192", 80),
    (8, "45.124.92.193", 80),
];

/// Hai khoá RSA công khai nằm ngay trước chuỗi log của mtproto_dc_options.cpp.
pub const RSA_PUBLIC_KEYS: &[&str] = &[
    "-----BEGIN RSA PUBLIC KEY-----\n\
MIIBCgKCAQEAvcRtksurNjh3/r5Ssism8mjVeGdijFJDfNL3WwjsoI/jtPXhuvXB\n\
AjGYuc7S7XJHSgxA9OUffP0FGiHEUeVn6EIbZiVaWyqYAdwdrpxsX37qlJN3jZt+\n\
OnRHhk1COp5mmZhAHYRP1gqavpbDSRa9Rp/PtC4nBuOBRTSoaP/cC41rSa/nk3wY\n\
40B1DttiK1Fnfzm9l6miIPbh35GwtKDo1Mv0RJlJ8VBz++gsRIGvt0wLXoInOEAa\n\
NarZawAJnEPtEBzdp2pWUPs5f1b2jbBWQuY+B5yLZ4aRMPd2gtybiM8VvArO7AhD\n\
MZV+TKPwhqIt/tULDxkd8bHTbVG4S+tcgQIDAQAB\n\
-----END RSA PUBLIC KEY-----",
    "-----BEGIN RSA PUBLIC KEY-----\n\
MIIBCgKCAQEAs0VBJPMPP6wEgW7ozu6wBQwY/RPeSyByHfkWrC9dTP6TPqSmXR8U\n\
QqGOVao5b9X+nBRweGzf3wRUXhX96GQXkAvqDu2VlCRH+7UGnuXJFyjnrV7CPSEa\n\
8yI840wkf+6b6eNSLyNK7u04njuOvi9vW2oUBO/rZDXcHvzNaDWxYfoS+/JeYkmD\n\
tF1UPM9/J7X7FVVOQfXfQMvHty+/Bq4JRUR6SePY3W8Iwbxm9cTBE25sHhBJ78St\n\
zllIkMovYyPsi+5+RraPsyx+Y9RT+XJt3OVSGrssFa4PBYa+JrYzHTXIX5UGTOqA\n\
Olw4ui3BzgszH5DoYswzarKL1ht02blL5wIDAQAB\n\
-----END RSA PUBLIC KEY-----",
];

/// Các RPC đăng nhập riêng của Lotus (không có trong Telegram gốc) — tên lấy từ RTTI.
pub const NATIVE_AUTH_METHODS: &[&str] = &[
    "auth.checkInformation",
    "auth.loginNative",
    "auth.loginOtpNative",
    "auth.sendOtpNative",
    "auth.reSendOTPNative",
    "auth.confirmOtpNative",
    "auth.confirmRegistrationNative",
    "auth.setPasswdNative",
    "auth.updateUserInfoNative",
    "auth.quickLogin",
    "auth.getHotLineOTP",
    "messages.genQRCode",
];
