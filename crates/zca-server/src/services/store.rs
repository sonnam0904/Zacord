//! Storage layer — a single **SQLite** database for everything.
//!
//! Replaces the original MongoDB (`credentials` + `messages` collections) with two SQLite
//! tables of the same shape. Credentials keep the soft-delete semantics (`deleted_at` NULL =
//! active); messages keep the dedupe key `(uid, conv_id, cli_msg_id)` from `messageStore.js` /
//! `syncMessagesService.js`.
//!
//! Access is serialized through a single `Connection` behind a `Mutex` (WAL mode on). The
//! workload — a handful of sessions upserting messages — doesn't need a pool; each critical
//! section is short and never holds the lock across an `.await`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::config::Config;
use crate::services::vault::{self, Purpose};
use crate::models::StoredCredentials;

/// Current epoch milliseconds (JS `Date.now()`).
fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A fully-formed message row, ready to upsert. Built by the realtime listener (from the
/// websocket envelope) and by the sync service (from decrypted backup rows).
#[derive(Debug, Clone, Default)]
pub struct MessageRow {
    pub uid: String,
    pub session_id: String,
    pub conv_id: String,
    pub thread_type: i64,
    pub msg_id: String,
    pub cli_msg_id: String,
    pub from_id: String,
    pub msg_type: i64,
    pub type_: String,
    pub content: String,
    pub attach_data: Option<String>,
    pub local_path: String,
    pub ttl: i64,
    pub ts: i64,
}

/// SQLite-backed store. Cloneable (shares the underlying connection via `Arc`).
#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    /// Open (creating parent dirs + the file) and run migrations. `STORAGE_TYPE` no longer
    /// exists — this is always SQLite.
    pub async fn connect(config: &Config) -> anyhow::Result<Self> {
        let path = &config.sqlite_path;
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        vault::init()?;
        migrate(&conn)?;
        encrypt_legacy(&conn)?;
        // Kênh nguồn của mục trong bảng ví cũ (bản sao lưu mang theo; ví cũ chỉ có Zalo).
        if conn.prepare("SELECT kind FROM bank_accounts LIMIT 1").is_err() {
            conn.execute("ALTER TABLE bank_accounts ADD COLUMN kind TEXT NOT NULL DEFAULT 'zalo'", [])?;
        }
        // Phiên đã đăng xuất ở các bản trước (chỉ đánh dấu, còn giữ cookie) → xoá hẳn.
        conn.execute("DELETE FROM credentials WHERE deleted_at IS NOT NULL", [])?;

        tracing::info!("SQLite Connected: {path}");
        let store = Store { conn: Arc::new(Mutex::new(conn)) };
        store.wallet_import_legacy();
        Ok(store)
    }

    // ---- meta key/value ------------------------------------------------------------------

    /// Giá trị `meta[key]` (None nếu chưa có).
    pub fn meta_get(&self, key: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| r.get::<_, String>(0)).ok()
    }

    /// Ghi `meta[key] = value`.
    pub fn meta_set(&self, key: &str, value: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)", params![key, value]);
    }

    // ---- thư viện ảnh / video / file (media_library) ---------------------------------------

    /// Tin ảnh/video/file CHƯA có bản ghi trong `media_files` (mới → cũ): (uid, conv, msgId, cliMsgId,
    /// type, content, ts).
    #[allow(clippy::type_complexity)]
    pub fn media_candidates(&self, types: &[&str], limit: i64) -> Vec<(String, String, String, String, String, String, i64, String)> {
        let conn = self.conn.lock().unwrap();
        let filter = format!(",{},", types.join(","));
        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT m.uid, m.conv_id, m.msg_id, m.cli_msg_id, m.type, m.content, m.ts, COALESCE(m.session_id, '') FROM messages m
             WHERE instr(?1, ',' || m.type || ',') > 0
               AND NOT EXISTS (SELECT 1 FROM media_files f WHERE f.uid = m.uid AND f.conv_id = m.conv_id
                               AND f.msg_id = m.msg_id AND f.cli_msg_id = m.cli_msg_id)
             ORDER BY m.ts DESC LIMIT ?2",
        ) else {
            return Vec::new();
        };
        stmt.query_map(params![filter, limit], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Ghi kết quả tải một file (status: ok | failed | skipped).
    #[allow(clippy::too_many_arguments)]
    pub fn media_record(
        &self,
        key: (&str, &str, &str, &str),
        kind: &str,
        url: &str,
        thumb: &str,
        rel_path: &str,
        size: i64,
        ts: i64,
        status: &str,
        error: &str,
    ) {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let _ = conn.execute(
            "INSERT OR REPLACE INTO media_files (uid, conv_id, msg_id, cli_msg_id, kind, url, thumb, rel_path, size, ts,
                                                 status, error, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![key.0, key.1, key.2, key.3, kind, url, thumb, rel_path, size, ts, status, error, now],
        );
    }

    /// Thống kê: [(kind, status, số file, tổng byte)].
    pub fn media_stats(&self) -> Vec<(String, String, i64, i64)> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) =
            conn.prepare("SELECT kind, status, COUNT(*), COALESCE(SUM(size),0) FROM media_files GROUP BY kind, status")
        else {
            return Vec::new();
        };
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map(|rows| rows.flatten().collect())
            .unwrap_or_default()
    }

    /// Số tin ảnh/video/file còn chờ tải.
    pub fn media_pending(&self, types: &[&str]) -> i64 {
        let conn = self.conn.lock().unwrap();
        let filter = format!(",{},", types.join(","));
        conn.query_row(
            "SELECT COUNT(*) FROM messages m WHERE instr(?1, ',' || m.type || ',') > 0
               AND NOT EXISTS (SELECT 1 FROM media_files f WHERE f.uid = m.uid AND f.conv_id = m.conv_id
                               AND f.msg_id = m.msg_id AND f.cli_msg_id = m.cli_msg_id)",
            params![filter],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    /// Mọi bản ghi đã tải xong (để xuất manifest khi export).
    pub fn media_ok_rows(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT uid, conv_id, msg_id, cli_msg_id, kind, url, thumb, rel_path, size, ts FROM media_files WHERE status = 'ok'",
        ) else {
            return Vec::new();
        };
        stmt.query_map([], |r| {
            Ok(json!({
                "uid": r.get::<_, String>(0)?, "convId": r.get::<_, String>(1)?, "msgId": r.get::<_, String>(2)?,
                "cliMsgId": r.get::<_, String>(3)?, "kind": r.get::<_, String>(4)?, "url": r.get::<_, String>(5)?,
                "thumb": r.get::<_, String>(6)?, "relPath": r.get::<_, String>(7)?, "size": r.get::<_, i64>(8)?,
                "ts": r.get::<_, i64>(9)?,
            }))
        })
        .map(|rows| rows.flatten().collect())
        .unwrap_or_default()
    }

    /// Bỏ các bản ghi lỗi/bỏ qua → worker thử lại (vd sau khi nhập thư viện / đổi giới hạn dung lượng).
    pub fn media_reset_failed(&self) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM media_files WHERE status <> 'ok'", []);
    }

    // ---- sao lưu / khôi phục toàn bộ dữ liệu (services::media_library export/import) ----------

    /// Chụp bản sao nhất quán của DB vào `out` (VACUUM INTO) rồi BỎ dữ liệu gắn với máy này:
    /// `credentials` (cookie đăng nhập Zalo — không mang sang máy khác), `clipboard_history` (mã hoá bằng
    /// khoá của máy này — máy khác không giải mã được), `meta` (imei thiết bị, cấu hình
    /// thư mục, con trỏ đồng bộ) và `scheduled_messages` (tránh 2 máy cùng gửi một tin hẹn giờ).
    ///
    /// `clip_password` có giá trị → lịch sử clipboard đi kèm trong bảng `backup_clipboard`, MÃ HOÁ LẠI bằng
    /// khoá sinh từ mật khẩu (vault::BackupCipher) để máy khác khôi phục được. Trả về số mục clipboard đã đưa vào.
    pub fn snapshot_to(&self, out: &Path, clip_password: Option<&str>) -> Result<usize, String> {
        let _ = std::fs::remove_file(out);
        let clips = if clip_password.is_some() { self.clip_list() } else { Vec::new() };
        let wallet = self.wallet_list();
        {
            let conn = self.conn.lock().unwrap();
            conn.execute("VACUUM INTO ?1", params![out.to_string_lossy()])
                .map_err(|e| format!("Không chụp được database: {e}"))?;
        }
        let snap = Connection::open(out).map_err(|e| format!("Không mở được bản chụp database: {e}"))?;
        snap.execute_batch(
            "DELETE FROM credentials; DELETE FROM meta; DELETE FROM scheduled_messages; DELETE FROM clipboard_history;
             DELETE FROM wallet; DELETE FROM bank_accounts;",
        )
        .map_err(|e| format!("Không làm sạch được bản chụp database: {e}"))?;
        // Ví QR mã hoá bằng khoá của máy này: có mật khẩu → mã hoá lại bằng mật khẩu; không có → để dạng đọc được như
        // tin nhắn trong bản sao lưu (máy khác mới khôi phục được).
        if clip_password.is_none() {
            for v in &wallet {
                let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
                snap.execute(
                    "INSERT INTO bank_accounts (uid, kind, conv_id, thread_type, bank_bin, bank_name, account, holder, amount, purpose,
                         vietqr, qr_image, logo, label, source_msg_id, source_cli_msg_id, created_at)
                     VALUES (?1,?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                    params![
                        s("kind"), s("convId"), v["threadType"].as_i64().unwrap_or(0), s("bin"), s("bankName"), s("account"), s("holder"),
                        s("amount"), s("purpose"), s("vietqr"), s("qrImage"), s("logo"), s("label"), s("msgId"), s("cliMsgId"),
                        v["createdAt"].as_i64().unwrap_or(0)
                    ],
                )
                .map_err(|e| format!("Không ghi được Ví QR vào bản sao lưu: {e}"))?;
            }
        }
        if let Some(password) = clip_password {
            let salt = vault::BackupCipher::random_salt();
            let cipher = vault::BackupCipher::new(password, &salt, vault::BACKUP_KDF_ITERS);
            let write = || -> rusqlite::Result<()> {
                snap.execute_batch(
                    "CREATE TABLE backup_info (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                     CREATE TABLE backup_clipboard (content TEXT NOT NULL, ts INTEGER NOT NULL,
                                                    pinned INTEGER NOT NULL, external INTEGER NOT NULL);
                     CREATE TABLE backup_wallet (content TEXT NOT NULL);
                     BEGIN;",
                )?;
                for v in &wallet {
                    snap.execute("INSERT INTO backup_wallet (content) VALUES (?1)", params![cipher.encrypt("backup:wallet", &v.to_string())])?;
                }
                use base64::Engine as _;
                let info = [
                    ("kdf", "pbkdf2-hmac-sha512".to_string()),
                    ("iterations", vault::BACKUP_KDF_ITERS.to_string()),
                    ("salt", base64::engine::general_purpose::STANDARD.encode(&salt)),
                    ("check", cipher.check_token()),
                ];
                for (k, v) in info {
                    snap.execute("INSERT INTO backup_info (key, value) VALUES (?1, ?2)", params![k, v])?;
                }
                for c in &clips {
                    snap.execute(
                        "INSERT INTO backup_clipboard (content, ts, pinned, external) VALUES (?1, ?2, ?3, ?4)",
                        params![
                            cipher.encrypt("backup:clipboard", c["text"].as_str().unwrap_or_default()),
                            c["ts"].as_i64().unwrap_or(0),
                            c["pinned"].as_bool().unwrap_or(false) as i64,
                            c["external"].as_bool().unwrap_or(false) as i64,
                        ],
                    )?;
                }
                snap.execute_batch("COMMIT;")
            };
            write().map_err(|e| format!("Không ghi được lịch sử clipboard vào bản sao lưu: {e}"))?;
        }
        snap.execute_batch("VACUUM;").map_err(|e| format!("Không làm sạch được bản chụp database: {e}"))?;
        Ok(clips.len())
    }

    /// Bản sao lưu có lịch sử clipboard (bảo vệ bằng mật khẩu) không — trả về số mục.
    pub fn backup_clipboard_count(backup: &Path) -> Option<i64> {
        let conn = Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
        conn.query_row("SELECT COUNT(*) FROM backup_clipboard", [], |r| r.get(0)).ok()
    }

    /// Mật khẩu có mở được lịch sử clipboard trong bản sao lưu không. Err = sai mật khẩu / bản sao lưu hỏng.
    pub fn backup_clipboard_cipher(backup: &Path, password: &str) -> Result<vault::BackupCipher, String> {
        use base64::Engine as _;
        let conn = Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("Không mở được database sao lưu: {e}"))?;
        let get = |k: &str| -> Result<String, String> {
            conn.query_row("SELECT value FROM backup_info WHERE key = ?1", params![k], |r| r.get(0))
                .map_err(|_| "Bản sao lưu thiếu thông tin mã hoá".to_string())
        };
        if get("kdf")? != "pbkdf2-hmac-sha512" {
            return Err("Bản sao lưu dùng kiểu mã hoá không hỗ trợ".into());
        }
        let iterations: u32 = get("iterations")?.parse().map_err(|_| "Bản sao lưu hỏng (iterations)".to_string())?;
        let salt = base64::engine::general_purpose::STANDARD.decode(get("salt")?).map_err(|_| "Bản sao lưu hỏng (salt)".to_string())?;
        let cipher = vault::BackupCipher::new(password, &salt, iterations);
        if !cipher.verify(&get("check")?) {
            return Err("Sai mật khẩu sao lưu".into());
        }
        Ok(cipher)
    }

    /// Đưa lịch sử clipboard từ bản sao lưu vào DB này: giải mã bằng mật khẩu → mã hoá lại bằng khoá máy
    /// này (clip_add). Trùng nội dung thì gộp (giữ ghim nếu bên nào có ghim). Trả về số mục đã xử lý.
    pub fn restore_clipboard_from(&self, backup: &Path, cipher: &vault::BackupCipher) -> Result<usize, String> {
        let rows: Vec<(String, i64, i64, i64)> = {
            let conn = Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|e| format!("Không mở được database sao lưu: {e}"))?;
            let mut stmt = conn
                .prepare("SELECT content, ts, pinned, external FROM backup_clipboard")
                .map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(|e| e.to_string())?;
            rows.flatten().collect()
        };
        let mut n = 0;
        for (content, ts, pinned, external) in rows {
            let text = cipher.decrypt("backup:clipboard", &content)?;
            self.clip_add(&text, ts, external != 0, (pinned != 0).then_some(true));
            n += 1;
        }
        Ok(n)
    }

    /// Số mục Ví QR được bảo vệ bằng mật khẩu trong bản sao lưu.
    pub fn backup_wallet_count(backup: &Path) -> i64 {
        Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .and_then(|c| c.query_row("SELECT COUNT(*) FROM backup_wallet", [], |r| r.get(0)))
            .unwrap_or(0)
    }

    /// Đưa Ví QR được bảo vệ bằng mật khẩu trong bản sao lưu vào ví của máy này. Trả số mục mới (đã có thì giữ nguyên).
    pub fn restore_wallet_from(&self, backup: &Path, cipher: &vault::BackupCipher) -> Result<usize, String> {
        let conn = Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| format!("Không mở được database sao lưu: {e}"))?;
        // Bản sao lưu của phiên bản trước không có bảng này (Ví QR nằm ở bank_accounts, merge_from lo).
        let Ok(mut stmt) = conn.prepare("SELECT content FROM backup_wallet") else { return Ok(0) };
        let rows: Vec<String> = stmt.query_map([], |r| r.get(0)).map_err(|e| e.to_string())?.flatten().collect();
        let mut known: std::collections::HashSet<String> = self.wallet_list().iter().map(wallet_key).collect();
        let mut n = 0;
        for content in rows {
            let v: Value = serde_json::from_str(&cipher.decrypt("backup:wallet", &content)?).map_err(|e| e.to_string())?;
            if known.insert(wallet_key(&v)) && self.wallet_save(&v).is_some() {
                n += 1;
            }
        }
        Ok(n)
    }

    /// Gộp dữ liệu từ một DB sao lưu (`snapshot_to` của máy khác / lần trước) vào DB này. Bản ghi ĐÃ CÓ
    /// được giữ nguyên (tin nhắn khoá theo uid + hội thoại + cliMsgId → không bao giờ nhân đôi), chỉ thêm
    /// cái còn thiếu → dùng được cùng/xen kẽ với đồng bộ từ điện thoại theo thứ tự bất kỳ. Mốc đã đọc lấy
    /// mốc mới hơn. Trả về số bản ghi mới theo bảng (vd {"messages": 1234, …}).
    pub fn merge_from(&self, backup: &Path) -> Result<Value, String> {
        // (bảng, cột bỏ qua khi chép, mệnh đề xử lý trùng)
        const TABLES: &[(&str, &[&str], &str)] = &[
            ("messages", &[], "OR IGNORE"),
            ("profiles", &[], "OR IGNORE"),
            ("groups", &[], "OR IGNORE"),
            ("contacts", &[], "OR IGNORE"),
            ("group_members", &[], "OR IGNORE"),
            ("reactions", &[], "OR IGNORE"),
            ("bank_accounts", &["id"], "OR IGNORE"),
            ("reads", &[], ""),
        ];
        let conn = self.conn.lock().unwrap();
        conn.execute("ATTACH DATABASE ?1 AS bak", params![backup.to_string_lossy()])
            .map_err(|e| format!("Không mở được database sao lưu: {e}"))?;
        let result = (|| -> Result<Value, String> {
            let cols = |schema: &str, table: &str| -> Vec<String> {
                conn.prepare(&format!("PRAGMA {schema}.table_info(\"{table}\")"))
                    .and_then(|mut s| s.query_map([], |r| r.get::<_, String>(1)).map(|rows| rows.flatten().collect()))
                    .unwrap_or_default()
            };
            let mut added = serde_json::Map::new();
            conn.execute_batch("BEGIN").map_err(|e| e.to_string())?;
            for (table, skip, conflict) in TABLES {
                let mine = cols("main", table);
                let theirs = cols("bak", table);
                // Chỉ chép cột cả hai bên đều có (bản sao lưu từ phiên bản cũ/mới hơn vẫn nhập được).
                let common: Vec<String> =
                    mine.into_iter().filter(|c| theirs.contains(c) && !skip.contains(&c.as_str())).map(|c| format!("\"{c}\"")).collect();
                if common.is_empty() {
                    continue;
                }
                let list = common.join(", ");
                let sql = if *table == "reads" {
                    format!(
                        "INSERT INTO main.reads ({list}) SELECT {list} FROM bak.reads WHERE true
                         ON CONFLICT(uid, conv_id) DO UPDATE SET last_read_ts = MAX(last_read_ts, excluded.last_read_ts)"
                    )
                } else {
                    format!("INSERT {conflict} INTO main.\"{table}\" ({list}) SELECT {list} FROM bak.\"{table}\"")
                };
                let before = conn.total_changes();
                if let Err(e) = conn.execute(&sql, []) {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(format!("Lỗi khi gộp bảng {table}: {e}"));
                }
                added.insert((*table).into(), json!(conn.total_changes() - before));
            }
            conn.execute_batch("COMMIT").map_err(|e| e.to_string())?;
            Ok(Value::Object(added))
        })();
        let _ = conn.execute("DETACH DATABASE bak", []);
        drop(conn);
        // Ví QR trong bản sao lưu vừa vào bảng trung chuyển → đưa vào ví đã mã hoá; báo đúng số mục mới.
        let wallet = self.wallet_import_legacy();
        result.map(|mut added| {
            added["bank_accounts"] = json!(wallet);
            added
        })
    }

    /// Các tài khoản (uid) có tin trong DB.
    pub fn message_uids(&self) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        conn.prepare("SELECT DISTINCT uid FROM messages")
            .and_then(|mut s| s.query_map([], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().collect()))
            .unwrap_or_default()
    }

    /// File đã lưu của một tin: (rel_path, kind) nếu có.
    fn media_rel_for(conn: &Connection, uid: &str, conv: &str, msg_id: &str, cli: &str) -> Option<(String, String)> {
        conn.query_row(
            "SELECT rel_path, kind FROM media_files WHERE uid=?1 AND conv_id=?2 AND msg_id=?3 AND cli_msg_id=?4 AND status='ok'",
            params![uid, conv, msg_id, cli],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    }

    // ---- device identity ------------------------------------------------------------

    /// A STABLE device imei for this installation, created once and reused for every login.
    /// Mirrors the real Zalo PC client (one persistent device id) so repeated logins are treated
    /// as the same device instead of piling up new sessions (which triggers error 102).
    pub fn device_imei(&self) -> String {
        let conn = self.conn.lock().unwrap();
        if let Ok(v) =
            conn.query_row("SELECT value FROM meta WHERE key = 'device_imei'", [], |r| r.get::<_, String>(0))
        {
            match vault::decrypt(Purpose::Credentials, DEVICE_IMEI_AAD, &v) {
                Ok(imei) => return imei,
                Err(e) => tracing::error!("Không giải mã được device imei ({e}) → tạo mới"),
            }
        }
        let imei = zca::crypto::generate_zalo_uuid(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0",
        );
        let _ = conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('device_imei', ?1)",
            params![vault::encrypt(Purpose::Credentials, DEVICE_IMEI_AAD, &imei)],
        );
        tracing::info!("Generated stable device imei");
        imei
    }

    // ---- lịch sử Clipboard Manager (nội dung mã hoá — services::vault) ----------------------

    /// Toàn bộ lịch sử, mới nhất trước: [{text, ts, pinned, external}]. Dòng không giải mã được bị bỏ qua.
    pub fn clip_list(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) =
            conn.prepare("SELECT text_hash, content, ts, pinned, external FROM clipboard_history ORDER BY ts DESC")
        else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?))
        });
        let Ok(rows) = rows else { return Vec::new() };
        rows.flatten()
            .filter_map(|(hash, content, ts, pinned, external)| {
                let text = vault::decrypt(Purpose::Clipboard, &hash, &content)
                    .map_err(|e| tracing::warn!("Bỏ qua mục clipboard không giải mã được: {e}"))
                    .ok()?;
                Some(json!({ "text": text, "ts": ts, "pinned": pinned != 0, "external": external != 0 }))
            })
            .collect()
    }

    /// Thêm / cập nhật (trùng nội dung → cập nhật thời điểm, giữ trạng thái ghim trừ khi `pinned` có giá trị).
    pub fn clip_add(&self, text: &str, ts: i64, external: bool, pinned: Option<bool>) {
        let hash = vault::clip_hash(text);
        let content = vault::encrypt(Purpose::Clipboard, &hash, text);
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO clipboard_history (text_hash, content, ts, pinned, external) VALUES (?1, ?2, ?3, COALESCE(?4, 0), ?5)
             ON CONFLICT(text_hash) DO UPDATE SET content = excluded.content, ts = MAX(ts, excluded.ts),
                 external = excluded.external, pinned = COALESCE(?4, pinned)",
            params![hash, content, ts, pinned.map(i64::from), external as i64],
        );
    }

    pub fn clip_set_pinned(&self, text: &str, pinned: bool) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE clipboard_history SET pinned = ?2 WHERE text_hash = ?1",
            params![vault::clip_hash(text), pinned as i64],
        );
    }

    pub fn clip_remove(&self, text: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM clipboard_history WHERE text_hash = ?1", params![vault::clip_hash(text)]);
    }

    /// Xoá lịch sử (giữ mục ghim nếu `keep_pinned`).
    pub fn clip_clear(&self, keep_pinned: bool) {
        let conn = self.conn.lock().unwrap();
        let sql = if keep_pinned { "DELETE FROM clipboard_history WHERE pinned = 0" } else { "DELETE FROM clipboard_history" };
        let _ = conn.execute(sql, []);
    }

    /// Xoá mục không ghim cũ hơn `retention_hours` (0 = không theo thời gian) và vượt quá `max_items`.
    pub fn clip_purge(&self, retention_hours: i64, max_items: i64) {
        let conn = self.conn.lock().unwrap();
        if retention_hours > 0 {
            let cutoff = now_ms() - retention_hours * 3_600_000;
            let _ = conn.execute("DELETE FROM clipboard_history WHERE pinned = 0 AND ts < ?1", params![cutoff]);
        }
        if max_items > 0 {
            let _ = conn.execute(
                "DELETE FROM clipboard_history WHERE pinned = 0 AND id NOT IN
                   (SELECT id FROM clipboard_history ORDER BY pinned DESC, ts DESC LIMIT ?1)",
                params![max_items],
            );
        }
    }

    // ---- credentials ----------------------------------------------------------------

    /// `saveCredentials(sessionId, { cookie, imei, userAgent })` — upsert + clear `deleted_at`.
    pub async fn save_credentials(&self, session_id: &str, creds: &StoredCredentials) {
        tracing::info!("Saving credentials for session: {session_id}");
        let cookie_json = serde_json::to_string(&creds.cookie).unwrap_or_else(|_| "[]".into());
        // Không lưu raw: cookie + imei mã hoá AES-256-GCM (services::vault).
        let cookie_json = vault::encrypt(Purpose::Credentials, &cred_aad(session_id, "cookie"), &cookie_json);
        let imei = vault::encrypt(Purpose::Credentials, &cred_aad(session_id, "imei"), &creds.imei);
        let ts = now_ms();
        let conn = self.conn.lock().unwrap();
        let res = conn.execute(
            "INSERT INTO credentials (session_id, cookie, imei, user_agent, last_updated, deleted_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?5, ?5)
             ON CONFLICT(session_id) DO UPDATE SET
                 cookie=excluded.cookie,
                 imei=excluded.imei,
                 user_agent=excluded.user_agent,
                 last_updated=excluded.last_updated,
                 deleted_at=NULL,
                 updated_at=excluded.updated_at",
            params![session_id, cookie_json, imei, creds.user_agent, ts],
        );
        match res {
            Ok(_) => {
                // Flush WAL → main .db so the row is visible to external DB viewers immediately
                // (credential writes are infrequent, so the checkpoint cost is negligible).
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                tracing::info!("Credentials saved to SQLite successfully");
            }
            Err(e) => tracing::error!("Error saving credentials: {e}"),
        }
    }

    /// `readCredentials(sessionId)` — active (non-soft-deleted) record only.
    pub async fn read_credentials(&self, session_id: &str) -> Option<StoredCredentials> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT cookie, imei, user_agent FROM credentials
             WHERE session_id = ?1 AND deleted_at IS NULL",
            params![session_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|(cookie, imei, ua)| decrypt_credentials(session_id, &cookie, &imei, ua))
    }

    /// Active-credential existence check used by `getSessionStatus`.
    pub async fn credential_exists(&self, session_id: &str) -> bool {
        self.read_credentials(session_id).await.is_some()
    }

    /// Đăng xuất: xoá hẳn cookie + imei của phiên (không giữ lại bản mã của phiên đã bỏ).
    pub async fn soft_delete_credentials(&self, session_id: &str) {
        let conn = self.conn.lock().unwrap();
        match conn.execute(
            "DELETE FROM credentials WHERE session_id = ?1",
            params![session_id],
        ) {
            Ok(_) => tracing::info!("[Session {session_id}] Credentials deleted (SQLite)"),
            Err(e) => tracing::error!("[Session {session_id}] Error soft deleting credentials: {e}"),
        }
    }

    /// All active credentials — used by `autoReconnectAllSessions`.
    pub async fn find_all_active(&self) -> Vec<(String, StoredCredentials)> {
        let conn = self.conn.lock().unwrap();
        let mut out = Vec::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT session_id, cookie, imei, user_agent FROM credentials WHERE deleted_at IS NULL",
        ) else {
            return out;
        };
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
        });
        if let Ok(rows) = rows {
            for (session_id, cookie, imei, ua) in rows.flatten() {
                if let Some(creds) = decrypt_credentials(&session_id, &cookie, &imei, ua) {
                    out.push((session_id, creds));
                }
            }
        }
        out
    }

    // ---- messages -------------------------------------------------------------------

    /// Danh sách conv_id các NHÓM đã biết (thread_type=1), sắp theo tin mới nhất GIẢM DẦN — để bù
    /// lịch sử nhóm (getGroupChatHistory) ưu tiên nhóm hoạt động gần đây, cap số lượng ở nơi gọi.
    /// Theo TÀI KHOẢN (uid), không theo phiên: đăng xuất rồi quét QR lại (phiên mới) vẫn thấy nhóm cũ.
    pub async fn group_conv_ids(&self, uid: &str) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare(
            "SELECT conv_id FROM messages WHERE uid = ?1 AND thread_type = 1
             GROUP BY conv_id ORDER BY MAX(ts) DESC",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![uid], |r| r.get::<_, String>(0));
        match rows {
            Ok(it) => it.filter_map(|r| r.ok()).filter(|s| !s.is_empty()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// `ts` lớn nhất (mới nhất) đang có trong DB của TÀI KHOẢN — mốc "đã biết tới đâu" để backfill
    /// phân trang biết khi nào chạm vùng tin cũ đã có (dừng, khỏi kéo cả lịch sử). Theo uid để đăng
    /// nhập lại (phiên mới) nối tiếp được dữ liệu cũ.
    pub async fn newest_message_ts(&self, uid: &str) -> i64 {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COALESCE(MAX(ts), 0) FROM messages WHERE uid = ?1",
            params![uid],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
    }

    /// Bulk upsert fully-formed message rows keyed by `(uid, conv_id, cli_msg_id)`.
    /// Returns the number of rows written (inserted or updated).
    pub async fn upsert_messages(&self, rows: &[MessageRow]) -> u64 {
        if rows.is_empty() {
            return 0;
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = match conn.transaction() {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("SQLite tx begin lỗi: {e}");
                return 0;
            }
        };
        let mut written = 0u64;
        {
            let mut stmt = match tx.prepare_cached(
                "INSERT INTO messages
                   (uid, session_id, conv_id, thread_type, msg_id, cli_msg_id, from_id,
                    msg_type, type, content, attach_data, local_path, ttl, ts, sent_at,
                    created_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?16)
                 ON CONFLICT(uid, conv_id, cli_msg_id) DO UPDATE SET
                    session_id=excluded.session_id,
                    thread_type=excluded.thread_type,
                    msg_id=excluded.msg_id,
                    from_id=excluded.from_id,
                    msg_type=excluded.msg_type,
                    type=excluded.type,
                    content=excluded.content,
                    attach_data=excluded.attach_data,
                    local_path=excluded.local_path,
                    ttl=excluded.ttl,
                    ts=excluded.ts,
                    sent_at=excluded.sent_at,
                    updated_at=excluded.updated_at",
            ) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("SQLite prepare lỗi: {e}");
                    return 0;
                }
            };
            let now = now_ms();
            for r in rows {
                let sent_at = if r.ts != 0 { Some(r.ts) } else { None };
                let res = stmt.execute(params![
                    r.uid,
                    r.session_id,
                    r.conv_id,
                    r.thread_type,
                    r.msg_id,
                    r.cli_msg_id,
                    r.from_id,
                    r.msg_type,
                    r.type_,
                    r.content,
                    r.attach_data,
                    r.local_path,
                    r.ttl,
                    r.ts,
                    sent_at,
                    now,
                ]);
                match res {
                    Ok(n) => written += n as u64,
                    Err(e) => tracing::error!("SQLite upsert (message) lỗi: {e}"),
                }
            }
        }
        if let Err(e) = tx.commit() {
            tracing::error!("SQLite tx commit lỗi: {e}");
            return 0;
        }
        // Có ảnh / video / file mới → đánh thức worker thư viện tải ngay (không chờ chu kỳ 20 giây).
        if rows.iter().any(|r| matches!(r.type_.as_str(), "chat.photo" | "chat.video.msg" | "share.file")) {
            crate::services::media_library::wake_worker();
        }
        written
    }

    /// Hợp nhất dual-id cho NHÓM: dời toàn bộ tin (và mốc đã đọc) của một hội thoại nhóm từ
    /// `old_conv` (id NGẮN — backup tin cũ dùng) sang `new_conv` (id NOISE/dài — danh sách nhóm
    /// + tin realtime dùng). Sau đó `list_conversations` (GROUP BY conv_id) gộp tin sync & realtime
    /// về một hội thoại duy nhất khớp bản ghi `groups` canonical.
    ///
    /// Dedupe theo PK `(uid, conv_id, cli_msg_id)` — tin đã có ở `new_conv` được giữ, bản cũ bị xoá.
    /// Trả số tin thực sự di dời.
    pub async fn rekey_group_conv(&self, uid: &str, old_conv: &str, new_conv: &str) -> u64 {
        self.rekey_conv_typed(uid, old_conv, new_conv, 1).await
    }

    /// Hợp nhất dual-id cho `thread_type` cho trước (nhóm=1, DM=0): dời tin + mốc đã đọc từ `old_conv`
    /// sang `new_conv`. Dùng cho cả nhóm (id ngắn backup → id dài) lẫn DM (id ngắn → userId dài — id
    /// mà realtime/echo và API gửi dùng).
    pub async fn rekey_conv_typed(&self, uid: &str, old_conv: &str, new_conv: &str, thread_type: i64) -> u64 {
        if old_conv == new_conv || old_conv.is_empty() || new_conv.is_empty() {
            return 0;
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = match conn.transaction() {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("SQLite rekey tx begin lỗi: {e}");
                return 0;
            }
        };
        let now = now_ms();
        // UPDATE OR IGNORE: hàng nào đụng PK ở new_conv (đã có bản realtime) thì bỏ qua, giữ ở old.
        let moved = tx
            .execute(
                "UPDATE OR IGNORE messages SET conv_id=?3, updated_at=?4
                 WHERE uid=?1 AND conv_id=?2 AND thread_type=?5",
                params![uid, old_conv, new_conv, now, thread_type],
            )
            .unwrap_or_else(|e| {
                tracing::error!("SQLite rekey (messages) lỗi: {e}");
                0
            }) as u64;
        // Xoá các bản cũ còn sót (đã có bản trùng ở new_conv) để không hiện hội thoại rỗng theo id ngắn.
        let _ = tx.execute(
            "DELETE FROM messages WHERE uid=?1 AND conv_id=?2 AND thread_type=?3",
            params![uid, old_conv, thread_type],
        );
        // reads: gộp mốc đã đọc, giữ last_read_ts lớn hơn.
        let _ = tx.execute(
            "INSERT INTO reads (uid, conv_id, last_read_ts, updated_at)
               SELECT uid, ?3, last_read_ts, ?4 FROM reads WHERE uid=?1 AND conv_id=?2
             ON CONFLICT(uid, conv_id) DO UPDATE SET
               last_read_ts = MAX(reads.last_read_ts, excluded.last_read_ts),
               updated_at = excluded.updated_at",
            params![uid, old_conv, new_conv, now],
        );
        let _ = tx.execute(
            "DELETE FROM reads WHERE uid=?1 AND conv_id=?2",
            params![uid, old_conv],
        );
        if let Err(e) = tx.commit() {
            tracing::error!("SQLite rekey commit lỗi: {e}");
            return 0;
        }
        moved
    }

    /// Resolve id GỬI thật cho DM: tin/hội thoại có thể đang dùng id NGẮN (backup), nhưng Zalo API
    /// gửi + realtime echo dùng `userId` DÀI (lưu trong `profiles.raw.userId`). Trả userId dài nếu
    /// khác `conv_id`, ngược lại `None`.
    pub async fn resolve_user_send_id(&self, conv_id: &str) -> Option<String> {
        let conn = self.conn.lock().unwrap();
        let raw: Option<String> = conn
            .query_row("SELECT raw FROM profiles WHERE uid=?1", params![conv_id], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        let v: Value = serde_json::from_str(&raw?).ok()?;
        let long = v.get("userId").and_then(|x| {
            x.as_str().map(str::to_string).or_else(|| x.as_i64().map(|n| n.to_string()))
        })?;
        (!long.is_empty() && long != conv_id).then_some(long)
    }

    /// Dọn các lệnh THU HỒI cũ đã lỡ lưu thành tin (type `chat.undo`, content OBJECT có `cliMsgId`
    /// trỏ tin gốc): đánh dấu tin gốc recalled rồi XOÁ dòng lệnh. Chạy lúc khởi động để sửa dữ liệu
    /// đã sync trước khi có fix ở listener. Trả số lệnh đã xử lý.
    pub async fn cleanup_undo_events(&self, uid: &str) -> u64 {
        // (conv_id_của_lệnh, cli_tin_gốc, rowid_lệnh)
        let events: Vec<(String, String, i64)> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = match conn.prepare(
                "SELECT rowid, conv_id, content FROM messages WHERE uid=?1 AND type='chat.undo' AND content LIKE '{%'",
            ) {
                Ok(s) => s,
                Err(_) => return 0,
            };
            let rows = stmt.query_map(params![uid], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            });
            let mut out = Vec::new();
            if let Ok(rows) = rows {
                for (rowid, conv, content) in rows.flatten() {
                    if let Ok(v) = serde_json::from_str::<Value>(&content) {
                        let cli = v.get("cliMsgId").and_then(|x| {
                            x.as_str().map(str::to_string).or_else(|| x.as_i64().map(|n| n.to_string()))
                        });
                        if let Some(cli) = cli {
                            if !cli.is_empty() {
                                out.push((conv, cli, rowid));
                            }
                        }
                    }
                }
            }
            out
        };
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        let mut n = 0u64;
        for (conv, cli, rowid) in events {
            // Đánh dấu tin gốc recalled theo cli_msg_id (bất kể conv — tránh lệch dual-id). GIỮ content.
            let _ = conn.execute(
                "UPDATE messages SET type='recalled', updated_at=?3 WHERE uid=?1 AND cli_msg_id=?2",
                params![uid, cli, now],
            );
            let _ = conn.execute("DELETE FROM messages WHERE rowid=?1", params![rowid]);
            let _ = conv; // conv không cần cho match (đã match theo cli)
            n += 1;
        }
        n
    }

    /// Hợp nhất dual-id cho MỌI DM: dời tin từ id NGẮN sang `userId` DÀI (dựa trên `profiles`), để
    /// lịch sử sync + tin realtime/echo + API gửi cùng một hội thoại. Chạy lúc khởi động (idempotent —
    /// sau lần đầu các conv ngắn rỗng nên không dời gì thêm). Trả tổng số tin đã dời.
    pub async fn consolidate_dm_ids(&self, uid: &str) -> u64 {
        let pairs: Vec<(String, String)> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = match conn.prepare("SELECT uid, raw FROM profiles WHERE raw IS NOT NULL") {
                Ok(s) => s,
                Err(_) => return 0,
            };
            let rows = stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            });
            let mut out = Vec::new();
            if let Ok(rows) = rows {
                for (short, raw) in rows.flatten() {
                    let Some(raw) = raw else { continue };
                    let Ok(v) = serde_json::from_str::<Value>(&raw) else { continue };
                    let long = v.get("userId").and_then(|x| {
                        x.as_str().map(str::to_string).or_else(|| x.as_i64().map(|n| n.to_string()))
                    });
                    if let Some(long) = long {
                        if !long.is_empty() && long != short {
                            out.push((short, long));
                        }
                    }
                }
            }
            out
        };
        let mut moved = 0u64;
        for (short, long) in pairs {
            moved += self.rekey_conv_typed(uid, &short, &long, 0).await;
        }
        moved
    }

    // ---- read side (chat UI) --------------------------------------------------------
    //
    // These power the Zacord client: a conversation list (one row per thread, latest
    // message + total count) and a paginated message history per thread. Both are scoped to
    // the logged-in account (`uid`) so one DB can hold several sessions without bleeding.

    /// One row per `conv_id` for this account: the latest message's fields plus the total
    /// message count, newest thread first. Relies on SQLite's documented bare-column rule —
    /// with a single `MAX(ts)`, the other bare columns come from that same (latest) row.
    pub async fn list_conversations(&self, uid: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT conv_id, thread_type, msg_id, cli_msg_id, from_id, msg_type, type,
                    content, ttl, MAX(ts) AS ts, COUNT(*) AS cnt
             FROM messages
             WHERE uid = ?1
             GROUP BY conv_id
             ORDER BY ts DESC",
        ) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("SQLite prepare (list_conversations) lỗi: {e}");
                return Vec::new();
            }
        };
        let rows = stmt.query_map(params![uid], |row| {
            let mut v = message_row_to_value(row, uid)?;
            if let Value::Object(map) = &mut v {
                let cnt: i64 = row.get("cnt")?;
                map.insert("messageCount".into(), Value::from(cnt));
            }
            Ok(v)
        });
        let mut convs = collect_rows(rows);

        // Danh bạ đã nạp chưa? Chưa nạp (0 bạn) thì KHÔNG gắn nhãn "người lạ" (tránh gắn nhầm cả list).
        let has_contacts: bool = conn
            .query_row("SELECT EXISTS(SELECT 1 FROM contacts WHERE owner_uid = ?1)", params![uid], |r| r.get(0))
            .unwrap_or(false);

        // Enrich: gắn tên + avatar cho mỗi hội thoại (user → profiles, group → groups).
        for c in &mut convs {
            let Value::Object(map) = c else { continue };
            let conv_id = map.get("convId").and_then(Value::as_str).unwrap_or("").to_string();
            let is_group = map.get("threadType").and_then(Value::as_i64).unwrap_or(0) == 1;
            let (name, avatar) = if is_group {
                conn.query_row(
                    "SELECT name, avatar_url FROM groups WHERE group_id = ?1",
                    params![conv_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or_default()
            } else {
                let row = conn
                    .query_row(
                        "SELECT display_name, avatar_url, raw FROM profiles WHERE uid = ?1",
                        params![conv_id],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<String>>(2)?,
                            ))
                        },
                    )
                    .optional()
                    .ok()
                    .flatten();
                // Nhãn OA (Official Account) để UI phân biệt — nhận từ raw profile.
                let is_oa = row.as_ref().map(|(_, _, raw)| is_oa_profile(raw.as_deref())).unwrap_or(false);
                if is_oa {
                    map.insert("isOa".into(), Value::from(true));
                }
                // Nhãn NGƯỜI LẠ: DM không phải OA, không phải chính mình, và KHÔNG có trong danh bạ
                // bạn bè. Hội thoại có thể dùng id NGẮN (tin backfill/sync) trong khi danh bạ lưu
                // `userId` DÀI → so cả hai. `isFr==1` trong raw profile cũng coi là bạn.
                if has_contacts && !is_oa && conv_id != uid {
                    let raw_v: Option<Value> = row
                        .as_ref()
                        .and_then(|(_, _, raw)| raw.as_deref())
                        .and_then(|r| serde_json::from_str(r).ok());
                    let long_id = raw_v
                        .as_ref()
                        .and_then(|v| v.get("userId"))
                        .and_then(|x| x.as_str().map(str::to_string).or_else(|| x.as_i64().map(|n| n.to_string())))
                        .unwrap_or_default();
                    let is_fr = raw_v.as_ref().and_then(|v| v.get("isFr")).and_then(Value::as_i64) == Some(1);
                    let in_contacts: bool = conn
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM contacts WHERE owner_uid = ?1 AND uid IN (?2, ?3))",
                            params![uid, conv_id, if long_id.is_empty() { conv_id.clone() } else { long_id }],
                            |r| r.get(0),
                        )
                        .unwrap_or(false);
                    if !in_contacts && !is_fr {
                        map.insert("isStranger".into(), Value::from(true));
                    }
                }
                row.map(|(n, a, _)| (n, a)).unwrap_or_default()
            };
            map.insert("name".into(), Value::from(name));
            map.insert("avatar".into(), Value::from(avatar));

            // Nhóm: tên người gửi tin cuối (danh sách hội thoại hiện "Tên: nội dung"). `name` ở trên là tên
            // nhóm nên dùng khoá riêng; tin của chính mình → `senderIsMe` (UI ghi "Bạn").
            if is_group {
                let from = map.get("fromId").and_then(Value::as_str).unwrap_or("").to_string();
                if !from.is_empty() {
                    if from == uid {
                        map.insert("senderIsMe".into(), Value::from(true));
                    } else if let Some((sender, long_id)) = conn
                        .query_row(
                            "SELECT display_name, CAST(json_extract(raw,'$.userId') AS TEXT) FROM profiles WHERE uid = ?1",
                            params![from],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                        )
                        .optional()
                        .ok()
                        .flatten()
                    {
                        map.insert("senderName".into(), Value::from(sender));
                        map.insert("colorId".into(), Value::from(canonical_or(long_id, &from)));
                    }
                }
            }

            // Mốc đã đọc + số tin chưa đọc (ts > last_read_ts). Chưa có mốc → 0 (coi như đã đọc).
            let last_read: i64 = conn
                .query_row(
                    "SELECT last_read_ts FROM reads WHERE uid=?1 AND conv_id=?2",
                    params![uid, conv_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten()
                .unwrap_or(-1);
            let unread: i64 = if last_read < 0 {
                0 // chưa từng có mốc → chưa tính (client sẽ baseline lần đầu)
            } else {
                conn.query_row(
                    "SELECT COUNT(*) FROM messages WHERE uid=?1 AND conv_id=?2 AND ts > ?3",
                    params![uid, conv_id, last_read],
                    |r| r.get(0),
                )
                .unwrap_or(0)
            };
            map.insert("unread".into(), Value::from(unread));
            map.insert("lastReadTs".into(), Value::from(if last_read < 0 { 0 } else { last_read }));
        }
        convs
    }

    /// Đặt mốc đã đọc cho một hội thoại (last_read_ts). `ts=0` → dùng ts của tin mới nhất conv đó.
    /// Thay TOÀN BỘ danh sách hội thoại ghim của `uid` (theo danh sách vừa lấy từ Zalo).
    /// Trả `true` nếu danh sách có thay đổi so với bản đang lưu.
    pub fn set_pinned_conversations(&self, uid: &str, conv_ids: &[String]) -> bool {
        let mut conn = self.conn.lock().unwrap();
        let mut old: Vec<String> = conn
            .prepare("SELECT conv_id FROM pinned_conversations WHERE uid = ?1")
            .and_then(|mut st| st.query_map(params![uid], |r| r.get(0))?.collect())
            .unwrap_or_default();
        let mut new: Vec<String> = conv_ids.to_vec();
        old.sort();
        new.sort();
        new.dedup();
        if old == new {
            return false;
        }
        let Ok(tx) = conn.transaction() else { return false };
        let _ = tx.execute("DELETE FROM pinned_conversations WHERE uid = ?1", params![uid]);
        for id in &new {
            let _ = tx.execute(
                "INSERT OR IGNORE INTO pinned_conversations (uid, conv_id) VALUES (?1, ?2)",
                params![uid, id],
            );
        }
        tx.commit().is_ok()
    }

    /// Ghim / bỏ ghim MỘT hội thoại trong bản sao cục bộ (sau khi ghim qua API thành công).
    pub fn set_conversation_pinned(&self, uid: &str, conv_id: &str, pinned: bool) {
        let conn = self.conn.lock().unwrap();
        let sql = if pinned {
            "INSERT OR IGNORE INTO pinned_conversations (uid, conv_id) VALUES (?1, ?2)"
        } else {
            "DELETE FROM pinned_conversations WHERE uid = ?1 AND conv_id = ?2"
        };
        let _ = conn.execute(sql, params![uid, conv_id]);
    }

    /// Danh sách hội thoại ghim đã lưu của `uid`.
    pub fn pinned_conversations(&self, uid: &str) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        conn.prepare("SELECT conv_id FROM pinned_conversations WHERE uid = ?1 ORDER BY rowid")
            .and_then(|mut st| st.query_map(params![uid], |r| r.get(0))?.collect())
            .unwrap_or_default()
    }

    pub async fn mark_read(&self, uid: &str, conv_id: &str, ts: i64) {
        let conn = self.conn.lock().unwrap();
        let ts = if ts > 0 {
            ts
        } else {
            conn.query_row(
                "SELECT MAX(ts) FROM messages WHERE uid=?1 AND conv_id=?2",
                params![uid, conv_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
            .unwrap_or(0)
        };
        let _ = conn.execute(
            "INSERT INTO reads (uid, conv_id, last_read_ts, updated_at) VALUES (?1,?2,?3,?4)
             ON CONFLICT(uid, conv_id) DO UPDATE SET
                last_read_ts = MAX(reads.last_read_ts, excluded.last_read_ts),
                updated_at = excluded.updated_at",
            params![uid, conv_id, ts, now_ms()],
        );
    }

    /// Baseline: đánh dấu TẤT CẢ hội thoại đã đọc tới tin mới nhất (gọi 1 lần ở lần đăng nhập đầu).
    pub async fn mark_all_read(&self, uid: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO reads (uid, conv_id, last_read_ts, updated_at)
             SELECT uid, conv_id, MAX(ts), ?2 FROM messages WHERE uid=?1 GROUP BY conv_id
             ON CONFLICT(uid, conv_id) DO UPDATE SET
                last_read_ts = MAX(reads.last_read_ts, excluded.last_read_ts),
                updated_at = excluded.updated_at",
            params![uid, now_ms()],
        );
    }

    // ---- directory: profiles / groups / contacts -----------------------------------
    //
    // Resolve tên hiển thị + avatar cho người gửi và nhóm (UI cần hiện tên thật thay vì id),
    // và lưu danh bạ bạn bè thành bảng riêng để bắt đầu nhắn tin tới người trong danh bạ.

    /// Upsert một hồ sơ user (uid → tên + avatar + phone). `raw` giữ JSON gốc cho field tương lai.
    pub async fn upsert_profile(
        &self,
        uid: &str,
        display_name: &str,
        avatar_url: &str,
        phone: &str,
        raw: Option<&Value>,
    ) {
        if uid.is_empty() {
            return;
        }
        let raw_s = raw.map(|v| v.to_string());
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        // COALESCE giữ giá trị cũ nếu nguồn mới để trống (vd dName từ tin đến không có avatar).
        let _ = conn.execute(
            "INSERT INTO profiles (uid, display_name, avatar_url, phone, raw, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(uid) DO UPDATE SET
                display_name = CASE WHEN excluded.display_name <> '' THEN excluded.display_name ELSE profiles.display_name END,
                avatar_url   = CASE WHEN excluded.avatar_url   <> '' THEN excluded.avatar_url   ELSE profiles.avatar_url   END,
                phone        = CASE WHEN excluded.phone        <> '' THEN excluded.phone        ELSE profiles.phone        END,
                raw          = COALESCE(excluded.raw, profiles.raw),
                updated_at   = excluded.updated_at",
            params![uid, display_name, avatar_url, phone, raw_s, now],
        );
    }

    /// Lưu hồ sơ vừa hỏi Zalo rồi chép ảnh + tên sang MỌI hàng của cùng người (Zalo dùng hai id: tin trong nhóm mang id
    /// ngắn, hội thoại / hồ sơ mang id dài — mỗi id một hàng). Trả các id vừa đổi ẢNH hoặc tên so với bản đã lưu.
    pub async fn refresh_profile(&self, uid: &str, name: &str, avatar: &str, phone: &str, raw: &Value) -> Vec<String> {
        if uid.is_empty() {
            return Vec::new();
        }
        let long = match raw.get("userId") {
            Some(Value::String(s)) if !s.is_empty() && s != "0" => s.clone(),
            Some(Value::Number(n)) if n.as_u64() != Some(0) => n.to_string(),
            _ => uid.to_string(),
        };
        let old: Vec<(String, String, String)> = {
            let conn = self.conn.lock().unwrap();
            let Ok(mut stmt) = conn.prepare_cached(
                "SELECT uid, display_name, avatar_url FROM profiles
                 WHERE uid IN (?1, ?2) OR CAST(json_extract(raw,'$.userId') AS TEXT) = ?2",
            ) else {
                return Vec::new();
            };
            let rows = stmt.query_map(params![uid, long], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
            rows.map(|it| it.flatten().collect()).unwrap_or_default()
        };
        self.upsert_profile(uid, name, avatar, phone, Some(raw)).await;
        for (id, ..) in old.iter().filter(|(id, ..)| id != uid) {
            self.upsert_profile(id, name, avatar, phone, None).await;
        }
        if !avatar.is_empty() {
            let conn = self.conn.lock().unwrap();
            let _ = conn.execute("UPDATE contacts SET avatar_url = ?2 WHERE uid = ?1", params![long, avatar]);
        }
        old.into_iter()
            .filter(|(_, n, a)| (!name.is_empty() && n != name) || (!avatar.is_empty() && !same_picture(a, avatar)))
            .map(|(id, ..)| id)
            .collect()
    }

    /// Đã quá `ttl_ms` kể từ lần hỏi lại ảnh đại diện gần nhất của `key` (người: id dài; nhóm: "g" + id) chưa; rồi thì ghi
    /// nhận là vừa hỏi. Lưu trong DB nên mở lại ứng dụng không phải hỏi lại từ đầu.
    pub fn take_avatar_check(&self, key: &str, ttl_ms: i64) -> bool {
        let (now, conn) = (now_ms(), self.conn.lock().unwrap());
        // Mốc nằm ở tương lai (đồng hồ máy từng chạy sai) cũng coi là đã hết hạn.
        conn.execute(
            "INSERT INTO avatar_checks (id, checked_at) VALUES (?1, ?2)
             ON CONFLICT(id) DO UPDATE SET checked_at = excluded.checked_at
                WHERE checked_at <= excluded.checked_at - ?3 OR checked_at > excluded.checked_at",
            params![key, now, ttl_ms],
        )
        .unwrap_or(0)
            > 0
    }

    /// Danh bạ vừa nạp chỉ ghi vào hàng id dài → chép ảnh sang hàng id ngắn của cùng người.
    pub async fn sync_short_id_avatars(&self) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE profiles SET avatar_url = (SELECT l.avatar_url FROM profiles l WHERE l.uid = CAST(json_extract(profiles.raw,'$.userId') AS TEXT))
             WHERE EXISTS (SELECT 1 FROM profiles l WHERE l.uid = CAST(json_extract(profiles.raw,'$.userId') AS TEXT)
                           AND l.uid <> profiles.uid AND l.avatar_url <> '' AND l.avatar_url <> profiles.avatar_url)",
            [],
        );
    }

    /// uid cần resolve: chưa có hàng trong `profiles` HOẶC có nhưng display_name rỗng.
    pub async fn needs_profile(&self, uid: &str) -> bool {
        if uid.is_empty() {
            return false;
        }
        let conn = self.conn.lock().unwrap();
        let name: Option<String> = conn
            .query_row("SELECT display_name FROM profiles WHERE uid = ?1", params![uid], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        name.map(|n| n.is_empty()).unwrap_or(true)
    }

    /// group_id cần resolve: chưa có hàng trong `groups` HOẶC có nhưng name rỗng.
    pub async fn needs_group(&self, group_id: &str) -> bool {
        if group_id.is_empty() {
            return false;
        }
        let conn = self.conn.lock().unwrap();
        let name: Option<String> = conn
            .query_row("SELECT name FROM groups WHERE group_id = ?1", params![group_id], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        name.map(|n| n.is_empty()).unwrap_or(true)
    }

    /// Mọi id cần resolve cho một tài khoản (dùng sau khi đồng bộ tin cũ từ điện thoại):
    /// trả `(users, groups)` — users = conv_id DM (thread_type=0) + mọi from_id người gửi;
    /// groups = conv_id nhóm (thread_type=1). Để resolve_unknowns lọc tiếp cái nào còn thiếu tên.
    pub async fn sync_resolve_targets(&self, uid: &str) -> (Vec<String>, Vec<String>) {
        let conn = self.conn.lock().unwrap();
        let collect = |sql: &str| -> Vec<String> {
            let mut out = Vec::new();
            if let Ok(mut stmt) = conn.prepare(sql) {
                if let Ok(rows) = stmt.query_map(params![uid], |r| r.get::<_, String>(0)) {
                    for r in rows.flatten() {
                        if !r.is_empty() {
                            out.push(r);
                        }
                    }
                }
            }
            out
        };
        let mut users = collect(
            "SELECT DISTINCT conv_id FROM messages WHERE uid=?1 AND thread_type=0 AND conv_id<>''",
        );
        users.extend(collect("SELECT DISTINCT from_id FROM messages WHERE uid=?1 AND from_id<>''"));
        let groups = collect(
            "SELECT DISTINCT conv_id FROM messages WHERE uid=?1 AND thread_type=1 AND conv_id<>''",
        );
        (users, groups)
    }

    /// Thay danh sách thành viên của một nhóm.
    pub async fn replace_group_members(&self, group_id: &str, members: &[String]) {
        if group_id.is_empty() {
            return;
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = match conn.transaction() {
            Ok(t) => t,
            Err(_) => return,
        };
        let _ = tx.execute("DELETE FROM group_members WHERE group_id=?1", params![group_id]);
        {
            let mut stmt = match tx.prepare_cached(
                "INSERT OR IGNORE INTO group_members (group_id, member_uid) VALUES (?1,?2)",
            ) {
                Ok(s) => s,
                Err(_) => return,
            };
            for m in members {
                if !m.is_empty() {
                    let _ = stmt.execute(params![group_id, m]);
                }
            }
        }
        let _ = tx.commit();
    }

    /// Nhóm CHUNG: các nhóm (của tôi) mà `target_uid` cũng là thành viên. Kèm tên/avatar.
    pub async fn mutual_groups(&self, target_uid: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT g.group_id, g.name, g.avatar_url
             FROM group_members gm JOIN groups g ON g.group_id = gm.group_id
             WHERE gm.member_uid = ?1
             ORDER BY g.name COLLATE NOCASE ASC",
        ) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("SQLite prepare (mutual_groups) lỗi: {e}");
                return Vec::new();
            }
        };
        let rows = stmt.query_map(params![target_uid], |r| {
            Ok(json!({
                "groupId": r.get::<_, String>(0)?,
                "name": r.get::<_, String>(1)?,
                "avatar": r.get::<_, String>(2)?,
            }))
        });
        collect_rows(rows)
    }

    /// Danh sách thành viên một nhóm, kèm tên/avatar đã resolve (từ profiles) nếu có.
    pub async fn group_member_list(&self, group_id: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT gm.member_uid, COALESCE(p.display_name,''), COALESCE(p.avatar_url,'')
             FROM group_members gm LEFT JOIN profiles p ON p.uid = gm.member_uid
             WHERE gm.group_id = ?1
             ORDER BY (p.display_name IS NULL), p.display_name COLLATE NOCASE ASC",
        ) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("SQLite prepare (group_member_list) lỗi: {e}");
                return Vec::new();
            }
        };
        let rows = stmt.query_map(params![group_id], |r| {
            Ok(json!({
                "userId": r.get::<_, String>(0)?,
                "displayName": r.get::<_, String>(1)?,
                "avatar": r.get::<_, String>(2)?,
            }))
        });
        collect_rows(rows)
    }

    /// Các member_uid của một nhóm còn thiếu profile (để resolve tên).
    pub async fn group_members_missing_profile(&self, group_id: &str) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT gm.member_uid FROM group_members gm
             LEFT JOIN profiles p ON p.uid = gm.member_uid
             WHERE gm.group_id = ?1 AND (p.uid IS NULL OR p.display_name = '')",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let rows = stmt.query_map(params![group_id], |r| r.get::<_, String>(0));
        match rows {
            Ok(it) => it.filter_map(|r| r.ok()).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Tên + avatar đã cache của một uid (dùng để enrich tin realtime). None nếu chưa biết.
    /// Id CHUẨN (id dài, `raw.userId`) của một uid — Zalo dùng 2 không gian id: tin trong nhóm/tin cũ
    /// mang uid ngắn, còn danh sách thành viên / hội thoại 1-1 dùng id dài. Client tô màu tên theo id
    /// chuẩn này để cùng một người luôn cùng màu ở khung chat và sidebar. Không biết → trả lại `uid`.
    pub async fn canonical_uid(&self, uid: &str) -> String {
        if uid.is_empty() {
            return String::new();
        }
        let conn = self.conn.lock().unwrap();
        let long: Option<String> = conn
            .query_row("SELECT CAST(json_extract(raw,'$.userId') AS TEXT) FROM profiles WHERE uid = ?1", params![uid], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()
            .ok()
            .flatten()
            .flatten();
        canonical_or(long, uid)
    }

    pub async fn resolve_profile(&self, uid: &str) -> Option<(String, String)> {
        if uid.is_empty() {
            return None;
        }
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT display_name, avatar_url FROM profiles WHERE uid = ?1",
            params![uid],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Đánh dấu một tin đã bị thu hồi: đặt type='recalled', content rỗng. Khớp theo cli_msg_id
    /// HOẶC msg_id trong hội thoại. Trả true nếu có cập nhật.
    pub async fn mark_recalled(&self, uid: &str, conv_id: &str, cli_msg_id: &str, msg_id: &str) -> bool {
        let _ = conv_id; // KHÔNG lọc theo conv: tin có thể đang dưới id dài (đã hợp nhất dual-id) khác
                         // với conv trong sự kiện undo → match theo cli_msg_id/msg_id (duy nhất theo uid).
        // GIỮ nguyên `content` — chỉ đổi type='recalled'. Zacord vẫn hiển thị nội dung gốc (làm mờ +
        // gắn nhãn "đã thu hồi") theo yêu cầu, thay vì ẩn nội dung như Zalo.
        let conn = self.conn.lock().unwrap();
        let n = conn
            .execute(
                "UPDATE messages SET type='recalled', updated_at=?4
                 WHERE uid=?1 AND ((?2<>'' AND cli_msg_id=?2) OR (?3<>'' AND msg_id=?3))",
                params![uid, cli_msg_id, msg_id, now_ms()],
            )
            .unwrap_or(0);
        n > 0
    }

    /// Ghi cảm xúc của `reactor` lên tin `msg_id` (giữ bản MỚI NHẤT theo ts). `icon` rỗng = gỡ cảm xúc.
    /// Trả về true nếu dữ liệu đổi.
    pub async fn upsert_reaction(
        &self,
        uid: &str,
        msg_id: &str,
        cli_msg_id: &str,
        reactor: &str,
        icon: &str,
        ts: i64,
    ) -> bool {
        let Some(key) = reaction_key(msg_id, cli_msg_id) else { return false };
        let msg_id = key.as_str();
        if reactor.is_empty() {
            return false;
        }
        let conn = self.conn.lock().unwrap();
        let older: Option<(i64, String)> = conn
            .query_row(
                "SELECT ts, icon FROM reactions WHERE uid=?1 AND msg_id=?2 AND reactor=?3",
                params![uid, msg_id, reactor],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        if older.as_ref().is_some_and(|(t, _)| *t > ts) {
            return false; // sự kiện cũ tới muộn (vd old_reactions sau realtime)
        }
        // Không đổi gì (old_reactions phát lại mỗi lần kết nối lại) → không báo đổi, tránh client nhận
        // hàng loạt sự kiện trùng (chip cảm xúc nảy liên tục).
        match &older {
            Some((_, old_icon)) if old_icon == icon => return false,
            None if icon.is_empty() => return false,
            _ => {}
        }
        let n = if icon.is_empty() {
            conn.execute("DELETE FROM reactions WHERE uid=?1 AND msg_id=?2 AND reactor=?3", params![uid, msg_id, reactor])
        } else {
            conn.execute(
                "INSERT INTO reactions (uid, msg_id, cli_msg_id, reactor, icon, ts) VALUES (?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(uid, msg_id, reactor) DO UPDATE SET icon=excluded.icon, ts=excluded.ts,
                   cli_msg_id=CASE WHEN excluded.cli_msg_id<>'' THEN excluded.cli_msg_id ELSE cli_msg_id END",
                params![uid, msg_id, cli_msg_id, reactor, icon, ts],
            )
        };
        n.unwrap_or(0) > 0
    }

    /// Cảm xúc đã gộp của một tin: `[{icon, count, mine, users:[uid…]}]` (sắp theo lần đầu xuất hiện).
    pub async fn message_reactions(&self, uid: &str, msg_id: &str, cli_msg_id: &str) -> Value {
        let conn = self.conn.lock().unwrap();
        reactions_for(&conn, uid, msg_id, cli_msg_id)
    }

    /// Tên + avatar nhóm đã cache. None nếu chưa biết.
    pub async fn resolve_group(&self, group_id: &str) -> Option<(String, String)> {
        if group_id.is_empty() {
            return None;
        }
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT name, avatar_url FROM groups WHERE group_id = ?1",
            params![group_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()
        .ok()
        .flatten()
    }

    /// Upsert thông tin một nhóm (group_id → tên nhóm + avatar nhóm).
    pub async fn upsert_group(
        &self,
        group_id: &str,
        name: &str,
        avatar_url: &str,
        raw: Option<&Value>,
    ) {
        if group_id.is_empty() {
            return;
        }
        let raw_s = raw.map(|v| v.to_string());
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO groups (group_id, name, avatar_url, raw, updated_at)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(group_id) DO UPDATE SET
                name       = CASE WHEN excluded.name <> '' THEN excluded.name ELSE groups.name END,
                avatar_url = CASE WHEN excluded.avatar_url <> '' THEN excluded.avatar_url ELSE groups.avatar_url END,
                raw        = COALESCE(excluded.raw, groups.raw),
                updated_at = excluded.updated_at",
            params![group_id, name, avatar_url, raw_s, now],
        );
    }

    /// Thay toàn bộ danh bạ bạn bè của một tài khoản (`owner_uid`). Mỗi phần tử là `(uid,
    /// display_name, avatar_url, phone, raw)`. Cũng mirror vào `profiles` để resolve tên.
    /// Thêm một người vào danh bạ ngay (vừa chấp nhận lời mời kết bạn) — không chờ đợt nạp danh bạ
    /// kế tiếp, để nhãn "Người lạ" mất ngay. Tên/avatar rỗng thì giữ giá trị cũ.
    pub async fn add_contact(&self, owner_uid: &str, uid: &str, name: &str, avatar: &str) {
        if owner_uid.is_empty() || uid.is_empty() {
            return;
        }
        let now = now_ms();
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO contacts (owner_uid, uid, display_name, avatar_url, phone, raw, created_at, updated_at)
             VALUES (?1,?2,?3,?4,'','{}',?5,?5)
             ON CONFLICT(owner_uid, uid) DO UPDATE SET
                display_name = CASE WHEN excluded.display_name <> '' THEN excluded.display_name ELSE contacts.display_name END,
                avatar_url   = CASE WHEN excluded.avatar_url   <> '' THEN excluded.avatar_url   ELSE contacts.avatar_url   END,
                updated_at = excluded.updated_at",
            params![owner_uid, uid, name, avatar, now],
        );
        let _ = conn.execute(
            "INSERT INTO profiles (uid, display_name, avatar_url, phone, raw, updated_at) VALUES (?1,?2,?3,'','{}',?4)
             ON CONFLICT(uid) DO NOTHING",
            params![uid, name, avatar, now],
        );
        Self::set_profile_is_fr(&conn, uid, 1);
    }

    /// Bỏ một người khỏi danh bạ ngay (vừa huỷ kết bạn) — cả id dài lẫn id ngắn tương ứng. Đồng thời hạ
    /// cờ `isFr` trong hồ sơ đã lưu (nhãn "Người lạ" cũng xét cờ này — để nguyên thì vẫn bị coi là bạn).
    /// Mọi id của cùng một người: chính `uid` + id NGẮN (backup) có `profiles.raw.userId == uid`
    /// + `userId` DÀI nếu `uid` là id ngắn. Dùng để UI cập nhật đúng hội thoại dù nó đang dùng id nào.
    pub async fn user_id_aliases(&self, uid: &str) -> Vec<String> {
        let conn = self.conn.lock().unwrap();
        let mut ids = vec![uid.to_string()];
        let found: Vec<String> = conn
            .prepare(
                "SELECT uid FROM profiles WHERE json_extract(raw, '$.userId') = ?1
                 UNION SELECT json_extract(raw, '$.userId') FROM profiles WHERE uid = ?1",
            )
            .and_then(|mut st| {
                st.query_map(params![uid], |r| r.get::<_, Option<String>>(0))
                    .map(|rows| rows.flatten().flatten().collect())
            })
            .unwrap_or_default();
        for id in found {
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    pub async fn remove_contact(&self, owner_uid: &str, uid: &str) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "DELETE FROM contacts WHERE owner_uid = ?1 AND (uid = ?2 OR uid IN
                (SELECT uid FROM profiles WHERE CAST(json_extract(raw,'$.userId') AS TEXT) = ?2))",
            params![owner_uid, uid],
        );
        Self::set_profile_is_fr(&conn, uid, 0);
    }

    /// Đặt `raw.isFr` cho mọi hồ sơ của cùng một người (id dài `uid` + các id ngắn trỏ về nó).
    fn set_profile_is_fr(conn: &Connection, uid: &str, value: i64) {
        let _ = conn.execute(
            "UPDATE profiles SET raw = json_set(CASE WHEN json_valid(raw) THEN raw ELSE '{}' END, '$.isFr', ?2)
             WHERE uid = ?1 OR CAST(json_extract(raw,'$.userId') AS TEXT) = ?1",
            params![uid, value],
        );
    }

    pub async fn replace_contacts(&self, owner_uid: &str, friends: &[(String, String, String, String, Value)]) {
        if owner_uid.is_empty() {
            return;
        }
        let now = now_ms();
        let mut conn = self.conn.lock().unwrap();
        let tx = match conn.transaction() {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("SQLite tx begin (contacts) lỗi: {e}");
                return;
            }
        };
        {
            let _ = tx.execute("DELETE FROM contacts WHERE owner_uid = ?1", params![owner_uid]);
            let mut stmt = match tx.prepare_cached(
                "INSERT INTO contacts (owner_uid, uid, display_name, avatar_url, phone, raw, created_at, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?7)
                 ON CONFLICT(owner_uid, uid) DO UPDATE SET
                    display_name=excluded.display_name, avatar_url=excluded.avatar_url,
                    phone=excluded.phone, raw=excluded.raw, updated_at=excluded.updated_at",
            ) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("SQLite prepare (contacts) lỗi: {e}");
                    return;
                }
            };
            let mut prof = match tx.prepare_cached(
                "INSERT INTO profiles (uid, display_name, avatar_url, phone, raw, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6)
                 ON CONFLICT(uid) DO UPDATE SET
                    display_name = CASE WHEN excluded.display_name <> '' THEN excluded.display_name ELSE profiles.display_name END,
                    avatar_url   = CASE WHEN excluded.avatar_url   <> '' THEN excluded.avatar_url   ELSE profiles.avatar_url   END,
                    phone        = CASE WHEN excluded.phone        <> '' THEN excluded.phone        ELSE profiles.phone        END,
                    raw          = COALESCE(excluded.raw, profiles.raw),
                    updated_at   = excluded.updated_at",
            ) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("SQLite prepare (contacts/profiles) lỗi: {e}");
                    return;
                }
            };
            for (uid, name, avatar, phone, raw) in friends {
                let raw_s = raw.to_string();
                let _ = stmt.execute(params![owner_uid, uid, name, avatar, phone, raw_s, now]);
                let _ = prof.execute(params![uid, name, avatar, phone, raw_s, now]);
            }
        }
        if let Err(e) = tx.commit() {
            tracing::error!("SQLite tx commit (contacts) lỗi: {e}");
        }
    }

    /// Danh bạ bạn bè đã lưu của một tài khoản, sắp theo tên.
    pub async fn list_contacts(&self, owner_uid: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT uid, display_name, avatar_url, phone
             FROM contacts WHERE owner_uid = ?1
             ORDER BY display_name COLLATE NOCASE ASC",
        ) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("SQLite prepare (list_contacts) lỗi: {e}");
                return Vec::new();
            }
        };
        let rows = stmt.query_map(params![owner_uid], |row| {
            Ok(json!({
                "userId": row.get::<_, String>(0)?,
                "displayName": row.get::<_, String>(1)?,
                "avatar": row.get::<_, String>(2)?,
                "phone": row.get::<_, String>(3)?,
            }))
        });
        collect_rows(rows)
    }

    /// Messages for one thread, newest first. `before_ts > 0` pages backwards (strictly older
    /// than the cursor); `limit` caps the batch. Returned oldest-key fields mirror the Zalo
    /// envelope so the client can render without a second lookup.
    /// Tìm tin nhắn theo nội dung (không phân biệt hoa/thường + dấu tiếng Việt), mới nhất trước.
    /// `conv_id` = Some → chỉ trong hội thoại đó. Văn bản tìm: tin chữ → nội dung; file/link → tiêu đề,
    /// mô tả, URL; ảnh → chú thích. Bỏ tin đã thu hồi. Trả {msgId, cliMsgId, convId, threadType, fromId,
    /// name (người gửi), text, ts, type}.
    pub async fn search_messages(&self, uid: &str, conv_id: Option<&str>, query: &str, limit: usize) -> Vec<Value> {
        let q = fold_vn(query.trim());
        if q.is_empty() {
            return Vec::new();
        }
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT m.msg_id, m.cli_msg_id, m.conv_id, m.thread_type, m.from_id, m.type, m.content, m.ts,
                    COALESCE(p.display_name, ''), COALESCE(p.avatar_url, ''),
                    CAST(json_extract(p.raw,'$.userId') AS TEXT)
             FROM messages m LEFT JOIN profiles p ON p.uid = m.from_id
             WHERE m.uid = ?1 AND m.type <> 'recalled' {}
             ORDER BY m.ts DESC",
            if conv_id.is_some() { "AND m.conv_id = ?2" } else { "" }
        );
        let Ok(mut stmt) = conn.prepare(&sql) else { return Vec::new() };
        let map_row = |r: &rusqlite::Row| -> rusqlite::Result<(String, String, String, i64, String, String, String, i64, String, String, Option<String>)> {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get(2)?,
                r.get(3)?,
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
            ))
        };
        let rows = match conv_id {
            Some(c) => stmt.query_map(params![uid, c], map_row),
            None => stmt.query_map(params![uid], map_row),
        };
        let Ok(rows) = rows else { return Vec::new() };
        let mut out = Vec::new();
        for row in rows.flatten() {
            let (msg_id, cli, conv, thread_type, from, ty, content, ts, name, avatar, long_id) = row;
            let text = searchable_text(&content);
            if text.is_empty() || !fold_vn(&text).contains(&q) {
                continue;
            }
            out.push(json!({
                "msgId": msg_id, "cliMsgId": cli, "convId": conv, "threadType": thread_type,
                "colorId": canonical_or(long_id, &from), "fromId": from, "name": name, "avatar": avatar,
                "text": text, "ts": ts, "type": ty,
            }));
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// Các id của chính mình (id dài của phiên + id ngắn trong `profiles`) và tên hiển thị.
    /// (các id của mình, các tên hiển thị) — cho `GET /me`.
    pub async fn own_ids(&self, uid: &str) -> (Vec<String>, Vec<String>) {
        let conn = self.conn.lock().unwrap();
        Self::own_identity(&conn, uid)
    }

    fn own_identity(conn: &Connection, uid: &str) -> (Vec<String>, Vec<String>) {
        let mut ids = vec![uid.to_string()];
        if let Ok(mut st) = conn.prepare("SELECT uid FROM profiles WHERE CAST(json_extract(raw,'$.userId') AS TEXT) = ?1") {
            if let Ok(rows) = st.query_map(params![uid], |r| r.get::<_, String>(0)) {
                ids.extend(rows.flatten().filter(|s| !s.is_empty()));
            }
        }
        ids.sort();
        ids.dedup();
        let mut names = Vec::new();
        for id in &ids {
            if let Ok(Some(n)) = conn
                .query_row("SELECT display_name FROM profiles WHERE uid = ?1", params![id], |r| r.get::<_, String>(0))
                .optional()
            {
                if !n.trim().is_empty() && !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        (ids, names)
    }

    /// Tin trong NHÓM nhắc tới mình (mới nhất trước): `mentions` có uid của mình / "-1" (@All), hoặc chữ
    /// chứa "@<tên mình>" / "@All" (tin cũ đồng bộ không giữ mentions). Không tính tin của chính mình.
    pub async fn mentions(&self, uid: &str, limit: usize, before_ts: i64) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let (ids, names) = Self::own_identity(&conn, uid);
        let before = if before_ts > 0 { before_ts } else { i64::MAX };
        let Ok(mut stmt) = conn.prepare(
            "SELECT m.msg_id, m.cli_msg_id, m.conv_id, m.from_id, m.content, m.attach_data, m.ts,
                    COALESCE(p.display_name, ''), COALESCE(p.avatar_url, ''),
                    CAST(json_extract(p.raw,'$.userId') AS TEXT)
             FROM messages m LEFT JOIN profiles p ON p.uid = m.from_id
             WHERE m.uid = ?1 AND m.thread_type = 1 AND m.type <> 'recalled' AND m.ts < ?2
               AND (m.content LIKE '%@%' OR m.attach_data LIKE '%mentions%')
             ORDER BY m.ts DESC",
        ) else {
            return Vec::new();
        };
        let rows = stmt.query_map(params![uid, before], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<String>>(9)?,
            ))
        });
        let Ok(rows) = rows else { return Vec::new() };
        let mut out = Vec::new();
        for (msg_id, cli, conv, from, content, attach, ts, name, avatar, long_id) in rows.flatten() {
            if ids.contains(&from) {
                continue;
            }
            let text = searchable_text(&content);
            let by_uid = attach
                .as_deref()
                .and_then(|a| serde_json::from_str::<Value>(a).ok())
                .and_then(|a| a.get("mentions").cloned())
                .and_then(|m| m.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .any(|m| {
                    let id = m.get("uid").map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    });
                    id.is_some_and(|id| id == "-1" || ids.contains(&id))
                });
            let all = text.contains("@All") || text.contains("@all");
            let by_name = names.iter().any(|n| text.contains(&format!("@{n}")));
            if !(by_uid || all || by_name) {
                continue;
            }
            out.push(json!({
                "msgId": msg_id, "cliMsgId": cli, "convId": conv, "threadType": 1, "fromId": from,
                "colorId": canonical_or(long_id, &from), "name": name, "avatar": avatar,
                "text": text, "ts": ts, "all": all && !by_uid && !by_name,
            }));
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    // ---- "Đã xem" --------------------------------------------------------------------------------

    /// Hội thoại + thời điểm của tin mang một trong các id này (tìm trong `conv_hint` trước — có chỉ mục).
    fn seen_target(conn: &Connection, uid: &str, conv_hint: &str, ids: &[String]) -> Option<(String, i64)> {
        for by_conv in [true, false] {
            if by_conv && conv_hint.is_empty() {
                continue;
            }
            for id in ids.iter().filter(|id| !id.is_empty() && *id != "0") {
                let found = conn
                    .query_row(
                        "SELECT conv_id, ts FROM messages WHERE uid = ?1 AND msg_id = ?2 AND (?3 = '' OR conv_id = ?3) LIMIT 1",
                        params![uid, id, if by_conv { conv_hint } else { "" }],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .ok()
                    .flatten();
                if found.is_some() {
                    return found;
                }
            }
        }
        None
    }

    /// Ghi nhận `readers` đã xem tới tin `ids` (rỗng = chat riêng: người xem là chính hội thoại đó). Trả hội thoại vừa
    /// đổi; `Err(())` = chưa có tin này trong kho.
    pub fn seen_add(&self, uid: &str, conv_hint: &str, ids: &[String], readers: &[String], at: i64) -> Result<Option<String>, ()> {
        let conn = self.conn.lock().unwrap();
        let (conv, ts) = Self::seen_target(&conn, uid, conv_hint, ids).ok_or(())?;
        let one = [conv.clone()];
        let mut changed = false;
        for reader in if readers.is_empty() { &one[..] } else { readers } {
            changed |= conn
                .execute(
                    "INSERT INTO seen (uid, conv_id, reader, msg_ts, at) VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(uid, conv_id, reader) DO UPDATE SET msg_ts = excluded.msg_ts, at = excluded.at
                        WHERE excluded.msg_ts > msg_ts",
                    params![uid, conv, reader, ts, at],
                )
                .unwrap_or(0)
                > 0;
        }
        Ok(changed.then_some(conv))
    }

    /// Những người đã xem tin gửi lúc `ts`: [(id, lúc xem ms — 0 = không rõ)]. Ai nhắn sau tin đó cũng tính là đã xem
    /// (Zalo không gửi lại sự kiện đã xem của những lúc Zacord chưa chạy).
    pub fn seen_readers(&self, uid: &str, conv: &str, ts: i64) -> Vec<(String, i64)> {
        let conn = self.conn.lock().unwrap();
        let mut out: Vec<(String, i64)> = Vec::new();
        if let Ok(mut st) = conn.prepare_cached(
            "SELECT reader, CASE WHEN msg_ts = ?3 THEN at ELSE 0 END FROM seen WHERE uid = ?1 AND conv_id = ?2 AND msg_ts >= ?3
             UNION ALL
             SELECT DISTINCT from_id, 0 FROM messages
              WHERE uid = ?1 AND conv_id = ?2 AND ts > ?3 AND from_id NOT IN ('', '0', ?1) AND type <> 'group.event'",
        ) {
            if let Ok(rows) = st.query_map(params![uid, conv, ts], |r| Ok((r.get(0)?, r.get(1)?))) {
                out.extend(rows.flatten());
            }
        }
        out
    }

    /// Mốc (ms) của tin mới nhất đã có người khác xem trong hội thoại; `mine` = các id của tôi.
    pub fn seen_upto(&self, uid: &str, conv: &str, mine: &[String]) -> i64 {
        let conn = self.conn.lock().unwrap();
        let mine_list = format!(",{},", mine.join(","));
        conn.query_row(
            "SELECT MAX(
                COALESCE((SELECT MAX(msg_ts) FROM seen WHERE uid = ?1 AND conv_id = ?2 AND instr(?3, ',' || reader || ',') = 0), 0),
                COALESCE((SELECT MAX(ts) - 1 FROM messages WHERE uid = ?1 AND conv_id = ?2 AND from_id NOT IN ('', '0')
                             AND type <> 'group.event' AND instr(?3, ',' || from_id || ',') = 0), 0))",
            params![uid, conv, mine_list],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    // ---- Ví QR (tài khoản ngân hàng đã lưu) ---------------------------------------------------

    // Ví chung của máy, không theo tài khoản chat nào. Mỗi mục là một JSON mã hoá trọn (services::vault); ngoài bản mã
    // chỉ có mã băm HMAC để nhận ra mục trùng và thời điểm lưu.

    /// Lưu (hoặc bổ sung nếu trùng nguồn + ngân hàng + STK + số tiền + nội dung). Trả id.
    pub fn wallet_save(&self, v: &Value) -> Option<i64> {
        let mut item = wallet_item(v)?;
        let key = vault::clip_hash(&wallet_key(&item));
        let conn = self.conn.lock().unwrap();
        let old = conn
            .query_row("SELECT content, created_at FROM wallet WHERE key_hash = ?1", params![key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()
            .ok()?;
        let mut created = v.get("createdAt").and_then(Value::as_i64).filter(|t| *t > 0).unwrap_or_else(now_ms);
        if let Some((content, at)) = old {
            created = at;
            // Lần lưu mới để trống ô nào thì giữ giá trị cũ của ô đó.
            let old: Value = vault::decrypt(Purpose::Wallet, &key, &content).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            for (k, value) in item.as_object_mut()? {
                if value.as_str() == Some("") {
                    if let Some(kept) = old.get(k) {
                        *value = kept.clone();
                    }
                }
            }
        }
        conn.execute(
            "INSERT INTO wallet (key_hash, content, created_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key_hash) DO UPDATE SET content = excluded.content",
            params![key, vault::encrypt(Purpose::Wallet, &key, &item.to_string()), created],
        )
        .ok()?;
        conn.query_row("SELECT id FROM wallet WHERE key_hash = ?1", params![key], |r| r.get(0)).ok()
    }

    /// Mọi mục trong ví, mới nhất trước. Mục không giải mã được bị bỏ qua (vẫn giữ trong DB).
    pub fn wallet_list(&self) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare("SELECT id, key_hash, content, created_at FROM wallet ORDER BY created_at DESC, id DESC") else {
            return Vec::new();
        };
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)));
        let Ok(rows) = rows else { return Vec::new() };
        rows.flatten()
            .filter_map(|(id, key, content, created)| {
                let text = vault::decrypt(Purpose::Wallet, &key, &content)
                    .map_err(|e| tracing::warn!("Bỏ qua mục Ví QR không giải mã được: {e}"))
                    .ok()?;
                let mut item: Value = serde_json::from_str(&text).ok()?;
                item["id"] = json!(id);
                item["createdAt"] = json!(created);
                Some(item)
            })
            .collect()
    }

    /// Xoá một mục cùng các bản y hệt lưu từ hội thoại khác (ví chỉ hiện một dòng cho chúng).
    pub fn wallet_delete(&self, id: i64) -> bool {
        let all = self.wallet_list();
        let Some(target) = all.iter().find(|v| v["id"] == id) else { return false };
        let same = |v: &&Value| ["bin", "account", "amount", "purpose"].iter().all(|k| v[*k] == target[*k]);
        let conn = self.conn.lock().unwrap();
        all.iter().filter(same).filter_map(|v| v["id"].as_i64()).fold(false, |done, id| {
            conn.execute("DELETE FROM wallet WHERE id = ?1", params![id]).unwrap_or(0) > 0 || done
        })
    }

    /// Chuyển các dòng chưa mã hoá của `bank_accounts` (ví theo từng tài khoản Zalo ở bản trước / bản sao lưu vừa gộp)
    /// vào ví chung. Dòng nào đọc lại được từ ví rồi mới xoá. Trả số mục mới.
    pub fn wallet_import_legacy(&self) -> usize {
        let rows: Vec<(i64, Value)> = {
            let conn = self.conn.lock().unwrap();
            let Ok(mut stmt) = conn.prepare(
                "SELECT id, conv_id, thread_type, bank_bin, bank_name, account, holder, amount, purpose, vietqr, qr_image,
                        logo, label, source_msg_id, source_cli_msg_id, created_at, kind
                 FROM bank_accounts ORDER BY created_at DESC",
            ) else {
                return 0;
            };
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    json!({
                        "convId": r.get::<_, String>(1)?, "threadType": r.get::<_, i64>(2)?, "bin": r.get::<_, String>(3)?,
                        "bankName": r.get::<_, String>(4)?, "account": r.get::<_, String>(5)?, "holder": r.get::<_, String>(6)?,
                        "amount": r.get::<_, String>(7)?, "purpose": r.get::<_, String>(8)?, "vietqr": r.get::<_, String>(9)?,
                        "qrImage": r.get::<_, String>(10)?, "logo": r.get::<_, String>(11)?, "label": r.get::<_, String>(12)?,
                        "msgId": r.get::<_, String>(13)?, "cliMsgId": r.get::<_, String>(14)?,
                        "createdAt": r.get::<_, i64>(15)?, "kind": r.get::<_, String>(16)?,
                    }),
                ))
            });
            rows.map(|r| r.flatten().collect()).unwrap_or_default()
        };
        if rows.is_empty() {
            return 0;
        }
        let known: std::collections::HashSet<String> = self.wallet_list().iter().map(wallet_key).collect();
        let mut moved = Vec::new();
        let mut added = std::collections::HashSet::new();
        for (old_id, v) in &rows {
            let Some(key) = wallet_item(v).map(|item| wallet_key(&item)) else { continue };
            // Đã có trong ví → bản trong ví được giữ nguyên.
            if !known.contains(&key) && !added.contains(&key) {
                if self.wallet_save(v).is_none() {
                    continue;
                }
                added.insert(key.clone());
            }
            moved.push((*old_id, key));
        }
        let stored: std::collections::HashSet<String> = self.wallet_list().iter().map(wallet_key).collect();
        let conn = self.conn.lock().unwrap();
        // Ghi đè chỗ trống để số tài khoản dạng đọc được không còn sót trong tệp DB / WAL.
        let _ = conn.execute_batch("PRAGMA secure_delete = ON;");
        for (old_id, _) in moved.iter().filter(|(_, key)| stored.contains(key)) {
            let _ = conn.execute("DELETE FROM bank_accounts WHERE id = ?1", params![old_id]);
        }
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        let _ = conn.execute_batch("PRAGMA secure_delete = OFF;");
        tracing::info!("Ví QR: chuyển {} mục vào ví chung đã mã hoá", added.len());
        added.len()
    }

    // ---- tin nhắn hẹn giờ ---------------------------------------------------------------------

    pub async fn add_scheduled(
        &self,
        uid: &str,
        session_id: &str,
        conv_id: &str,
        thread_type: i64,
        body: &Value,
        preview: &str,
        send_at: i64,
    ) -> Option<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO scheduled_messages (uid, session_id, conv_id, thread_type, body, preview, send_at, status, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'pending',?8)",
            params![uid, session_id, conv_id, thread_type, body.to_string(), preview, send_at, chrono::Utc::now().timestamp_millis()],
        )
        .ok()?;
        Some(conn.last_insert_rowid())
    }

    /// Tin hẹn giờ chưa gửi + gửi lỗi (để thử lại/xoá), sớm nhất trước.
    pub async fn list_scheduled(&self, uid: &str) -> Vec<Value> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT id, conv_id, thread_type, preview, send_at, status, error, created_at, body FROM scheduled_messages
             WHERE uid = ?1 AND status IN ('pending','sending','failed') ORDER BY send_at ASC",
        ) else {
            return Vec::new();
        };
        let rows = stmt.query_map(params![uid], |r| {
            let body: String = r.get(8)?;
            let attachments = serde_json::from_str::<Value>(&body)
                .ok()
                .and_then(|b| b.get("attachments").and_then(Value::as_array).map(|a| a.len()))
                .unwrap_or(0);
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "convId": r.get::<_, String>(1)?, "threadType": r.get::<_, i64>(2)?,
                "preview": r.get::<_, String>(3)?, "sendAt": r.get::<_, i64>(4)?, "status": r.get::<_, String>(5)?,
                "error": r.get::<_, String>(6)?, "createdAt": r.get::<_, i64>(7)?, "attachments": attachments,
            }))
        });
        rows.map(|r| r.flatten().collect()).unwrap_or_default()
    }

    pub async fn delete_scheduled(&self, uid: &str, id: i64) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM scheduled_messages WHERE uid = ?1 AND id = ?2 AND status <> 'sending'", params![uid, id])
            .unwrap_or(0)
            > 0
    }

    /// Đổi giờ gửi (cũng dùng cho "Gửi ngay" = now, và thử lại tin lỗi).
    pub async fn reschedule(&self, uid: &str, id: i64, send_at: i64) -> bool {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE scheduled_messages SET send_at = ?3, status = 'pending', error = '' WHERE uid = ?1 AND id = ?2 AND status <> 'sending'",
            params![uid, id, send_at],
        )
        .unwrap_or(0)
            > 0
    }

    /// Lấy các tin đến hạn và đánh dấu 'sending' (một lần duy nhất) → (id, session_id, body).
    /// Tin hẹn giờ tới hạn: (id, uid tài khoản, session lúc hẹn, body). Đánh dấu 'sending'.
    pub async fn take_due_scheduled(&self, now_ms: i64) -> Vec<(i64, String, String, String)> {
        let conn = self.conn.lock().unwrap();
        let due: Vec<(i64, String, String, String)> = conn
            .prepare("SELECT id, uid, session_id, body FROM scheduled_messages WHERE status = 'pending' AND send_at <= ?1")
            .and_then(|mut st| {
                st.query_map(params![now_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        for (id, ..) in &due {
            let _ = conn.execute("UPDATE scheduled_messages SET status = 'sending' WHERE id = ?1", params![id]);
        }
        due
    }

    /// Tài khoản đang đăng xuất → trả tin hẹn giờ về 'pending', gửi khi đăng nhập lại.
    pub async fn requeue_scheduled(&self, id: i64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("UPDATE scheduled_messages SET status = 'pending' WHERE id = ?1", params![id]);
    }

    pub async fn finish_scheduled(&self, id: i64, error: Option<&str>) {
        let conn = self.conn.lock().unwrap();
        let _ = match error {
            None => conn.execute("UPDATE scheduled_messages SET status = 'sent', error = '' WHERE id = ?1", params![id]),
            Some(e) => conn.execute("UPDATE scheduled_messages SET status = 'failed', error = ?2 WHERE id = ?1", params![id, e]),
        };
    }

    /// Server khởi động lại giữa lúc đang gửi → trả các tin 'sending' về 'pending'.
    pub async fn reset_sending_scheduled(&self) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("UPDATE scheduled_messages SET status = 'pending' WHERE status = 'sending'", []);
    }

    #[cfg(test)]
    pub async fn list_messages(
        &self,
        uid: &str,
        conv_id: &str,
        limit: i64,
        before_ts: i64,
    ) -> Vec<Value> {
        self.list_messages_of_types(uid, conv_id, &[], limit, before_ts).await
    }

    /// Bộ lọc loại tin cho SQL: ",chat.photo,chat.video.msg," ("" = mọi loại).
    fn types_filter(types: &[String]) -> String {
        if types.is_empty() { String::new() } else { format!(",{},", types.join(",")) }
    }

    /// Tổng số tin thuộc các loại `types` trong hội thoại (vd đếm ảnh/video cho sidebar).
    pub async fn count_messages_of_types(&self, uid: &str, conv_id: &str, types: &[String]) -> i64 {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM messages
             WHERE uid = ?1 AND conv_id = ?2 AND (?3 = '' OR instr(?3, ',' || type || ',') > 0)",
            params![uid, conv_id, Self::types_filter(types)],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    /// Một tin theo id (cùng dạng với `list_messages`) — None nếu máy này chưa lưu tin đó.
    pub async fn find_message(&self, uid: &str, conv_id: &str, msg_id: &str, cli_msg_id: &str) -> Option<Value> {
        // "0" = tin đồng bộ từ điện thoại thiếu id máy chủ → không dùng để tra.
        let clean = |s: &str| if s == "0" { String::new() } else { s.to_string() };
        let (msg_id, cli_msg_id) = (clean(msg_id), clean(cli_msg_id));
        let ts: i64 = {
            let conn = self.conn.lock().unwrap();
            conn.query_row(
                "SELECT ts FROM messages WHERE uid = ?1 AND conv_id = ?2
                   AND ((?3 <> '' AND msg_id = ?3) OR (?4 <> '' AND cli_msg_id = ?4)) LIMIT 1",
                params![uid, conv_id, msg_id, cli_msg_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()?
        };
        let same = |m: &Value, k: &str, id: &str| !id.is_empty() && m.get(k).and_then(Value::as_str) == Some(id);
        self.list_messages_of_types(uid, conv_id, &[], 50, ts + 1)
            .await
            .into_iter()
            .find(|m| same(m, "msgId", &msg_id) || same(m, "cliMsgId", &cli_msg_id))
    }

    /// Mốc tin mới nhất của một hội thoại (0 = chưa có tin nào).
    pub async fn newest_ts_of(&self, uid: &str, conv_id: &str) -> i64 {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COALESCE(MAX(ts), 0) FROM messages WHERE uid = ?1 AND conv_id = ?2", params![uid, conv_id], |r| r.get(0)).unwrap_or(0)
    }

    /// Trang tin ngay SAU mốc `after_ts` (mới → cũ, khoảng `limit` tin) + còn tin mới hơn nữa không.
    pub async fn list_messages_after(&self, uid: &str, conv_id: &str, after_ts: i64, limit: i64) -> (Vec<Value>, bool) {
        // Mốc cuối trang: lấy trọn các tin cùng mốc đó để trang sau (ts > mốc) không sót tin.
        let (upper, count, more): (i64, i64, bool) = {
            let conn = self.conn.lock().unwrap();
            conn.query_row(
                "WITH page AS (SELECT ts FROM messages WHERE uid = ?1 AND conv_id = ?2 AND ts > ?3 ORDER BY ts ASC LIMIT ?4),
                      top AS (SELECT COALESCE(MAX(ts), 0) AS ts FROM page)
                 SELECT top.ts,
                        (SELECT COUNT(*) FROM messages WHERE uid = ?1 AND conv_id = ?2 AND ts > ?3 AND ts <= top.ts),
                        EXISTS(SELECT 1 FROM messages WHERE uid = ?1 AND conv_id = ?2 AND ts > top.ts)
                 FROM top",
                params![uid, conv_id, after_ts, limit],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap_or((0, 0, false))
        };
        if upper <= 0 {
            return (Vec::new(), false);
        }
        (self.list_messages_of_types(uid, conv_id, &[], count, upper + 1).await, more)
    }

    /// Như `list_messages` nhưng chỉ lấy các loại tin `types` (rỗng = mọi loại).
    pub async fn list_messages_of_types(
        &self,
        uid: &str,
        conv_id: &str,
        types: &[String],
        limit: i64,
        before_ts: i64,
    ) -> Vec<Value> {
        let types = Self::types_filter(types);
        let conn = self.conn.lock().unwrap();
        let mut stmt = match conn.prepare_cached(
            "SELECT conv_id, thread_type, msg_id, cli_msg_id, from_id, msg_type, type,
                    content, attach_data, local_path, ttl, ts, sent_at
             FROM messages
             WHERE uid = ?1 AND conv_id = ?2 AND (?3 = 0 OR ts < ?3)
               AND (?5 = '' OR instr(?5, ',' || type || ',') > 0)
             ORDER BY ts DESC
             LIMIT ?4",
        ) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("SQLite prepare (list_messages) lỗi: {e}");
                return Vec::new();
            }
        };
        let rows = stmt.query_map(params![uid, conv_id, before_ts, limit, types], |row| {
            message_row_to_value(row, uid)
        });
        let mut msgs = collect_rows(rows);

        // Enrich: gắn tên + avatar người gửi (từ `profiles`) cho mỗi tin → UI hiện tên thật;
        // kèm cảm xúc đã gộp (`reactions`) nếu có.
        for m in &mut msgs {
            let Value::Object(map) = m else { continue };
            let msg_id = map.get("msgId").and_then(Value::as_str).unwrap_or("").to_string();
            let cli_msg_id = map.get("cliMsgId").and_then(Value::as_str).unwrap_or("").to_string();
            // Bản lưu trong thư viện ảnh/video/file trên máy (link Zalo hết hạn vẫn xem được).
            let conv = map.get("convId").and_then(Value::as_str).unwrap_or("").to_string();
            if let Some((rel, kind)) = Self::media_rel_for(&conn, uid, &conv, &msg_id, &cli_msg_id) {
                let path = crate::services::media_library::abs_path(&rel);
                if path.exists() {
                    map.insert("localFile".into(), json!({ "path": path.to_string_lossy(), "kind": kind }));
                }
            }
            {
                let reactions = reactions_for(&conn, uid, &msg_id, &cli_msg_id);
                if reactions.as_array().is_some_and(|a| !a.is_empty()) {
                    map.insert("reactions".into(), reactions);
                }
            }
            let from = map.get("fromId").and_then(Value::as_str).unwrap_or("").to_string();
            if from.is_empty() {
                continue;
            }
            if let Some((name, avatar, long_id)) = conn
                .query_row(
                    "SELECT display_name, avatar_url, CAST(json_extract(raw,'$.userId') AS TEXT) FROM profiles WHERE uid = ?1",
                    params![from],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
                )
                .optional()
                .ok()
                .flatten()
            {
                map.insert("name".into(), Value::from(name));
                map.insert("avatar".into(), Value::from(avatar));
                map.insert("colorId".into(), Value::from(canonical_or(long_id, &from)));
            }
        }
        msgs
    }

    /// `upsertZaloMessages(api, sessionId, messages)` — map realtime/backfill websocket
    /// envelopes (`UserMessage`/`GroupMessage` JSON) to rows, then bulk upsert.
    pub async fn upsert_zalo_messages(
        &self,
        uid: &str,
        session_id: &str,
        messages: &[Value],
        _backfill: bool,
    ) -> u64 {
        // Lệnh THU HỒI (type chat.undo, content OBJECT {cliMsgId:<tin gốc>,…}) KHÔNG lưu thành tin —
        // nó chỉ ra lệnh đánh dấu tin gốc đã thu hồi. Nếu lưu, mỗi lần backfill reconnect sẽ nhân đôi
        // và tin gốc vẫn còn nội dung. (content CHUỖI "Tin nhắn đã được thu hồi" = placeholder → vẫn lưu.)
        let mut rows: Vec<MessageRow> = Vec::new();
        let mut recall_clis: Vec<String> = Vec::new();
        for m in messages {
            let Some(row) = message_envelope_to_row(m, uid, session_id) else { continue };
            if row.type_ == "chat.undo" {
                if let Some(cli) = undo_ref_cli(&row.content) {
                    recall_clis.push(cli);
                    continue;
                }
            }
            rows.push(row);
        }
        let n = self.upsert_messages(&rows).await;
        if !recall_clis.is_empty() {
            let now = now_ms();
            let conn = self.conn.lock().unwrap();
            for cli in &recall_clis {
                let _ = conn.execute(
                    "UPDATE messages SET type='recalled', updated_at=?3 WHERE uid=?1 AND cli_msg_id=?2",
                    params![uid, cli, now],
                );
            }
        }
        n
    }
}

/// Gộp cảm xúc của tin `msg_id`: `[{icon, count, mine, users}]`, `mine` = có cảm xúc của chính `uid`.
/// Khoá lưu cảm xúc của một tin: msgId thật; tin thiếu msgId ("0"/rỗng — tin cũ đồng bộ từ điện thoại)
/// → "cli:<cliMsgId>" để không gộp chung mọi tin "0". None = không xác định được tin.
pub fn reaction_key(msg_id: &str, cli_msg_id: &str) -> Option<String> {
    if !msg_id.is_empty() && msg_id != "0" {
        Some(msg_id.to_string())
    } else if !cli_msg_id.is_empty() && cli_msg_id != "0" {
        Some(format!("cli:{cli_msg_id}"))
    } else {
        None
    }
}

fn reactions_for(conn: &Connection, uid: &str, msg_id: &str, cli_msg_id: &str) -> Value {
    let Some(msg_id) = reaction_key(msg_id, cli_msg_id) else { return Value::Array(Vec::new()) };
    let msg_id = msg_id.as_str();
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    if let Ok(mut stmt) =
        conn.prepare_cached("SELECT icon, reactor FROM reactions WHERE uid=?1 AND msg_id=?2 ORDER BY ts ASC")
    {
        if let Ok(rows) = stmt.query_map(params![uid, msg_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (icon, reactor) in rows.flatten() {
                match out.iter_mut().find(|(i, _)| *i == icon) {
                    Some((_, users)) => users.push(reactor),
                    None => out.push((icon, vec![reactor])),
                }
            }
        }
    }
    // Tên người bày tỏ (cho tooltip): chính mình → "Bạn" (đứng đầu); chưa biết tên → "".
    let name_of = |reactor: &str| -> String {
        if reactor == uid {
            return "Bạn".to_string();
        }
        conn.query_row("SELECT display_name FROM profiles WHERE uid = ?1", params![reactor], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .unwrap_or_default()
    };
    Value::Array(
        out.into_iter()
            .map(|(icon, mut users)| {
                // Mình lên đầu danh sách (kiểu Discord: "Bạn, A và B").
                if let Some(pos) = users.iter().position(|u| u == uid) {
                    let me = users.remove(pos);
                    users.insert(0, me);
                }
                let names: Vec<String> = users.iter().map(|u| name_of(u)).collect();
                json!({
                    "icon": icon,
                    "count": users.len(),
                    "mine": users.iter().any(|u| u == uid),
                    "users": users,
                    "names": names,
                })
            })
            .collect(),
    )
}

const DEVICE_IMEI_AAD: &str = "meta:device_imei";

fn cred_aad(session_id: &str, field: &str) -> String {
    format!("credentials:{session_id}:{field}")
}

/// Giải mã một dòng credentials; sai khoá / hỏng → None (coi như chưa đăng nhập, KHÔNG xoá dòng).
fn decrypt_credentials(session_id: &str, cookie: &str, imei: &str, user_agent: String) -> Option<StoredCredentials> {
    let dec = |field: &str, v: &str| {
        vault::decrypt(Purpose::Credentials, &cred_aad(session_id, field), v)
            .map_err(|e| tracing::error!("[Session {session_id}] Không giải mã được {field}: {e}"))
            .ok()
    };
    let cookie: Vec<Value> = serde_json::from_str(&dec("cookie", cookie)?).unwrap_or_default();
    Some(StoredCredentials { cookie, imei: dec("imei", imei)?, user_agent })
}

/// Chuyển dữ liệu cũ lưu raw (trước khi có vault) sang dạng mã hoá: cookie / imei trong `credentials`
/// và imei thiết bị trong `meta`. Chạy mỗi lần mở DB; dòng đã mã hoá thì bỏ qua.
fn encrypt_legacy(conn: &Connection) -> rusqlite::Result<()> {
    let rows: Vec<(String, String, String)> = {
        let mut stmt = conn.prepare("SELECT session_id, cookie, imei FROM credentials")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.flatten().filter(|(_, c, i): &(String, String, String)| !vault::is_encrypted(c) || !vault::is_encrypted(i)).collect()
    };
    for (sid, cookie, imei) in &rows {
        let enc = |field: &str, v: &str| {
            if vault::is_encrypted(v) { v.to_string() } else { vault::encrypt(Purpose::Credentials, &cred_aad(sid, field), v) }
        };
        conn.execute(
            "UPDATE credentials SET cookie = ?2, imei = ?3 WHERE session_id = ?1",
            params![sid, enc("cookie", cookie), enc("imei", imei)],
        )?;
    }
    let imei: Option<String> =
        conn.query_row("SELECT value FROM meta WHERE key = 'device_imei'", [], |r| r.get(0)).optional()?;
    let mut changed = !rows.is_empty();
    if let Some(v) = imei.filter(|v| !vault::is_encrypted(v)) {
        conn.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'device_imei'",
            params![vault::encrypt(Purpose::Credentials, DEVICE_IMEI_AAD, &v)],
        )?;
        changed = true;
    }
    if changed {
        tracing::info!("Đã mã hoá {} bản ghi đăng nhập cũ (AES-256-GCM)", rows.len());
        // Không để bản raw cũ sót lại trong WAL / trang trống của file DB.
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")?;
    }
    Ok(())
}

/// Create the tables + indexes if they don't exist.
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (
            key   TEXT PRIMARY KEY,
            value TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS credentials (
            session_id   TEXT PRIMARY KEY,
            cookie       TEXT NOT NULL,
            imei         TEXT NOT NULL,
            user_agent   TEXT NOT NULL,
            last_updated INTEGER,
            deleted_at   INTEGER,
            created_at   INTEGER,
            updated_at   INTEGER
         );

         CREATE TABLE IF NOT EXISTS messages (
            uid         TEXT NOT NULL,
            session_id  TEXT,
            conv_id     TEXT NOT NULL,
            thread_type INTEGER NOT NULL DEFAULT 0,
            msg_id      TEXT NOT NULL DEFAULT '',
            cli_msg_id  TEXT NOT NULL DEFAULT '',
            from_id     TEXT NOT NULL DEFAULT '',
            msg_type    INTEGER NOT NULL DEFAULT 0,
            type        TEXT NOT NULL DEFAULT '',
            content     TEXT NOT NULL DEFAULT '',
            attach_data TEXT,
            local_path  TEXT NOT NULL DEFAULT '',
            ttl         INTEGER NOT NULL DEFAULT 0,
            ts          INTEGER NOT NULL DEFAULT 0,
            sent_at     INTEGER,
            created_at  INTEGER,
            updated_at  INTEGER,
            PRIMARY KEY (uid, conv_id, cli_msg_id)
         );

         CREATE INDEX IF NOT EXISTS idx_messages_uid       ON messages(uid);
         CREATE INDEX IF NOT EXISTS idx_messages_conv      ON messages(conv_id);
         CREATE INDEX IF NOT EXISTS idx_messages_session   ON messages(session_id);
         CREATE INDEX IF NOT EXISTS idx_messages_ts        ON messages(ts);

         -- Global cache: uid → tên hiển thị + avatar, để resolve người gửi (kể cả thành viên
         -- nhóm không phải bạn bè). Nguồn: /friends, /user-info, /group-members, dName tin đến.
         CREATE TABLE IF NOT EXISTS profiles (
            uid          TEXT PRIMARY KEY,
            display_name TEXT NOT NULL DEFAULT '',
            avatar_url   TEXT NOT NULL DEFAULT '',
            phone        TEXT NOT NULL DEFAULT '',
            raw          TEXT,
            updated_at   INTEGER
         );

         -- Cache nhóm: group_id → tên nhóm + avatar nhóm. Nguồn: /groups, /groups/:id.
         CREATE TABLE IF NOT EXISTS groups (
            group_id     TEXT PRIMARY KEY,
            name         TEXT NOT NULL DEFAULT '',
            avatar_url   TEXT NOT NULL DEFAULT '',
            raw          TEXT,
            updated_at   INTEGER
         );

         -- Danh bạ bạn bè, scope theo tài khoản đăng nhập (owner_uid). Nguồn: /friends.
         CREATE TABLE IF NOT EXISTS contacts (
            owner_uid    TEXT NOT NULL,
            uid          TEXT NOT NULL,
            display_name TEXT NOT NULL DEFAULT '',
            avatar_url   TEXT NOT NULL DEFAULT '',
            phone        TEXT NOT NULL DEFAULT '',
            raw          TEXT,
            created_at   INTEGER,
            updated_at   INTEGER,
            PRIMARY KEY (owner_uid, uid)
         );
         CREATE INDEX IF NOT EXISTS idx_contacts_owner ON contacts(owner_uid);

         -- Thành viên mỗi nhóm (để tìm nhóm chung + liệt kê thành viên).
         CREATE TABLE IF NOT EXISTS group_members (
            group_id   TEXT NOT NULL,
            member_uid TEXT NOT NULL,
            PRIMARY KEY (group_id, member_uid)
         );
         CREATE INDEX IF NOT EXISTS idx_gm_member ON group_members(member_uid);

         -- Cảm xúc (reaction) trên từng tin: mỗi người bày tỏ 1 cảm xúc (mới nhất) / tin.
         -- msg_id = globalMsgId của tin được bày tỏ. icon = mã Zalo (/-heart, :> …).
         CREATE TABLE IF NOT EXISTS reactions (
            uid        TEXT NOT NULL,
            msg_id     TEXT NOT NULL,
            cli_msg_id TEXT NOT NULL DEFAULT '',
            reactor    TEXT NOT NULL,
            icon       TEXT NOT NULL,
            ts         INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (uid, msg_id, reactor)
         );

         -- Thư viện ảnh / video / file tải về máy (services::media_library). rel_path tương đối với thư
         -- mục thư viện (đổi thư mục chỉ cần chuyển file, không sửa DB).
         CREATE TABLE IF NOT EXISTS media_files (
            uid        TEXT NOT NULL,
            conv_id    TEXT NOT NULL,
            msg_id     TEXT NOT NULL,
            cli_msg_id TEXT NOT NULL,
            kind       TEXT NOT NULL,
            url        TEXT NOT NULL DEFAULT '',
            thumb      TEXT NOT NULL DEFAULT '',
            rel_path   TEXT NOT NULL DEFAULT '',
            size       INTEGER NOT NULL DEFAULT 0,
            ts         INTEGER NOT NULL DEFAULT 0,
            status     TEXT NOT NULL,
            error      TEXT NOT NULL DEFAULT '',
            updated_at INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (uid, conv_id, msg_id, cli_msg_id)
         );

         -- Ví QR: tài khoản ngân hàng đã lưu (từ thẻ trong hội thoại `conv_id`, hoặc tự tạo: conv_id '').
         -- Đã xem: tin mới nhất mà mỗi người đã xem trong từng hội thoại (sự kiện seen của Zalo).
         CREATE TABLE IF NOT EXISTS seen (
            uid      TEXT NOT NULL,
            conv_id  TEXT NOT NULL,
            reader   TEXT NOT NULL,
            msg_ts   INTEGER NOT NULL,
            at       INTEGER NOT NULL,
            PRIMARY KEY (uid, conv_id, reader)
         );

         -- Lần hỏi lại ảnh đại diện gần nhất của từng người / nhóm (Store::take_avatar_check).
         CREATE TABLE IF NOT EXISTS avatar_checks (
            id         TEXT PRIMARY KEY,
            checked_at INTEGER NOT NULL
         );

         -- Ví QR chung của máy: content = JSON mã hoá (services::vault), key_hash = HMAC của khoá chống trùng.
         CREATE TABLE IF NOT EXISTS wallet (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            key_hash   TEXT NOT NULL UNIQUE,
            content    TEXT NOT NULL,
            created_at INTEGER NOT NULL DEFAULT 0
         );

         -- Ví QR của các bản trước (chưa mã hoá, theo tài khoản Zalo) — chỉ còn dùng làm chỗ trung chuyển khi nhập
         -- bản sao lưu, xem Store::wallet_import_legacy.
         CREATE TABLE IF NOT EXISTS bank_accounts (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            uid         TEXT NOT NULL,
            conv_id     TEXT NOT NULL DEFAULT '',
            thread_type INTEGER NOT NULL DEFAULT 0,
            bank_bin    TEXT NOT NULL DEFAULT '',
            bank_name   TEXT NOT NULL DEFAULT '',
            account     TEXT NOT NULL,
            holder      TEXT NOT NULL DEFAULT '',
            amount      TEXT NOT NULL DEFAULT '',
            purpose     TEXT NOT NULL DEFAULT '',
            vietqr      TEXT NOT NULL DEFAULT '',
            qr_image    TEXT NOT NULL DEFAULT '',
            logo        TEXT NOT NULL DEFAULT '',
            label       TEXT NOT NULL DEFAULT '',
            source_msg_id TEXT NOT NULL DEFAULT '',
            source_cli_msg_id TEXT NOT NULL DEFAULT '',
            created_at  INTEGER NOT NULL DEFAULT 0,
            UNIQUE (uid, conv_id, bank_bin, account, amount, purpose)
         );

         -- Tin nhắn hẹn giờ gửi (Hộp thư đến → tab Đã lên lịch): `body` = JSON body của POST /send.
         CREATE TABLE IF NOT EXISTS scheduled_messages (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            uid        TEXT NOT NULL,
            session_id TEXT NOT NULL,
            conv_id    TEXT NOT NULL,
            thread_type INTEGER NOT NULL DEFAULT 0,
            body       TEXT NOT NULL,
            preview    TEXT NOT NULL DEFAULT '',
            send_at    INTEGER NOT NULL,
            status     TEXT NOT NULL DEFAULT 'pending',
            error      TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL DEFAULT 0
         );

         -- Mốc đã đọc mỗi hội thoại (để đếm tin chưa đọc). ts của tin cuối đã đọc.
         CREATE TABLE IF NOT EXISTS clipboard_history (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            text_hash  TEXT NOT NULL UNIQUE,      -- HMAC-SHA-512: chống trùng, không lộ nội dung
            content    TEXT NOT NULL,             -- AES-256-GCM (services::vault)
            ts         INTEGER NOT NULL,
            pinned     INTEGER NOT NULL DEFAULT 0,
            external   INTEGER NOT NULL DEFAULT 0
         );

         -- Hội thoại đang GHIM (bản sao danh sách ghim trên server Zalo — /api/pinconvers/list), làm
         -- mới sau mỗi lần đồng bộ từ điện thoại / đọc danh sách ghim / ghim-bỏ ghim; dùng khi Zalo lỗi.
         CREATE TABLE IF NOT EXISTS pinned_conversations (
            uid      TEXT NOT NULL,
            conv_id  TEXT NOT NULL,
            PRIMARY KEY (uid, conv_id)
         );

         CREATE TABLE IF NOT EXISTS reads (
            uid          TEXT NOT NULL,
            conv_id      TEXT NOT NULL,
            last_read_ts INTEGER NOT NULL DEFAULT 0,
            updated_at   INTEGER,
            PRIMARY KEY (uid, conv_id)
         );",
    )?;
    // Cảm xúc từng lưu dưới msgId "0"/rỗng (gộp nhầm vào MỌI tin thiếu msgId) → chuyển sang khoá
    // "cli:<cliMsgId>" (xem `reaction_key`); không có cliMsgId thì bỏ.
    conn.execute_batch(
        "UPDATE OR REPLACE reactions SET msg_id = 'cli:' || cli_msg_id
           WHERE msg_id IN ('0', '') AND cli_msg_id NOT IN ('0', '');
         DELETE FROM reactions WHERE msg_id IN ('0', '');",
    )?;
    // Tin ảnh/file đồng bộ từ backup Android từng lưu `content` = đường dẫn file trên điện thoại
    // (hiện thành chữ "/storage/emulated/0/…") → thay bằng attach đầu trong attach_data (như
    // `BackupConversationDb::row_to_message` làm từ nay), đường dẫn chuyển sang local_path.
    conn.execute_batch(
        "UPDATE messages SET
            local_path = CASE WHEN local_path = '' THEN content ELSE local_path END,
            content = CASE WHEN msg_type = 10 THEN json_extract(attach_data, '$.attachs[0]')
                           ELSE json_remove(json_extract(attach_data, '$.attachs[0]'), '$.catId') END
          WHERE (content LIKE '/storage/%' OR content LIKE '/sdcard/%' OR content LIKE '/data/%'
                 OR content LIKE '/var/mobile/%' OR content LIKE '/private/var/%'
                 OR content LIKE 'file://%' OR content LIKE 'content://%')
            AND json_valid(attach_data)
            AND json_type(attach_data, '$.attachs[0]') = 'object';",
    )
}

/// Convert a raw Zalo websocket envelope to the **normalized camelCase JSON** used by the
/// read endpoints (`GET /messages` items / `GET /conversations`). The realtime SSE feed uses
/// this so a client has ONE message shape across history and live events. `None` when the
/// envelope isn't a persistable message (same rule as the DB upsert path).
pub fn normalize_envelope(m: &Value, uid: &str, session_id: &str) -> Option<Value> {
    message_envelope_to_row(m, uid, session_id).map(|row| message_row_struct_to_value(&row))
}

/// Giải mã `content` đã lưu về `Value` để trả cho client.
///
/// Text thuần được lưu nguyên chuỗi; media/system lưu dạng JSON.stringify của một object. CHỈ
/// parse JSON khi chuỗi thật sự là object/array (`{`/`[`) — nếu không, một tin text toàn số
/// ("1", "2") hay "true"/"null" sẽ bị parse nhầm thành number/bool rồi UI hiện RỖNG. `""` (từ
/// tin không có content) trả về chuỗi rỗng.
fn decode_content(raw: &str) -> Value {
    let t = raw.trim_start();
    if t.starts_with('{') || t.starts_with('[') {
        serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
    } else if raw == "\"\"" {
        Value::String(String::new())
    } else {
        Value::String(raw.to_string())
    }
}

/// Nếu `content` là lệnh thu hồi (JSON object có `cliMsgId` trỏ tin gốc) → trả cliMsgId đó.
/// content CHUỖI (vd placeholder "Tin nhắn đã được thu hồi") → None.
fn undo_ref_cli(content: &str) -> Option<String> {
    if !content.trim_start().starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(content).ok()?;
    v.get("cliMsgId")
        .and_then(|x| x.as_str().map(str::to_string).or_else(|| x.as_i64().map(|n| n.to_string())))
}

/// Lấy object `quote` (trích dẫn reply) đã lưu trong `attach_data` (khoá "quote"), nếu có.
fn quote_from_attach(attach: Option<&str>) -> Option<Value> {
    let v: Value = serde_json::from_str(attach?).ok()?;
    v.get("quote").filter(|q| !q.is_null()).cloned()
}

/// true nếu object attach/content là tin CUỘC GỌI (recommened.call/calltime/misscall/callback,
/// hoặc description "Cuộc gọi").
fn is_call_obj(o: &serde_json::Map<String, Value>) -> bool {
    let action = o.get("action").and_then(Value::as_str).unwrap_or("");
    let desc = o.get("description").and_then(Value::as_str).unwrap_or("");
    desc == "Cuộc gọi" || action.contains("call")
}

/// Chuẩn hoá content tin cuộc gọi để client render được bubble "Cuộc gọi đi/đến".
///
/// Tin cuộc gọi lưu không nhất quán: loại "đã nghe" (recommened.calltime) để duration dạng chuỗi
/// "M:SS" ở MsgContent, loại "nhỡ" (recommened.misscall) để object ở content. Payload giàu (action/
/// params/description) luôn nằm trong `attach_data`. Hàm này: nếu là tin cuộc gọi → trả object attach
/// (có action/params/description) + thêm `outgoing` (from_id == uid tài khoản). Ngược lại giữ nguyên.
fn normalize_call_content(content: Value, attach_data: Option<&str>, from_id: &str, uid: &str) -> Value {
    // Ưu tiên attach_data.attachs[0]; nếu không có, thử chính content (tin nhỡ realtime là object).
    let call_obj = attach_data
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("attachs").and_then(|a| a.as_array()).and_then(|a| a.first()).cloned())
        .and_then(|v| v.as_object().cloned())
        .filter(is_call_obj)
        .or_else(|| content.as_object().cloned().filter(is_call_obj));

    match call_obj {
        Some(mut o) => {
            o.insert("outgoing".into(), Value::Bool(!from_id.is_empty() && from_id == uid));
            Value::Object(o)
        }
        None => content,
    }
}

/// `MessageRow` → camelCase `Value`, byte-for-byte the same keys `message_row_to_value`
/// produces from a DB row (minus the DB-only optional columns, which realtime rows lack).
fn message_row_struct_to_value(r: &MessageRow) -> Value {
    let content = normalize_call_content(
        decode_content(&r.content),
        r.attach_data.as_deref(),
        &r.from_id,
        &r.uid,
    );
    let mut v = json!({
        "convId": r.conv_id,
        "threadType": r.thread_type,
        "msgId": r.msg_id,
        "cliMsgId": r.cli_msg_id,
        "fromId": r.from_id,
        "msgType": r.msg_type,
        "type": r.type_,
        "content": content,
        "ttl": r.ttl,
        "ts": r.ts,
    });
    if let Some(q) = quote_from_attach(r.attach_data.as_deref()) {
        v["quote"] = q; // trích dẫn (reply) → client dựng preview
    }
    v
}

/// Port of `toDoc` (messageStore.js) → `MessageRow`. `None` when `(convId, cliMsgId)` is empty.
fn message_envelope_to_row(m: &Value, uid: &str, session_id: &str) -> Option<MessageRow> {
    let d = m.get("data").cloned().unwrap_or(Value::Null);

    let cli_msg_id = value_to_string_opt(d.get("cliMsgId"));
    let conv_id = {
        let thread = value_to_string_opt(m.get("threadId"));
        if !thread.is_empty() {
            thread
        } else {
            value_to_string_opt(d.get("idTo"))
        }
    };
    if conv_id.is_empty() || cli_msg_id.is_empty() {
        return None;
    }

    // content: string passthrough, otherwise JSON.stringify.
    let content = match d.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => "\"\"".to_string(),
    };

    // Trích dẫn (reply): tin trả lời mang `data.quote` {ownerId, cliMsgId, cliMsgType, ts, msg,...}.
    // Lưu vào attach_data dưới khoá "quote" để client dựng preview tin được trả lời.
    // Kèm `mentions` [{uid,pos,len,type}] (tab "Đề cập" của Hộp thư đến tìm tin nhắc tới mình).
    let quote = d.get("quote").filter(|q| !q.is_null());
    let mentions = d.get("mentions").filter(|m| m.as_array().is_some_and(|a| !a.is_empty()));
    let attach_data = (quote.is_some() || mentions.is_some()).then(|| {
        let mut o = serde_json::Map::new();
        if let Some(q) = quote {
            o.insert("quote".into(), q.clone());
        }
        if let Some(m) = mentions {
            o.insert("mentions".into(), m.clone());
        }
        Value::Object(o).to_string()
    });

    Some(MessageRow {
        uid: uid.to_string(),
        session_id: session_id.to_string(),
        conv_id,
        thread_type: m.get("type").and_then(json_num_i64).unwrap_or(0),
        msg_id: value_to_string_opt(d.get("msgId")),
        cli_msg_id,
        from_id: value_to_string_opt(d.get("uidFrom")),
        msg_type: d.get("msgType").and_then(json_num_i64).unwrap_or(0),
        type_: value_to_string_opt(d.get("msgType")),
        content,
        attach_data,
        local_path: String::new(),
        ttl: d.get("ttl").and_then(json_num_i64).unwrap_or(0),
        ts: d.get("ts").and_then(json_num_i64).unwrap_or(0),
    })
}

/// `d.x != null ? String(d.x) : ""` — numbers stringify without quotes.
/// Profile này có phải Official Account (OA/doanh nghiệp) không — đọc từ raw profile đã lưu.
/// Dấu hiệu: `isEnterpriseAccount==1` hoặc `oaInfo` khác null. KHÔNG dùng `bizPkg.pkgId>0`: đó là gói
/// zBusiness của tài khoản CÁ NHÂN (vd shop bán hàng, kể cả chính mình) — không phải OA.
fn is_oa_profile(raw: Option<&str>) -> bool {
    let Some(raw) = raw else { return false };
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return false };
    if v.get("isEnterpriseAccount").and_then(Value::as_i64).unwrap_or(0) == 1 {
        return true;
    }
    v.get("oaInfo").map(|x| !x.is_null()).unwrap_or(false)
}

fn value_to_string_opt(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Coerce a JSON string/number to i64 (`Number(d.ts ?? 0)`).
fn json_num_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.parse::<i64>().ok(),
        _ => None,
    }
}

