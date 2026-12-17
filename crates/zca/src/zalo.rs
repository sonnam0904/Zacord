//! `Zalo` entry point + `API` registry — port of `src/zalo.ts` and `src/apis.ts`.

use std::sync::Arc;

use serde_json::Value;

use crate::context::{Context, Options};
use crate::errors::{Result, ZaloApiError};
use crate::listen::Listener;
use crate::login::{get_server_info, login as do_login};
use crate::{crypto, login_qr};

/// Credentials accepted by [`Zalo::login`] — mirrors the `Credentials` type.
#[derive(Debug, Clone)]
pub struct Credentials {
    pub imei: String,
    /// Cookie array (Chrome/Puppeteer style) or tough-cookie serialized form.
    pub cookie: Vec<Value>,
    pub user_agent: String,
    pub language: Option<String>,
}

/// The `Zalo` client — holds options, produces an [`API`] after login.
pub struct Zalo {
    pub options: Options,
    enable_encrypt_param: bool,
}

impl Default for Zalo {
    fn default() -> Self {
        Self::new(Options::default())
    }
}

impl Zalo {
    pub fn new(options: Options) -> Self {
        Self { options, enable_encrypt_param: true }
    }

    /// `Zalo.login(credentials)` — cookie login.
    pub async fn login(&self, credentials: Credentials) -> Result<API> {
        let mut ctx = Context::new(self.options.api_type, self.options.api_version);
        ctx.options = self.options.clone();
        self.login_cookie(ctx, credentials).await
    }

    /// `Zalo.loginQR(...)` — QR login; see [`login_qr`].
    ///
    /// `imei` lets the caller pin a **stable device id** across logins (like the real Zalo PC
    /// client). Reusing one imei makes Zalo treat repeated logins as the *same device* (clean
    /// re-login) instead of piling up new device sessions — which otherwise triggers error 102
    /// ("session key ... reached its timeout") once the account accumulates too many sessions.
    /// Pass `None` to generate a fresh random imei (old behaviour).
    pub async fn login_qr(
        &self,
        user_agent: Option<String>,
        language: Option<String>,
        qr_path: Option<String>,
        imei: Option<String>,
        on_event: login_qr::QrCallback,
    ) -> Result<API> {
        let mut ctx = Context::new(self.options.api_type, self.options.api_version);
        ctx.options = self.options.clone();

        let ua = user_agent.unwrap_or_else(|| {
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:133.0) Gecko/20100101 Firefox/133.0".into()
        });
        let lang = language.unwrap_or_else(|| "vi".into());

        // loginQR resets the jar and sets the UA on the pre-login context.
        ctx.user_agent = ua.clone();
        ctx.cookie = Arc::new(crate::cookies::CookieJar::new());

        let qr_result = login_qr::login_qr(&ctx, &ua, &lang, qr_path.as_deref(), &on_event).await?;
        let imei = imei.unwrap_or_else(|| crypto::generate_zalo_uuid(&ua));

        let creds = Credentials {
            cookie: qr_result.cookies,
            imei,
            user_agent: ua,
            language: Some(lang),
        };
        self.login_cookie(ctx, creds).await
    }

    /// Port of `loginCookie` — fill ctx from credentials, run login + server info, build [`API`].
    async fn login_cookie(&self, mut ctx: Context, credentials: Credentials) -> Result<API> {
        if credentials.imei.is_empty() || credentials.cookie.is_empty() || credentials.user_agent.is_empty()
        {
            return Err(ZaloApiError::new("Missing required params").into());
        }

        ctx.imei = credentials.imei;
        ctx.cookie = Arc::new(crate::cookies::CookieJar::from_json_array(&credentials.cookie));
        ctx.user_agent = credentials.user_agent;
        ctx.language = credentials.language.unwrap_or_else(|| "vi".into());

        let login_data = do_login(&ctx, self.enable_encrypt_param).await?;
        let server_info = get_server_info(&ctx, self.enable_encrypt_param).await?;

        let login_full = login_data.ok_or_else(|| ZaloApiError::new("Đăng nhập thất bại"))?;
        let login_info = login_full
            .get("data")
            .cloned()
            .ok_or_else(|| ZaloApiError::new("Đăng nhập thất bại"))?;

        ctx.secret_key = login_info.get("zpw_enk").and_then(|v| v.as_str()).map(|s| s.to_string());
        ctx.uid = login_info.get("uid").and_then(|v| v.as_str()).unwrap_or_default().to_string();

        // Zalo sometimes responds with "setttings" (sic) instead of "settings".
        ctx.settings = server_info
            .get("setttings")
            .cloned()
            .or_else(|| server_info.get("settings").cloned())
            .unwrap_or(Value::Null);
        ctx.extra_ver = server_info.get("extra_ver").cloned().unwrap_or(Value::Null);
        ctx.zpw_service_map = login_info.get("zpw_service_map_v3").cloned().unwrap_or(Value::Null);
        ctx.login_info = login_info.clone();

        if !ctx.is_session() {
            // Diagnostic: Zalo returned login data WITHOUT zpw_enk — usually the account/session
            // is temporarily restricted (too many rapid logins) rather than a client bug.
            let keys: Vec<String> = login_info
                .as_object()
                .map(|o| o.keys().cloned().collect())
                .unwrap_or_default();
            tracing::error!(
                "login_cookie: thiếu zpw_enk → context init fail. error_code={:?} error_message={:?} uid={:?} loginInfo_keys={:?}",
                login_full.get("error_code"),
                login_full.get("error_message"),
                login_info.get("uid"),
                keys,
            );
            return Err(ZaloApiError::new("Khởi tạo ngữ cảnh thất bại.").into());
        }

        let ws_urls: Vec<String> = login_info
            .get("zpw_ws")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();

        let ctx = Arc::new(ctx);
        let listener = Listener::new(ctx.clone(), ws_urls);

        Ok(API { ctx, listener })
    }
}

/// The API registry — holds the session context and the realtime listener. Endpoint methods are
/// implemented across `apis.rs` (one `impl API` block there mirrors `src/apis.ts`).
pub struct API {
    pub ctx: Arc<Context>,
    pub listener: Listener,
}

impl API {
    /// `api.getContext()`.
    pub fn get_context(&self) -> Arc<Context> {
        self.ctx.clone()
    }

    /// `api.isLoggedIn()` — the context has a session key.
    pub fn is_logged_in(&self) -> bool {
        self.ctx.is_session()
    }

    /// `api.getOwnId()`.
    pub fn get_own_id(&self) -> String {
        self.ctx.uid.clone()
    }
}
