//! `zca-server` — Rust port of the `zalo-personal` Node app (axum + tokio).
//!
//! Combines the two JS entrypoints (`index.js` + `server.js`): routes, storage bootstrap,
//! auto-reconnect, the credential-refresh job, and graceful SIGINT/SIGTERM shutdown.
//!
//! Unlike the original, there is no MongoDB and no Kafka: all state (credentials + every
//! message, realtime and synced) is persisted to a single SQLite database.

mod config;
mod error;
mod models;
mod routes;
mod services;
mod session;
mod util;

use std::sync::Arc;

use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tokio::signal;
use tokio::sync::RwLock;
use tokio::time::{interval, Duration};

use config::Config;
use services::store::Store;
use session::{auto_reconnect_all_sessions, credentials_from_context, AppState};

#[tokio::main]
async fn main() {
    // .env (best-effort) + tracing (console.log → tracing).
    let _ = dotenvy::dotenv();
    // Log ra console như cũ + GHI THÊM vào file `<thư mục db>/logs/zca-server.log` (lần chạy trước giữ ở
    // `.log.1`) để app xuất "debug dump" (Cài đặt → Debug) gửi đi debug ở máy khác.
    init_logging();

    let config = Config::from_env();

    // Snowflake domain is derived from the port (as in snowflake.js at import time).
    util::snowflake::init_domain(&config.port.to_string());

    // Open the SQLite database (creates the file + schema). Fatal on failure, like connectDB.
    let store = Store::connect(&config).await.unwrap_or_else(|e| {
        tracing::error!("Error: {e}");
        std::process::exit(1);
    });

    let port = config.port;
    let domain = config.domain.clone();
    let refresh_minutes = config.credential_refresh_interval_minutes;

    let state = Arc::new(AppState {
        config,
        sessions: RwLock::new(Default::default()),
        store,
        realtime: services::realtime::channel(),
        backfill: Default::default(),
    });

    // Giữ cổng TRƯỚC khi đăng nhập lại các phiên: cổng đã có server khác giữ → thoát ngay, không mở
    // websocket Zalo thứ hai (hai server cùng phiên sẽ đá nhau liên tục: "Another connection is opened").
    // Mặc định CHỈ nghe trên loopback: API đọc/gửi tin nhắn không có xác thực nên không được lộ ra
    // mạng LAN. Cần truy cập từ máy khác (dev) thì đặt ZCA_HOST=0.0.0.0 — tự chịu rủi ro.
    let host: std::net::IpAddr = std::env::var("ZCA_HOST")
        .ok()
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse().ok())
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    let loopback_only = host.is_loopback();
    if !loopback_only {
        tracing::warn!("ZCA_HOST={host}: API KHÔNG có xác thực đang mở ra mạng — chỉ dùng khi dev");
    }
    let addr = std::net::SocketAddr::new(host, port);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("Error starting server: {e}");
            std::process::exit(1);
        }
    };

    // Auto-reconnect saved sessions (fire-and-forget, like the JS `startServer`).
    // ZCA_NO_AUTO_RECONNECT=1 bỏ qua (dùng khi chạy instance phụ để test một API, tránh mở
    // song song websocket cho mọi phiên).
    if std::env::var("ZCA_NO_AUTO_RECONNECT").map(|v| v != "1").unwrap_or(true) {
        let state = state.clone();
        tokio::spawn(async move {
            auto_reconnect_all_sessions(state).await;
        });
    }

    // Gửi tin nhắn hẹn giờ khi đến hạn.
    services::scheduler::spawn(state.clone(), port);
    services::media_library::spawn(state.clone());

    // Periodic credential refresh job (utils.js startCredentialRefreshJob).
    {
        let state = state.clone();
        tokio::spawn(async move {
            run_credential_refresh_job(state, refresh_minutes).await;
        });
    }

    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/debug/logs", get(debug_logs))
        .route("/media-library", get(routes::media::status).patch(routes::media::update))
        .route("/media-library/export", axum::routing::post(routes::media::export))
        .route("/media-library/import", axum::routing::post(routes::media::import))
        .route("/media-library/retry", axum::routing::post(routes::media::retry))
        .route("/clipboard", get(routes::clipboard::list))
        .route("/clipboard/add", axum::routing::post(routes::clipboard::add))
        .route("/clipboard/pin", axum::routing::post(routes::clipboard::pin))
        .route("/clipboard/remove", axum::routing::post(routes::clipboard::remove))
        .route("/clipboard/clear", axum::routing::post(routes::clipboard::clear))
        .route("/clipboard/purge", axum::routing::post(routes::clipboard::purge))
        .route("/wallet", get(routes::wallet::list).post(routes::wallet::save))
        .route("/wallet/:id", axum::routing::delete(routes::wallet::remove))
        .nest("/session", routes::session::router())
        .with_state(state.clone());
    let app = app.layer(axum::middleware::from_fn(require_token));
    let app = if loopback_only {
        app.layer(axum::middleware::from_fn(local_only))
    } else {
        app
    };


    tracing::info!("!Server is running on port {port}");
    tracing::info!("Domain: {domain}");

    let server = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal());

    if let Err(e) = server.await {
        tracing::error!("Server error: {e}");
    }

    // Graceful shutdown (server.js SIGINT/SIGTERM). SQLite flushes on drop.
    tracing::info!("Shutting down server...");
    let _ = &state;
    // Thoát hẳn: các task nền (websocket Zalo, job làm mới credential) không tự dừng → nếu chỉ return,
    // runtime chờ mãi, tiến trình "đã tắt" vẫn giữ kết nối Zalo và tranh phiên với server mới.
    std::process::exit(0);
}

