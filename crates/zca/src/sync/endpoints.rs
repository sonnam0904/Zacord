//! REST control plane for message sync — port of `src/sync/endpoints.ts`.
//!
//! All endpoints live on the file/transfer domain (`ctx.service_url("file")`) and follow the
//! standard zca pattern: `GET <serviceURL>?params=encodeAES(JSON.stringify(payload))&zpw_ver=..`.
//! Verified from compact-app-pc.*.js (static API class @~26550900).

use reqwest::Method;
use serde_json::{json, Value};

use crate::context::Context;
use crate::crypto;
use crate::errors::{Error, Result, ZaloApiError};
use crate::http::{self, make_url, RequestOptions};
use crate::sync::types::{BackupFormat, BackupMsgInfo, PullMobileMsgPayload, RequestSyncData, RequestSyncResult};

/// User-Agent của Zalo PC thật. BẮT BUỘC cho luồng đồng bộ tin từ điện thoại: phiên đăng nhập
/// qua QR trình duyệt dùng UA trình duyệt sẽ bị server từ chối (zpw_sek 600 / trans-bin 400).
/// Zalo gate luồng này theo client PC.
pub const ZALO_PC_UA: &str = "ZaloPC-linux-24v681";

/// The file/transfer service base (`api.zpwServiceMap.file[0]`).
fn file_base(ctx: &Context) -> Result<String> {
    ctx.service_url("file")
        .ok_or_else(|| Error::msg("zpwServiceMap.file[0] missing"))
}

/// AES-encrypt a JSON payload into the `params` query string (`utils.encodeAES`).
fn encode_params(ctx: &Context, payload: &Value) -> Result<String> {
    crypto::encode_aes(ctx.secret_key(), payload.to_string().as_bytes())
        .ok_or_else(|| Error::Api(ZaloApiError::new("Failed to encrypt params")))
}

/// Lenient port of `handleZaloResponse` + `resolveResponse`: validate the outer envelope,
/// AES-decrypt `data` when it is a string, validate the inner envelope, return the inner `data`.
///
/// Unlike [`http::resolve_response`], this tolerates a null/non-string `data` (the success case for
/// `pull_mobile_msg`, whose result is delivered asynchronously over the websocket).
async fn resolve_zalo(ctx: &Context, resp: reqwest::Response) -> Result<Value> {
    if !resp.status().is_success() {
        return Err(Error::Api(ZaloApiError::new(format!(
            "Request failed with status code {}",
            resp.status().as_u16()
        ))));
    }
    let outer: Value = resp.json().await?;
    let err_code = outer.get("error_code").and_then(Value::as_i64).unwrap_or(0);
    if err_code != 0 {
        let msg = outer.get("error_message").and_then(Value::as_str).unwrap_or("").to_string();
        return Err(Error::Api(ZaloApiError::with_code(msg, err_code)));
    }
    let data = outer.get("data").cloned().unwrap_or(Value::Null);

    // Non-encrypted responses carry the payload at the top level already.
    let inner = match data.as_str() {
        Some(cipher) => {
            let dec = crypto::decode_aes(ctx.secret_key(), cipher)
                .ok_or_else(|| ZaloApiError::new("Failed to decrypt response data"))?;
            serde_json::from_str::<Value>(&dec)?
        }
        None => return Ok(data),
    };

    let inner_code = inner.get("error_code").and_then(Value::as_i64).unwrap_or(0);
    if inner_code != 0 {
        let msg = inner.get("error_message").and_then(Value::as_str).unwrap_or("").to_string();
        return Err(Error::Api(ZaloApiError::with_code(msg, inner_code)));
    }
    Ok(inner.get("data").cloned().unwrap_or(Value::Null))
}

/// (TRIGGER THẬT) Yêu cầu điện thoại tạo backup + đồng bộ — làm mobile hiện prompt "Xác nhận đồng bộ".
///
/// `GET {file}/api/message/pull_mobile_msg` (command 12000). `imei` lấy từ ctx. Kết quả xác nhận
/// về bất đồng bộ qua control push trên WebSocket (listener `sync_event`), KHÔNG trong response HTTP.
pub async fn pull_mobile_msg(ctx: &Context, p: &PullMobileMsgPayload) -> Result<Value> {
    let service = format!("{}/api/message/pull_mobile_msg", file_base(ctx)?);
    let payload = json!({
        "pc_name": p.pc_name,
        "public_key": p.public_key,
        "from_seq_id": p.from_seq_id,
        "is_retry": p.is_retry,
        "min_seq_id": p.min_seq_id,
        "temp_key": p.temp_key,
        "imei": ctx.imei,
    });
    let enc = encode_params(ctx, &payload)?;
    let url = make_url(ctx, &service, &[("params", enc)], true)?;

    // Diagnostic for the zpw_sek(600) class of failures: which host are we hitting, and does the
    // cookie jar actually carry the session cookies (zpw_sek / zpsid) for that host?
    if let Ok(parsed) = url::Url::parse(&url) {
        if let Some(host) = parsed.host_str() {
            let cookie = ctx.cookie.cookie_header_for_host(host);
            tracing::debug!(
                "pull_mobile_msg host={host} has_zpw_sek={} has_zpsid={} cookie_len={}",
                cookie.contains("zpw_sek"),
                cookie.contains("zpsid"),
                cookie.len()
            );
        }
    }

    let resp = http::request(ctx, &url, RequestOptions::get(), false).await?;
    resolve_zalo(ctx, resp).await
}

