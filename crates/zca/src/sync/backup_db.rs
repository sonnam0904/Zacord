//! Reader for decrypted CrossV2 backup databases — port of `src/sync/backupDb.ts`.
//!
//! One `.db` per conversation, table `ChatContent`. Verified from shared-worker.*.js
//! (@~105946 SQL constants, @~96700 convertCrossV2ToCrossV1). Uses `rusqlite` to open the
//! decrypted file read-only and maps each eligible row to a [`SyncedMessage`].

use std::collections::HashMap;
use std::path::Path;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OpenFlags};

use crate::errors::{Error, Result};
use crate::models::ThreadType;
use crate::sync::types::{SyncedConversation, SyncedMessage};

/// MsgType values excluded from sync (ECard, VideoLive, poll, system/control types).
const EXCLUDED_MSG_TYPES: [i64; 11] = [20, 21, 25, 26, 29, 32, 34, 35, 45, 51, 52];

/// Build the `MsgType != x AND ...` exclude filter (verbatim from the bundle).
fn exclude_filter() -> String {
    EXCLUDED_MSG_TYPES
        .iter()
        .map(|t| format!("MsgType != {t}"))
        .collect::<Vec<_>>()
        .join(" AND ")
}

const SQL_FIRST_TS: &str = "SELECT TimeStamp FROM ChatContent ORDER BY TimeStamp ASC LIMIT 1";

fn sql_page() -> String {
    format!(
        "SELECT * FROM ChatContent WHERE TimeStamp <= (?) AND MsgStatus > 0 AND CliMsgId NOT NULL \
         AND CliMsgId != (?) AND {} ORDER BY TimeStamp DESC LIMIT (?)",
        exclude_filter()
    )
}

fn sql_count() -> String {
    format!(
        "SELECT count(*) as count FROM ChatContent WHERE TimeStamp <= (?) AND MsgStatus > 0 AND \
         cliMsgId NOT NULL AND {}",
        exclude_filter()
    )
}

fn sql_count_by_sender(sender_id: &str) -> String {
    format!(
        "SELECT count(*) as count FROM ChatContent WHERE SenderId = {sender_id} AND MsgStatus > 0 \
         AND {}",
        exclude_filter()
    )
}

/// `MsgType -> runtime type string` (map `Be` from the bundle). Fallback: "webchat".
pub fn msg_type_string(msg_type: i64) -> &'static str {
    match msg_type {
        0 => "webchat",
        2 => "chat.doodle",
        3 => "chat.photo",
        4 => "chat.photo",
        6 => "chat.voice",
        10 => "chat.sticker",
        12 => "chat.recommended",
        15 => "chat.list.action",
        18 => "chat.location.new",
        19 => "chat.video.msg",
        20 => "webchat",
        22 => "share.file",
        23 => "chat.gif",
        24 => "chat.webcontent",
        25 => "chat.video.live.msg",
        26 => "group.poll",
        31 => "chat.photo",
        33 => "chat.delete",
        36 => "chat.undo",
        53 => "chat.webcontent.v2",
        _ => "webchat",
    }
}

/// `MsgContent` là đường dẫn file trên máy (Android/iOS) chứ không phải nội dung tin?
pub fn is_device_path(s: &str) -> bool {
    let s = s.trim();
    !s.contains('\n')
        && ["/storage/", "/sdcard/", "/data/", "/var/mobile/", "/private/var/", "file://", "content://"]
            .iter()
            .any(|p| s.starts_with(p))
}

/// Optional native BinNet parser. Recovers rich attachment payloads from the `BinNet` BLOB.
pub type BinNetParser = Box<dyn Fn(&[u8]) -> Option<serde_json::Value> + Send + Sync>;

/// A raw row read generically (column name → sqlite value), mirroring the JS record object.
type Row = HashMap<String, SqlValue>;

