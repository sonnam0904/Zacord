// SPDX-License-Identifier: GPL-3.0-or-later
//
// Âm lịch Việt Nam — đổi dương lịch → âm lịch theo thuật toán của Hồ Ngọc Đức
// (https://www.informatik.uni-leipzig.de/~duc/amlich/), múi giờ +7. Dùng cho hộp thoại Lịch (ui::calendar).

use std::f64::consts::PI;

const TZ: f64 = 7.0;

/// Ngày âm lịch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LunarDate {
    pub day: u32,
    pub month: u32,
    pub year: i32,
    /// Tháng nhuận.
    pub leap: bool,
}

/// Số ngày Julius của ngày dương lịch.
pub fn jd_from_date(d: i32, m: i32, y: i32) -> i64 {
    let a = (14 - m) / 12;
    let y = y as i64 + 4800 - a as i64;
    let m = (m + 12 * a - 3) as i64;
    let jd = d as i64 + (153 * m + 2) / 5 + 365 * y + y / 4 - y / 100 + y / 400 - 32045;
    if jd < 2299161 { d as i64 + (153 * m + 2) / 5 + 365 * y + y / 4 - 32083 } else { jd }
}

/// Ngày Julius của điểm sóc (trăng mới) thứ k kể từ 1/1/1900.
fn new_moon_day(k: i64) -> i64 {
    let k = k as f64;
    let t = k / 1236.85;
    let t2 = t * t;
    let t3 = t2 * t;
    let dr = PI / 180.0;
    let mut jd1 = 2415020.75933 + 29.53058868 * k + 0.0001178 * t2 - 0.000000155 * t3;
    jd1 += 0.00033 * ((166.56 + 132.87 * t - 0.009173 * t2) * dr).sin();
    let m = 359.2242 + 29.10535608 * k - 0.0000333 * t2 - 0.00000347 * t3;
    let mpr = 306.0253 + 385.81691806 * k + 0.0107306 * t2 + 0.00001236 * t3;
    let f = 21.2964 + 390.67050646 * k - 0.0016528 * t2 - 0.00000239 * t3;
    let mut c1 = (0.1734 - 0.000393 * t) * (m * dr).sin() + 0.0021 * (2.0 * dr * m).sin();
    c1 = c1 - 0.4068 * (mpr * dr).sin() + 0.0161 * (dr * 2.0 * mpr).sin();
    c1 -= 0.0004 * (dr * 3.0 * mpr).sin();
    c1 = c1 + 0.0104 * (dr * 2.0 * f).sin() - 0.0051 * (dr * (m + mpr)).sin();
    c1 = c1 - 0.0074 * (dr * (m - mpr)).sin() + 0.0004 * (dr * (2.0 * f + m)).sin();
    c1 = c1 - 0.0004 * (dr * (2.0 * f - m)).sin() - 0.0006 * (dr * (2.0 * f + mpr)).sin();
    c1 = c1 + 0.0010 * (dr * (2.0 * f - mpr)).sin() + 0.0005 * (dr * (2.0 * mpr + m)).sin();
    let deltat = if t < -11.0 {
        0.001 + 0.000839 * t + 0.0002261 * t2 - 0.00000845 * t3 - 0.000000081 * t * t3
    } else {
        -0.000278 + 0.000265 * t + 0.000262 * t2
    };
    let jd_new = jd1 + c1 - deltat;
    (jd_new + 0.5 + TZ / 24.0).floor() as i64
}

/// Kinh độ mặt trời lúc 0h ngày `jdn` → cung (0..11), mỗi cung 30°.
fn sun_longitude(jdn: i64) -> i64 {
    let t = (jdn as f64 - 2451545.5 - TZ / 24.0) / 36525.0;
    let t2 = t * t;
    let dr = PI / 180.0;
    let m = 357.52910 + 35999.05030 * t - 0.0001559 * t2 - 0.00000048 * t * t2;
    let l0 = 280.46645 + 36000.76983 * t + 0.0003032 * t2;
    let mut dl = (1.914600 - 0.004817 * t - 0.000014 * t2) * (dr * m).sin();
    dl += (0.019993 - 0.000101 * t) * (dr * 2.0 * m).sin() + 0.000290 * (dr * 3.0 * m).sin();
    let mut l = (l0 + dl) * dr;
    l -= PI * 2.0 * (l / (PI * 2.0)).floor();
    (l / PI * 6.0).floor() as i64
}

/// Ngày bắt đầu tháng 11 âm lịch (tháng chứa đông chí) của năm dương `yy`.
fn lunar_month11(yy: i32) -> i64 {
    let off = jd_from_date(31, 12, yy) - 2415021;
    let k = (off as f64 / 29.530588853).floor() as i64;
    let nm = new_moon_day(k);
    if sun_longitude(nm) >= 9 { new_moon_day(k - 1) } else { nm }
}

/// Vị trí tháng nhuận (tính từ tháng 11 âm lịch bắt đầu ở `a11`).
fn leap_month_offset(a11: i64) -> i64 {
    let k = ((a11 as f64 - 2415021.076998695) / 29.530588853 + 0.5).floor() as i64;
    let mut i = 1;
    let mut arc = sun_longitude(new_moon_day(k + i));
    loop {
        let last = arc;
        i += 1;
        arc = sun_longitude(new_moon_day(k + i));
        if arc == last || i >= 14 {
            break;
        }
    }
    i - 1
}