/// Chặn trang web gọi vào API cục bộ (server chỉ phục vụ app Zacord trên cùng máy):
/// - `Host` phải là loopback → chống DNS rebinding (tên miền lạ trỏ về 127.0.0.1 để đọc dữ liệu).
/// - Có `Origin` (trình duyệt luôn gửi với fetch/POST cross-site) thì cũng phải là loopback → chống
///   CSRF. App Zacord gọi bằng HTTP client thường, không gửi `Origin`.
async fn local_only(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{header, StatusCode};
    use axum::response::IntoResponse;
    fn is_local_host(h: &str) -> bool {
        let h = h.trim().to_ascii_lowercase();
        let name = if let Some(rest) = h.strip_prefix('[') {
            rest.split(']').next().unwrap_or("")
        } else {
            h.rsplit_once(':').map(|(n, _)| n).unwrap_or(&h)
        };
        matches!(name, "127.0.0.1" | "localhost" | "::1")
    }
    let headers = req.headers();
    let host_ok = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(is_local_host)
        .unwrap_or(true); // HTTP/1.0 không có Host — kết nối vẫn chỉ đến từ loopback
    let origin_ok = match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(o) => o
            .split_once("://")
            .map(|(_, rest)| is_local_host(rest.split('/').next().unwrap_or("")))
            .unwrap_or(false),
    };
    if host_ok && origin_ok {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, Json(json!({ "success": false, "error": "Forbidden" }))).into_response()
    }
}

/// Mọi request (trừ `/healthz`) phải mang mã của Zacord (header `X-Zacord-Token`, sinh từ khoá chính trong kho khoá của
/// hệ điều hành) — chương trình khác trên máy, kể cả của người dùng khác, không gọi được API đọc / gửi tin.
async fn require_token(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let token = TOKEN.get_or_init(|| zacord_keystore::get().map(|k| k.api_token()).unwrap_or_default());
    let sent = req.headers().get("x-zacord-token").and_then(|v| v.to_str().ok()).unwrap_or("");
    if req.uri().path() == "/healthz" || (!token.is_empty() && zacord_keystore::same_token(sent.trim(), token)) {
        next.run(req).await
    } else {
        (StatusCode::UNAUTHORIZED, Json(json!({ "success": false, "error": "Chỉ ứng dụng Zacord được gọi máy chủ này." }))).into_response()
    }
}

