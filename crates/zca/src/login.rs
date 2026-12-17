//! Login flow — port of `src/apis/login.ts` (getLoginInfo + getServerInfo) and the param
//! encryptor wiring.

use serde_json::{json, Value};

use crate::context::Context;
use crate::crypto::{self, ParamsEncryptor};
use crate::errors::{Result, ZaloApiError};
use crate::http::{self, make_url, RequestOptions};

/// Milliseconds since the Unix epoch (JS `Date.now()`).
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

struct EncryptParam {
    params: Vec<(String, String)>,
    enk: Option<String>,
}

/// Port of `_encryptParam` + `getEncryptParam`.
fn get_encrypt_param(ctx: &Context, encrypt_params: bool, sign_type: &str) -> Result<EncryptParam> {
    let data = json!({
        "computer_name": "Web",
        "imei": ctx.imei,
        "language": ctx.language,
        "ts": now_ms(),
    });

    let mut params: Vec<(String, String)> = Vec::new();
    let mut enk: Option<String> = None;

    if encrypt_params {
        let encryptor = ParamsEncryptor::new(ctx.api_type, &ctx.imei, now_ms())?;
        let stringified = serde_json::to_string(&data)?;
        let encrypt_key = encryptor.encrypt_key.clone();
        let encoded = crypto::ParamsEncryptor::encode_aes_base64(&encrypt_key, &stringified)
            .ok_or_else(|| ZaloApiError::new("Failed to encrypt params"))?;
        let p = encryptor.get_params();
        // encrypted_params (zcid, zcid_ext, enc_ver)
        for key in ["zcid", "zcid_ext", "enc_ver"] {
            if let Some(v) = p.get(key).and_then(|x| x.as_str()) {
                params.push((key.to_string(), v.to_string()));
            }
        }
        params.push(("params".to_string(), encoded));
        enk = Some(encrypt_key);
    } else {
        // plain params
        for (k, v) in data.as_object().unwrap() {
            params.push((k.clone(), value_to_plain_string(v)));
        }
    }

    params.push(("type".to_string(), ctx.api_type.to_string()));
    params.push(("client_version".to_string(), ctx.api_version.to_string()));

    let signkey = if sign_type == "getserverinfo" {
        crypto::get_sign_key(
            sign_type,
            &[
                ("imei".to_string(), ctx.imei.clone()),
                ("type".to_string(), ctx.api_type.to_string()),
                ("client_version".to_string(), ctx.api_version.to_string()),
                ("computer_name".to_string(), "Web".to_string()),
            ],
        )
    } else {
        crypto::get_sign_key(sign_type, &params)
    };
    params.push(("signkey".to_string(), signkey));

    Ok(EncryptParam { params, enk })
}

fn value_to_plain_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Port of `login(ctx, encryptParams)` — fetch + decrypt `getLoginInfo`.
pub async fn login(ctx: &Context, encrypt_params: bool) -> Result<Option<Value>> {
    let ep = get_encrypt_param(ctx, encrypt_params, "getlogininfo")?;
    let mut url_params = ep.params.iter().map(|(k, v)| (k.as_str(), v.clone())).collect::<Vec<_>>();
    url_params.push(("nretry", "0".to_string()));

    let url = make_url(ctx, "https://wpa.chat.zalo.me/api/login/getLoginInfo", &url_params, true)?;
    let resp = http::request(ctx, &url, RequestOptions::get(), false).await?;
    if !resp.status().is_success() {
        return Err(ZaloApiError::new(format!("Failed to fetch login info: {}", resp.status())).into());
    }
    let body: Value = resp.json().await?;

    if let Some(enk) = ep.enk {
        if let Some(data_str) = body.get("data").and_then(|d| d.as_str()) {
            if let Some(dec) = crypto::decode_resp_aes(&enk, data_str) {
                if let Ok(v) = serde_json::from_str::<Value>(&dec) {
                    return Ok(Some(v));
                }
            }
        }
        return Ok(None);
    }
    Ok(None)
}

/// Port of `getServerInfo(ctx, encryptParams)`.
pub async fn get_server_info(ctx: &Context, encrypt_params: bool) -> Result<Value> {
    let ep = get_encrypt_param(ctx, encrypt_params, "getserverinfo")?;
    let signkey = ep
        .params
        .iter()
        .find(|(k, _)| k == "signkey")
        .map(|(_, v)| v.clone())
        .ok_or_else(|| ZaloApiError::new("Missing signkey"))?;

    let url = make_url(
        ctx,
        "https://wpa.chat.zalo.me/api/login/getServerInfo",
        &[
            ("imei", ctx.imei.clone()),
            ("type", ctx.api_type.to_string()),
            ("client_version", ctx.api_version.to_string()),
            ("computer_name", "Web".to_string()),
            ("signkey", signkey),
        ],
        false,
    )?;
    let resp = http::request(ctx, &url, RequestOptions::get(), false).await?;
    if !resp.status().is_success() {
        return Err(ZaloApiError::new(format!("Failed to fetch server info: {}", resp.status())).into());
    }
    let body: Value = resp.json().await?;
    let data = body.get("data").cloned().unwrap_or(Value::Null);
    if data.is_null() {
        let msg = body.get("error_message").and_then(|m| m.as_str()).unwrap_or("");
        return Err(ZaloApiError::new(format!("Failed to fetch server info: {msg}")).into());
    }
    Ok(data)
}