/// (legacy, uncalled/404) Ask the phone to create + upload a backup via `transfer-sync-v2/request-sync`.
pub async fn request_sync_message(
    ctx: &Context,
    req_id: &str,
    data: &RequestSyncData,
) -> Result<RequestSyncResult> {
    let service = format!("{}/api/transfer-sync-v2/request-sync", file_base(ctx)?);

    // Inner `data` object, imei defaulted from ctx, JSON-stringified.
    let mut inner = serde_json::to_value(data)?;
    if inner.get("imei").and_then(Value::as_str).map(|s| s.is_empty()).unwrap_or(true) {
        inner["imei"] = Value::String(ctx.imei.clone());
    }
    let payload = json!({
        "reqId": req_id,
        "data": inner.to_string(),
    });
    let enc = encode_params(ctx, &payload)?;
    let url = make_url(ctx, &service, &[("params", enc)], true)?;
    let resp = http::request(ctx, &url, RequestOptions::get(), false).await?;
    let raw = resolve_zalo(ctx, resp).await?;
    Ok(RequestSyncResult { req_id: req_id.to_string(), raw_response: raw })
}

/// (2) Poll backup metadata ("is a backup ready, and how do I decrypt/download it").
///
/// `GET /api/message/get_backupmsginfo` (command 12096). The `nretry` header mirrors the app;
/// params are NOT encrypted for this endpoint.
pub async fn get_backup_msg_info(ctx: &Context, nretry: i64) -> Result<BackupMsgInfo> {
    let service = format!("{}/api/message/get_backupmsginfo", file_base(ctx)?);
    let url = make_url(ctx, &service, &[], true)?;
    let opts = RequestOptions {
        method: Method::GET,
        headers: vec![("nretry".into(), nretry.to_string())],
        body: None,
    };
    let resp = http::request(ctx, &url, opts, false).await?;
    let data = resolve_zalo(ctx, resp).await?;

    // `data` may arrive as an object or as a JSON string.
    let obj: Value = match data {
        Value::String(s) => serde_json::from_str(&s).unwrap_or(Value::Null),
        other => other,
    };

    let get_str = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                if let Some(s) = v.as_str() {
                    return Some(s.to_string());
                }
            }
        }
        None
    };
    let get_num = |keys: &[&str]| -> Option<i64> {
        for k in keys {
            if let Some(v) = obj.get(*k) {
                if let Some(n) = v.as_i64() {
                    return Some(n);
                }
                if let Some(f) = v.as_f64() {
                    return Some(f as i64);
                }
                if let Some(s) = v.as_str() {
                    if let Ok(n) = s.parse::<i64>() {
                        return Some(n);
                    }
                }
            }
        }
        None
    };

    Ok(BackupMsgInfo {
        format: BackupFormat::from_i64(get_num(&["format"]).unwrap_or(0)),
        encrypted_key: get_str(&["encryptedKey", "encrypt_key"]).unwrap_or_default(),
        number_of_conversations_count: get_num(&[
            "numberOfConversationsCount",
            "num_conv",
            "totalConv",
        ])
        .unwrap_or(0),
        download_url: get_str(&["downloadUrl", "url", "download_url"]),
        size: get_num(&["size"]),
        timestamp: get_num(&["timestamp", "ts"]),
        raw_response: obj,
    })
}

/// Tear down the server-side snapshot after a successful sync.
/// `GET /api/message/delete_snapshot_mobile_msg` (command 12003).
pub async fn clean_sync(ctx: &Context, public_key: &str) -> Result<Value> {
    let service = format!("{}/api/message/delete_snapshot_mobile_msg", file_base(ctx)?);
    let payload = json!({ "public_key": public_key, "imei": ctx.imei });
    let enc = encode_params(ctx, &payload)?;
    let url = make_url(ctx, &service, &[("params", enc)], true)?;
    let resp = http::request(ctx, &url, RequestOptions::get(), false).await?;
    resolve_zalo(ctx, resp).await
}

/// Abort an in-flight transfer.
/// `GET /api/message/cancel_pull_mobile_msg` (command 12700).
pub async fn cancel_transfer(ctx: &Context, pc_name: &str, public_key: &str) -> Result<Value> {
    let service = format!("{}/api/message/cancel_pull_mobile_msg", file_base(ctx)?);
    let payload = json!({ "pc_name": pc_name, "public_key": public_key, "imei": ctx.imei });
    let enc = encode_params(ctx, &payload)?;
    let url = make_url(ctx, &service, &[("params", enc)], true)?;
    let resp = http::request(ctx, &url, RequestOptions::get(), false).await?;
    resolve_zalo(ctx, resp).await
}
