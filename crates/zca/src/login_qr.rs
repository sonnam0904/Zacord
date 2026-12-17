//! QR login — port of `src/apis/loginQR.ts`.
//!
//! Differences from the JS version, which are behavioural not protocol-level:
//!   - The interactive `retry`/`abort` actions become an internal retry loop bounded by
//!     `MAX_QR_ATTEMPTS`; each new QR emits [`QrEvent::QrCodeGenerated`].
//!   - Events are delivered through a [`QrCallback`] (used by the server's SSE `register` flow).

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::context::Context;
use crate::errors::{Result, ZaloApiError};
use crate::http::{self, RequestOptions};

const QR_EXPIRE_MS: u64 = 100_000;
const MAX_QR_ATTEMPTS: usize = 5;

/// Events emitted during a QR login (mirrors `LoginQRCallbackEventType`).
#[derive(Debug, Clone)]
pub enum QrEvent {
    QrCodeGenerated { code: String, image: String, token: String, options: Value },
    QrCodeExpired,
    QrCodeScanned { avatar: String, display_name: String },
    QrCodeDeclined { code: String },
    GotLoginInfo { cookie: Vec<Value>, imei: String, user_agent: String },
}

/// Callback for [`login_qr`] events.
pub type QrCallback = Arc<dyn Fn(QrEvent) + Send + Sync>;

/// Result of a successful QR login — the cookie jar contents + the account display info.
pub struct QrResult {
    pub cookies: Vec<Value>,
    pub user_info: Value,
}

/// Fetch "flavour" — selects the exact `accept` + `sec-fetch-*` headers a real browser sends,
/// matching `loginQR.ts` per request. Sending the full browser header set matters: without it,
/// Zalo's anti-fraud treats the login as an untrusted client and returns `require_confirm_pwd`.
#[derive(Clone, Copy)]
enum Fetch {
    /// XHR to the same origin (POST logininfo/verify/generate/scan/confirm).
    Xhr,
    /// Top-level navigation, cross-site (loadLoginPage: chat.zalo.me → id.zalo.me).
    DocSameSite,
    /// Top-level navigation, same-origin (checkSession on id.zalo.me).
    DocSameOrigin,
    /// XHR cross-site (userinfo on jr.chat.zalo.me, Referer chat.zalo.me).
    EmptySameSite,
}

const SEC_CH_UA: &str = "\"Chromium\";v=\"130\", \"Google Chrome\";v=\"130\", \"Not?A_Brand\";v=\"99\"";
const ACCEPT_LANG: &str = "vi-VN,vi;q=0.9,fr-FR;q=0.8,fr;q=0.7,en-US;q=0.6,en;q=0.5";
const ACCEPT_DOC: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";

/// Build the browser header set for a given fetch flavour (ported from `loginQR.ts`).
fn browser_headers(f: Fetch, referer: &str) -> Vec<(String, String)> {
    let mut h: Vec<(String, String)> = vec![
        ("accept-language".into(), ACCEPT_LANG.into()),
        ("sec-ch-ua".into(), SEC_CH_UA.into()),
        ("sec-ch-ua-mobile".into(), "?0".into()),
        ("sec-ch-ua-platform".into(), "\"Windows\"".into()),
        ("Referer".into(), referer.into()),
        ("Referrer-Policy".into(), "strict-origin-when-cross-origin".into()),
    ];
    match f {
        Fetch::Xhr => {
            h.push(("accept".into(), "*/*".into()));
            h.push(("priority".into(), "u=1, i".into()));
            h.push(("sec-fetch-dest".into(), "empty".into()));
            h.push(("sec-fetch-mode".into(), "cors".into()));
            h.push(("sec-fetch-site".into(), "same-origin".into()));
        }
        Fetch::DocSameSite | Fetch::DocSameOrigin => {
            h.push(("accept".into(), ACCEPT_DOC.into()));
            h.push(("cache-control".into(), "max-age=0".into()));
            h.push(("priority".into(), "u=0, i".into()));
            h.push(("sec-fetch-dest".into(), "document".into()));
            h.push(("sec-fetch-mode".into(), "navigate".into()));
            h.push((
                "sec-fetch-site".into(),
                if matches!(f, Fetch::DocSameOrigin) { "same-origin" } else { "same-site" }.into(),
            ));
            h.push(("sec-fetch-user".into(), "?1".into()));
            h.push(("upgrade-insecure-requests".into(), "1".into()));
        }
        Fetch::EmptySameSite => {
            h.push(("accept".into(), "*/*".into()));
            h.push(("priority".into(), "u=1, i".into()));
            h.push(("sec-fetch-dest".into(), "empty".into()));
            h.push(("sec-fetch-mode".into(), "cors".into()));
            h.push(("sec-fetch-site".into(), "same-site".into()));
        }
    }
    h
}