/// Dương lịch → âm lịch.
pub fn solar_to_lunar(dd: u32, mm: u32, yy: i32) -> LunarDate {
    let day_number = jd_from_date(dd as i32, mm as i32, yy);
    let k = ((day_number as f64 - 2415021.076998695) / 29.530588853).floor() as i64;
    let mut month_start = new_moon_day(k + 1);
    if month_start > day_number {
        month_start = new_moon_day(k);
    }
    let mut a11 = lunar_month11(yy);
    let mut b11 = a11;
    let lunar_year;
    if a11 >= month_start {
        lunar_year = yy;
        a11 = lunar_month11(yy - 1);
    } else {
        lunar_year = yy + 1;
        b11 = lunar_month11(yy + 1);
    }
    let lunar_day = (day_number - month_start + 1) as u32;
    let diff = (month_start - a11) / 29;
    let mut leap = false;
    let mut lunar_month = diff + 11;
    if b11 - a11 > 365 {
        let leap_diff = leap_month_offset(a11);
        if diff >= leap_diff {
            lunar_month = diff + 10;
            if diff == leap_diff {
                leap = true;
            }
        }
    }
    if lunar_month > 12 {
        lunar_month -= 12;
    }
    let year = if lunar_month >= 11 && diff < 4 { lunar_year - 1 } else { lunar_year };
    LunarDate { day: lunar_day, month: lunar_month as u32, year, leap }
}

const CAN: [&str; 10] = ["Giáp", "Ất", "Bính", "Đinh", "Mậu", "Kỷ", "Canh", "Tân", "Nhâm", "Quý"];
const CHI: [&str; 12] = ["Tý", "Sửu", "Dần", "Mão", "Thìn", "Tỵ", "Ngọ", "Mùi", "Thân", "Dậu", "Tuất", "Hợi"];

/// Tên năm âm lịch theo can chi: 2026 → "Bính Ngọ".
pub fn year_can_chi(year: i32) -> String {
    format!("{} {}", CAN[(year + 6).rem_euclid(10) as usize], CHI[(year + 8).rem_euclid(12) as usize])
}

/// Can chi của ngày (dương lịch).
pub fn day_can_chi(dd: u32, mm: u32, yy: i32) -> String {
    let jd = jd_from_date(dd as i32, mm as i32, yy);
    format!("{} {}", CAN[((jd + 9).rem_euclid(10)) as usize], CHI[((jd + 1).rem_euclid(12)) as usize])
}

/// Tên tháng âm lịch: 1 → "Giêng", 12 → "Chạp", còn lại là số.
pub fn month_name(m: u32) -> String {
    match m {
        1 => "Giêng".into(),
        12 => "Chạp".into(),
        n => n.to_string(),
    }
}

/// Ngày lễ / tết theo âm lịch (ngày, tháng) — chỉ tháng không nhuận.
pub fn lunar_festival(d: LunarDate) -> Option<&'static str> {
    if d.leap {
        return None;
    }
    Some(match (d.day, d.month) {
        (1, 1) => "Tết Nguyên Đán",
        (2, 1) | (3, 1) => "Tết",
        (15, 1) => "Rằm tháng Giêng",
        (3, 3) => "Tết Hàn thực",
        (10, 3) => "Giỗ Tổ Hùng Vương",
        (15, 4) => "Lễ Phật đản",
        (5, 5) => "Tết Đoan ngọ",
        (15, 7) => "Vu Lan",
        (15, 8) => "Tết Trung thu",
        (23, 12) => "Ông Công, Ông Táo",
        _ => return None,
    })
}

/// Ngày lễ theo dương lịch.
pub fn solar_festival(d: u32, m: u32) -> Option<&'static str> {
    Some(match (d, m) {
        (1, 1) => "Tết Dương lịch",
        (14, 2) => "Lễ Tình nhân",
        (8, 3) => "Quốc tế Phụ nữ",
        (30, 4) => "Giải phóng miền Nam",
        (1, 5) => "Quốc tế Lao động",
        (1, 6) => "Quốc tế Thiếu nhi",
        (2, 9) => "Quốc khánh",
        (20, 10) => "Phụ nữ Việt Nam",
        (20, 11) => "Nhà giáo Việt Nam",
        (24, 12) => "Giáng sinh",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(day: u32, month: u32, year: i32, leap: bool) -> LunarDate {
        LunarDate { day, month, year, leap }
    }

    #[test]
    fn tet_dates() {
        assert_eq!(solar_to_lunar(10, 2, 2024), l(1, 1, 2024, false)); // Giáp Thìn
        assert_eq!(solar_to_lunar(29, 1, 2025), l(1, 1, 2025, false)); // Ất Tỵ
        assert_eq!(solar_to_lunar(17, 2, 2026), l(1, 1, 2026, false)); // Bính Ngọ
        assert_eq!(solar_to_lunar(16, 2, 2026), l(29, 12, 2025, false)); // giao thừa
    }

    #[test]
    fn leap_month_2025() {
        // 2025 nhuận tháng 6: 25/7/2025 = 1/6 nhuận.
        assert_eq!(solar_to_lunar(25, 7, 2025), l(1, 6, 2025, true));
        assert_eq!(solar_to_lunar(25, 6, 2025), l(1, 6, 2025, false));
        // Trung thu 2025: 6/10/2025.
        assert_eq!(solar_to_lunar(6, 10, 2025), l(15, 8, 2025, false));
    }

    #[test]
    fn can_chi() {
        assert_eq!(year_can_chi(2026), "Bính Ngọ");
        assert_eq!(year_can_chi(2025), "Ất Tỵ");
        assert_eq!(year_can_chi(2024), "Giáp Thìn");
        // 1/1/2000 là ngày Mậu Ngọ.
        assert_eq!(day_can_chi(1, 1, 2000), "Mậu Ngọ");
        assert_eq!(month_name(1), "Giêng");
    }
}
