// SPDX-License-Identifier: GPL-3.0-or-later
//
// Thư viện ảnh / video / file trên máy: Zalo chỉ giữ file trên CDN một thời gian (link hết hạn → mất ảnh),
// nên server TỰ TẢI mọi ảnh / video / file trong các hội thoại đã lưu về một thư mục trên máy.
//
//   <thư mục>/<convId>/<YYYY-MM>/<ts>_<msgId>.jpg | .mp4 | <ts>_<tên file gốc>
//   <thư mục>/.zacord-library.json     manifest (chỉ ghi khi xuất) — để nhập lại ở máy khác
//
// - Bảng `media_files` (store.rs) ghi mỗi tin đã xử lý: ok / failed (link hết hạn…) / skipped (quá lớn).
//   `rel_path` TƯƠNG ĐỐI với thư mục thư viện → đổi thư mục chỉ cần chuyển file.
// - Worker nền: mỗi 20 giây (hoặc khi được đánh thức) lấy các tin chưa xử lý, mới trước, tải song song 12.
//   Máy chủ CDN treo / mất DNS → nhớ là "chết" 15 phút, các link cùng máy chủ báo lỗi ngay thay vì chờ timeout.
// - Đổi thư mục: chuyển toàn bộ file cũ sang thư mục mới (rename; khác ổ đĩa → copy rồi xoá).
// - Xuất / nhập (sao lưu TOÀN BỘ): gói thư mục + manifest + bản chụp database (`.zacord-db.sqlite`, đã bỏ
//   cookie đăng nhập) thành .7z (lệnh `7z`). Nhập ở máy khác → GỘP database (Store::merge_from: chỉ thêm
//   tin / liên hệ còn thiếu, không nhân đôi — dùng xen kẽ được với đồng bộ từ điện thoại), giải nén ảnh vào
//   thư mục thư viện hiện tại rồi ghi lại bản ghi từ manifest.
// - `/messages` gắn `localFile: {path, kind}` cho tin đã có bản lưu → app hiển thị từ máy khi link chết.
//
// Cấu hình lưu ở bảng `meta` (key `media_library`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

use crate::services::store::Store;
use crate::session::AppState;

const META_KEY: &str = "media_library";
const MANIFEST: &str = ".zacord-library.json";
/// Bản chụp database (tin nhắn, danh bạ, nhóm, cảm xúc, Ví QR…) đặt ở gốc file .7z khi xuất.
const DB_SNAPSHOT: &str = ".zacord-db.sqlite";
/// Ổ đĩa còn ít hơn mức này → tạm dừng tự tải (không làm đầy ổ).
const MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Dung lượng trống (byte) của ổ chứa `dir` (thư mục chưa có → thư mục cha gần nhất). None = không đo được.
fn free_space(dir: &Path) -> Option<u64> {
    let mut d = dir.to_path_buf();
    while !d.exists() {
        d = d.parent()?.to_path_buf();
    }
    let out = std::process::Command::new("df").args(["--output=avail", "-B1"]).arg(&d).output().ok()?;
    String::from_utf8_lossy(&out.stdout).lines().nth(1)?.trim().parse().ok()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibConfig {
    pub enabled: bool,
    pub dir: String,
    /// Tải cả file đính kèm (không chỉ ảnh/video).
    pub include_files: bool,
    /// Bỏ qua file lớn hơn (MB). 0 = không giới hạn.
    pub max_file_mb: u64,
}

impl Default for LibConfig {
    fn default() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        LibConfig {
            enabled: true,
            dir: home.join("Zacord").join("Media").to_string_lossy().into_owned(),
            include_files: true,
            max_file_mb: 200,
        }
    }
}

/// Việc dài đang chạy (đổi thư mục / xuất / nhập) — worker tải tạm dừng trong lúc này.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub kind: String,
    pub running: bool,
    pub done: u64,
    pub total: u64,
    pub message: String,
    pub error: bool,
}