/// POST an `application/x-www-form-urlencoded` form with the full browser header set.
async fn post_form(ctx: &Context, url: &str, form: &[(&str, String)], referer: &str) -> Result<Value> {
    let mut opts = RequestOptions::post_form(form);
    opts.headers = browser_headers(Fetch::Xhr, referer);
    let resp = http::request(ctx, url, opts, false).await?;
    Ok(resp.json().await.unwrap_or(Value::Null))
}

/// GET returning text (login page / checksession), with the given fetch flavour.
async fn get_text(ctx: &Context, url: &str, f: Fetch, referer: &str) -> Result<String> {
    let mut opts = RequestOptions::get();
    opts.headers = browser_headers(f, referer);
    let resp = http::request(ctx, url, opts, false).await?;
    Ok(resp.text().await.unwrap_or_default())
}

/// GET returning JSON (userinfo), with the given fetch flavour.
async fn get_json(ctx: &Context, url: &str, f: Fetch, referer: &str) -> Result<Value> {
    let mut opts = RequestOptions::get();
    opts.headers = browser_headers(f, referer);
    let resp = http::request(ctx, url, opts, false).await?;
    Ok(resp.json().await.unwrap_or(Value::Null))
}

/// `loadLoginPage` — fetch the account page and extract the login version from the
/// `stc-zlogin.zdn.vn/main-<ver>.js` script URL.
async fn load_login_version(ctx: &Context) -> Result<String> {
    let html = get_text(
        ctx,
        "https://id.zalo.me/account?continue=https%3A%2F%2Fchat.zalo.me%2F",
        Fetch::DocSameSite,
        "https://chat.zalo.me/",
    )
    .await?;
    extract_login_version(&html)
        .ok_or_else(|| ZaloApiError::new("Cannot get API login version").into())
}

/// Parse `https://stc-zlogin.zdn.vn/main-<digits.and.dots>.js` → version.
fn extract_login_version(html: &str) -> Option<String> {
    let marker = "stc-zlogin.zdn.vn/main-";
    let start = html.find(marker)? + marker.len();
    let rest = &html[start..];
    let end = rest.find(".js")?;
    let ver: String = rest[..end]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if ver.is_empty() {
        None
    } else {
        Some(ver)
    }
}

/// The full QR login. `ctx.user_agent` must already be set by the caller.
pub async fn login_qr(
    ctx: &Context,
    _user_agent: &str,
    _language: &str,
    qr_path: Option<&str>,
    on_event: &QrCallback,
) -> Result<QrResult> {
    let version = load_login_version(ctx).await?;
    tracing::info!("Got login version: {version}");

    let ref_pc = "https://id.zalo.me/account?continue=https%3A%2F%2Fzalo.me%2Fpc";
    let ref_chat = "https://id.zalo.me/account?continue=https%3A%2F%2Fchat.zalo.me%2F";

    for attempt in 0..MAX_QR_ATTEMPTS {
        // Priming calls.
        let _ = post_form(
            ctx,
            "https://id.zalo.me/account/logininfo",
            &[("continue", "https://zalo.me/pc".into()), ("v", version.clone())],
            ref_pc,
        )
        .await;
        let _ = post_form(
            ctx,
            "https://id.zalo.me/account/verify-client",
            &[
                ("type", "device".into()),
                ("continue", "https://zalo.me/pc".into()),
                ("v", version.clone()),
            ],
            ref_pc,
        )
        .await;

        // Generate the QR.
        let gen = post_form(
            ctx,
            "https://id.zalo.me/account/authen/qr/generate",
            &[("continue", "https://zalo.me/pc".into()), ("v", version.clone())],
            ref_pc,
        )
        .await?;
        let data = gen.get("data").cloned().unwrap_or(Value::Null);
        if data.is_null() {
            return Err(ZaloApiError::new("Unable to generate QRCode").into());
        }

        let code = data.get("code").and_then(|c| c.as_str()).unwrap_or_default().to_string();
        let image_raw = data.get("image").and_then(|c| c.as_str()).unwrap_or_default();
        let image = image_raw.trim_start_matches("data:image/png;base64,").to_string();
        let token = data.get("token").and_then(|c| c.as_str()).unwrap_or_default().to_string();
        let options = data.get("options").cloned().unwrap_or(Value::Null);

        on_event(QrEvent::QrCodeGenerated {
            code: code.clone(),
            image: image.clone(),
            token,
            options,
        });
        if let Some(path) = qr_path {
            if let Ok(bytes) = base64_decode(&image) {
                let _ = std::fs::write(path, bytes);
                tracing::info!("Scan the QR code at '{path}' to proceed with login");
            }
        }

        // Scan + confirm, bounded by the QR expiry.
        let outcome = tokio::time::timeout(
            Duration::from_millis(QR_EXPIRE_MS),
            scan_and_confirm(ctx, &version, &code, ref_chat, on_event),
        )
        .await;

        match outcome {
            Err(_) => {
                // Expired.
                on_event(QrEvent::QrCodeExpired);
                tracing::info!("QR expired, retrying ({}/{MAX_QR_ATTEMPTS})", attempt + 1);
                continue;
            }
            Ok(Err(e)) => return Err(e),
            Ok(Ok(None)) => continue, // declined-with-retry or transient
            Ok(Ok(Some(user_info))) => {
                let cookies = ctx.cookie.to_json_array();
                return Ok(QrResult { cookies, user_info });
            }
        }
    }

    Err(ZaloApiError::new("QR login failed after maximum attempts").into())
}

