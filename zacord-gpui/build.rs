// SPDX-License-Identifier: GPL-3.0-or-later
//
// Gắn thông tin build vào binary (hiển thị ở Cài đặt + `zacord-gpui --version`):
//   ZACORD_GIT_HASH   — commit ngắn (+ ".dirty" nếu có thay đổi chưa commit, trừ Cargo.toml/Cargo.lock
//                       vì script đóng gói tự nâng số phiên bản ở đó); "" nếu không có git.
//   ZACORD_BUILD_DATE — ngày build (YYYY-MM-DD, giờ máy build).
// Số phiên bản theo SemVer lấy từ `version` trong Cargo.toml (CARGO_PKG_VERSION) — nguồn DUY NHẤT,
// script đóng gói .deb cũng đọc từ đó.
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let mut hash = git(&["rev-parse", "--short=7", "HEAD"]).unwrap_or_default();
    if !hash.is_empty() && git(&["status", "--porcelain", "--untracked-files=no", "--", ".", ":!Cargo.toml", ":!Cargo.lock"]).is_some_and(|s| !s.is_empty()) {
        hash.push_str(".dirty");
    }
    let date = Command::new("date")
        .arg("+%Y-%m-%d")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    println!("cargo:rustc-env=ZACORD_GIT_HASH={hash}");
    println!("cargo:rustc-env=ZACORD_BUILD_DATE={date}");
    // Build lại khi đổi commit / chỉ mục git (để hash không bị cũ).
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
        println!("cargo:rerun-if-changed={dir}/index");
        if let Some(head) = git(&["symbolic-ref", "-q", "HEAD"]) {
            println!("cargo:rerun-if-changed={dir}/{head}");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");

    // Windows: icon + thông tin phiên bản cho Zacord.exe (Explorer, thanh tác vụ, Properties).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/zacord-icon.ico")
            .set("ProductName", "Zacord")
            .set("FileDescription", "Zacord — Zalo client")
            .set("ProductVersion", &std::env::var("CARGO_PKG_VERSION").unwrap_or_default());
        if let Err(e) = res.compile() {
            println!("cargo:warning=không nhúng được icon Windows: {e}");
        }
        println!("cargo:rerun-if-changed=assets/zacord-icon.ico");
    }
}