/// Worker đang tải một lượt (ghi vào thư mục hiện tại) — tác vụ chuyển / xuất / nhập chờ lượt đó xong.
/// Đang tạm dừng vì ổ đĩa gần đầy.
static LOW_DISK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static BATCH_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn wait_batch_idle() {
    while BATCH_ACTIVE.load(std::sync::atomic::Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn config_cell() -> &'static RwLock<LibConfig> {
    static C: OnceLock<RwLock<LibConfig>> = OnceLock::new();
    C.get_or_init(|| RwLock::new(LibConfig::default()))
}

fn job_cell() -> &'static Mutex<Job> {
    static J: OnceLock<Mutex<Job>> = OnceLock::new();
    J.get_or_init(Default::default)
}

/// Có tin ảnh / video / file mới → worker tải ngay.
pub fn wake_worker() {
    wake().notify_one();
}

fn wake() -> &'static Notify {
    static N: OnceLock<Notify> = OnceLock::new();
    N.get_or_init(Notify::new)
}

pub fn config() -> LibConfig {
    config_cell().read().unwrap().clone()
}

fn root() -> PathBuf {
    PathBuf::from(&config_cell().read().unwrap().dir)
}

/// Đường dẫn tuyệt đối của file thư viện `rel`.
pub fn abs_path(rel: &str) -> PathBuf {
    root().join(rel)
}

fn job() -> Job {
    job_cell().lock().unwrap().clone()
}

fn set_job(f: impl FnOnce(&mut Job)) {
    f(&mut job_cell().lock().unwrap());
}

fn save_config(store: &Store, cfg: &LibConfig) {
    *config_cell().write().unwrap() = cfg.clone();
    store.meta_set(META_KEY, &serde_json::to_string(cfg).unwrap_or_default());
}

fn media_types(cfg: &LibConfig) -> Vec<&'static str> {
    let mut t = vec!["chat.photo", "chat.video.msg"];
    if cfg.include_files {
        t.push("share.file");
    }
    t
}

/// Đọc cấu hình đã lưu + khởi động worker tải nền.
pub fn spawn(state: Arc<AppState>) {
    if let Some(cfg) = state.store.meta_get(META_KEY).and_then(|s| serde_json::from_str::<LibConfig>(&s).ok()) {
        *config_cell().write().unwrap() = cfg;
    }
    tokio::spawn(async move {
        // read_timeout: không nhận được byte nào trong 20 giây (kể cả lúc chờ header) → bỏ; file lớn vẫn tải
        // được miễn dữ liệu còn chảy.
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_default();
        loop {
            let cfg = config();
            BATCH_ACTIVE.store(true, std::sync::atomic::Ordering::SeqCst);
            let busy = job().running;
            let low_disk = cfg.enabled && free_space(Path::new(&cfg.dir)).is_some_and(|f| f < MIN_FREE_BYTES);
            LOW_DISK.store(low_disk, std::sync::atomic::Ordering::SeqCst);
            let batch = if cfg.enabled && !busy && !low_disk {
                state.store.media_candidates(&media_types(&cfg), 48)
            } else {
                Vec::new()
            };
            if batch.is_empty() {
                BATCH_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
                let _ = tokio::time::timeout(Duration::from_secs(20), wake().notified()).await;
                continue;
            }
            let root = root();
            futures_util::stream::iter(batch)
                .for_each_concurrent(12, |c| {
                    let (http, store, root, cfg) = (http.clone(), state.store.clone(), root.clone(), cfg.clone());
                    let realtime = state.realtime.clone();
                    async move {
                        // Tải xong → báo app (SSE `media_saved`) để hiện dấu "đã lưu" / dùng bản trên máy ngay.
                        if let Some((session_id, data)) = download_one(&http, &store, &root, &cfg, c).await {
                            if !session_id.is_empty() {
                                let _ = realtime.send(crate::services::realtime::RealtimeEvent {
                                    session_id,
                                    event: "media_saved".into(),
                                    data,
                                });
                            }
                        }
                    }
                })
                .await;
            BATCH_ACTIVE.store(false, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    });
}

/// Bỏ ký tự cấm trong tên file, giới hạn độ dài.
fn sanitize(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c })
        .collect();
    let s = s.trim().trim_start_matches('.').to_string();
    if s.chars().count() > 120 {
        let (stem, ext) = s.rsplit_once('.').map(|(a, b)| (a.to_string(), format!(".{b}"))).unwrap_or((s.clone(), String::new()));
        format!("{}{}", stem.chars().take(110).collect::<String>(), ext)
    } else if s.is_empty() {
        "file".into()
    } else {
        s
    }
}

