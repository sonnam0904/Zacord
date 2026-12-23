// SPDX-License-Identifier: GPL-3.0-or-later
//
// Ô tìm kiếm trên thanh tiêu đề (kiểu Discord):
//   - Mặc định tìm TOÀN BỘ: hội thoại theo tên/biệt danh + tin nhắn theo nội dung (server, không dấu).
//   - Tab "Danh bạ": tìm bạn bè theo tên / SĐT, kể cả người chưa có hội thoại → Enter mở chat mới. Tab "Tất cả"
//     cũng gợi ý vài người trong danh bạ chưa có hội thoại.
//   - Ctrl+F khi đang mở một hội thoại → chỉ tìm trong hội thoại đó (chip "Trong: <tên> ✕").
//   - Gõ/dán SĐT hoặc link tài khoản (https://zalo.me/<số|username>, kể cả OA) → mục "Tài khoản Zalo":
//     Enter mở chat với tài khoản đó (giống tìm qua SĐT ở "Thêm bạn").
//   - Danh sách kết quả thả xuống: ↑/↓ chọn, Enter mở, Esc đóng; bấm tin nhắn → nhảy tới đúng tin.

use std::ops::Range;
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, HighlightStyle, MouseButton, SharedString,
    StyledText, Window, anchored, deferred, div, point, prelude::*, px, rgb,
};
use serde_json::Value;

use crate::bridge::{AccountKind, Contact, FriendSource, ThreadType, ZcaClient, jstr};
use crate::theme;
use crate::ui::conversation_list::ConversationList;
use crate::ui::text_input::{InputEvent, NavKey, TextInput};
use crate::ui::{self, AccountRef, icons, images};

pub const SEARCH_W: f32 = 560.0;
/// Cửa sổ hẹp hơn mức này → ô tìm kiếm thu thành nút (không đủ chỗ cho ô 560px + các nút tiện ích + nút cửa sổ).
const COMPACT_BELOW: f32 = SEARCH_W + 460.0;
const MAX_CONVS: usize = 6;
const MAX_MESSAGES: usize = 40;
/// Số người trong danh bạ gợi ý ở tab "Tất cả" / từng kênh, và số dòng tối đa vẽ ở tab "Danh bạ".
const MAX_CONTACTS_MIXED: usize = 5;
const MAX_CONTACTS: usize = 100;
/// Danh bạ đã tải quá mức này → tải lại ở lần tìm kế tiếp (có thể vừa kết bạn thêm).
const CONTACTS_TTL: Duration = Duration::from_secs(300);
/// Tải danh bạ lỗi → chờ chừng này rồi mới thử lại.
const CONTACTS_RETRY: Duration = Duration::from_secs(10);

pub enum GlobalSearchEvent {
    /// Mở hội thoại `id` của kênh `kind` (MainWindow chuyển sang tài khoản đó trước).
    OpenConv { kind: AccountKind, id: String },
    /// Nhảy tới một tin: {convId, type, name, msgId, cliMsgId}.
    Jump(Value),
    /// Mở chat 1-1 với tài khoản tìm qua SĐT / link zalo.me, hoặc người trong danh bạ của kênh `kind`.
    OpenUser { kind: AccountKind, uid: String, name: String, avatar: String, is_oa: bool },
    /// Mở hồ sơ tài khoản đó (kết bạn / nhắn tin).
    ShowProfile { uid: String, name: String, avatar: String, source: FriendSource },
}

/// Tài khoản tìm được qua SĐT / link.
#[derive(Clone)]
struct FoundUser {
    uid: String,
    name: String,
    avatar: String,
    is_oa: bool,
    /// Nguồn lời mời nếu kết bạn từ hồ sơ (SĐT gõ trong ô tìm / link zalo.me SĐT / username).
    source: FriendSource,
}

/// Trạng thái tra cứu tài khoản (chỉ khi chuỗi tìm trông như SĐT / link zalo.me).
enum UserLookup {
    Off,
    Loading,
    Found(FoundUser),
    Failed(String),
}

/// Chuỗi tìm trông như SĐT hoặc link tài khoản Zalo → tra cứu tài khoản (server phân tích kỹ).
fn looks_like_user_lookup(q: &str) -> bool {
    let l = q.trim().to_ascii_lowercase();
    if l.contains("zalo.me/") || l.contains("zaloapp.com/") || l.starts_with("zalo:") {
        return !l.contains("zalo.me/g/");
    }
    let compact: String = l.chars().filter(|c| !matches!(c, ' ' | '.' | '-' | '(' | ')')).collect();
    let d = compact.strip_prefix('+').unwrap_or(&compact);
    d.chars().all(|c| c.is_ascii_digit())
        && match d.len() {
            9 => true,
            10 | 11 => d.starts_with('0') || d.starts_with("84"),
            12 => d.starts_with("84"),
            _ => false,
        }
}

/// Phạm vi tìm: một hội thoại (id, loại, tên).
#[derive(Clone)]
struct Scope {
    id: String,
    title: String,
}

struct MsgHit {
    kind: AccountKind,
    conv_id: String,
    ty: ThreadType,
    msg_id: String,
    cli_msg_id: String,
    sender: String,
    sender_id: String,
    avatar: String,
    text: String,
    ts: i64,
}

/// Tab lọc kết quả.
#[derive(Clone, Copy, PartialEq)]
enum Tab {
    All,
    Kind(AccountKind),
    Contacts,
}

/// Danh bạ của một kênh (tải một lần, dùng lại cho các lần gõ sau).
struct ContactBook {
    kind: AccountKind,
    list: Vec<Contact>,
    at: Instant,
    loading: bool,
    error: Option<String>,
}

