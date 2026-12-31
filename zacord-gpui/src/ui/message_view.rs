// SPDX-License-Identifier: GPL-3.0-or-later
//
// MessageView — khu chat chính kiểu Discord: header + danh sách tin (cuộn, phân trang lùi) + ô nhập.
//
// Mô hình: `loaded` giữ các tin đã nạp (mới nhất trước, như server trả); `items` là danh sách đã
// dựng theo thứ tự hiển thị (cũ → mới) gồm vạch ngày, vạch "MỚI" và các dòng tin. `items` được vẽ
// bằng `gpui::list` canh ĐÁY (kiểu chat log) nên tin mới bám đáy, kéo tin cũ giữ nguyên khung nhìn.
//
// Phần dựng element nằm ở `message_render.rs` (cùng `impl MessageView`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, Local, TimeZone};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, ListAlignment, ListOffset, ListState,
    Pixels, Point, Subscription, Window, list, prelude::*, px,
};
use serde_json::{Value, json};

use crate::bridge::{
    ApiError, ApiResult, Kind, Message, ParsedContent, Reaction, ReadState, Reader, StickerInfo, ThreadType, ZcaClient, jarr, jstr, parse_content,
};
use crate::ui::audio_player::{self, Track};
use crate::ui::forward::{self, ForwardItem, MAX_FORWARD, SelectKey};
use crate::ui::completion_popup::{CompletionItem, CompletionPopup};
use crate::ui::images::jxl_to_jpg;
use crate::ui::message_dialogs::{
    ConfirmDialog, Confirmed, MessageDetailsDialog, PickItem, PickListDialog, PickResult, PromptDialog, PromptResult,
};
use crate::ui::reminders::{
    ReminderDetailDialog, ReminderDetailEvent, ReminderEditDialog, ReminderEditResult, ReminderItem,
    save_reminder_source,
};
use crate::ui::media_picker::{MediaPicker, PickerEvent, PickerTab};
use crate::ui::text_input::{InputEvent, NavKey, TextInput};
use crate::ui::{self, AppEvent};

/// Khoảng cách tối đa để gộp 2 tin liên tiếp cùng người gửi (kiểu Discord): 7 phút.
const GROUP_GAP_MS: i64 = 7 * 60 * 1000;
/// Giới hạn đính kèm: Zalo nhận file tới 1 GB; mỗi lượt gửi tối đa 10 tệp.
const MAX_ATTACHMENT_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ATTACHMENTS: usize = 10;
const PAGE: usize = 50;
/// Số tin nạp quanh một tin cũ khi nhảy tới nó.
const JUMP_PAGE: usize = 60;

/// 6 cảm xúc chuẩn của Zalo cho hàng reaction nhanh.
pub(super) const QUICK_REACTIONS: [&str; 6] = ["❤️", "👍", "🤣", "😮", "😢", "😡"];

/// Các emoji có mã cảm xúc Zalo tương ứng (gửi lên được) + tên kiểu Discord.
pub(super) const EMOJI_LIST: [(&str, &str); 17] = [
    ("❤️", ":heart:"),
    ("👍", ":thumbsup:"),
    ("👎", ":thumbsdown:"),
    ("👌", ":ok_hand:"),
    ("🤣", ":rofl:"),
    ("😂", ":joy:"),
    ("😆", ":laughing:"),
    ("😍", ":heart_eyes:"),
    ("😘", ":kiss:"),
    ("😎", ":sunglasses:"),
    ("😮", ":open_mouth:"),
    ("😢", ":cry:"),
    ("😡", ":rage:"),
    ("🙏", ":pray:"),
    ("🌹", ":rose:"),
    ("💔", ":broken_heart:"),
    ("🍺", ":beer:"),
];

/// Emoji hiển thị (UI) → mã cảm xúc Zalo (gửi lên server). Chỉ map các mã mà server biết rType
/// (xem reaction_rtype trong crate zca); emoji ngoài bảng → "" (không gửi, chỉ hiển thị local).
fn zalo_reaction_code(emoji: &str) -> &'static str {
    match emoji {
        "👍" => "/-strong",
        "❤️" => "/-heart",
        "🤣" => ":>",  // HAHA của Zalo = mặt cười nghiêng ngả
        "😂" => ":')", // TEARS_OF_JOY
        "😮" => ":o",
        "😢" => ":-((",
        "😡" => ":-h",
        "👎" => "/-weak",
        "👌" => "/-ok",
        "🙏" => "/-thanks",
        "😍" => ";xx",
        "😎" => "b-)",
        "😆" => ":))",
        "🌹" => "/-rose",
        "🍺" => "/-beer",
        "💔" => "/-break",
        "😘" => ":-*",
        _ => "",
    }
}

/// Mã cảm xúc Zalo → emoji hiển thị (ngược của `zalo_reaction_code`, thêm các mã chỉ nhận về).
/// Mã lạ → None (UI hiện nguyên mã).
pub(super) fn reaction_emoji(code: &str) -> Option<&'static str> {
    crate::bridge::content::zalo_emoticon(code)
}

fn local_time(ts_ms: i64) -> Option<DateTime<Local>> {
    if ts_ms <= 0 { None } else { Local.timestamp_millis_opt(ts_ms).single() }
}

pub(super) fn time_text(ts_ms: i64) -> String {
    local_time(ts_ms).map(|d| d.format("%H:%M").to_string()).unwrap_or_default()
}

pub(super) fn day_key(ts_ms: i64) -> String {
    local_time(ts_ms).map(|d| d.format("%d/%m/%Y").to_string()).unwrap_or_default()
}

/// Gộp khoảng trắng liên tiếp thành một dấu cách + trim (QString::simplified).
fn simplified(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Một dòng tin đã dựng.
pub(super) struct MsgRow {
    pub uid: u64, // id nội bộ ổn định của dòng (element id, tham chiếu từ menu/hành động)
    pub msg: Message,
    pub pc: ParsedContent,
    pub grouped: bool,  // tin tiếp theo của CÙNG người gửi liền trước → ẩn avatar + tên/giờ
    pub recalled: bool, // đã thu hồi sẵn lúc nạp (type recalled / chat.undo)
    pub undone: bool,   // vừa bị thu hồi realtime → làm mờ + gắn nhãn
    pub who: String,    // tên hiển thị (server resolve, fallback id)
    pub avatar: String,
    pub text: String, // văn bản của tin (sao chép / trả lời / chuyển tiếp)
    pub reactions: Vec<Reaction>, // chip cảm xúc đã gộp (server + thao tác local chờ đồng bộ)
    /// Nếu dòng này đại diện cho một album nhiều ảnh: (full urls, thumb urls).
    pub album: Option<(Vec<String>, Vec<String>)>,
}

/// Tin của mình đang được sửa trong ô nhập (phím ↑).
#[derive(Clone)]
pub(super) struct Editing {
    msg: Message,
    /// Chữ trước khi sửa.
    original: String,
}

pub(super) enum Item {
    DateDivider(String),
    Unread(i64),
    Message(Box<MsgRow>),
}

#[derive(Clone, Debug, Default)]
pub(super) struct MemberEntry {
    pub uid: String,
    pub name: String,
    pub avatar: String,
    pub username: String,
    /// Có trong danh sách thành viên của nhóm đang mở (false = chỉ có trong danh bạ).
    pub in_group: bool,
}

/// Số dòng gợi ý @ tối đa, và số dòng giữ cho người ngoài nhóm khi cả hai khối đều dài.
const MENTION_MAX: usize = 8;
const MENTION_OUTSIDE_MIN: usize = 3;

/// Lọc người theo `query` rồi chia hai khối (trong nhóm, ngoài nhóm). `senders` = người đã nhắn trong hội thoại,
/// tính là trong nhóm.
fn split_mentions<'a>(members: &'a [MemberEntry], senders: &HashSet<String>, query: &str) -> (Vec<&'a MemberEntry>, Vec<&'a MemberEntry>) {
    let q = query.to_lowercase();
    let (mut inside, mut outside): (Vec<_>, Vec<_>) = members
        .iter()
        .filter(|m| q.is_empty() || m.label().to_lowercase().contains(&q) || m.username.to_lowercase().contains(&q))
        .partition(|m| m.in_group || senders.contains(&m.uid));
    inside.truncate(MENTION_MAX - outside.len().min(MENTION_OUTSIDE_MIN));
    outside.truncate(MENTION_MAX - inside.len());
    (inside, outside)
}

impl MemberEntry {
    fn label(&self) -> &str {
        if self.name.is_empty() { &self.uid } else { &self.name }
    }
}

/// Lệnh / = một "tin nhắn nhanh" (quick message) của tài khoản Zalo: gõ /keyword → chèn `content`.
#[derive(Clone, Debug)]
struct SlashCommand {
    name: String,    // keyword (vd "chao")
    content: String, // nội dung tin nhắn nhanh (message.title) → chèn vào ô nhập
}

/// Một mention đã chèn vào ô nhập — để dựng lại pos/len lúc gửi (nhóm mới áp dụng).
#[derive(Clone, Debug)]
struct PendingMention {
    display: String,
    uid: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompMode {
    None,
    Mention,
    Command,
}

/// Menu nổi đang mở cho một tin.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MenuKind {
    Context, // menu chuột phải đầy đủ
    Emoji,   // popup chọn thêm biểu cảm
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Submenu {
    None,
    Emoji,
    Remind,
    Pin,
}

/// Đoạn chữ đang bôi đen trong MỘT tin nhắn (kéo chuột trên nội dung text).
pub(super) struct TextSel {
    pub uid: u64,
    /// Chuỗi đang hiển thị (đã thay mã biểu cảm) — chỉ số byte tính trên chuỗi này.
    pub text: String,
    pub anchor: usize,
    pub head: usize,
    pub dragging: bool,
}

impl TextSel {
    pub fn range(&self) -> std::ops::Range<usize> {
        let fix = |mut i: usize| {
            i = i.min(self.text.len());
            while !self.text.is_char_boundary(i) {
                i -= 1;
            }
            i
        };
        fix(self.anchor.min(self.head))..fix(self.anchor.max(self.head))
    }
}

pub(super) struct MenuState {
    pub uid: u64,
    pub kind: MenuKind,
    pub pos: Point<Pixels>,
    pub sub: Submenu,
}

pub struct MessageView {
    pub(super) client: ZcaClient,
    pub(super) thread_id: String,
    pub(super) title: String, // tiêu đề thread đang mở (để reload)
    pub(super) ty: ThreadType,
    pub(super) is_oa: bool,
    pub(super) is_stranger: bool,
    pub(super) pin_active: bool,
    /// OA đang mở đã bị mình chặn chưa (`oa_status.blocked`). None = chưa biết / không phải OA.
    pub(super) oa_blocked: Option<bool>,

    // Phân trang "kéo lên để xem tin cũ": buffer tin đã nạp (newest-first) + con trỏ ts cũ nhất.
    loaded: Vec<Message>,
    oldest_ts: i64,
    loading_older: bool,
    no_more_older: bool,
    pending_unread: i64,
    load_gen: u64, // tăng mỗi lần load_thread → bỏ kết quả của lần nạp cũ

    pub(super) items: Vec<Item>,
    pub(super) list_state: ListState,
    pub(super) scrollbar: super::chat_scrollbar::ChatScrollbar,
    next_uid: u64,
    last_day: String,     // ngày của row cuối đã thêm (append/đáy)
    top_day: String,      // ngày của row ở ĐỈNH (để prepend gỡ divider khi liền ngày)
    last_from_id: String, // người gửi của row cuối — để gộp tin liên tiếp cùng người
    last_ts: i64,

    // album ảnh của thread đang mở: albumId → (index → (fullUrl, thumbUrl)); + album đã render.
    albums: HashMap<String, BTreeMap<i32, (String, String)>>,
    rendered_albums: HashSet<String>,

    // cache url sticker theo id (tránh gọi /stickers lặp cho cùng sticker).
    pub(super) sticker_urls: HashMap<String, StickerInfo>,
    sticker_pending: HashSet<String>,

    // Nhắc hẹn: ecard chỉ nhúng TIÊU ĐỀ CẮT NGẮN; tiêu đề ĐẦY ĐỦ lấy từ listReminders (cache).
    pub(super) reminder_titles: HashMap<String, String>,
    reminder_fetch_scheduled: bool,

    /// Tin của tôi trong hội thoại đang mở đã được đọc tới đâu.
    pub(super) read_state: ReadState,
    read_gen: u64,
    /// Dòng (uid) của tin mới nhất tôi gửi đã có người đọc / tin mới nhất tôi gửi nhưng chưa ai đọc.
    pub(super) read_mark: Option<u64>,
    pub(super) sent_mark: Option<u64>,
    /// Nhóm: những người đã đọc tin ở `read_mark` (msg_id, danh sách).
    pub(super) mark_readers: (String, Vec<Reader>),

    /// Tin đang ghim trong hội thoại (thanh ghim ở đầu khung chat) + tin đang hiện trên thanh.
    pub(super) pins: Vec<Message>,
    pub(super) pin_ix: usize,
    /// Đang xổ danh sách mọi tin ghim.
    pub(super) pins_open: bool,
    pins_gen: u64,

    // Nhảy tới tin gốc của nhắc hẹn.
    pending_jump: Option<(String, String)>, // (msgId, cliMsgId)
    /// Đang xem một đoạn cũ: danh sách dừng trước tin mới nhất (tin mới hơn chưa nạp).
    newer_gap: bool,
    loading_newer: bool,
    pub(super) flash_uid: Option<u64>,
    /// Thanh action của tin (uid) đang được trỏ chuột — giữ thanh hiện khi chuột rời tin đi lên thanh
    /// (với tin gộp, thanh nằm phía trên, ngoài vùng hover của tin).
    pub(super) bar_hover: Option<u64>,
    /// Các id của tài khoản đang đăng nhập (uid ngắn + id dài) — nhận ra tin CỦA MÌNH (chỉ tin đó được thu hồi).
    pub(super) my_ids: HashSet<String>,
    /// Tin (uid) đang được trỏ chuột.
    pub(super) row_hover: Option<u64>,
    /// Bề ngang danh sách tin ở frame trước (thanh action gọn khi hẹp).
    pub(super) list_w: f32,
    pub(super) flash_gen: usize, // tăng mỗi lần nháy → hiệu ứng chạy lại kể cả khi nhảy tới cùng một tin
    /// Hiệu ứng cảm xúc mới: row uid → (lượt, các mã cảm xúc vừa TĂNG). Chip tương ứng nảy lên + emoji
    /// bay lên mờ dần (xem `REACTION_FX_MS` ở message_render); tự gỡ khi hết hiệu ứng.
    pub(super) reaction_fx: HashMap<u64, (usize, Vec<String>)>,
    reaction_fx_gen: usize,

    pub(super) input: Entity<TextInput>,
    /// Banner "đang trả lời": (nhãn, quote gửi kèm {uidFrom,msgId,cliMsgId,ts,msgType,content,ttl}).
    pub(super) reply: Option<(String, Value)>,

    // Thanh gợi ý sticker theo text (kiểu Zalo/Discord).
    pub(super) suggest: Vec<StickerInfo>,
    suggest_gen: u64,

    // Tự động hoàn thành @ (mention) + / (lệnh).
    pub(super) members: Vec<MemberEntry>,
    members_loaded: bool,
    members_loading: bool,
    /// Máy chủ trả ĐỦ thành viên nhóm (nhóm đông / siêu nhóm Lotus: chỉ một phần hoặc không có).
    members_complete: bool,
    commands: Vec<SlashCommand>,
    commands_loaded: bool,
    commands_loading: bool,
    pending_mentions: Vec<PendingMention>,
    pub(super) completer: CompletionPopup,
    comp_mode: CompMode,
    comp_start: Option<usize>, // vị trí byte của ký tự '@'/'/' kích hoạt gợi ý

    // Bảng chọn Ảnh động / Sticker / Emoji nổi trên ô nhập + menu nút [+].
    pub(super) picker: Entity<MediaPicker>,
    pub(super) picker_open: bool,
    pub(super) plus_menu_open: bool,
    /// File chờ gửi (khay phía trên ô nhập) — gửi kèm khi nhấn Enter.
    pub(super) attachments: Vec<PathBuf>,
    /// Thông báo xanh tạm thời dưới ô nhập (vd "Đã lên lịch gửi…").
    pub(super) send_notice: Option<String>,
    /// Số lượt gửi file/sticker/GIF đang chạy nền + lỗi gửi gần nhất (banner trên ô nhập).
    pub(super) uploads: usize,
    /// Tiến độ tải lên Zalo của các lượt gửi tệp đang chạy: upload_id → (đã gửi, tổng) byte.
    pub(super) upload_progress: HashMap<String, (u64, u64)>,
    pub(super) send_error: Option<String>,

    pub(super) menu: Option<MenuState>,
    pub(super) text_sel: Option<TextSel>,
    /// Lần nhấn chuột gần nhất trên chữ của tin là chuột PHẢI (mở menu) → không coi là bấm link / @nhắc tên.
    pub(super) text_right_press: std::rc::Rc<std::cell::Cell<bool>>,
    pub(super) editing: Option<Editing>,
    /// Đang chọn nhiều tin để chuyển tiếp (None = không ở chế độ chọn). Giữ sẵn nội dung cần gửi nên không mất
    /// khi danh sách tin nạp lại.
    pub(super) selected: Option<BTreeMap<SelectKey, ForwardItem>>,
    pub(super) select_focus: FocusHandle,
    /// Số lượt chuyển tiếp đang chạy nền.
    pub(super) forwarding: usize,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<AppEvent> for MessageView {}

impl MessageView {
    /// Tin này có âm thanh nghe được trong app (tin thoại hoặc file mp3/wav/…)? → mục danh sách phát.
    pub(super) fn audio_track(&self, row: &MsgRow) -> Option<Track> {
        let pc = &row.pc;
        if row.recalled || row.undone || !pc.url.starts_with("http") {
            return None;
        }
        match pc.kind {
            Kind::Audio => Some(Track {
                url: pc.url.clone(),
                title: format!("Tin nhắn thoại — {}", row.who),
                subtitle: self.title.clone(),
                ext: String::new(),
            }),
            Kind::File if audio_player::is_audio_ext(&pc.file_ext) => Some(Track {
                url: pc.url.clone(),
                title: if pc.file_name.is_empty() { "Tệp âm thanh".to_string() } else { pc.file_name.clone() },
                subtitle: format!("{} · {}", row.who, self.title),
                ext: pc.file_ext.clone(),
            }),
            _ => None,
        }
    }

    /// Nút ▶ trên thẻ âm thanh của dòng `uid`: danh sách phát = mọi âm thanh đã nạp của hội thoại này
    /// (theo thứ tự thời gian), bắt đầu từ dòng được bấm. Bấm lại bài đang phát → tạm dừng/tiếp tục.
    pub(super) fn play_audio(&mut self, uid: u64, cx: &mut Context<Self>) {
        let mut tracks: Vec<Track> = Vec::new();
        let mut index = None;
        for item in &self.items {
            let Item::Message(row) = item else {
                continue;
            };
            let Some(track) = self.audio_track(row) else {
                continue;
            };
            if row.uid == uid {
                index = Some(tracks.len());
            }
            // Cùng một file được gửi lại nhiều lần → chỉ giữ một mục (trạng thái phát tra theo url).
            if row.uid == uid || !tracks.iter().any(|t| t.url == track.url) {
                tracks.push(track);
            }
        }
        let Some(index) = index else {
            return;
        };
        audio_player::player(cx).update(cx, |player, cx| player.play_or_toggle(tracks, index, cx));
    }