/// Đuôi file trong đường dẫn URL (2–5 ký tự chữ/số), không có → `fallback`.
fn url_ext(url: &str, fallback: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let last = path.rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        Some((_, e)) if (2..=5).contains(&e.len()) && e.chars().all(|c| c.is_ascii_alphanumeric()) => e.to_lowercase(),
        _ => fallback.into(),
    }
}

type Candidate = (String, String, String, String, String, String, i64, String);

/// Dữ liệu sự kiện `media_saved` (cùng shape `localFile` của `/messages` + content để app ánh xạ URL).
fn saved_event(conv: &str, msg_id: &str, cli: &str, kind: &str, path: &Path, content: &Value) -> Value {
    json!({
        "threadId": conv,
        "msgId": msg_id,
        "cliMsgId": cli,
        "localFile": { "path": path.to_string_lossy(), "kind": kind },
        "content": content,
    })
}

/// Tải một tin; tải được (hoặc đã có sẵn) → Some((sessionId, dữ liệu sự kiện `media_saved`)).
async fn download_one(http: &reqwest::Client, store: &Store, root: &Path, cfg: &LibConfig, c: Candidate) -> Option<(String, Value)> {
    let (uid, conv, msg_id, cli, ty, content, ts, session_id) = c;
    let key = (uid.as_str(), conv.as_str(), msg_id.as_str(), cli.as_str());
    let content: Value = serde_json::from_str(&content).unwrap_or(Value::Null);
    let params: Value = content
        .get("params")
        .and_then(Value::as_str)
        .and_then(|p| serde_json::from_str(p).ok())
        .unwrap_or(Value::Null);
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let href = s(&content, "href");
    let thumb = s(&content, "thumb");
    let kind = match ty.as_str() {
        "chat.photo" => "photo",
        "chat.video.msg" => "video",
        _ => "file",
    };
    // Ảnh: ưu tiên bản HD.
    let url = if kind == "photo" && !s(&params, "hd").is_empty() { s(&params, "hd") } else { href };
    if url.is_empty() || !url.starts_with("http") {
        store.media_record(key, kind, &url, &thumb, "", 0, ts, "skipped", "Không có đường dẫn");
        return None;
    }
    let declared: u64 = params.get("fileSize").and_then(|v| v.as_str().and_then(|s| s.parse().ok()).or(v.as_u64())).unwrap_or(0);
    let max = cfg.max_file_mb * 1024 * 1024;
    if max > 0 && declared > max {
        store.media_record(key, kind, &url, &thumb, "", declared as i64, ts, "skipped", "Vượt giới hạn dung lượng");
        return None;
    }
    let month = chrono::DateTime::from_timestamp_millis(ts)
        .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m").to_string())
        .unwrap_or_else(|| "unknown".into());
    let id = if msg_id.is_empty() || msg_id == "0" { cli.clone() } else { msg_id.clone() };
    let name = match kind {
        "photo" => format!("{ts}_{id}.{}", url_ext(&url, "jpg")),
        "video" => format!("{ts}_{id}.{}", url_ext(&url, "mp4")),
        _ => {
            let title = s(&content, "title");
            let ext = s(&params, "fileExt");
            let title = if title.is_empty() { format!("{id}.{}", if ext.is_empty() { "bin" } else { &ext }) } else { title };
            format!("{ts}_{}", sanitize(&title))
        }
    };
    let rel = format!("{}/{month}/{name}", sanitize(&conv));
    let path = root.join(&rel);
    // Đã có sẵn (vd nhập từ bản sao lưu, hoặc lần trước tải xong nhưng chưa kịp ghi DB).
    if let Ok(meta) = tokio::fs::metadata(&path).await {
        if meta.len() > 0 {
            store.media_record(key, kind, &url, &thumb, &rel, meta.len() as i64, ts, "ok", "");
            return Some((session_id, saved_event(&conv, &msg_id, &cli, kind, &path, &content)));
        }
    }
    let host = url_host(&url);
    if host_is_dead(&host) {
        store.media_record(key, kind, &url, &thumb, "", declared as i64, ts, "failed", "Máy chủ Zalo không phản hồi");
        return None;
    }
    match fetch_to(http, &url, &path, max).await {
        Ok(size) => {
            store.media_record(key, kind, &url, &thumb, &rel, size as i64, ts, "ok", "");
            Some((session_id, saved_event(&conv, &msg_id, &cli, kind, &path, &content)))
        }
        Err((status, err)) => {
            // Lỗi mạng / gateway (502, 504) = cả máy chủ có vấn đề, không phải riêng file này.
            if err.starts_with("Lỗi mạng") || err.contains("HTTP 502") || err.contains("HTTP 504") {
                mark_host_dead(&host);
            }
            tracing::debug!("[media] {kind} {url}: {err}");
            store.media_record(key, kind, &url, &thumb, "", declared as i64, ts, status, &err);
            None
        }
    }
}