/// Map a `SELECT … FROM messages` row to the camelCase JSON the chat UI consumes. Only the
/// always-present columns are required; `attach_data` / `local_path` / `sent_at` are pulled
/// opportunistically (absent in the aggregated conversation query → silently skipped).
fn message_row_to_value(row: &rusqlite::Row, uid: &str) -> rusqlite::Result<Value> {
    let content_raw: String = row.get("content")?;
    let from_id = row.get::<_, String>("from_id")?;
    let attach_raw = row.get::<_, Option<String>>("attach_data").ok().flatten();
    let content = normalize_call_content(
        decode_content(&content_raw),
        attach_raw.as_deref(),
        &from_id,
        uid,
    );

    let mut obj = serde_json::Map::new();
    obj.insert("convId".into(), Value::from(row.get::<_, String>("conv_id")?));
    obj.insert("threadType".into(), Value::from(row.get::<_, i64>("thread_type")?));
    obj.insert("msgId".into(), Value::from(row.get::<_, String>("msg_id")?));
    obj.insert("cliMsgId".into(), Value::from(row.get::<_, String>("cli_msg_id")?));
    obj.insert("fromId".into(), Value::from(from_id));
    obj.insert("msgType".into(), Value::from(row.get::<_, i64>("msg_type")?));
    obj.insert("type".into(), Value::from(row.get::<_, String>("type")?));
    obj.insert("content".into(), content);
    obj.insert("ttl".into(), Value::from(row.get::<_, i64>("ttl")?));
    obj.insert("ts".into(), Value::from(row.get::<_, i64>("ts")?));
    if let Some(q) = quote_from_attach(attach_raw.as_deref()) {
        obj.insert("quote".into(), q); // trích dẫn (reply)
    }

    // Optional columns — `.ok().flatten()` yields None for both "column absent" and "NULL".
    if let Some(a) = row.get::<_, Option<String>>("attach_data").ok().flatten() {
        obj.insert("attachData".into(), Value::from(a));
    }
    if let Some(p) = row.get::<_, Option<String>>("local_path").ok().flatten() {
        if !p.is_empty() {
            obj.insert("localPath".into(), Value::from(p));
        }
    }
    if let Some(s) = row.get::<_, Option<i64>>("sent_at").ok().flatten() {
        obj.insert("sentAt".into(), Value::from(s));
    }
    Ok(Value::Object(obj))
}