/// Wait for scan then confirm; returns `Some(user_info)` on success, `None` to retry, `Err` on fail.
async fn scan_and_confirm(
    ctx: &Context,
    version: &str,
    code: &str,
    referer: &str,
    on_event: &QrCallback,
) -> Result<Option<Value>> {
    // waiting-scan (polls while error_code == 8).
    let scan = poll_form(
        ctx,
        "https://id.zalo.me/account/authen/qr/waiting-scan",
        &[
            ("code", code.to_string()),
            ("continue", "https://chat.zalo.me/".into()),
            ("v", version.to_string()),
        ],
        referer,
    )
    .await?;
    let scan_data = scan.get("data").cloned().unwrap_or(Value::Null);
    if scan_data.is_null() {
        return Err(ZaloApiError::new("Cannot get scan result").into());
    }
    on_event(QrEvent::QrCodeScanned {
        avatar: scan_data.get("avatar").and_then(|v| v.as_str()).unwrap_or_default().into(),
        display_name: scan_data.get("display_name").and_then(|v| v.as_str()).unwrap_or_default().into(),
    });

    // waiting-confirm.
    let confirm = poll_form(
        ctx,
        "https://id.zalo.me/account/authen/qr/waiting-confirm",
        &[
            ("code", code.to_string()),
            ("gToken", String::new()),
            ("gAction", "CONFIRM_QR".into()),
            ("continue", "https://chat.zalo.me/".into()),
            ("v", version.to_string()),
        ],
        referer,
    )
    .await?;
    let err_code = confirm.get("error_code").and_then(|c| c.as_i64()).unwrap_or(0);
    if err_code == -13 {
        on_event(QrEvent::QrCodeDeclined { code: code.to_string() });
        return Ok(None);
    } else if err_code != 0 {
        return Err(ZaloApiError::new(format!("QR confirm error: {err_code}")).into());
    }

    // checkSession — the redirect chain that hands the id.zalo.me auth over to a chat session
    // (sets the session cookies). Log a short preview to confirm it returned HTML, not an error.
    let cs = get_text(
        ctx,
        "https://id.zalo.me/account/checksession?continue=https%3A%2F%2Fchat.zalo.me%2Findex.html",
        Fetch::DocSameOrigin,
        referer,
    )
    .await
    .unwrap_or_default();
    tracing::debug!("QR checkSession len={} preview={:?}", cs.len(), &cs.chars().take(120).collect::<String>());

    // userinfo — the final gate. `logged` must be true.
    let user_info = get_json(
        ctx,
        "https://jr.chat.zalo.me/jr/userinfo",
        Fetch::EmptySameSite,
        "https://chat.zalo.me/",
    )
    .await?;
    let cookie_after = ctx.cookie.cookie_header_for_host("chat.zalo.me");
    tracing::info!(
        "QR userinfo: {} | chat.zalo.me cookies: has_zpsid={} has_zpw_sek={} len={}",
        user_info,
        cookie_after.contains("zpsid"),
        cookie_after.contains("zpw_sek"),
        cookie_after.len(),
    );
    let data = user_info.get("data").cloned().unwrap_or(Value::Null);
    if data.get("logged").and_then(|l| l.as_bool()) != Some(true) {
        // Zalo security gate: the account requires a password confirmation for this (new) device.
        // The unofficial QR flow can't complete that headlessly — surface a clear, actionable error.
        if data.get("require_confirm_pwd").and_then(|v| v.as_bool()) == Some(true) {
            return Err(ZaloApiError::new(
                "Zalo yêu cầu xác nhận mật khẩu cho thiết bị này (require_confirm_pwd). \
                 Hãy tắt 'Bảo mật 2 lớp'/'Xác thực đăng nhập thiết bị lạ' trong app Zalo \
                 (Cài đặt → Tài khoản và bảo mật), hoặc đăng nhập một lần bằng thiết bị tin cậy, rồi thử lại.",
            )
            .into());
        }
        return Err(ZaloApiError::new("Can't login").into());
    }
    Ok(Some(data.get("info").cloned().unwrap_or(Value::Null)))
}

/// POST that re-polls while `error_code == 8` (the "keep waiting" code).
async fn poll_form(ctx: &Context, url: &str, form: &[(&str, String)], referer: &str) -> Result<Value> {
    loop {
        let resp = post_form(ctx, url, form, referer).await?;
        if resp.get("error_code").and_then(|c| c.as_i64()) == Some(8) {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        return Ok(resp);
    }
}

fn base64_decode(s: &str) -> std::result::Result<Vec<u8>, base64::DecodeError> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    STANDARD.decode(s)
}
