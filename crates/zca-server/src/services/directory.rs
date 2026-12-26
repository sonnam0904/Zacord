//! Directory service — lưu **tên + avatar** của người gửi/nhóm và **danh bạ bạn bè** vào SQLite.
//!
//! Message chỉ chứa `from_id`/`conv_id` (id), không có tên/avatar → UI phải resolve. Ở đây ta
//! rút tên + avatar từ các nguồn đáng tin (friends / groups / user-info) rồi cache vào bảng
//! `profiles` (uid→tên/avatar), `groups` (groupId→tên/avatar) và `contacts` (danh bạ theo tài
//! khoản). `list_conversations` sau đó gắn sẵn `name`/`avatar` cho mỗi hội thoại.
//!
//! `populate_directory` được gọi một lần sau mỗi lần đăng nhập để nạp sẵn danh bạ + nhóm.

use std::sync::Arc;

use serde_json::{json, Value};

use zca::API;

use crate::services::realtime::{RealtimeEvent, RealtimeTx};
use crate::services::store::{same_picture, Store};

/// `d.x` → String ("" nếu thiếu/null). Số cũng stringify.
fn s(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Tên hiển thị tốt nhất của một friend/profile: displayName → zaloName → username → dName.
pub(crate) fn best_name(v: &Value) -> String {
    for k in ["displayName", "zaloName", "username", "dName", "name"] {
        let n = s(v, k);
        if !n.is_empty() {
            return n;
        }
    }
    String::new()
}

/// Tên nhóm: field `name` (group object), fallback `groupName`/`title`.
fn best_group_name(v: &Value) -> String {
    for k in ["name", "groupName", "title"] {
        let n = s(v, k);
        if !n.is_empty() {
            return n;
        }
    }
    String::new()
}

/// Avatar tốt nhất: avatar → avatar_url → fullAvt → avt.
pub(crate) fn best_avatar(v: &Value) -> String {
    for k in ["avatar", "avatar_url", "fullAvt", "avt"] {
        let a = s(v, k);
        if !a.is_empty() {
            return a;
        }
    }
    String::new()
}

/// Lưu danh bạ bạn bè (mảng friend raw) cho một tài khoản + mirror sang `profiles`.
pub async fn store_friends(store: &Store, owner_uid: &str, friends: &[Value]) {
    let rows: Vec<(String, String, String, String, Value)> = friends
        .iter()
        .filter_map(|f| {
            let uid = s(f, "userId");
            if uid.is_empty() {
                return None;
            }
            Some((uid, best_name(f), best_avatar(f), s(f, "phoneNumber"), f.clone()))
        })
        .collect();
    if rows.is_empty() {
        return;
    }
    store.replace_contacts(owner_uid, &rows).await;
    store.sync_short_id_avatars().await;
    tracing::info!("[directory] Lưu {} bạn bè cho {owner_uid}", rows.len());
}

/// Chuẩn hoá: get_group_info trả `{gridInfoMap:{gid:{...group thật...}}}`. Lấy object group thật.
fn unwrap_group<'a>(info: &'a Value, group_id: &str) -> &'a Value {
    if let Some(g) = info.get("gridInfoMap").and_then(|m| m.get(group_id)) {
        return g;
    }
    // fallback: phần tử đầu của gridInfoMap, hoặc chính info nếu đã phẳng.
    if let Some(obj) = info.get("gridInfoMap").and_then(|m| m.as_object()) {
        if let Some((_, v)) = obj.iter().next() {
            return v;
        }
    }
    info
}

