//! Session context — port of `src/context.ts`.
//!
//! The TS code models the context as a progressively-filled partial object that becomes a
//! `ContextSession` once `secretKey` is set. Here we use one struct: fields are filled during
//! login, then the whole thing is shared as `Arc<Context>`. Interior mutability (cookie jar,
//! upload callbacks) lives behind locks so the shared context stays immutable.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::cookies::CookieJar;

/// Max messages per multi-send (mirrors `MAX_MESSAGES_PER_SEND`).
pub const MAX_MESSAGES_PER_SEND: usize = 50;

/// Runtime options (subset of `Options` that is meaningful without a JS runtime).
#[derive(Debug, Clone)]
pub struct Options {
    pub self_listen: bool,
    pub check_update: bool,
    pub logging: bool,
    pub api_type: i64,
    pub api_version: i64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            self_listen: false,
            check_update: true,
            logging: true,
            api_type: 30,
            api_version: 685,
        }
    }
}

/// Callback invoked when an upload "file_done" control arrives (fileUrl, fileId).
pub type UploadCallback = Box<dyn Fn(String, String) + Send + Sync>;

/// The session context shared across the API surface and the listener.
pub struct Context {
    pub api_type: i64,
    pub api_version: i64,

    pub uid: String,
    pub imei: String,
    pub user_agent: String,
    pub language: String,
    /// `zpw_enk` — present only after a successful login.
    pub secret_key: Option<String>,

    pub cookie: Arc<CookieJar>,

    pub zpw_service_map: Value,
    pub settings: Value,
    pub login_info: Value,
    pub extra_ver: Value,

    pub options: Options,

    /// Shared HTTP client (redirects handled manually, like `utils.ts#request`).
    pub client: reqwest::Client,

    pub upload_callbacks: Mutex<HashMap<String, UploadCallback>>,
}

impl Context {
    /// `createContext(apiType, apiVersion)` — a fresh pre-login context.
    pub fn new(api_type: i64, api_version: i64) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client");
        Self {
            api_type,
            api_version,
            uid: String::new(),
            imei: String::new(),
            user_agent: String::new(),
            language: "vi".into(),
            secret_key: None,
            cookie: Arc::new(CookieJar::new()),
            zpw_service_map: Value::Null,
            settings: Value::Null,
            login_info: Value::Null,
            extra_ver: Value::Null,
            options: Options { api_type, api_version, ..Default::default() },
            client,
            upload_callbacks: Mutex::new(HashMap::new()),
        }
    }

    /// `isContextSession` — a logged-in context has a secret key.
    pub fn is_session(&self) -> bool {
        self.secret_key.as_ref().map(|s| !s.is_empty()).unwrap_or(false)
    }

    /// The decrypted-response AES key (`secretKey`). Panics only if called pre-login.
    pub fn secret_key(&self) -> &str {
        self.secret_key.as_deref().unwrap_or_default()
    }

    /// Lookup the first service URL for a key in `zpw_service_map_v3`, like
    /// `api.zpwServiceMap.<key>[0]` in the endpoint files.
    pub fn service_url(&self, key: &str) -> Option<String> {
        self.zpw_service_map
            .get(key)?
            .as_array()?
            .first()?
            .as_str()
            .map(|s| s.to_string())
    }

    /// Settings path `features.socket` (used by the listener).
    pub fn socket_settings(&self) -> Option<&Value> {
        self.settings.get("features")?.get("socket").into()
    }
}
