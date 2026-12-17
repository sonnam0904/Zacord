// SPDX-License-Identifier: GPL-3.0-or-later
//
// Bảng màu Discord tối của Zacord (tương đương src/theme.qss của bản Qt). Mọi màu là hằng 0xRRGGBB,
// dùng qua `rgb(theme::X)`.

#![allow(dead_code)]

use gpui::{Hsla, Rgba, rgb, rgba};

// Nền
pub const BG_RAIL: u32 = 0x1e1f22; // guild rail, ô tìm kiếm, input tối
pub const BG_SIDEBAR: u32 = 0x2b2d31; // sidebar, card, dialog phụ
pub const BG_CHAT: u32 = 0x313338; // khu chat, dialog chính
pub const BG_PANEL: u32 = 0x232428; // user panel, profile
pub const BG_INPUT: u32 = 0x383a40; // khung ô nhập
pub const BG_HOVER: u32 = 0x35373c; // hover dòng
pub const BG_SELECTED: u32 = 0x404249; // dòng đang chọn
pub const BG_ROW_HOVER: u32 = 0x2e3035; // hover tin nhắn
pub const BG_BTN_HOVER: u32 = 0x3f4248; // hover nút icon
pub const BG_MENU: u32 = 0x111214; // menu ngữ cảnh, tooltip
pub const BG_DARKEST: u32 = 0x1a1b1e;

// Viền
pub const BORDER: u32 = 0x1f2023;
pub const BORDER_CHAT: u32 = 0x28292d;
pub const LINE: u32 = 0x3f4147; // vạch ngày
pub const SEP: u32 = 0x3a3c42;

// Chữ
pub const TEXT: u32 = 0xdbdee1;
pub const TEXT_BRIGHT: u32 = 0xf2f3f5;
pub const TEXT_MUTED: u32 = 0xb5bac1;
pub const TEXT_DIM: u32 = 0x949ba4;
pub const TEXT_FAINT: u32 = 0x80848e;
pub const TEXT_DISABLED: u32 = 0x4e5058;
pub const WHITE: u32 = 0xffffff;

// Nhấn
pub const BLURPLE: u32 = 0x5865f2;
pub const BLURPLE_DARK: u32 = 0x4752c4;
pub const BLURPLE_DISABLED: u32 = 0x3b3f70;
pub const GREEN: u32 = 0x23a55a;
pub const RED: u32 = 0xf23f43;
pub const YELLOW: u32 = 0xf0b232; // sao "Ưa thích"
pub const LINK: u32 = 0x00a8fc;
pub const GREY_BTN: u32 = 0x4e5058;
pub const GREY_BTN_HOVER: u32 = 0x6d6f78;
pub const MENTION_BG: u32 = 0x3c4270;
pub const MENTION_FG: u32 = 0xc9cdfb;

/// Font giao diện (như bản Qt). Font mặc định của GPUI đặt lệch dấu tiếng Việt.
pub const FONT_UI: &str = "Noto Sans";
pub const FONT_MONO: &str = "DejaVu Sans Mono";

/// Bảng màu gán theo hash (tên người gửi, nền avatar fallback) — giống Discord gán màu theo vai trò.
pub const NAME_COLORS: [u32; 8] =
    [0xf23f43, 0xf0b232, 0x23a55a, 0x5865f2, 0xeb459e, 0x00a8fc, 0xe67e22, 0x1abc9c];
pub const AVATAR_COLORS: [u32; 8] =
    [0x5865f2, 0xf23f43, 0xf0b232, 0x23a55a, 0xeb459e, 0x00a8fc, 0xe67e22, 0x1abc9c];

/// Hash chuỗi kiểu `h = h*31 + unicode` trên code unit UTF-16 (khớp bản Qt để màu không đổi).
pub fn hash31(s: &str) -> u32 {
    s.encode_utf16().fold(0u32, |h, c| h.wrapping_mul(31).wrapping_add(c as u32))
}