/// Drain a `query_map` result into a `Vec<Value>`, logging (not propagating) row/query errors.
fn collect_rows(
    rows: rusqlite::Result<impl Iterator<Item = rusqlite::Result<Value>>>,
) -> Vec<Value> {
    match rows {
        Ok(iter) => iter
            .filter_map(|r| match r {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::error!("SQLite row map lỗi: {e}");
                    None
                }
            })
            .collect(),
        Err(e) => {
            tracing::error!("SQLite query lỗi: {e}");
            Vec::new()
        }
    }
}


/// `raw.userId` nếu có, không thì `fallback`.
/// Hai link ảnh đại diện có cùng một ảnh không. Link Zalo có chữ ký thay đổi mỗi lần hỏi (`?key=…&time=…`) và máy chủ
/// khác nhau theo cỡ ảnh → chỉ so đường dẫn `/<số bản>/<mã người>.jpg`: đổi ảnh thì số bản đổi, tên tệp giữ nguyên.
pub(crate) fn same_picture(a: &str, b: &str) -> bool {
    let path = |u: &str| {
        let u = u.split('?').next().unwrap_or("");
        u.split_once("://").and_then(|(_, rest)| rest.split_once('/')).map(|(_, p)| p.to_string())
    };
    a == b || path(a).is_some_and(|p| path(b) == Some(p))
}

