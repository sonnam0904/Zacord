//! HTTP helpers — port of `makeURL`, `getDefaultHeaders`, `request`, `handleZaloResponse`
//! and `resolveResponse` from `src/utils.ts`.

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::context::Context;
use crate::crypto;
use crate::errors::{Error, Result, ZaloApiError};

/// `makeURL(ctx, baseURL, params, apiVersion)` — append params and (optionally) `zpw_ver`/`zpw_type`.
pub fn make_url(
    ctx: &Context,
    base_url: &str,
    params: &[(&str, String)],
    api_version: bool,
) -> Result<String> {
    let mut url = Url::parse(base_url)?;
    {
        let mut qp = url.query_pairs_mut();
        for (k, v) in params {
            qp.append_pair(k, v);
        }
    }
    if api_version {
        let has_ver = url.query_pairs().any(|(k, _)| k == "zpw_ver");
        let has_type = url.query_pairs().any(|(k, _)| k == "zpw_type");
        if !has_ver {
            url.query_pairs_mut().append_pair("zpw_ver", &ctx.api_version.to_string());
        }
        if !has_type {
            url.query_pairs_mut().append_pair("zpw_type", &ctx.api_type.to_string());
        }
    }
    Ok(url.to_string())
}

/// `getDefaultHeaders(ctx, origin)`.
fn default_headers(ctx: &Context, origin: &str) -> Result<HeaderMap> {
    if ctx.cookie.is_empty() {
        // tough-cookie allowed an empty jar; we only error when both cookie+UA are missing upstream.
    }
    if ctx.user_agent.is_empty() {
        return Err(ZaloApiError::new("User agent is not available").into());
    }
    let host = Url::parse(origin)?.host_str().unwrap_or("chat.zalo.me").to_string();
    let cookie = ctx.cookie.cookie_header_for_host(&host);

    let mut h = HeaderMap::new();
    h.insert("Accept", HeaderValue::from_static("application/json, text/plain, */*"));
    h.insert("Accept-Encoding", HeaderValue::from_static("gzip, deflate, br"));
    h.insert("Accept-Language", HeaderValue::from_static("en-US,en;q=0.9"));
    h.insert("content-type", HeaderValue::from_static("application/x-www-form-urlencoded"));
    h.insert("Origin", HeaderValue::from_static("https://chat.zalo.me"));
    h.insert("Referer", HeaderValue::from_static("https://chat.zalo.me/"));
    if let Ok(c) = HeaderValue::from_str(&cookie) {
        h.insert("Cookie", c);
    }
    if let Ok(ua) = HeaderValue::from_str(&ctx.user_agent) {
        h.insert("User-Agent", ua);
    }
    Ok(h)
}

/// A request body — form-url-encoded (`application/x-www-form-urlencoded`) is what every
/// endpoint uses (`new URLSearchParams(params)` in the TS files).
#[derive(Default, Clone)]
pub struct RequestOptions {
    pub method: Method,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl RequestOptions {
    pub fn get() -> Self {
        Self { method: Method::GET, ..Default::default() }
    }
    pub fn post_form(params: &[(&str, String)]) -> Self {
        let body = serde_urlencoded::to_string(params).unwrap_or_default();
        Self {
            method: Method::POST,
            headers: vec![],
            body: Some(body.into_bytes()),
        }
    }
    pub fn post_raw(body: Vec<u8>, content_type: &str) -> Self {
        Self {
            method: Method::POST,
            headers: vec![("content-type".into(), content_type.into())],
            body: Some(body),
        }
    }
}

/// `request(ctx, url, options, raw)` — attaches default headers, captures `Set-Cookie`, and
/// follows a single `Location` redirect with `GET` + `Referer: id.zalo.me` (QR login flow).
pub async fn request(
    ctx: &Context,
    url: &str,
    options: RequestOptions,
    raw: bool,
) -> Result<reqwest::Response> {
    let parsed = Url::parse(url)?;
    let origin = format!(
        "{}://{}",
        parsed.scheme(),
        parsed.host_str().unwrap_or("chat.zalo.me")
    );
    let host = parsed.host_str().unwrap_or("chat.zalo.me").to_string();

    let mut headers = if raw { HeaderMap::new() } else { default_headers(ctx, &origin)? };
    for (k, v) in &options.headers {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
            headers.insert(name, val);
        }
    }

    let mut req = ctx.client.request(options.method.clone(), url).headers(headers);
    if let Some(body) = options.body.clone() {
        req = req.body(body);
    }
    let resp = req.send().await?;

    // Absorb Set-Cookie (unless raw).
    if !raw {
        let set_cookies: Vec<String> = resp
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
            .collect();
        ctx.cookie.absorb_set_cookies(set_cookies.iter().map(|s| s.as_str()), &host);
    }