/// Coerce a sqlite value to `i64` (like JS `Number()`).
fn to_i64(v: Option<&SqlValue>) -> i64 {
    match v {
        Some(SqlValue::Integer(i)) => *i,
        Some(SqlValue::Real(r)) => *r as i64,
        Some(SqlValue::Text(t)) => t.trim().parse::<i64>().ok().or_else(|| t.trim().parse::<f64>().ok().map(|f| f as i64)).unwrap_or(0),
        _ => 0,
    }
}

/// Coerce a sqlite value to a `String` (like JS `String()`), returning `None` for NULL.
fn to_string_opt(v: Option<&SqlValue>) -> Option<String> {
    match v {
        Some(SqlValue::Integer(i)) => Some(i.to_string()),
        Some(SqlValue::Real(r)) => Some(r.to_string()),
        Some(SqlValue::Text(t)) => Some(t.clone()),
        Some(SqlValue::Blob(b)) => Some(String::from_utf8_lossy(b).into_owned()),
        _ => None,
    }
}

/// Chuyển một SqlValue thành chuỗi ID: id Zalo là u64, nhưng SQLite chỉ lưu INTEGER i64 có dấu →
/// id > i63 bị lưu ÂM. Diễn giải lại i64 âm thành u64 để ra đúng id dương (khớp realtime/groups).
fn id_to_string(v: &SqlValue) -> Option<String> {
    match v {
        SqlValue::Integer(i) if *i < 0 => Some((*i as u64).to_string()),
        _ => to_string_opt(Some(v)),
    }
}