/// Đường dẫn file log của server (đặt lúc khởi động).
static LOG_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Thư mục log: cạnh file SQLite (`SQLITE_PATH`/`DATABASE_PATH`, mặc định ./data) → `logs/`.
fn log_dir() -> std::path::PathBuf {
    let db = std::env::var("SQLITE_PATH")
        .or_else(|_| std::env::var("DATABASE_PATH"))
        .unwrap_or_else(|_| "./data/zca.db".to_string());
    std::path::Path::new(&db).parent().map(|p| p.join("logs")).unwrap_or_else(|| "logs".into())
}

fn init_logging() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let dir = log_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("zca-server.log");
    let _ = std::fs::rename(&path, dir.join("zca-server.log.1"));
    let file = std::fs::File::create(&path).ok();
    let file_layer = file.map(|f| {
        let _ = LOG_PATH.set(std::fs::canonicalize(&path).unwrap_or(path.clone()));
        tracing_subscriber::fmt::layer().with_ansi(false).with_writer(std::sync::Mutex::new(f))
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(file_layer)
        .init();
}

/// Đọc tối đa `max` byte CUỐI của file (log dài thì chỉ lấy phần mới nhất).
fn read_tail(path: &std::path::Path, max: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(max);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    Some(if start > 0 { format!("…(bỏ {start} byte đầu)…\n{text}") } else { text })
}

/// `GET /debug/logs` — log server (lần chạy trước + hiện tại, mỗi phần tối đa 16 MB) dạng text, cho
/// tính năng xuất debug dump của app. Chỉ đọc file log của chính server.
async fn debug_logs() -> axum::response::Response {
    use axum::response::IntoResponse;
    const MAX: u64 = 16 * 1024 * 1024;
    let Some(path) = LOG_PATH.get() else {
        return (axum::http::StatusCode::NOT_FOUND, "server chưa ghi log ra file").into_response();
    };
    let mut out = String::new();
    let prev = path.with_extension("log.1");
    for (label, p) in [("LẦN CHẠY TRƯỚC", &prev), ("LẦN CHẠY HIỆN TẠI", path)] {
        out.push_str(&format!("----- zca-server: {label} ({}) -----\n", p.display()));
        out.push_str(&read_tail(p, MAX).unwrap_or_else(|| "(không có)\n".to_string()));
        out.push('\n');
    }
    ([(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")], out).into_response()
}

/// `/healthz` — identical body to the JS health check.
async fn healthz() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "message": "Server is running",
        "version": "1.1.0",
    }))
}

/// `startCredentialRefreshJob` — periodically snapshot rotated cookies of live sessions.
async fn run_credential_refresh_job(state: Arc<AppState>, interval_minutes: u64) {
    let mut ticker = interval(Duration::from_secs(interval_minutes.max(1) * 60));
    tracing::info!("Credential refresh job started, interval: {interval_minutes} minute(s)");
    ticker.tick().await; // consume the immediate first tick

    loop {
        ticker.tick().await;

        let sessions: Vec<(String, Arc<session::Session>)> = {
            let guard = state.sessions.read().await;
            guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        if sessions.is_empty() {
            continue;
        }
        tracing::info!("Refreshing credentials for {} active session(s)...", sessions.len());

        for (session_id, session) in sessions {
            let ctx = session.api.get_context();
            if ctx.cookie.is_empty() {
                continue;
            }
            let creds = credentials_from_context(&session.api);
            state.store.save_credentials(&session_id, &creds).await;
            tracing::info!("[Session {session_id}] Credentials refreshed successfully");
        }
    }
}

/// Resolve on SIGINT or SIGTERM (server.js handled both).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = signal::unix::signal(signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    // Graceful shutdown của axum chờ MỌI kết nối đóng — luồng SSE `/events` của app không bao giờ tự
    // đóng → tiến trình treo, đã nhả cổng nhưng vẫn giữ websocket Zalo, rồi tranh phiên với server mới
    // ("Another connection is opened" liên tục). Cho 1,5 giây để trả nốt request rồi thoát hẳn.
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        tracing::info!("Shutdown: thoát (còn kết nối SSE mở)");
        std::process::exit(0);
    });
}
