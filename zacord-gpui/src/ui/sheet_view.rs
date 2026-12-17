// SPDX-License-Identifier: GPL-3.0-or-later
//
// Xem bảng tính (xlsx/xlsm/xls/ods) trong FileViewer: đọc trực tiếp bằng `calamine` (không cần
// LibreOffice — bản chuyển PDF cắt cột/chữ chồng nhau) rồi vẽ dạng lưới như Excel: tab sheet, tiêu đề
// cột A/B/C…, số dòng, ô chọn được (xem đầy đủ nội dung ở thanh trên).
//
// Markdown: chuyển sang HTML (pulldown-cmark) + CSS tối kiểu GitHub → FileViewer dựng như trang web.

use std::path::Path;

use calamine::{Data, Reader, open_workbook_auto};
use gpui::SharedString;

/// Giới hạn phần hiển thị (bảng rất lớn vẫn mở nhanh).
pub const MAX_ROWS: usize = 5000;
pub const MAX_COLS: usize = 200;

pub struct Sheet {
    pub name: String,
    /// rows[r][c] — đã cắt theo MAX_ROWS × MAX_COLS; mọi dòng cùng độ dài.
    pub rows: Vec<Vec<SharedString>>,
    /// Bề rộng mỗi cột (px), ước theo nội dung.
    pub col_widths: Vec<f32>,
    /// Ô góc trên-trái của vùng dữ liệu (dòng, cột) — để đánh số dòng/cột đúng như Excel.
    pub origin: (usize, usize),
    /// Kích thước thật (trước khi cắt).
    pub total: (usize, usize),
}

impl Sheet {
    pub fn truncated(&self) -> bool {
        self.total.0 > self.rows.len() || self.total.1 > self.col_widths.len()
    }
}

/// Tên cột kiểu Excel: 0 → A, 25 → Z, 26 → AA.
pub fn col_name(mut i: usize) -> String {
    let mut s = Vec::new();
    loop {
        s.push(b'A' + (i % 26) as u8);
        if i < 26 {
            break;
        }
        i = i / 26 - 1;
    }
    s.reverse();
    String::from_utf8(s).unwrap_or_default()
}

fn cell_text(d: &Data) -> String {
    match d {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => {
            if f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{}", *f as i64)
            } else {
                // Bỏ đuôi 0 thừa của số thực (0.1 + 0.2 → 0.3 chứ không phải 0.30000000000000004).
                let s = format!("{:.10}", f);
                s.trim_end_matches('0').trim_end_matches('.').to_string()
            }
        }
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Data::DateTime(dt) => match dt.as_datetime() {
            Some(t) if t.time() == chrono::NaiveTime::MIN => t.format("%d/%m/%Y").to_string(),
            Some(t) if t.date() == chrono::NaiveDate::from_ymd_opt(1899, 12, 31).unwrap_or_default() => {
                t.format("%H:%M:%S").to_string()
            }
            Some(t) => t.format("%d/%m/%Y %H:%M").to_string(),
            None => dt.to_string(),
        },
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("#{e:?}"),
    }
}

/// Bề rộng cột (px) theo nội dung dài nhất (đo theo số ký tự của dòng đầu tiên trong ô).
fn width_for(chars: usize) -> f32 {
    (chars as f32 * 7.4 + 16.0).clamp(56.0, 360.0)
}

/// Đọc mọi sheet của file bảng tính. Lỗi → thông báo tiếng Việt.
pub fn load(path: &Path) -> Result<Vec<Sheet>, String> {
    let mut book = open_workbook_auto(path).map_err(|e| format!("Không đọc được bảng tính: {e}"))?;
    let mut sheets = Vec::new();
    for name in book.sheet_names() {
        let Ok(range) = book.worksheet_range(&name) else { continue };
        let (height, width) = range.get_size();
        let origin = range.start().map(|(r, c)| (r as usize, c as usize)).unwrap_or((0, 0));
        let cols = width.min(MAX_COLS);
        let mut widths = vec![0usize; cols];
        let mut rows: Vec<Vec<SharedString>> = Vec::new();
        for row in range.rows().take(MAX_ROWS) {
            let mut out = Vec::with_capacity(cols);
            for (c, cell) in row.iter().take(cols).enumerate() {
                let text = cell_text(cell);
                let first_line = text.lines().next().unwrap_or("").chars().count();
                widths[c] = widths[c].max(first_line);
                out.push(SharedString::from(text));
            }
            out.resize(cols, SharedString::default());
            rows.push(out);
        }
        sheets.push(Sheet {
            name,
            rows,
            col_widths: widths.into_iter().map(width_for).collect(),
            origin,
            total: (height, width),
        });
    }
    if sheets.is_empty() {
        return Err("Bảng tính không có sheet nào đọc được.".into());
    }
    Ok(sheets)
}