/// Chuẩn hoá một mục Ví QR (chỉ giữ các trường biết). None = thiếu số tài khoản.
fn wallet_item(v: &Value) -> Option<Value> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    if s("account").is_empty() {
        return None;
    }
    let conv = s("convId");
    // Mục tự tạo không thuộc kênh nào; mục lưu từ hội thoại ghi rõ kênh (thiếu = bản cũ, chỉ có Zalo).
    let kind = match (conv.is_empty(), s("kind")) {
        (true, _) => String::new(),
        (false, k) if k.is_empty() => "zalo".into(),
        (false, k) => k,
    };
    let mut item = json!({ "kind": kind, "convId": conv, "threadType": v.get("threadType").and_then(Value::as_i64).unwrap_or(0) });
    for k in ["bin", "bankName", "account", "holder", "amount", "purpose", "vietqr", "qrImage", "logo", "label", "msgId", "cliMsgId"] {
        item[k] = json!(s(k));
    }
    Some(item)
}

/// Khoá chống trùng của một mục Ví QR đã chuẩn hoá.
fn wallet_key(item: &Value) -> String {
    let parts: Vec<&str> = ["kind", "convId", "bin", "account", "amount", "purpose"].iter().map(|k| item[*k].as_str().unwrap_or("")).collect();
    format!("wallet\u{1f}{}", parts.join("\u{1f}"))
}

