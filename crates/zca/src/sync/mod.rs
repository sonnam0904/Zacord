//! Message-sync (Đồng bộ tin nhắn) sub-module — Rust port of `zca-js/src/sync/*`.
//!
//! Pulls a conversation backup from the phone, decrypts the ZDB4.0 container, and reads the
//! per-conversation `ChatContent` sqlite tables into [`SyncedMessage`]s.
//!
//! IMPORTANT: a full end-to-end run also needs the phone online and the user to confirm the backup
//! on the phone; some status is delivered via push ("syncmsg_info" control events) rather than REST.

pub mod backup_db;
pub mod binnet;
pub mod crypto;
pub mod decrypt_backup;
pub mod endpoints;
pub mod types;
pub mod zdb4;

pub use backup_db::{
    conversation_from_db_path, list_conversations, msg_type_string, BackupConversationDb, BinNetParser,
};
pub use binnet::parse_bin_net;
pub use crypto::{aes_decrypt_no_pad, derive_aes_key, BackupKeySession};
pub use decrypt_backup::{download_backup_blob, DecryptOptions, PureDecryptor};
pub use endpoints::{
    cancel_transfer, clean_sync, get_backup_msg_info, pull_mobile_msg, request_sync_message,
};
pub use types::*;
pub use zdb4::{
    decrypt_zdb4, decrypt_zdb4_stream, parse_zdb4, xz_decompress, Zdb4Entry, Zdb4Parsed,
    Zdb4TableEntry,
};

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::context::Context;
use crate::errors::Result;

/// Options controlling the orchestrator's working directory / parsers.
#[derive(Default)]
pub struct MessageSyncOptions {
    /// Optional native BinNet parser for rich attachments.
    pub bin_net_parser: Option<BinNetParser>,
    /// Working directory for downloaded + decrypted files. Defaults to the OS temp dir.
    pub work_dir: Option<PathBuf>,
}

/// High-level orchestrator for "Đồng bộ tin nhắn" (sync messages from mobile).
///
/// Bundles the pieces of the flow:
///   1. [`MessageSync::request_backup`]  — ask the phone to create a backup (REST pull_mobile_msg)
///   2. [`MessageSync::get_backup_info`] — poll backup metadata           (REST get_backupmsginfo)
///   3. [`MessageSync::download_backup`] + [`MessageSync::decrypt_backup`] — fetch + decrypt the blob
///   4. [`MessageSync::read_conversation`] / [`MessageSync::read_all_messages`] — read messages
pub struct MessageSync {
    ctx: Arc<Context>,
    /// The ephemeral RSA session used to receive the wrapped backup key.
    pub key_session: BackupKeySession,
    opts: MessageSyncOptions,
}

impl MessageSync {
    /// Create an orchestrator with a fresh RSA-2048 session key pair.
    pub fn new(ctx: Arc<Context>, opts: MessageSyncOptions) -> Result<Self> {
        Ok(Self { ctx, key_session: BackupKeySession::new()?, opts })
    }

    /// (1) TRIGGER: yêu cầu điện thoại backup + đồng bộ → mobile hiện prompt "Xác nhận đồng bộ".
    ///
    /// Dùng RSA public key của phiên này + imei (từ ctx). Kết quả xác nhận về bất đồng bộ qua
    /// listener (`sync_event`: act user_confirm / syncmsg_info).
    pub async fn request_backup(
        &self,
        pc_name: Option<String>,
        from_seq_id: i64,
        is_retry: i64,
        min_seq_id: i64,
        temp_key: String,
    ) -> Result<serde_json::Value> {
        let payload = PullMobileMsgPayload {
            pc_name: pc_name.unwrap_or_else(default_pc_name),
            public_key: self.key_session.public_key_base64.clone(),
            from_seq_id,
            is_retry,
            min_seq_id,
            temp_key,
        };
        pull_mobile_msg(&self.ctx, &payload).await
    }

    /// (2) Poll backup metadata (format, wrapped key, conversation count, download descriptor).
    pub async fn get_backup_info(&self, nretry: i64) -> Result<BackupMsgInfo> {
        get_backup_msg_info(&self.ctx, nretry).await
    }

    /// Download the encrypted blob using the authenticated request path.
    pub async fn download_backup(&self, url: &str, output_path: Option<PathBuf>) -> Result<PathBuf> {
        let out = output_path.unwrap_or_else(|| self.work_dir().join("backup.enc"));
        download_backup_blob(&self.ctx, url, &out).await
    }

    /// (3a) Decrypt a downloaded encrypted backup blob into sqlite `.db` file(s).
    ///
    /// RSA-unwraps `info.encrypted_key` with this session's key, then runs [`PureDecryptor`].
    /// `on_progress` receives a 0..=100 percentage after each file.
    pub fn decrypt_backup<F: FnMut(u8)>(
        &self,
        info: &BackupMsgInfo,
        input_path: &Path,
        output_dir: Option<PathBuf>,
        on_progress: F,
    ) -> Result<Vec<PathBuf>> {
        let key_string = self.key_session.decrypt_key(&info.encrypted_key, info.format)?;
        let out_dir = output_dir.unwrap_or_else(|| self.work_dir().join("decrypted"));
        let opts = DecryptOptions {
            input_path: input_path.to_path_buf(),
            output_dir: out_dir,
            key_string,
            format: info.format,
            number_of_conversations_count: info.number_of_conversations_count,
        };
        PureDecryptor::new().decrypt(&opts, on_progress)
    }

    /// (3b) Read all eligible messages from one decrypted CrossV2 `.db`.
    pub fn read_conversation(&self, db_path: &Path) -> Result<Vec<SyncedMessage>> {
        // BinNet parser is not cloneable; a per-call parser would need to be passed in. Read
        // without rich-attachment parsing here (text/metadata still import).
        let conv = BackupConversationDb::open(db_path, self.uid(), None)?;
        conv.iterate_messages(2000)
    }

    /// List conversations across a set of decrypted `.db` files.
    pub fn list_conversations(&self, db_paths: &[PathBuf]) -> Result<Vec<SyncedConversation>> {
        list_conversations(db_paths, &self.uid())
    }

    /// Read every message from every decrypted `.db` (flattened).
    pub fn read_all_messages(&self, db_paths: &[PathBuf]) -> Result<Vec<SyncedMessage>> {
        let mut out = Vec::new();
        for p in db_paths {
            out.extend(self.read_conversation(p)?);
        }
        Ok(out)
    }

    /// Tear down the server-side snapshot after a successful sync.
    pub async fn clean_sync(&self) -> Result<serde_json::Value> {
        clean_sync(&self.ctx, &self.key_session.public_key_base64).await
    }

    /// Abort an in-flight transfer.
    pub async fn cancel_transfer(&self, pc_name: &str) -> Result<serde_json::Value> {
        cancel_transfer(&self.ctx, pc_name, &self.key_session.public_key_base64).await
    }

    fn uid(&self) -> String {
        self.ctx.uid.clone()
    }

    fn work_dir(&self) -> PathBuf {
        self.opts.work_dir.clone().unwrap_or_else(|| {
            let uid = if self.ctx.uid.is_empty() { "user" } else { &self.ctx.uid };
            std::env::temp_dir().join(format!("zca-sync-{uid}"))
        })
    }
}

/// Best-effort PC display name shown on the phone's confirm dialog (`os.hostname()` equivalent).
fn default_pc_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "zca-pc".to_string())
}
