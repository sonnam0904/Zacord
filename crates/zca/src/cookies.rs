//! Minimal cookie jar — covers what `tough-cookie` provided to zca-js: load from the
//! Chrome/Puppeteer-style credential array, absorb `Set-Cookie` responses, emit a
//! `Cookie:` header per request origin, and serialize back to JSON for persistence.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::RwLock;

/// One stored cookie. Extra fields from the credential JSON are preserved on round-trip.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredCookie {
    #[serde(alias = "key")]
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default = "default_path")]
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<String>,
    #[serde(default, rename = "httpOnly", skip_serializing_if = "Option::is_none")]
    pub http_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secure: Option<bool>,
}

fn default_path() -> String {
    "/".to_string()
}

/// Thread-safe jar keyed by `(domain,path,name)`.
#[derive(Default)]
pub struct CookieJar {
    inner: RwLock<HashMap<(String, String, String), StoredCookie>>,
}

impl CookieJar {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load from a credential cookie array. Leading-dot domains are normalized (dot stripped),
    /// matching `Zalo.parseCookies`.
    pub fn from_json_array(arr: &[serde_json::Value]) -> Self {
        let jar = Self::new();
        for v in arr {
            if let Ok(mut c) = serde_json::from_value::<StoredCookie>(v.clone()) {
                if let Some(stripped) = c.domain.strip_prefix('.') {
                    c.domain = stripped.to_string();
                }
                if c.domain.is_empty() {
                    c.domain = "chat.zalo.me".to_string();
                }
                jar.insert(c);
            }
        }
        jar
    }

    pub fn insert(&self, c: StoredCookie) {
        let key = (c.domain.clone(), c.path.clone(), c.name.clone());
        self.inner.write().unwrap().insert(key, c);
    }

    /// Parse a single `Set-Cookie` header value and store it, defaulting the domain to `host`.
    pub fn set_from_header(&self, header: &str, host: &str) {
        let mut parts = header.split(';');
        let Some(first) = parts.next() else { return };
        let Some(eq) = first.find('=') else { return };
        let name = first[..eq].trim().to_string();
        let value = first[eq + 1..].trim().to_string();
        let mut domain = host.to_string();
        let mut path = "/".to_string();
        let mut expires = None;
        for attr in parts {
            let attr = attr.trim();
            let (k, v) = match attr.split_once('=') {
                Some((k, v)) => (k.trim().to_lowercase(), v.trim().to_string()),
                None => (attr.to_lowercase(), String::new()),
            };
            match k.as_str() {
                "domain" => domain = v.trim_start_matches('.').to_string(),
                "path" => path = v,
                "expires" => expires = Some(v),
                _ => {}
            }
        }
        self.insert(StoredCookie { name, value, domain, path, expires, http_only: None, secure: None });
    }

    /// Absorb all `Set-Cookie` headers from a response (`host` = request host fallback).
    pub fn absorb_set_cookies<'a>(&self, headers: impl Iterator<Item = &'a str>, host: &str) {
        for h in headers {
            self.set_from_header(h, host);
        }
    }

    /// `getCookieString(url)` — `name=value; ...` for every cookie whose domain matches the host,
    /// **deduped by name**: if the same cookie name exists under several domains (e.g. `zpw_sek`
    /// on both `chat.zalo.me` and `zalo.me`), only the most-specific one is sent. Sending both
    /// makes Zalo reject the request with "zpw_sek missing or wrong" (error 600) on endpoints that
    /// validate the session cookie (e.g. `pull_mobile_msg`).
    pub fn cookie_header_for_host(&self, host: &str) -> String {
        let map = self.inner.read().unwrap();
        // name -> (specificity, value); higher specificity wins.
        let mut best: HashMap<String, (usize, String)> = HashMap::new();
        for ((domain, _path, name), c) in map.iter() {
            if domain_matches(host, domain) {
                // Exact host match is most specific; otherwise prefer the domain with more labels
                // (chat.zalo.me is more specific than zalo.me).
                let spec = if host == domain { usize::MAX } else { domain.matches('.').count() + 1 };
                let entry = best.entry(name.clone()).or_insert((0, String::new()));
                if spec >= entry.0 {
                    *entry = (spec, c.value.clone());
                }
            }
        }
        best.iter().map(|(name, (_, value))| format!("{name}={value}")).collect::<Vec<_>>().join("; ")
    }

    /// `buildAuthCookie(ctx)` — merge the session cookies across the three auth domains
    /// (`chat.zalo.me`, `zalo.me`, `id.zalo.me`), deduped by name (first wins). Needed to
    /// authenticate the backup-blob download, which is served from a *different* host
    /// (`trans-bin.zaloapp.com`) that none of the per-domain cookies match — without this the
    /// download returns HTTP 400 ("missing zpw_sek").
    pub fn merged_auth_cookie(&self) -> String {
        let mut seen = std::collections::HashSet::new();
        let mut out: Vec<String> = Vec::new();
        for host in ["chat.zalo.me", "zalo.me", "id.zalo.me"] {
            let header = self.cookie_header_for_host(host);
            for kv in header.split("; ") {
                if let Some(i) = kv.find('=') {
                    let name = &kv[..i];
                    if !name.is_empty() && seen.insert(name.to_string()) {
                        out.push(kv.to_string());
                    }
                }
            }
        }
        out.join("; ")
    }

    /// Serialize to a JSON array (what the credential refresh job persists).
    pub fn to_json_array(&self) -> Vec<serde_json::Value> {
        let map = self.inner.read().unwrap();
        map.values()
            .map(|c| serde_json::to_value(c).unwrap_or(serde_json::Value::Null))
            .filter(|v| !v.is_null())
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.read().unwrap().is_empty()
    }
}

/// A cookie domain `D` matches host `H` if `H == D` or `H` is a subdomain of `D`.
fn domain_matches(host: &str, domain: &str) -> bool {
    let host = host.trim_start_matches('.');
    let domain = domain.trim_start_matches('.');
    host == domain || host.ends_with(&format!(".{domain}"))
}