    // Manual redirect, matching utils.ts (GET + Referer id.zalo.me). Resolve relative `Location`
    // against the current URL (checkSession can return a relative/location-only redirect).
    if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) {
        let resolved = Url::parse(&parsed.to_string())
            .and_then(|base| base.join(loc))
            .map(|u| u.to_string())
            .unwrap_or_else(|_| loc.to_string());
        let mut redirect = RequestOptions::get();
        if !raw {
            redirect.headers.push(("Referer".into(), "https://id.zalo.me/".into()));
        }
        return Box::pin(request(ctx, &resolved, redirect, raw)).await;
    }

    Ok(resp)
}

/// One part of a multipart upload.
pub struct MultipartPart {
    pub name: String,
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// POST a `multipart/form-data` body (file uploads: attachments, group avatar). Attaches the
/// session cookies + UA (but lets reqwest set the multipart Content-Type/boundary), and absorbs
/// `Set-Cookie`. Returns the raw response for [`resolve_response`].
pub async fn request_multipart(
    ctx: &Context,
    url: &str,
    parts: Vec<MultipartPart>,
) -> Result<reqwest::Response> {
    let parsed = Url::parse(url)?;
    let host = parsed.host_str().unwrap_or("chat.zalo.me").to_string();
    let cookie = ctx.cookie.cookie_header_for_host(&host);

    let mut form = reqwest::multipart::Form::new();
    for p in parts {
        let part = reqwest::multipart::Part::bytes(p.bytes)
            .file_name(p.filename)
            .mime_str(&p.content_type)
            .map_err(Error::from)?;
        form = form.part(p.name, part);
    }

    let mut req = ctx
        .client
        .post(url)
        .header("Accept", "application/json, text/plain, */*")
        .header("Origin", "https://chat.zalo.me")
        .header("Referer", "https://chat.zalo.me/")
        .multipart(form);
    if let Ok(ua) = HeaderValue::from_str(&ctx.user_agent) {
        req = req.header("User-Agent", ua);
    }
    if let Ok(c) = HeaderValue::from_str(&cookie) {
        req = req.header("Cookie", c);
    }

    let resp = req.send().await?;
    let set_cookies: Vec<String> = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
        .collect();
    ctx.cookie.absorb_set_cookies(set_cookies.iter().map(|s| s.as_str()), &host);
    Ok(resp)
}

/// Shape of the decrypted Zalo envelope: `{ error_code, error_message, data }`.
#[derive(serde::Deserialize)]
struct Envelope {
    #[serde(default, deserialize_with = "de_null_i64")]
    error_code: i64,
    #[serde(default, deserialize_with = "de_null_string")]
    error_message: String,
    #[serde(default)]
    data: Value,
}

// Zalo đôi khi trả `error_message: null` / `error_code: null` (vd board/oneone/list) — `#[serde(default)]`
// chỉ xử lý khi THIẾU field, KHÔNG xử lý null tường minh → coi null như giá trị mặc định.
fn de_null_string<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_default())
}
fn de_null_i64<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<i64, D::Error> {
    Ok(Option::<i64>::deserialize(d)?.unwrap_or_default())
}

/// `handleZaloResponse` + `resolveResponse` combined: validate the outer envelope, AES-decrypt
/// `data` with the session key (when `is_encrypted`), validate the inner envelope, return `data`.
pub async fn resolve_response(
    ctx: &Context,
    resp: reqwest::Response,
    is_encrypted: bool,
) -> Result<Value> {
    if !resp.status().is_success() {
        return Err(ZaloApiError::new(format!(
            "Request failed with status code {}",
            resp.status().as_u16()
        ))
        .into());
    }

    let outer: Envelope = resp.json().await?;
    if outer.error_code != 0 {
        return Err(ZaloApiError::with_code(outer.error_message, outer.error_code).into());
    }

    let inner: Envelope = if is_encrypted {
        let cipher = outer
            .data
            .as_str()
            .ok_or_else(|| ZaloApiError::new("encrypted data not a string"))?;
        let decoded = crypto::decode_aes(ctx.secret_key(), cipher)
            .ok_or_else(|| ZaloApiError::new("Failed to decrypt response data"))?;
        serde_json::from_str(&decoded)?
    } else {
        // Not encrypted — `outer` already carries data/error at the top level.
        outer
    };

    if inner.error_code != 0 {
        return Err(ZaloApiError::with_code(inner.error_message, inner.error_code).into());
    }

    Ok(inner.data)
}

/// Convenience: deserialize a resolved `data` into a typed value.
pub fn from_data<T: serde::de::DeserializeOwned>(data: Value) -> Result<T> {
    serde_json::from_value(data).map_err(Error::from)
}