/// Một người trong danh bạ khớp chuỗi tìm.
struct ContactHit {
    kind: AccountKind,
    contact: Contact,
    /// Đã có hội thoại trong danh sách → tab "Tất cả" không lặp lại (đã nằm ở mục Hội thoại).
    has_conv: bool,
}

/// Mức khớp của một liên hệ (nhỏ = tốt hơn): 0 đầu tên, 1 đầu một từ trong tên, 2 giữa từ, 3 theo SĐT.
/// `q` đã gấp không dấu.
fn contact_rank(c: &Contact, q: &str) -> Option<u8> {
    if q.is_empty() {
        return None;
    }
    let name = ui::fold_vn(&c.display_name);
    if name.starts_with(q) {
        return Some(0);
    }
    if name.split(|ch: char| !ch.is_alphanumeric()).any(|w| w.starts_with(q)) || name.contains(&format!(" {q}")) {
        return Some(1);
    }
    if name.contains(q) {
        return Some(2);
    }
    // SĐT: "0989…", "+84 989…", "84989…" là một số; cần ít nhất 3 chữ số để khỏi khớp tràn lan.
    if !q.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, ' ' | '.' | '-' | '+' | '(' | ')')) {
        return None;
    }
    let digits = |s: &str| s.chars().filter(char::is_ascii_digit).collect::<String>();
    let (want, phone) = (digits(q), digits(&c.phone));
    if want.len() < 3 || phone.is_empty() {
        return None;
    }
    let local = |s: &str| format!("0{}", s.strip_prefix("84").or(s.strip_prefix('0')).unwrap_or(s));
    (local(&phone).contains(&want) || format!("84{}", &local(&phone)[1..]).contains(&want)).then_some(3)
}

enum Item {
    User,
    Conv(usize),
    Contact(usize),
    Msg(usize),
}

pub struct GlobalSearch {
    client: ZcaClient,
    conv_list: Entity<ConversationList>,
    input: Entity<TextInput>,
    scope: Option<Scope>,
    /// Các kênh chat khác đang đăng nhập (MainWindow cập nhật) — tìm toàn bộ gộp cả các kênh này.
    others: Vec<AccountRef>,
    /// Tab lọc kết quả. Các tab theo kênh chỉ hiện khi có từ 2 kênh trở lên.
    tab: Tab,
    books: Vec<ContactBook>,
    contacts: Vec<ContactHit>,
    open: bool,
    convs: Vec<(AccountKind, String, ThreadType, String, String)>,
    msgs: Vec<MsgHit>,
    user: UserLookup,
    loading: bool,
    error: Option<String>,
    selected: usize,
    generation: usize,
}

impl EventEmitter<GlobalSearchEvent> for GlobalSearch {}