/// Thành viên nhóm: ưu tiên `memberIds`/`currentMems`, fallback `memVerList` (dạng "<uid>_0").
fn extract_members(group: &Value) -> Vec<String> {
    for k in ["memberIds", "currentMems"] {
        if let Some(arr) = group.get(k).and_then(|v| v.as_array()) {
            let ids: Vec<String> = arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
            if !ids.is_empty() {
                return ids;
            }
        }
    }
    group
        .get("memVerList")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.split('_').next().unwrap_or(s).to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Lưu thông tin một nhóm (name/avatar) + danh sách thành viên. Trả true nếu ảnh / tên khác bản đã lưu.
pub async fn store_group(store: &Store, group_id: &str, info: &Value) -> bool {
    let group = unwrap_group(info, group_id);
    let (name, avatar) = (best_group_name(group), best_avatar(group));
    let changed = store.resolve_group(group_id).await.is_none_or(|(old_name, old_avatar)| {
        (!name.is_empty() && old_name != name) || (!avatar.is_empty() && !same_picture(&old_avatar, &avatar))
    });
    store.upsert_group(group_id, &name, &avatar, Some(group)).await;
    let members = extract_members(group);
    if !members.is_empty() {
        store.replace_group_members(group_id, &members).await;
    }
    changed
}

/// Lưu các profile từ kết quả `/user-info` (`changed_profiles`: map uid → profile). Trả các id vừa đổi ảnh / tên.
pub async fn store_user_info(store: &Store, changed_profiles: &Value) -> Vec<String> {
    let mut updated = Vec::new();
    if let Value::Object(map) = changed_profiles {
        for (uid, prof) in map {
            // uid trong map thường có hậu tố `_0` — bỏ để khớp from_id/conv_id.
            let clean = uid.split('_').next().unwrap_or(uid);
            updated.extend(store.refresh_profile(clean, &best_name(prof), &best_avatar(prof), &s(prof, "phoneNumber"), prof).await);
        }
    }
    updated
}

/// Báo client đổi ảnh / tên tại chỗ cho các id vừa đổi.
pub async fn announce_profiles(store: &Store, realtime: &RealtimeTx, session_id: &str, ids: &[String]) {
    if !ids.is_empty() {
        send_directory(realtime, session_id, build_payload(store, ids, &[]).await);
    }
}

/// Như [`announce_profiles`] cho nhóm.
pub async fn announce_groups(store: &Store, realtime: &RealtimeTx, session_id: &str, ids: &[String]) {
    if !ids.is_empty() {
        send_directory(realtime, session_id, build_payload(store, &[], ids).await);
    }
}

/// Đã tới lúc hỏi lại `key` (người: id dài; nhóm: "g" + id) chưa; tới rồi thì ghi nhận là vừa hỏi.
fn take_due(key: &str) -> bool {
    use std::time::Instant;
    static CHECKED: std::sync::Mutex<Option<std::collections::HashMap<String, Instant>>> = std::sync::Mutex::new(None);
    let mut guard = CHECKED.lock().unwrap();
    let checked = guard.get_or_insert_with(Default::default);
    let due = checked.get(key).is_none_or(|at| at.elapsed() >= PROFILE_TTL);
    if due {
        checked.insert(key.to_string(), Instant::now());
    }
    due
}

/// Như [`refresh_stale`] cho nhóm. Zalo chỉ cho hỏi từng nhóm → mỗi lượt tối đa 15 nhóm, giãn cách; phần còn lại để
/// lượt sau. `now` = vừa có sự kiện đổi thông tin nhóm → hỏi ngay, bỏ qua `PROFILE_TTL`.
pub fn refresh_stale_groups(store: Store, api: Arc<API>, realtime: RealtimeTx, session_id: String, ids: Vec<String>, now: bool) {
    tokio::spawn(async move {
        let mut asked = 0;
        for gid in ids {
            if asked >= 15 {
                break;
            }
            if gid.is_empty() || !(take_due(&format!("g{gid}")) || now) {
                continue;
            }
            if asked > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            asked += 1;
            match api.get_group_info(&gid).await {
                Ok(info) => {
                    if store_group(&store, &gid, &info).await {
                        announce_groups(&store, &realtime, &session_id, &[gid]).await;
                    }
                }
                Err(e) => tracing::debug!("[directory] làm mới nhóm lỗi: {e}"),
            }
        }
    });
}

/// Hỏi lại hồ sơ của một người / nhóm sau chừng này (Zalo không báo khi ai đó đổi ảnh đại diện).
const PROFILE_TTL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Hỏi lại NỀN ảnh + tên của những người đang hiện trên màn hình (mỗi người tối đa một lần mỗi `PROFILE_TTL`); ai đổi
/// thì báo client.
pub fn refresh_stale(store: Store, api: Arc<API>, realtime: RealtimeTx, session_id: String, ids: Vec<String>) {
    tokio::spawn(async move {
        let mut due: Vec<String> = Vec::new();
        for id in ids {
            let long = store.canonical_uid(&id).await;
            // Id ngắn chưa biết id dài: Zalo không trả hồ sơ → để resolve_unknowns lo.
            if long.len() <= 14 || due.len() >= 100 {
                continue;
            }
            if take_due(&long) {
                due.push(long);
            }
        }
        let mut updated = Vec::new();
        for chunk in due.chunks(50) {
            let mut left: Vec<String> = chunk.to_vec();
            if let Ok(r) = api.get_user_infos(chunk).await {
                let found = &r["changed_profiles"];
                if let Some(map) = found.as_object() {
                    left.retain(|id| !map.keys().any(|k| k.split('_').next() == Some(id.as_str())));
                }
                updated.extend(store_user_info(&store, found).await);
            }
            // Người lạ / OA: endpoint bạn bè bỏ trống → hỏi endpoint v1.
            if !left.is_empty() {
                match api.get_profiles_v1(&left).await {
                    Ok(r) => updated.extend(store_user_info(&store, &r).await),
                    Err(e) => tracing::debug!("[directory] làm mới hồ sơ người lạ lỗi: {e}"),
                }
            }
        }
        announce_profiles(&store, &realtime, &session_id, &updated).await;
    });
}

/// Best-effort: cập nhật tên người gửi từ `dName` trong tin đến (nếu có) để nhóm hiện tên ngay
/// cả khi chưa gọi /friends. Chỉ ghi tên (không avatar) để không ghi đè avatar đã có.
pub async fn note_sender_from_message(store: &Store, envelope: &Value) {
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    let uid = s(&data, "uidFrom");
    let name = best_name(&data);
    if !uid.is_empty() && !name.is_empty() {
        store.upsert_profile(&uid, &name, "", "", None).await;
    }
}

/// Dựng payload `{profiles:{uid:{name,avatar}}, groups:{gid:{name,avatar}}}` từ cache cho các id
/// đã resolve — gửi kèm SSE `directory` để client CẬP NHẬT TẠI CHỖ (không reload cả list/chat).
async fn build_payload(store: &Store, user_ids: &[String], group_ids: &[String]) -> Value {
    let mut profiles = serde_json::Map::new();
    for uid in user_ids {
        if let Some((name, avatar)) = store.resolve_profile(uid).await {
            if !name.is_empty() {
                profiles.insert(uid.clone(), json!({ "name": name, "avatar": avatar }));
            }
        }
    }
    let mut groups = serde_json::Map::new();
    for gid in group_ids {
        if let Some((name, avatar)) = store.resolve_group(gid).await {
            if !name.is_empty() {
                groups.insert(gid.clone(), json!({ "name": name, "avatar": avatar }));
            }
        }
    }
    json!({ "profiles": profiles, "groups": groups })
}

fn send_directory(realtime: &RealtimeTx, session_id: &str, data: Value) {
    let _ = realtime.send(RealtimeEvent {
        session_id: session_id.to_string(),
        event: "directory".to_string(),
        data,
    });
}

/// Resolve on-demand tên/avatar cho những id CHƯA biết (người ngoài danh bạ, nhóm chưa nạp).
///
/// Gọi nền từ handler `/conversations` và `/messages`: lọc id còn thiếu tên → gọi `get_user_info`
/// (batch) cho user và `get_group_info` cho nhóm → lưu profiles/groups → phát SSE `directory` để
/// client tải lại. Chỉ phát khi THỰC SỰ resolve được cái mới (tránh vòng lặp refresh).
pub fn resolve_unknowns(
    store: Store,
    api: Arc<API>,
    realtime: RealtimeTx,
    session_id: String,
    user_ids: Vec<String>,
    group_ids: Vec<String>,
) {
    tokio::spawn(resolve_unknowns_inner(store, api, realtime, session_id, user_ids, group_ids, 300, 20));
}

/// Phần lõi của resolve (AWAITABLE) — dùng inline khi cần đợi resolve xong (vd sau khi đồng bộ
/// tin cũ từ điện thoại). `user_cap`/`group_cap`: lúc duyệt thường 300/20; lúc sync truyền lớn.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_unknowns_inner(
    store: Store,
    api: Arc<API>,
    realtime: RealtimeTx,
    session_id: String,
    user_ids: Vec<String>,
    group_ids: Vec<String>,
    user_cap: usize,
    group_cap: usize,
) {
    {
        // Users: lọc id còn thiếu tên (cap theo user_cap để không quá tải), resolve theo lô 50.
        // DEDUP: id trùng trong một lô làm getprofiles trả 112 (hỏng cả lô) → phải loại trùng.
        let mut missing_users = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for uid in user_ids {
            if missing_users.len() >= user_cap {
                break;
            }
            if seen.contains(&uid) {
                continue;
            }
            if store.needs_profile(&uid).await {
                seen.insert(uid.clone());
                missing_users.push(uid);
            }
        }
        for chunk in missing_users.chunks(50) {
            // get_user_infos nhận MẢNG id (get_user_info chỉ 1 id → nối phẩy sẽ hỏng).
            if let Ok(result) = api.get_user_infos(chunk).await {
                if let Some(changed_profiles) = result.get("changed_profiles") {
                    if changed_profiles.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
                        store_user_info(&store, changed_profiles).await;
                    }
                }
            }
        }

        // Fallback cho id còn thiếu sau v2 (đa phần là Official Account / người lạ): getprofiles/v2
        // (friend_pversion_map + phonebook_version) trả lỗi 114 với OA; getprofiles **v1**
        // (`friend_ids` id trần, GET) thì resolve được — trả map {uid: profile} có
        // displayName/avatar/oaInfo. Đã kiểm chứng trên API thật.
        let mut still_missing = Vec::new();
        for uid in &missing_users {
            if store.needs_profile(uid).await {
                still_missing.push(uid.clone());
            }
        }
        for chunk in still_missing.chunks(50) {
            match api.get_profiles_v1(chunk).await {
                Ok(result) if result.as_object().map(|m| !m.is_empty()).unwrap_or(false) => {
                    // v1 trả thẳng map {uid: profile}; dùng chung bộ trích tên/avatar.
                    store_user_info(&store, &result).await;
                }
                _ => {
                    // Một id không hợp lệ có thể làm hỏng cả lô (114) → thử lại từng id để lấy
                    // được các id hợp lệ còn lại.
                    for id in chunk {
                        if let Ok(r) = api.get_profiles_v1(std::slice::from_ref(id)).await {
                            if r.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
                                store_user_info(&store, &r).await;
                            }
                        }
                    }
                }
            }
        }

        // Fallback cuối: id NGẮN (dual-id — tin backfill/sync của NGƯỜI LẠ dùng id gốc ngắn mà cả
        // getprofiles v2 lẫn v1 đều trả 114). Đổi sang id noise DÀI qua znoise rồi lấy tên/avatar
        // (enrich_synced lưu theo cả id ngắn lẫn dài + phát SSE directory). Xong thì hợp nhất hội
        // thoại id ngắn → userId dài để tin realtime (id dài) gộp chung, và báo client tải lại.
        let mut short_missing = Vec::new();
        for uid in &missing_users {
            if uid.len() <= 14 && uid.parse::<u64>().is_ok() && store.needs_profile(uid).await {
                short_missing.push(uid.clone());
            }
        }
        if !short_missing.is_empty() {
            let own_uid = api.get_context().uid.clone();
            enrich_synced(&store, &api, &realtime, &session_id, &own_uid, short_missing, Vec::new(), |_| {}).await;
            if store.consolidate_dm_ids(&own_uid).await > 0 {
                let _ = realtime.send(RealtimeEvent {
                    session_id: session_id.clone(),
                    event: "resync".to_string(),
                    data: json!({ "reason": "dm_rekey" }),
                });
            }
        }

        // Groups: lọc nhóm còn thiếu tên, cap 20.
        let mut resolved_groups = Vec::new();
        for gid in group_ids {
            if resolved_groups.len() >= group_cap {
                break;
            }
            if store.needs_group(&gid).await {
                if let Ok(info) = api.get_group_info(&gid).await {
                    store_group(&store, &gid, &info).await;
                    resolved_groups.push(gid);
                }
            }
        }

        // Gửi KÈM dữ liệu vừa resolve để client patch tại chỗ (chỉ gửi nếu có cái mới).
        let payload = build_payload(&store, &missing_users, &resolved_groups).await;
        let has_data = payload["profiles"].as_object().map(|m| !m.is_empty()).unwrap_or(false)
            || payload["groups"].as_object().map(|m| !m.is_empty()).unwrap_or(false);
        if has_data {
            send_directory(&realtime, &session_id, payload);
        }
    }
}