fn canonical_or(long_id: Option<String>, fallback: &str) -> String {
    match long_id {
        Some(s) if !s.is_empty() => s,
        _ => fallback.to_string(),
    }
}


/// Chuỗi tìm kiếm không dấu, thường: "Đăng Ký" → "dang ky".
fn fold_vn(s: &str) -> String {
    const GROUPS: [(&str, char); 7] = [
        ("àáảãạăằắẳẵặâầấẩẫậ", 'a'),
        ("èéẻẽẹêềếểễệ", 'e'),
        ("ìíỉĩị", 'i'),
        ("òóỏõọôồốổỗộơờớởỡợ", 'o'),
        ("ùúủũụưừứửữự", 'u'),
        ("ỳýỷỹỵ", 'y'),
        ("đ", 'd'),
    ];
    // Bỏ dấu kết hợp (chuỗi dạng tách dấu NFD: "a" + U+0301) rồi gấp các chữ có dấu dựng sẵn.
    s.chars()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .flat_map(char::to_lowercase)
        .map(|c| GROUPS.iter().find(|(set, _)| set.contains(c)).map_or(c, |(_, base)| *base))
        .collect()
}

/// Phần chữ tìm được của một tin: chuỗi thường → chính nó; JSON (file/link/ảnh) → title/description/msg/href.
fn searchable_text(content: &str) -> String {
    let t = content.trim();
    if !t.starts_with('{') {
        return t.to_string();
    }
    let Ok(v) = serde_json::from_str::<Value>(t) else { return String::new() };
    ["title", "description", "msg", "href"]
        .iter()
        .filter_map(|k| v.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('{'))
        // URL ảnh/file trên CDN của Zalo không phải nội dung người dùng gõ → không tìm theo nó.
        .filter(|s| !(s.starts_with("http") && (s.contains(".zdn.vn") || s.contains("dlfl.vn") || s.contains("zadn.vn"))))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn cfg(path: &str) -> Config {
        Config {
            port: 29467,
            domain: "localhost".into(),
            sqlite_path: path.into(),
            credential_refresh_interval_minutes: 15,
            reconnect_max_retries: 3,
            reconnect_retry_delay_ms: 5000,
        }
    }

    #[test]
    fn migrate_repairs_device_path_content() {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        let attach = r#"{"attachs":[{"href":"https://f.zdn.vn/a.jpg","thumb":"https://f.zdn.vn/t.jpg","catId":0}]}"#;
        let path = "/storage/emulated/0/Android/data/com.zing.zalo/files/zalo/semicache/chat_small_file_dl/x.jpg";
        conn.execute(
            "INSERT INTO messages (uid, conv_id, cli_msg_id, msg_type, type, content, attach_data, local_path, ts)
             VALUES ('u','c','1',3,'chat.photo',?1,?2,'',1), ('u','c','2',1,'webchat','/storage là chữ',NULL,'',2)",
            rusqlite::params![path, attach],
        )
        .unwrap();
        migrate(&conn).unwrap();
        let (content, local): (String, String) = conn
            .query_row("SELECT content, local_path FROM messages WHERE cli_msg_id='1'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(v["href"], "https://f.zdn.vn/a.jpg");
        assert!(v.get("catId").is_none());
        assert_eq!(local, path);
        // Tin không có attach_data giữ nguyên.
        let other: String = conn
            .query_row("SELECT content FROM messages WHERE cli_msg_id='2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(other, "/storage là chữ");
    }

    #[tokio::test]
        async fn pinned_conversations_replace_and_toggle() {
        let path = std::env::temp_dir().join(format!("zca-pins-{}.db", std::process::id()));
        let p = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);
        let store = Store::connect(&cfg(&p)).await.unwrap();
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(store.set_pinned_conversations("u1", &ids(&["a", "b"])));
        assert!(!store.set_pinned_conversations("u1", &ids(&["b", "a"]))); // cùng tập → không đổi
        assert!(store.set_pinned_conversations("u1", &ids(&["c"])));
        assert_eq!(store.pinned_conversations("u1"), ids(&["c"]));
        store.set_conversation_pinned("u1", "d", true);
        store.set_conversation_pinned("u1", "c", false);
        assert_eq!(store.pinned_conversations("u1"), ids(&["d"]));
        assert!(store.pinned_conversations("u2").is_empty()); // tách theo tài khoản
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn wallet_is_shared_encrypted_and_travels_in_backups() {
        let dir = std::env::temp_dir().join(format!("zca-wallet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let open = |n: &str| cfg(&dir.join(n).to_string_lossy());
        // Ví cũ: cùng một mục lưu bằng hai tài khoản Zalo + một mục tự tạo.
        {
            let a = Store::connect(&open("a.db")).await.unwrap();
            let conn = a.conn.lock().unwrap();
            for (uid, conv, acc, at) in [("u1", "c1", "STK-987654", 5), ("u2", "c1", "STK-987654", 6), ("u1", "", "STK-111222", 7)] {
                conn.execute(
                    "INSERT INTO bank_accounts (uid, conv_id, bank_bin, account, holder, created_at) VALUES (?1,?2,'970436',?3,'NGUYEN VAN A',?4)",
                    params![uid, conv, acc, at],
                )
                .unwrap();
            }
        }
        let a = Store::connect(&open("a.db")).await.unwrap();
        let list = a.wallet_list();
        assert_eq!(list.len(), 2);
        assert_eq!((&list[0]["account"], &list[0]["kind"], &list[0]["createdAt"]), (&json!("STK-111222"), &json!(""), &json!(7)));
        assert_eq!((&list[1]["convId"], &list[1]["kind"]), (&json!("c1"), &json!("zalo")));
        // Không còn dạng đọc được trong tệp DB / WAL.
        for f in ["a.db", "a.db-wal"] {
            let raw = std::fs::read(dir.join(f)).unwrap_or_default();
            assert!(!raw.windows(10).any(|w| w == b"STK-987654" || w == b"STK-111222"), "{f} còn số tài khoản");
        }
        // Lưu lại cùng mục: bổ sung, không nhân đôi, không xoá ô đã có. Khác số tiền / khác kênh → mục khác.
        let base = json!({ "kind": "zalo", "convId": "c1", "bin": "970436", "account": "STK-987654", "bankName": "VCB" });
        let id = a.wallet_save(&base).unwrap();
        let again = a.wallet_list().into_iter().find(|v| v["id"] == id).unwrap();
        assert_eq!((&again["holder"], &again["bankName"], a.wallet_list().len()), (&json!("NGUYEN VAN A"), &json!("VCB"), 2));
        a.wallet_save(&json!({ "kind": "telegram", "convId": "c1", "bin": "970436", "account": "STK-987654" })).unwrap();
        a.wallet_save(&json!({ "bin": "970436", "account": "STK-987654", "amount": "5000" })).unwrap();
        assert_eq!(a.wallet_list().len(), 4);
        assert!(a.wallet_save(&json!({ "bin": "1" })).is_none());

        // Sao lưu không mật khẩu và có mật khẩu đều khôi phục đủ ở máy khác; nhập lại lần hai không thêm gì.
        let (plain, locked) = (dir.join("p.db"), dir.join("l.db"));
        a.snapshot_to(&plain, None).unwrap();
        a.snapshot_to(&locked, Some("mk")).unwrap();
        assert!(!std::fs::read(&locked).unwrap().windows(10).any(|w| w == b"STK-987654"));
        assert_eq!((Store::backup_wallet_count(&locked), Store::backup_wallet_count(&plain)), (4, 0));
        let b = Store::connect(&open("b.db")).await.unwrap();
        assert_eq!(b.merge_from(&plain).unwrap()["bank_accounts"], 4);
        assert_eq!(b.merge_from(&plain).unwrap()["bank_accounts"], 0);
        assert!(b.wallet_list().iter().any(|v| v["kind"] == "telegram" && v["convId"] == "c1"));
        let c = Store::connect(&open("c.db")).await.unwrap();
        assert_eq!(c.merge_from(&locked).unwrap()["bank_accounts"], 0);
        let cipher = Store::backup_clipboard_cipher(&locked, "mk").unwrap();
        assert_eq!((c.restore_wallet_from(&locked, &cipher).unwrap(), c.restore_wallet_from(&locked, &cipher).unwrap()), (4, 0));

        // Xoá: bỏ cả bản y hệt lưu từ hội thoại khác, giữ mục khác số tiền.
        assert!(a.wallet_delete(id) && !a.wallet_delete(id));
        assert_eq!(a.wallet_list().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn seen_tracks_latest_message_per_reader() {
        let path = std::env::temp_dir().join(format!("zca-seen-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::connect(&cfg(&path.to_string_lossy())).await.unwrap();
        let msg = |id: &str, conv: &str, from: &str, ts: i64| MessageRow {
            uid: "me".into(), conv_id: conv.into(), msg_id: id.into(), cli_msg_id: format!("c{id}"), from_id: from.into(), ts, ..Default::default()
        };
        store.upsert_messages(&[msg("10", "g", "me", 100), msg("11", "g", "me", 200), msg("12", "g", "me", 300), msg("20", "ban", "me", 100)]).await;
        let ids = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let mine = ids(&["me"]);
        assert_eq!(store.seen_upto("me", "g", &mine), 0);
        assert_eq!(store.seen_add("me", "g", &ids(&["11"]), &ids(&["a", "b"]), 5000), Ok(Some("g".into())));
        // Sự kiện cũ tới muộn không kéo lùi; tin chưa có trong kho → báo để thử lại.
        assert_eq!(store.seen_add("me", "g", &ids(&["10"]), &ids(&["a"]), 6000), Ok(None));
        assert_eq!(store.seen_add("me", "g", &ids(&["99", "0", ""]), &ids(&["a"]), 6000), Err(()));
        assert_eq!(store.seen_upto("me", "g", &mine), 200);
        assert_eq!(store.seen_readers("me", "g", 200), vec![("a".to_string(), 5000), ("b".to_string(), 5000)]);
        assert_eq!(store.seen_readers("me", "g", 100).iter().map(|r| r.1).sum::<i64>(), 0);
        assert!(store.seen_readers("me", "g", 300).is_empty());
        // Chat riêng: sự kiện mang id khác của người đó → lấy hội thoại theo tin.
        assert_eq!(store.seen_add("me", "id-khac", &ids(&["0", "20"]), &[], 7000), Ok(Some("ban".into())));
        assert_eq!(store.seen_readers("me", "ban", 100), vec![("ban".to_string(), 7000)]);
        // Người nhắn sau tin của tôi cũng là người đã xem.
        store.upsert_messages(&[msg("13", "g", "c", 400)]).await;
        assert_eq!(store.seen_upto("me", "g", &mine), 399);
        assert_eq!(store.seen_readers("me", "g", 300), vec![("c".to_string(), 0)]);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn new_avatar_reaches_both_ids() {
        let path = std::env::temp_dir().join(format!("zca-ava-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::connect(&cfg(&path.to_string_lossy())).await.unwrap();
        let raw = serde_json::json!({ "userId": "5000000000000000001" });
        store.upsert_profile("123", "Duy", "https://s120-1.x/1/duy.jpg?key=a", "", Some(&raw)).await;
        store.upsert_profile("5000000000000000001", "Duy", "https://s120-1.x/1/duy.jpg?key=a", "", Some(&raw)).await;
        store.upsert_profile("9", "Khác", "https://s120-1.x/1/k.jpg", "", None).await;
        // Chỉ đổi chữ ký của link → không tính là đổi ảnh.
        assert!(store.refresh_profile("5000000000000000001", "Duy", "https://s240-2.x/1/duy.jpg?key=b", "", &raw).await.is_empty());
        let mut ids = store.refresh_profile("5000000000000000001", "Duy", "https://s120-1.x/2/duy.jpg?key=c", "", &raw).await;
        ids.sort();
        assert_eq!(ids, vec!["123", "5000000000000000001"]);
        assert_eq!(store.resolve_profile("123").await.unwrap().1, "https://s120-1.x/2/duy.jpg?key=c");
        assert_eq!(store.resolve_profile("9").await.unwrap().1, "https://s120-1.x/1/k.jpg");
        // Hỏi lại ảnh: lần đầu được, trong hạn thì không, hết hạn lại được; mỗi id một hạn riêng.
        const H6: i64 = 6 * 3600 * 1000;
        assert!(store.take_avatar_check("5000000000000000001", H6) && !store.take_avatar_check("5000000000000000001", H6));
        assert!(store.take_avatar_check("g1", H6));
        store.conn.lock().unwrap().execute("UPDATE avatar_checks SET checked_at = checked_at - ?1 WHERE id = 'g1'", params![H6]).unwrap();
        assert!(store.take_avatar_check("g1", H6) && !store.take_avatar_check("g1", H6));
        // Nhóm: báo đổi đúng lúc ảnh / tên khác bản đã lưu.
        use crate::services::directory::store_group;
        let info = |n: &str, a: &str| serde_json::json!({ "gridInfoMap": { "g1": { "name": n, "avt": a } } });
        assert!(store_group(&store, "g1", &info("Tech", "https://g.x/a/1/120/h.jpg")).await);
        assert!(!store_group(&store, "g1", &info("Tech", "https://g2.x/a/1/120/h.jpg")).await);
        assert!(store_group(&store, "g1", &info("Tech", "https://g.x/a/2/120/h.jpg")).await);
        assert!(store_group(&store, "g1", &info("Tech 2", "https://g.x/a/2/120/h.jpg")).await);
        store.upsert_profile("5000000000000000001", "", "https://s120-1.x/3/duy.jpg", "", None).await;
        store.sync_short_id_avatars().await;
        assert_eq!(store.resolve_profile("123").await.unwrap().1, "https://s120-1.x/3/duy.jpg");
        assert_eq!(store.resolve_profile("9").await.unwrap().1, "https://s120-1.x/1/k.jpg");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn pages_after_a_message_have_no_holes() {
        let path = std::env::temp_dir().join(format!("zca-after-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::connect(&cfg(&path.to_string_lossy())).await.unwrap();
        // 30 tin, cứ 3 tin cùng một mốc thời gian.
        let rows: Vec<MessageRow> = (0..30i64)
            .map(|i| MessageRow {
                uid: "u1".into(), conv_id: "c1".into(), msg_id: format!("{}", 100 + i), cli_msg_id: format!("m{i}"), ts: 1000 + i / 3, ..Default::default()
            })
            .collect();
        store.upsert_messages(&rows).await;
        let ts = store.find_message("u1", "c1", "104", "").await.unwrap()["ts"].as_i64().unwrap();
        assert_eq!(ts, 1001);
        assert!(store.find_message("u1", "c1", "0", "").await.is_none());
        let (mut after, mut got) = (ts, 0);
        loop {
            let (page, more) = store.list_messages_after("u1", "c1", after, 4).await;
            got += page.len();
            after = page[0]["ts"].as_i64().unwrap();
            if !more {
                break;
            }
        }
        assert_eq!((got, after), (24, 1009));
        assert!(store.list_messages_after("u1", "c1", after, 4).await.0.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn credentials_and_messages_persist_across_reopen() {
        let path = std::env::temp_dir().join(format!("zca-persist-{}.db", std::process::id()));
        let p = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);

        // write with one Store, then drop it (closes conn → WAL checkpointed).
        {
            let store = Store::connect(&cfg(&p)).await.unwrap();
            let creds = StoredCredentials {
                cookie: vec![serde_json::json!({"name":"zpsid","value":"abc","domain":"chat.zalo.me"})],
                imei: "imei-1".into(),
                user_agent: "ua".into(),
            };
            store.save_credentials("sess-1", &creds).await;
            let row = MessageRow { uid: "u1".into(), session_id: "sess-1".into(), conv_id: "c1".into(),
                cli_msg_id: "m1".into(), ..Default::default() };
            assert_eq!(store.upsert_messages(&[row]).await, 1);
        }

        // reopen fresh → data must still be there.
        let store2 = Store::connect(&cfg(&p)).await.unwrap();
        let got = store2.read_credentials("sess-1").await.expect("credentials persist");
        assert_eq!(got.imei, "imei-1");
        assert_eq!(store2.find_all_active().await.len(), 1);
        let imei = store2.device_imei();
        assert_eq!(store2.device_imei(), imei, "device imei is stable");

        // Lưu dưới DB phải là bản mã, không có cookie / imei raw.
        {
            let conn = store2.conn.lock().unwrap();
            let (cookie, imei_db): (String, String) = conn
                .query_row("SELECT cookie, imei FROM credentials WHERE session_id = 'sess-1'", [], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap();
            assert!(vault::is_encrypted(&cookie) && !cookie.contains("zpsid") && !cookie.contains("abc"));
            assert!(vault::is_encrypted(&imei_db) && !imei_db.contains("imei-1"));
            let dev: String = conn.query_row("SELECT value FROM meta WHERE key = 'device_imei'", [], |r| r.get(0)).unwrap();
            assert!(vault::is_encrypted(&dev) && dev != imei);
        }

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn legacy_plain_credentials_get_encrypted_on_open() {
        let path = std::env::temp_dir().join(format!("zca-legacy-{}.db", std::process::id()));
        let p = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);
        drop(Store::connect(&cfg(&p)).await.unwrap());
        // Giả lập DB cũ: ghi raw thẳng vào bảng.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO credentials (session_id, cookie, imei, user_agent) VALUES ('s', '[{\"name\":\"zpw_sek\"}]', 'imei-raw', 'ua')",
                [],
            )
            .unwrap();
            conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('device_imei', 'dev-raw')", []).unwrap();
        }
        let store = Store::connect(&cfg(&p)).await.unwrap();
        let got = store.read_credentials("s").await.expect("đọc được sau khi chuyển đổi");
        assert_eq!(got.imei, "imei-raw");
        assert_eq!(got.cookie[0]["name"], "zpw_sek");
        assert_eq!(store.device_imei(), "dev-raw");
        {
            let conn = store.conn.lock().unwrap();
            let cookie: String = conn.query_row("SELECT cookie FROM credentials", [], |r| r.get(0)).unwrap();
            assert!(vault::is_encrypted(&cookie) && !cookie.contains("zpw_sek"));
        }
        drop(store);
        // File DB (kể cả trang trống) không còn chuỗi raw.
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.windows(7).any(|w| w == b"zpw_sek"));
        assert!(!bytes.windows(8).any(|w| w == b"imei-raw"));
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn clipboard_backup_with_password() {
        let tmp = std::env::temp_dir();
        let pid = std::process::id();
        let (pa, pb, snap, snap2) = (
            tmp.join(format!("zca-cb-a-{pid}.db")),
            tmp.join(format!("zca-cb-b-{pid}.db")),
            tmp.join(format!("zca-cb-s-{pid}.db")),
            tmp.join(format!("zca-cb-s2-{pid}.db")),
        );
        for p in [&pa, &pb, &snap, &snap2] {
            let _ = std::fs::remove_file(p);
        }
        let a = Store::connect(&cfg(&pa.to_string_lossy())).await.unwrap();
        a.clip_add("ghi chú bí mật 123", 1000, false, Some(true));
        a.clip_add("mục thường", 2000, true, None);
        assert_eq!(a.snapshot_to(&snap, Some("mk đúng")).unwrap(), 2);
        // Không mật khẩu → không kèm clipboard.
        assert_eq!(a.snapshot_to(&snap2, None).unwrap(), 0);
        assert_eq!(Store::backup_clipboard_count(&snap2), None);
        // File sao lưu không chứa nội dung raw.
        let bytes = std::fs::read(&snap).unwrap();
        assert!(!bytes.windows("bí mật".len()).any(|w| w == "bí mật".as_bytes()));
        assert_eq!(Store::backup_clipboard_count(&snap), Some(2));
        assert_eq!(Store::backup_clipboard_cipher(&snap, "sai").err().as_deref(), Some("Sai mật khẩu sao lưu"));

        let b = Store::connect(&cfg(&pb.to_string_lossy())).await.unwrap();
        b.clip_add("mục thường", 500, true, None); // đã có ở máy mới → gộp, không trùng
        let cipher = Store::backup_clipboard_cipher(&snap, "mk đúng").unwrap();
        assert_eq!(b.restore_clipboard_from(&snap, &cipher).unwrap(), 2);
        let list = b.clip_list();
        assert_eq!(list.len(), 2);
        let secret = list.iter().find(|e| e["text"] == "ghi chú bí mật 123").unwrap();
        assert_eq!(secret["pinned"], true);
        {
            let conn = b.conn.lock().unwrap();
            let raw: String = conn.query_row("SELECT group_concat(content) FROM clipboard_history", [], |r| r.get(0)).unwrap();
            assert!(!raw.contains("bí mật"));
        }
        drop((a, b));
        for p in [&pa, &pb, &snap, &snap2] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn clipboard_history_encrypted_and_deduped() {
        let path = std::env::temp_dir().join(format!("zca-clip-{}.db", std::process::id()));
        let p = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);
        let store = Store::connect(&cfg(&p)).await.unwrap();
        store.clip_add("bí mật trang 72", 1000, false, None);
        store.clip_add("khác", 2000, true, None);
        store.clip_add("bí mật trang 72", 3000, false, None); // trùng → cập nhật, không thêm dòng
        store.clip_set_pinned("khác", true);
        let list = store.clip_list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["text"], "bí mật trang 72");
        assert_eq!(list[1]["pinned"], true);
        {
            let conn = store.conn.lock().unwrap();
            let raw: String = conn.query_row("SELECT group_concat(content || text_hash) FROM clipboard_history", [], |r| r.get(0)).unwrap();
            assert!(!raw.contains("trang 72") && !raw.contains("khác"));
        }
        store.clip_purge(1, 0); // ts cũ → xoá mục không ghim
        let list = store.clip_list();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["text"], "khác");
        store.clip_clear(true);
        assert_eq!(store.clip_list().len(), 1);
        store.clip_remove("khác");
        assert!(store.clip_list().is_empty());
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn conversations_and_messages_read_back() {
        let path = std::env::temp_dir().join(format!("zca-read-{}.db", std::process::id()));
        let p = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);

        let store = Store::connect(&cfg(&p)).await.unwrap();
        let mk = |conv: &str, cli: &str, ts: i64, content: &str| MessageRow {
            uid: "u1".into(),
            session_id: "sess-1".into(),
            conv_id: conv.into(),
            cli_msg_id: cli.into(),
            from_id: "u2".into(),
            content: content.into(),
            ts,
            ..Default::default()
        };
        // Two threads: c1 (3 msgs) and c2 (1 msg). c1's latest (ts=30) is "newest".
        store.upsert_messages(&[
            mk("c1", "a", 10, "hello"),
            mk("c1", "b", 20, "there"),
            mk("c1", "c", 30, "latest-c1"),
            mk("c2", "d", 25, "only-c2"),
        ]).await;

        // list_conversations: one row per thread, newest first, with count + latest content.
        let convs = store.list_conversations("u1").await;
        assert_eq!(convs.len(), 2, "one entry per conversation");
        assert_eq!(convs[0]["convId"], "c1", "c1 is newest (ts=30 > 25)");
        assert_eq!(convs[0]["messageCount"], 3);
        assert_eq!(convs[0]["content"], "latest-c1", "bare columns follow MAX(ts) row");
        assert_eq!(convs[1]["convId"], "c2");
        assert_eq!(convs[1]["messageCount"], 1);

        // list_messages: newest first, limited.
        let msgs = store.list_messages("u1", "c1", 50, 0).await;
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["cliMsgId"], "c", "newest first");
        assert_eq!(msgs[2]["cliMsgId"], "a", "oldest last");

        // pagination: beforeTs=30 → only strictly older (ts 10, 20).
        let older = store.list_messages("u1", "c1", 50, 30).await;
        assert_eq!(older.len(), 2);
        assert_eq!(older[0]["ts"], 20);

        // limit is honored.
        let one = store.list_messages("u1", "c1", 1, 0).await;
        assert_eq!(one.len(), 1);
        assert_eq!(one[0]["cliMsgId"], "c");

        // account scoping: a different uid sees nothing.
        assert_eq!(store.list_conversations("other").await.len(), 0);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn backup_snapshot_merges_without_duplicates() {
        let tmp = std::env::temp_dir();
        let pid = std::process::id();
        let (pa, pb, snap) =
            (tmp.join(format!("zca-bk-a-{pid}.db")), tmp.join(format!("zca-bk-b-{pid}.db")), tmp.join(format!("zca-bk-s-{pid}.db")));
        for p in [&pa, &pb, &snap] {
            let _ = std::fs::remove_file(p);
        }
        let mk = |cli: &str, ts: i64, content: &str| MessageRow {
            uid: "u1".into(),
            session_id: "s".into(),
            conv_id: "c1".into(),
            cli_msg_id: cli.into(),
            from_id: "u2".into(),
            content: content.into(),
            ts,
            ..Default::default()
        };
        // Máy A (vd đã đồng bộ từ điện thoại): tin a, b. Máy B (vd chỉ có realtime): tin b (bản khác), c.
        let a = Store::connect(&cfg(&pa.to_string_lossy())).await.unwrap();
        a.upsert_messages(&[mk("a", 10, "A"), mk("b", 20, "B-from-A")]).await;
        a.upsert_profile("u2", "Linh", "", "", None).await;
        a.conn.lock().unwrap().execute(
            "INSERT INTO credentials (session_id, cookie, imei, user_agent) VALUES ('s', 'secret', 'i', 'ua')",
            [],
        ).unwrap();
        a.snapshot_to(&snap, None).unwrap();
        // Bản chụp không mang cookie đăng nhập.
        let creds: i64 = Connection::open(&snap).unwrap().query_row("SELECT COUNT(*) FROM credentials", [], |r| r.get(0)).unwrap();
        assert_eq!(creds, 0);

        let b = Store::connect(&cfg(&pb.to_string_lossy())).await.unwrap();
        b.upsert_messages(&[mk("b", 20, "B-local"), mk("c", 30, "C")]).await;
        let added = b.merge_from(&snap).unwrap();
        assert_eq!(added["messages"], 1, "chỉ tin a là mới");
        assert_eq!(added["profiles"], 1);
        // Nhập lại lần nữa → không thêm gì (không nhân đôi).
        let again = b.merge_from(&snap).unwrap();
        assert_eq!(again["messages"], 0);
        let rows: Vec<(String, String)> = b
            .conn
            .lock()
            .unwrap()
            .prepare("SELECT cli_msg_id, content FROM messages ORDER BY ts")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(
            rows,
            vec![("a".into(), "A".into()), ("b".into(), "B-local".into()), ("c".into(), "C".into())],
            "bản đã có được giữ nguyên"
        );
        for p in [&pa, &pb, &snap] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn group_members_and_mutual() {
        let path = std::env::temp_dir().join(format!("zca-gm-{}.db", std::process::id()));
        let p = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);
        let store = Store::connect(&cfg(&p)).await.unwrap();

        store.upsert_group("g1", "Nhóm A", "", None).await;
        store.upsert_group("g2", "Nhóm B", "", None).await;
        store.replace_group_members("g1", &["u2".into(), "u3".into()]).await;
        store.replace_group_members("g2", &["u3".into(), "u4".into()]).await;
        store.upsert_profile("u2", "Linh", "http://a/u2", "", None).await;

        // nhóm chung với u3 = cả g1 và g2; với u2 = chỉ g1.
        let m3 = store.mutual_groups("u3").await;
        assert_eq!(m3.len(), 2);
        let m2 = store.mutual_groups("u2").await;
        assert_eq!(m2.len(), 1);
        assert_eq!(m2[0]["name"], "Nhóm A");

        // thành viên g1: u2 (có tên Linh) + u3 (chưa tên). Có tên lên trước.
        let mem = store.group_member_list("g1").await;
        assert_eq!(mem.len(), 2);
        assert_eq!(mem[0]["displayName"], "Linh");
        assert_eq!(mem[0]["avatar"], "http://a/u2");

        // u3 thiếu profile → trong danh sách missing.
        let missing = store.group_members_missing_profile("g1").await;
        assert!(missing.contains(&"u3".to_string()));
        assert!(!missing.contains(&"u2".to_string()));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn normalize_envelope_matches_read_shape() {
        // Raw Zalo websocket envelope (threadId/type at top, payload nested under `data`).
        let raw = json!({
            "threadId": "c1",
            "type": 0,
            "data": {
                "cliMsgId": "m1",
                "msgId": "g1",
                "uidFrom": "u2",
                "idTo": "c1",
                "msgType": "webchat",
                "content": "hello",
                "ts": "1699999999999",
                "ttl": 0
            }
        });
        let v = normalize_envelope(&raw, "u1", "sess-1").expect("persistable");
        // Must be the SAME camelCase keys the read endpoints emit — not the raw envelope.
        assert_eq!(v["convId"], "c1");
        assert_eq!(v["cliMsgId"], "m1");
        assert_eq!(v["msgId"], "g1");
        assert_eq!(v["fromId"], "u2");
        assert_eq!(v["content"], "hello");
        assert_eq!(v["ts"], 1699999999999i64);
        assert_eq!(v["threadType"], 0);

        // Not a message (no cliMsgId / convId) → None, listener falls back to raw.
        assert!(normalize_envelope(&json!({"data": {}}), "u1", "s").is_none());
    }

    #[test]
    fn decode_content_keeps_text_numbers_as_string() {
        // Tin text toàn số/boolean KHÔNG được biến thành number/bool (sẽ hiện rỗng ở UI).
        assert_eq!(decode_content("2"), Value::String("2".into()));
        assert_eq!(decode_content("123"), Value::String("123".into()));
        assert_eq!(decode_content("true"), Value::String("true".into()));
        assert_eq!(decode_content("Hi bạn"), Value::String("Hi bạn".into()));
        assert_eq!(decode_content("\"\""), Value::String(String::new()));
        // Media/system (object/array) vẫn parse thành JSON có cấu trúc.
        assert!(decode_content("{\"action\":\"x\"}").is_object());
        assert!(decode_content("[1,2]").is_array());
    }

    #[tokio::test]
    async fn directory_profiles_groups_contacts() {
        let path = std::env::temp_dir().join(format!("zca-dir-{}.db", std::process::id()));
        let p = path.to_string_lossy().to_string();
        let _ = std::fs::remove_file(&path);
        let store = Store::connect(&cfg(&p)).await.unwrap();

        // Danh bạ (owner "me") — mirror sang profiles.
        let friends = vec![
            ("u2".to_string(), "Linh Moon".to_string(), "http://a/u2.jpg".to_string(), "090".to_string(), json!({})),
            ("u3".to_string(), "leanhloc94".to_string(), "".to_string(), "".to_string(), json!({})),
        ];
        store.replace_contacts("me", &friends).await;
        let contacts = store.list_contacts("me").await;
        assert_eq!(contacts.len(), 2);
        // sắp theo tên: "leanhloc94" < "Linh Moon" (NOCASE)
        assert_eq!(contacts[0]["userId"], "u3");
        assert_eq!(contacts[1]["displayName"], "Linh Moon");
        // owner khác không thấy
        assert_eq!(store.list_contacts("other").await.len(), 0);

        // Nhóm.
        store.upsert_group("g1", "Nhóm VLR", "http://a/g1.jpg", None).await;

        // upsert_profile: COALESCE giữ avatar cũ khi nguồn mới trống (vd dName từ tin đến).
        store.upsert_profile("u2", "Linh Moon Edited", "", "", None).await;

        // Dựng 1 hội thoại user + 1 nhóm rồi kiểm tra enrich name/avatar.
        let mk = |uid: &str, conv: &str, ttype: i64, cli: &str| MessageRow {
            uid: uid.into(), session_id: "s".into(), conv_id: conv.into(),
            thread_type: ttype, cli_msg_id: cli.into(), content: "hi".into(), ts: 10, ..Default::default()
        };
        store.upsert_messages(&[mk("me", "u2", 0, "a"), mk("me", "g1", 1, "b")]).await;
        let convs = store.list_conversations("me").await;
        assert_eq!(convs.len(), 2);
        let by_conv = |id: &str| convs.iter().find(|c| c["convId"] == id).unwrap().clone();
        let user_conv = by_conv("u2");
        assert_eq!(user_conv["name"], "Linh Moon Edited", "tên user từ profiles");
        assert_eq!(user_conv["avatar"], "http://a/u2.jpg", "avatar cũ giữ qua COALESCE");
        let group_conv = by_conv("g1");
        assert_eq!(group_conv["name"], "Nhóm VLR", "tên nhóm từ groups");
        assert_eq!(group_conv["avatar"], "http://a/g1.jpg");

        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod reaction_tests {
    use super::*;

    fn mem_store() -> Store {
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        Store { conn: Arc::new(Mutex::new(conn)) }
    }

    #[tokio::test]
    async fn aggregate_replace_and_remove() {
        let s = mem_store();
        let me = "100";
        assert!(s.upsert_reaction(me, "m1", "c1", "200", "/-heart", 10).await);
        assert!(s.upsert_reaction(me, "m1", "c1", "300", "/-heart", 11).await);
        assert!(s.upsert_reaction(me, "m1", "c1", me, ":>", 12).await);
        let v = s.message_reactions(me, "m1", "").await;
        assert_eq!(v[0]["icon"], "/-heart");
        assert_eq!(v[0]["count"], 2);
        assert_eq!(v[0]["mine"], false);
        assert_eq!(v[1]["icon"], ":>");
        assert_eq!(v[1]["mine"], true);
        assert_eq!(v[1]["names"][0], "Bạn");

        // Người 200 đổi sang cảm xúc khác → chỉ giữ cái mới nhất.
        assert!(s.upsert_reaction(me, "m1", "c1", "200", ":>", 13).await);
        // Sự kiện cũ tới muộn bị bỏ qua.
        assert!(!s.upsert_reaction(me, "m1", "c1", "200", "/-heart", 5).await);
        let v = s.message_reactions(me, "m1", "").await;
        assert_eq!(v[0]["icon"], "/-heart");
        assert_eq!(v[0]["count"], 1);
        assert_eq!(v[1]["count"], 2);

        // Gỡ cảm xúc (icon rỗng).
        assert!(s.upsert_reaction(me, "m1", "c1", me, "", 14).await);
        let v = s.message_reactions(me, "m1", "").await;
        assert_eq!(v[1]["count"], 1);
        assert_eq!(v[1]["mine"], false);
    }
}