impl Focusable for GlobalSearch {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

/// Byte range trong `text` khớp `q` (đã fold không dấu) — để tô đậm đoạn khớp.
fn fold_match(text: &str, q: &str) -> Option<Range<usize>> {
    if q.is_empty() {
        return None;
    }
    // Gấp TỪNG ký tự (giữ ánh xạ vị trí): mỗi ký tự gốc → chuỗi đã gấp (thường 1 ký tự).
    let mut folded = String::new();
    let mut owner: Vec<usize> = Vec::new(); // byte trong `folded` → byte bắt đầu của ký tự gốc
    for (i, c) in text.char_indices() {
        let f = ui::fold_vn(&c.to_string());
        for _ in 0..f.len() {
            owner.push(i);
        }
        folded.push_str(&f);
    }
    let start = folded.find(q)?;
    let end_f = start + q.len();
    let s = *owner.get(start)?;
    let last = *owner.get(end_f - 1)?;
    let e = last + text[last..].chars().next().map_or(0, char::len_utf8);
    Some(s..e)
}

/// Đoạn trích quanh chỗ khớp (một dòng, cắt "…" hai đầu) + range khớp trong đoạn trích.
fn snippet(text: &str, q: &str) -> (String, Option<Range<usize>>) {
    let flat = text.replace(['\n', '\r'], " ");
    let Some(m) = fold_match(&flat, q) else { return (ui::ellipsize(&flat, 120), None) };
    let before: Vec<(usize, char)> = flat[..m.start].char_indices().collect();
    let cut = if before.len() > 40 { before[before.len() - 40].0 } else { 0 };
    let mut out = String::new();
    if cut > 0 {
        out.push('…');
    }
    let shift = out.len() as isize - cut as isize;
    out.push_str(&flat[cut..]);
    let range = ((m.start as isize + shift) as usize)..((m.end as isize + shift) as usize);
    // Cắt đuôi dài.
    let max_end = range.end + 160;
    if out.len() > max_end {
        let mut end = max_end;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('…');
    }
    (out, Some(range))
}

fn date_label(ts: i64) -> String {
    let Some(t) = Local.timestamp_millis_opt(ts).single() else { return String::new() };
    if t.date_naive() == Local::now().date_naive() { t.format("%H:%M").to_string() } else { t.format("%d/%m/%Y").to_string() }
}

impl GlobalSearch {
    pub fn new(client: ZcaClient, conv_list: Entity<ConversationList>, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            let mut input = TextInput::new("Tìm hội thoại, danh bạ hoặc tin nhắn", cx).with_text_size(14.0);
            input.set_intercept_nav(true);
            input
        });
        cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Changed => this.query_changed(cx),
            // Ô này bật intercept_nav nên Enter (và Tab) tới dưới dạng Nav(Tab) → chọn kết quả đang tô sáng.
            InputEvent::Submit | InputEvent::Nav(NavKey::Tab) => this.activate(this.selected, cx),
            InputEvent::Nav(NavKey::Down) => this.move_sel(1, cx),
            InputEvent::Nav(NavKey::Up) => this.move_sel(-1, cx),
            InputEvent::Nav(NavKey::Escape) => this.close(cx),
            _ => {}
        })
        .detach();
        Self {
            client,
            conv_list,
            input,
            scope: None,
            others: Vec::new(),
            tab: Tab::All,
            books: Vec::new(),
            contacts: Vec::new(),
            open: false,
            convs: Vec::new(),
            msgs: Vec::new(),
            user: UserLookup::Off,
            loading: false,
            error: None,
            selected: 0,
            generation: 0,
        }
    }

    /// Ctrl+F: tìm trong hội thoại `id` (None = toàn bộ) và đưa con trỏ vào ô tìm kiếm.
    pub fn focus_with_scope(
        &mut self,
        scope: Option<(String, ThreadType, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.scope = scope.map(|(id, _ty, title)| Scope { id, title });
        self.update_placeholder(cx);
        let fh = self.input.read(cx).focus_handle(cx);
        window.focus(&fh, cx);
        self.open = true;
        self.query_changed(cx);
    }

    /// Các kênh chat khác đang đăng nhập (không gồm kênh của ô tìm này).
    pub fn set_others(&mut self, others: Vec<AccountRef>) {
        let own = self.client.kind();
        self.others = others.into_iter().filter(|a| a.kind != own).collect();
        if self.others.is_empty() && matches!(self.tab, Tab::Kind(_)) {
            self.tab = Tab::All;
        }
    }

    fn multi(&self) -> bool {
        !self.others.is_empty() && self.scope.is_none()
    }

    fn tab_allows(&self, kind: AccountKind) -> bool {
        match self.tab {
            Tab::All => true,
            Tab::Kind(k) => k == kind,
            Tab::Contacts => false,
        }
    }

    /// Các liên hệ hiện ở tab đang chọn (chỉ số trong `contacts`).
    fn shown_contacts(&self) -> Vec<usize> {
        let all = 0..self.contacts.len();
        match self.tab {
            Tab::Contacts => all.take(MAX_CONTACTS).collect(),
            _ => all
                .filter(|&i| !self.contacts[i].has_conv && self.tab_allows(self.contacts[i].kind))
                .take(MAX_CONTACTS_MIXED)
                .collect(),
        }
    }

    /// (kênh, client, danh sách hội thoại) của mọi kênh đang đăng nhập, kênh của ô này đứng đầu.
    fn channels(&self) -> Vec<(AccountKind, ZcaClient, Entity<ConversationList>)> {
        std::iter::once((self.client.kind(), self.client.clone(), self.conv_list.clone()))
            .chain(self.others.iter().map(|a| (a.kind, a.client.clone(), a.conv_list.clone())))
            .collect()
    }

    /// Tải danh bạ các kênh nếu chưa có / đã cũ (chạy nền; xong thì lọc lại theo chuỗi đang gõ).
    fn load_contacts(&mut self, cx: &mut Context<Self>) {
        for (kind, client, _) in self.channels() {
            let book = match self.books.iter_mut().position(|b| b.kind == kind) {
                Some(i) => {
                    let b = &mut self.books[i];
                    let ttl = if b.error.is_some() { CONTACTS_RETRY } else { CONTACTS_TTL };
                    if b.loading || b.at.elapsed() < ttl {
                        continue;
                    }
                    b
                }
                None => {
                    self.books.push(ContactBook { kind, list: Vec::new(), at: Instant::now(), loading: false, error: None });
                    self.books.last_mut().unwrap()
                }
            };
            book.loading = true;
            ui::api(cx, move || client.contacts(), move |this, result, cx| {
                let Some(b) = this.books.iter_mut().find(|b| b.kind == kind) else { return };
                b.loading = false;
                b.at = Instant::now();
                match result {
                    Ok(list) => {
                        b.list = list;
                        b.error = None;
                    }
                    Err(e) => b.error = Some(e.to_string()),
                }
                this.filter_contacts(cx);
                cx.notify();
            });
        }
    }

    fn filter_contacts(&mut self, cx: &mut Context<Self>) {
        self.contacts.clear();
        let q = ui::fold_vn(self.input.read(cx).text().trim());
        if q.is_empty() || self.scope.is_some() {
            return;
        }
        let mut hits: Vec<(u8, String, ContactHit)> = Vec::new();
        for (kind, _, list) in self.channels() {
            let Some(book) = self.books.iter().find(|b| b.kind == kind) else { continue };
            let list = list.read(cx);
            for c in book.list.iter().filter(|c| !c.user_id.is_empty()) {
                if let Some(rank) = contact_rank(c, &q) {
                    let has_conv = list.conv_info(&c.user_id).is_some();
                    hits.push((rank, ui::fold_vn(&c.display_name), ContactHit { kind, contact: c.clone(), has_conv }));
                }
            }
        }
        hits.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        self.contacts = hits.into_iter().map(|h| h.2).collect();
    }

    fn conv_list_for(&self, kind: AccountKind) -> Entity<ConversationList> {
        self.others.iter().find(|a| a.kind == kind).map_or_else(|| self.conv_list.clone(), |a| a.conv_list.clone())
    }

    /// Dev (`ZACORD_OPEN_DIALOG=search`): mở sẵn hộp tìm kiếm với một từ khoá để chụp ảnh UI.
    pub fn debug_open(&mut self, cx: &mut Context<Self>) {
        self.open = true;
        self.input.update(cx, |input, cx| input.set_text("lớp", cx));
        self.query_changed(cx);
    }

    fn update_placeholder(&mut self, cx: &mut Context<Self>) {
        let placeholder = match &self.scope {
            Some(s) => format!("Tìm trong {}", s.title),
            None => "Tìm hội thoại, danh bạ hoặc tin nhắn".to_string(),
        };
        self.input.update(cx, |input, cx| input.set_placeholder(placeholder, cx));
    }

    fn clear_scope(&mut self, cx: &mut Context<Self>) {
        self.scope = None;
        self.update_placeholder(cx);
        self.query_changed(cx);
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        cx.notify();
    }

    fn items(&self) -> Vec<Item> {
        let mut items: Vec<Item> = Vec::new();
        if matches!(self.user, UserLookup::Found(_)) && self.tab_allows(AccountKind::Zalo) {
            items.push(Item::User);
        }
        items.extend((0..self.convs.len()).filter(|&i| self.tab_allows(self.convs[i].0)).map(Item::Conv));
        items.extend(self.shown_contacts().into_iter().map(Item::Contact));
        items.extend((0..self.msgs.len()).filter(|&i| self.tab_allows(self.msgs[i].kind)).map(Item::Msg));
        items
    }

    fn move_sel(&mut self, delta: isize, cx: &mut Context<Self>) {
        let n = self.items().len();
        if n == 0 {
            return;
        }
        self.open = true;
        self.selected = (self.selected as isize + delta).rem_euclid(n as isize) as usize;
        cx.notify();
    }

    fn activate(&mut self, ix: usize, cx: &mut Context<Self>) {
        let items = self.items();
        let Some(item) = items.get(ix) else { return };
        match item {
            Item::User => {
                let UserLookup::Found(u) = &self.user else { return };
                cx.emit(GlobalSearchEvent::OpenUser {
                    kind: AccountKind::Zalo,
                    uid: u.uid.clone(),
                    name: u.name.clone(),
                    avatar: u.avatar.clone(),
                    is_oa: u.is_oa,
                });
            }
            Item::Conv(i) => {
                let Some((kind, id, ..)) = self.convs.get(*i) else { return };
                cx.emit(GlobalSearchEvent::OpenConv { kind: *kind, id: id.clone() });
            }
            Item::Contact(i) => {
                let Some(h) = self.contacts.get(*i) else { return };
                cx.emit(GlobalSearchEvent::OpenUser {
                    kind: h.kind,
                    uid: h.contact.user_id.clone(),
                    name: h.contact.display_name.clone(),
                    avatar: h.contact.avatar.clone(),
                    is_oa: false,
                });
            }
            Item::Msg(i) => {
                let Some(hit) = self.msgs.get(*i) else { return };
                let name =
                    self.conv_list_for(hit.kind).read(cx).conv_info(&hit.conv_id).map(|(t, _, _)| t).unwrap_or_default();
                cx.emit(GlobalSearchEvent::Jump(serde_json::json!({
                    "account": if hit.kind == AccountKind::Lotus { "lotus" } else { "zalo" },
                    "convId": hit.conv_id,
                    "type": if hit.ty == ThreadType::Group { "group" } else { "user" },
                    "name": name,
                    "msgId": hit.msg_id,
                    "cliMsgId": hit.cli_msg_id,
                    "ts": hit.ts,
                })));
            }
        }
        self.open = false;
        cx.notify();
    }

    fn query_changed(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).text().trim().to_string();
        self.generation += 1;
        let generation = self.generation;
        self.selected = 0;
        self.error = None;
        self.open = true;
        if query.is_empty() {
            self.convs.clear();
            self.contacts.clear();
            self.msgs.clear();
            self.user = UserLookup::Off;
            self.loading = false;
            cx.notify();
            return;
        }
        // Tên hội thoại: lọc tại chỗ (tức thì). Chỉ khi tìm toàn bộ.
        self.convs = Vec::new();
        if self.scope.is_none() {
            self.load_contacts(cx);
            for (kind, _, list) in self.channels() {
                self.convs.extend(
                    list.read(cx).search_names(&query, MAX_CONVS).into_iter().map(|(id, ty, t, a)| (kind, id, ty, t, a)),
                );
            }
        }
        self.filter_contacts(cx);
        // Tra cứu SĐT / link zalo.me: chỉ Zalo.
        let zalo_client = if self.client.kind() == AccountKind::Zalo {
            Some(self.client.clone())
        } else {
            self.others.iter().find(|a| a.kind == AccountKind::Zalo).map(|a| a.client.clone())
        };
        let lookup_user = self.scope.is_none() && looks_like_user_lookup(&query) && zalo_client.is_some();
        self.user = if lookup_user { UserLookup::Loading } else { UserLookup::Off };
        self.loading = true;
        cx.notify();
        // Nội dung tin: gõ xong ~0.3s mới gọi server.
        ui::after(cx, Duration::from_millis(300), move |this, cx| {
            if this.generation != generation {
                return;
            }
            if let Some(client) = zalo_client.clone().filter(|_| lookup_user) {
                let q = query.clone();
                ui::api(cx, move || client.find_user_by_link(&q), move |this, result, cx| {
                    if this.generation != generation {
                        return;
                    }
                    this.user = match result {
                        Ok(o) => {
                            let d = o.get("data").unwrap_or(&o);
                            let uid = jstr(d, "uid");
                            if uid.is_empty() {
                                UserLookup::Failed("Không tìm thấy tài khoản Zalo.".into())
                            } else {
                                let name = [jstr(d, "display_name"), jstr(d, "zalo_name")]
                                    .into_iter()
                                    .find(|n| !n.is_empty())
                                    .unwrap_or_else(|| uid.clone());
                                UserLookup::Found(FoundUser {
                                    uid,
                                    name,
                                    avatar: jstr(d, "avatar"),
                                    is_oa: d.get("isOA").and_then(Value::as_bool).unwrap_or(false),
                                    source: FriendSource::from_lookup(&jstr(d, "source"), false),
                                })
                            }
                        }
                        Err(e) if e.status == 404 || e.status == 400 => UserLookup::Failed("Không tìm thấy tài khoản Zalo.".into()),
                        Err(e) => UserLookup::Failed(format!("Lỗi tra cứu: {}", e.message)),
                    };
                    // Tài khoản luôn đứng đầu danh sách → chọn sẵn để Enter mở chat ngay.
                    this.selected = 0;
                    cx.notify();
                });
            }
            // Tìm trong một hội thoại → chỉ kênh của ô này; tìm toàn bộ → mọi kênh, gộp mới nhất trước.
            let clients: Vec<ZcaClient> = if this.scope.is_some() {
                vec![this.client.clone()]
            } else {
                std::iter::once(this.client.clone()).chain(this.others.iter().map(|a| a.client.clone())).collect()
            };
            let thread = this.scope.as_ref().map(|s| s.id.clone());
            let q = query.clone();
            ui::api(
                cx,
                move || {
                    let (mut all, mut errors) = (Vec::new(), Vec::new());
                    for c in &clients {
                        match c.search_messages(&q, thread.as_deref(), MAX_MESSAGES) {
                            Ok(list) => all.extend(list.into_iter().map(|m| (c.kind(), m))),
                            Err(e) => errors.push(format!("{}: {e}", c.kind().service_name())),
                        }
                    }
                    all.sort_by_key(|(_, m)| std::cmp::Reverse(m.get("ts").and_then(Value::as_i64).unwrap_or(0)));
                    if all.is_empty() && !errors.is_empty() { Err(errors.join("; ")) } else { Ok(all) }
                },
                move |this, result, cx| {
                    if this.generation != generation {
                        return;
                    }
                    this.loading = false;
                    match result {
                        Ok(list) => {
                            this.msgs = list
                                .iter()
                                .map(|(kind, m)| MsgHit {
                                    kind: *kind,
                                    conv_id: jstr(m, "convId"),
                                    ty: if m.get("threadType").and_then(Value::as_i64) == Some(1) {
                                        ThreadType::Group
                                    } else {
                                        ThreadType::User
                                    },
                                    msg_id: jstr(m, "msgId"),
                                    cli_msg_id: jstr(m, "cliMsgId"),
                                    sender: jstr(m, "name"),
                                    sender_id: match jstr(m, "colorId") {
                                        c if c.is_empty() => jstr(m, "fromId"),
                                        c => c,
                                    },
                                    avatar: jstr(m, "avatar"),
                                    text: jstr(m, "text"),
                                    ts: m.get("ts").and_then(Value::as_i64).unwrap_or(0),
                                })
                                .collect();
                        }
                        Err(e) => this.error = Some(format!("Lỗi tìm kiếm: {e}")),
                    }
                    cx.notify();
                },
            );
        });
    }

    fn section(title: &str) -> AnyElement {
        div()
            .px(px(10.))
            .pt(px(8.))
            .pb(px(4.))
            .text_size(px(11.))
            .font_weight(FontWeight::BOLD)
            .text_color(rgb(theme::TEXT_DIM))
            .child(SharedString::from(title.to_uppercase()))
            .into_any_element()
    }

    fn render_dropdown(&self, max_h: f32, cx: &mut Context<Self>) -> AnyElement {
        let query = self.input.read(cx).text().trim().to_string();
        let q = ui::fold_vn(&query);
        let mut list = div()
            .id("global-search-results")
            .flex()
            .flex_col()
            .max_h(px(max_h))
            .overflow_y_scroll()
            .pb(px(6.));
        if query.is_empty() {
            let hint = match &self.scope {
                Some(s) => format!("Gõ để tìm tin nhắn trong {}.", s.title),
                None => "Gõ để tìm hội thoại và người trong danh bạ theo tên, tin nhắn theo nội dung, hoặc dán SĐT / link zalo.me để nhắn tin với tài khoản đó. Ctrl+F khi đang mở một hội thoại để chỉ tìm trong hội thoại đó.".to_string(),
            };
            return div()
                .p(px(12.))
                .text_size(px(13.))
                .text_color(rgb(theme::TEXT_DIM))
                .child(SharedString::from(hint))
                .into_any_element();
        }
        let mut ix = 0usize;
        // Tab lọc: Tất cả | Lotus Chat | Zalo | Danh bạ (tab theo kênh chỉ khi có từ 2 kênh).
        if self.scope.is_none() {
            let mut tabs = div().flex().gap(px(4.)).px(px(10.)).pt(px(8.)).pb(px(2.));
            let mut entries = vec![(Tab::All, "Tất cả".to_string())];
            if self.multi() {
                entries.extend(self.channels().into_iter().map(|(k, ..)| (Tab::Kind(k), k.service_name().to_string())));
            }
            entries.push((Tab::Contacts, "Danh bạ".to_string()));
            for (ti, (tab, label)) in entries.into_iter().enumerate() {
                let within = |kind: AccountKind| tab == Tab::All || tab == Tab::Kind(kind);
                let n = if tab == Tab::Contacts {
                    self.contacts.len()
                } else {
                    self.convs.iter().filter(|c| within(c.0)).count() + self.msgs.iter().filter(|m| within(m.kind)).count()
                };
                let on = self.tab == tab;
                tabs = tabs.child(
                    div()
                        .id(("gs-tab", ti))
                        .px(px(10.))
                        .py(px(3.))
                        .rounded(px(12.))
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .cursor_pointer()
                        .when(on, |d| d.bg(rgb(theme::BLURPLE)).text_color(rgb(theme::WHITE)))
                        .when(!on, |d| d.bg(rgb(theme::BG_INPUT)).text_color(rgb(theme::TEXT_MUTED)).hover(|s| s.bg(rgb(theme::BG_BTN_HOVER))))
                        .child(SharedString::from(if n > 0 { format!("{label} · {n}") } else { label }))
                        // Không cướp focus khỏi ô tìm (mất focus → hộp kết quả đóng).
                        .on_mouse_down(gpui::MouseButton::Left, |_, window, _| window.prevent_default())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.tab = tab;
                            this.selected = 0;
                            cx.notify();
                        })),
                );
            }
            list = list.child(tabs);
        }
        let tagged = self.multi() && !matches!(self.tab, Tab::Kind(_));
        if !matches!(self.user, UserLookup::Off) && self.tab_allows(AccountKind::Zalo) {
            list = list.child(Self::section("Tài khoản Zalo"));
            let status = |text: SharedString, color: u32| {
                div().px(px(16.)).py(px(6.)).text_size(px(13.)).text_color(rgb(color)).child(text)
            };
            match &self.user {
                UserLookup::Loading => list = list.child(status("Đang tìm tài khoản…".into(), theme::TEXT_DIM)),
                UserLookup::Failed(msg) => list = list.child(status(msg.clone().into(), theme::TEXT_DIM)),
                UserLookup::Found(u) => {
                    let on = ix == self.selected;
                    let i = ix;
                    let profile = (!u.is_oa).then(|| {
                        let (uid, name, avatar, source) = (u.uid.clone(), u.name.clone(), u.avatar.clone(), u.source.clone());
                        div()
                            .id("gs-user-profile")
                            .px(px(8.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .text_size(px(12.))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)).text_color(rgb(theme::TEXT_BRIGHT)))
                            .child("Hồ sơ")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open = false;
                                cx.emit(GlobalSearchEvent::ShowProfile {
                                    uid: uid.clone(),
                                    name: name.clone(),
                                    avatar: avatar.clone(),
                                    source: source.clone(),
                                });
                                cx.notify();
                            }))
                    });
                    list = list.child(
                        div()
                            .id("gs-user")
                            .mx(px(6.))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .px(px(8.))
                            .py(px(6.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .when(on, |d| d.bg(rgb(theme::BG_HOVER)))
                            .when(!on, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                            .child(images::avatar(&u.avatar, &u.name, 32.0, cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .child(SharedString::from(u.name.clone())),
                            )
                            .children(profile)
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(theme::TEXT_DIM))
                                    .child(if u.is_oa { "Official Account · Nhắn tin" } else { "Nhắn tin" }),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.activate(i, cx))),
                    );
                    ix += 1;
                }
                UserLookup::Off => {}
            }
        }
        let shown_convs: Vec<&(AccountKind, String, ThreadType, String, String)> =
            self.convs.iter().filter(|c| self.tab_allows(c.0)).collect();
        if !shown_convs.is_empty() {
            list = list.child(Self::section("Hội thoại"));
            for (kind, id, ty, title, avatar) in shown_convs {
                let on = ix == self.selected;
                let i = ix;
                let (name, hl) = match fold_match(title, &q) {
                    Some(r) => (title.clone(), vec![(r, HighlightStyle { font_weight: Some(FontWeight::BOLD), color: Some(rgb(theme::YELLOW).into()), ..Default::default() })]),
                    None => (title.clone(), Vec::new()),
                };
                let _ = id;
                list = list.child(
                    div()
                        .id(("gs-conv", i))
                        .mx(px(6.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(4.))
                        .cursor_pointer()
                        .when(on, |d| d.bg(rgb(theme::BG_HOVER)))
                        .when(!on, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                        .child(images::avatar(avatar, title, 32.0, cx))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme::TEXT_BRIGHT))
                                .child(StyledText::new(SharedString::from(name)).with_highlights(hl)),
                        )
                        .children(tagged.then(|| ui::account_tag(*kind)))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_DIM))
                                .child(if *ty == ThreadType::Group { "Nhóm" } else { "Tin nhắn trực tiếp" }),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.activate(i, cx))),
                );
                ix += 1;
            }
        }
        // Danh bạ: tab riêng hiện mọi người khớp; tab khác chỉ gợi ý người CHƯA có hội thoại.
        let only_contacts = self.tab == Tab::Contacts && self.scope.is_none();
        let shown = self.shown_contacts();
        if !shown.is_empty() || only_contacts {
            list = list.child(Self::section(if only_contacts { "Danh bạ" } else { "Danh bạ · chưa nhắn tin" }));
        }
        let note = |text: String, color: u32| {
            div().px(px(16.)).py(px(6.)).text_size(px(13.)).text_color(rgb(color)).child(SharedString::from(text))
        };
        let more = self.contacts.len().saturating_sub(shown.len());
        for ci in shown {
            let h = &self.contacts[ci];
            let on = ix == self.selected;
            let i = ix;
            let name = if h.contact.display_name.is_empty() { h.contact.user_id.clone() } else { h.contact.display_name.clone() };
            let hl: Vec<_> = fold_match(&name, &q)
                .map(|r| (r, HighlightStyle { font_weight: Some(FontWeight::BOLD), color: Some(rgb(theme::YELLOW).into()), ..Default::default() }))
                .into_iter()
                .collect();
            list = list.child(
                div()
                    .id(("gs-contact", i))
                    .mx(px(6.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(on, |d| d.bg(rgb(theme::BG_HOVER)))
                    .when(!on, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                    .child(images::avatar(&h.contact.avatar, &name, 32.0, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(14.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(theme::TEXT_BRIGHT))
                            .child(StyledText::new(SharedString::from(name)).with_highlights(hl)),
                    )
                    .children(tagged.then(|| ui::account_tag(h.kind)))
                    .child(div().flex_none().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(
                        if h.contact.phone.is_empty() { "Nhắn tin".to_string() } else { h.contact.phone.clone() },
                    )))
                    .on_click(cx.listener(move |this, _, _, cx| this.activate(i, cx))),
            );
            ix += 1;
        }
        if only_contacts {
            let loading = self.books.iter().any(|b| b.loading && b.list.is_empty());
            for b in self.books.iter().filter(|b| b.list.is_empty()) {
                if let Some(e) = &b.error {
                    list = list.child(note(format!("Không tải được danh bạ {}: {e}", b.kind.service_name()), theme::RED));
                }
            }
            if loading {
                list = list.child(note("Đang tải danh bạ…".into(), theme::TEXT_DIM));
            } else if self.contacts.is_empty() {
                list = list.child(note("Không có ai trong danh bạ khớp.".into(), theme::TEXT_DIM));
            } else if more > 0 {
                list = list.child(note(format!("Còn {more} người khác — gõ thêm để thu hẹp."), theme::TEXT_DIM));
            }
            return list.into_any_element();
        }
        list = list.child(Self::section(match &self.scope {
            Some(s) => format!("Tin nhắn trong {}", s.title),
            None => "Tin nhắn".to_string(),
        }
        .as_str()));
        if self.loading {
            list = list.child(div().px(px(16.)).py(px(6.)).text_size(px(13.)).text_color(rgb(theme::TEXT_DIM)).child("Đang tìm…"));
        } else if let Some(err) = &self.error {
            list = list.child(div().px(px(16.)).py(px(6.)).text_size(px(13.)).text_color(rgb(theme::RED)).child(SharedString::from(err.clone())));
        } else if !self.msgs.iter().any(|m| self.tab_allows(m.kind)) {
            list = list.child(div().px(px(16.)).py(px(6.)).text_size(px(13.)).text_color(rgb(theme::TEXT_DIM)).child("Không có tin nhắn nào khớp."));
        }
        let infos: Vec<Option<(String, String, ThreadType)>> =
            self.msgs.iter().map(|m| self.conv_list_for(m.kind).read(cx).conv_info(&m.conv_id)).collect();
        for (mi, hit) in self.msgs.iter().enumerate() {
            if !self.tab_allows(hit.kind) {
                continue;
            }
            let on = ix == self.selected;
            let i = ix;
            let (text, range) = snippet(&hit.text, &q);
            let hl = range
                .map(|r| vec![(r, HighlightStyle { font_weight: Some(FontWeight::BOLD), color: Some(rgb(theme::YELLOW).into()), ..Default::default() })])
                .unwrap_or_default();
            let (conv_title, conv_ty) = infos[mi].as_ref().map(|(t, _, ty)| (t.clone(), *ty)).unwrap_or((String::new(), hit.ty));
            let sender = if hit.sender.is_empty() { "Người dùng Zalo".to_string() } else { hit.sender.clone() };
            let color = theme::name_color_in(&hit.conv_id, &hit.sender_id);
            let show_conv = self.scope.is_none() && !conv_title.is_empty() && conv_title != sender;
            list = list.child(
                div()
                    .id(("gs-msg", i))
                    .mx(px(6.))
                    .flex()
                    .items_start()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(7.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(on, |d| d.bg(rgb(theme::BG_HOVER)))
                    .when(!on, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                    .child(div().flex_none().pt(px(2.)).child(images::avatar(&hit.avatar, &sender, 32.0, cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(
                                        div()
                                            .flex_none()
                                            .max_w(px(220.))
                                            .truncate()
                                            .text_size(px(14.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(color)
                                            .child(SharedString::from(sender)),
                                    )
                                    .when(show_conv, |d| {
                                        d.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(px(12.))
                                                .text_color(rgb(theme::TEXT_DIM))
                                                .child(SharedString::from(format!(
                                                    "{} {}",
                                                    if conv_ty == ThreadType::Group { "#" } else { "@" },
                                                    conv_title
                                                ))),
                                        )
                                    })
                                    .when(!show_conv, |d| d.child(div().flex_1()))
                                    .children(tagged.then(|| ui::account_tag(hit.kind)))
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(11.))
                                            .text_color(rgb(theme::TEXT_DIM))
                                            .child(SharedString::from(date_label(hit.ts))),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(19.))
                                    .text_color(rgb(theme::TEXT))
                                    .child(StyledText::new(SharedString::from(text)).with_highlights(hl)),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.activate(i, cx))),
            );
            ix += 1;
        }
        list.into_any_element()
    }
}

impl Render for GlobalSearch {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Dev (ZACORD_OPEN_DIALOG=search): hiện hộp kết quả cả khi cửa sổ chưa có focus (chụp ảnh UI).
        let focused = self.input.read(cx).is_focused(window)
            || std::env::var("ZACORD_OPEN_DIALOG").is_ok_and(|v| v == "search");
        let show = self.open && focused;
        let scope_chip = self.scope.clone().map(|s| {
            div()
                .id("gs-scope")
                .flex()
                .flex_none()
                .items_center()
                .gap(px(4.))
                .max_w(px(180.))
                .pl(px(8.))
                .pr(px(4.))
                .py(px(1.))
                .rounded(px(4.))
                .bg(rgb(theme::BLURPLE))
                .text_size(px(12.))
                .text_color(rgb(theme::WHITE))
                .child(div().min_w_0().truncate().child(SharedString::from(format!("Trong: {}", s.title))))
                .child(
                    div()
                        .id("gs-scope-x")
                        .size(px(16.))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded(px(3.))
                        .cursor_pointer()
                        .hover(|st| st.bg(theme::alpha(0x000000, 0.25)))
                        .child(icons::icon("close", 11.0, theme::WHITE))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.clear_scope(cx);
                            let fh = this.input.read(cx).focus_handle(cx);
                            window.focus(&fh, cx);
                        })),
                )
        });
        // Cửa sổ hẹp: ô tìm kiếm thu thành một nút; bấm → hộp tìm kiếm nổi giữa cửa sổ (kiểu Discord).
        let viewport = window.viewport_size();
        let compact = f32::from(viewport.width) < COMPACT_BELOW;
        if !compact && self.open && !focused {
            self.open = false; // dropdown đã ẩn do mất focus → không bật lại thành hộp nổi khi thu hẹp cửa sổ
        }
        let search_box = |this: &Self, big: bool, chip: Option<gpui::Stateful<gpui::Div>>, cx: &mut Context<Self>| {
            let lit = focused || big;
            div()
                .id("gs-box")
                .w_full()
                .h(px(if big { 46. } else { 30. }))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(8.))
                .px(px(if big { 14. } else { 10. }))
                .rounded(px(if big { 8. } else { 6. }))
                .bg(rgb(if lit { theme::BG_DARKEST } else { theme::BG_SIDEBAR }))
                .border_1()
                .border_color(rgb(if focused { theme::BLURPLE } else { theme::BORDER }))
                .child(icons::icon("search", if big { 18.0 } else { 15.0 }, if lit { theme::TEXT } else { theme::TEXT_DIM }))
                .children(chip)
                .child(div().flex_1().min_w_0().child(this.input.clone()))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open = true;
                    let fh = this.input.read(cx).focus_handle(cx);
                    window.focus(&fh, cx);
                    cx.notify();
                }))
        };
        if compact {
            let panel_w = (f32::from(viewport.width) - 32.).min(SEARCH_W + 40.);
            let button = ui::icon_button("gs-compact", "search", "Tìm hội thoại, danh bạ hoặc tin nhắn (Ctrl+F)").on_click(cx.listener(
                |this, _, window, cx| {
                    this.open = true;
                    let fh = this.input.read(cx).focus_handle(cx);
                    window.focus(&fh, cx);
                    this.query_changed(cx);
                },
            ));
            return div()
                .flex_none()
                .child(button)
                .when(self.open, |d| {
                    d.child(
                        deferred(
                            anchored().position(point(px(0.), px(0.))).child(
                                div()
                                    .id("gs-backdrop")
                                    .w(viewport.width)
                                    .h(viewport.height)
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .pt(px((f32::from(viewport.height) * 0.12).clamp(48., 120.)))
                                    .bg(theme::alpha(0x000000, 0.6))
                                    .occlude()
                                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| this.close(cx)))
                                    .child(
                                        div()
                                            .id("gs-modal")
                                            .w(px(panel_w))
                                            .flex()
                                            .flex_col()
                                            .gap(px(8.))
                                            .p(px(16.))
                                            .font_family(theme::FONT_UI)
                                            .text_color(rgb(theme::TEXT))
                                            .text_size(px(14.))
                                            .rounded(px(10.))
                                            .bg(rgb(theme::BG_MENU))
                                            .border_1()
                                            .border_color(rgb(theme::BG_SIDEBAR))
                                            .shadow_lg()
                                            // Bấm trong hộp không đóng (chỉ bấm ra nền mờ mới đóng).
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                            .child(search_box(self, true, scope_chip, cx))
                                            .child(self.render_dropdown((f32::from(viewport.height) - 260.).clamp(160., 560.), cx)),
                                    ),
                            ),
                        )
                        .with_priority(3),
                    )
                })
                .into_any_element();
        }
        div()
            .relative()
            .w(px(SEARCH_W))
            .h(px(30.))
            .flex_none()
            .font_family(theme::FONT_UI)
            .text_color(rgb(theme::TEXT_BRIGHT))
            .text_size(px(14.))
            .child(search_box(self, false, scope_chip, cx))
            .when(show, |d| {
                d.child(
                    deferred(
                        div()
                            .id("gs-dropdown")
                            .absolute()
                            .top(px(36.))
                            .left(px(-60.))
                            .w(px(SEARCH_W + 120.0))
                            .font_family(theme::FONT_UI)
                            .text_color(rgb(theme::TEXT))
                            .text_size(px(14.))
                            .rounded(px(8.))
                            .bg(rgb(theme::BG_MENU))
                            .border_1()
                            .border_color(rgb(theme::BG_SIDEBAR))
                            .shadow_lg()
                            .occlude()
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close(cx)))
                            .child(self.render_dropdown(560., cx)),
                    )
                    .with_priority(3),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_matching() {
        let c = |name: &str, phone: &str| Contact { display_name: name.into(), phone: phone.into(), ..Default::default() };
        let rank = |name: &str, phone: &str, q: &str| contact_rank(&c(name, phone), &ui::fold_vn(q));
        assert_eq!(rank("Mẹ Cún", "", "me"), Some(0));
        assert_eq!(rank("Nguyễn Nam Sơn", "", "sơn"), Some(1));
        assert_eq!(rank("Nguyễn Nam Sơn", "", "nam son"), Some(1));
        assert_eq!(rank("Customer", "", "me"), Some(2));
        assert_eq!(rank("An", "0912", "me"), None);
        // Cùng một số, viết kiểu nào cũng ra.
        for phone in ["84989123456", "+84989123456", "0989123456"] {
            for q in ["0989123456", "84989123456", "+84 989 123 456", "0989.123", "123456"] {
                assert_eq!(rank("An", phone, q), Some(3), "{phone} / {q}");
            }
        }
        assert_eq!(rank("An", "0989123456", "09"), None); // quá ngắn
        assert_eq!(rank("An", "", "0989"), None);
    }

    #[test]
    fn folded_match_maps_back() {
        let t = "Cho thuê nhà Đội cấn";
        let r = fold_match(t, "doi can").unwrap();
        assert_eq!(&t[r], "Đội cấn");
        let (s, r) = snippet(t, "thue");
        assert_eq!(&s[r.unwrap()], "thuê");
    }
}
