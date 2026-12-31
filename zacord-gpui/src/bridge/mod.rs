// SPDX-License-Identifier: GPL-3.0-or-later
// Lớp bridge giữ ĐỦ bề mặt API của zca-server (như bản Qt) dù UI chưa dùng hết.
#![allow(unused_imports, dead_code)]
//
// bridge — lớp backend-client (Zalo qua zca-server, Lotus Chat qua locord-server): kiểu dữ liệu, diễn giải content, REST + SSE.

pub mod client;
pub mod bankcard;
pub mod content;
pub mod local_media;
pub mod lota_mirror;
pub mod lotus_content;
pub mod peer_map;
pub mod telegram_backup;
pub mod types;

pub use client::{
    AccountKind, ApiError, ApiResult, CancelFlag, LoginEvent, ServerEvent, SyncEvent, VaultStatus, ZcaClient, fetch_bytes,
};
pub use content::{Kind, ListActionItem, ParsedContent, parse_content};
pub use peer_map::{PeerKind, PeerMap};
pub use types::*;
