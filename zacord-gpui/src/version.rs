// SPDX-License-Identifier: GPL-3.0-or-later
//! Phiên bản ứng dụng theo Semantic Versioning (MAJOR.MINOR.PATCH, nguồn: Cargo.toml).

/// "0.2.0"
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Commit ngắn lúc build ("" nếu build ngoài git; đuôi ".dirty" nếu có thay đổi chưa commit).
pub const GIT_HASH: &str = env!("ZACORD_GIT_HASH");
/// Ngày build (YYYY-MM-DD).
pub const BUILD_DATE: &str = env!("ZACORD_BUILD_DATE");

/// Chuỗi SemVer đầy đủ kèm build metadata: "0.2.0+2223fd5" (không có git → "0.2.0").
pub fn full() -> String {
    if GIT_HASH.is_empty() { VERSION.to_string() } else { format!("{VERSION}+{GIT_HASH}") }
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_semver() {
        let parts: Vec<&str> = super::VERSION.split('.').collect();
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.parse::<u64>().is_ok()));
    }
}