const DEAD_HOST_TTL: Duration = Duration::from_secs(15 * 60);

fn dead_hosts() -> &'static Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static M: OnceLock<Mutex<std::collections::HashMap<String, std::time::Instant>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

fn url_host(url: &str) -> String {
    url.split("://").nth(1).unwrap_or("").split(['/', '?', '#']).next().unwrap_or("").to_ascii_lowercase()
}

fn host_is_dead(host: &str) -> bool {
    let mut m = dead_hosts().lock().unwrap();
    match m.get(host) {
        Some(t) if t.elapsed() < DEAD_HOST_TTL => true,
        Some(_) => {
            m.remove(host);
            false
        }
        None => false,
    }
}

fn mark_host_dead(host: &str) {
    if !host.is_empty() {
        dead_hosts().lock().unwrap().insert(host.to_string(), std::time::Instant::now());
    }
}

/// Tải `url` vào `path` (ghi `.part` rồi đổi tên). Err((status, lý do)).
async fn fetch_to(http: &reqwest::Client, url: &str, path: &Path, max: u64) -> Result<u64, (&'static str, String)> {
    let resp = http
        .get(url)
        .timeout(Duration::from_secs(3600))
        .send()
        .await
        .map_err(|e| ("failed", format!("Lỗi mạng: {e}")))?;
    if !resp.status().is_success() {
        return Err(("failed", format!("HTTP {} (link có thể đã hết hạn)", resp.status().as_u16())));
    }
    if max > 0 && resp.content_length().is_some_and(|l| l > max) {
        return Err(("skipped", "Vượt giới hạn dung lượng".into()));
    }
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await.map_err(|e| ("failed", format!("Không tạo được thư mục: {e}")))?;
    }
    let part = path.with_extension(format!(
        "{}.part",
        path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default()
    ));
    let mut file = tokio::fs::File::create(&part).await.map_err(|e| ("failed", format!("Không ghi được file: {e}")))?;
    let mut stream = resp.bytes_stream();
    let mut size: u64 = 0;
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(e) => {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(("failed", format!("Lỗi khi tải: {e}")));
            }
        };
        size += chunk.len() as u64;
        if max > 0 && size > max {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(("skipped", "Vượt giới hạn dung lượng".into()));
        }
        if let Err(e) = file.write_all(&chunk).await {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(("failed", format!("Không ghi được file: {e}")));
        }
    }
    let _ = file.flush().await;
    drop(file);
    if size == 0 {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(("failed", "File rỗng".into()));
    }
    tokio::fs::rename(&part, path).await.map_err(|e| ("failed", format!("Không ghi được file: {e}")))?;
    Ok(size)
}

// ---- trạng thái / cấu hình ------------------------------------------------------------------

