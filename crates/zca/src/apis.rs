//! API endpoint methods — port of the `src/apis/*` factory files, implemented as methods on
//! [`API`]. The JS files all follow one shape: build a service URL from `zpwServiceMap`, assemble
//! a `params` object (always including `imei`), AES-encrypt it with the session key, send it as
//! `params=<enc>` (GET query or POST form), then AES-decrypt the response.
//!
//! The helper methods [`API::post_encrypted`] / [`API::get_encrypted`] capture that shape so each
//! endpoint is a few lines, exactly mirroring its TS counterpart.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use tokio::time::{timeout, Duration};

use crate::crypto;
use crate::errors::{Result, ZaloApiError};
use crate::http::{self, make_url, request_multipart, resolve_response, MultipartPart, RequestOptions};
use crate::login::now_ms;

/// `clientId` dạng epoch-ms nhưng KHÔNG BAO GIỜ trùng trong tiến trình: upload/gửi nhiều file SONG SONG
/// có thể rơi cùng một mili-giây → Zalo coi là cùng một tin (dedupe/ghi đè). Tăng dần tối thiểu 1.
fn unique_client_id() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = now_ms();
    let mut prev = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev + 1);
        match LAST.compare_exchange_weak(prev, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(p) => prev = p,
        }
    }
}

/// Số file upload + gửi đồng thời tối đa khi gửi nhiều đính kèm một lượt.
const PARALLEL_UPLOADS: usize = 4;

/// Báo tiến độ tải tệp lên Zalo: `(đã gửi, tổng)` byte của MỌI tệp trong một lần gửi. Gọi sau mỗi khối
/// (chunk) gửi xong — từ nhiều tệp song song nên phải an toàn đa luồng.
pub type UploadProgress = std::sync::Arc<dyn Fn(u64, u64) + Send + Sync>;

/// Bộ đếm byte dùng chung cho các tệp của một lần gửi → gọi [`UploadProgress`].
struct ProgressTicker {
    sent: std::sync::atomic::AtomicU64,
    total: u64,
    cb: UploadProgress,
}

impl ProgressTicker {
    fn add(&self, n: u64) {
        let sent = self.sent.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n;
        (self.cb)(sent.min(self.total), self.total);
    }
}
use crate::models::ThreadType;
use crate::zalo::API;

// Cache id NGẮN (dual-id) → id NOISE DÀI (znoise). Dùng cho qmsgOwner của reply (Zalo cần id dài).
static NOISE_CACHE: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

