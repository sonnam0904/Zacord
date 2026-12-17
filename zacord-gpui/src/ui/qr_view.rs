// SPDX-License-Identifier: GPL-3.0-or-later
//
// Vẽ mã QR từ chuỗi (VietQR…) ngay trong app — không cần ảnh từ máy chủ: mã hoá bằng `qrcodegen` (mức
// sửa lỗi M như app ngân hàng), vẽ các ô đen trên nền trắng (kèm viền trắng 4 ô — "quiet zone" chuẩn).

use std::sync::Arc;

use gpui::{AnyElement, Bounds, canvas, div, fill, point, prelude::*, px, rgb, size};
use qrcodegen::{QrCode, QrCodeEcc};

/// Mã QR `data` cỡ `side` px (gồm cả viền trắng). Chuỗi không mã hoá được → ô xám báo lỗi.
pub fn qr(data: &str, side: f32) -> AnyElement {
    let Ok(code) = QrCode::encode_text(data, QrCodeEcc::Medium) else {
        return div()
            .size(px(side))
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(0xdddddd))
            .text_color(rgb(0x333333))
            .child("QR lỗi")
            .into_any_element();
    };
    let code = Arc::new(code);
    div()
        .size(px(side))
        .flex_none()
        .bg(rgb(0xffffff))
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let n = code.size();
                    let quiet = 4;
                    let cells = (n + quiet * 2) as f32;
                    let cell = f32::from(bounds.size.width).min(f32::from(bounds.size.height)) / cells;
                    for y in 0..n {
                        for x in 0..n {
                            if code.get_module(x, y) {
                                let origin = point(
                                    bounds.origin.x + px((x + quiet) as f32 * cell),
                                    bounds.origin.y + px((y + quiet) as f32 * cell),
                                );
                                // +0.5 px chồng mép để không lộ khe trắng giữa các ô khi phóng to/thu nhỏ.
                                window.paint_quad(fill(Bounds::new(origin, size(px(cell + 0.5), px(cell + 0.5))), rgb(0x000000)));
                            }
                        }
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}