/// Markdown → trang HTML hoàn chỉnh (CSS tối kiểu GitHub, hỗ trợ bảng/gạch ngang/task list/chú thích).
pub fn markdown_to_html(md: &str, title: &str) -> String {
    use pulldown_cmark::{Options, Parser, html};
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_FOOTNOTES);
    opts.insert(Options::ENABLE_HEADING_ATTRIBUTES);
    // Front matter YAML (`---` … `---` đầu file) → khung metadata riêng, thay vì bị hiểu nhầm thành
    // đường kẻ ngang + tiêu đề lớn.
    let md = md.trim_start_matches('\u{feff}');
    let (meta, md) = match md.strip_prefix("---\n").or_else(|| md.strip_prefix("---\r\n")) {
        Some(rest) => match rest.find("\n---") {
            Some(end) => {
                let after = &rest[end + 4..];
                (Some(&rest[..end]), after.split_once('\n').map_or("", |(_, tail)| tail))
            }
            None => (None, md),
        },
        None => (None, md),
    };
    let mut body = String::new();
    if let Some(meta) = meta {
        let esc = meta.replace('&', "&amp;").replace('<', "&lt;");
        body.push_str(&format!("<pre class=\"meta\">{esc}</pre>"));
    }
    html::push_html(&mut body, Parser::new_ext(md, opts));
    let title = title.replace('&', "&amp;").replace('<', "&lt;");
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><title>{title}</title><style>
html{{background:#0d1117}}
body{{margin:0 auto;max-width:980px;padding:32px 40px 48px;color:#e6edf3;background:#0d1117;
 font:16px/1.6 -apple-system,"Segoe UI","Noto Sans",Helvetica,Arial,sans-serif;word-wrap:break-word}}
h1,h2,h3,h4,h5,h6{{margin:24px 0 16px;font-weight:600;line-height:1.25}}
h1{{font-size:2em;padding-bottom:.3em;border-bottom:1px solid #30363d}}
h2{{font-size:1.5em;padding-bottom:.3em;border-bottom:1px solid #30363d}}
h3{{font-size:1.25em}} h4{{font-size:1em}}
p,ul,ol,blockquote,table,pre{{margin:0 0 16px}}
a{{color:#4493f8;text-decoration:none}}
code{{font:85% ui-monospace,SFMono-Regular,"DejaVu Sans Mono",Menlo,monospace;background:#6e768166;padding:.2em .4em;border-radius:6px}}
pre{{background:#161b22;padding:16px;border-radius:6px;overflow:auto;line-height:1.45}}
pre code{{background:none;padding:0;font-size:85%}}
blockquote{{padding:0 1em;color:#9198a1;border-left:.25em solid #3d444d}}
table{{border-collapse:collapse;display:block;width:max-content;max-width:100%;overflow:auto}}
th,td{{padding:6px 13px;border:1px solid #3d444d}}
th{{font-weight:600;background:#151b23}}
tr:nth-child(2n){{background:#151b23}}
hr{{height:.25em;padding:0;margin:24px 0;background:#3d444d;border:0}}
img{{max-width:100%}}
ul,ol{{padding-left:2em}}
li+li{{margin-top:.25em}}
input[type=checkbox]{{margin-right:.4em}}
pre.meta{{font:13px/1.5 ui-monospace,"DejaVu Sans Mono",monospace;color:#9198a1;border:1px solid #30363d;background:#161b22}}
</style></head><body>{body}</body></html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_names() {
        assert_eq!(col_name(0), "A");
        assert_eq!(col_name(25), "Z");
        assert_eq!(col_name(26), "AA");
        assert_eq!(col_name(27), "AB");
        assert_eq!(col_name(701), "ZZ");
        assert_eq!(col_name(702), "AAA");
    }

    #[test]
    fn numbers_render_cleanly() {
        assert_eq!(cell_text(&Data::Float(3.0)), "3");
        assert_eq!(cell_text(&Data::Float(0.1 + 0.2)), "0.3");
        assert_eq!(cell_text(&Data::Float(-2.5)), "-2.5");
        assert_eq!(cell_text(&Data::Bool(true)), "TRUE");
    }

    #[test]
    fn markdown_renders_tables() {
        let html = markdown_to_html("# Tiêu đề\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n- [x] xong", "t");
        assert!(html.contains("<h1>Tiêu đề</h1>"));
        assert!(html.contains("<table>"));
        assert!(html.contains("checkbox"));
        let html = markdown_to_html("---\nid: 1\n---\n# A", "t");
        assert!(html.contains("<pre class=\"meta\">id: 1</pre>"));
        assert!(html.contains("<h1>A</h1>") && !html.contains("<hr"));
    }

    /// Đọc thử một file thật: `ZACORD_TEST_SHEET=/đường/dẫn.xlsx cargo test real_sheet -- --ignored`.
    #[test]
    #[ignore]
    fn real_sheet() {
        let path = std::env::var("ZACORD_TEST_SHEET").expect("ZACORD_TEST_SHEET");
        let sheets = load(Path::new(&path)).expect("load");
        for s in &sheets {
            println!("sheet {:?}: {} dòng × {} cột (gốc {:?}, thật {:?})", s.name, s.rows.len(), s.col_widths.len(), s.origin, s.total);
            for row in s.rows.iter().take(3) {
                println!("  {:?}", row.iter().take(4).map(|c| c.to_string()).collect::<Vec<_>>());
            }
        }
    }
}