/// Hash 64-bit (FNV-1a) — trộn đều hơn `hash31` cho việc chọn sắc độ màu tên.
fn hash64(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// HSL (h độ, s/l 0..1) → 0xRRGGBB.
fn hsl(h: f32, s: f32, l: f32) -> u32 {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = (h.rem_euclid(360.0)) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let to = |v: f32| (((v + m).clamp(0.0, 1.0)) * 255.0).round() as u32;
    (to(r) << 16) | (to(g) << 8) | to(b)
}

/// Mức sáng của màu tên (đọc rõ trên nền tối); nhóm đông thì phối thêm mức để tách người gần sắc độ.
const NAME_LIGHTNESS: [f32; 3] = [0.68, 0.79, 0.58];
const NAME_SATURATION: f32 = 0.70;

/// Màu tên khi KHÔNG có ngữ cảnh hội thoại: sắc độ theo hash id trên toàn vòng màu.
pub fn name_color(id: &str) -> Rgba {
    let h = hash64(id);
    rgb(hsl((h % 360) as f32, NAME_SATURATION, NAME_LIGHTNESS[0]))
}

/// Màu đã phân trong một hội thoại: id → (sắc độ, mức sáng).
#[derive(Default)]
struct NameScope {
    assigned: std::collections::HashMap<String, (f32, usize)>,
}

fn hue_distance(a: f32, b: f32) -> f32 {
    let d = (a - b).abs() % 360.0;
    d.min(360.0 - d)
}

impl NameScope {
    /// Chọn màu cho `id`: bắt đầu từ sắc độ theo hash, dò dần tới chỗ cách đủ xa các người đã có màu
    /// (khoảng cách tối thiểu co lại khi hội thoại đông); hết chỗ ở mức sáng này thì sang mức khác.
    fn assign(&mut self, id: &str) -> (f32, usize) {
        if let Some(c) = self.assigned.get(id) {
            return *c;
        }
        let h = hash64(id);
        let start = (h % 360) as f32;
        let n = self.assigned.len() + 1;
        // Chia vòng màu cho cả 3 mức sáng (chừa khoảng trống cho thuật toán tham lam); chat 1-1 → 60°.
        let min_sep = (360.0 * NAME_LIGHTNESS.len() as f32 / (n as f32 * 2.0)).clamp(10.0, 60.0);
        let mut chosen = None;
        'levels: for level in 0..NAME_LIGHTNESS.len() {
            for step in 0..120 {
                // Dò xen kẽ hai phía quanh sắc độ gốc: 0, +3, -3, +6, -6…
                let delta = ((step + 1) / 2) as f32 * 3.0 * if step % 2 == 1 { 1.0 } else { -1.0 };
                let cand = (start + delta).rem_euclid(360.0);
                // Cùng mức sáng: cách ≥ min_sep. Khác mức sáng: đã phân biệt bằng độ sáng, chỉ cần không trùng hẳn.
                let ok = self.assigned.values().all(|&(hue, lv)| {
                    let need = if lv == level { min_sep } else { 3.0 };
                    hue_distance(hue, cand) >= need
                });
                if ok {
                    chosen = Some((cand, level));
                    break 'levels;
                }
            }
        }
        // Không còn chỗ đạt khoảng cách tối thiểu → chọn chỗ XA NHẤT có thể (tối đa khoảng cách tới người
        // gần nhất cùng mức sáng), ưu tiên gần sắc độ gốc khi hoà.
        let c = chosen.unwrap_or_else(|| {
            let mut best = (start, 0usize, -1.0f32);
            for level in 0..NAME_LIGHTNESS.len() {
                for step in 0..120 {
                    let cand = (start + step as f32 * 3.0).rem_euclid(360.0);
                    let nearest = self
                        .assigned
                        .values()
                        .filter(|&&(_, lv)| lv == level)
                        .map(|&(hue, _)| hue_distance(hue, cand))
                        .fold(f32::MAX, f32::min);
                    if nearest > best.2 {
                        best = (cand, level, nearest);
                    }
                }
            }
            (best.0, best.1)
        });
        self.assigned.insert(id.to_string(), c);
        c
    }
}