    pub fn new(client: ZcaClient, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            let mut input = TextInput::new("Nhắn tin...", cx).with_text_size(15.0).with_newline();
            input.set_disabled(true, cx);
            input
        });
        let picker = cx.new(|cx| MediaPicker::new(client.clone(), cx));
        let subscriptions =
            vec![cx.subscribe(&input, Self::on_input_event), cx.subscribe(&picker, Self::on_picker_event)];

        let list_state = ListState::new(0, ListAlignment::Bottom, px(1200.));
        // PRELOAD: cuộn tới gần đỉnh → kéo trước trang tin cũ, để khi người dùng cuộn tới nơi thì tin
        // đã sẵn (không có cảm giác phân trang).
        let weak = cx.weak_entity();
        list_state.set_scroll_handler(move |event, _window, cx| {
            if event.is_scrolled && event.visible_range.start <= 12 {
                weak.update(cx, |this, cx| this.load_older(cx)).ok();
            }
            // Đang xem đoạn cũ, cuộn xuống gần cuối đoạn → nạp tiếp tin mới hơn.
            if event.visible_range.end + 12 >= event.count {
                weak.update(cx, |this, cx| this.load_newer(cx)).ok();
            }
        });

        MessageView {
            client,
            thread_id: String::new(),
            title: String::new(),
            ty: ThreadType::User,
            is_oa: false,
            is_stranger: false,
            pin_active: false,
            oa_blocked: None,
            loaded: Vec::new(),
            oldest_ts: 0,
            loading_older: false,
            no_more_older: false,
            pending_unread: 0,
            load_gen: 0,
            items: Vec::new(),
            list_state,
            scrollbar: Default::default(),
            next_uid: 1,
            last_day: String::new(),
            top_day: String::new(),
            last_from_id: String::new(),
            last_ts: 0,
            albums: HashMap::new(),
            rendered_albums: HashSet::new(),
            sticker_urls: HashMap::new(),
            sticker_pending: HashSet::new(),
            reminder_titles: HashMap::new(),
            reminder_fetch_scheduled: false,
            read_state: ReadState::default(),
            read_gen: 0,
            read_mark: None,
            sent_mark: None,
            mark_readers: Default::default(),
            pins: Vec::new(),
            pin_ix: 0,
            pins_open: false,
            pins_gen: 0,
            pending_jump: None,
            newer_gap: false,
            loading_newer: false,
            flash_uid: None,
            bar_hover: None,
            my_ids: HashSet::new(),
            row_hover: None,
            list_w: 0.,
            flash_gen: 0,
            reaction_fx: HashMap::new(),
            reaction_fx_gen: 0,
            input,
            reply: None,
            suggest: Vec::new(),
            suggest_gen: 0,
            members: Vec::new(),
            members_loaded: false,
            members_loading: false,
            members_complete: false,
            commands: Vec::new(),
            commands_loaded: false,
            commands_loading: false,
            pending_mentions: Vec::new(),
            completer: CompletionPopup::default(),
            comp_mode: CompMode::None,
            comp_start: None,
            picker,
            picker_open: false,
            plus_menu_open: false,
            attachments: Vec::new(),
            send_notice: None,
            uploads: 0,
            upload_progress: HashMap::new(),
            send_error: None,
            menu: None,
            text_sel: None,
            text_right_press: Default::default(),
            editing: None,
            selected: None,
            select_focus: cx.focus_handle(),
            forwarding: 0,
            _subscriptions: subscriptions,
        }
    }

    fn load_my_ids(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        ui::api(cx, move || client.me(), |this, result, cx| {
            if let Ok(v) = result {
                this.my_ids = jarr(&v, "ids").iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
                this.update_read_marks(false, cx);
            }
        });
    }

    /// Tin do chính mình gửi? Chưa nạp được id của mình → chưa biết, coi như KHÔNG (menu tự cập nhật
    /// ngay khi nạp xong — `open_menu` gọi nạp nếu còn thiếu).
    pub(super) fn is_mine(&self, msg: &Message) -> bool {
        self.my_ids.contains(&msg.from_id)
    }

    pub fn current_thread(&self) -> &str {
        &self.thread_id
    }

    pub fn input_focus_handle(&self, cx: &App) -> FocusHandle {
        if self.selected.is_some() {
            return self.select_focus.clone(); // ô nhập đang nhường chỗ cho thanh chọn tin
        }
        self.input.read(cx).focus_handle(cx)
    }

    /// Phản ánh trạng thái GHIM của hội thoại đang mở lên nút 📌 header (xanh = đã ghim).
    /// Cập nhật trạng thái "người lạ" (vd vừa xoá bạn) nếu `thread_id` đang mở → nút kết bạn đổi màu.
    pub fn set_stranger(&mut self, thread_id: &str, is_stranger: bool, cx: &mut Context<Self>) {
        if self.thread_id == thread_id && self.is_stranger != is_stranger {
            self.is_stranger = is_stranger;
            cx.notify();
        }
    }

    /// Đổi tiêu đề (vd vừa đặt biệt danh) nếu `thread_id` đang mở.
    pub fn set_title(&mut self, thread_id: &str, title: String, cx: &mut Context<Self>) {
        if self.thread_id == thread_id && !title.is_empty() {
            self.title = title;
            cx.notify();
        }
    }