/// Giá trị noise trả về (số hoặc chuỗi) → String; "0"/"" coi như không hợp lệ.
fn noise_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// Chuẩn hoá id về u64 dương (id Zalo là u64; nếu đâu đó ra i64 ÂM do tràn → diễn giải lại thành u64).
fn norm_id(s: &str) -> String {
    if let Ok(i) = s.parse::<i64>() {
        if i < 0 {
            return (i as u64).to_string();
        }
    }
    s.to_string()
}

/// **ENRICH dữ liệu SYNC qua znoise** — giải quyết dual-id cho tin cũ đồng bộ từ điện thoại.
///
/// Tin backup dùng **id GỐC (ngắn)**; `getUserInfo`/`getGroupInfo` chỉ nhận **id NOISE (dài)**.
/// Luồng: id ngắn → `get_noise_id` (lô 500) → id dài → `getUserInfo` (lô 50) / `get_group_info`
/// → lưu tên+avatar theo **CẢ id ngắn** (để hội thoại/tin sync hiện tên) **lẫn id noise** (cho tin
/// realtime vốn dùng id dài). Trả danh sách id ngắn đã resolve để phát SSE.
#[allow(clippy::too_many_arguments)]
pub async fn enrich_synced<F: Fn(&str)>(
    store: &Store,
    api: &Arc<API>,
    realtime: &RealtimeTx,
    session_id: &str,
    uid: &str,
    user_shorts: Vec<String>,
    group_shorts: Vec<String>,
    log: F,
) {
    // Chỉ giữ id GỐC (số), loại trùng.
    let num_only = |v: Vec<String>| -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for raw in v {
            let id = raw.split('_').next().unwrap_or(&raw).to_string();
            if id.parse::<u64>().is_ok() && seen.insert(id.clone()) {
                out.push(id);
            }
        }
        out
    };
    let users = num_only(user_shorts);
    let groups = num_only(group_shorts);

    // 1) short → noise (lô 500), giữ cặp (short, noise) đúng thứ tự trả về.
    let mut user_noise: Vec<(String, String)> = Vec::new();
    for chunk in users.chunks(500) {
        if let Ok(r) = api.get_noise_id(chunk, &[]).await {
            if let Some(fids) = r.get("fids").and_then(Value::as_array) {
                for (i, nz) in fids.iter().enumerate() {
                    let noise = noise_str(nz);
                    if let Some(short) = chunk.get(i) {
                        if !noise.is_empty() && noise != "0" {
                            user_noise.push((short.clone(), noise));
                        }
                    }
                }
            }
        }
    }
    let mut group_noise: Vec<(String, String)> = Vec::new();
    for chunk in groups.chunks(500) {
        if let Ok(r) = api.get_noise_id(&[], chunk).await {
            if let Some(gids) = r.get("gids").and_then(Value::as_array) {
                for (i, nz) in gids.iter().enumerate() {
                    // id nhóm có thể kèm tiền tố 'g' → strip. GIỮ dạng gốc (có thể ÂM do znoise trả
                    // i64-wrapped) để step 3 thử cả dạng gốc lẫn u64.
                    let noise = noise_str(nz).trim_start_matches('g').to_string();
                    if let Some(short) = chunk.get(i) {
                        if !noise.is_empty() && noise != "0" {
                            group_noise.push((short.clone(), noise));
                        }
                    }
                }
            }
        }
    }
    log(&format!("znoise: {} người + {} nhóm có id dài.", user_noise.len(), group_noise.len()));

    // 2) getUserInfo(noise) lô 50 → tên/avatar; lưu theo noise (realtime) + short (sync).
    let noise_to_short: std::collections::HashMap<String, String> =
        user_noise.iter().map(|(s, n)| (n.clone(), s.clone())).collect();
    let noise_ids: Vec<String> = user_noise.iter().map(|(_, n)| n.clone()).collect();
    let mut resolved_users = Vec::new();
    for chunk in noise_ids.chunks(50) {
        let result = match api.get_user_infos(chunk).await {
            Ok(r) => r,
            Err(_) => continue,
        };
        let changed = match result.get("changed_profiles") {
            Some(c) if c.as_object().map(|m| !m.is_empty()).unwrap_or(false) => c,
            _ => continue,
        };
        store_user_info(store, changed).await; // theo id noise (cho realtime)
        if let Value::Object(map) = changed {
            for (nid, prof) in map {
                let clean = nid.split('_').next().unwrap_or(nid);
                if let Some(short) = noise_to_short.get(clean) {
                    store
                        .upsert_profile(short, &best_name(prof), &best_avatar(prof), &s(prof, "phoneNumber"), Some(prof))
                        .await;
                    resolved_users.push(short.clone());
                }
            }
        }
    }

    // 3) getGroupInfo → tên/avatar + xác định id CANONICAL. znoise đôi khi trả noise ÂM (i64-wrapped
    //    của u64); get_group_info có thể chỉ chấp nhận ĐÚNG một dạng. → thử CẢ dạng gốc lẫn u64, dùng
    //    dạng nào trả được TÊN làm canonical (lưu tên + rekey tin về đó) → id tin & tên luôn nhất quán.
    let mut resolved_groups = Vec::new();
    let mut group_canonical: Vec<(String, String)> = Vec::new(); // (short, canonical để rekey)
    for (short, noise) in &group_noise {
        // Nhiều nhóm: `short` (id tin backup) CHÍNH LÀ id canonical (get_all_groups + get_group_info
        // nhận được, có tên). znoise lại map nó sang `noise` mà get_group_info TỪ CHỐI (name rỗng) →
        // rekey sang noise sẽ dời tin KHỎI id có tên. Vì vậy thử theo thứ tự: short → noise → u64(noise),
        // dùng id ĐẦU TIÊN get_group_info trả được TÊN làm canonical. Mặc định GIỮ short (không dời).
        let mut cands = vec![short.clone()];
        for c in [noise.clone(), norm_id(noise)] {
            if !cands.contains(&c) {
                cands.push(c);
            }
        }
        let mut canonical = short.clone();
        for cand in &cands {
            if let Ok(info) = api.get_group_info(cand).await {
                let g = unwrap_group(&info, cand);
                let name = best_group_name(g);
                if !name.is_empty() {
                    store_group(store, cand, &info).await;
                    store.upsert_group(short, &name, &best_avatar(g), Some(g)).await;
                    resolved_groups.push(short.clone());
                    canonical = cand.clone();
                    break;
                }
            }
        }
        group_canonical.push((short.clone(), canonical));
    }
    log(&format!("Resolve xong: {} người + {} nhóm (theo id ngắn).", resolved_users.len(), resolved_groups.len()));

    // 3.5) HỢP NHẤT DUAL-ID (nhóm): dời tin từ id NGẮN (backup) → id CANONICAL (dạng mà get_group_info
    //      trả được tên). Tin sync + realtime gộp một hội thoại khớp bản ghi groups có tên.
    let mut rekeyed = 0u64;
    let mut merged_groups = 0usize;
    for (short, canonical) in &group_canonical {
        if short != canonical {
            let moved = store.rekey_group_conv(uid, short, canonical).await;
            if moved > 0 {
                rekeyed += moved;
                merged_groups += 1;
            }
        }
    }
    if rekeyed > 0 {
        log(&format!("Hợp nhất dual-id: dời {rekeyed} tin của {merged_groups} nhóm sang id canonical."));
    }

    // 4) Phát SSE directory cho các id NGẮN vừa resolve (client patch tại chỗ).
    let payload = build_payload(store, &resolved_users, &resolved_groups).await;
    let has = payload["profiles"].as_object().map(|m| !m.is_empty()).unwrap_or(false)
        || payload["groups"].as_object().map(|m| !m.is_empty()).unwrap_or(false);
    if has {
        send_directory(realtime, session_id, payload);
    }
}