pub fn status(store: &Store) -> Value {
    let cfg = config();
    let mut kinds = serde_json::Map::new();
    let (mut files, mut bytes, mut failed, mut skipped) = (0i64, 0i64, 0i64, 0i64);
    for (kind, st, count, size) in store.media_stats() {
        match st.as_str() {
            "ok" => {
                files += count;
                bytes += size;
                let e = kinds.entry(kind).or_insert_with(|| json!({ "count": 0, "bytes": 0 }));
                e["count"] = json!(e["count"].as_i64().unwrap_or(0) + count);
                e["bytes"] = json!(e["bytes"].as_i64().unwrap_or(0) + size);
            }
            "failed" => failed += count,
            _ => skipped += count,
        }
    }
    json!({
        "config": cfg,
        "files": files,
        "bytes": bytes,
        "kinds": kinds,
        "failed": failed,
        "skipped": skipped,
        "pending": store.media_pending(&media_types(&cfg)),
        "job": job(),
        "sevenZip": find_7z().is_some(),
        "lowDisk": LOW_DISK.load(std::sync::atomic::Ordering::SeqCst),
        "freeBytes": free_space(Path::new(&config().dir)),
    })
}

/// Áp dụng thay đổi cấu hình; đổi thư mục → chạy việc chuyển file nền. Err = lý do từ chối.
pub fn update(store: &Store, patch: &Value) -> Result<(), String> {
    if job().running {
        return Err("Đang có tác vụ khác (chuyển thư mục / xuất / nhập) — chờ xong rồi thử lại".into());
    }
    let mut cfg = config();
    if let Some(v) = patch.get("enabled").and_then(Value::as_bool) {
        cfg.enabled = v;
    }
    if let Some(v) = patch.get("includeFiles").and_then(Value::as_bool) {
        cfg.include_files = v;
    }
    if let Some(v) = patch.get("maxFileMb").and_then(Value::as_u64) {
        if v != cfg.max_file_mb {
            cfg.max_file_mb = v;
            store.media_reset_failed(); // giới hạn mới → thử lại các file đã bỏ qua
        }
    }
    let new_dir = patch.get("dir").and_then(Value::as_str).map(str::trim).filter(|d| !d.is_empty());
    let old_dir = PathBuf::from(&cfg.dir);
    let moving = match new_dir {
        Some(d) => {
            let new = PathBuf::from(d);
            if !new.is_absolute() {
                return Err("Đường dẫn thư mục phải là đường dẫn tuyệt đối".into());
            }
            if new != old_dir {
                if new.starts_with(&old_dir) || old_dir.starts_with(&new) {
                    return Err("Thư mục mới không được nằm trong (hoặc chứa) thư mục cũ".into());
                }
                Some(new)
            } else {
                None
            }
        }
        None => None,
    };
    save_config(store, &cfg);
    if let Some(new) = moving {
        start_move(store.clone(), old_dir, new);
    }
    wake().notify_one();
    Ok(())
}

fn begin_job(kind: &str, message: &str) {
    set_job(|j| {
        *j = Job { kind: kind.into(), running: true, message: message.into(), ..Default::default() };
    });
}

fn end_job(message: String, error: bool) {
    set_job(|j| {
        j.running = false;
        j.message = message;
        j.error = error;
    });
    wake().notify_one();
}

/// Mọi file (đệ quy) trong `dir`.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// Chuyển một file: rename, khác ổ đĩa → copy rồi xoá.
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(d) = to.parent() {
        std::fs::create_dir_all(d)?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to)?;
    std::fs::remove_file(from)
}

fn start_move(store: Store, old: PathBuf, new: PathBuf) {
    begin_job("move", "Đang chuyển thư viện sang thư mục mới…");
    tokio::task::spawn_blocking(move || {
        wait_batch_idle();
        let mut files = Vec::new();
        walk(&old, &mut files);
        set_job(|j| j.total = files.len() as u64);
        if let Err(e) = std::fs::create_dir_all(&new) {
            end_job(format!("Không tạo được thư mục mới: {e}"), true);
            return;
        }
        let mut errors = 0;
        for (i, f) in files.iter().enumerate() {
            let Ok(rel) = f.strip_prefix(&old) else { continue };
            if move_file(f, &new.join(rel)).is_err() {
                errors += 1;
            }
            set_job(|j| j.done = i as u64 + 1);
        }
        // Thư mục mới thành thư viện (kể cả khi vài file lỗi: chúng vẫn ở chỗ cũ, báo lại cho người dùng).
        let mut cfg = config();
        cfg.dir = new.to_string_lossy().into_owned();
        save_config(&store, &cfg);
        if errors == 0 {
            remove_empty_dirs(&old);
            end_job(format!("Đã chuyển {} file sang {}", files.len(), new.display()), false);
        } else {
            end_job(format!("Đã chuyển, nhưng {errors} file không chuyển được (vẫn ở {})", old.display()), true);
        }
    });
}