    pub fn set_pin_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.pin_active != active {
            self.pin_active = active;
            cx.notify();
        }
    }

    // ---- mở / nạp hội thoại --------------------------------------------------------------

    /// Mở một hội thoại. Bỏ qua nếu đã đang mở đúng thread đó (tránh gọi API lặp khi click liên tục
    /// cùng một room). `unread` → chèn vạch "MỚI" trước `unread` tin cuối.
    #[allow(clippy::too_many_arguments)]
    pub fn open_thread(
        &mut self,
        thread_id: String,
        ty: ThreadType,
        title: String,
        unread: i64,
        is_oa: bool,
        is_stranger: bool,
        cx: &mut Context<Self>,
    ) {
        self.is_oa = is_oa; // nhãn OA cạnh tiêu đề
        // Id của mình: nạp khi mở hội thoại (lúc tạo view chưa đăng nhập; đổi tài khoản → nạp lại).
        self.load_my_ids(cx);
        self.is_stranger = is_stranger;
        cx.notify();
        // Click lại đúng room đang mở → không fetch lại (chỉ fetch khi chuyển room khác).
        if thread_id == self.thread_id {
            return;
        }
        self.pending_unread = unread;
        self.oa_blocked = None;
        if is_oa {
            self.load_oa_blocked(thread_id.clone(), cx);
        }
        self.load_thread(thread_id.clone(), ty, title, cx);
        // Mở → đánh dấu đã đọc trên server (xoá badge).
        let client = self.client.clone();
        ui::api_detached(cx, move || client.mark_read(&thread_id, 0));
    }

    /// Đóng hội thoại đang mở (vd vừa bị khoá vào kho bảo mật Lotus): xoá tin đang hiển thị, khoá ô nhập.
    pub fn close_thread(&mut self, cx: &mut Context<Self>) {
        self.thread_id.clear();
        self.title.clear();
        self.cancel_edit(cx);
        self.selected = None;
        self.clear_pins();
        self.clear_read_state();
        self.cancel_reply(cx);
        self.hide_completer(cx);
        self.attachments.clear();
        self.picker_open = false;
        self.plus_menu_open = false;
        self.reset_render_state();
        self.list_state.reset(0);
        self.input.update(cx, |input, cx| {
            input.clear(cx);
            input.set_disabled(true, cx);
        });
        cx.notify();
    }

    /// Nguồn lời mời khi mở hồ sơ một người từ hội thoại đang mở: nhóm → "từ nhóm chung", 1-1 → "từ trò chuyện".
    pub(super) fn friend_source(&self) -> crate::bridge::FriendSource {
        match self.ty {
            ThreadType::Group => crate::bridge::FriendSource::Group(self.thread_id.clone()),
            ThreadType::User => crate::bridge::FriendSource::Chat,
        }
    }

    /// Đọc trạng thái chặn của OA từ profile (`oa_status.blocked`).
    fn load_oa_blocked(&mut self, oa_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let id = oa_id.clone();
        ui::api(cx, move || client.user_info(&id), move |this, result, cx| {
            if this.thread_id != oa_id {
                return; // đã chuyển sang hội thoại khác
            }
            if let Ok(info) = result {
                let blocked = info.raw.get("oa_status").and_then(|s| s.get("blocked").or_else(|| s.get("is_blocked")));
                this.oa_blocked = Some(blocked.and_then(Value::as_i64).unwrap_or(0) != 0);
                cx.notify();
            }
        });
    }

    /// Nút "Chặn" ở header OA: đang chặn → bỏ chặn ngay; chưa chặn → hỏi xác nhận rồi chặn.
    pub(super) fn toggle_block_oa(&mut self, cx: &mut Context<Self>) {
        if !self.is_oa || self.thread_id.is_empty() {
            return;
        }
        if self.oa_blocked == Some(true) {
            self.set_block_oa(false, cx);
            return;
        }
        let name = self.title.clone();
        let dialog = cx.new(|cx| {
            ConfirmDialog::new(
                format!("Chặn '{name}'"),
                format!("{name} sẽ không thể gửi tin nhắn cho bạn nữa. Bạn có chắc muốn chặn Official Account này không?"),
                "Chặn",
                true,
                cx,
            )
        });
        cx.subscribe(&dialog, |this, _, _: &Confirmed, cx| this.set_block_oa(true, cx)).detach();
        ui::open_modal(dialog, cx);
    }

    fn set_block_oa(&mut self, block: bool, cx: &mut Context<Self>) {
        let (client, oa_id) = (self.client.clone(), self.thread_id.clone());
        let id = oa_id.clone();
        ui::api(cx, move || client.block_oa(&id, block), move |this, result, cx| {
            if this.thread_id != oa_id {
                return;
            }
            match result {
                Ok(_) => {
                    this.oa_blocked = Some(block);
                    this.send_error = None;
                    this.send_notice =
                        Some(if block { "Đã chặn Official Account này." } else { "Đã bỏ chặn Official Account này." }.into());
                    ui::after(cx, Duration::from_secs(4), |this, cx| {
                        this.send_notice = None;
                        cx.notify();
                    });
                }
                Err(e) => {
                    this.send_error =
                        Some(format!("{} không thành công: {}", if block { "Chặn" } else { "Bỏ chặn" }, e.message));
                }
            }
            cx.notify();
        });
    }

    /// Tải lại thread đang mở (vd sau khi SSE kết nối lại).
    pub fn reload_current(&mut self, cx: &mut Context<Self>) {
        // Đang xem / đang mở một đoạn cũ → giữ nguyên chỗ đọc; tin mới nạp khi cuộn xuống.
        if self.newer_gap || self.pending_jump.is_some() {
            self.load_pins(cx);
            self.load_read_state(cx);
            return;
        }
        if !self.thread_id.is_empty() {
            self.load_thread(self.thread_id.clone(), self.ty, self.title.clone(), cx);
        }
    }

    fn reset_render_state(&mut self) {
        self.items.clear();
        self.last_day.clear();
        self.top_day.clear();
        self.last_from_id.clear();
        self.last_ts = 0;
        self.albums.clear();
        self.rendered_albums.clear();
        self.flash_uid = None;
        self.menu = None;
    }

    fn load_thread(&mut self, thread_id: String, ty: ThreadType, title: String, cx: &mut Context<Self>) {
        let switching = thread_id != self.thread_id;
        self.thread_id = thread_id.clone();
        self.ty = ty;
        self.title = if title.is_empty() { thread_id.clone() } else { title };
        self.input.update(cx, |input, cx| input.set_disabled(false, cx));
        if switching {
            self.cancel_reply(cx); // reset trả lời khi chuyển room
            self.cancel_edit(cx); // chữ đang sửa thuộc về room cũ
            self.selected = None;
            self.clear_pins();
            self.clear_read_state();
            self.pending_jump = None;
            // Reset autocomplete @/ cho room mới: ẩn popup, quên thành viên + mention cũ.
            self.hide_completer(cx);
            self.members.clear();
            self.members_loaded = false;
            self.members_loading = false;
            self.members_complete = false;
            self.pending_mentions.clear();
            self.input.update(cx, |input, cx| input.set_chips(Vec::new(), cx));
            self.suggest.clear();
            // File chờ gửi + bảng chọn thuộc về room cũ.
            self.attachments.clear();
            self.send_error = None;
            self.picker_open = false;
            self.plus_menu_open = false;
            // Dọn danh sách cũ ngay để không lộ tin của room trước trong lúc chờ mạng.
            self.reset_render_state();
            self.list_state.reset(0);
        }
        // Reset trạng thái phân trang cho room mới.
        self.loaded.clear();
        self.oldest_ts = 0;
        self.loading_older = false;
        self.no_more_older = false;
        self.newer_gap = false;
        self.loading_newer = false;
        self.load_pins(cx);
        self.load_read_state(cx);
        // Nạp SẴN thành viên/danh bạ để tô mention "@Tên" trong tin thành chip bấm được (không đợi gõ @).
        self.load_members_for_mention(cx);

        let unread = std::mem::take(&mut self.pending_unread);
        self.load_gen += 1;
        let generation = self.load_gen;
        let client = self.client.clone();
        ui::api(cx, move || client.messages(&thread_id, PAGE, 0), move |this, result, cx| {
            if this.load_gen != generation {
                return; // đã chuyển room khác
            }
            let Ok(msgs) = result else {
                this.pending_jump = None;
                return;
            };
            this.oldest_ts = msgs.last().map(|m| m.ts).unwrap_or(0); // tin cũ nhất → beforeTs kế
            this.no_more_older = this.is_last_page(msgs.len(), PAGE); // trang đầu đã thiếu ⇒ hết tin cũ
            this.loading_older = false;
            this.loaded = msgs; // buffer (newest-first)
            this.render_messages(unread, cx);
        });
        cx.notify();
    }

    /// Gom ảnh album theo group_layout_id (để render lưới + lightbox).
    fn collect_albums(&mut self, msgs: &[Message]) {
        for m in msgs {
            let pc = parse_content(m);
            if pc.kind == Kind::Photo && !pc.album_id.is_empty() {
                let full = if pc.url.is_empty() { pc.thumb_url.clone() } else { pc.url.clone() };
                self.albums.entry(pc.album_id).or_default().insert(pc.album_index, (full, pc.thumb_url));
            }
        }
    }

    /// Dựng một dòng tin. Trả None nếu tin thuộc một album đã được render ở dòng khác.
    fn build_row(&mut self, m: &Message, grouped: bool, cx: &mut Context<Self>) -> Option<MsgRow> {
        let pc = parse_content(m);
        // Ảnh thuộc album: chỉ render MỘT lưới cho cả album (ở tin đầu gặp).
        let mut album = None;
        if pc.kind == Kind::Photo && !pc.album_id.is_empty() {
            if let Some(map) = self.albums.get(&pc.album_id).filter(|map| map.len() > 1) {
                if !self.rendered_albums.insert(pc.album_id.clone()) {
                    return None;
                }
                // .jxl → .jpg để hiển thị/lightbox được
                let full = map.values().map(|(f, _)| jxl_to_jpg(f)).collect();
                let thumb = map.values().map(|(_, t)| jxl_to_jpg(t)).collect();
                album = Some((full, thumb));
            }
        }
        let recalled = m.r#type == "recalled" || m.r#type == "chat.undo";
        // Tên hiển thị: ưu tiên tên server resolve, fallback id.
        let who = if !m.sender_name.is_empty() {
            m.sender_name.clone()
        } else if m.from_id.is_empty() {
            "—".to_string()
        } else {
            m.from_id.clone()
        };
        let text = if recalled && pc.kind == Kind::Empty {
            "🚫 Tin nhắn đã được thu hồi".to_string()
        } else if pc.kind == Kind::Text {
            pc.text.clone()
        } else {
            pc.summary()
        };
        // Sticker không có URL trong content → resolve qua /stickers (cache theo id).
        if pc.kind == Kind::Sticker && !pc.sticker_id.is_empty() {
            self.resolve_sticker(&pc.sticker_id, cx);
        }
        // Thẻ tài khoản ngân hàng: tải trang dữ liệu (tên NH, STK, QR) ở nền.
        if pc.kind == Kind::BankCard && !pc.bank_data_url.is_empty() {
            self.resolve_bankcard(&pc.bank_data_url, cx);
            if let Some(Some(card)) = crate::bridge::bankcard::cached(&pc.bank_data_url) {
                self.resolve_bank_holder(&card.bin, &card.account, cx);
            }
        }
        // Thiệp kết bạn: sticker chào gợi ý để xem trước trên nút.
        if pc.kind == Kind::FriendCard && !pc.card_sticker_id.is_empty() {
            self.resolve_sticker(&pc.card_sticker_id, cx);
        }
        // Thẻ nhắc hẹn: lấy tiêu đề đầy đủ (ecard chỉ nhúng bản cắt ngắn).
        if pc.kind == Kind::Reminder && !pc.reminder_id.is_empty() && !self.reminder_titles.contains_key(&pc.reminder_id)
        {
            self.fetch_reminder_titles(cx);
        }
        let uid = self.next_uid;
        self.next_uid += 1;
        Some(MsgRow {
            uid,
            msg: m.clone(),
            pc,
            grouped,
            recalled,
            undone: false,
            who,
            avatar: m.sender_avatar.clone(),
            text,
            reactions: m.reactions.clone(),
            album,
        })
    }

    fn is_system(row: &MsgRow) -> bool {
        !row.recalled && matches!(row.pc.kind, Kind::System | Kind::FriendCard)
    }

    /// Append (realtime / dựng xuôi): chèn divider khi sang ngày mới rồi chèn row ở ĐÁY.
    fn push_message(&mut self, m: &Message, cx: &mut Context<Self>) {
        let day = day_key(m.ts);
        let new_day = !day.is_empty() && day != self.last_day;
        let grouped = !new_day
            && !m.from_id.is_empty()
            && m.from_id == self.last_from_id
            && (m.ts - self.last_ts) >= 0
            && (m.ts - self.last_ts) < GROUP_GAP_MS;
        let Some(mut row) = self.build_row(m, grouped, cx) else { return };
        if new_day {
            self.last_day = day.clone();
            self.items.push(Item::DateDivider(day));
        }
        // Dòng hệ thống (thiệp kết bạn, sự kiện nhóm…) không có avatar/tên → tin kế tiếp KHÔNG được gộp
        // vào nó (nếu gộp, tin đó mất tên và trông như của người gửi phía trên dòng hệ thống).
        let system = Self::is_system(&row);
        if system {
            row.grouped = false;
        }
        self.items.push(Item::Message(Box::new(row)));
        self.last_from_id = if system { String::new() } else { m.from_id.clone() };
        self.last_ts = m.ts;
    }

    /// Dựng lại TOÀN BỘ danh sách từ buffer `loaded` (newest-first). `unread` > 0 → chèn vạch "MỚI".
    fn render_messages(&mut self, unread: i64, cx: &mut Context<Self>) {
        self.reset_render_state();
        let msgs = std::mem::take(&mut self.loaded);
        self.collect_albums(&msgs);
        // Vị trí vạch "MỚI": trước `unread` tin mới nhất. msgs mới-nhất-trước → tin chưa đọc là các
        // index 0..unread-1; trong hiển thị (cũ→mới) vạch đặt trước index min(unread,size)-1.
        let boundary = if unread > 0 { Some((unread as usize).min(msgs.len()).saturating_sub(1)) } else { None };
        for i in (0..msgs.len()).rev() {
            if boundary == Some(i) {
                self.items.push(Item::Unread(unread));
                self.last_from_id.clear(); // tin đầu tiên sau vạch "MỚI" luôn hiện tên + avatar
            }
            self.push_message(&msgs[i], cx);
        }
        // Ngày của tin ở ĐỈNH danh sách (để prepend quyết định gỡ divider đỉnh khi liền ngày).
        self.top_day = msgs.last().map(|m| day_key(m.ts)).unwrap_or_default();
        self.loaded = msgs;
        self.list_state.reset(self.items.len()); // canh đáy → hiện tin mới nhất
        self.update_read_marks(false, cx);
        // Đang chờ nhảy tới một tin (vd vừa mở thread từ nhắc hẹn) → thử tìm sau khi render xong.
        if self.pending_jump.is_some() {
            self.try_jump_to_pending(cx);
        }
    }

    /// Chèn một KHỐI tin cũ (`older`, newest-first) lên ĐỈNH danh sách — chỉ dựng row mới (không
    /// rebuild), giữ nguyên khung nhìn. Nhờ vậy cuộn lên mượt, không giật dù lịch sử dài.
    fn prepend_older(&mut self, older: Vec<Message>, cx: &mut Context<Self>) {
        if older.is_empty() {
            return;
        }
        // Gom ảnh album của khối cũ vào albums TRƯỚC khi dựng row (để render lưới đúng).
        self.collect_albums(&older);

        // Nếu ngày MỚI-NHẤT của khối cũ trùng ngày đang ở đỉnh → gỡ divider đỉnh hiện tại (liền mạch).
        let newest_older_day = day_key(older[0].ts);
        let mut removed = 0;
        if newest_older_day == self.top_day && matches!(self.items.first(), Some(Item::DateDivider(_))) {
            self.items.remove(0);
            removed = 1;
        }

        // Dựng theo thứ tự CŨ→MỚI.
        let mut block: Vec<Item> = Vec::new();
        let mut local_day = String::new(); // rỗng → tin cũ nhất của khối luôn có divider mở đầu
        let mut local_from = String::new(); // người gửi tin liền trước trong khối (để gộp)
        let mut local_ts = 0i64;
        for m in older.iter().rev() {
            let day = day_key(m.ts);
            let new_day = !day.is_empty() && day != local_day;
            let grouped = !new_day
                && !m.from_id.is_empty()
                && m.from_id == local_from
                && (m.ts - local_ts) >= 0
                && (m.ts - local_ts) < GROUP_GAP_MS;
            let Some(mut row) = self.build_row(m, grouped, cx) else { continue };
            if new_day {
                local_day = day.clone();
                block.push(Item::DateDivider(day));
            }
            let system = Self::is_system(&row);
            if system {
                row.grouped = false;
            }
            block.push(Item::Message(Box::new(row)));
            local_from = if system { String::new() } else { m.from_id.clone() };
            local_ts = m.ts;
        }
        let added = block.len();
        self.items.splice(0..0, block);
        // Giữ nguyên khung nhìn: list tự bù phần vừa chèn phía trên.
        self.list_state.splice(0..removed, added);
        self.top_day = older.last().map(|m| day_key(m.ts)).unwrap_or_default(); // tin cũ nhất giờ ở đỉnh
        self.loaded.extend(older);
        cx.notify();
    }

    /// Trang trả về ít tin hơn yêu cầu = hết lịch sử. Lotus / Telegram bỏ bớt tin đã xoá khỏi trang nên trang thiếu
    /// vài tin chưa phải là hết — chỉ coi là hết khi hụt quá nửa.
    fn is_last_page(&self, got: usize, page: usize) -> bool {
        got < if self.client.is_mtproto() { page / 2 } else { page }
    }

    /// Cuộn lên gần đỉnh → kéo 50 tin cũ hơn `oldest_ts` rồi prepend.
    /// Đang xem các tin `first..last` → nạp trước trang tin kề nếu sắp chạm đầu / cuối đoạn đã có.
    pub(super) fn preload_near(&mut self, first: usize, last: usize, cx: &mut Context<Self>) {
        if first <= 12 {
            self.load_older(cx);
        }
        if last + 12 >= self.items.len() {
            self.load_newer(cx);
        }
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        if self.loading_older || self.no_more_older || self.thread_id.is_empty() || self.oldest_ts <= 0 {
            return;
        }
        self.loading_older = true;
        let (client, thread_id, before, generation) =
            (self.client.clone(), self.thread_id.clone(), self.oldest_ts, self.load_gen);
        ui::api(cx, move || client.messages(&thread_id, PAGE, before), move |this, result, cx| {
            if this.load_gen != generation {
                return;
            }
            this.loading_older = false;
            let Ok(older) = result else { return };
            if older.is_empty() {
                this.no_more_older = true;
                return;
            }
            this.oldest_ts = older.last().map(|m| m.ts).unwrap_or(0);
            if this.is_last_page(older.len(), PAGE) {
                this.no_more_older = true;
            }
            this.prepend_older(older, cx);
        });
    }

    /// Thêm một tin vào cuối (dùng cho realtime). Bỏ qua nếu không thuộc thread đang mở.
    pub fn append_if_current(&mut self, m: &Message, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() || m.conv_id != self.thread_id {
            return;
        }
        // Đang xem một đoạn cũ → nối tin mới vào sẽ hụt khúc giữa: chờ cuộn xuống mới nạp. Tin mình vừa gửi thì về
        // cuối hội thoại để thấy nó.
        if self.newer_gap {
            if self.is_mine(m) {
                self.jump_to_latest(cx);
            }
            return;
        }
        // Tin vừa được nạp theo trang, giờ mới tới qua realtime.
        if self.loaded.iter().take(PAGE).any(|l| is_msg(l, &m.msg_id, "")) {
            return;
        }
        // Ảnh thuộc một album đang hiển thị (gửi nhiều ảnh cùng lúc → Zalo đẩy về từng ảnh một) → gộp
        // vào dòng album sẵn có thay vì thêm dòng ảnh lẻ (giống lúc mở lại hội thoại).
        if self.merge_into_album(m, cx) {
            self.loaded.insert(0, m.clone());
            cx.notify();
            return;
        }
        let before = self.items.len();
        self.loaded.insert(0, m.clone()); // để trả lời/chuyển tiếp tra được nội dung gốc
        self.push_message(m, cx);
        let added = self.items.len() - before;
        if added > 0 {
            self.list_state.splice(before..before, added);
            self.scroll_to_bottom();
        }
        self.update_read_marks(false, cx);
        // Người kia vừa nhắn lại → rất có thể cũng vừa đọc tin của tôi.
        if !self.is_mine(m) {
            let conv = self.thread_id.clone();
            self.seen_changed(&conv, cx);
        }
    }

    /// Gộp ảnh realtime `m` vào dòng album cùng `group_layout_id` đang hiển thị. true = đã gộp.
    fn merge_into_album(&mut self, m: &Message, _cx: &mut Context<Self>) -> bool {
        let pc = parse_content(m);
        if pc.kind != Kind::Photo || pc.album_id.is_empty() {
            return false;
        }
        let Some(ix) = self.items.iter().position(|item| {
            matches!(item, Item::Message(row) if row.pc.album_id == pc.album_id && !row.recalled)
        }) else {
            // Ảnh đầu tiên của album → ghi nhận để các ảnh sau gộp vào; vẫn hiện như ảnh lẻ lúc này.
            self.collect_albums(std::slice::from_ref(m));
            return false;
        };
        // Cùng một tin (vd SSE gửi lại) → bỏ qua, không gộp trùng.
        if let Item::Message(row) = &self.items[ix] {
            if (!m.msg_id.is_empty() && m.msg_id != "0" && row.msg.msg_id == m.msg_id)
                || (!m.cli_msg_id.is_empty() && row.msg.cli_msg_id == m.cli_msg_id)
            {
                return true;
            }
        }
        self.collect_albums(std::slice::from_ref(m));
        let Some(map) = self.albums.get(&pc.album_id).filter(|map| map.len() > 1) else { return false };
        let full: Vec<String> = map.values().map(|(f, _)| jxl_to_jpg(f)).collect();
        let thumb: Vec<String> = map.values().map(|(_, t)| jxl_to_jpg(t)).collect();
        self.rendered_albums.insert(pc.album_id.clone());
        if let Item::Message(row) = &mut self.items[ix] {
            row.album = Some((full, thumb));
        }
        // Chiều cao dòng đổi (ảnh lẻ → lưới) → đo lại đúng mục đó.
        self.list_state.splice(ix..ix + 1, 1);
        if !self.is_scrolled_up() {
            self.scroll_to_bottom();
        }
        true
    }

    /// Danh sách có đang bị cuộn lên khỏi đáy không (đáy = `item_ix == số item`).
    pub(super) fn is_scrolled_up(&self) -> bool {
        self.newer_gap || self.list_scrolled_up()
    }

    fn list_scrolled_up(&self) -> bool {
        !self.items.is_empty() && self.list_state.logical_scroll_top().item_ix < self.items.len()
    }

    /// Nút mũi tên: nhảy về tin mới nhất và bỏ mọi lệnh nhảy/nhấn nền đang chờ.
    pub(super) fn jump_to_latest(&mut self, cx: &mut Context<Self>) {
        self.pending_jump = None;
        if self.newer_gap {
            // Tin mới nhất chưa nằm trong danh sách → nạp lại trang cuối.
            self.load_thread(self.thread_id.clone(), self.ty, self.title.clone(), cx);
            return;
        }
        self.scroll_to_bottom();
        cx.notify();
    }

    fn scroll_to_bottom(&self) {
        self.list_state.scroll_to(ListOffset { item_ix: self.items.len(), offset_in_item: px(0.) });
    }

    /// Cập nhật TẠI CHỖ tên+avatar người gửi trong các tin đang hiển thị (không reload).
    pub fn apply_profiles(&mut self, resolved: &HashMap<String, (String, String)>, cx: &mut Context<Self>) {
        let mut changed = false;
        for item in &mut self.items {
            let Item::Message(row) = item else { continue };
            // Tin chưa có tên lúc nạp, hoặc người gửi vừa đổi ảnh đại diện / tên.
            let Some((name, avatar)) = resolved.get(&row.msg.from_id) else { continue };
            if !name.is_empty() && row.who != *name {
                row.who = name.clone();
                row.msg.sender_name = name.clone();
                changed = true;
            }
            if !avatar.is_empty() && row.avatar != *avatar {
                row.msg.sender_avatar = avatar.clone();
                row.avatar = avatar.clone();
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// Đánh dấu một tin đã thu hồi: làm mờ nội dung gốc (vẫn đọc được) + gắn nhãn "🚫 Đã thu hồi".
    pub fn mark_undone(&mut self, conv_id: &str, cli_msg_id: &str, msg_id: &str, cx: &mut Context<Self>) {
        if conv_id != self.thread_id {
            return;
        }
        if let Some(selected) = &mut self.selected {
            selected.retain(|_, item| !item.ids.iter().any(|id| id == msg_id || id == cli_msg_id));
        }
        // Tin ghim bị xoá → danh sách ghim đổi theo.
        if self.pins.iter().any(|m| is_msg(m, msg_id, cli_msg_id)) {
            self.load_pins(cx);
        }
        for item in &mut self.items {
            let Item::Message(row) = item else { continue };
            let hit = (!cli_msg_id.is_empty() && row.msg.cli_msg_id == cli_msg_id)
                || (!msg_id.is_empty() && row.msg.msg_id == msg_id);
            if hit && !row.recalled {
                row.undone = true;
                cx.notify();
                return;
            }
        }
    }

    pub(super) fn row(&self, uid: u64) -> Option<&MsgRow> {
        self.items.iter().find_map(|item| match item {
            Item::Message(row) if row.uid == uid => Some(row.as_ref()),
            _ => None,
        })
    }

    fn row_mut(&mut self, uid: u64) -> Option<&mut MsgRow> {
        self.items.iter_mut().find_map(|item| match item {
            Item::Message(row) if row.uid == uid => Some(row.as_mut()),
            _ => None,
        })
    }

    // ---- sticker / nhắc hẹn: dữ liệu phụ ---------------------------------------------------

    fn resolve_sticker(&mut self, sticker_id: &str, cx: &mut Context<Self>) {
        if self.sticker_urls.contains_key(sticker_id) || !self.sticker_pending.insert(sticker_id.to_string()) {
            return;
        }
        let (client, sid) = (self.client.clone(), sticker_id.to_string());
        let ids = vec![sid.clone()];
        ui::api(cx, move || client.sticker_details(&ids), move |this, result, cx| {
            this.sticker_pending.remove(&sid);
            let Ok(data) = result else { return };
            if let Some(info) = ZcaClient::parse_sticker_details(&data).into_iter().find(|s| !s.url.is_empty()) {
                this.sticker_urls.insert(sid, info);
                cx.notify();
            }
        });
    }

    /// Lấy tiêu đề ĐẦY ĐỦ của mọi nhắc hẹn trong thread (board/oneone/list). Gộp (debounce 250ms)
    /// nhiều yêu cầu trong một đợt render thành 1 call; GỌI LẠI được khi có nhắc hẹn mới (realtime).
    fn fetch_reminder_titles(&mut self, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() || self.reminder_fetch_scheduled {
            return;
        }
        self.reminder_fetch_scheduled = true;
        ui::after(cx, Duration::from_millis(250), |this, cx| {
            this.reminder_fetch_scheduled = false;
            this.perform_reminder_fetch(cx);
        });
    }

    fn perform_reminder_fetch(&mut self, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() {
            return;
        }
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        let requested = thread_id.clone();
        ui::api(cx, move || client.list_reminders(&thread_id, ty), move |this, result, cx| {
            if this.thread_id != requested {
                return; // đã chuyển thread → bỏ
            }
            let Ok(res) = result else { return };
            for o in jarr(&res, "reminders") {
                let (rid, full) = (jstr(o, "reminderId"), jstr(o, "title"));
                if !rid.is_empty() && !full.is_empty() {
                    this.reminder_titles.insert(rid, full);
                }
            }
            cx.notify();
        });
    }

    // ---- tin ghim --------------------------------------------------------------------------

    /// Đổi hội thoại → bỏ mọi dấu "đã đọc" của hội thoại cũ.
    fn clear_read_state(&mut self) {
        self.read_gen += 1;
        self.read_state = ReadState::default();
        self.read_mark = None;
        self.sent_mark = None;
        self.mark_readers = Default::default();
    }

    /// Hỏi máy chủ tin của tôi đã được đọc tới đâu.
    fn load_read_state(&mut self, cx: &mut Context<Self>) {
        self.read_gen += 1;
        let generation = self.read_gen;
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        ui::api(cx, move || client.read_state(&thread_id, ty), move |this, result, cx| {
            if this.read_gen != generation {
                return;
            }
            match result {
                Ok(state) => {
                    this.read_state = state;
                    this.update_read_marks(true, cx);
                }
                Err(e) => log::warn!("đã đọc: {}", e.message),
            }
        });
    }

    /// Máy chủ báo có người vừa đọc tin của tôi trong `conv_id` (nhóm đông: dồn dập → gom lại rồi mới hỏi).
    pub fn seen_changed(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        if conv_id.is_empty() || conv_id != self.thread_id {
            return;
        }
        self.read_gen += 1;
        let generation = self.read_gen;
        ui::after(cx, Duration::from_millis(500), move |this, cx| {
            if this.read_gen == generation {
                this.load_read_state(cx);
            }
        });
    }

    /// Tính lại dòng nào mang dấu "Đã đọc" / "Đã gửi". `refresh` = hỏi lại danh sách người đọc dù tin không đổi.
    fn update_read_marks(&mut self, refresh: bool, cx: &mut Context<Self>) {
        self.read_mark = None;
        self.sent_mark = None;
        let state = self.read_state;
        // Đang xem đoạn cũ: tin cuối danh sách không phải tin mới nhất → không đánh dấu.
        if state.supported && !self.newer_gap && !self.my_ids.contains(&self.thread_id) {
            for item in self.items.iter().rev() {
                let Item::Message(row) = item else { continue };
                if row.recalled || row.undone || Self::is_system(row) || !self.is_mine(&row.msg) {
                    continue;
                }
                if state.covers(&row.msg) {
                    self.read_mark = Some(row.uid);
                    break;
                }
                if self.sent_mark.is_none() {
                    self.sent_mark = Some(row.uid);
                }
            }
        }
        cx.notify();
        let marked = self.read_mark.and_then(|uid| self.row(uid)).map(|row| row.msg.clone());
        let Some(msg) = marked.filter(|_| self.ty == ThreadType::Group) else { return };
        if msg.msg_id == self.mark_readers.0 && !refresh {
            return;
        }
        if msg.msg_id != self.mark_readers.0 {
            self.mark_readers = (msg.msg_id.clone(), Vec::new());
        }
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        let id = msg.msg_id.clone();
        ui::api(cx, move || client.readers(&thread_id, ty, &msg), move |this, result, cx| {
            if let Ok((readers, _)) = result {
                if this.mark_readers.0 == id {
                    this.mark_readers.1 = readers;
                    cx.notify();
                }
            }
        });
    }

    /// Mở danh sách người đã đọc tin này.
    pub(super) fn show_readers(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(msg) = self.row(uid).map(|row| row.msg.clone()) else { return };
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        let dialog = cx.new(|cx| super::readers::ReadersDialog::new(client, thread_id, ty, msg, cx));
        ui::open_modal(dialog, cx);
    }

    fn clear_pins(&mut self) {
        self.pins_gen += 1; // bỏ kết quả đang chờ của hội thoại cũ
        self.pins.clear();
        self.pin_ix = 0;
        self.pins_open = false;
    }

    /// Hỏi lại danh sách tin ghim của hội thoại đang mở (giữ tin đang hiện trên thanh nếu còn ghim).
    fn load_pins(&mut self, cx: &mut Context<Self>) {
        self.pins_gen += 1;
        let generation = self.pins_gen;
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        ui::api(cx, move || client.pinned_messages(&thread_id, ty), move |this, result, cx| {
            if this.pins_gen != generation {
                return;
            }
            match result {
                Ok(mut pins) => {
                    // Thêm các tin tôi ghim riêng trên máy này (chưa có trong danh sách của máy chủ).
                    for local in super::local_pins::list(this.client.kind(), &this.thread_id) {
                        if !pins.iter().any(|p| Self::same_message(p, &local)) {
                            pins.push(local);
                        }
                    }
                    let shown = this.pins.get(this.pin_ix).map(|m| (m.msg_id.clone(), m.cli_msg_id.clone()));
                    this.pin_ix = pins.iter().position(|m| Some((m.msg_id.clone(), m.cli_msg_id.clone())) == shown).unwrap_or(0);
                    this.pins = pins;
                    this.pins_open &= this.pins.len() > 1;
                    cx.notify();
                }
                Err(e) => {
                    log::warn!("tin ghim: {}", e.message);
                    // Không hỏi được máy chủ → vẫn hiện các tin ghim riêng trên máy.
                    this.pins = super::local_pins::list(this.client.kind(), &this.thread_id);
                    this.pin_ix = 0;
                    this.pins_open = false;
                    cx.notify();
                }
            }
        });
    }

    fn same_message(a: &Message, b: &Message) -> bool {
        let same = |a: &str, b: &str| !a.is_empty() && a != "0" && a == b;
        same(&a.msg_id, &b.msg_id) || same(&a.cli_msg_id, &b.cli_msg_id)
    }

    /// Máy chủ báo danh sách tin ghim của `conv_id` vừa đổi.
    pub fn pinned_changed(&mut self, conv_id: &str, cx: &mut Context<Self>) {
        if !conv_id.is_empty() && conv_id == self.thread_id {
            self.load_pins(cx);
        }
    }

    /// Tin này có đang nằm trong danh sách ghim của hội thoại không.
    pub(super) fn is_pinned(&self, m: &Message) -> bool {
        self.pins.iter().any(|p| Self::same_message(p, m))
    }

    /// Ghim tin `uid` cho mọi người hoặc cho riêng tôi (menu chuột phải).
    pub(super) fn pin_message(&mut self, uid: u64, only_me: bool, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid) else { return };
        let msg = row.msg.clone();
        self.set_message_pinned(&msg, true, only_me, cx);
    }

    /// Bỏ ghim tin `uid` (menu chuột phải).
    pub(super) fn unpin_message(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid) else { return };
        let msg = row.msg.clone();
        self.set_message_pinned(&msg, false, false, cx);
    }

    /// Bỏ ghim tin ghim thứ `ix` (nút trên thanh / danh sách ghim).
    pub(super) fn unpin_at(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(msg) = self.pins.get(ix).cloned() {
            self.set_message_pinned(&msg, false, false, cx);
        }
    }

    /// `only_me` (chỉ khi ghim): ghim riêng cho tôi — nơi máy chủ không có ghim riêng thì lưu trên máy này.
    fn set_message_pinned(&mut self, msg: &Message, pin: bool, only_me: bool, cx: &mut Context<Self>) {
        let (msg_id, cli_msg_id) = (msg.msg_id.clone(), msg.cli_msg_id.clone());
        if msg_id.is_empty() && cli_msg_id.is_empty() {
            return;
        }
        if pin && only_me && !self.client.has_private_pins(self.ty) {
            let mut msg = msg.clone();
            (msg.conv_id, msg.account) = (self.thread_id.clone(), self.client.kind());
            super::local_pins::add(&msg, self.ty);
            self.flash_notice("Đã ghim tin nhắn cho riêng bạn (chỉ lưu trên máy này)", cx);
            self.load_pins(cx);
            return;
        }
        if !pin {
            let mut local = msg.clone();
            (local.conv_id, local.account) = (self.thread_id.clone(), self.client.kind());
            if super::local_pins::remove(&local) {
                self.flash_notice("Đã bỏ ghim tin nhắn", cx);
                self.load_pins(cx);
                return;
            }
        }
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        let requested = thread_id.clone();
        ui::api(cx, move || client.pin_message(&thread_id, ty, &msg_id, &cli_msg_id, pin, only_me), move |this, result, cx| {
            if this.thread_id != requested {
                return;
            }
            match result {
                Ok(_) => {
                    this.flash_notice(
                        match (pin, only_me) {
                            (true, true) => "Đã ghim tin nhắn cho riêng bạn",
                            (true, false) => "Đã ghim tin nhắn cho mọi người",
                            _ => "Đã bỏ ghim tin nhắn",
                        },
                        cx,
                    );
                    this.load_pins(cx);
                }
                Err(e) => this.flash_notice(format!("{}: {}", if pin { "Không ghim được tin" } else { "Không bỏ ghim được tin" }, e.message), cx),
            }
        });
    }

    /// Bấm một tin ghim → cuộn tới tin đó.
    pub(super) fn jump_to_pin(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(m) = self.pins.get(ix) else { return };
        let (msg_id, cli_msg_id) = (m.msg_id.clone(), m.cli_msg_id.clone());
        self.pin_ix = ix;
        self.pins_open = false;
        self.scroll_to_message(msg_id, cli_msg_id, cx);
        cx.notify();
    }

    /// Bấm thanh ghim: tới tin đang hiện, rồi thanh chuyển sang tin ghim kế (như Telegram).
    pub(super) fn jump_to_shown_pin(&mut self, cx: &mut Context<Self>) {
        let ix = self.pin_ix;
        self.jump_to_pin(ix, cx);
        if self.pins.len() > 1 {
            self.pin_ix = (ix + 1) % self.pins.len();
        }
    }

    // ---- nhảy tới một tin (từ nhắc hẹn) ----------------------------------------------------

    /// Cuộn tới + nháy sáng một tin trong thread ĐANG MỞ (chưa nạp thì xin đoạn lịch sử quanh nó).
    pub fn scroll_to_message(&mut self, msg_id: String, cli_msg_id: String, cx: &mut Context<Self>) {
        self.pending_jump = Some((msg_id, cli_msg_id));
        self.try_jump_to_pending(cx);
    }

    /// Bấm vào khối trích dẫn (reply) → cuộn về TIN GỐC rồi nhấn nền nhẹ cho dễ thấy.
    pub(super) fn jump_to_quoted(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid) else { return };
        let quote = &row.msg.quote;
        let msg_id = crate::bridge::jnum_str(quote, "globalMsgId");
        let cli_msg_id = crate::bridge::jnum_str(quote, "cliMsgId");
        if msg_id.is_empty() && cli_msg_id.is_empty() {
            return;
        }
        self.scroll_to_message(msg_id, cli_msg_id, cx);
    }

    fn find_message_index(&self, msg_id: &str, cli_msg_id: &str) -> Option<(usize, u64)> {
        self.items.iter().enumerate().find_map(|(ix, item)| match item {
            // msgId "0" = tin cũ đồng bộ từ điện thoại thiếu id máy chủ (rất nhiều tin cùng "0") → chỉ
            // tin theo cliMsgId, không thì nhảy nhầm sang tin "0" đầu tiên.
            Item::Message(row)
                if (!msg_id.is_empty() && msg_id != "0" && row.msg.msg_id == msg_id)
                    || (!cli_msg_id.is_empty() && cli_msg_id != "0" && row.msg.cli_msg_id == cli_msg_id) =>
            {
                Some((ix, row.uid))
            }
            _ => None,
        })
    }

    fn try_jump_to_pending(&mut self, cx: &mut Context<Self>) {
        let Some((msg_id, cli_msg_id)) = self.pending_jump.clone() else { return };
        if msg_id.is_empty() && cli_msg_id.is_empty() {
            self.pending_jump = None;
            return;
        }
        if self.loaded.is_empty() {
            return; // thread đang nạp lần đầu → đợi render_messages gọi lại
        }
        if let Some((ix, uid)) =
            self.find_message_index(&msg_id, &cli_msg_id).or_else(|| self.find_hidden_message(&msg_id, &cli_msg_id))
        {
            self.pending_jump = None;
            // Cuộn tới (tin nằm gần đỉnh khung, chừa 1 mục phía trên làm ngữ cảnh) rồi nháy sáng. Không
            // dùng scroll_to_reveal_item: với các tin chưa đo chiều cao nó ước lượng sai → lệch vị trí.
            self.list_state.scroll_to(ListOffset { item_ix: ix.saturating_sub(1), offset_in_item: px(0.) });
            self.flash_uid = Some(uid);
            self.flash_gen += 1;
            let generation = self.flash_gen;
            // Nền nhấn tự mờ dần (xem FLASH_MS ở message_render) rồi mới gỡ trạng thái.
            ui::after(cx, Duration::from_millis(super::message_render::FLASH_MS + 100), move |this, cx| {
                if this.flash_gen == generation {
                    this.flash_uid = None;
                    cx.notify();
                }
            });
            cx.notify();
            return;
        }
        self.load_around(msg_id, cli_msg_id, cx);
    }

    /// Tin cần tới chưa nạp → xin thẳng đoạn lịch sử quanh nó (một lượt hỏi, dù tin cũ cỡ nào) và thay danh sách đang
    /// hiện bằng đoạn đó. Phần tin mới hơn đoạn này được nạp dần khi cuộn xuống (`load_newer`).
    fn load_around(&mut self, msg_id: String, cli_msg_id: String, cx: &mut Context<Self>) {
        self.load_gen += 1; // bỏ mọi trang đang nạp dở của danh sách cũ
        let generation = self.load_gen;
        self.loading_older = true; // chưa nạp trang khác trong lúc chờ
        self.loading_newer = false;
        ui::after(cx, Duration::from_millis(700), move |this, cx| {
            if this.load_gen == generation && this.pending_jump.is_some() {
                this.flash_notice("Đang mở tin nhắn…", cx);
            }
        });
        let (client, thread_id) = (self.client.clone(), self.thread_id.clone());
        let (id, cli) = (msg_id.clone(), cli_msg_id.clone());
        ui::api(cx, move || client.messages_around(&thread_id, JUMP_PAGE, &id, &cli), move |this, result, cx| {
            if this.load_gen != generation {
                return;
            }
            this.loading_older = false;
            // Trong lúc chờ người dùng đã nhảy tới tin khác / về cuối → bỏ kết quả này.
            if this.pending_jump.as_ref() != Some(&(msg_id.clone(), cli_msg_id.clone())) {
                return;
            }
            let found = result.map(|(msgs, more)| (msgs.iter().any(|m| is_msg(m, &msg_id, &cli_msg_id)), msgs, more));
            match found {
                Ok((true, msgs, has_newer)) => {
                    this.oldest_ts = msgs.last().map(|m| m.ts).unwrap_or(0);
                    this.no_more_older = false;
                    this.newer_gap = has_newer;
                    this.loaded = msgs;
                    this.render_messages(0, cx); // gọi lại try_jump_to_pending → cuộn tới tin
                }
                Ok(_) => {
                    this.pending_jump = None;
                    this.flash_notice("Không tìm thấy tin nhắn này (đã bị xoá hoặc chưa đồng bộ về máy).", cx);
                }
                Err(e) => {
                    this.pending_jump = None;
                    this.flash_notice(format!("Chưa mở được tin nhắn: {}", e.message), cx);
                }
            }
        });
    }

    /// Đang xem một đoạn cũ và cuộn xuống gần cuối đoạn → nạp tiếp tin mới hơn, nối vào đáy.
    fn load_newer(&mut self, cx: &mut Context<Self>) {
        if !self.newer_gap || self.loading_newer || self.loading_older || self.thread_id.is_empty() {
            return;
        }
        let Some(last) = self.loaded.first().cloned() else { return };
        self.loading_newer = true;
        let (client, thread_id, generation) = (self.client.clone(), self.thread_id.clone(), self.load_gen);
        ui::api(cx, move || client.messages_after(&thread_id, PAGE, &last), move |this, result, cx| {
            if this.load_gen != generation {
                return;
            }
            this.loading_newer = false;
            let Ok((mut newer, has_newer)) = result else { return };
            this.newer_gap = has_newer;
            newer.retain(|m| !this.loaded.iter().take(PAGE).any(|l| is_msg(l, &m.msg_id, &m.cli_msg_id)));
            this.collect_albums(&newer);
            let at_bottom = !this.list_scrolled_up();
            let before = this.items.len();
            for m in newer.iter().rev() {
                this.push_message(m, cx);
            }
            let added = this.items.len() - before;
            this.list_state.splice(before..before, added);
            // Đang ở sát đáy: danh sách bám đáy nên sẽ nhảy qua khối vừa nối → giữ ở tin đầu của khối.
            if at_bottom && added > 0 {
                this.list_state.scroll_to(ListOffset { item_ix: before.saturating_sub(1), offset_in_item: px(0.) });
            }
            newer.append(&mut this.loaded);
            this.loaded = newer;
            this.update_read_marks(false, cx);
        });
    }

    /// Tin đã nạp nhưng không có dòng riêng (ảnh thứ 2, 3… của album gộp chung một dòng) → dòng gần nó nhất.
    fn find_hidden_message(&self, msg_id: &str, cli_msg_id: &str) -> Option<(usize, u64)> {
        let ts = self.loaded.iter().find(|m| is_msg(m, msg_id, cli_msg_id))?.ts;
        self.items
            .iter()
            .enumerate()
            .filter_map(|(ix, item)| match item {
                Item::Message(row) => Some(((row.msg.ts - ts).abs(), ix, row.uid)),
                _ => None,
            })
            .min()
            .map(|(_, ix, uid)| (ix, uid))
    }

    // ---- menu / cảm xúc --------------------------------------------------------------------

    pub(super) fn open_menu(&mut self, uid: u64, kind: MenuKind, pos: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some(MenuState { uid, kind, pos, sub: Submenu::None });
        if self.my_ids.is_empty() {
            self.load_my_ids(cx);
        }
        cx.notify();
    }

    /// Dev: mở menu ngữ cảnh cho tin mới nhất (xem `ZACORD_OPEN_DIALOG=menu`).
    pub fn open_menu_for_last(&mut self, cx: &mut Context<Self>) {
        let last = self.items.iter().rev().find_map(|item| match item {
            Item::Message(row) => Some(row.uid),
            _ => None,
        });
        if let Some(uid) = last {
            self.open_menu(uid, MenuKind::Context, gpui::point(px(520.), px(180.)), cx);
        }
    }

    pub(super) fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn toggle_submenu(&mut self, sub: Submenu, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.menu {
            menu.sub = if menu.sub == sub { Submenu::None } else { sub };
            cx.notify();
        }
    }

    /// Thêm/bớt một chip cảm xúc dưới nội dung tin. Thêm → gửi cảm xúc lên server (nếu emoji có mã
    /// Zalo tương ứng). Bỏ chọn = chỉ xoá chip local (Zalo API này không hỗ trợ gỡ cảm xúc).
    ///
    /// Zalo giữ MỘT cảm xúc / người / tin: bấm cảm xúc khác → thay cảm xúc cũ của mình; bấm lại đúng
    /// cảm xúc đang chọn → gỡ. Cập nhật lạc quan tại chỗ; server đẩy SSE `reaction` để chốt lại.
    /// `emoji` là emoji hiển thị HOẶC mã Zalo (chip của mã lạ).
    pub(super) fn toggle_reaction(&mut self, uid: u64, emoji: &str, cx: &mut Context<Self>) {
        let (thread_id, ty) = (self.thread_id.clone(), self.ty);
        let code = match zalo_reaction_code(emoji) {
            "" => emoji.to_string(), // đã là mã (chip nhận về) hoặc emoji không có mã Zalo
            c => c.to_string(),
        };
        let sendable = !zalo_reaction_code(emoji).is_empty() || reaction_emoji(emoji).is_some();
        let Some(row) = self.row_mut(uid) else { return };
        let removing = row.reactions.iter().any(|r| r.mine && r.icon == code);
        // Bỏ cảm xúc cũ của mình (nếu có).
        for r in row.reactions.iter_mut().filter(|r| r.mine) {
            r.mine = false;
            r.count -= 1;
            if let Some(pos) = r.names.iter().position(|n| n == "Bạn") {
                r.names.remove(pos);
                if pos < r.users.len() {
                    r.users.remove(pos);
                }
            }
        }
        row.reactions.retain(|r| r.count > 0);
        if !removing {
            match row.reactions.iter_mut().find(|r| r.icon == code) {
                Some(r) => {
                    r.count += 1;
                    r.mine = true;
                    r.names.insert(0, "Bạn".into());
                    r.users.insert(0, String::new());
                }
                None => row.reactions.push(Reaction {
                    icon: code.clone(),
                    count: 1,
                    mine: true,
                    users: vec![String::new()],
                    names: vec!["Bạn".into()],
                }),
            }
        }
        let (msg_id, cli_msg_id) = (row.msg.msg_id.clone(), row.msg.cli_msg_id.clone());
        let reactions = row.reactions.clone();
        self.sync_loaded_reactions(&msg_id, &reactions);
        if !removing {
            self.trigger_reaction_fx(uid, vec![code.clone()], cx);
        }
        if sendable && !msg_id.is_empty() && !cli_msg_id.is_empty() {
            let client = self.client.clone();
            ui::api_detached(cx, move || {
                if removing {
                    client.remove_reaction(&thread_id, ty, &msg_id, &cli_msg_id)
                } else {
                    client.send_reaction(&thread_id, ty, &msg_id, &cli_msg_id, &code)
                }
            });
        }
        cx.notify();
    }

    /// Chạy hiệu ứng "vừa nhận cảm xúc" cho các chip `icons` của tin `uid`.
    fn trigger_reaction_fx(&mut self, uid: u64, icons: Vec<String>, cx: &mut Context<Self>) {
        if icons.is_empty() {
            return;
        }
        self.reaction_fx_gen += 1;
        let generation = self.reaction_fx_gen;
        self.reaction_fx.insert(uid, (generation, icons));
        ui::after(cx, Duration::from_millis(super::message_render::REACTION_FX_MS + 50), move |this, cx| {
            if this.reaction_fx.get(&uid).is_some_and(|(g, _)| *g == generation) {
                this.reaction_fx.remove(&uid);
                cx.notify();
            }
        });
    }

    /// Tên những người đã bày tỏ cảm xúc `r` (cho tooltip chip). Server chưa biết tên → thử lấy tên
    /// người gửi của một tin đang hiển thị cùng uid; vẫn không có → "Người dùng Zalo".
    pub(super) fn reaction_names(&self, r: &Reaction) -> Vec<String> {
        r.names
            .iter()
            .enumerate()
            .map(|(ix, name)| {
                if !name.is_empty() {
                    return name.clone();
                }
                let uid = r.users.get(ix).map(String::as_str).unwrap_or("");
                self.items
                    .iter()
                    .find_map(|item| match item {
                        Item::Message(row) if !uid.is_empty() && row.msg.from_id == uid && !row.who.is_empty() => {
                            Some(row.who.clone())
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| "Người dùng Zalo".to_string())
            })
            .collect()
    }

    /// Ghi bộ cảm xúc mới vào buffer `loaded` để lần dựng lại danh sách (nạp tin cũ…) không mất chip.
    fn sync_loaded_reactions(&mut self, msg_id: &str, reactions: &[Reaction]) {
        if msg_id.is_empty() {
            return;
        }
        for m in self.loaded.iter_mut().filter(|m| m.msg_id == msg_id) {
            m.reactions = reactions.to_vec();
        }
    }

    /// SSE `reaction`: thay bộ cảm xúc của tin `msg_id` (nếu đang hiển thị). Không lọc theo convId vì
    /// chat 1-1 có thể mang id dạng khác (đã hợp nhất dual-id) — msgId là duy nhất.
    pub fn apply_reactions(&mut self, msg_id: &str, cli_msg_id: &str, reactions: Vec<Reaction>, cx: &mut Context<Self>) {
        let mut hit = false;
        let mut fx = Vec::new();
        for item in &mut self.items {
            let Item::Message(row) = item else { continue };
            // msgId "0"/rỗng = tin cũ đồng bộ từ điện thoại thiếu id máy chủ (hàng loạt tin cùng "0")
            // → chỉ khớp theo cliMsgId, không thì một cảm xúc dính vào mọi tin đó.
            let real_id = !msg_id.is_empty() && msg_id != "0";
            if (real_id && row.msg.msg_id == msg_id) || (!cli_msg_id.is_empty() && row.msg.cli_msg_id == cli_msg_id)
            {
                // Cảm xúc nào vừa TĂNG số người → hiệu ứng (SSE xác nhận cảm xúc của chính mình vừa bấm
                // không tăng thêm so với bản lạc quan → không nảy lần hai).
                let grown: Vec<String> = reactions
                    .iter()
                    .filter(|r| {
                        let old = row.reactions.iter().find(|o| o.icon == r.icon).map_or(0, |o| o.count);
                        r.count > old
                    })
                    .map(|r| r.icon.clone())
                    .collect();
                if !grown.is_empty() {
                    fx.push((row.uid, grown));
                }
                row.reactions = reactions.clone();
                hit = true;
            }
        }
        self.sync_loaded_reactions(msg_id, &reactions);
        for (uid, icons) in fx {
            self.trigger_reaction_fx(uid, icons, cx);
        }
        if hit {
            cx.notify();
        }
    }

    // ---- trả lời ---------------------------------------------------------------------------

    pub(super) fn start_reply(&mut self, uid: u64, cx: &mut Context<Self>) {
        self.cancel_edit(cx);
        let Some(row) = self.row(uid) else { return };
        let quote = Self::quote_of(&row.msg, &row.text);
        let who = if row.who.is_empty() { "tin nhắn" } else { row.who.as_str() };
        let label = format!("Đang trả lời {}: {}", who, ui::ellipsize(&row.text, 60));
        self.reply = Some((label, quote));
        cx.notify();
    }

    /// Thông tin tin GỐC để đính kèm trích dẫn (qmsg*) khi gửi. `content` PHẢI là nội dung GỐC: tin text → chuỗi
    /// (→ qmsg = text); tin MEDIA → OBJECT (→ server tự đặt qmsg="" + qmsgAttach đúng). Gửi text summary cho tin
    /// ảnh khiến qmsgType=ảnh nhưng qmsg=text → Zalo TỪ CHỐI (không reply được).
    fn quote_of(msg: &Message, text: &str) -> Value {
        json!({
            "uidFrom": msg.from_id,
            "msgId": msg.msg_id,
            "cliMsgId": msg.cli_msg_id,
            "ts": msg.ts,
            "msgType": if msg.r#type.is_empty() { "webchat" } else { msg.r#type.as_str() },
            "content": if msg.content.is_object() { msg.content.clone() } else { json!(text) },
            "ttl": 0,
        })
    }

    // ---- sửa tin vừa gửi (phím ↑) ------------------------------------------------------------

    /// Chữ gốc của tin nếu sửa được: tin chữ của mình, chưa thu hồi, không phải tin chuyển tiếp hay tin có link gắn
    /// vào chữ (sửa sẽ mất link).
    fn editable_text(&self, row: &MsgRow) -> Option<String> {
        let ok = self.is_mine(&row.msg)
            && !row.recalled
            && !row.undone
            && !row.msg.msg_id.is_empty()
            && row.msg.forward_from.is_empty()
            && row.msg.links.is_empty();
        let text = match row.pc.kind {
            Kind::Text => &row.pc.text,
            Kind::Link if self.client.is_mtproto() => &row.pc.text,
            _ => return None,
        };
        (ok && !text.trim().is_empty()).then(|| text.trim().to_string())
    }

    /// Đưa tin chữ gần nhất của mình vào ô nhập để sửa.
    pub(super) fn edit_last(&mut self, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() || self.editing.is_some() || self.selected.is_some() || !self.attachments.is_empty() {
            return;
        }
        if self.newer_gap {
            return self.flash_notice("Về cuối hội thoại để sửa tin vừa gửi", cx);
        }
        if self.my_ids.is_empty() {
            self.load_my_ids(cx);
        }
        let found = self.items.iter().rev().find_map(|item| match item {
            Item::Message(row) => self.editable_text(row).map(|text| (row.msg.clone(), text)),
            _ => None,
        });
        let Some((msg, text)) = found else {
            return self.flash_notice("Không có tin nhắn nào của bạn để sửa", cx);
        };
        let mentions = self
            .mention_ranges(&msg, &text)
            .into_iter()
            .map(|(range, uid)| PendingMention { display: text[range].to_string(), uid })
            .collect();
        self.cancel_reply(cx);
        self.begin_edit(Editing { msg, original: text.clone() }, text, mentions, cx);
    }

    fn begin_edit(&mut self, editing: Editing, text: String, mentions: Vec<PendingMention>, cx: &mut Context<Self>) {
        self.editing = Some(editing);
        self.picker_open = false;
        self.plus_menu_open = false;
        self.pending_mentions = mentions;
        let chips = self.pending_mentions.iter().map(|m| m.display.clone()).collect();
        self.input.update(cx, |input, cx| {
            input.set_text(text, cx);
            input.set_chips(chips, cx);
        });
        cx.notify();
    }

    /// Thôi sửa: bỏ chữ đang sửa khỏi ô nhập.
    pub(super) fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            self.send_error = None;
            self.clear_draft(cx);
            cx.notify();
        }
    }

    fn clear_draft(&mut self, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            input.clear(cx);
            input.set_chips(Vec::new(), cx);
        });
        self.pending_mentions.clear();
        self.suggest.clear();
    }

    /// Dòng giải thích trên ô nhập khi đang sửa.
    pub(super) fn edit_hint(&self) -> Option<String> {
        self.editing.as_ref().map(|_| {
            if self.client.is_mtproto() {
                "Đang sửa tin nhắn — Enter để lưu, Esc để huỷ".to_string()
            } else {
                "Đang sửa — Enter: thu hồi tin cũ, gửi lại bản mới. Esc: huỷ".to_string()
            }
        })
    }

    /// Lưu bản sửa. Lotus / Telegram sửa tại chỗ; Zalo không có lệnh sửa → thu hồi tin cũ rồi gửi bản mới.
    fn save_edit(&mut self, text: String, cx: &mut Context<Self>) {
        if text.is_empty() {
            return self.flash_notice("Tin sửa không được để trống (Esc để huỷ)", cx);
        }
        let Some(editing) = self.editing.take() else { return };
        let mentions = self.build_mentions_json(&text);
        let kept = self.pending_mentions.clone();
        self.send_error = None;
        self.clear_draft(cx);
        cx.notify();
        if text == editing.original {
            return;
        }
        let quote = self.resend_quote(&editing.msg);
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        let (msg, requested, new_text) = (editing.msg.clone(), thread_id.clone(), text.clone());
        ui::api(
            cx,
            move || {
                if client.is_mtproto() {
                    return client.edit_message(&thread_id, ty, &msg.msg_id, &text, &mentions).map_err(|e| (true, e));
                }
                // Thu hồi TRƯỚC: không thu hồi được (quá hạn…) thì chưa gửi gì, khỏi thành hai tin.
                client.undo_message(&thread_id, ty, &msg.msg_id, &msg.cli_msg_id).map_err(|e| (true, e))?;
                client.send_text(&thread_id, ty, &text, &quote, &mentions).map_err(|e| (false, e))
            },
            move |this, result, cx| match result {
                Ok(_) if this.client.is_mtproto() => this.show_edited(&requested, &editing.msg, &new_text, cx),
                Ok(_) => {}
                Err((old_kept, e)) => {
                    this.send_error = Some(if old_kept {
                        format!("Không sửa được tin: {}", edit_reason(&e.message))
                    } else {
                        format!("Đã thu hồi tin cũ nhưng chưa gửi được bản sửa: {}", e.message)
                    });
                    // Trả lại chữ vừa gõ nếu ô nhập còn trống.
                    if this.thread_id == requested && this.editing.is_none() && this.input.read(cx).is_empty() {
                        if old_kept {
                            this.begin_edit(editing, new_text, kept, cx);
                        } else {
                            this.input.update(cx, |input, cx| input.set_text(new_text, cx));
                            this.pending_mentions = kept;
                        }
                    }
                    cx.notify();
                }
            },
        );
    }

    /// Zalo: tin cũ là tin trả lời → bản gửi lại giữ trích dẫn.
    fn resend_quote(&self, msg: &Message) -> Value {
        if !msg.has_quote() || self.client.is_mtproto() {
            return Value::Null;
        }
        let id = |k: &str| crate::bridge::jnum_str(&msg.quote, k);
        let (gid, cid) = (id("globalMsgId"), id("cliMsgId"));
        match self.loaded.iter().find(|m| is_msg(m, &gid, &cid)) {
            Some(m) => Self::quote_of(m, m.content.as_str().unwrap_or("")),
            None => json!({
                "uidFrom": id("ownerId"), "msgId": gid, "cliMsgId": cid, "ts": msg.quote["ts"],
                "msgType": "webchat", "content": jstr(&msg.quote, "msg"), "ttl": 0,
            }),
        }
    }

    /// Máy chủ đã nhận bản sửa: hiện ngay nếu sự kiện "tin đã sửa" chưa tới.
    fn show_edited(&mut self, conv: &str, msg: &Message, text: &str, cx: &mut Context<Self>) {
        let shown = self.items.iter().any(|i| matches!(i, Item::Message(row) if row.msg.msg_id == msg.msg_id && row.pc.text.trim() == text));
        if self.thread_id != conv || shown {
            return;
        }
        let mut m = msg.clone();
        m.r#type = "text".into();
        m.content = json!(text);
        m.edited = true;
        self.apply_edit(&m, cx);
    }

    /// Nội dung một tin vừa đổi → vẽ lại tại chỗ (giữ cảm xúc, vị trí cuộn).
    pub fn apply_edit(&mut self, m: &Message, cx: &mut Context<Self>) {
        if m.conv_id != self.thread_id {
            return;
        }
        for old in self.loaded.iter_mut().filter(|old| is_msg(old, &m.msg_id, "")) {
            let reactions = std::mem::take(&mut old.reactions);
            *old = Message { reactions, ..m.clone() };
        }
        if self.pins.iter().any(|p| is_msg(p, &m.msg_id, "")) {
            self.load_pins(cx);
        }
        let Some(ix) = self.items.iter().position(|i| matches!(i, Item::Message(row) if is_msg(&row.msg, &m.msg_id, ""))) else { return };
        let Item::Message(row) = &mut self.items[ix] else { return };
        let pc = parse_content(m);
        // Album: chỉ chú thích của một ảnh đổi, lưới ảnh giữ nguyên.
        row.text = if pc.kind == Kind::Text { pc.text.clone() } else { pc.summary() };
        row.pc = pc;
        let reactions = std::mem::take(&mut row.msg.reactions);
        row.msg = Message { reactions, ..m.clone() };
        if self.text_sel.as_ref().is_some_and(|s| s.uid == row.uid) {
            self.text_sel = None;
        }
        // Chiều cao dòng có thể đổi → đo lại đúng mục đó.
        let at_bottom = !self.is_scrolled_up();
        self.list_state.splice(ix..ix + 1, 1);
        if at_bottom {
            self.scroll_to_bottom();
        }
        cx.notify();
    }

    pub(super) fn cancel_reply(&mut self, cx: &mut Context<Self>) {
        if self.reply.take().is_some() {
            cx.notify();
        }
    }

    // ---- chuyển tiếp / thêm thành viên -----------------------------------------------------

    /// Tin này chuyển tiếp được không. Lotus / Telegram chép tin gốc theo id nên nhận cả tin không có chữ.
    pub(super) fn can_forward(&self, row: &MsgRow) -> bool {
        let pc = &row.pc;
        if row.recalled || row.undone || matches!(pc.kind, Kind::System | Kind::FriendCard | Kind::Call | Kind::Empty) {
            return false;
        }
        if self.client.is_mtproto() {
            return row.msg.msg_id.parse::<i64>().is_ok_and(|id| id > 0);
        }
        match pc.kind {
            Kind::Photo | Kind::Gif | Kind::Video | Kind::File | Kind::Audio => !pc.url.is_empty() || !pc.thumb_url.is_empty(),
            Kind::Sticker => !pc.sticker_id.is_empty(),
            _ => !row.text.is_empty(),
        }
    }

    /// Thứ cần gửi khi chuyển tiếp dòng này (album ảnh → mọi ảnh của album).
    fn forward_item(&self, row: &MsgRow) -> ForwardItem {
        let pc = &row.pc;
        let mut item = ForwardItem { ids: vec![row.msg.msg_id.clone()], ts: row.msg.ts, ..Default::default() };
        item.ids.retain(|id| !id.is_empty());
        if self.client.is_mtproto() {
            if row.album.is_some() {
                let mut ids: Vec<String> = self
                    .loaded
                    .iter()
                    .filter(|m| !m.msg_id.is_empty() && parse_content(m).album_id == pc.album_id)
                    .map(|m| m.msg_id.clone())
                    .collect();
                ids.sort_by_key(|id| id.parse::<i64>().unwrap_or(0));
                ids.dedup();
                if !ids.is_empty() {
                    item.ids = ids;
                }
            }
            if matches!(pc.kind, Kind::Text | Kind::Link) {
                item.text = pc.text.clone();
            }
            return item;
        }
        match pc.kind {
            // Gửi lại từ URL gốc (server tải về rồi tải lên lại) — ổn định hơn mforward.
            Kind::Photo | Kind::Gif | Kind::Video | Kind::File | Kind::Audio => {
                item.files = match &row.album {
                    Some((full, _)) => full.iter().map(|url| (url.clone(), String::new())).collect(),
                    None => vec![(jxl_to_jpg(if pc.url.is_empty() { &pc.thumb_url } else { &pc.url }), pc.file_name.clone())],
                };
                if pc.kind == Kind::Photo {
                    item.text = pc.title.trim().to_string(); // chú thích ảnh
                }
            }
            Kind::Sticker => item.sticker = Some((pc.sticker_id.clone(), pc.sticker_cat_id.clone(), pc.sticker_type.clone())),
            Kind::Link => {
                item.text = if pc.url.is_empty() || pc.title.contains(&pc.url) { pc.title.clone() } else { format!("{}\n{}", pc.title, pc.url) };
                item.text = item.text.trim().to_string();
            }
            _ => item.text = row.text.clone(),
        }
        item
    }

    fn select_key(row: &MsgRow) -> SelectKey {
        let id = if row.msg.msg_id.is_empty() { &row.msg.cli_msg_id } else { &row.msg.msg_id };
        (row.msg.ts, id.parse().unwrap_or(0), id.clone())
    }

    pub(super) fn is_selected(&self, row: &MsgRow) -> bool {
        self.selected.as_ref().is_some_and(|s| s.contains_key(&Self::select_key(row)))
    }

    /// Vào chế độ chọn nhiều tin, chọn sẵn tin `uid`.
    pub(super) fn start_select(&mut self, uid: u64, cx: &mut Context<Self>) {
        self.cancel_edit(cx);
        self.selected = Some(BTreeMap::new());
        self.picker_open = false;
        self.plus_menu_open = false;
        self.text_sel = None;
        self.hide_completer(cx);
        self.toggle_selected(uid, cx);
        cx.notify();
    }

    pub(super) fn toggle_selected(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid).filter(|row| self.can_forward(row)) else { return };
        let (key, item) = (Self::select_key(row), self.forward_item(row));
        let Some(selected) = &mut self.selected else { return };
        if selected.remove(&key).is_none() {
            if selected.len() >= MAX_FORWARD {
                return self.flash_notice(format!("Mỗi lượt chuyển tiếp tối đa {MAX_FORWARD} tin"), cx);
            }
            selected.insert(key, item);
        }
        cx.notify();
    }

    pub(super) fn cancel_select(&mut self, cx: &mut Context<Self>) {
        self.selected = None;
        cx.notify();
    }

    /// Chuyển tiếp một tin (menu của tin).
    pub(super) fn forward_message_flow(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid).filter(|row| self.can_forward(row)) else { return };
        let item = self.forward_item(row);
        self.forward_items(vec![item], cx);
    }

    /// Chuyển tiếp các tin đang chọn, theo thứ tự trong hội thoại.
    pub(super) fn forward_selected(&mut self, cx: &mut Context<Self>) {
        let items: Vec<ForwardItem> = self.selected.iter().flat_map(|s| s.values().cloned()).collect();
        if !items.is_empty() {
            self.forward_items(items, cx);
        }
    }

    /// Mở hộp chọn nơi nhận (đa chọn) → gửi. Gửi rồi thì thoát chế độ chọn tin.
    fn forward_items(&mut self, items: Vec<ForwardItem>, cx: &mut Context<Self>) {
        let from = self.thread_id.clone();
        let count = items.len();
        let title = if count > 1 { format!("Chuyển tiếp {count} tin nhắn") } else { "Chuyển tiếp tin nhắn".to_string() };

        // Nạp danh sách hội thoại từ server; mỗi mục checkable, lưu id + type.
        let loader_client = self.client.clone();
        let dialog = cx.new(|cx| {
            PickListDialog::new(
                title,
                "Chọn hội thoại để chuyển tiếp:",
                "Chuyển tiếp",
                "(Chưa có hội thoại nào)",
                move || {
                    let convs = loader_client.conversations().map_err(|e| format!("Lỗi tải hội thoại: {e}"))?;
                    Ok(convs
                        .into_iter()
                        .filter(|c| !c.latest.conv_id.is_empty())
                        .map(|c| PickItem {
                            label: match super::conversation_list::conv_alias(loader_client.kind(), &c.latest.conv_id) {
                                alias if !alias.is_empty() => alias,
                                _ if c.name.is_empty() => c.latest.conv_id.clone(),
                                _ => c.name,
                            },
                            avatar: c.avatar,
                            id: c.latest.conv_id,
                            ty: c.latest.thread_type,
                            checked: false,
                        })
                        .collect())
                },
                cx,
            )
        });
        cx.subscribe(&dialog, move |this, _, result: &PickResult, cx| {
            let (client, from, items, targets) = (this.client.clone(), from.clone(), items.clone(), result.0.clone());
            this.selected = None;
            this.forwarding += 1;
            cx.notify();
            ui::api(
                cx,
                move || forward::send_all(&client, &from, &items, &targets),
                move |this, (ok, failed), cx| {
                    this.forwarding -= 1;
                    let text = forward::result_text(count, &ok, &failed);
                    if failed.is_empty() {
                        this.flash_notice(text, cx);
                    } else {
                        this.send_error = Some(text); // ở lại tới khi bấm ✕
                        cx.notify();
                    }
                },
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Báo nhỏ dưới ô nhập (tự ẩn sau 3 giây).
    pub(super) fn flash_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.send_notice = Some(text.into());
        ui::after(cx, Duration::from_secs(3), |this, cx| {
            this.send_notice = None;
            cx.notify();
        });
        cx.notify();
    }

    /// Thẻ "đã tạo convo mới" → Sao chép link mời.
    /// Link rỗng (tin không kèm link) → hỏi server link mời của nhóm đang mở.
    pub(super) fn copy_invite_link(&mut self, link: String, cx: &mut Context<Self>) {
        if !link.is_empty() {
            let added = crate::clip_history::copy_text(link.clone(), cx);
            return self.copied_notice(&link, added, cx);
        }
        let (client, gid) = (self.client.clone(), self.thread_id.clone());
        ui::api(cx, move || client.group_invite_link(&gid), |this, result, cx| match result {
            Ok(link) if !link.is_empty() => {
                let added = crate::clip_history::copy_text(link.clone(), cx);
                this.copied_notice(&link, added, cx);
            }
            Ok(_) => this.flash_notice("Nhóm này chưa có link mời", cx),
            Err(e) => this.flash_notice(format!("Không lấy được link mời: {e}"), cx),
        });
    }

    /// Đặt tên nhóm / Convo: hỏi tên mới → POST /group/name.
    pub(super) fn rename_group_flow(&mut self, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() || self.ty != ThreadType::Group {
            return;
        }
        let current = self.title.clone();
        let dialog = cx.new(|cx| PromptDialog::new("Đặt tên Convo", "Tên mới hiển thị cho mọi thành viên.", "Tên Convo", current, "Lưu", cx));
        let (client, gid) = (self.client.clone(), self.thread_id.clone());
        cx.subscribe(&dialog, move |this, _, PromptResult(name), cx| {
            let name = name.trim().to_string();
            if name.is_empty() {
                return;
            }
            let (client, gid, new_name) = (client.clone(), gid.clone(), name.clone());
            ui::api(cx, move || client.change_group_name(&gid, &new_name), move |this, result, cx| match result {
                Ok(_) => {
                    this.title = name.clone();
                    this.flash_notice(format!("Đã đổi tên thành “{name}”"), cx);
                }
                Err(e) => this.flash_notice(format!("Không đổi được tên: {e}"), cx),
            });
            let _ = this;
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Thêm thành viên nhóm: dialog danh sách bạn bè (đa chọn, loại thành viên đã có) → addGroupMembers.
    pub(super) fn add_member_flow(&mut self, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() || self.ty != ThreadType::Group {
            return;
        }
        let group_id = self.thread_id.clone();
        let (loader_client, loader_group) = (self.client.clone(), group_id.clone());
        let dialog = cx.new(|cx| {
            PickListDialog::new(
                "Thêm thành viên nhóm",
                "Chọn bạn bè để thêm vào nhóm:",
                "Thêm",
                "(Không có bạn bè nào để thêm)",
                move || {
                    // Lấy thành viên hiện có trước để loại trừ; lỗi → vẫn liệt kê toàn bộ danh bạ.
                    let existing: HashSet<String> = loader_client
                        .group_member_list(&loader_group)
                        .map(|o| jarr(&o, "members").iter().map(|m| jstr(m, "userId")).collect())
                        .unwrap_or_default();
                    let contacts = loader_client.contacts().map_err(|e| format!("Lỗi tải danh bạ: {e}"))?;
                    Ok(contacts
                        .into_iter()
                        .filter(|c| !c.user_id.is_empty() && !existing.contains(&c.user_id))
                        .map(|c| PickItem {
                            label: if c.display_name.is_empty() { c.user_id.clone() } else { c.display_name },
                            avatar: c.avatar,
                            id: c.user_id,
                            ty: ThreadType::User,
                            checked: false,
                        })
                        .collect())
                },
                cx,
            )
        });
        cx.subscribe(&dialog, move |this, _, result: &PickResult, cx| {
            let ids: Vec<String> = result.0.iter().map(|i| i.id.clone()).collect();
            let (client, group_id) = (this.client.clone(), group_id.clone());
            ui::api_detached(cx, move || client.add_group_members(&group_id, &ids));
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Nút "Thêm vào nhóm" ở chat 1-1: chọn một hay nhiều nhóm (bỏ nhóm người này đã ở trong, kênh phát tin) → thêm
    /// người đang chat vào từng nhóm, báo kết quả dưới ô nhập.
    pub(super) fn add_to_group_flow(&mut self, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() || self.ty != ThreadType::User {
            return;
        }
        let (uid, name) = (self.thread_id.clone(), self.title.clone());
        let (client, who) = (self.client.clone(), uid.clone());
        let dialog = cx.new(|cx| {
            PickListDialog::new(
                "Thêm vào nhóm",
                format!("Chọn nhóm để thêm {name}:"),
                "Thêm",
                "(Không còn nhóm nào để thêm)",
                move || {
                    // Lỗi lấy nhóm chung → vẫn liệt kê mọi nhóm.
                    let joined: HashSet<String> = client
                        .mutual_groups(&who)
                        .map(|o| jarr(&o, "groups").iter().map(|g| jstr(g, "groupId")).collect())
                        .unwrap_or_default();
                    let convs = client.conversations().map_err(|e| format!("Lỗi tải danh sách nhóm: {e}"))?;
                    Ok(convs
                        .into_iter()
                        .filter(|c| c.latest.thread_type == ThreadType::Group && !c.is_channel)
                        .filter(|c| !c.latest.conv_id.is_empty() && !joined.contains(&c.latest.conv_id))
                        // locord-server chỉ thêm người được vào nhóm thường, chưa vào siêu nhóm (-100…).
                        .filter(|c| !(client.is_lotus() && c.latest.conv_id.starts_with("-100")))
                        .map(|c| PickItem {
                            label: match super::conversation_list::conv_alias(client.kind(), &c.latest.conv_id) {
                                alias if !alias.is_empty() => alias,
                                _ if c.name.is_empty() => c.latest.conv_id.clone(),
                                _ => c.name,
                            },
                            avatar: c.avatar,
                            id: c.latest.conv_id,
                            ty: ThreadType::Group,
                            checked: false,
                        })
                        .collect())
                },
                cx,
            )
        });
        cx.subscribe(&dialog, move |this, _, result: &PickResult, cx| {
            let groups: Vec<(String, String)> = result.0.iter().map(|i| (i.id.clone(), i.label.clone())).collect();
            let (client, uid, name) = (this.client.clone(), uid.clone(), name.clone());
            ui::api(
                cx,
                move || {
                    let (mut ok, mut failed) = (Vec::new(), Vec::new());
                    for (gid, label) in groups {
                        match client.add_group_members(&gid, std::slice::from_ref(&uid)).map_err(|e| e.message).and_then(|o| add_refused(&o)) {
                            Ok(()) => ok.push(label),
                            Err(e) => failed.push(format!("{label} ({e})")),
                        }
                    }
                    (ok, failed)
                },
                move |this, (ok, failed), cx| this.flash_notice(added_text(&name, &ok, &failed), cx),
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    // ---- hành động khác của menu -----------------------------------------------------------

    pub(super) fn copy_text(&mut self, uid: u64, cx: &mut Context<Self>) {
        // Đang bôi đen một phần tin này → chỉ copy phần đó.
        if self.text_sel.as_ref().is_some_and(|s| s.uid == uid && !s.range().is_empty()) {
            self.copy_selection(cx);
        } else if let Some(row) = self.row(uid) {
            let text = row.text.clone();
            self.copied_notice(&text, crate::clip_history::copy_text(text.clone(), cx), cx);
        }
    }

    // ---- bôi đen chữ trong tin nhắn ----------------------------------------------------------

    /// Đoạn đang bôi đen (None nếu không có / rỗng).
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.text_sel.as_ref()?;
        let r = sel.range();
        (!r.is_empty()).then(|| sel.text[r].to_string())
    }

    /// Ctrl+Shift+C / Ctrl+C: copy đoạn đang bôi đen. Trả về false nếu không có gì để copy.
    pub fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.selected_text() else { return false };
        let added = crate::clip_history::copy_text(text.clone(), cx);
        self.copied_notice(&text, added, cx);
        true
    }

    /// Báo nhỏ dưới ô nhập sau khi copy (kèm trạng thái lưu vào Clipboard Manager).
    fn copied_notice(&mut self, text: &str, added: Option<crate::clip_history::Added>, cx: &mut Context<Self>) {
        let preview = ui::ellipsize(&text.replace(['\n', '\r'], " "), 60);
        self.send_notice = Some(match added {
            Some(crate::clip_history::Added::Skipped(reason)) => format!("Đã sao chép “{preview}” — không lưu vào Clipboard: {reason}"),
            _ => format!(
                "Đã sao chép “{preview}” · {} để mở Clipboard",
                crate::clip_hotkey::label(&ui::clipboard_hotkey(cx))
            ),
        });
        ui::after(cx, Duration::from_secs(3), |this, cx| {
            this.send_notice = None;
            cx.notify();
        });
        cx.notify();
    }

    pub(super) fn begin_text_sel(&mut self, uid: u64, text: String, ix: usize, click_count: usize, cx: &mut Context<Self>) {
        let (anchor, head) = match click_count {
            // Nhấp đúp: chọn một từ; nhấp ba: cả tin.
            2 => word_at(&text, ix),
            n if n >= 3 => (0, text.len()),
            _ => (ix, ix),
        };
        self.text_sel = Some(TextSel { uid, text, anchor, head, dragging: click_count <= 1 });
        cx.notify();
    }

    pub(super) fn drag_text_sel(&mut self, uid: u64, ix: usize, cx: &mut Context<Self>) {
        if let Some(sel) = self.text_sel.as_mut().filter(|s| s.uid == uid && s.dragging)
            && sel.head != ix
        {
            sel.head = ix;
            cx.notify();
        }
    }

    pub(super) fn end_text_sel(&mut self, cx: &mut Context<Self>) {
        if let Some(sel) = self.text_sel.as_mut().filter(|s| s.dragging) {
            sel.dragging = false;
            if sel.range().is_empty() {
                self.text_sel = None; // chỉ là một cú nhấp
            }
            cx.notify();
        }
    }

    pub(super) fn clear_text_sel(&mut self, uid: u64, cx: &mut Context<Self>) {
        if self.menu.is_none() && self.text_sel.as_ref().is_some_and(|s| s.uid == uid && !s.dragging) {
            self.text_sel = None;
            cx.notify();
        }
    }

    /// Tải thẻ ngân hàng (một lần mỗi URL; kết quả cache trong bridge::bankcard) rồi vẽ lại.
    fn resolve_bankcard(&mut self, url: &str, cx: &mut Context<Self>) {
        if crate::bridge::bankcard::cached(url).is_some() || !self.sticker_pending.insert(format!("bank:{url}")) {
            return;
        }
        let url = url.to_string();
        ui::api(cx, move || crate::bridge::bankcard::fetch(&url), |this, card, cx| {
            if let Some(card) = card {
                this.resolve_bank_holder(&card.bin, &card.account, cx);
            }
            cx.notify();
        });
    }

    /// Tra cứu tên chủ tài khoản thật (NAPAS qua VietQR.io) — một lần mỗi STK; kết quả cache trong
    /// bridge::bankcard rồi vẽ lại.
    pub(super) fn resolve_bank_holder(&mut self, bin: &str, account: &str, cx: &mut Context<Self>) {
        use crate::bridge::bankcard;
        if bankcard::cached_holder(bin, account).is_some() || !self.sticker_pending.insert(format!("holder:{bin}:{account}")) {
            return;
        }
        let (bin, account) = (bin.to_string(), account.to_string());
        ui::api(cx, move || bankcard::lookup_holder(&bin, &account), |_, _, cx| cx.notify());
    }

    /// Tên chủ TK người gửi ghi kèm (dòng "CTK: …" trong tin chữ của CÙNG người gửi, trong vòng 10 phút
    /// quanh thẻ) — chỉ dùng khi CHƯA có key VietQR để tra từ ngân hàng.
    pub(super) fn bank_holder_from_messages(&self, row: &MsgRow) -> Option<String> {
        self.loaded
            .iter()
            .filter(|m| m.from_id == row.msg.from_id && (m.ts - row.msg.ts).abs() <= 600_000)
            .find_map(|m| crate::bridge::bankcard::holder_from_text(&parse_content(m).text))
    }

    /// Tra lại tên chủ TK cho mọi thẻ ngân hàng đang hiện (sau khi nhập key / lỗi mạng).
    pub fn retry_bank_holders(&mut self, cx: &mut Context<Self>) {
        use crate::bridge::bankcard;
        bankcard::clear_failed_lookups();
        self.sticker_pending.retain(|k| !k.starts_with("holder:"));
        let cards: Vec<(String, String)> = self
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Message(row) if row.pc.kind == Kind::BankCard => match bankcard::cached(&row.pc.bank_data_url) {
                    Some(Some(card)) => Some((card.bin, card.account)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        for (bin, account) in cards {
            self.resolve_bank_holder(&bin, &account, cx);
        }
        cx.notify();
    }

    /// Thẻ ngân hàng → "Lưu vào Ví QR": lưu vào DB (gắn với hội thoại này — hiện ở sidebar phải + Ví QR).
    pub(super) fn save_bank_card(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid) else { return };
        let Some(Some(card)) = crate::bridge::bankcard::cached(&row.pc.bank_data_url) else { return };
        // Ưu tiên tên do ngân hàng trả về; chưa có key VietQR → tên người gửi ghi kèm trong tin nhắn.
        let holder = match crate::bridge::bankcard::cached_holder(&card.bin, &card.account) {
            Some(crate::bridge::bankcard::HolderLookup::Found(name)) => name,
            Some(crate::bridge::bankcard::HolderLookup::NoKey) | None if crate::bridge::bankcard::lookup_keys().is_none() => {
                self.bank_holder_from_messages(row).unwrap_or_default()
            }
            _ => String::new(),
        };
        let body = json!({
            "kind": self.client.kind().slug(),
            "convId": self.thread_id, "threadType": if self.ty == ThreadType::Group { 1 } else { 0 },
            "bin": card.bin, "bankName": card.bank_name, "account": card.account, "holder": holder,
            "amount": card.amount, "purpose": card.purpose, "vietqr": card.vietqr, "qrImage": card.qr_image,
            "logo": card.logo, "msgId": row.msg.msg_id, "cliMsgId": row.msg.cli_msg_id,
        });
        ui::api(cx, move || ZcaClient::wallet().wallet_save(body), |this, result, cx| {
            match result {
                Ok(_) => {
                    this.send_notice = Some("Đã lưu tài khoản vào Ví QR (xem ở nút ví trên cùng hoặc sidebar phải).".into());
                    cx.emit(AppEvent::WalletChanged);
                    cx.emit(AppEvent::FlyTo(super::FlyTarget::Wallet));
                }
                Err(e) => this.send_error = Some(format!("Không lưu được vào Ví QR: {}", e.message)),
            }
            ui::after(cx, Duration::from_secs(5), |this, cx| {
                this.send_notice = None;
                cx.notify();
            });
            cx.notify();
        });
    }

    /// Sao chép một giá trị của thẻ ngân hàng + báo nhỏ dưới ô nhập.
    pub(super) fn copy_bank_value(&mut self, value: String, label: &str, cx: &mut Context<Self>) {
        crate::clip_history::copy_text(value.clone(), cx);
        self.send_notice = Some(format!("Đã sao chép {label}: {value}"));
        ui::after(cx, Duration::from_secs(4), |this, cx| {
            this.send_notice = None;
            cx.notify();
        });
        cx.notify();
    }

    pub(super) fn copy_message_link(&mut self, uid: u64, cx: &mut Context<Self>) {
        if let Some(row) = self.row(uid) {
            crate::clip_history::copy_text(row.msg.msg_id.clone(), cx);
        }
    }

    /// Đánh dấu / bỏ đánh dấu tin (Hộp thư đến → tab Đánh dấu; lưu cục bộ).
    /// Đánh dấu / bỏ đánh dấu tin. THÊM đánh dấu → hiệu ứng lá thư bay vào nút Hộp thư đến (nơi xem
    /// lại tin đã đánh dấu).
    pub(super) fn toggle_bookmark(&mut self, uid: u64, cx: &mut Context<Self>) {
        self.close_menu(cx);
        let Some(row) = self.row(uid) else { return };
        let mut b = super::bookmarks::Bookmark::from_message(&row.msg, self.ty);
        if b.sender.is_empty() {
            b.sender = row.who.clone();
        }
        let adding = !super::bookmarks::contains(&b.key());
        super::bookmarks::toggle(b);
        if adding {
            cx.emit(AppEvent::FlyTo(super::FlyTarget::Inbox));
        }
        cx.notify();
    }

    pub(super) fn is_bookmarked(&self, uid: u64) -> bool {
        self.row(uid).is_some_and(|row| {
            let b = super::bookmarks::Bookmark::from_message(&row.msg, self.ty);
            super::bookmarks::contains(&b.key())
        })
    }

    pub(super) fn undo_message(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid) else { return };
        let (msg_id, cli_msg_id) = (row.msg.msg_id.clone(), row.msg.cli_msg_id.clone());
        if msg_id.is_empty() && cli_msg_id.is_empty() {
            return;
        }
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        let requested = thread_id.clone();
        ui::api(cx, move || client.undo_message(&thread_id, ty, &msg_id, &cli_msg_id), move |this, result, cx| {
            if let Err(e) = result {
                log::warn!("thu hồi: {}", e.message);
                if this.thread_id == requested {
                    this.flash_notice(format!("Không thu hồi được tin: {}", e.message), cx);
                }
            }
        });
    }

    /// Popup "Chi tiết tin nhắn": hiển thị đủ ID cho cả người gửi và hội thoại.
    pub(super) fn show_message_details(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid) else { return };
        let is_group = self.ty == ThreadType::Group;
        let when = local_time(row.msg.ts)
            .map(|d| d.format("%d/%m/%Y %H:%M:%S").to_string())
            .unwrap_or_else(|| "—".to_string());
        let mtype = if row.msg.r#type.is_empty() { "webchat".to_string() } else { row.msg.r#type.clone() };
        let f = |k: &str, v: &str, mono: bool| (k.to_string(), v.to_string(), mono);
        let fields = vec![
            f("Người gửi", &row.who, false),
            f(if is_group { "ID người gửi (ngắn)" } else { "ID người dùng" }, &row.msg.from_id, true),
            f(if is_group { "ID nhóm (hội thoại)" } else { "ID hội thoại" }, &self.thread_id, true),
            f("Loại hội thoại", if is_group { "Nhóm (group)" } else { "Cá nhân (user)" }, false),
            f("Thời gian", &when, false),
            f("Loại tin", &mtype, false),
            f("msgId (ID toàn cục)", &row.msg.msg_id, true),
            f("cliMsgId (ID client)", &row.msg.cli_msg_id, true),
        ];
        let dialog = cx.new(|cx| MessageDetailsDialog::new(fields, cx));
        ui::open_modal(dialog, cx);
    }

    /// Menu [+] → "Lên Lịch Tin Nhắn": chọn thời điểm gửi cho nội dung đang soạn (+ file chờ gửi);
    /// server gửi khi đến hạn (Hộp thư đến → Đã lên lịch).
    pub fn open_schedule(&mut self, cx: &mut Context<Self>) {
        self.plus_menu_open = false;
        if self.thread_id.is_empty() {
            return;
        }
        let text = self.input.read(cx).text().trim().to_string();
        let dialog = cx.new(|cx| super::inbox::ScheduleDialog::new(text, self.attachments.len(), cx));
        cx.subscribe(&dialog, |this, _, result: &super::inbox::ScheduleResult, cx| {
            let files: Vec<String> = this.attachments.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            let (client, thread_id, ty) = (this.client.clone(), this.thread_id.clone(), this.ty);
            let (text, send_at) = (result.text.clone(), result.send_at);
            ui::api(
                cx,
                move || client.schedule_message(&thread_id, ty, &text, &files, send_at),
                move |this, res, cx| match res {
                    Ok(_) => {
                        this.input.update(cx, |input, cx| {
                            input.clear(cx);
                            input.set_chips(Vec::new(), cx);
                        });
                        this.attachments.clear();
                        this.send_error = None;
                        let when = chrono::Local
                            .timestamp_millis_opt(send_at)
                            .single()
                            .map(|d| d.format("%H:%M %d/%m").to_string())
                            .unwrap_or_default();
                        this.send_notice = Some(format!("Đã lên lịch gửi lúc {when} — xem trong Hộp thư đến › Đã lên lịch."));
                        cx.emit(AppEvent::FlyTo(super::FlyTarget::Scheduled));
                        ui::after(cx, Duration::from_secs(8), |this, cx| {
                            this.send_notice = None;
                            cx.notify();
                        });
                        cx.notify();
                    }
                    Err(e) => {
                        this.send_error = Some(format!("Không lên lịch được: {}", e.message));
                        cx.notify();
                    }
                },
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
        cx.notify();
    }

    // ---- bảng chọn Ảnh động / Sticker / Emoji ------------------------------------------------

    /// Nút sticker / GIF / emoji ở ô nhập: mở bảng ở tab tương ứng; bấm lại đúng tab đang mở → đóng.
    pub(super) fn toggle_picker(&mut self, tab: PickerTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() {
            return;
        }
        self.plus_menu_open = false;
        if self.picker_open && self.picker.read(cx).tab() == tab {
            self.close_picker(window, cx);
            return;
        }
        self.picker_open = true;
        self.picker.update(cx, |picker, cx| picker.set_tab(tab, cx));
        let handle = self.picker.read(cx).search_focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    /// Dev (`ZACORD_OPEN_DIALOG`): mở sẵn bảng chọn / menu [+] / khay đính kèm để chụp ảnh UI.
    pub fn debug_open(&mut self, what: &str, cx: &mut Context<Self>) {
        if let Some(paths) = what.strip_prefix("attach:") {
            self.add_attachments(paths.split(',').map(PathBuf::from).collect(), cx);
        } else if what == "plus" {
            self.plus_menu_open = true;
        } else if let Some(text) = what.strip_prefix("type:") {
            self.input.update(cx, |input, cx| input.set_text(text.replace("\\n", "\n"), cx));
        } else if what == "forward" || what == "select" {
            // Dev: chuyển tiếp tin mới nhất đang hiện / bắt đầu chọn từ tin đó.
            let last = self.items.iter().rev().find_map(|i| match i {
                Item::Message(row) => Some(row.uid),
                _ => None,
            });
            match last {
                Some(uid) if what == "select" => self.start_select(uid, cx),
                Some(uid) => self.forward_message_flow(uid, cx),
                None => {}
            }
        } else if what == "edit" {
            self.edit_last(cx);
        } else if what == "addtogroup" {
            self.add_to_group_flow(cx);
        } else if what == "readers" {
            if let Some(uid) = self.read_mark {
                self.show_readers(uid, cx);
            }
        } else if what == "pins" {
            self.pins_open = true;
        } else if what == "pin-jump" {
            self.jump_to_pin(self.pins.len().saturating_sub(1), cx);
        } else {
            let tab = match what {
                "picker:gif" => PickerTab::Gif,
                "picker:sticker" => PickerTab::Sticker,
                _ => PickerTab::Emoji,
            };
            self.picker_open = true;
            self.picker.update(cx, |picker, cx| picker.set_tab(tab, cx));
        }
        cx.notify();
    }

    pub(super) fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_open = false;
        self.plus_menu_open = false;
        let handle = self.input_focus_handle(cx);
        window.focus(&handle, cx);
        cx.notify();
    }

    fn on_picker_event(&mut self, _: Entity<MediaPicker>, event: &PickerEvent, cx: &mut Context<Self>) {
        match event {
            PickerEvent::Emoji(emoji) => {
                self.input.update(cx, |input, cx| {
                    let at = input.cursor();
                    input.replace_range(at..at, emoji, cx);
                });
            }
            PickerEvent::Sticker(sticker) => {
                let (client, thread_id, ty, sticker) =
                    (self.client.clone(), self.thread_id.clone(), self.ty, sticker.clone());
                self.picker_open = false;
                self.send_in_background("sticker", cx, move || {
                    client.send_sticker(&thread_id, ty, &sticker.id, &sticker.cate_id, &sticker.r#type)
                });
            }
            PickerEvent::Gif(gif) => {
                let (client, thread_id, ty, gif) = (self.client.clone(), self.thread_id.clone(), self.ty, gif.clone());
                self.picker_open = false;
                self.send_in_background("ảnh động", cx, move || client.send_gif(&thread_id, ty, &gif));
            }
            PickerEvent::Close => self.picker_open = false,
        }
        cx.notify();
    }

    /// Chạy một lượt gửi ở nền, đếm vào `uploads` (banner "Đang gửi…") và hiện lỗi nếu thất bại.
    /// Không render optimistic: tin gửi xong tự echo về qua realtime.
    fn send_in_background(
        &mut self,
        what: &'static str,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> ApiResult<Value> + Send + 'static,
    ) {
        self.send_tracked(what, None, cx, work);
    }

    /// Như [`Self::send_in_background`]; `upload_id` = mã gửi kèm request để nhận tiến độ tải lên.
    fn send_tracked(
        &mut self,
        what: &'static str,
        upload_id: Option<String>,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> ApiResult<Value> + Send + 'static,
    ) {
        self.uploads += 1;
        self.send_error = None;
        if let Some(id) = &upload_id {
            self.upload_progress.insert(id.clone(), (0, 0));
        }
        cx.notify();
        ui::api(cx, work, move |this, result, cx| {
            this.uploads = this.uploads.saturating_sub(1);
            if let Some(id) = &upload_id {
                this.upload_progress.remove(id);
            }
            if let Err(e) = result {
                this.send_error = Some(format!("Không gửi được {what}: {e}"));
            }
            cx.notify();
        });
    }

    /// Server báo tiến độ tải tệp lên Zalo (chỉ nhận cho lượt gửi của chính cửa sổ này).
    pub fn on_upload_progress(&mut self, upload_id: &str, sent: u64, total: u64, cx: &mut Context<Self>) {
        if let Some(p) = self.upload_progress.get_mut(upload_id) {
            *p = (sent, total);
            cx.notify();
        }
    }

    /// Tổng tiến độ các lượt gửi tệp đang chạy: (đã gửi, tổng) byte — `None` khi chưa có số liệu.
    pub(super) fn upload_totals(&self) -> Option<(u64, u64)> {
        let (sent, total) = self.upload_progress.values().fold((0, 0), |(s, t), (a, b)| (s + a, t + b));
        (total > 0).then_some((sent, total))
    }

    // ---- đính kèm file / ảnh ---------------------------------------------------------------

    /// Menu [+] → "Tải Lên Tệp": hộp thoại chọn file của hệ thống (chọn nhiều được).
    pub(super) fn pick_files(&mut self, cx: &mut Context<Self>) {
        self.plus_menu_open = false;
        cx.notify();
        if self.thread_id.is_empty() {
            return;
        }
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Tải lên".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = chosen.await {
                this.update(cx, |this, cx| this.add_attachments(paths, cx)).ok();
            }
        })
        .detach();
    }

    /// Thêm file vào khay chờ gửi (từ hộp thoại, kéo-thả, hoặc dán). Bỏ thư mục, file rỗng, file trùng.
    pub(super) fn add_attachments(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.thread_id.is_empty() {
            return;
        }
        if self.editing.is_some() {
            return self.flash_notice("Đang sửa tin nhắn — lưu hoặc huỷ trước khi đính kèm tệp", cx);
        }
        self.send_error = None;
        for path in paths {
            let size = std::fs::metadata(&path).map(|m| if m.is_file() { m.len() } else { 0 }).unwrap_or(0);
            if size == 0 {
                continue;
            }
            if size > MAX_ATTACHMENT_BYTES {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                self.send_error = Some(format!("{name} lớn hơn 1 GB — Zalo không nhận file cỡ này."));
                continue;
            }
            if self.attachments.len() >= MAX_ATTACHMENTS {
                self.send_error = Some(format!("Mỗi lần chỉ gửi tối đa {MAX_ATTACHMENTS} tệp."));
                break;
            }
            if !self.attachments.contains(&path) {
                self.attachments.push(path);
            }
        }
        cx.notify();
    }

    pub(super) fn remove_attachment(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.attachments.len() {
            self.attachments.remove(ix);
            cx.notify();
        }
    }

    // ---- nhắc hẹn --------------------------------------------------------------------------

    /// Các mốc nhanh kiểu Discord "Nhắc tôi sau …": (nhãn, startTime ms).
    pub(super) fn reminder_presets() -> Vec<(&'static str, i64)> {
        let now = Local::now();
        let nine_am = |days: i64| -> i64 {
            (now.date_naive() + ChronoDuration::days(days))
                .and_hms_opt(9, 0, 0)
                .and_then(|naive| Local.from_local_datetime(&naive).earliest())
                .map(|d| d.timestamp_millis())
                .unwrap_or(0)
        };
        // Thứ Hai tới (number_from_monday: 1 = Thứ Hai … 7 = Chủ Nhật).
        let to_monday = (8 - now.weekday().number_from_monday() as i64) % 7;
        vec![
            ("Trong 30 phút", (now + ChronoDuration::seconds(1800)).timestamp_millis()),
            ("Trong 1 giờ", (now + ChronoDuration::seconds(3600)).timestamp_millis()),
            ("Trong 4 giờ", (now + ChronoDuration::seconds(4 * 3600)).timestamp_millis()),
            ("Ngày mai lúc 9:00 sáng", nine_am(1)),
            ("Thứ Hai lúc 9:00 sáng", nine_am(if to_monday == 0 { 7 } else { to_monday })),
        ]
    }

    /// Thông tin "tin gốc" của nhắc hẹn (để lưu map reminderId→tin + bay tới sau) và tiêu đề mặc định.
    fn reminder_source_of(&self, uid: u64) -> Option<(Value, String)> {
        let row = self.row(uid)?;
        let snippet = simplified(&row.text);
        let source = json!({
            "convId": self.thread_id,
            "type": self.ty.as_str(),
            "name": self.title,
            "msgId": row.msg.msg_id,
            "cliMsgId": row.msg.cli_msg_id,
            "snippet": snippet.chars().take(80).collect::<String>(),
        });
        let title = if snippet.is_empty() {
            "Đặt lịch hẹn cho tin nhắn".to_string()
        } else {
            format!("Đặt lịch hẹn cho tin \"{snippet}\"")
        };
        Some((source, title))
    }

    fn create_reminder(&mut self, title: String, start_ms: i64, repeat: i32, source: Value, cx: &mut Context<Self>) {
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        ui::api(cx, move || client.create_reminder(&thread_id, ty, &title, "⏰", start_ms, repeat), move |_this, result, cx| {
            let Ok(res) = result else { return };
            cx.emit(AppEvent::FlyTo(super::FlyTarget::Calendar));
            // Lưu map reminderId→tin gốc + hẹn fetch tiêu đề đầy đủ cho thẻ (board có thể trễ vài trăm ms).
            let rid = res.get("data").map(|d| jstr(d, "reminderId")).unwrap_or_default();
            if !rid.is_empty() {
                save_reminder_source(&rid, &source);
            }
            ui::after(cx, Duration::from_millis(1500), |this, cx| this.fetch_reminder_titles(cx));
        });
    }

    /// Mốc nhanh: tạo nhắc hẹn NGAY, tiêu đề = `Đặt lịch hẹn cho tin "<nội dung ĐẦY ĐỦ>"`.
    pub(super) fn create_reminder_at(&mut self, uid: u64, start_ms: i64, cx: &mut Context<Self>) {
        let Some((source, title)) = self.reminder_source_of(uid) else { return };
        self.create_reminder(title, start_ms, 0, source, cx);
    }

    /// "Tuỳ chỉnh…": dialog đầy đủ (tiêu đề + thời điểm + lặp lại), mặc định +1 giờ.
    pub(super) fn create_reminder_flow(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some((source, prefill)) = self.reminder_source_of(uid) else { return };
        let start = Local::now() + ChronoDuration::seconds(3600);
        let dialog = cx.new(|cx| ReminderEditDialog::new(prefill, start, 0, false, cx));
        cx.subscribe(&dialog, move |this, _, result: &ReminderEditResult, cx| {
            if result.title.is_empty() {
                return;
            }
            this.create_reminder(result.title.clone(), result.start_time_ms, result.repeat, source.clone(), cx);
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Mở dialog "Chi tiết nhắc hẹn"; wire Chỉnh sửa (mở ReminderEditDialog) + Huỷ (xoá) qua API.
    /// "Tới tin gốc" do dialog phát AppEvent::JumpToMessage → MainWindow xử lý.
    pub(super) fn show_reminder_detail(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid) else { return };
        let pc = &row.pc;
        let item = ReminderItem {
            reminder_id: pc.reminder_id.clone(),
            thread_id: self.thread_id.clone(),
            r#type: self.ty.as_str().to_string(),
            // Dùng tiêu đề ĐẦY ĐỦ (từ listReminders) nếu đã có — ecard chỉ nhúng bản cắt ngắn.
            title: self.reminder_titles.get(&pc.reminder_id).cloned().unwrap_or_else(|| pc.reminder_title.clone()),
            emoji: pc.reminder_emoji.clone(),
            creator_id: String::new(),
            thread_name: self.title.clone(),
            start_time: pc.reminder_start,
            repeat: pc.reminder_repeat,
            kind: self.client.kind(),
        };
        let dialog = cx.new(|cx| ReminderDetailDialog::new(item.clone(), cx));
        cx.subscribe(&dialog, move |this, _, event: &ReminderDetailEvent, cx| match event {
            ReminderDetailEvent::Edit => {
                let start = local_time(item.start_time).unwrap_or_else(Local::now);
                let editor = cx.new(|cx| ReminderEditDialog::new(item.title.clone(), start, item.repeat, true, cx));
                let item = item.clone();
                cx.subscribe(&editor, move |this, _, result: &ReminderEditResult, cx| {
                    if result.title.is_empty() {
                        return;
                    }
                    let (client, item, result) = (this.client.clone(), item.clone(), result.clone());
                    ui::api(
                        cx,
                        move || {
                            client.edit_reminder(
                                &item.thread_id,
                                item.thread_type(),
                                &item.reminder_id,
                                &result.title,
                                &item.emoji,
                                result.start_time_ms,
                                result.repeat,
                            )
                        },
                        |this, _, cx| this.fetch_reminder_titles(cx),
                    );
                })
                .detach();
                ui::open_modal(editor, cx);
            }
            ReminderDetailEvent::Delete => {
                let (client, item) = (this.client.clone(), item.clone());
                ui::api_detached(cx, move || {
                    client.remove_reminder(&item.thread_id, item.thread_type(), &item.reminder_id)
                });
            }
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    // ---- ô nhập: gửi + gợi ý sticker ---------------------------------------------------------

    fn on_input_event(&mut self, _: Entity<TextInput>, event: &InputEvent, cx: &mut Context<Self>) {
        match event {
            InputEvent::Changed => {
                // Gõ text → debounce → gợi ý sticker.
                self.suggest_gen += 1;
                if self.input.read(cx).text().trim().is_empty() {
                    self.suggest.clear();
                } else {
                    let generation = self.suggest_gen;
                    ui::after(cx, Duration::from_millis(350), move |this, cx| {
                        if this.suggest_gen == generation {
                            this.update_sticker_suggestions(cx);
                        }
                    });
                }
                self.update_completer(cx);
                cx.notify();
            }
            InputEvent::CursorMoved => self.update_completer(cx),
            InputEvent::Submit => self.send_current_input(cx),
            InputEvent::UpWhenEmpty => self.edit_last(cx),
            InputEvent::PastedFiles(paths) => self.add_attachments(paths.clone(), cx),
            // Popup gợi ý (@ / /) đang mở: điều hướng bằng bàn phím, nuốt phím để không gửi/di con trỏ.
            InputEvent::Nav(key) => match key {
                NavKey::Down => {
                    self.completer.move_selection(1);
                    cx.notify();
                }
                NavKey::Up => {
                    self.completer.move_selection(-1);
                    cx.notify();
                }
                NavKey::Tab => self.accept_completion(cx),
                NavKey::Escape => self.hide_completer(cx),
            },
        }
    }

    fn update_sticker_suggestions(&mut self, cx: &mut Context<Self>) {
        let keyword = self.input.read(cx).text().trim().to_string();
        if keyword.is_empty() || self.thread_id.is_empty() {
            self.suggest.clear();
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let kw = keyword.clone();
        ui::api(cx, move || client.suggest_sticker_details(&kw), move |this, result, cx| {
            if this.input.read(cx).text().trim() != keyword {
                return; // text đã đổi
            }
            this.suggest = result.unwrap_or_default().into_iter().take(10).collect();
            cx.notify();
        });
    }

    /// Thiệp kết bạn → "Gửi Sticker xin chào": gửi sticker chào gợi ý của thiệp vào hội thoại.
    pub(super) fn send_card_sticker(&mut self, uid: u64, cx: &mut Context<Self>) {
        let Some(row) = self.row(uid) else { return };
        let (id, cat) = (row.pc.card_sticker_id.clone(), row.pc.card_sticker_cat.clone());
        if id.is_empty() {
            return;
        }
        let info = self.sticker_urls.get(&id);
        let cat = info.map(|i| i.cate_id.clone()).filter(|c| !c.is_empty()).unwrap_or(cat);
        let kind = info.map(|i| i.r#type.clone()).filter(|t| !t.is_empty()).unwrap_or_else(|| "7".into());
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        ui::api_detached(cx, move || client.send_sticker(&thread_id, ty, &id, &cat, &kind));
    }

    /// Click thumbnail sticker trong thanh gợi ý → gửi.
    pub(super) fn send_suggested_sticker(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(sticker) = self.suggest.get(ix).cloned() else { return };
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        ui::api_detached(cx, move || {
            client.send_sticker(&thread_id, ty, &sticker.id, &sticker.cate_id, &sticker.r#type)
        });
        self.input.update(cx, |input, cx| input.clear(cx));
        self.suggest.clear();
        cx.notify();
    }

    /// Dựng mảng mention {pos,len,uid} bằng cách dò lại CHUỖI hiển thị "@Tên" trong text cuối. Quét
    /// tiến dần để mention trùng tên vẫn khớp đúng thứ tự chèn. pos/len tính theo code unit UTF-16
    /// (như bản Qt/Zalo web). Nếu lệch, server tự loại mention sai → an toàn.
    fn build_mentions_json(&self, text: &str) -> Vec<Value> {
        let mut out = Vec::new();
        if self.ty != ThreadType::Group {
            return out; // server bỏ qua mention ở chat 1-1
        }
        let utf16_len = |s: &str| s.encode_utf16().count();
        let mut search_from = 0;
        for pm in &self.pending_mentions {
            let Some(found) = text[search_from..].find(&pm.display) else { continue }; // đã xoá/sửa mention này
            let idx = search_from + found;
            out.push(json!({ "pos": utf16_len(&text[..idx]), "len": utf16_len(&pm.display), "uid": pm.uid }));
            search_from = idx + pm.display.len();
        }
        out
    }

    fn send_current_input(&mut self, cx: &mut Context<Self>) {
        self.hide_completer(cx);
        let text = self.input.read(cx).text().trim().to_string();
        if self.editing.is_some() {
            return self.save_edit(text, cx);
        }
        if (text.is_empty() && self.attachments.is_empty()) || self.thread_id.is_empty() {
            return;
        }
        let files: Vec<String> =
            std::mem::take(&mut self.attachments).iter().map(|p| p.to_string_lossy().into_owned()).collect();
        // Dựng mảng mention theo VỊ TRÍ trong ĐÚNG chuỗi sắp gửi (đã trim) để pos/len khớp server.
        let mentions = self.build_mentions_json(&text);
        self.input.update(cx, |input, cx| {
            input.clear(cx);
            input.set_chips(Vec::new(), cx);
        });
        self.pending_mentions.clear();
        self.suggest.clear();
        // Nếu đang trả lời → đính kèm trích dẫn (quote).
        let quote = self.reply.take().map(|(_, quote)| quote).unwrap_or(Value::Null);

        // KHÔNG render optimistic: server bật self_listen nên tin mình gửi sẽ tự echo về qua realtime
        // và được hiển thị một lần ở đó. Render tạm sẽ gây DUPLICATE.
        let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        if files.is_empty() {
            ui::api_detached(cx, move || client.send_text(&thread_id, ty, &text, &quote, &mentions));
        } else {
            // Có file: server gửi chữ làm chú thích (1 ảnh) hoặc tin riêng đứng trước. Trích dẫn/mention
            // không đi được theo đường đính kèm → gửi chữ riêng trước bằng đường text thường.
            let has_quote = quote.as_object().is_some_and(|m| !m.is_empty());
            static UPLOAD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let upload_id = format!(
                "up-{}-{}",
                std::process::id(),
                UPLOAD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            );
            let tracked_id = upload_id.clone();
            self.send_tracked("tệp", Some(tracked_id), cx, move || {
                let caption = if !text.is_empty() && (has_quote || !mentions.is_empty()) {
                    client.send_text(&thread_id, ty, &text, &quote, &mentions)?;
                    String::new()
                } else {
                    text
                };
                let resp = client.send_attachments_tracked(&thread_id, ty, &caption, &files, &upload_id)?;
                // Gửi song song: vài file lỗi không chặn các file khác → server liệt kê file lỗi ở `failed`.
                let failed: Vec<&str> = resp
                    .get("data")
                    .unwrap_or(&resp)
                    .get("failed")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                if !failed.is_empty() {
                    return Err(ApiError { message: failed.join(", "), status: 0 });
                }
                Ok(resp)
            });
        }
        cx.notify();
    }

    // ---- tự động hoàn thành @ (mention) + / (lệnh) -------------------------------------------

    /// Nạp "tin nhắn nhanh" của tài khoản (account-scoped) — cấu hình trong Zalo chính thức.
    fn load_quick_commands(&mut self, cx: &mut Context<Self>) {
        if self.commands_loaded || self.commands_loading {
            return;
        }
        self.commands_loading = true;
        let client = self.client.clone();
        ui::api(cx, move || client.quick_messages(), |this, result, cx| {
            this.commands_loaded = true;
            this.commands_loading = false;
            // { data: { items: [ { keyword, message: { title } } ] } }
            if let Ok(o) = result {
                this.commands = o
                    .get("data")
                    .map(|d| jarr(d, "items"))
                    .unwrap_or(&[])
                    .iter()
                    .map(|m| SlashCommand {
                        name: jstr(m, "keyword"),
                        content: m.get("message").map(|x| jstr(x, "title")).unwrap_or_default(),
                    })
                    .filter(|c| !c.name.is_empty())
                    .collect();
            }
            // Refresh popup: update_completer tự dò lại mode từ text.
            this.update_completer(cx);
        });
    }

    /// Gộp candidate theo uid (ưu tiên entry có tên/avatar; cập nhật nếu nguồn sau đầy đủ hơn).
    fn add_member(&mut self, uid: String, name: String, avatar: String, in_group: bool) {
        if uid.is_empty() {
            return;
        }
        if let Some(entry) = self.members.iter_mut().find(|e| e.uid == uid) {
            entry.in_group |= in_group;
            if entry.name.is_empty() && !name.is_empty() {
                entry.name = name;
            }
            if entry.avatar.is_empty() && !avatar.is_empty() {
                entry.avatar = avatar;
            }
            return;
        }
        self.members.push(MemberEntry { uid, name, avatar, username: String::new(), in_group });
    }

    /// Nạp thành viên cho @: danh bạ (luôn) + thành viên nhóm (nếu là nhóm). Lười, 1 lần/thread.
    fn load_members_for_mention(&mut self, cx: &mut Context<Self>) {
        if self.members_loaded || self.members_loading || self.thread_id.is_empty() {
            return;
        }
        self.members_loading = true;
        self.members.clear();
        let (client, tid, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
        let requested = tid.clone();
        ui::api(
            cx,
            move || {
                // Nguồn 1: danh bạ (bạn bè) — dùng cho cả DM lẫn nhóm.
                let contacts = client.contacts().unwrap_or_default();
                // Nguồn 2: thành viên nhóm (chỉ nhóm) — từ bảng group_members (đáng tin, có tên+avatar).
                let group = if ty == ThreadType::Group { client.group_member_list(&tid).ok() } else { None };
                (contacts, group)
            },
            move |this, (contacts, group), cx| {
                if this.thread_id != requested {
                    return;
                }
                for c in contacts {
                    this.add_member(c.user_id, c.display_name, c.avatar, false);
                }
                if let Some(group) = group {
                    let list = jarr(&group, "members");
                    let total = group.get("totalMember").and_then(Value::as_u64).unwrap_or(0) as usize;
                    this.members_complete = !list.is_empty() && list.len() >= total;
                    for m in list {
                        this.add_member(jstr(m, "userId"), jstr(m, "displayName"), jstr(m, "avatar"), true);
                    }
                }
                this.members_loaded = true;
                this.members_loading = false;
                // Thành viên vừa về → popup lọc lại; các "@Tên" trong tin đã render tự thành chip
                // bấm được ở lần vẽ kế (tô lúc render).
                this.update_completer(cx);
                cx.notify();
            },
        );
    }

    /// Text/con trỏ đổi → dò trigger, lọc, hiện/ẩn popup.
    fn update_completer(&mut self, cx: &mut Context<Self>) {
        let (text, cur) = {
            let input = self.input.read(cx);
            (input.text(), input.cursor())
        };
        let cur = cur.min(text.len());

        // --- Lệnh: '/' ở ĐẦU input, con trỏ còn trong token lệnh (chưa có dấu cách) ---
        if text.starts_with('/') && cur >= 1 && !text[..cur].contains(char::is_whitespace) {
            self.comp_mode = CompMode::Command;
            self.comp_start = Some(0);
            if !self.commands_loaded {
                self.load_quick_commands(cx);
            }
            let query = text[1..cur].to_string();
            self.show_command_completer(&query, cx);
            return;
        }

        // --- Mention: '@' gần nhất trước con trỏ, không có khoảng trắng chen giữa ---
        let mut at = None;
        for (i, c) in text[..cur].char_indices().rev() {
            if c == '@' {
                at = Some(i);
                break;
            }
            if c.is_whitespace() {
                break;
            }
        }
        // '@' hợp lệ khi đứng đầu hoặc sau khoảng trắng. Hiện gợi ý cho CẢ nhóm (thành viên) lẫn DM
        // (danh bạ). Việc GẮN mention vào payload chỉ xảy ra ở nhóm — xem build_mentions_json.
        if let Some(at) = at {
            let valid = at == 0 || text[..at].chars().next_back().is_some_and(char::is_whitespace);
            if valid {
                self.comp_mode = CompMode::Mention;
                self.comp_start = Some(at);
                if !self.members_loaded {
                    self.load_members_for_mention(cx);
                }
                let query = text[at + 1..cur].to_string();
                self.show_mention_completer(&query, cx);
                return;
            }
        }
        self.hide_completer(cx);
    }

    fn present_completer(&mut self, header: &str, items: Vec<CompletionItem>, cx: &mut Context<Self>) {
        if items.is_empty() {
            self.hide_completer(cx);
            return;
        }
        self.completer.set_header(header);
        self.completer.set_items(items);
        self.suggest.clear(); // tránh chồng với thanh gợi ý sticker
        self.input.update(cx, |input, _| input.set_intercept_nav(true));
        cx.notify();
    }

    fn show_mention_completer(&mut self, query: &str, cx: &mut Context<Self>) {
        // Ghi chú: KHÔNG hỗ trợ "@Tất cả" (uid -1) vì server lọc uid chỉ giữ chữ số → "-1" hỏng thành "1".
        let item = |m: &MemberEntry| CompletionItem {
            title: format!("@{}", m.label()),
            subtitle: m.username.clone(),
            avatar_url: m.avatar.clone(),
            avatar_seed: m.label().to_string(),
            payload: m.uid.clone(),
            ..Default::default()
        };
        if self.ty == ThreadType::Group {
            // Chưa nạp xong thì chưa biết ai trong nhóm → đợi, khỏi xếp nhầm khối.
            if !self.members_loaded {
                return self.present_completer("", Vec::new(), cx);
            }
            // Danh sách thành viên thiếu → bù bằng những người đã nhắn trong hội thoại.
            let mut senders = HashSet::new();
            if !self.members_complete {
                let seen: Vec<_> = self
                    .loaded
                    .iter()
                    .filter(|m| !m.from_id.is_empty() && m.r#type != "service")
                    // `color_id` = id chuẩn: tin Zalo có thể mang uid ngắn, danh bạ dùng id dài.
                    .map(|m| (if m.color_id.is_empty() { &m.from_id } else { &m.color_id }, m))
                    .map(|(uid, m)| (uid.clone(), m.sender_name.clone(), m.sender_avatar.clone()))
                    .collect();
                for (uid, name, avatar) in seen {
                    if senders.insert(uid.clone()) {
                        self.add_member(uid, name, avatar, false);
                    }
                }
            }
            let (inside, outside) = split_mentions(&self.members, &senders, query);
            let mut items: Vec<CompletionItem> = inside.into_iter().map(item).collect();
            if let Some(first) = items.first_mut() {
                first.section = "Trong nhóm này".into();
            }
            let split = items.len();
            items.extend(outside.into_iter().map(item));
            if let Some(first) = items.get_mut(split) {
                first.section = if self.members_complete { "Không ở trong nhóm này" } else { "Chưa rõ có trong nhóm không" }.into();
            }
            return self.present_completer("", items, cx);
        }
        // Chat 1-1: chọn người trong danh bạ để gửi danh thiếp.
        let (_, contacts) = split_mentions(&self.members, &HashSet::new(), query);
        let items = contacts.into_iter().map(item).collect();
        self.present_completer("Thành viên", items, cx);
    }

    fn show_command_completer(&mut self, query: &str, cx: &mut Context<Self>) {
        let q = query.to_lowercase();
        // Lọc theo keyword HOẶC nội dung (dễ tìm tin nhắn nhanh).
        let mut items: Vec<CompletionItem> = self
            .commands
            .iter()
            .filter(|c| q.is_empty() || c.name.to_lowercase().contains(&q) || c.content.to_lowercase().contains(&q))
            .map(|c| CompletionItem {
                title: format!("/{}", c.name),
                subtitle: c.content.clone(), // xem trước nội dung sẽ chèn
                icon: "/".into(),
                payload: c.name.clone(),
                ..Default::default()
            })
            .take(8)
            .collect();
        // Đã nạp xong mà tài khoản chưa có tin nhắn nhanh nào → gợi ý cấu hình trong Zalo (không ẩn).
        if items.is_empty() && self.commands_loaded && self.commands.is_empty() && q.is_empty() {
            items.push(CompletionItem {
                title: "Chưa có tin nhắn nhanh".into(),
                subtitle: "Tạo trong Zalo: Cài đặt → Tin nhắn → Quản lý tin nhắn nhanh".into(),
                icon: "/".into(),
                ..Default::default()
            });
        }
        self.present_completer("Tin nhắn nhanh", items, cx);
    }

    pub(super) fn hide_completer(&mut self, cx: &mut Context<Self>) {
        self.comp_mode = CompMode::None;
        self.comp_start = None;
        if self.completer.is_visible() {
            cx.notify();
        }
        self.completer.hide();
        self.input.update(cx, |input, _| input.set_intercept_nav(false));
    }

    /// Chấp nhận dòng đang chọn (Enter/Tab).
    fn accept_completion(&mut self, cx: &mut Context<Self>) {
        let Some(payload) = self.completer.current_item().map(|item| item.payload.clone()) else {
            self.hide_completer(cx);
            return;
        };
        self.apply_completion(payload, cx);
    }

    /// Áp dụng một lựa chọn (bàn phím hoặc click).
    pub(super) fn apply_completion(&mut self, payload: String, cx: &mut Context<Self>) {
        match self.comp_mode {
            CompMode::Mention => self.apply_mention_choice(payload, cx),
            CompMode::Command => self.apply_command_choice(payload, cx),
            CompMode::None => self.hide_completer(cx),
        }
    }

    fn apply_mention_choice(&mut self, uid: String, cx: &mut Context<Self>) {
        let Some(start) = self.comp_start else {
            self.hide_completer(cx);
            return;
        };
        // Tên hiển thị của người được chọn.
        let name = self
            .members
            .iter()
            .find(|m| m.uid == uid)
            .map(|m| if m.name.is_empty() { m.uid.clone() } else { m.name.clone() })
            .unwrap_or_else(|| uid.clone());
        let cur = self.input.read(cx).cursor().max(start);

        // Chat 1-1: Zalo KHÔNG có mention → chọn người = GỬI THẺ LIÊN HỆ của họ (danh thiếp). Xoá token
        // "@query" khỏi ô nhập (thẻ là tin riêng) rồi gửi ngay.
        if self.ty != ThreadType::Group {
            self.input.update(cx, |input, cx| input.replace_range(start..cur, "", cx));
            self.hide_completer(cx);
            if !self.thread_id.is_empty() {
                let (client, thread_id, ty) = (self.client.clone(), self.thread_id.clone(), self.ty);
                ui::api_detached(cx, move || client.send_card(&thread_id, ty, &uid));
            }
            return;
        }

        // Nhóm: chèn CHIP xanh "@Tên" + dấu cách thường (mention thật qua /api/group/mention).
        let display = format!("@{name}");
        self.pending_mentions.push(PendingMention { display: display.clone(), uid });
        let chips: Vec<String> = self.pending_mentions.iter().map(|m| m.display.clone()).collect();
        self.input.update(cx, |input, cx| {
            input.replace_range(start..cur, &format!("{display} "), cx);
            input.set_chips(chips, cx);
        });
        self.hide_completer(cx);
    }

    /// Chọn một tin nhắn nhanh → thay token "/keyword" bằng nội dung, để người dùng sửa/gửi.
    fn apply_command_choice(&mut self, name: String, cx: &mut Context<Self>) {
        if let Some(content) = self.commands.iter().find(|c| c.name == name).map(|c| c.content.clone()) {
            self.input.update(cx, |input, cx| input.set_text(content, cx));
        }
        self.hide_completer(cx);
    }
}

impl Render for MessageView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Đọc NGOÀI lúc list layout (viewport_bounds mượn state của list) — giá trị của frame trước.
        let w = f32::from(self.list_state.viewport_bounds().size.width);
        if w > 0. && (w - self.list_w).abs() > 0.5 {
            let was = self.list_w > 0. && self.list_w < super::message_render::COMPACT_BAR_W;
            self.list_w = w;
            if was != (w < super::message_render::COMPACT_BAR_W) {
                cx.notify();
            }
        }
        let messages = list(self.list_state.clone(), cx.processor(|this, ix: usize, _window, cx| this.render_item(ix, cx)))
            .size_full();
        self.render_chat(messages, cx)
    }
}

/// Tin `m` có phải tin mang id này không ("" / "0" = thiếu id, không dùng để so).
fn is_msg(m: &Message, msg_id: &str, cli_msg_id: &str) -> bool {
    let same = |id: &str, want: &str| !want.is_empty() && want != "0" && id == want;
    same(&m.msg_id, msg_id) || same(&m.cli_msg_id, cli_msg_id)
}

/// Lý do máy chủ không cho sửa tin, bằng lời dễ hiểu.
fn edit_reason(message: &str) -> String {
    let known = [
        ("EDIT_TIME_EXPIRED", "đã quá thời hạn sửa tin này"),
        ("AUTHOR_REQUIRED", "chỉ sửa được tin do bạn gửi"),
        ("MESSAGE_ID_INVALID", "tin này không sửa được hoặc đã bị xoá"),
        ("MESSAGE_TOO_LONG", "tin quá dài"),
    ];
    known.iter().find(|(code, _)| message.contains(code)).map_or_else(|| message.to_string(), |(_, text)| text.to_string())
}

/// Phạm vi byte của "từ" quanh vị trí `ix` (tách theo khoảng trắng / dấu câu).
fn word_at(text: &str, ix: usize) -> (usize, usize) {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut ix = ix.min(text.len());
    while !text.is_char_boundary(ix) {
        ix -= 1;
    }
    let start = text[..ix].char_indices().rev().take_while(|(_, c)| is_word(*c)).last().map_or(ix, |(i, _)| i);
    let end = text[ix..].char_indices().find(|(_, c)| !is_word(*c)).map_or(text.len(), |(i, _)| ix + i);
    (start, end)
}

/// Zalo trả 200 kể cả khi từ chối thêm: id người bị từ chối nằm ở `data.errorMemebers` (Zalo viết sai chính tả).
fn add_refused(o: &Value) -> Result<(), String> {
    match o.get("data").is_some_and(|d| !jarr(d, "errorMemebers").is_empty()) {
        true => Err("không thêm được người này".into()),
        false => Ok(()),
    }
}

/// Câu báo kết quả "Thêm vào nhóm".
fn added_text(name: &str, ok: &[String], failed: &[String]) -> String {
    let done = (!ok.is_empty()).then(|| format!("Đã thêm {name} vào {}", ok.join(", ")));
    let not = (!failed.is_empty()).then(|| format!("Không thêm được vào {}", failed.join("; ")));
    done.into_iter().chain(not).collect::<Vec<_>>().join(". ")
}

#[cfg(test)]
mod add_to_group_tests {
    #[test]
    fn reports_each_group() {
        use serde_json::json;
        assert!(super::add_refused(&json!({ "data": { "errorMemebers": ["7"] } })).is_err());
        assert!(super::add_refused(&json!({ "data": { "errorMemebers": [] } })).is_ok());
        assert!(super::add_refused(&json!({ "ok": true })).is_ok());
        assert_eq!(super::added_text("An", &["A".into(), "B".into()], &[]), "Đã thêm An vào A, B");
        assert_eq!(super::added_text("An", &["A".into()], &["C (lỗi)".into()]), "Đã thêm An vào A. Không thêm được vào C (lỗi)");
    }
}

#[cfg(test)]
mod edit_tests {
    use super::*;

    #[test]
    fn explains_edit_errors() {
        assert_eq!(edit_reason("Telegram: MESSAGE_EDIT_TIME_EXPIRED (400)"), "đã quá thời hạn sửa tin này");
        assert_eq!(edit_reason("mất mạng"), "mất mạng");
    }

    #[test]
    fn quote_keeps_original_content() {
        let mut m = Message { msg_id: "5".into(), from_id: "7".into(), content: json!("a"), ..Default::default() };
        let q = MessageView::quote_of(&m, "a");
        assert_eq!((q["uidFrom"].as_str(), q["msgType"].as_str(), q["content"].as_str()), (Some("7"), Some("webchat"), Some("a")));
        m.content = json!({ "href": "x" });
        m.r#type = "chat.photo".into();
        assert_eq!(MessageView::quote_of(&m, "🖼 Hình ảnh")["content"]["href"], "x");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(uid: &str, name: &str, in_group: bool) -> MemberEntry {
        MemberEntry { uid: uid.into(), name: name.into(), in_group, ..Default::default() }
    }

    fn uids(list: &[&MemberEntry]) -> Vec<String> {
        list.iter().map(|m| m.uid.clone()).collect()
    }

    #[test]
    fn mentions_split_by_group() {
        let people = [person("1", "Đức Anh", false), person("2", "Đức Minh", true), person("3", "Sang", true), person("4", "", false)];
        let none = HashSet::new();
        let (inside, outside) = split_mentions(&people, &none, "đức");
        assert_eq!((uids(&inside), uids(&outside)), (vec!["2".to_string()], vec!["1".to_string()]));
        // Đã nhắn trong hội thoại → tính là trong nhóm; chưa có tên → tìm theo id.
        let (inside, outside) = split_mentions(&people, &HashSet::from(["1".to_string()]), "");
        assert_eq!((uids(&inside), uids(&outside)), (vec!["1".into(), "2".into(), "3".into()], vec!["4".to_string()]));
    }

    #[test]
    fn mention_blocks_share_the_rows() {
        let many = |n: usize, in_group: bool| (0..n).map(move |i| person(&format!("{in_group}{i}"), "a", in_group));
        let sizes = |inside: usize, outside: usize| {
            let people: Vec<_> = many(inside, true).chain(many(outside, false)).collect();
            let (a, b) = split_mentions(&people, &HashSet::new(), "");
            (a.len(), b.len())
        };
        assert_eq!(sizes(20, 20), (5, 3));
        assert_eq!(sizes(20, 1), (7, 1));
        assert_eq!(sizes(20, 0), (8, 0));
        assert_eq!(sizes(2, 20), (2, 6));
        assert_eq!(sizes(0, 20), (0, 8));
    }
}
