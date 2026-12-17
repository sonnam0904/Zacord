//! Snowflake ID generation/decode — faithful port of `api/utils/snowflake.js`.
//!
//! 64-bit layout: `timestamp(41b) << 22 | domainId(10b) << 12 | sequence(12b)`,
//! `EPOCH = 1288834974657` (2010-11-04 01:42:54.657).
//!
//! The JS module derived the domain from the process port: the first domain registered
//! gets id 0, the next 1, … and `decode` maps an id back to its domain string (falling
//! back to `port_<n>` for ids it never saw). We reproduce that with process-global state;
//! call [`init_domain`] once at startup with the port string.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use chrono::{TimeZone, Utc};
use serde::Serialize;

const EPOCH: i64 = 1_288_834_974_657;

/// `domain string -> domain id` map, mirroring the JS `domainMap`.
fn domain_map() -> &'static Mutex<DomainState> {
    static MAP: OnceLock<Mutex<DomainState>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(DomainState::default()))
}

#[derive(Default)]
struct DomainState {
    map: HashMap<String, u64>,
    next_id: u64,
}

/// Monotonic 12-bit sequence, reset to 0 on overflow (as in the JS source).
fn sequence() -> &'static Mutex<u64> {
    static SEQ: OnceLock<Mutex<u64>> = OnceLock::new();
    SEQ.get_or_init(|| Mutex::new(0))
}

/// The current process' domain id (`DOMAIN_ID` in the JS module).
fn current_domain_id() -> &'static OnceLock<u64> {
    static ID: OnceLock<u64> = OnceLock::new();
    &ID
}

/// `domainToNumber` — register (or look up) a domain string, returning its id.
fn domain_to_number(domain: &str) -> u64 {
    let mut state = domain_map().lock().unwrap();
    if let Some(id) = state.map.get(domain) {
        return *id;
    }
    let id = state.next_id;
    if id >= 1024 {
        panic!("Đã vượt quá giới hạn số lượng domain (1024)");
    }
    state.next_id += 1;
    state.map.insert(domain.to_string(), id);
    id
}

/// `numberToDomain` — reverse lookup, falling back to `port_<n>`.
fn number_to_domain(number: u64) -> String {
    let state = domain_map().lock().unwrap();
    for (domain, id) in state.map.iter() {
        if *id == number {
            return domain.clone();
        }
    }
    format!("port_{number}")
}

/// Register the process domain (the port string). Must be called once at startup.
/// Equivalent to `const DOMAIN_ID = domainToNumber(getDomain())` running at import time.
pub fn init_domain(domain: &str) {
    let id = domain_to_number(domain);
    let _ = current_domain_id().set(id);
}

fn domain_id() -> u64 {
    *current_domain_id().get().unwrap_or(&0)
}

/// `generateSnowflake()` — returns the id as a decimal string.
pub fn generate_snowflake() -> String {
    let timestamp = (Utc::now().timestamp_millis() - EPOCH) as u64;

    let mut seq = sequence().lock().unwrap();
    if *seq >= 4096 {
        *seq = 0;
    }
    let s = *seq;
    *seq += 1;

    let id: u64 = (timestamp << 22) | (domain_id() << 12) | s;
    id.to_string()
}

/// Decoded view of a Snowflake id — mirrors the object returned by `decodeSnowflake`.
#[derive(Debug, Serialize)]
pub struct DecodedSnowflake {
    /// ISO-8601 timestamp.
    pub timestamp: String,
    #[serde(rename = "domainId")]
    pub domain_id: u64,
    pub domain: String,
    pub sequence: u64,
    #[serde(rename = "originalId")]
    pub original_id: String,
}

/// `decodeSnowflake(id)` — returns `Err` on a non-numeric id (JS threw "Invalid Snowflake ID").
pub fn decode_snowflake(snowflake_id: &str) -> Result<DecodedSnowflake, String> {
    let id: u64 = snowflake_id
        .parse()
        .map_err(|_| "Invalid Snowflake ID".to_string())?;

    let timestamp_ms = (id >> 22) as i64 + EPOCH;
    let domain_id = (id >> 12) & 0x3FF; // 10 bits
    let sequence = id & 0xFFF; // 12 bits

    let dt = Utc
        .timestamp_millis_opt(timestamp_ms)
        .single()
        .ok_or_else(|| "Invalid Snowflake ID".to_string())?;

    Ok(DecodedSnowflake {
        timestamp: dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        domain_id,
        domain: number_to_domain(domain_id),
        sequence,
        original_id: snowflake_id.to_string(),
    })
}