/// Nạp sẵn danh bạ + nhóm sau khi đăng nhập (fire-and-forget). Lỗi chỉ log, không chặn login.
///
/// Sau khi nạp xong friends (nhanh) và groups (chậm — gọi get_group_info từng nhóm), phát một
/// SSE event `directory` để client tải lại `/conversations` và hiện tên/avatar — chính xác hơn
/// so với refresh theo lịch cố định (nhiều nhóm có thể mất chục giây).
pub fn populate_directory(store: Store, api: Arc<API>, uid: String, realtime: RealtimeTx, session_id: String) {
    tokio::spawn(populate_directory_inner(store, api, uid, realtime, session_id));
}

/// Phần lõi nạp danh bạ + nhóm (AWAITABLE) — dùng inline sau khi sync để đợi resolve xong.
pub async fn populate_directory_inner(store: Store, api: Arc<API>, uid: String, realtime: RealtimeTx, session_id: String) {
    // Chạy NGAY (dựa trên `profiles`/`messages` đã có từ sync trước) — KHÔNG phụ thuộc mạng/nạp nhóm:
    //  - Hợp nhất dual-id DM (id ngắn → userId dài) để gửi được + gộp lịch sử với tin realtime.
    //  - Dọn lệnh thu hồi cũ (chat.undo object) → đánh dấu tin gốc đã thu hồi.
    let moved = store.consolidate_dm_ids(&uid).await;
    if moved > 0 {
        tracing::info!("[directory] Hợp nhất dual-id DM: dời {moved} tin sang userId dài cho {uid}");
    }
    let undone = store.cleanup_undo_events(&uid).await;
    if undone > 0 {
        tracing::info!("[directory] Dọn {undone} lệnh thu hồi cũ → đánh dấu tin gốc đã thu hồi cho {uid}");
    }
    {
        // Bạn bè → contacts + profiles (nhanh, 1 call). Gửi payload để client patch tên/avatar DM.
        match api.get_all_friends().await {
            Ok(result) => {
                let friends = result.as_array().cloned().unwrap_or_default();
                let uids: Vec<String> = friends.iter().map(|f| s(f, "userId")).filter(|u| !u.is_empty()).collect();
                store_friends(&store, &uid, &friends).await;
                let payload = build_payload(&store, &uids, &[]).await;
                send_directory(&realtime, &session_id, payload);
            }
            Err(e) => tracing::warn!("[directory] get_all_friends lỗi: {e}"),
        }

        // Nhóm → groups (chậm, mỗi nhóm 1 call). Gửi payload theo lô để client patch dần.
        match api.get_all_groups().await {
            Ok(result) => {
                let grid = result.get("gridVerMap").cloned().unwrap_or(Value::Null);
                let ids: Vec<String> = grid
                    .as_object()
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                let mut batch = Vec::new();
                for gid in ids {
                    if let Ok(info) = api.get_group_info(&gid).await {
                        store_group(&store, &gid, &info).await;
                        batch.push(gid);
                        // gửi theo lô 10 để UI cập nhật dần, tránh event quá lớn.
                        if batch.len() >= 10 {
                            let payload = build_payload(&store, &[], &batch).await;
                            send_directory(&realtime, &session_id, payload);
                            batch.clear();
                        }
                    }
                }
                if !batch.is_empty() {
                    let payload = build_payload(&store, &[], &batch).await;
                    send_directory(&realtime, &session_id, payload);
                }
                tracing::info!("[directory] Nạp xong nhóm cho {uid}");
            }
            Err(e) => tracing::warn!("[directory] get_all_groups lỗi: {e}"),
        }
    }

    // Hợp nhất dual-id DM: dời lịch sử sync (id NGẮN) sang `userId` DÀI — id mà tin realtime/echo và
    // API gửi dùng. Nhờ vậy lịch sử + tin mới gộp một hội thoại và GỬI được (id ngắn bị Zalo từ chối).
    // Idempotent (sau lần đầu các conv ngắn rỗng). Dựa trên `profiles` đã có nên không cần sync lại.
}