impl API {
    /// Đổi id NGẮN (dual-id, ≤14 chữ số) sang id NOISE DÀI qua znoise (cache). id đã dài / không
    /// phải số → giữ nguyên. Dùng cho `qmsgOwner`: from_id lưu trong DB có thể là id ngắn, nhưng
    /// endpoint quote của Zalo CHỈ chấp nhận id dài (nếu không → 114 "Tham số không hợp lệ").
    pub async fn resolve_long_id(&self, id: &str) -> String {
        if id.is_empty() || id.len() >= 15 || !id.chars().all(|c| c.is_ascii_digit()) {
            return id.to_string();
        }
        if let Some(v) = NOISE_CACHE.lock().unwrap().get(id) {
            return v.clone();
        }
        if let Ok(v) = self.get_noise_id(&[id.to_string()], &[]).await {
            if let Some(long) = v
                .get("fids")
                .and_then(|f| f.as_array())
                .and_then(|a| a.first())
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                NOISE_CACHE.lock().unwrap().insert(id.to_string(), long.to_string());
                return long.to_string();
            }
        }
        id.to_string()
    }

    // ---- shared helpers -------------------------------------------------------------------

    /// Build `makeURL(zpwServiceMap[key][0] + path)`.
    fn svc(&self, key: &str, path: &str) -> Result<String> {
        let base = self
            .ctx
            .service_url(key)
            .ok_or_else(|| ZaloApiError::new(format!("Missing service url for '{key}'")))?;
        make_url(&self.ctx, &format!("{base}{path}"), &[], true)
    }

    /// AES-encrypt a params object with the session key (`utils.encodeAES(JSON.stringify(params))`).
    fn encrypt_params(&self, params: &Value) -> Result<String> {
        let body = serde_json::to_vec(params)?;
        crypto::encode_aes(self.ctx.secret_key(), &body)
            .ok_or_else(|| ZaloApiError::new("Failed to encrypt params").into())
    }

    /// POST `params=<enc>` as form body, then resolve (AES-decrypt) the response.
    async fn post_encrypted(&self, url: &str, params: Value) -> Result<Value> {
        let enc = self.encrypt_params(&params)?;
        let opts = RequestOptions::post_form(&[("params", enc)]);
        let resp = http::request(&self.ctx, url, opts, false).await?;
        resolve_response(&self.ctx, resp, true).await
    }

    /// GET with `?params=<enc>`, then resolve the response.
    async fn get_encrypted(&self, url: &str, params: Value) -> Result<Value> {
        let enc = self.encrypt_params(&params)?;
        let full = make_url(&self.ctx, url, &[("params", enc)], true)?;
        let resp = http::request(&self.ctx, &full, RequestOptions::get(), false).await?;
        resolve_response(&self.ctx, resp, true).await
    }

    fn imei(&self) -> Value {
        json!(self.ctx.imei)
    }

    // ---- profile / friends ----------------------------------------------------------------

    /// `getUserInfo` — profile(s) by user id.
    pub async fn get_user_info(&self, user_id: &str) -> Result<Value> {
        if user_id.is_empty() {
            return Err(ZaloApiError::new("Missing user id").into());
        }
        let id = if user_id.contains('_') { user_id.to_string() } else { format!("{user_id}_0") };
        let phonebook = self.ctx.extra_ver.get("phonebook").cloned().unwrap_or(json!(0));
        let params = json!({
            "phonebook_version": phonebook,
            "friend_pversion_map": [id],
            "avatar_size": 120,
            "language": self.ctx.language,
            "show_online_status": 1,
            "imei": self.imei(),
        });
        let url = self.svc("profile", "/api/social/friend/getprofiles/v2")?;
        self.post_encrypted(&url, params).await
    }

    /// `getProfiles` cho NHIỀU user cùng lúc — `friend_pversion_map` là mảng id ("<uid>_0").
    /// (`get_user_info` chỉ nhận 1 id; dùng cái này để resolve hàng loạt thành viên nhóm / DM lạ.)
    pub async fn get_user_infos(&self, user_ids: &[String]) -> Result<Value> {
        self.get_user_infos_sized(user_ids, 120).await
    }

    /// Như `get_user_infos` nhưng chọn cỡ avatar trả về (px) — dùng khi cần ảnh đại diện LỚN để xem.
    pub async fn get_user_infos_sized(&self, user_ids: &[String], avatar_size: u32) -> Result<Value> {
        if user_ids.is_empty() {
            return Err(ZaloApiError::new("Missing user ids").into());
        }
        let ids: Vec<String> = user_ids
            .iter()
            .map(|u| if u.contains('_') { u.clone() } else { format!("{u}_0") })
            .collect();
        let phonebook = self.ctx.extra_ver.get("phonebook").cloned().unwrap_or(json!(0));
        let params = json!({
            "phonebook_version": phonebook,
            "friend_pversion_map": ids,
            "avatar_size": avatar_size,
            "language": self.ctx.language,
            "show_online_status": 1,
            "imei": self.imei(),
        });
        let url = self.svc("profile", "/api/social/friend/getprofiles/v2")?;
        self.post_encrypted(&url, params).await
    }

    /// `getAllFriends`.
    pub async fn get_all_friends(&self) -> Result<Value> {
        let params = json!({
            "incInvalid": 1,
            "page": 1,
            "count": 20000,
            "avatar_size": 240,
            "actiontime": 0,
            "imei": self.imei(),
        });
        let url = self.svc("profile", "/api/social/friend/getfriends")?;
        self.get_encrypted(&url, params).await
    }

    /// `getFriendProfile` (getprofiles **v1**, GET) — `{avatar_size, friend_ids:[…]}` (id TRẦN, không
    /// `_0`, không phonebook_version). Resolve được OA / người lạ mà v2 trả 114.
    pub async fn get_profiles_v1(&self, user_ids: &[String]) -> Result<Value> {
        if user_ids.is_empty() {
            return Err(ZaloApiError::new("Missing user ids").into());
        }
        let ids: Vec<String> =
            user_ids.iter().map(|u| u.split('_').next().unwrap_or(u).to_string()).collect();
        let params = json!({ "avatar_size": 120, "friend_ids": ids });
        let url = self.svc("profile", "/api/social/friend/getprofiles")?;
        self.get_encrypted(&url, params).await
    }

    /// `getNoiseId` (znoise) — đổi **ID GỐC** (id NGẮN trong tin/backup: `uidFrom`, `idTo`, tên file
    /// backup) → **ID NOISE** (snowflake DÀI mà `getUserInfo`/`getGroupInfo` dùng). Đây là cầu nối
    /// dual-id: có noise id rồi mới resolve được tên/avatar.
    ///
    /// - `fids`/`gids` gửi dạng SỐ (parseInt), bỏ id không phải số. Trả `{fids:[noise…], gids:[…]}`
    ///   ĐÚNG thứ tự đầu vào (id nhóm có thể kèm tiền tố `g` → strip).
    /// - Domain `zwid.api.zalo.me` KHÔNG nhận cookie jar mặc định → phải gắn **cookie auth gộp**
    ///   (chat.zalo.me + zalo.me + id.zalo.me, bắt buộc có `zpw_sek`), giống lúc tải blob trans-bin.
    pub async fn get_noise_id(&self, user_ids: &[String], group_ids: &[String]) -> Result<Value> {
        // id Zalo là u64 (có id > 2^63) → parse u64, KHÔNG dùng i64 (sẽ loại/âm id lớn).
        let to_nums = |ids: &[String]| -> Vec<u64> {
            ids.iter()
                .filter_map(|s| s.split('_').next().unwrap_or(s).parse::<u64>().ok())
                .collect()
        };
        let fids = to_nums(user_ids);
        let gids = to_nums(group_ids);
        if fids.is_empty() && gids.is_empty() {
            return Err(ZaloApiError::new("Missing ids").into());
        }
        let mut params = serde_json::Map::new();
        if !fids.is_empty() {
            params.insert("fids".into(), json!(fids));
        }
        if !gids.is_empty() {
            params.insert("gids".into(), json!(gids));
        }
        let enc = self.encrypt_params(&Value::Object(params))?;
        let url = make_url(&self.ctx, "https://zwid.api.zalo.me/api/znoise", &[], true)?;
        let mut opts = RequestOptions::post_form(&[("params", enc)]);
        // Ghi đè Cookie bằng cookie auth gộp (jar mặc định thiếu zpw_sek cho domain zwid).
        opts.headers.push(("Cookie".into(), self.ctx.cookie.merged_auth_cookie()));
        let resp = http::request(&self.ctx, &url, opts, false).await?;
        resolve_response(&self.ctx, resp, true).await
    }

    /// `getMultiZEnterpriseProfileInfo` — profiles for **Official Accounts (OA) / doanh nghiệp**.
    /// getprofiles/v2 (endpoint bạn bè) KHÔNG resolve OA (trả lỗi 114); endpoint này nhận `{uids:[…]}`
    /// (id trần, KHÔNG `_0`) và trả map `{uid: {…name/avatar…}}`. Official app chunk 50 id/lần.
    pub async fn get_enterprise_profiles(&self, uids: &[String]) -> Result<Value> {
        if uids.is_empty() {
            return Err(ZaloApiError::new("Missing uids").into());
        }
        let params = json!({ "uids": uids });
        let url = self.svc("profile", "/api/enterprise/profiles")?;
        self.post_encrypted(&url, params).await
    }

    /// `fetchAccountInfo` — GET, no params.
    pub async fn fetch_account_info(&self) -> Result<Value> {
        let url = self.svc("profile", "/api/social/profile/me-v2")?;
        let resp = http::request(&self.ctx, &url, RequestOptions::get(), false).await?;
        resolve_response(&self.ctx, resp, true).await
    }

    /// `findUser` — by phone number. Tolerates error code 216 (returns data anyway, like the TS).
    pub async fn find_user(&self, phone: &str) -> Result<Value> {
        if phone.is_empty() {
            return Err(ZaloApiError::new("Missing phoneNumber").into());
        }
        let mut phone = phone.to_string();
        if phone.starts_with('0') && self.ctx.language == "vi" {
            phone = format!("84{}", &phone[1..]);
        }
        let params = json!({
            "phone": phone,
            "avatar_size": 240,
            "language": self.ctx.language,
            "imei": self.imei(),
            "reqSrc": 40,
        });
        let url = self.svc("friend", "/api/friend/profile/get")?;
        // Matches findUser's tolerance of code 216.
        match self.get_encrypted(&url, params).await {
            Ok(v) => Ok(v),
            Err(crate::errors::Error::Api(e)) if e.code == Some(216) => Ok(Value::Null),
            Err(e) => Err(e),
        }
    }

    /// `findUserByUsername` — link `zalo.me/<username>`. Trả profile cơ bản (`uid`, `display_name`…).
    pub async fn find_user_by_username(&self, username: &str) -> Result<Value> {
        if username.is_empty() {
            return Err(ZaloApiError::new("Missing username").into());
        }
        let params = json!({ "user_name": username, "avatar_size": 240 });
        let url = self.svc("friend", "/api/friend/search/by-user-name")?;
        self.get_encrypted(&url, params).await
    }

    /// `convertOAIds` — id công khai của Official Account (link `zalo.me/<oaId>`) → uid nội bộ
    /// dùng để chat / lấy profile. Giống Zalo PC (`/api/social/oa/convertid`).
    pub async fn convert_oa_ids(&self, oa_ids: &[String]) -> Result<Value> {
        if oa_ids.is_empty() {
            return Err(ZaloApiError::new("Missing oa ids").into());
        }
        let params = json!({ "oa_ids": oa_ids });
        let url = self.svc("profile", "/api/social/oa/convertid")?;
        self.get_encrypted(&url, params).await
    }

    /// `sendFriendRequest`.
    ///
    /// `reqsrc` = NGUỒN lời mời (Zalo PC `FRIEND_REQUEST_SRC_*`: 30 trò chuyện, 31 nhóm chung, 32 danh
    /// thiếp, 40 form tìm bạn, 85 tìm SĐT, 91/92 link zalo.me SĐT/username…). Người nhận có thể chỉ nhận
    /// lời mời từ một số nguồn (sai nguồn → lỗi 251). `src_params` đi kèm nguồn (vd `{groupId}`).
    pub async fn send_friend_request(
        &self,
        msg: &str,
        user_id: &str,
        reqsrc: i64,
        src_params: Option<&Value>,
    ) -> Result<Value> {
        let mut params = json!({
            "toid": user_id,
            "msg": msg,
            "reqsrc": reqsrc,
            "imei": self.imei(),
            "language": self.ctx.language,
        });
        if let Some(p) = src_params.filter(|p| !p.is_null()) {
            params["srcParams"] = json!(serde_json::to_string(p)?);
        }
        let url = self.svc("friend", "/api/friend/sendreq")?;
        self.post_encrypted(&url, params).await
    }

    /// `getFriendRequestStatus`.
    pub async fn get_friend_request_status(&self, user_id: &str) -> Result<Value> {
        let params = json!({ "fid": user_id, "imei": self.imei() });
        let url = self.svc("friend", "/api/friend/reqstatus")?;
        self.get_encrypted(&url, params).await
    }

    // ---- groups ---------------------------------------------------------------------------

    /// `getAllGroups` — GET, no params.
    pub async fn get_all_groups(&self) -> Result<Value> {
        let url = self.svc("group_poll", "/api/group/getlg/v4")?;
        let resp = http::request(&self.ctx, &url, RequestOptions::get(), false).await?;
        resolve_response(&self.ctx, resp, true).await
    }

    /// `getGroupInfo` — one group.
    pub async fn get_group_info(&self, group_id: &str) -> Result<Value> {
        let grid_ver_map = serde_json::to_string(&json!({ group_id: -1 }))?;
        let params = json!({ "gridVerMap": grid_ver_map, "imei": self.imei() });
        let url = self.svc("group", "/api/group/getmg-v2")?;
        self.post_encrypted(&url, params).await
    }

    /// `getGroupChatHistory` — lịch sử tin GẦN NHẤT của một nhóm (GET /api/group/history {grid,count}).
    /// Trả `data` chứa `groupMsgs` (hoặc data là chuỗi JSON). Dùng để BÙ tin nhóm đã lỡ khi server
    /// offline lâu (websocket backlog cmd 511 không trả được khoảng thiếu đó).
    pub async fn get_group_chat_history(&self, group_id: &str, count: i64) -> Result<Value> {
        let params = json!({ "grid": group_id, "count": count });
        let url = self.svc("group", "/api/group/history")?;
        self.get_encrypted(&url, params).await
    }

    /// `getGroupMembersInfo` — accepts a member id or array of ids.
    pub async fn get_group_members_info(&self, member_id: Value) -> Result<Value> {
        let ids: Vec<String> = to_id_vec(&member_id)
            .into_iter()
            .map(|id| if id.ends_with("_0") { id } else { format!("{id}_0") })
            .collect();
        let params = json!({ "friend_pversion_map": ids });
        let url = self.svc("profile", "/api/social/group/members")?;
        self.get_encrypted(&url, params).await
    }

    /// `createGroup`.
    pub async fn create_group(&self, payload: Value) -> Result<Value> {
        let members = to_id_vec(payload.get("members").unwrap_or(&Value::Null));
        if members.is_empty() {
            return Err(ZaloApiError::new("Group must have at least one member").into());
        }
        let name = payload.get("name").and_then(|n| n.as_str()).map(|s| s.to_string());
        let params = json!({
            "clientId": now_ms(),
            "gname": name.unwrap_or_else(|| now_ms().to_string()),
            "gdesc": Value::Null,
            "members": members,
            "membersTypes": members.iter().map(|_| -1).collect::<Vec<_>>(),
            "nameChanged": if payload.get("name").is_some() { 1 } else { 0 },
            "createLink": 1,
            "clientLang": self.ctx.language,
            "imei": self.imei(),
            "zsource": 601,
        });
        let url = self.svc("group", "/api/group/create/v2")?;
        self.get_encrypted(&url, params).await
    }

    /// `addUserToGroup`.
    pub async fn add_user_to_group(&self, member_id: Value, group_id: &str) -> Result<Value> {
        let members = to_id_vec(&member_id);
        let params = json!({
            "grid": group_id,
            "members": members,
            "membersTypes": members.iter().map(|_| -1).collect::<Vec<_>>(),
            "imei": self.imei(),
            "clientLang": self.ctx.language,
        });
        let url = self.svc("group", "/api/group/invite/v2")?;
        self.post_encrypted(&url, params).await
    }

    /// `removeUserFromGroup`.
    pub async fn remove_user_from_group(&self, member_id: Value, group_id: &str) -> Result<Value> {
        let params = json!({
            "grid": group_id,
            "members": to_id_vec(&member_id),
            "imei": self.imei(),
        });
        let url = self.svc("group", "/api/group/kickout")?;
        self.post_encrypted(&url, params).await
    }

    /// `disperseGroup`.
    pub async fn disperse_group(&self, group_id: &str) -> Result<Value> {
        let params = json!({ "grid": group_id, "imei": self.imei() });
        let url = self.svc("group", "/api/group/disperse")?;
        self.post_encrypted(&url, params).await
    }

    /// `leaveGroup` — rời nhóm. `silent` = rời trong im lặng (nhóm không hiện thông báo "… đã rời nhóm").
    pub async fn leave_group(&self, group_id: &str, silent: bool) -> Result<Value> {
        let params = json!({
            "grids": [group_id], // API chỉ nhận mỗi lần một nhóm
            "imei": self.imei(),
            "silent": if silent { 1 } else { 0 },
            "language": self.ctx.language,
        });
        let url = self.svc("group", "/api/group/leave")?;
        self.post_encrypted(&url, params).await
    }

    /// `changeGroupName`.
    pub async fn change_group_name(&self, group_id: &str, name: &str) -> Result<Value> {
        let gname = if name.is_empty() { now_ms().to_string() } else { name.to_string() };
        let params = json!({ "grid": group_id, "gname": gname, "imei": self.imei() });
        let url = self.svc("group", "/api/group/updateinfo")?;
        self.post_encrypted(&url, params).await
    }

    /// `changeGroupAvatar` — upload `image` bytes as the group's avatar (multipart `fileContent`).
    pub async fn change_group_avatar(&self, group_id: &str, image: Vec<u8>) -> Result<Value> {
        let (w, h) = image_dims(&image).unwrap_or((1080, 1080));
        let params = json!({
            "grid": group_id,
            "avatarSize": 120,
            "clientId": format!("g{group_id}{}", full_time_from_ms(now_ms())),
            "imei": self.imei(),
            "originWidth": w,
            "originHeight": h,
        });
        let enc = self.encrypt_params(&params)?;
        let base = self.ctx.service_url("file").ok_or_else(|| ZaloApiError::new("Missing service url for 'file'"))?;
        let url = make_url(&self.ctx, &format!("{base}/api/group/upavatar"), &[("params", enc)], true)?;
        let parts = vec![MultipartPart {
            name: "fileContent".into(),
            filename: "blob".into(),
            content_type: "image/jpeg".into(),
            bytes: image,
        }];
        let resp = request_multipart(&self.ctx, &url, parts).await?;
        resolve_response(&self.ctx, resp, true).await
    }

    /// Upload one IMAGE (jpg/png/webp) in chunks → `{ photoId, normalUrl, hdUrl, thumbUrl,
    /// width, height, totalSize }`. Images resolve synchronously (no websocket callback needed,
    /// unlike video/file which await the `file_done` control event).
    pub async fn upload_attachment_image(
        &self,
        bytes: Vec<u8>,
        file_name: &str,
        thread_id: &str,
        is_group: bool,
    ) -> Result<Value> {
        self.upload_image_tracked(bytes, file_name, thread_id, is_group, None).await
    }

    async fn upload_image_tracked(
        &self,
        bytes: Vec<u8>,
        file_name: &str,
        thread_id: &str,
        is_group: bool,
        progress: Option<&ProgressTicker>,
    ) -> Result<Value> {
        let total_size = bytes.len() as i64;
        let chunk_size = self
            .ctx
            .settings
            .get("features")
            .and_then(|f| f.get("sharefile"))
            .and_then(|s| s.get("chunk_size_file"))
            .and_then(|v| v.as_i64())
            .filter(|&n| n > 0)
            .unwrap_or(2 * 1024 * 1024);
        let total_chunk = ((total_size + chunk_size - 1) / chunk_size).max(1);
        let (w, h) = image_dims(&bytes).unwrap_or((0, 0));
        let client_id = unique_client_id();

        let base = self.ctx.service_url("file").ok_or_else(|| ZaloApiError::new("Missing service url for 'file'"))?;
        let dest = if is_group { "group" } else { "message" };
        let type_param = if is_group { "11" } else { "2" };

        let mut last: Value = Value::Null;
        for i in 0..total_chunk {
            let mut params = json!({
                "totalChunk": total_chunk,
                "fileName": file_name,
                "clientId": client_id,
                "totalSize": total_size,
                "imei": self.imei(),
                "isE2EE": 0,
                "jxl": 0,
                "chunkId": i + 1,
            });
            if is_group {
                params["grid"] = json!(thread_id);
            } else {
                params["toid"] = json!(thread_id);
            }
            let enc = self.encrypt_params(&params)?;
            let url = make_url(
                &self.ctx,
                &format!("{base}/api/{dest}/photo_original/upload"),
                &[("type", type_param.to_string()), ("params", enc)],
                true,
            )?;
            let start = (i * chunk_size) as usize;
            let end = ((i + 1) * chunk_size).min(total_size) as usize;
            let parts = vec![MultipartPart {
                name: "chunkContent".into(),
                filename: file_name.to_string(),
                content_type: "application/octet-stream".into(),
                bytes: bytes[start..end].to_vec(),
            }];
            let resp = request_multipart(&self.ctx, &url, parts).await?;
            last = resolve_response(&self.ctx, resp, true).await?;
            if let Some(p) = progress {
                p.add((end - start) as u64);
            }
        }

        // The final chunk carries photoId + the image URLs.
        Ok(json!({
            "fileType": "image",
            "photoId": last.get("photoId").cloned().unwrap_or(Value::Null),
            "normalUrl": last.get("normalUrl").cloned().unwrap_or(Value::Null),
            "hdUrl": last.get("hdUrl").cloned().unwrap_or(Value::Null),
            "thumbUrl": last.get("thumbUrl").cloned().unwrap_or(Value::Null),
            "finished": last.get("finished").cloned().unwrap_or(json!(1)),
            "width": w,
            "height": h,
            "totalSize": total_size,
        }))
    }

    /// Send an already-uploaded image as a photo message. `desc` = caption. `group_layout`
    /// `(layoutId, idInGroup, total)` groups ≥2 images into one media cluster.
    #[allow(clippy::too_many_arguments)]
    async fn send_uploaded_image(
        &self,
        up: &Value,
        thread_id: &str,
        is_group: bool,
        desc: &str,
        ttl: i64,
        group_layout: Option<(String, i64, i64)>,
    ) -> Result<Value> {
        let normal_url = up.get("normalUrl").cloned().unwrap_or(Value::Null);
        let mut params = json!({
            "photoId": up.get("photoId").cloned().unwrap_or(Value::Null),
            "clientId": unique_client_id().to_string(),
            "desc": desc,
            "width": up.get("width").cloned().unwrap_or(json!(0)),
            "height": up.get("height").cloned().unwrap_or(json!(0)),
            "rawUrl": normal_url.clone(),
            "hdUrl": up.get("hdUrl").cloned().unwrap_or(Value::Null),
            "thumbUrl": up.get("thumbUrl").cloned().unwrap_or(Value::Null),
            "hdSize": up.get("totalSize").map(|v| v.to_string()).unwrap_or_default(),
            "zsource": -1,
            "ttl": ttl,
            "jcp": "{\"convertible\":\"jxl\"}",
        });
        if let Some((layout_id, id_in_group, total)) = group_layout {
            params["groupLayoutId"] = json!(layout_id);
            params["isGroupLayout"] = json!(1);
            params["idInGroup"] = json!(id_in_group);
            params["totalItemInGroup"] = json!(total);
            params["extMsgProp"] = json!(format!(
                "{{\"groupMediaMsg\":{{\"groupLayoutId\":\"{layout_id}\"}}}}"
            ));
        }
        if is_group {
            params["grid"] = json!(thread_id);
            params["oriUrl"] = normal_url;
        } else {
            params["toid"] = json!(thread_id);
            params["normalUrl"] = normal_url;
        }
        let base = self.ctx.service_url("file").ok_or_else(|| ZaloApiError::new("Missing service url for 'file'"))?;
        let dest = if is_group { "group" } else { "message" };
        let url = make_url(&self.ctx, &format!("{base}/api/{dest}/photo_original/send"), &[("nretry", "0".to_string())], true)?;
        self.post_encrypted(&url, params).await
    }

    /// Upload one VIDEO/FILE in chunks, then wait for the websocket `file_done` control event to
    /// learn its `fileUrl`. `file_type` is "video" or "others". Requires the realtime listener to
    /// be running (it is for an active session).
    async fn upload_attachment_file(
        &self,
        bytes: Vec<u8>,
        file_name: &str,
        thread_id: &str,
        is_group: bool,
        file_type: &str,
        progress: Option<&ProgressTicker>,
    ) -> Result<Value> {
        // Subscribe BEFORE uploading so we don't miss the file_done push.
        let mut rx = self.listener.subscribe();

        let total_size = bytes.len() as i64;
        let chunk_size = self
            .ctx
            .settings
            .get("features")
            .and_then(|f| f.get("sharefile"))
            .and_then(|s| s.get("chunk_size_file"))
            .and_then(|v| v.as_i64())
            .filter(|&n| n > 0)
            .unwrap_or(2 * 1024 * 1024);
        let total_chunk = ((total_size + chunk_size - 1) / chunk_size).max(1);
        let client_id = unique_client_id();

        let base = self.ctx.service_url("file").ok_or_else(|| ZaloApiError::new("Missing service url for 'file'"))?;
        let dest = if is_group { "group" } else { "message" };
        let type_param = if is_group { "11" } else { "2" };

        let mut file_id = String::new();
        for i in 0..total_chunk {
            let mut params = json!({
                "totalChunk": total_chunk,
                "fileName": file_name,
                "clientId": client_id,
                "totalSize": total_size,
                "imei": self.imei(),
                "isE2EE": 0,
                "jxl": 0,
                "chunkId": i + 1,
            });
            if is_group {
                params["grid"] = json!(thread_id);
            } else {
                params["toid"] = json!(thread_id);
            }
            let enc = self.encrypt_params(&params)?;
            let url = make_url(
                &self.ctx,
                &format!("{base}/api/{dest}/asyncfile/upload"),
                &[("type", type_param.to_string()), ("params", enc)],
                true,
            )?;
            let start = (i * chunk_size) as usize;
            let end = ((i + 1) * chunk_size).min(total_size) as usize;
            let parts = vec![MultipartPart {
                name: "chunkContent".into(),
                filename: file_name.to_string(),
                content_type: "application/octet-stream".into(),
                bytes: bytes[start..end].to_vec(),
            }];
            let resp = request_multipart(&self.ctx, &url, parts).await?;
            let data = resolve_response(&self.ctx, resp, true).await?;
            if let Some(p) = progress {
                p.add((end - start) as u64);
            }
            if let Some(fid) = data.get("fileId").map(value_to_plain_string) {
                if !fid.is_empty() && fid != "-1" {
                    file_id = fid;
                }
            }
        }
        if file_id.is_empty() {
            return Err(ZaloApiError::new("upload: no fileId returned").into());
        }

        // Await the file_done websocket push (listener emits Other{"upload_attachment", {fileUrl, fileId}}).
        let file_url = self.wait_file_done(&mut rx, &file_id, Duration::from_secs(60)).await?;
        let checksum = crypto::md5_hex(&bytes);

        Ok(json!({
            "fileType": file_type,
            "fileId": file_id,
            "fileUrl": file_url,
            "checksum": checksum,
            "totalSize": total_size,
            "fileName": file_name,
            "clientFileId": client_id,
        }))
    }

    /// Wait on the listener broadcast for the `file_done` push matching `file_id`; returns `fileUrl`.
    async fn wait_file_done(
        &self,
        rx: &mut tokio::sync::broadcast::Receiver<crate::listen::ListenerEvent>,
        file_id: &str,
        dur: Duration,
    ) -> Result<String> {
        use crate::listen::ListenerEvent;
        let start = std::time::Instant::now();
        loop {
            let remaining = dur.checked_sub(start.elapsed()).ok_or_else(|| {
                ZaloApiError::new("Timed out waiting for upload file_done event")
            })?;
            match timeout(remaining, rx.recv()).await {
                Err(_) => return Err(ZaloApiError::new("Timed out waiting for upload file_done event").into()),
                Ok(Err(_)) => continue,
                Ok(Ok(ListenerEvent::Other { event, data })) if event == "upload_attachment" => {
                    let fid = data.get("fileId").map(value_to_plain_string).unwrap_or_default();
                    if fid == file_id {
                        return Ok(data.get("fileUrl").and_then(|v| v.as_str()).unwrap_or_default().to_string());
                    }
                }
                Ok(Ok(_)) => continue,
            }
        }
    }

    /// Send an already-uploaded video/file as an async-file message.
    async fn send_uploaded_file(
        &self,
        up: &Value,
        thread_id: &str,
        is_group: bool,
        ttl: i64,
    ) -> Result<Value> {
        let file_name = up.get("fileName").and_then(|v| v.as_str()).unwrap_or_default();
        let ext = file_name.rsplit('.').next().filter(|e| *e != file_name).unwrap_or("");
        let mut params = json!({
            "fileId": up.get("fileId").cloned().unwrap_or(Value::Null),
            "checksum": up.get("checksum").cloned().unwrap_or(Value::Null),
            "checksumSha": "",
            "extention": ext,
            "totalSize": up.get("totalSize").cloned().unwrap_or(json!(0)),
            "fileName": file_name,
            "clientId": up.get("clientFileId").cloned().unwrap_or(json!(unique_client_id())),
            "fType": 1,
            "fileCount": 0,
            "fdata": "{}",
            "fileUrl": up.get("fileUrl").cloned().unwrap_or(Value::Null),
            "zsource": -1,
            "ttl": ttl,
        });
        if is_group {
            params["grid"] = json!(thread_id);
        } else {
            params["toid"] = json!(thread_id);
        }
        let base = self.ctx.service_url("file").ok_or_else(|| ZaloApiError::new("Missing service url for 'file'"))?;
        let dest = if is_group { "group" } else { "message" };
        let url = make_url(&self.ctx, &format!("{base}/api/{dest}/asyncfile/msg"), &[("nretry", "0".to_string())], true)?;
        self.post_encrypted(&url, params).await
    }

    /// `enableGroupLink`.
    pub async fn enable_group_link(&self, group_id: &str) -> Result<Value> {
        let params = json!({ "grid": group_id, "imei": self.imei() });
        let url = self.svc("group", "/api/group/link/new")?;
        self.get_encrypted(&url, params).await
    }

    // ---- labels / polls -------------------------------------------------------------------

    /// `getLabels` — parses the nested `labelData` JSON string, like the TS callback.
    pub async fn get_labels(&self) -> Result<Value> {
        let params = json!({ "imei": self.imei() });
        let url = self.svc("label", "/api/convlabel/get")?;
        let mut data = self.get_encrypted(&url, params).await?;
        if let Some(s) = data.get("labelData").and_then(|v| v.as_str()) {
            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                data["labelData"] = parsed;
            }
        }
        Ok(data)
    }

    // ---- quick messages (tin nhắn nhanh) ---------------------------------------------------

    /// `getQuickMessageList` — danh sách tin nhắn nhanh của tài khoản.
    /// Trả `{ cursor, version, items: [QuickMessage] }` (xem `models/QuickMessage.ts`).
    pub async fn get_quick_message_list(&self) -> Result<Value> {
        let params = json!({ "version": 0, "lang": 0, "imei": self.imei() });
        let url = self.svc("quick_message", "/api/quickmessage/list")?;
        self.get_encrypted(&url, params).await
    }

    /// `addQuickMessage` — tạo tin nhắn nhanh dạng TEXT (`type` 0).
    /// Dạng media (`type` 1) chưa hỗ trợ vì chưa port `uploadProductPhoto`.
    pub async fn add_quick_message(&self, keyword: &str, title: &str) -> Result<Value> {
        let params = json!({
            "keyword": keyword,
            "message": { "title": title, "params": "" },
            "type": 0,
            "imei": self.imei(),
        });
        let url = self.svc("quick_message", "/api/quickmessage/create")?;
        self.get_encrypted(&url, params).await
    }

    /// `updateQuickMessage` — sửa tin nhắn nhanh dạng TEXT theo `item_id`.
    pub async fn update_quick_message(&self, item_id: i64, keyword: &str, title: &str) -> Result<Value> {
        let params = json!({
            "itemId": item_id,
            "keyword": keyword,
            "message": { "title": title, "params": "" },
            "type": 0,
        });
        let url = self.svc("quick_message", "/api/quickmessage/update")?;
        self.get_encrypted(&url, params).await
    }

    /// `removeQuickMessage` — xoá một hoặc nhiều tin nhắn nhanh theo id.
    pub async fn remove_quick_message(&self, item_ids: Vec<i64>) -> Result<Value> {
        let params = json!({ "itemIds": item_ids });
        let url = self.svc("quick_message", "/api/quickmessage/delete")?;
        self.get_encrypted(&url, params).await
    }

    /// `createPoll` — poll fields may be top-level or nested under `options` (server handler nests
    /// `{question, options, expiredTime, ...}` under `options`, with `groupId` top-level).
    pub async fn create_poll(&self, payload: Value) -> Result<Value> {
        let opts = payload.get("options").filter(|v| v.is_object());
        let field = |k: &str| payload.get(k).or_else(|| opts.and_then(|o| o.get(k))).cloned();
        let bool_field = |k: &str| field(k).and_then(|v| v.as_bool()).unwrap_or(false);
        // `options` (the poll choices array) lives under the nested object when present.
        let choices = opts
            .and_then(|o| o.get("options"))
            .or_else(|| payload.get("options").filter(|v| v.is_array()))
            .cloned()
            .unwrap_or(json!([]));
        let params = json!({
            "group_id": payload.get("groupId").cloned().unwrap_or(Value::Null),
            "question": field("question").unwrap_or(Value::Null),
            "options": choices,
            "expired_time": field("expiredTime").and_then(|v| v.as_i64()).unwrap_or(0),
            "pinAct": bool_field("pinAct"),
            "allow_multi_choices": bool_field("allowMultiChoices"),
            "allow_add_new_option": bool_field("allowAddNewOption"),
            "is_hide_vote_preview": bool_field("hideVotePreview"),
            "is_anonymous": bool_field("isAnonymous"),
            "poll_type": 0,
            "src": 1,
            "imei": self.imei(),
        });
        let url = self.svc("group", "/api/poll/create")?;
        self.post_encrypted(&url, params).await
    }

    /// `getPollDetail`.
    pub async fn get_poll_detail(&self, poll_id: &str) -> Result<Value> {
        let params = json!({ "poll_id": poll_id, "imei": self.imei() });
        let url = self.svc("group", "/api/poll/detail")?;
        self.post_encrypted(&url, params).await
    }

    /// `lockPoll`.
    pub async fn lock_poll(&self, poll_id: &str) -> Result<Value> {
        let params = json!({ "poll_id": poll_id, "imei": self.imei() });
        let url = self.svc("group", "/api/poll/end")?;
        self.post_encrypted(&url, params).await
    }

    // ---- stickers -------------------------------------------------------------------------

    /// `getStickers` — suggested stickers by keyword (returns the raw list; the TS maps ids).
    pub async fn get_stickers(&self, keyword: &str) -> Result<Value> {
        if keyword.is_empty() {
            return Err(ZaloApiError::new("Missing keyword").into());
        }
        let params = json!({ "keyword": keyword, "gif": 1, "guggy": 0, "imei": self.imei() });
        let url = self.svc("sticker", "/api/message/sticker/suggest/stickers")?;
        let data = self.get_encrypted(&url, params).await?;
        // Flatten `sugg_sticker[].sticker_id` → array of ids (matches the TS resolve callback).
        let ids: Vec<i64> = data
            .get("sugg_sticker")
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|s| s.get("sticker_id").and_then(|v| v.as_i64())).collect())
            .unwrap_or_default();
        Ok(json!(ids))
    }

    /// `getStickersDetail` — one request per id (`sid` is a single number), results aggregated.
    pub async fn get_stickers_detail(&self, sticker_id: Value) -> Result<Value> {
        let ids = to_id_vec(&sticker_id);
        if ids.is_empty() {
            return Err(ZaloApiError::new("Missing sticker id").into());
        }
        let url = self.svc("sticker", "/api/message/sticker/sticker_detail")?;
        let mut out: Vec<Value> = Vec::new();
        for id in ids {
            let sid: i64 = id.parse().unwrap_or(0);
            let v = self.get_encrypted(&url, json!({ "sid": sid })).await?;
            match v {
                Value::Array(a) => out.extend(a),
                other if !other.is_null() => out.push(other),
                _ => {}
            }
        }
        Ok(json!(out))
    }

    /// `sendSticker` — sticker `{id, cateId, type}` lives under `payload.sticker` (server handler),
    /// with a `stickerId/cateId/stickerType` top-level fallback. Zalo needs these as NUMBERS.
    pub async fn send_sticker(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let is_group = payload_is_group(&payload);
        let sticker = payload.get("sticker");
        // Read a numeric field from sticker.{id,cateId,type} first, then the flat alias.
        let num = |nested: &str, flat: &str| -> i64 {
            let v = sticker.and_then(|s| s.get(nested)).or_else(|| payload.get(flat));
            match v {
                Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
                Some(Value::String(s)) => s.parse().unwrap_or(0),
                _ => 0,
            }
        };
        let mut params = json!({
            "stickerId": num("id", "stickerId"),
            "cateId": num("cateId", "cateId"),
            "type": num("type", "stickerType"),
            "clientId": now_ms(),
            "imei": self.imei(),
            "zsource": 101,
        });
        if is_group {
            params["grid"] = json!(thread_id);
        } else {
            params["toid"] = json!(thread_id);
        }
        let (key, path) = if is_group { ("group", "/api/group/sticker") } else { ("chat", "/api/message/sticker") };
        let base = self
            .ctx
            .service_url(key)
            .ok_or_else(|| ZaloApiError::new(format!("Missing service url for '{key}'")))?;
        let url = make_url(&self.ctx, &format!("{base}{path}"), &[("nretry", "0".to_string())], true)?;
        self.post_encrypted(&url, params).await
    }

    // ---- kho sticker + GIF (các API app Zalo PC dùng cho bảng chọn sticker/GIF) --------------

    /// GET `sticker` service với `params` là CHUỖI THÔ đã mã hoá (app chính mã hoá cả chuỗi rỗng).
    async fn sticker_get_raw(&self, path: &str, raw_params: &str) -> Result<Value> {
        let enc = crypto::encode_aes(self.ctx.secret_key(), raw_params.as_bytes())
            .ok_or_else(|| ZaloApiError::new("Failed to encrypt params"))?;
        let url = self.svc("sticker", path)?;
        let full = make_url(&self.ctx, &url, &[("params", enc)], true)?;
        let resp = http::request(&self.ctx, &full, RequestOptions::get(), false).await?;
        resolve_response(&self.ctx, resp, true).await
    }

    /// `getStickerCatsV2` — danh sách bộ sticker (của tôi + gợi ý).
    pub async fn get_sticker_categories(&self) -> Result<Value> {
        match self.sticker_get_raw("/api/message/sticker/category/list/v2", "").await {
            Ok(v) => Ok(v),
            Err(_) => self.sticker_get_raw("/api/message/sticker/category/list", "").await,
        }
    }

    /// `getStickerCategoryDetail` — các sticker của một bộ.
    pub async fn get_sticker_category_stickers(&self, cate_id: i64) -> Result<Value> {
        self.sticker_get_raw("/api/message/sticker/category/sticker_detail", &format!("{{\"cid\":\"{cate_id}\"}}"))
            .await
    }

    /// `getCategoryData` — thông tin một bộ sticker (tên, icon…).
    pub async fn get_sticker_category_info(&self, cate_id: i64) -> Result<Value> {
        let url = self.svc("sticker", "/api/message/sticker/category/detail")?;
        self.get_encrypted(&url, json!({ "cid": cate_id })).await
    }

    /// `searchSticker` — tìm sticker theo từ khoá (trả luôn chi tiết, không phải chỉ id).
    pub async fn search_stickers(&self, keyword: &str, limit: i64) -> Result<Value> {
        let url = self.svc("sticker", "/api/message/sticker/search")?;
        self.get_encrypted(&url, json!({ "keyword": keyword, "limit": limit, "srcType": 0, "imei": self.imei() }))
            .await
    }

    /// `getGifTrending` — GIF thịnh hành (Zalo proxy tới nhà cung cấp GIF, không cần API key).
    pub async fn get_gif_trending(&self, offset: i64, limit: i64) -> Result<Value> {
        let url = self.svc("sticker", "/api/message/giphy/trending")?;
        self.get_encrypted(&url, json!({ "offset": offset, "limit": limit, "imei": self.imei() })).await
    }

    /// `searchGif`.
    pub async fn search_gifs(&self, keyword: &str, offset: i64, limit: i64) -> Result<Value> {
        let url = self.svc("sticker", "/api/message/giphy/search")?;
        self.get_encrypted(&url, json!({ "keyword": keyword, "offset": offset, "limit": limit })).await
    }

    /// `getGifCategories`.
    pub async fn get_gif_categories(&self, offset: i64, limit: i64) -> Result<Value> {
        let url = self.svc("sticker", "/api/message/giphy/cates")?;
        self.get_encrypted(&url, json!({ "offset": offset, "limit": limit })).await
    }

    /// `getGifByCategory`.
    pub async fn get_gifs_by_category(&self, cate_id: i64, offset: i64, limit: i64) -> Result<Value> {
        let url = self.svc("sticker", "/api/message/giphy/gifs")?;
        self.get_encrypted(&url, json!({ "cate_id": cate_id, "offset": offset, "limit": limit })).await
    }

    /// `sendGif` — gửi GIF THEO URL (kết quả tìm kiếm GIF): `payload = { threadId, type, href, thumb,
    /// width, height, contentId?, src?, msg? }`. Tham số nằm trên query (body rỗng) như app chính.
    pub async fn send_gif(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let is_group = payload_is_group(&payload);
        let s = |k: &str| payload.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let n = |k: &str| {
            payload.get(k).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(0)
        };
        let href = s("href");
        if thread_id.is_empty() || href.is_empty() {
            return Err(ZaloApiError::new("Missing threadId or href").into());
        }
        let thumb = if s("thumb").is_empty() { href.clone() } else { s("thumb") };
        let mut params = json!({
            "thumb": thumb,
            "width": n("width"),
            "height": n("height"),
            "msg": s("msg"),
            "type": 0,
            "href": href,
            "src": n("src"),
            "clientId": now_ms().to_string(),
            "ttl": 0,
        });
        if let Some(cid) = payload.get("contentId").filter(|v| !v.is_null() && v.as_str() != Some("")) {
            params["contentId"] = cid.clone();
        }
        if is_group {
            params["grid"] = json!(thread_id);
            params["visibility"] = json!(0);
        } else {
            params["toid"] = json!(thread_id);
        }
        let enc = self.encrypt_params(&params)?;
        let base = self.ctx.service_url("file").ok_or_else(|| ZaloApiError::new("Missing service url for 'file'"))?;
        let dest = if is_group { "group" } else { "message" };
        let url = make_url(
            &self.ctx,
            &format!("{base}/api/{dest}/gif"),
            &[("params", enc), ("nretry", "0".to_string())],
            true,
        )?;
        let resp = http::request(&self.ctx, &url, RequestOptions::post_form(&[]), false).await?;
        resolve_response(&self.ctx, resp, true).await
    }

    // ---- messaging ------------------------------------------------------------------------

    /// `sendMessage` (text path). Accepts `message` as a plain string **or** as a
    /// `{ msg, mentions?, quote?, attachments? }` object (the shape the server handler builds).
    /// `type` may be a number (0 = user, 1 = group) or the string "user"/"group".
    /// Attachment/quote/style paths of the TS version are not yet ported.
    pub async fn send_message(&self, payload: Value) -> Result<Value> {
        self.send_message_with_progress(payload, None).await
    }

    /// Như [`Self::send_message`], kèm `progress` báo số byte tệp đính kèm đã tải lên Zalo (tổng mọi tệp).
    /// Tải đủ 100% xong Zalo còn xử lý (video/file chờ `file_done`) trước khi tin hiện ra.
    pub async fn send_message_with_progress(&self, payload: Value, progress: Option<UploadProgress>) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();

        // `message` can be a string or an object { msg, mentions, attachments, ... }.
        let message = payload.get("message");
        let (msg, mentions_from_obj) = match message {
            Some(Value::String(s)) => (s.clone(), None),
            Some(obj) => (
                obj.get("msg").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                obj.get("mentions").cloned(),
            ),
            None => (String::new(), None),
        };
        let is_group = payload_is_group(&payload);
        let ttl = payload
            .get("ttl")
            .or_else(|| message.and_then(|m| m.get("ttl")))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        let mentions = payload.get("mentions").cloned().or(mentions_from_obj);

        // Attachments (local file paths the server already downloaded): images (jpg/png/webp),
        // videos (mp4) and other files. Images → photo_original; video/file → asyncfile (upload
        // then await the file_done websocket push). ≥2 images are grouped into one media cluster.
        let attachments: Vec<String> = message
            .and_then(|m| m.get("attachments"))
            .and_then(|a| a.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();

        if !attachments.is_empty() {
            let total = attachments.len();
            let is_image = |p: &str| matches!(ext_of(p).as_str(), "jpg" | "jpeg" | "png" | "webp");
            let single_image = total == 1 && is_image(&attachments[0]);
            let is_multi = total > 1;
            let layout_id = now_ms().to_string();

            let mut result = json!({ "message": Value::Null, "attachment": [] });

            // Single image can carry the caption; otherwise send the text separately first.
            let caption = if single_image { msg.clone() } else { String::new() };
            if !single_image && !msg.is_empty() {
                result["message"] = self.send_text(&thread_id, is_group, &msg, ttl, &mentions).await?;
            }

            // Gửi SONG SONG (tối đa PARALLEL_UPLOADS file cùng lúc) thay vì lần lượt. Thứ tự ảnh trong
            // album đã cố định trước (`img_idx` theo thứ tự chọn) nên layout vẫn đúng dù ảnh xong lệch
            // nhau; file thường hiện theo thứ tự gửi xong. `buffered` giữ thứ tự KẾT QUẢ như đầu vào.
            let mut img_idx: i64 = 0;
            let jobs: Vec<(String, Option<(String, i64, i64)>)> = attachments
                .iter()
                .map(|path| {
                    let gl = if is_image(path) && is_multi {
                        img_idx += 1;
                        Some((layout_id.clone(), img_idx - 1, total as i64))
                    } else {
                        None
                    };
                    (path.clone(), gl)
                })
                .collect();
            // Tổng byte mọi tệp (đọc kích thước trước) → tiến độ chung cho cả lần gửi.
            let ticker = match progress {
                Some(cb) => {
                    let mut total = 0u64;
                    for p in &attachments {
                        total += tokio::fs::metadata(p).await.map(|m| m.len()).unwrap_or(0);
                    }
                    cb(0, total);
                    Some(ProgressTicker { sent: Default::default(), total, cb })
                }
                None => None,
            };
            let ticker = ticker.as_ref();
            let caption = &caption;
            let thread_id = &thread_id;
            let sends = jobs.into_iter().map(|(path, gl)| async move {
                let bytes = tokio::fs::read(&path)
                    .await
                    .map_err(|e| ZaloApiError::new(format!("read attachment {path}: {e}")))?;
                let fname = basename_of(&path);
                let sent: Value = match ext_of(&path).as_str() {
                    "jpg" | "jpeg" | "png" | "webp" => {
                        let up = self.upload_image_tracked(bytes, &fname, thread_id, is_group, ticker).await?;
                        self.send_uploaded_image(&up, thread_id, is_group, caption, ttl, gl).await?
                    }
                    "mp4" => {
                        let up = self.upload_attachment_file(bytes, &fname, thread_id, is_group, "video", ticker).await?;
                        self.send_uploaded_file(&up, thread_id, is_group, ttl).await?
                    }
                    _ => {
                        let up = self.upload_attachment_file(bytes, &fname, thread_id, is_group, "others", ticker).await?;
                        self.send_uploaded_file(&up, thread_id, is_group, ttl).await?
                    }
                };
                Ok::<Value, crate::errors::Error>(sent)
            });
            use futures_util::StreamExt;
            let results: Vec<Result<Value>> =
                futures_util::stream::iter(sends).buffered(PARALLEL_UPLOADS).collect().await;
            // Một file lỗi KHÔNG chặn các file khác; chỉ báo lỗi khi tất cả đều hỏng.
            let mut atts = Vec::new();
            let mut failed: Vec<String> = Vec::new();
            let mut first_err = None;
            for (r, path) in results.into_iter().zip(&attachments) {
                match r {
                    Ok(v) => atts.push(v),
                    Err(e) => {
                        tracing::warn!("send attachment {path} failed: {e}");
                        failed.push(basename_of(path));
                        first_err.get_or_insert(e);
                    }
                }
            }
            result["failed"] = json!(failed);
            if atts.is_empty() {
                if let Some(e) = first_err {
                    return Err(e);
                }
            }
            // Ensure `.message.msgId` works for attachment-only sends.
            if result["message"].is_null() {
                result["message"] = atts.last().cloned().unwrap_or(Value::Null);
            }
            result["attachment"] = json!(atts);
            return Ok(result);
        }

        if msg.is_empty() {
            return Err(ZaloApiError::new("Missing message content").into());
        }
        // Trích dẫn (reply): client gửi `message.quote`. Có quote → endpoint /quote, ngược lại /sms.
        let quote = message
            .and_then(|m| m.get("quote"))
            .filter(|q| !q.is_null())
            .cloned();
        let data = match &quote {
            Some(q) => self.send_text_quote(&thread_id, is_group, &msg, ttl, &mentions, q).await?,
            None => self.send_text(&thread_id, is_group, &msg, ttl, &mentions).await?,
        };
        // Mirror zca-js SendMessageResponse shape `{ message, attachment }`.
        Ok(json!({ "message": data, "attachment": [] }))
    }

    /// Send a plain text message (chat[0]/group[0]). Returns the resolved `data` (`{ msgId }`).
    async fn send_text(
        &self,
        thread_id: &str,
        is_group: bool,
        msg: &str,
        ttl: i64,
        mentions: &Option<Value>,
    ) -> Result<Value> {
        let has_mentions = mentions_nonempty(mentions) && is_group;
        let mut params = json!({ "message": msg, "clientId": now_ms(), "ttl": ttl });
        if is_group {
            params["grid"] = json!(thread_id);
            params["visibility"] = json!(0);
            if has_mentions {
                params["mentionInfo"] = json!(serde_json::to_string(mentions)?);
            }
        } else {
            params["toid"] = json!(thread_id);
            params["imei"] = self.imei();
        }
        let (svc_key, path) = if is_group {
            ("group", if has_mentions { "/api/group/mention" } else { "/api/group/sendmsg" })
        } else {
            ("chat", "/api/message/sms")
        };
        let base = self
            .ctx
            .service_url(svc_key)
            .ok_or_else(|| ZaloApiError::new(format!("Missing service url for '{svc_key}'")))?;
        let url = make_url(&self.ctx, &format!("{base}{path}"), &[("nretry", "0".to_string())], true)?;
        self.post_encrypted(&url, params).await
    }

    /// Gửi tin TEXT có TRÍCH DẪN (reply/quote). Port nhánh `/quote` của zca-js `sendMessage`.
    /// `quote` = object client gửi lên: { uidFrom, msgId, cliMsgId, ts, msgType, content, ttl,
    /// propertyExt? }. Hiện hỗ trợ trích dẫn khi nội dung gốc là text (qmsg = chuỗi); loại khác để
    /// qmsg rỗng (vẫn gắn được trích dẫn, chỉ không preview nội dung gốc).
    async fn send_text_quote(
        &self,
        thread_id: &str,
        is_group: bool,
        msg: &str,
        ttl: i64,
        mentions: &Option<Value>,
        quote: &Value,
    ) -> Result<Value> {
        // msgType(chuỗi) → mã client (getClientMessageType của zca-js).
        let q_type = |t: &str| -> i64 {
            match t {
                "webchat" => 1,
                "chat.voice" => 31,
                "chat.photo" => 32,
                "chat.sticker" => 36,
                "chat.doodle" => 37,
                "chat.recommended" | "chat.link" => 38,
                "chat.video.msg" => 44,
                "share.file" => 46,
                "chat.gif" => 49,
                "chat.location.new" => 43,
                _ => 1,
            }
        };
        let qs = |k: &str| quote.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        // số có thể đến dạng number HOẶC chuỗi → ép về i64.
        let num = |k: &str| {
            quote
                .get(k)
                .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok())))
                .unwrap_or(0)
        };
        let qmsg_type = q_type(quote.get("msgType").and_then(Value::as_str).unwrap_or("webchat"));
        // qmsg: nội dung gốc dạng text (nếu là chuỗi); loại media để rỗng.
        let qmsg = quote.get("content").and_then(Value::as_str).unwrap_or_default().to_string();
        let q_ts = num("ts");
        let q_ttl = num("ttl");
        // qmsgOwner PHẢI là id NOISE DÀI (from_id lưu có thể là id ngắn → Zalo 114). Resolve qua znoise.
        let qmsg_owner = self.resolve_long_id(&qs("uidFrom")).await;

        let has_mentions = mentions_nonempty(mentions) && is_group;
        let mut params = json!({
            "message": msg,
            "clientId": now_ms(),
            "qmsgOwner": qmsg_owner,
            "qmsgId": qs("msgId"),
            "qmsgCliId": qs("cliMsgId"),
            "qmsgType": qmsg_type,
            "qmsgTs": q_ts,
            "qmsg": qmsg,
            "qmsgTTL": q_ttl,
            "ttl": ttl,
        });
        if is_group {
            params["grid"] = json!(thread_id);
            params["visibility"] = json!(0);
            if has_mentions {
                params["mentionInfo"] = json!(serde_json::to_string(mentions)?);
            }
        } else {
            params["toid"] = json!(thread_id);
            params["imei"] = self.imei();
        }

        // qmsgAttach — theo `transformQuoteMessage` của APP CHÍNH (KHÔNG chỉ group như zca-js):
        // tin gốc là MEDIA (content object) → LUÔN gửi qmsgAttach cho CẢ user lẫn group, nếu không
        // Zalo TỪ CHỐI reply ảnh (DM "không gửi được"). Shape = content + thumbUrl/oriUrl/normalUrl.
        // Tin gốc text: chỉ group giữ hành vi cũ (propertyExt); user KHÔNG gửi qmsgAttach.
        match quote.get("content") {
            Some(Value::Object(obj)) => {
                // DỰNG qmsgAttach ĐẦY ĐỦ các field Zalo yêu cầu (quan sát attach ảnh-reply thật):
                // title/description/childnumber/action/params/type/thumb/href + 4 URL. Thiếu field
                // (vd title/description) → Zalo trả 114. `content` tin ảnh đôi khi thiếu/khác hoa-thường
                // (ảnh forward dùng childNumber) → đọc có fallback, mặc định rỗng.
                let get = |keys: &[&str]| -> Value {
                    for k in keys {
                        if let Some(v) = obj.get(*k) {
                            return v.clone();
                        }
                    }
                    json!("")
                };
                // URL `.jpg` HD từ params.hd (fallback href) cho cả 4 field url.
                let hd = obj
                    .get("params")
                    .and_then(|v| v.as_str())
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .as_ref()
                    .and_then(|p| p.get("hd"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .or_else(|| obj.get("href").and_then(|v| v.as_str()).map(String::from))
                    .unwrap_or_default();
                let hdv = json!(hd);
                let attach = json!({
                    "title": get(&["title"]),
                    "description": get(&["description", "desc"]),
                    "childnumber": obj.get("childnumber").or_else(|| obj.get("childNumber")).cloned().unwrap_or(json!(0)),
                    "action": get(&["action"]),
                    "params": get(&["params"]),
                    "type": get(&["type"]),
                    "thumb": get(&["thumb", "thumbUrl"]),
                    "href": get(&["href"]),
                    "thumbUrl": hdv.clone(),
                    "oriUrl": hdv.clone(),
                    "hdUrl": hdv.clone(),
                    "normalUrl": hdv,
                });
                params["qmsgAttach"] = json!(serde_json::to_string(&attach)?);
            }
            _ if is_group => {
                let prop = quote.get("propertyExt").cloned().unwrap_or_else(|| json!({}));
                params["qmsgAttach"] = json!(serde_json::to_string(&prop)?);
            }
            _ => {}
        }
        tracing::info!("quote params: {}", serde_json::to_string(&params).unwrap_or_default());
        let (svc_key, path) = if is_group {
            ("group", "/api/group/quote")
        } else {
            ("chat", "/api/message/quote")
        };
        let base = self
            .ctx
            .service_url(svc_key)
            .ok_or_else(|| ZaloApiError::new(format!("Missing service url for '{svc_key}'")))?;
        let url = make_url(&self.ctx, &format!("{base}{path}"), &[("nretry", "0".to_string())], true)?;
        self.post_encrypted(&url, params).await
    }

    /// `sendTypingEvent` — `payload = { threadId, type, destType? }`.
    pub async fn send_typing_event(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if thread_id.is_empty() {
            return Err(ZaloApiError::new("Missing threadId").into());
        }
        let is_group = payload_is_group(&payload);
        let mut params = json!({ "imei": self.imei() });
        if is_group {
            params["grid"] = json!(thread_id);
        } else {
            params["toid"] = json!(thread_id);
            params["destType"] = payload.get("destType").cloned().unwrap_or(json!(3));
        }
        let (key, path) = if is_group { ("group", "/api/group/typing") } else { ("chat", "/api/message/typing") };
        let url = self.svc(key, path)?;
        self.post_encrypted(&url, params).await
    }

    /// `undo` — `msgId`/`cliMsgId` may be top-level or nested under `options` (server handler
    /// nests them). User path sends no `imei`; group adds `grid` + `visibility` + `imei`.
    pub async fn undo(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let is_group = payload_is_group(&payload);
        let opts = payload.get("options");
        let field = |k: &str| {
            payload
                .get(k)
                .or_else(|| opts.and_then(|o| o.get(k)))
                .cloned()
                .unwrap_or(Value::Null)
        };
        let mut params = json!({
            "msgId": field("msgId"),
            "clientId": now_ms(),
            "cliMsgIdUndo": field("cliMsgId"),
        });
        if is_group {
            params["grid"] = json!(thread_id);
            params["visibility"] = json!(0);
            params["imei"] = self.imei();
        } else {
            params["toid"] = json!(thread_id);
        }
        let (key, path) = if is_group { ("group", "/api/group/undomsg") } else { ("chat", "/api/message/undo") };
        let url = self.svc(key, path)?;
        self.post_encrypted(&url, params).await
    }

    /// `addReaction` — bày tỏ cảm xúc với một tin. Port của `apis/addReaction.ts`.
    ///
    /// payload: `{ threadId, type, msgId, cliMsgId, icon, rType?, source? }`.
    /// `icon` là mã cảm xúc Zalo (vd "/-strong", ":>", "/-heart"); nếu là mã đã biết thì tự suy
    /// ra `rType`/`source`, ngược lại phải truyền kèm `rType`/`source` (cảm xúc tuỳ biến).
    pub async fn add_reaction(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if thread_id.is_empty() {
            return Err(ZaloApiError::new("Missing threadId").into());
        }
        let is_group = payload_is_group(&payload);
        let opts = payload.get("options");
        let field = |k: &str| payload.get(k).or_else(|| opts.and_then(|o| o.get(k))).cloned();

        let icon = field("icon").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        // `remove: true` → gỡ cảm xúc (Reactions.NONE của zca-js: rIcon "", rType -1, source 6).
        let remove = field("remove").and_then(|v| v.as_bool()).unwrap_or(false);
        if icon.is_empty() && !remove {
            return Err(ZaloApiError::new("Missing reaction icon").into());
        }
        let icon = if remove { String::new() } else { icon };
        // msgId/cliMsgId → số (parseInt bên JS). Chấp nhận cả number lẫn string.
        let as_i64 = |v: Option<Value>| -> i64 {
            match v {
                Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
                Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
                _ => 0,
            }
        };
        let g_msg_id = as_i64(field("msgId"));
        let c_msg_id = as_i64(field("cliMsgId"));

        // rType/source: ưu tiên giá trị truyền vào; nếu không, suy từ mã icon đã biết.
        let (mapped_rtype, mapped_source) = if remove { (-1, 6) } else { reaction_rtype(&icon) };
        let r_type = field("rType").and_then(|v| v.as_i64()).unwrap_or(mapped_rtype);
        let source = field("source").and_then(|v| v.as_i64()).unwrap_or(mapped_source);

        // `message` là chuỗi JSON (stringify) — khớp hệt JS.
        let message = serde_json::to_string(&json!({
            "rMsg": [{ "gMsgID": g_msg_id, "cMsgID": c_msg_id, "msgType": 1 }],
            "rIcon": icon,
            "rType": r_type,
            "source": source,
        }))?;
        let mut params = json!({
            "react_list": [{ "message": message, "clientId": now_ms() }],
        });
        if is_group {
            params["grid"] = json!(thread_id);
            params["imei"] = self.imei();
        } else {
            params["toid"] = json!(thread_id);
        }
        let path = if is_group { "/api/group/reaction" } else { "/api/message/reaction" };
        let base = self
            .ctx
            .service_url("reaction")
            .ok_or_else(|| ZaloApiError::new("Missing service url for 'reaction'"))?;
        let url = make_url(&self.ctx, &format!("{base}{path}"), &[("nretry", "0".to_string())], true)?;
        self.post_encrypted(&url, params).await
    }

    /// `forwardMessage` — chuyển tiếp một tin tới nhiều hội thoại. Port của `apis/forwardMessage.ts`.
    ///
    /// payload: `{ message, threadIds: [..], type, ttl?, reference? }`. `reference` (tuỳ chọn) gắn
    /// nguồn tin gốc: `{ id, ts, logSrcType, fwLvl }`. User → `file/api/message/mforward`,
    /// Group → `file/api/group/mforward`.
    pub async fn forward_message(&self, payload: Value) -> Result<Value> {
        let thread_ids: Vec<String> = payload
            .get("threadIds")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();
        if thread_ids.is_empty() {
            return Err(ZaloApiError::new("Missing thread IDs").into());
        }
        let is_group = payload_is_group(&payload);
        let ttl = payload.get("ttl").and_then(|v| v.as_i64()).unwrap_or(0);
        let client_id = now_ms();
        let reference = payload.get("reference").filter(|v| !v.is_null()).cloned();

        // MEDIA forward (ảnh/video/file): payload có `mediaInfo` (object nội dung gốc) + `mediaType`
        // (mã msgType số). Khi đó `msgInfo` = chính object nội dung (kèm reference), `msgType` = số.
        // Port `transformForwardMessage` trong app chính (h=content, h.reference=m, e.msgType=t).
        let media_info = payload.get("mediaInfo").filter(|v| v.is_object()).cloned();
        let (msg_type_str, msg_info) = if let Some(mut info) = media_info {
            let mt = payload.get("mediaType").and_then(|v| v.as_i64()).unwrap_or(3);
            if let Some(ref r) = reference {
                if let Value::Object(ref mut map) = info {
                    map.insert("reference".into(), r.clone());
                }
            }
            (mt.to_string(), info)
        } else {
            // TEXT forward: msgInfo = { message, reference? } (reference stringify LỒNG như JS).
            let message = payload.get("message").and_then(|v| v.as_str()).unwrap_or_default().to_string();
            if message.is_empty() {
                return Err(ZaloApiError::new("Missing message content").into());
            }
            let mut msg_info = json!({ "message": message });
            if let Some(ref r) = reference {
                msg_info["reference"] = json!(serde_json::to_string(&json!({
                    "type": 3,
                    "data": serde_json::to_string(r)?,
                }))?);
            }
            (String::from("1"), msg_info)
        };

        // decorLog: thông tin forward (null nếu không có reference).
        let decor_log = match &reference {
            Some(r) => {
                let ts = r.get("ts").cloned().unwrap_or(Value::Null);
                let id = r.get("id").cloned().unwrap_or(Value::Null);
                let fw_lvl = r.get("fwLvl").cloned().unwrap_or(Value::Null);
                json!({ "fw": {
                    "pmsg": { "st": 1, "ts": ts, "id": id },
                    "rmsg": { "st": 1, "ts": ts, "id": id },
                    "fwLvl": fw_lvl,
                }})
            }
            None => Value::Null,
        };

        let params = if is_group {
            json!({
                "grids": thread_ids.iter().map(|id| json!({ "clientId": client_id, "grid": id, "ttl": ttl })).collect::<Vec<_>>(),
                "ttl": ttl,
                "msgType": msg_type_str,
                "totalIds": thread_ids.len(),
                "msgInfo": serde_json::to_string(&msg_info)?,
                "decorLog": serde_json::to_string(&decor_log)?,
            })
        } else {
            json!({
                "toIds": thread_ids.iter().map(|id| json!({ "clientId": client_id, "toUid": id, "ttl": ttl })).collect::<Vec<_>>(),
                "imei": self.imei(),
                "ttl": ttl,
                "msgType": msg_type_str,
                "totalIds": thread_ids.len(),
                "msgInfo": serde_json::to_string(&msg_info)?,
                "decorLog": serde_json::to_string(&decor_log)?,
            })
        };
        let path = if is_group { "/api/group/mforward" } else { "/api/message/mforward" };
        let url = self.svc("file", path)?;
        self.post_encrypted(&url, params).await
    }

    /// `addUnreadMark` — đánh dấu một hội thoại là CHƯA ĐỌC. Port của `apis/addUnreadMark.ts`.
    /// payload: `{ threadId, type }`. Endpoint `conversation/api/conv/addUnreadMark`.
    pub async fn add_unread_mark(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if thread_id.is_empty() {
            return Err(ZaloApiError::new("Missing threadId").into());
        }
        let is_group = payload_is_group(&payload);
        let ts = now_ms();
        let (self_key, other_key) = if is_group { ("convsGroup", "convsUser") } else { ("convsUser", "convsGroup") };
        let inner = json!({
            self_key: [{ "id": thread_id, "cliMsgId": ts.to_string(), "fromUid": "0", "ts": ts }],
            other_key: [],
            "imei": self.imei(),
        });
        let params = json!({ "param": serde_json::to_string(&inner)? });
        let url = self.svc("conversation", "/api/conv/addUnreadMark")?;
        self.post_encrypted(&url, params).await
    }

    /// `removeUnreadMark` — bỏ dấu CHƯA ĐỌC của một hội thoại. Port của `apis/removeUnreadMark.ts`.
    pub async fn remove_unread_mark(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if thread_id.is_empty() {
            return Err(ZaloApiError::new("Missing threadId").into());
        }
        let is_group = payload_is_group(&payload);
        let ts = now_ms();
        let (self_key, other_key, self_data, other_data) = if is_group {
            ("convsGroup", "convsUser", "convsGroupData", "convsUserData")
        } else {
            ("convsUser", "convsGroup", "convsUserData", "convsGroupData")
        };
        let inner = json!({
            self_key: [thread_id],
            other_key: [],
            self_data: [{ "id": thread_id, "ts": ts }],
            other_data: [],
        });
        let params = json!({ "param": serde_json::to_string(&inner)? });
        let url = self.svc("conversation", "/api/conv/removeUnreadMark")?;
        self.post_encrypted(&url, params).await
    }

    // ---- ghim hội thoại (pin conversation) -------------------------------------------------
    //
    // Port của `/api/pinconvers/*` (conversation domain) trong Zalo PC:
    //   - list     (cmd 12120, GET)  `{ imei }`
    //   - updatev2 (cmd 12122, POST) `{ actionType, conversations }` — actionType 1=ghim, 2=bỏ ghim
    // ID gửi lên PHẢI có tiền tố: nhóm → "g"+id, user → "u"+id (bundle Zalo:
    // `e.startsWith("g")||e.startsWith("u")||(e="u"+e)`). `conversations` = mảng id đã thêm tiền tố.

    /// `updatePinnedConversationsV2` — ghim/bỏ ghim một danh sách hội thoại (đồng bộ server Zalo).
    /// `conversations`: id ĐÃ thêm tiền tố ("g"/"u"). `action_type`: 1 = ghim, 2 = bỏ ghim.
    pub async fn update_pinned_conversations_v2(
        &self,
        conversations: Vec<String>,
        action_type: i64,
    ) -> Result<Value> {
        let params = json!({ "actionType": action_type, "conversations": conversations });
        let url = self.svc("conversation", "/api/pinconvers/updatev2")?;
        self.post_encrypted(&url, params).await
    }

    /// Ghim một hội thoại (`is_group` → tiền tố "g", ngược lại "u"). Reusable.
    pub async fn pin_conversation(&self, thread_id: &str, is_group: bool) -> Result<Value> {
        self.update_pinned_conversations_v2(vec![pin_conv_id(thread_id, is_group)], 1).await
    }

    /// Bỏ ghim một hội thoại. Reusable.
    pub async fn unpin_conversation(&self, thread_id: &str, is_group: bool) -> Result<Value> {
        self.update_pinned_conversations_v2(vec![pin_conv_id(thread_id, is_group)], 2).await
    }

    /// `getPinnedConversations` — lấy danh sách hội thoại đã ghim trên server (id có tiền tố g/u).
    pub async fn get_pinned_conversations(&self) -> Result<Value> {
        let params = json!({ "imei": self.imei() });
        let url = self.svc("conversation", "/api/pinconvers/list")?;
        self.get_encrypted(&url, params).await
    }

    /// `createReminder` — tạo nhắc hẹn trong hội thoại. Port của `apis/createReminder.ts`.
    /// payload: `{ threadId, type, title, emoji?, startTime?, repeat? }`.
    /// User → `group_board/api/board/oneone/create`, Group → `group_board/api/board/topic/createv2`.
    pub async fn create_reminder(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if thread_id.is_empty() {
            return Err(ZaloApiError::new("Missing threadId").into());
        }
        let title = payload.get("title").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if title.is_empty() {
            return Err(ZaloApiError::new("Missing reminder title").into());
        }
        let is_group = payload_is_group(&payload);
        let emoji = payload.get("emoji").and_then(|v| v.as_str()).unwrap_or("⏰").to_string();
        let start_time = payload.get("startTime").and_then(|v| v.as_i64()).unwrap_or_else(now_ms);
        let repeat = payload.get("repeat").and_then(|v| v.as_i64()).unwrap_or(0);

        let (params, path) = if is_group {
            (
                json!({
                    "grid": thread_id,
                    "type": 0,
                    "color": -16245706,
                    "emoji": emoji,
                    "startTime": start_time,
                    "duration": -1,
                    "params": serde_json::to_string(&json!({ "title": title }))?,
                    "repeat": repeat,
                    "src": 1,
                    "imei": self.imei(),
                    "pinAct": 0,
                }),
                "/api/board/topic/createv2",
            )
        } else {
            (
                json!({
                    "objectData": serde_json::to_string(&json!({
                        "toUid": thread_id,
                        "type": 0,
                        "color": -16245706,
                        "emoji": emoji,
                        "startTime": start_time,
                        "duration": -1,
                        "params": { "title": title },
                        "needPin": false,
                        "repeat": repeat,
                        "creatorUid": self.ctx.uid,
                        "src": 1,
                    }))?,
                    "imei": self.imei(),
                }),
                "/api/board/oneone/create",
            )
        };
        let url = self.svc("group_board", path)?;
        self.post_encrypted(&url, params).await
    }

    /// `getListReminder` — liệt kê nhắc hẹn của một hội thoại. Port của `apis/getListReminder.ts`.
    /// payload: `{ threadId, type, page?, count? }`. GET. `data` trả về là CHUỖI JSON của mảng →
    /// tự parse thành mảng trước khi trả.
    pub async fn get_list_reminder(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if thread_id.is_empty() {
            return Err(ZaloApiError::new("Missing threadId").into());
        }
        let is_group = payload_is_group(&payload);
        let page = payload.get("page").and_then(|v| v.as_i64()).unwrap_or(1);
        let count = payload.get("count").and_then(|v| v.as_i64()).unwrap_or(20);

        let object_data = if is_group {
            json!({ "group_id": thread_id, "board_type": 1, "page": page, "count": count, "last_id": 0, "last_type": 0 })
        } else {
            json!({ "uid": thread_id, "board_type": 1, "page": page, "count": count, "last_id": 0, "last_type": 0 })
        };
        let mut params = json!({ "objectData": serde_json::to_string(&object_data)? });
        if is_group {
            params["imei"] = self.imei();
        }
        let path = if is_group { "/api/board/listReminder" } else { "/api/board/oneone/list" };
        let base = self
            .ctx
            .service_url("group_board")
            .ok_or_else(|| ZaloApiError::new("Missing service url for 'group_board'"))?;
        let data = self.get_encrypted(&format!("{base}{path}"), params).await?;
        // `data` là chuỗi JSON của mảng → parse ra mảng (giống JSON.parse(result.data) bên JS).
        match data {
            Value::String(s) => Ok(serde_json::from_str(&s).unwrap_or(Value::Array(vec![]))),
            other => Ok(other),
        }
    }

    /// `getListPinTopics` của Zalo PC — bảng ghim của nhóm: `{ items: [{ id, type, params, … }], boardVersion }`.
    /// Mục là tin nhắn có `params` (chuỗi JSON) chứa `global_msg_id` / `client_msg_id`.
    pub async fn get_pinned_topics(&self, group_id: &str) -> Result<Value> {
        let url = self.svc("group_board", "/api/board/pin/list")?;
        self.get_encrypted(&url, json!({ "groupId": group_id, "boardVersion": 0, "imei": self.imei() })).await
    }

    /// Ghim một tin lên bảng ghim của nhóm — `createGroupTopicv2` của Zalo PC với `type` 2 (MSG_TOPIC), `pinAct` 1.
    /// `params`: `{ client_msg_id, global_msg_id, senderUid, senderName, title?, thumb?, msg_type }`.
    pub async fn pin_group_message(&self, group_id: &str, params: &Value, emoji: &str) -> Result<Value> {
        let url = self.svc("group_board", "/api/board/topic/createv2")?;
        let body = json!({
            "grid": group_id, "type": 2, "color": -16777216, "emoji": emoji, "startTime": -1, "duration": -1,
            "params": serde_json::to_string(params)?, "repeat": 0, "src": -1, "imei": self.imei(), "pinAct": 1,
        });
        self.post_encrypted(&url, body).await
    }

    /// `unpinBoardItem` của Zalo PC — gỡ một mục khỏi bảng ghim của nhóm. `board_version` lấy từ `get_pinned_topics`.
    pub async fn unpin_group_topic(&self, group_id: &str, topic_id: &Value, topic_type: i64, board_version: &Value) -> Result<Value> {
        let url = self.svc("group_board", "/api/board/unpinv2")?;
        let body = json!({
            "grid": group_id, "imei": self.imei(),
            "topic": { "topicId": topic_id, "topicType": topic_type }, "boardVersion": board_version,
        });
        self.get_encrypted(&url, body).await
    }

    /// `getListOneOnOnePinTopics` của Zalo PC — bảng ghim của chat riêng: `{ data: [topic…], version }`.
    pub async fn get_friend_pinned_topics(&self, user_id: &str) -> Result<Value> {
        let url = self.svc("friend_board", "/api/friendboard/list")?;
        self.get_encrypted(&url, json!({ "conversationId": user_id, "version": 0 })).await
    }

    /// `createOneOnOneTopic` của Zalo PC — ghim một tin trong chat riêng. `version` lấy từ `get_friend_pinned_topics`.
    pub async fn pin_friend_message(&self, user_id: &str, params: &Value, emoji: &str, version: &Value) -> Result<Value> {
        let url = self.svc("friend_board", "/api/friendboard/create")?;
        let topic = json!({
            "color": -16777216, "duration": -1, "emoji": emoji, "params": serde_json::to_string(params)?,
            "repeat": 0, "startTime": -1, "type": 2, "src": -1, "pinAct": 1,
        });
        self.get_encrypted(&url, json!({ "conversationId": user_id, "topic": topic, "version": version, "lang": self.ctx.language })).await
    }

    /// `unpinOneOnOneTopics` của Zalo PC — gỡ một mục khỏi bảng ghim của chat riêng.
    pub async fn unpin_friend_topic(&self, user_id: &str, topic_id: &Value, topic_type: i64, version: &Value) -> Result<Value> {
        let url = self.svc("friend_board", "/api/friendboard/multi_unpin")?;
        let body = json!({
            "conversationId": user_id, "topics": [{ "topicId": topic_id, "topicType": topic_type }],
            "version": version, "lang": self.ctx.language,
        });
        self.get_encrypted(&url, body).await
    }

    /// `editReminder` — sửa nhắc hẹn. Port của `apis/editReminder.ts`.
    /// payload: `{ threadId, type, topicId, title, emoji?, startTime?, repeat? }`.
    pub async fn edit_reminder(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let topic_id = payload.get("topicId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let title = payload.get("title").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if thread_id.is_empty() || topic_id.is_empty() {
            return Err(ZaloApiError::new("Missing threadId/topicId").into());
        }
        let is_group = payload_is_group(&payload);
        let emoji = payload.get("emoji").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let start_time = payload.get("startTime").and_then(|v| v.as_i64()).unwrap_or_else(now_ms);
        let repeat = payload.get("repeat").and_then(|v| v.as_i64()).unwrap_or(0);

        let (params, path) = if is_group {
            (
                json!({
                    "grid": thread_id, "type": 0, "color": -16777216, "emoji": emoji,
                    "startTime": start_time, "duration": -1,
                    "params": serde_json::to_string(&json!({ "title": title }))?,
                    "topicId": topic_id, "repeat": repeat, "imei": self.imei(), "pinAct": 2,
                }),
                "/api/board/topic/updatev2",
            )
        } else {
            (
                json!({
                    "objectData": serde_json::to_string(&json!({
                        "toUid": thread_id, "type": 0, "color": -16777216, "emoji": emoji,
                        "startTime": start_time, "duration": -1, "params": { "title": title },
                        "needPin": false, "reminderId": topic_id, "repeat": repeat,
                    }))?,
                }),
                "/api/board/oneone/update",
            )
        };
        let url = self.svc("group_board", path)?;
        self.post_encrypted(&url, params).await
    }

    /// `removeReminder` — xoá nhắc hẹn. Port của `apis/removeReminder.ts`.
    /// payload: `{ threadId, type, reminderId }`.
    pub async fn remove_reminder(&self, payload: Value) -> Result<Value> {
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let reminder_id = payload.get("reminderId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        if thread_id.is_empty() || reminder_id.is_empty() {
            return Err(ZaloApiError::new("Missing threadId/reminderId").into());
        }
        let is_group = payload_is_group(&payload);
        let (params, path) = if is_group {
            (
                json!({ "grid": thread_id, "topicId": reminder_id, "imei": self.imei() }),
                "/api/board/topic/remove",
            )
        } else {
            (
                json!({ "uid": thread_id, "reminderId": reminder_id }),
                "/api/board/oneone/remove",
            )
        };
        let url = self.svc("group_board", path)?;
        self.post_encrypted(&url, params).await
    }

    /// `parseLink` — resolve a URL's rich preview (href/src/title/desc/thumb/media).
    pub async fn parse_link(&self, link: &str) -> Result<Value> {
        let params = json!({ "link": link, "version": 1, "imei": self.imei() });
        let url = self.svc("file", "/api/message/parselink")?;
        self.get_encrypted(&url, params).await
    }

    /// `sendLink` — parse the link, then send its rich preview. `link`/`msg`/`ttl` may be top-level
    /// or under `options` (server handler nests them).
    pub async fn send_link(&self, payload: Value) -> Result<Value> {
        let is_group = payload_is_group(&payload);
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let opts = payload.get("options");
        let field = |k: &str| payload.get(k).or_else(|| opts.and_then(|o| o.get(k))).cloned();
        let link = field("link").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        if link.is_empty() {
            return Err(ZaloApiError::new("Missing link").into());
        }
        let user_msg = field("msg").and_then(|v| v.as_str().map(String::from));
        let ttl = field("ttl").and_then(|v| v.as_i64()).unwrap_or(0);

        // (1) parse the link → preview data (resolved under `.data`, like the TS `res.data`).
        let res = self.parse_link(&link).await?;
        let d = res.get("data").unwrap_or(&res);

        // (2) compose `msg` (append the link if the user message doesn't already contain it).
        let msg = match user_msg {
            Some(m) if !m.trim().is_empty() => {
                if m.contains(&link) { m } else { format!("{m} {link}") }
            }
            _ => link.clone(),
        };

        let mut params = json!({
            "msg": msg,
            "href": d.get("href").cloned().unwrap_or(Value::Null),
            "src": d.get("src").cloned().unwrap_or(Value::Null),
            "title": d.get("title").cloned().unwrap_or(Value::Null),
            "desc": d.get("desc").cloned().unwrap_or(Value::Null),
            "thumb": d.get("thumb").cloned().unwrap_or(Value::Null),
            "type": 2,
            "media": serde_json::to_string(&d.get("media").cloned().unwrap_or(Value::Null))?,
            "ttl": ttl,
            "clientId": now_ms(),
        });
        if is_group {
            params["grid"] = json!(thread_id);
            params["imei"] = self.imei();
        } else {
            params["toId"] = json!(thread_id);
            params["mentionInfo"] = json!("");
        }

        let (key, path) = if is_group { ("group", "/api/group/sendlink") } else { ("chat", "/api/message/link") };
        let base = self
            .ctx
            .service_url(key)
            .ok_or_else(|| ZaloApiError::new(format!("Missing service url for '{key}'")))?;
        let url = make_url(&self.ctx, &format!("{base}{path}"), &[("nretry", "0".to_string())], true)?;
        self.post_encrypted(&url, params).await
    }

    /// `sendVideo` — forwards a hosted video URL (no file upload). `options.{videoUrl,
    /// thumbnailUrl, duration, width, height, ttl, msg}` (nested) or top-level.
    pub async fn send_video(&self, payload: Value) -> Result<Value> {
        let is_group = payload_is_group(&payload);
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let o = payload.get("options");
        let field = |k: &str| payload.get(k).or_else(|| o.and_then(|x| x.get(k))).cloned();
        let video_url = field("videoUrl").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        if video_url.is_empty() {
            return Err(ZaloApiError::new("Missing videoUrl").into());
        }
        let thumb_url = field("thumbnailUrl").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        let duration = field("duration").and_then(|v| v.as_i64()).unwrap_or(0);
        let width = field("width").and_then(|v| v.as_i64()).unwrap_or(1280);
        let height = field("height").and_then(|v| v.as_i64()).unwrap_or(720);
        let ttl = field("ttl").and_then(|v| v.as_i64()).unwrap_or(0);
        let title = field("msg").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();

        // HEAD the URL for the file size (raw request, no session cookies).
        let mut file_size: i64 = 0;
        let head = RequestOptions { method: reqwest::Method::HEAD, headers: vec![], body: None };
        if let Ok(resp) = http::request(&self.ctx, &video_url, head, true).await {
            file_size = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }

        let msg_info = serde_json::to_string(&json!({
            "videoUrl": video_url, "thumbUrl": thumb_url,
            "duration": duration, "width": width, "height": height, "fileSize": file_size,
            "properties": { "color": -1, "size": -1, "type": 1003, "subType": 0,
                "ext": { "sSrcType": -1, "sSrcStr": "", "msg_warning_type": 0 } },
            "title": title,
        }))?;
        let mut params = json!({
            "clientId": now_ms().to_string(), "ttl": ttl, "zsource": 704,
            "msgType": 5, "msgInfo": msg_info, "imei": self.imei(),
        });
        if is_group {
            params["grid"] = json!(thread_id);
            params["visibility"] = json!(0);
        } else {
            params["toId"] = json!(thread_id);
        }
        let (key, path) = if is_group { ("group", "/api/group/forward") } else { ("chat", "/api/message/forward") };
        let base = self.ctx.service_url("file").ok_or_else(|| ZaloApiError::new("Missing service url for 'file'"))?;
        // Both user+group video forward live on file[0].
        let _ = key;
        let url = make_url(&self.ctx, &format!("{base}{path}"), &[], true)?;
        self.post_encrypted(&url, params).await
    }

    /// `getQR` — QR-code URLs for user id(s) (`{ uid: qrUrl }`). Used by `send_card`.
    pub async fn get_qr(&self, user_ids: Value) -> Result<Value> {
        let ids = to_id_vec(&user_ids);
        let params = json!({ "fids": ids });
        let url = self.svc("friend", "/api/friend/mget-qr")?;
        self.post_encrypted(&url, params).await
    }

    /// `sendCard` — share a contact card. Fetches the contact's QR first, then forwards it.
    /// `options.{userId, phoneNumber, ttl}` (nested) or top-level.
    pub async fn send_card(&self, payload: Value) -> Result<Value> {
        let is_group = payload_is_group(&payload);
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let o = payload.get("options");
        let field = |k: &str| payload.get(k).or_else(|| o.and_then(|x| x.get(k))).cloned();
        let user_id = field("userId").and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        if user_id.is_empty() {
            return Err(ZaloApiError::new("Missing userId").into());
        }
        let phone = field("phoneNumber").and_then(|v| v.as_str().map(String::from)).filter(|s| !s.is_empty());
        let ttl = field("ttl").and_then(|v| v.as_i64()).unwrap_or(0);

        let qr = self.get_qr(json!(user_id)).await?;
        let qr_url = qr.get(&user_id).and_then(|v| v.as_str()).unwrap_or_default().to_string();

        let mut msg_info = json!({ "contactUid": user_id, "qrCodeUrl": qr_url });
        if let Some(p) = phone {
            msg_info["phone"] = json!(p);
        }
        let mut params = json!({
            "ttl": ttl, "msgType": 6, "clientId": now_ms().to_string(),
            "msgInfo": serde_json::to_string(&msg_info)?,
        });
        if is_group {
            params["visibility"] = json!(0);
            params["grid"] = json!(thread_id);
        } else {
            params["toId"] = json!(thread_id);
            params["imei"] = self.imei();
        }
        let path = if is_group { "/api/group/forward" } else { "/api/message/forward" };
        let base = self.ctx.service_url("file").ok_or_else(|| ZaloApiError::new("Missing service url for 'file'"))?;
        let url = make_url(&self.ctx, &format!("{base}{path}"), &[], true)?;
        self.post_encrypted(&url, params).await
    }

    /// `sendBankCard` — send a bank-transfer card. `payload.{binBank, numAccBank, nameAccBank}`
    /// (nested under `payload`) or top-level.
    pub async fn send_bank_card(&self, payload: Value) -> Result<Value> {
        let is_group = payload_is_group(&payload);
        let thread_id = payload.get("threadId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let p = payload.get("payload");
        let field = |k: &str| payload.get(k).or_else(|| p.and_then(|x| x.get(k))).cloned();
        let name_acc = field("nameAccBank")
            .and_then(|v| v.as_str().map(|s| s.to_uppercase()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "---".to_string());
        let params = json!({
            "binBank": field("binBank").unwrap_or(Value::Null),
            "numAccBank": field("numAccBank").unwrap_or(Value::Null),
            "nameAccBank": name_acc,
            "cliMsgId": now_ms().to_string(),
            "tsMsg": now_ms(),
            "destUid": thread_id,
            "destType": if is_group { 1 } else { 0 },
        });
        let url = self.svc("zimsg", "/api/transfer/card")?;
        self.post_encrypted(&url, params).await
    }

    /// `getFriendRecommendations` — gợi ý kết bạn + LỜI MỜI KẾT BẠN ĐÃ NHẬN (recommType 2).
    pub async fn get_friend_recommendations(&self) -> Result<Value> {
        let params = json!({ "imei": self.imei() });
        let url = self.svc("friend", "/api/friend/recommendsv2/list")?;
        self.get_encrypted(&url, params).await
    }

    /// `acceptFriendRequest` — chấp nhận lời mời kết bạn của `friend_id`.
    pub async fn accept_friend_request(&self, friend_id: &str) -> Result<Value> {
        let params = json!({ "fid": friend_id, "language": self.ctx.language });
        let url = self.svc("friend", "/api/friend/accept")?;
        self.post_encrypted(&url, params).await
    }

    /// `rejectFriendRequest` — từ chối lời mời kết bạn của `friend_id`.
    pub async fn reject_friend_request(&self, friend_id: &str) -> Result<Value> {
        let params = json!({ "fid": friend_id });
        let url = self.svc("friend", "/api/friend/reject")?;
        self.post_encrypted(&url, params).await
    }

    /// `undoFriendRequest` — revoke a friend request previously sent to `friend_id`.
    pub async fn undo_friend_request(&self, friend_id: &str) -> Result<Value> {
        let params = json!({ "fid": friend_id });
        let url = self.svc("friend", "/api/friend/undo")?;
        self.post_encrypted(&url, params).await
    }

    /// `removeFriend` — huỷ kết bạn với `friend_id`. Port của `apis/removeFriend.ts`.
    pub async fn remove_friend(&self, friend_id: &str) -> Result<Value> {
        let params = json!({ "fid": friend_id, "imei": self.imei() });
        let url = self.svc("friend", "/api/friend/remove")?;
        self.post_encrypted(&url, params).await
    }

    /// `blockUser` — chặn tin nhắn từ `user_id`. Port của `apis/blockUser.ts`.
    pub async fn block_user(&self, user_id: &str) -> Result<Value> {
        let params = json!({ "fid": user_id, "imei": self.imei() });
        let url = self.svc("friend", "/api/friend/block")?;
        self.post_encrypted(&url, params).await
    }

    /// Chặn / bỏ chặn một Official Account (`oa_id` = uid hội thoại OA). Giống Zalo PC `setBlockOA`:
    /// POST `/api/social/oa/block` | `/unblock` với `{oaid}`.
    pub async fn set_block_oa(&self, oa_id: &str, block: bool) -> Result<Value> {
        if oa_id.is_empty() {
            return Err(ZaloApiError::new("Missing oa id").into());
        }
        let path = if block { "/api/social/oa/block" } else { "/api/social/oa/unblock" };
        let url = self.svc("profile", path)?;
        self.post_encrypted(&url, json!({ "oaid": oa_id })).await
    }

    /// `unblockUser` — bỏ chặn `user_id`. Port của `apis/unblockUser.ts`.
    pub async fn unblock_user(&self, user_id: &str) -> Result<Value> {
        let params = json!({ "fid": user_id, "imei": self.imei() });
        let url = self.svc("friend", "/api/friend/unblock")?;
        self.post_encrypted(&url, params).await
    }

    /// `changeFriendAlias` — đặt biệt danh cho bạn bè (đồng bộ mọi thiết bị). Port của
    /// `apis/changeFriendAlias.ts` (GET, params mã hoá trên query).
    pub async fn change_friend_alias(&self, friend_id: &str, alias: &str) -> Result<Value> {
        let params = json!({ "friendId": friend_id, "alias": alias, "imei": self.imei() });
        let url = self.svc("alias", "/api/alias/update")?;
        self.get_encrypted(&url, params).await
    }

    /// `removeFriendAlias` — xoá biệt danh đã đặt. Port của `apis/removeFriendAlias.ts`.
    pub async fn remove_friend_alias(&self, friend_id: &str) -> Result<Value> {
        let params = json!({ "friendId": friend_id });
        let url = self.svc("alias", "/api/alias/remove")?;
        self.get_encrypted(&url, params).await
    }

    /// `setMute` — tắt/bật thông báo một hội thoại. Port của `apis/setMute.ts`.
    /// `duration_secs`: số giây tắt âm, `-1` = cho tới khi bật lại. `mute=false` → bật âm lại.
    pub async fn set_mute(&self, thread_id: &str, is_group: bool, mute: bool, duration_secs: i64) -> Result<Value> {
        let params = json!({
            "toid": thread_id,
            "duration": if mute { duration_secs } else { -1 },
            "action": if mute { 1 } else { 3 },
            "startTime": now_ms() / 1000,
            "muteType": if is_group { 2 } else { 1 },
            "imei": self.imei(),
        });
        let url = self.svc("profile", "/api/social/profile/setmute")?;
        self.post_encrypted(&url, params).await
    }

    // ---- voice/video call (signaling only — media is the native ZRTC/RTP layer) ---------------

    /// Initiate a 1-1 call: rings the callee and returns the call config (relay servers, sessId,
    /// rtpIP/rtcpIP). `video=false` → voice (typeRequest 1), `true` → video (typeRequest 3).
    ///
    /// NOTE: the actual audio/video media runs in Zalo's native `zcall` module (RTP + ZRTP over
    /// UDP) which is not ported — this only drives the signaling (the callee's device rings and
    /// the backend returns the media config). Use the returned `callId` to end/cancel.
    pub async fn request_call(&self, callee_id: &str, video: bool) -> Result<Value> {
        use rand::Rng;
        let call_id: i64 = rand::thread_rng().gen_range(1..0x7fff_ffff);

        // Step 1 (cmd 401): requestcall — allocates the call + relay servers + sessId.
        let params = json!({
            "calleeId": callee_id,
            "callId": call_id,
            "codec": "[]",
            "typeRequest": if video { 3 } else { 1 },
            "imei": self.imei(),
        });
        let url = self.svc("voice_call", "/api/voicecall/requestcall")?;
        let config = self.get_encrypted(&url, params).await?;

        // Step 2 (cmd 416): request — sends the actual invite with the media endpoint, which is
        // what rings the callee. Use the primary relay (rtpIP/rtcpIP) + sessId from the config.
        let rtp = config.get("rtpIP").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let rtcp = config.get("rtcpIP").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let sess = config.get("sessId").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let mut invite = Value::Null;
        if !sess.is_empty() {
            invite = self.send_request_call(callee_id, &rtcp, &rtp, "[]", &sess, call_id).await?;
        }

        Ok(json!({ "callId": call_id, "config": config, "invite": invite }))
    }

    /// Send the call invite (cmd 416, `/api/voicecall/request`) — rings the callee. `rtp_address`/
    /// `rtcp_address` are the caller's media endpoints (relay addresses from the call config),
    /// `session` is the config `sessId`.
    pub async fn send_request_call(
        &self,
        callee_id: &str,
        rtcp_address: &str,
        rtp_address: &str,
        codec: &str,
        session: &str,
        call_id: i64,
    ) -> Result<Value> {
        let params = json!({
            "calleeId": callee_id,
            "rtcpAddress": rtcp_address,
            "rtpAddress": rtp_address,
            "codec": codec,
            "session": session,
            "callId": call_id,
            "imei": self.imei(),
        });
        let url = self.svc("voice_call", "/api/voicecall/request")?;
        self.get_encrypted(&url, params).await
    }

    /// Cancel an outgoing call before it is answered. `call_type`: 1 voice / 3 video.
    pub async fn cancel_call(&self, callee_id: &str, call_id: i64, video: bool) -> Result<Value> {
        let params = json!({
            "callerId": callee_id,
            "callId": call_id,
            "callType": if video { 3 } else { 1 },
            "status": 0,
            "imei": self.imei(),
        });
        let url = self.svc("voice_call", "/api/voicecall/cancel")?;
        self.get_encrypted(&url, params).await
    }

    /// Answer an incoming call (cmd 401→answer, `/api/voicecall/answer`). `caller_id`, `call_id`,
    /// `rtp/rtcp_address`, `session_id` come from the incoming `call` event's config. This accepts
    /// the call on the signaling plane (media still needs the native ZRTC engine).
    pub async fn answer_call(
        &self,
        caller_id: &str,
        call_id: i64,
        rtcp_address: &str,
        rtp_address: &str,
        session_id: &str,
        video: bool,
    ) -> Result<Value> {
        let params = json!({
            "callerId": caller_id,
            "callId": call_id,
            "status": if video { 3 } else { 1 },
            "codec": "",
            "rtcpAddress": rtcp_address,
            "rtpAddress": rtp_address,
            "session_id": session_id,
        });
        let url = self.svc("voice_call", "/api/voicecall/answer")?;
        self.get_encrypted(&url, params).await
    }

    /// Acknowledge an answered call (`/api/voicecall/answerack`).
    pub async fn answer_ack_call(&self, callee_id: &str, call_id: i64) -> Result<Value> {
        let params = json!({ "calleeId": callee_id, "callId": call_id, "status": 0, "imei": self.imei() });
        let url = self.svc("voice_call", "/api/voicecall/answerack")?;
        self.get_encrypted(&url, params).await
    }

    /// End an in-progress call.
    pub async fn end_call(&self, uid_to: &str, call_id: i64) -> Result<Value> {
        let params = json!({
            "uidTo": uid_to,
            "callId": call_id,
            "status": 3,
            "imei": self.imei(),
        });
        let url = self.svc("voice_call", "/api/voicecall/endcall")?;
        self.get_encrypted(&url, params).await
    }

    /// `requestOldMessages` convenience over the listener (used by the message listener on cipher_key).
    /// `last_action_id` = actionId cuối đã xử lý (None → từ đầu hàng đợi); `first` = trang đầu của đợt.
    pub fn request_old_messages(&self, thread_type: ThreadType, last_action_id: Option<&str>, first: bool) {
        self.listener.request_old_messages(thread_type, last_action_id, first);
    }
}

/// Coerce a JSON value (string | array | number) into a `Vec<String>` of ids.
fn to_id_vec(v: &Value) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Number(n) => vec![n.to_string()],
        Value::Array(a) => a
            .iter()
            .filter_map(|x| match x {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

fn mentions_nonempty(m: &Option<Value>) -> bool {
    matches!(m, Some(Value::Array(a)) if !a.is_empty())
}

/// `String(x)` for a JSON scalar (number/string) — used to compare fileId values.
fn value_to_plain_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Lowercase file extension of a path (without the dot), or "" if none.
fn ext_of(path: &str) -> String {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default()
}

fn basename_of(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file")
        .to_string()
}

/// Read image dimensions from the raw bytes (no full decode), like `image-size`.
fn image_dims(bytes: &[u8]) -> Option<(i64, i64)> {
    imagesize::blob_size(bytes).ok().map(|s| (s.width as i64, s.height as i64))
}

/// Port of `getFullTimeFromMillisecond` — `HH:MM dd/MM/YYYY` (local time).
fn full_time_from_ms(ms: i64) -> String {
    use chrono::{Datelike, Local, TimeZone, Timelike};
    match Local.timestamp_millis_opt(ms).single() {
        Some(dt) => format!(
            "{:02}:{:02} {:02}/{:02}/{}",
            dt.hour(),
            dt.minute(),
            dt.day(),
            dt.month(),
            dt.year()
        ),
        None => String::new(),
    }
}

/// Is this payload's `type` a group? Accepts the number `1` (ThreadType::Group) or the string
/// "group" — the server handler passes a number, Postman-style callers may pass a string.
fn payload_is_group(payload: &Value) -> bool {
    match payload.get("type") {
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        Some(Value::String(s)) => s.eq_ignore_ascii_case("group"),
        _ => false,
    }
}

/// Chuẩn hoá convId cho `/api/pinconvers/*`: nhóm → "g"+id, user → "u"+id. Giữ nguyên nếu đã có
/// tiền tố "g"/"u" (khớp `e.startsWith("g")||e.startsWith("u")||(e="u"+e)` trong bundle Zalo).
fn pin_conv_id(id: &str, is_group: bool) -> String {
    if id.starts_with('g') || id.starts_with('u') {
        id.to_string()
    } else {
        format!("{}{}", if is_group { 'g' } else { 'u' }, id)
    }
}

/// Mã cảm xúc Zalo → `(rType, source)`. Port bảng switch trong `addReaction.ts`
/// (`source` luôn 6 cho cảm xúc có sẵn). Trả `(-1, 6)` cho mã chưa biết (tuỳ biến).
fn reaction_rtype(icon: &str) -> (i64, i64) {
    let rtype = match icon {
        ":>" => 0,          // HAHA
        "/-strong" => 3,    // LIKE
        "/-heart" => 5,     // HEART
        ":o" => 32,         // WOW
        ":-((" => 2,        // CRY
        ":-h" => 20,        // ANGRY
        ":-*" => 8,         // KISS
        ":')" => 7,         // TEARS_OF_JOY
        "/-shit" => 66,     // SHIT
        "/-rose" => 120,    // ROSE
        "/-break" => 65,    // BROKEN_HEART
        "/-weak" => 4,      // DISLIKE
        ";xx" => 29,        // LOVE
        "/-ok" => 68,       // OK
        "/-v" => 69,        // PEACE
        "/-thanks" => 70,   // THANKS
        "/-punch" => 71,    // PUNCH
        "_()_" => 73,       // PRAY
        "/-no" => 131,      // NO
        ":((" => 16,        // VERY_SAD
        "b-)" => 26,        // SUNGLASSES
        ":))" => 62,        // BIG_LAUGH
        "/-beer" => 99,     // BEER
        _ => -1,            // tuỳ biến — gọi kèm rType/source
    };
    (rtype, 6)
}
