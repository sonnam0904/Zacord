//! Message-sync (Đồng bộ tin nhắn) protocol types — port of `src/sync/types.ts`.
//!
//! Reverse-engineered from the Zalo PC (zalo-linux) bundles. Two backup formats exist:
//!   - format 0 ("CrossV1"): one sqlite file, tables `chats` + `threads`. STUB on Linux.
//!   - format 1 ("CrossV2"): one `.db` per conversation, table `ChatContent`. The working path.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::ThreadType;

/// Which action kicked off a sync run (mirrors the app's `SyncSource` enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i64)]
pub enum SyncSource {
    Manual = 0,
    Resume = 1,
    Overflow = 2,
    FirstTimeLogin = 3,
    Setting = 4,
    LongInactive = 5,
    CscList = 6,
    Csc = 7,
}

/// Backup container format produced by the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i64)]
pub enum BackupFormat {
    /// CrossV1 — single sqlite (chats/threads). Not functional on the Linux native build.
    CrossV1 = 0,
    /// CrossV2 — one `.db` per conversation (ChatContent).
    CrossV2 = 1,
}

impl BackupFormat {
    /// Map a raw numeric `format` field (anything other than 1 → CrossV1).
    pub fn from_i64(v: i64) -> Self {
        match v {
            1 => BackupFormat::CrossV2,
            _ => BackupFormat::CrossV1,
        }
    }
}

/// Mobile-reported status codes carried on the sync control events / responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i64)]
pub enum MobileSyncStatus {
    PcGetNoisedIdFailed = 1026,
    BatchTimeout = 1031,
    WakeUpTimeout = 1033,
    UserRejectBackup = 1101,
    MobileBusySyncing = 1103,
    MobileBusyManualBackup = 1104,
    MobileLowStorage = 1105,
    NoNetwork = 1106,
    UserDontConfirm = 1107,
}

/// Metadata returned by `GET /api/message/get_backupmsginfo` (command 12096).
///
/// Field names are best-effort (see sync README "Residual unknowns"); `raw_response` preserves
/// everything the server returned untouched.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupMsgInfo {
    /// Backup container format (0 = CrossV1, 1 = CrossV2).
    pub format: BackupFormat,
    /// RSA-wrapped symmetric key (base64). RSA-unwrap with the session private key to get the key string.
    pub encrypted_key: String,
    /// Number of conversations in the backup (drives decrypt progress for format 1).
    pub number_of_conversations_count: i64,
    /// Where the encrypted blob can be downloaded (URL or server-relative path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// Backup size in bytes, if provided (used for the low-storage precheck).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    /// Backup creation timestamp (ms), if provided.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<i64>,
    /// Everything the server returned, untouched, for fields not modeled above.
    pub raw_response: Value,
}

/// Result of `request_sync_message` — the server/phone's ack of the sync request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSyncResult {
    pub req_id: String,
    pub raw_response: Value,
}

/// Payload for `pull_mobile_msg` (the real sync trigger). `imei` is filled from ctx.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PullMobileMsgPayload {
    /// Máy tính hiển thị trên prompt điện thoại (thường = hostname).
    pub pc_name: String,
    /// RSA-2048 public key, SPKI DER, base64. Giữ private key để RSA-unwrap temp key sau này.
    pub public_key: String,
    /// Seq cao nhất PC đã có (0 = chưa có gì → full transfer). Mặc định 0.
    #[serde(default)]
    pub from_seq_id: i64,
    /// Cờ retry (0/1). Mặc định 0.
    #[serde(default)]
    pub is_retry: i64,
    /// Seq thấp nhất. Mặc định 0.
    #[serde(default)]
    pub min_seq_id: i64,
    /// Temp key (luồng transfer-after-login). Mặc định "".
    #[serde(default)]
    pub temp_key: String,
}

impl PullMobileMsgPayload {
    /// A payload with just the required fields and all optionals at their defaults.
    pub fn new(pc_name: impl Into<String>, public_key: impl Into<String>) -> Self {
        Self {
            pc_name: pc_name.into(),
            public_key: public_key.into(),
            from_seq_id: 0,
            is_retry: 0,
            min_seq_id: 0,
            temp_key: String::new(),
        }
    }
}

/// The `data` payload embedded in `request-sync` (AES-encrypted JSON inside `params`).
/// Shape is partially known; `extra` is a pass-through for the rest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RequestSyncData {
    /// The session RSA public key (base64 SPKI DER) the phone encrypts the backup key with.
    pub public_key: String,
    /// Zalo client id / imei.
    #[serde(default)]
    pub imei: String,
    /// PC display name shown on the phone's confirm dialog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pc_name: Option<String>,
    /// Any additional fields, preserved verbatim.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// A single decrypted backup message, mapped from a `ChatContent` row.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedMessage {
    /// User vs Group, derived from the conversation's filename prefix.
    pub thread_type: ThreadType,
    /// Conversation id (plain, de-noised).
    pub thread_id: String,
    /// Sender uid (plain, de-noised).
    pub from_id: String,
    /// Client message id (`ChatContent.CliMsgId`).
    pub cli_msg_id: String,
    /// Global message id (`ChatContent.GlbMsgId`).
    pub global_msg_id: String,
    /// Runtime message type string, e.g. "chat.photo" (mapped from MsgType via MSG_TYPE_MAP).
    pub r#type: String,
    /// Raw numeric MsgType from the backup row.
    pub msg_type: i64,
    /// Text / body content (`ChatContent.MsgContent`).
    pub content: String,
    /// Message timestamp in ms (`ChatContent.TimeStamp`). Also used as sequenceId.
    pub ts: i64,
    /// Disappearing-message TTL (`ChatContent.TTL`).
    pub ttl: i64,
    /// Local media path stored in the backup (`ChatContent.LocalPath`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    /// Parsed rich attachment payload (from the BinNet BLOB), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attach_data: Option<Value>,
    /// true if sent by the logged-in account.
    pub is_self: bool,
}

/// A conversation discovered in a backup (one per `.db` file in CrossV2).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedConversation {
    pub thread_id: String,
    pub thread_type: ThreadType,
    /// Absolute path to the decrypted per-conversation `.db` (CrossV2).
    pub db_path: String,
    /// Number of eligible messages (ChatContent, MsgStatus > 0, filtered).
    pub message_count: i64,
    /// true if the logged-in user has sent at least one message in this conversation.
    pub responded_by_me: bool,
}