/// Pick the first non-empty value among candidate column names (các cột ID — dùng [`id_to_string`]).
fn first_of(row: &Row, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(v) = row.get(*k) {
            if let Some(s) = id_to_string(v) {
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

/// Chuẩn hoá ID về u64 dương: id Zalo là u64; nếu đâu đó biểu diễn dưới dạng i64 ÂM (u64 tràn i64,
/// vd backup lưu INTEGER/TEXT âm hoặc tên file âm) → diễn giải lại thành u64. Id dương/không-số giữ nguyên.
fn normalize_id(s: &str) -> String {
    if let Ok(i) = s.parse::<i64>() {
        if i < 0 {
            return (i as u64).to_string();
        }
    }
    s.to_string()
}

/// Strip a leading `g` from `g<digits>` conversation ids (bundle helper `n`).
fn strip_group_prefix(id: &str) -> String {
    if let Some(rest) = id.strip_prefix('g') {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return rest.to_string();
        }
    }
    id.to_string()
}

/// Derive conversation identity from a CrossV2 `.db` filename.
///
/// Group files are named `group_<id>.db` / `g<id>.db` (ownerType 1); user files `<id>.db`.
pub fn conversation_from_db_path(db_path: &Path) -> (String, ThreadType) {
    let name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let lower = name.to_lowercase();
    let is_group = lower.starts_with("group_") || lower.starts_with('g');

    // Match the trailing `([g]?\d+)` before `.db`.
    let stem = {
        let l = name.to_lowercase();
        if let Some(pos) = l.rfind(".db") {
            name[..pos].to_string()
        } else {
            name.clone()
        }
    };
    let bytes = stem.as_bytes();
    let mut i = bytes.len();
    while i > 0 && bytes[i - 1].is_ascii_digit() {
        i -= 1;
    }
    let raw = if i == bytes.len() {
        // No trailing digits — fall back to the whole stem.
        stem.clone()
    } else if i > 0 && (bytes[i - 1] == b'g' || bytes[i - 1] == b'G') {
        stem[i - 1..].to_string()
    } else {
        stem[i..].to_string()
    };

    let thread_id = strip_group_prefix(&raw);
    let thread_type = if is_group { ThreadType::Group } else { ThreadType::User };
    (thread_id, thread_type)
}

/// Reader over one decrypted CrossV2 `.db` file.
pub struct BackupConversationDb {
    conn: Connection,
    pub thread_id: String,
    pub thread_type: ThreadType,
    uid: String,
    bin_net_parser: Option<BinNetParser>,
}

impl BackupConversationDb {
    /// Open a decrypted per-conversation `.db` read-only.
    pub fn open(
        db_path: &Path,
        uid: impl Into<String>,
        bin_net_parser: Option<BinNetParser>,
    ) -> Result<Self> {
        let (thread_id, thread_type) = conversation_from_db_path(db_path);
        // Open READ-WRITE (not read-only): each backup `.db` ships with a `.db-wal` sidecar that
        // SQLite must checkpoint into the main db on open — which needs write access. Opening
        // read-only blocks (busy_timeout retries) or fails recovery. Matches the JS importDbFile
        // ("read-write để áp WAL khi mở").
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| Error::Other(format!("open backup db {db_path:?}: {e}")))?;
        // Don't hang forever if a sidecar lock is contended.
        let _ = conn.busy_timeout(std::time::Duration::from_secs(10));
        Ok(Self { conn, thread_id, thread_type, uid: uid.into(), bin_net_parser })
    }

    /// Oldest message timestamp in this conversation (ms), or `None` if empty.
    pub fn first_timestamp(&self) -> Result<Option<i64>> {
        let mut stmt = self.conn.prepare(SQL_FIRST_TS).map_err(sql_err)?;
        let mut rows = stmt.query([]).map_err(sql_err)?;
        if let Some(r) = rows.next().map_err(sql_err)? {
            let ts: i64 = r.get(0).map_err(sql_err)?;
            Ok(Some(ts))
        } else {
            Ok(None)
        }
    }

    /// Count of eligible messages with `TimeStamp <= upper_ts`.
    pub fn count_messages(&self, upper_ts: i64) -> Result<i64> {
        let mut stmt = self.conn.prepare(&sql_count()).map_err(sql_err)?;
        let n: i64 = stmt
            .query_row([upper_ts], |r| r.get(0))
            .map_err(sql_err)?;
        Ok(n)
    }

    /// true if the logged-in user has sent at least one eligible message here.
    pub fn responded_by_me(&self) -> Result<bool> {
        let mut stmt = self.conn.prepare(&sql_count_by_sender(&self.uid)).map_err(sql_err)?;
        let n: i64 = stmt.query_row([], |r| r.get(0)).map_err(sql_err)?;
        Ok(n > 0)
    }

    /// Read one page of messages, newest first.
    pub fn get_messages(
        &self,
        upper_ts: i64,
        exclude_cli_msg_id: i64,
        limit: i64,
    ) -> Result<Vec<SyncedMessage>> {
        let sql = sql_page();
        let mut stmt = self.conn.prepare(&sql).map_err(sql_err)?;
        let col_names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        let n_cols = col_names.len();

        let rows_iter = stmt
            .query_map(
                rusqlite::params![upper_ts, exclude_cli_msg_id, limit],
                |row| {
                    let mut map = Row::with_capacity(n_cols);
                    for (i, name) in col_names.iter().enumerate() {
                        let v: SqlValue = row.get(i)?;
                        map.insert(name.clone(), v);
                    }
                    Ok(map)
                },
            )
            .map_err(sql_err)?;

        let mut out = Vec::new();
        for r in rows_iter {
            out.push(self.row_to_message(&r.map_err(sql_err)?));
        }
        Ok(out)
    }

    /// Iterate every eligible message, paging by descending `TimeStamp`. Returns newest first.
    pub fn iterate_messages(&self, page_size: i64) -> Result<Vec<SyncedMessage>> {
        let mut out = Vec::new();
        let mut upper_ts = now_ms();
        loop {
            let page = self.get_messages(upper_ts, 0, page_size)?;
            if page.is_empty() {
                break;
            }
            let last_ts = page.last().map(|m| m.ts);
            let got = page.len();
            out.extend(page);
            match last_ts {
                Some(t) if got as i64 >= page_size => upper_ts = t - 1,
                _ => break,
            }
        }
        Ok(out)
    }

    /// Map a raw `ChatContent` row to a [`SyncedMessage`] (port of `convertCrossV2ToCrossV1`).
    fn row_to_message(&self, row: &Row) -> SyncedMessage {
        let msg_type = to_i64(row.get("MsgType"));

        let mut attach_data = None;
        if let (Some(parser), Some(SqlValue::Blob(bin))) = (&self.bin_net_parser, row.get("BinNet"))
        {
            attach_data = parser(bin);
        }

        // Media (ảnh/file/video) backup có `MsgContent` RỖNG — payload nằm trong BinNet. Lấy attach
        // đầu làm `content` (shape giống realtime: {href,thumb,params,title,…}) để UI render được.
        // Bỏ `catId` cho tin KHÔNG phải sticker (khớp convertCrossV2ToCrossV1) để không bị nhận nhầm
        // thành sticker trong parseContent (vốn coi obj có cả id+catId là sticker).
        let mut content = to_string_opt(row.get("MsgContent")).unwrap_or_default();
        let mut local_path = to_string_opt(row.get("LocalPath")).filter(|s| !s.is_empty());
        // Backup Android: tin ảnh/file có `MsgContent` = ĐƯỜNG DẪN file trên điện thoại
        // (/storage/emulated/0/Android/data/com.zing.zalo/…) thay vì rỗng → coi như rỗng (lấy attach
        // từ BinNet), đường dẫn chuyển sang `local_path`.
        let device_path = is_device_path(&content) && attach_data.is_some();
        if device_path {
            if local_path.is_none() {
                local_path = Some(content.trim().to_string());
            }
            content.clear();
        }
        if content.trim().is_empty() {
            if let Some(mut att0) = attach_data
                .as_ref()
                .and_then(|d| d.get("attachs"))
                .and_then(|a| a.as_array())
                .and_then(|a| a.first())
                .cloned()
            {
                if msg_type != 10 {
                    if let Some(obj) = att0.as_object_mut() {
                        obj.remove("catId");
                    }
                }
                content = att0.to_string();
            }
        }

        let from_id = normalize_id(&strip_group_prefix(
            &first_of(row, &["SenderId", "FromId", "fromId", "FromUid", "fromUid"])
                .unwrap_or_else(|| self.thread_id.clone()),
        ));
        let thread_id = normalize_id(&strip_group_prefix(
            &first_of(row, &["OwnerId", "ownerId", "ToId", "toId", "ReceiverId", "ConversationId"])
                .unwrap_or_else(|| self.thread_id.clone()),
        ));
        let ts = to_i64(row.get("TimeStamp"));

        let is_self = from_id == self.uid;
        SyncedMessage {
            thread_type: self.thread_type,
            thread_id,
            from_id,
            cli_msg_id: to_string_opt(row.get("CliMsgId")).unwrap_or_default(),
            global_msg_id: to_string_opt(row.get("GlbMsgId")).unwrap_or_default(),
            r#type: msg_type_string(msg_type).to_string(),
            msg_type,
            content,
            ts,
            ttl: to_i64(row.get("TTL")),
            local_path,
            attach_data,
            is_self,
        }
    }
}

fn sql_err(e: rusqlite::Error) -> Error {
    Error::Other(format!("sqlite: {e}"))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Open every decrypted CrossV2 `.db` in `db_paths` and summarize the conversations.
pub fn list_conversations(
    db_paths: &[std::path::PathBuf],
    uid: &str,
) -> Result<Vec<SyncedConversation>> {
    let mut result = Vec::new();
    for db_path in db_paths {
        let conv = BackupConversationDb::open(db_path, uid, None)?;
        let message_count = conv.count_messages(now_ms())?;
        if message_count > 0 {
            result.push(SyncedConversation {
                thread_id: conv.thread_id.clone(),
                thread_type: conv.thread_type,
                db_path: db_path.to_string_lossy().into_owned(),
                message_count,
                responded_by_me: conv.responded_by_me()?,
            });
        }
    }
    Ok(result)
}