fn scopes() -> &'static std::sync::Mutex<std::collections::HashMap<String, NameScope>> {
    static S: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, NameScope>>> =
        std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// Màu tên của `id` TRONG hội thoại `scope` (id hội thoại): mọi người trong cùng hội thoại có màu
/// khác hẳn nhau; khung chat và sidebar cùng hỏi theo `scope` nên luôn khớp nhau.
pub fn name_color_in(scope: &str, id: &str) -> Rgba {
    if scope.is_empty() || id.is_empty() {
        return name_color(id);
    }
    let Ok(mut map) = scopes().lock() else { return name_color(id) };
    let (hue, level) = map.entry(scope.to_string()).or_default().assign(id);
    rgb(hsl(hue, NAME_SATURATION, NAME_LIGHTNESS[level]))
}

/// Biết trước danh sách người trong hội thoại (vd thành viên nhóm) → phân màu một lượt theo thứ tự
/// hash (ổn định giữa các lần mở app, không phụ thuộc ai được vẽ trước).
pub fn register_names(scope: &str, ids: &[String]) {
    if scope.is_empty() {
        return;
    }
    let mut ids: Vec<&String> = ids.iter().filter(|i| !i.is_empty()).collect();
    ids.sort_by_key(|i| hash64(i));
    let Ok(mut map) = scopes().lock() else { return };
    let entry = map.entry(scope.to_string()).or_default();
    for id in ids {
        entry.assign(id);
    }
}

#[cfg(test)]
mod name_color_tests {
    use super::*;

    #[test]
    fn distinct_in_scope() {
        // Hai người trong chat 1-1 luôn cách nhau xa trên vòng màu.
        let mut s = NameScope::default();
        let a = s.assign("7293838404540652463");
        let b = s.assign("2066197262842869307");
        assert!(hue_distance(a.0, b.0) >= 60.0 || a.1 != b.1);
        // Nhóm 60 người: không cặp nào cùng mức sáng mà sắc độ sát nhau (< 10°).
        let mut g = NameScope::default();
        let picks: Vec<(f32, usize)> = (0..60).map(|i| g.assign(&format!("user-{i}"))).collect();
        for i in 0..picks.len() {
            for j in i + 1..picks.len() {
                assert!(picks[i].1 != picks[j].1 || hue_distance(picks[i].0, picks[j].0) >= 10.0, "{i} {j}");
            }
        }
        // Gọi lại trả đúng màu cũ.
        assert_eq!(s.assign("7293838404540652463"), a);
    }

    #[test]
    fn hsl_basic() {
        assert_eq!(hsl(0.0, 1.0, 0.5), 0xff0000);
        assert_eq!(hsl(120.0, 1.0, 0.5), 0x00ff00);
    }
}

/// Màu nền avatar fallback ổn định theo seed.
pub fn avatar_color(seed: &str) -> Rgba {
    rgb(AVATAR_COLORS[(hash31(seed) as usize) % AVATAR_COLORS.len()])
}

pub fn hsla(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// Màu có alpha: 0xRRGGBB + alpha 0..=1.
/// Trộn màu `a` → `b` theo tỉ lệ `t` (0 = a, 1 = b).
pub fn mix(a: u32, b: u32, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    let lerp = |s: u32| (((a >> s) & 0xff) as f32 * (1.0 - t) + ((b >> s) & 0xff) as f32 * t).round() as u32;
    rgb((lerp(16) << 16) | (lerp(8) << 8) | lerp(0))
}

pub fn alpha(hex: u32, a: f32) -> Rgba {
    rgba((hex << 8) | ((a.clamp(0.0, 1.0) * 255.0) as u32))
}