fn remove_empty_dirs(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                remove_empty_dirs(&e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir); // chỉ xoá được khi rỗng
}

// ---- xuất / nhập .7z ---------------------------------------------------------------------------

fn find_7z() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for name in ["7z", "7zz", "7za"] {
        for dir in std::env::split_paths(&path) {
            let p = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Chạy 7z, đọc tiến độ "NN%" (-bsp1) vào job. Err = thông báo lỗi.
fn run_7z(args: &[&std::ffi::OsStr], cwd: &Path) -> Result<(), String> {
    use std::io::Read;
    let exe = find_7z().ok_or("Chưa cài 7-Zip (sudo apt install 7zip hoặc p7zip-full)")?;
    let mut child = std::process::Command::new(exe)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Không chạy được 7z: {e}"))?;
    let mut out = child.stdout.take().unwrap();
    let mut buf = [0u8; 4096];
    let mut tail = String::new();
    while let Ok(n) = out.read(&mut buf) {
        if n == 0 {
            break;
        }
        tail.push_str(&String::from_utf8_lossy(&buf[..n]));
        // Tiến độ dạng "  42% 120 + tên file" — lấy số % cuối cùng.
        if let Some(pct) = tail
            .rsplit(['\r', '\n', '\u{8}'])
            .filter_map(|seg| seg.trim().split('%').next().and_then(|n| n.trim().parse::<u64>().ok()))
            .next()
        {
            set_job(|j| {
                j.total = 100;
                j.done = pct.min(100);
            });
        }
        if tail.len() > 8192 {
            tail = tail[tail.len() - 1024..].to_string();
        }
    }
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        let msg = err.lines().filter(|l| !l.trim().is_empty()).last().unwrap_or("").to_string();
        Err(format!("7z lỗi (mã {}): {msg}", status.code().unwrap_or(-1)))
    }
}

/// `password`: có → kèm lịch sử clipboard, mã hoá bằng khoá sinh từ mật khẩu (xem Store::snapshot_to).
pub fn start_export(store: &Store, out: &str, password: Option<String>) -> Result<(), String> {
    if job().running {
        return Err("Đang có tác vụ khác — chờ xong rồi thử lại".into());
    }
    let out = PathBuf::from(out);
    if !out.is_absolute() {
        return Err("Đường dẫn file xuất phải là đường dẫn tuyệt đối".into());
    }
    let root = root();
    if out.starts_with(&root) {
        return Err("Không thể lưu file xuất vào bên trong thư mục thư viện".into());
    }
    let rows = store.media_ok_rows();
    let store = store.clone();
    begin_job("export", "Đang chụp database…");
    tokio::task::spawn_blocking(move || {
        wait_batch_idle();
        let _ = std::fs::create_dir_all(&root);
        // Database đi kèm (đặt tạm ở gốc thư viện để nén chung, xoá ngay sau khi nén).
        let snapshot = root.join(DB_SNAPSHOT);
        let clips = match store.snapshot_to(&snapshot, password.as_deref()) {
            Ok(n) => n,
            Err(e) => {
                end_job(e, true);
                return;
            }
        };
        set_job(|j| j.message = "Đang nén dữ liệu…".into());
        let manifest = json!({
            "version": 1,
            "app": "Zacord",
            "exportedAt": chrono::Utc::now().timestamp_millis(),
            "files": rows,
        });
        if let Err(e) = std::fs::write(root.join(MANIFEST), serde_json::to_vec(&manifest).unwrap_or_default()) {
            end_job(format!("Không ghi được manifest: {e}"), true);
            return;
        }
        if let Some(d) = out.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::remove_file(&out); // 7z "a" vào file có sẵn sẽ CẬP NHẬT chứ không ghi đè
        // Ảnh/video đã nén sẵn → mức nén thấp (nhanh, gần như không lớn hơn). Bỏ file .part đang tải dở.
        let args: Vec<&std::ffi::OsStr> = vec![
            "a".as_ref(),
            "-t7z".as_ref(),
            "-mx=1".as_ref(),
            "-bsp1".as_ref(),
            "-bso0".as_ref(),
            "-xr!*.part".as_ref(),
            out.as_os_str(),
            ".".as_ref(),
        ];
        let result = run_7z(&args, &root);
        let _ = std::fs::remove_file(&snapshot);
        match result {
            Ok(()) => {
                let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
                let clip_note = if password.is_some() {
                    format!(" + {clips} mục clipboard (bảo vệ bằng mật khẩu)")
                } else {
                    " (không kèm lịch sử clipboard)".to_string()
                };
                end_job(
                    format!(
                        "Đã xuất database + {} ảnh / video / file{clip_note} → {} ({:.1} MB)",
                        rows_len(&manifest),
                        out.display(),
                        size as f64 / 1_048_576.0
                    ),
                    false,
                )
            }
            Err(e) => end_job(e, true),
        }
    });
    Ok(())
}

fn rows_len(manifest: &Value) -> usize {
    manifest["files"].as_array().map(|a| a.len()).unwrap_or(0)
}

/// `password`: mật khẩu sao lưu — mở lịch sử clipboard đi kèm (nếu có). Sai mật khẩu → dừng, CHƯA gộp gì;
/// không nhập mật khẩu → khôi phục mọi thứ trừ lịch sử clipboard.
pub fn start_import(store: &Store, input: &str, password: Option<String>) -> Result<(), String> {
    if job().running {
        return Err("Đang có tác vụ khác — chờ xong rồi thử lại".into());
    }
    let input = PathBuf::from(input);
    if !input.is_file() {
        return Err("Không tìm thấy file .7z".into());
    }
    let store = store.clone();
    let root = root();
    let rt = tokio::runtime::Handle::current();
    begin_job("import", "Đang giải nén…");
    tokio::task::spawn_blocking(move || {
        wait_batch_idle();
        if let Err(e) = std::fs::create_dir_all(&root) {
            end_job(format!("Không tạo được thư mục thư viện: {e}"), true);
            return;
        }
        // 1) Database (nếu bản sao lưu có — bản cũ chỉ có ảnh) → giải nén ra thư mục tạm rồi GỘP.
        let tmp = std::env::temp_dir().join(format!("zacord-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::create_dir_all(&tmp);
        let tmp_arg = format!("-o{}", tmp.display());
        let db_args: Vec<&std::ffi::OsStr> =
            vec!["e".as_ref(), "-y".as_ref(), "-bso0".as_ref(), tmp_arg.as_ref(), input.as_os_str(), DB_SNAPSHOT.as_ref()];
        let mut db_summary = String::new();
        if run_7z(&db_args, &tmp).is_ok() && tmp.join(DB_SNAPSHOT).is_file() {
            let snap = tmp.join(DB_SNAPSHOT);
            // Kiểm tra mật khẩu TRƯỚC khi gộp gì — sai thì người dùng nhập lại mà DB chưa bị đụng tới.
            let clip_count = Store::backup_clipboard_count(&snap);
            let clip_cipher = match (clip_count, password.as_deref()) {
                (Some(_), Some(pw)) => match Store::backup_clipboard_cipher(&snap, pw) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&tmp);
                        end_job(format!("{e} — chưa khôi phục gì. Thử lại với đúng mật khẩu, hoặc để trống để khôi phục mà bỏ qua lịch sử clipboard và Ví QR."), true);
                        return;
                    }
                },
                _ => None,
            };
            set_job(|j| j.message = "Đang gộp tin nhắn…".into());
            match store.merge_from(&snap) {
                Ok(added) => {
                    // Gộp hội thoại 1-1 trùng id (id ngắn của bản sync điện thoại ↔ userId).
                    for uid in store.message_uids() {
                        rt.block_on(store.consolidate_dm_ids(&uid));
                    }
                    let n = |k: &str| added[k].as_i64().unwrap_or(0);
                    let clip_note = match (&clip_cipher, clip_count) {
                        (Some(c), _) => match store.restore_clipboard_from(&snap, c) {
                            Ok(k) => format!("{k} mục clipboard, "),
                            Err(e) => format!("lịch sử clipboard lỗi ({e}), "),
                        },
                        (None, Some(k)) if k > 0 => format!("bỏ qua {k} mục clipboard (cần mật khẩu), "),
                        _ => String::new(),
                    };
                    let wallet = n("bank_accounts")
                        + clip_cipher.as_ref().map_or(0, |c| match store.restore_wallet_from(&snap, c) {
                            Ok(k) => k as i64,
                            Err(e) => {
                                tracing::error!("Khôi phục Ví QR lỗi: {e}");
                                0
                            }
                        });
                    let locked = if clip_cipher.is_none() { Store::backup_wallet_count(&snap) } else { 0 };
                    let clip_note = if locked > 0 { format!("{clip_note}bỏ qua {locked} mục Ví QR (cần mật khẩu), ") } else { clip_note };
                    db_summary = format!(
                        "{} tin nhắn mới, {} liên hệ / hồ sơ, {} nhóm, {} tài khoản Ví QR, {clip_note}",
                        n("messages"),
                        n("contacts") + n("profiles"),
                        n("groups"),
                        wallet
                    );
                }
                Err(e) => {
                    let _ = std::fs::remove_dir_all(&tmp);
                    end_job(e, true);
                    return;
                }
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
        // 2) Ảnh / video / file → thư mục thư viện (-aos: file đã có thì giữ nguyên, không ghi đè).
        set_job(|j| j.message = "Đang giải nén ảnh / video / file…".into());
        let out_arg = format!("-o{}", root.display());
        let exclude = format!("-x!{DB_SNAPSHOT}");
        let args: Vec<&std::ffi::OsStr> = vec![
            "x".as_ref(),
            "-y".as_ref(),
            "-aos".as_ref(),
            "-bsp1".as_ref(),
            "-bso0".as_ref(),
            exclude.as_ref(),
            out_arg.as_ref(),
            input.as_os_str(),
        ];
        if let Err(e) = run_7z(&args, &root) {
            end_job(e, true);
            return;
        }
        let manifest: Value = std::fs::read(root.join(MANIFEST))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        let mut restored = 0;
        for r in manifest["files"].as_array().into_iter().flatten() {
            let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            let rel = s("relPath");
            if rel.is_empty() || !root.join(&rel).is_file() {
                continue;
            }
            store.media_record(
                (&s("uid"), &s("convId"), &s("msgId"), &s("cliMsgId")),
                &s("kind"),
                &s("url"),
                &s("thumb"),
                &rel,
                r.get("size").and_then(Value::as_i64).unwrap_or(0),
                r.get("ts").and_then(Value::as_i64).unwrap_or(0),
                "ok",
                "",
            );
            restored += 1;
        }
        if manifest.is_null() && db_summary.is_empty() {
            end_job("Đã giải nén, nhưng đây không phải bản sao lưu của Zacord".into(), true);
        } else {
            end_job(format!("Đã khôi phục: {db_summary}{restored} ảnh / video / file"), false);
        }
        // Tin mới gộp vào có thể có ảnh chưa tải → worker xét luôn.
        wake().notify_one();
    });
    Ok(())
}

pub fn retry_failed(store: &Store) {
    dead_hosts().lock().unwrap().clear();
    store.media_reset_failed();
    wake().notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_host_extracts_and_dead_hosts_expire() {
        assert_eq!(url_host("https://F63-zpg-r.zdn.vn/abc/x.jpg?a=1"), "f63-zpg-r.zdn.vn");
        assert_eq!(url_host("bad"), "");
        mark_host_dead("dead.example");
        assert!(host_is_dead("dead.example"));
        assert!(!host_is_dead("alive.example"));
    }

    #[test]
    fn names() {
        assert_eq!(url_ext("https://a.b/c/d.JPG?x=1", "bin"), "jpg");
        assert_eq!(url_ext("https://a.b/c/2aOboRDz7uSpdzC8", "mp4"), "mp4");
        assert_eq!(sanitize("a/b:c?.pdf"), "a_b_c_.pdf");
        assert_eq!(sanitize("..hidden"), "hidden");
    }
}
