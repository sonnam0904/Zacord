//! Runtime configuration.
//!
//! This Rust build drops MongoDB and Kafka entirely: **all** state — credentials and
//! synced/realtime messages — lives in a single SQLite database (`SQLITE_PATH`).

use std::env;

/// All env/CLI configuration resolved once at startup and shared via `AppState`.
#[derive(Clone, Debug)]
pub struct Config {
    /// HTTP listen port (from `--port`/`-p`, default 29467). Also the Snowflake domain.
    pub port: u16,
    /// `DOMAIN` — informational, logged on boot and echoed in a few responses.
    pub domain: String,

    /// `SQLITE_PATH` (a.k.a. `DATABASE_PATH`) — the single SQLite DB file.
    /// Default `./data/zca.db`. Parent directories are created on startup.
    pub sqlite_path: String,

    /// `CREDENTIAL_REFRESH_INTERVAL_MINUTES` (default 15).
    pub credential_refresh_interval_minutes: u64,

    /// `RECONNECT_MAX_RETRIES` (default 3).
    pub reconnect_max_retries: u32,
    /// `RECONNECT_RETRY_DELAY_MS` base backoff (default 5000).
    pub reconnect_retry_delay_ms: u64,
}

impl Config {
    /// Resolve configuration from the environment plus `--port`/`-p` CLI args.
    pub fn from_env() -> Self {
        let port = parse_port_from_args();

        Config {
            port,
            domain: env::var("DOMAIN").unwrap_or_else(|_| "localhost".to_string()),

            sqlite_path: env::var("SQLITE_PATH")
                .or_else(|_| env::var("DATABASE_PATH"))
                .unwrap_or_else(|_| "./data/zca.db".to_string()),

            credential_refresh_interval_minutes: env::var("CREDENTIAL_REFRESH_INTERVAL_MINUTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(15),

            reconnect_max_retries: env::var("RECONNECT_MAX_RETRIES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(3),
            reconnect_retry_delay_ms: env::var("RECONNECT_RETRY_DELAY_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5000),
        }
    }
}

/// Faithful port of the `getPortFromArgs()` helper duplicated across the JS entrypoints.
pub fn parse_port_from_args() -> u16 {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut port_str = "29467".to_string();

    for i in 0..args.len() {
        if args[i] == "--port" || args[i] == "-p" {
            if let Some(v) = args.get(i + 1) {
                port_str = v.clone();
            }
            break;
        }
    }

    match port_str.parse::<u32>() {
        Ok(n) if (1..=65535).contains(&n) => n as u16,
        _ => {
            tracing::warn!("⚠️  Warning: Invalid port number: {port_str}");
            tracing::warn!("   Port must be a number between 1 and 65535");
            tracing::warn!("   Using default port: 29467");
            29467
        }
    }
}
