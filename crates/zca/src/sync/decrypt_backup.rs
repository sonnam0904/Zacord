//! Backup decryptor + blob download — port of `src/sync/decryptBackup.ts`.
//!
//! The TS file shipped two decryptors: `NativeAddonDecryptor` (the compiled `db-cross-v4-native.node`)
//! and a `PureJsDecryptor` whose container/xz step was a stub. In Rust we have a full pure-Rust
//! ZDB4.0 implementation (see [`crate::sync::zdb4`]), so [`PureDecryptor`] does the whole pipeline:
//! AES-256-CBC (zero IV, 64 KiB chunks, no pad) → parse ZDB4.0 table → xz decompress → write `.db`(s).

use std::fs;
use std::path::{Path, PathBuf};

use crate::context::Context;
use crate::errors::{Error, Result};
use crate::http::{self, RequestOptions};
use crate::sync::types::BackupFormat;
use crate::sync::zdb4::decrypt_zdb4;

/// Inputs for [`PureDecryptor::decrypt`].
pub struct DecryptOptions {
    /// Path to the downloaded encrypted backup blob.
    pub input_path: PathBuf,
    /// Directory to write decrypted `.db` file(s) into.
    pub output_dir: PathBuf,
    /// The RSA-unwrapped key string (see [`crate::sync::crypto::BackupKeySession::decrypt_key`]).
    pub key_string: String,
    /// Container format (0 = CrossV1 single file, 1 = CrossV2 multi-file).
    pub format: BackupFormat,
    /// Total conversation count, used for progress reporting (format 1).
    pub number_of_conversations_count: i64,
}

/// Pure-Rust backup decryptor — runs the full ZDB4.0 pipeline, no native addon required.
#[derive(Debug, Default, Clone)]
pub struct PureDecryptor;

impl PureDecryptor {
    pub fn new() -> Self {
        PureDecryptor
    }

    /// Decrypt the blob at `input_path` into `output_dir`; returns the written `.db` paths.
    ///
    /// `on_progress` is invoked with a 0..=100 percentage after each file is written.
    pub fn decrypt<F: FnMut(u8)>(
        &self,
        opts: &DecryptOptions,
        mut on_progress: F,
    ) -> Result<Vec<PathBuf>> {
        if opts.format == BackupFormat::CrossV1 {
            // CrossV1 (single sqlite, tables chats/threads) uses the native `decompressAndDecryptDb`
            // path which is a different container layout — not reverse-engineered here.
            return Err(Error::Other(
                "PureDecryptor: CrossV1 (format 0) container is not implemented; only CrossV2 \
                 (ZDB4.0) is supported."
                    .into(),
            ));
        }

        let ciphertext = fs::read(&opts.input_path)?;
        let files = decrypt_zdb4(&ciphertext, &opts.key_string)?;

        fs::create_dir_all(&opts.output_dir)?;
        let total = files.len().max(1);
        let mut paths = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let dest = opts.output_dir.join(&f.name);
            fs::write(&dest, &f.data)?;
            if dest.extension().and_then(|e| e.to_str()) == Some("db") {
                paths.push(dest);
            }
            let pct = (((i + 1) as f64 / total as f64) * 100.0).floor() as u8;
            on_progress(pct);
        }
        Ok(paths)
    }
}

/// Download an encrypted backup blob to a local file using the authenticated request path.
///
/// Uses [`http::request`] with `raw = false` so the session cookies/headers are applied. Returns the
/// output path.
pub async fn download_backup_blob(ctx: &Context, url: &str, output_path: &Path) -> Result<PathBuf> {
    // trans-bin returns 400 without the Zalo-PC User-Agent (see sync/README.md), so override it.
    let mut opts = RequestOptions::get();
    opts.headers.push(("User-Agent".into(), crate::sync::endpoints::ZALO_PC_UA.to_string()));
    let resp = http::request(ctx, url, opts, false).await?;
    if !resp.status().is_success() {
        return Err(Error::msg(format!(
            "Download backup failed: HTTP {}",
            resp.status().as_u16()
        )));
    }
    let bytes = resp.bytes().await?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(output_path, &bytes)?;
    Ok(output_path.to_path_buf())
}
