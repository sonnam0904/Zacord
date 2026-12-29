// SPDX-License-Identifier: GPL-3.0-or-later
//
// MediaPicker — bảng chọn kiểu Discord nổi phía trên ô nhập, 3 tab:
//   Ảnh động  kho GIF của kênh (thịnh hành / chủ đề / tìm kiếm)      → PickerEvent::Gif
//   Sticker   kho sticker của kênh (thường dùng / theo bộ / tìm kiếm) → PickerEvent::Sticker
//   Emoji     toàn bộ emoji Unicode theo nhóm + tìm theo tên (tiếng Anh) → PickerEvent::Emoji
// MessageView sở hữu entity này, vẽ nó trong khu chat và xử lý các sự kiện (chèn emoji / gửi).
// "Thường dùng" (emoji, sticker Zalo) lưu trong settings; sticker Lotus / Telegram do máy chủ của kênh giữ.

use std::collections::HashMap;
use std::ops::Range;
use std::time::Duration;

use gpui::{
    AnyElement, App, Context, Div, Entity, EventEmitter, FontWeight, KeyDownEvent, MouseButton, ScrollStrategy,
    SharedString, Stateful, UniformListScrollHandle, Window, div, prelude::*, px, rgb, uniform_list,
};
use serde_json::{Value, json};

use crate::bridge::{GifInfo, StickerInfo, StickerPack, ZcaClient, jstr};
use crate::settings;
use crate::theme;
use crate::ui::emoji_data::GROUPS;
use crate::ui::text_input::{InputEvent, NavKey, TextInput};
use crate::ui::{self, emoji, icons, images, sticker_anim};

pub const PICKER_W: f32 = 424.0;
pub const PICKER_H: f32 = 470.0;
const RAIL_W: f32 = 44.0;
const EMOJI_COLS: usize = 9;
const EMOJI_CELL: f32 = 40.0;
const STICKER_CELL: f32 = 90.0;
const GIF_COL_W: f32 = 194.0;
const MAX_RECENT: usize = 27;
const MAX_PACKS: usize = 80;
/// Glyph đại diện từng nhóm emoji trên rail (cùng thứ tự với `emoji_data::GROUPS`).
const GROUP_GLYPHS: [&str; 9] = ["😀", "👋", "🐻", "🍔", "🚗", "⚽", "💡", "💟", "🏁"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PickerTab {
    Gif,
    Sticker,
    Emoji,
}

#[derive(Clone, Debug)]
pub enum PickerEvent {
    /// Chèn emoji vào ô nhập (bảng vẫn mở để chọn tiếp).
    Emoji(String),
    Sticker(StickerInfo),
    Gif(GifInfo),
    Close,
}

type EmojiItem = (&'static str, &'static str);

enum EmojiRow {
    Header(SharedString),
    Emojis(Vec<EmojiItem>),
}

pub struct MediaPicker {
    client: ZcaClient,
    tab: PickerTab,
    search: Entity<TextInput>,
    search_gen: u64,

    // Emoji
    emoji_rows: Vec<EmojiRow>,
    /// Chỉ số dòng tiêu đề của từng nhóm (để rail cuộn tới): [0] = "Thường dùng" nếu có.
    emoji_anchors: Vec<usize>,
    emoji_scroll: UniformListScrollHandle,
    recent_emojis: Vec<String>,
    hovered_emoji: Option<EmojiItem>,

    // Sticker
    packs: Vec<StickerPack>,
    packs_loading: bool,
    packs_loaded: bool,
    packs_error: Option<String>,
    /// None = "Thường dùng".
    selected_pack: Option<String>,
    pack_stickers: HashMap<String, Vec<StickerInfo>>,
    sticker_results: Option<Vec<StickerInfo>>,
    recent_stickers: Vec<StickerInfo>,
    /// Sticker đang trỏ chuột — chỉ nó chạy hoạt ảnh (vẽ cả bộ cùng lúc tốn hàng trăm MB).
    hovered_sticker: Option<String>,

    // GIF
    topics: Vec<(String, String, String)>,
    topics_loaded: bool,
    /// None = trang chủ (ô chủ đề); Some(nhãn) = đang xem kết quả.
    gif_view: Option<SharedString>,
    gifs: Vec<GifInfo>,
    loading: bool,
    /// Tìm GIF theo từ khoá: kết quả tìm thật (chậm) vẫn đang chờ — đang hiện kết quả tra nhanh.
    gif_more: bool,
    /// Đã chờ quá 4s (máy chủ chậm) → đổi dòng trạng thái.
    gif_slow: bool,
    /// Lỗi lần tải GIF gần nhất (hiện kèm nút "Thử lại").
    gif_error: Option<String>,
    /// Từ khoá của lần tải GIF gần nhất (rỗng = thịnh hành) — cho nút "Thử lại".
    gif_keyword: String,
}

impl EventEmitter<PickerEvent> for MediaPicker {}

fn find_emoji(e: &str) -> Option<EmojiItem> {
    GROUPS.iter().flat_map(|(_, items)| items.iter()).find(|entry| entry.0 == e).map(|entry| (entry.0, entry.1))
}

fn load_recent_stickers() -> Vec<StickerInfo> {
    settings::get("recentStickers")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .map(|o| StickerInfo {
            id: jstr(o, "id"),
            cate_id: jstr(o, "cateId"),
            r#type: jstr(o, "type"),
            url: jstr(o, "url"),
            sprite_url: jstr(o, "sprite"),
            frame_ms: o.get("frameMs").and_then(Value::as_u64).unwrap_or(0) as u32,
            ..Default::default()
        })
        .filter(|s| !s.id.is_empty())
        .collect()
}

impl MediaPicker {
    pub fn new(client: ZcaClient, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| TextInput::new("Tìm emoji", cx));
        cx.subscribe(&search, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Changed => this.on_search_changed(cx),
            InputEvent::Nav(NavKey::Escape) => cx.emit(PickerEvent::Close),
            _ => {}
        })
        .detach();
        // Danh sách lưu trên máy là sticker Zalo — kênh khác không gửi được.
        let recent_stickers = if client.is_zalo() { load_recent_stickers() } else { Vec::new() };
        let mut this = Self {
            client,
            tab: PickerTab::Emoji,
            search,
            search_gen: 0,
            emoji_rows: Vec::new(),
            emoji_anchors: Vec::new(),
            emoji_scroll: UniformListScrollHandle::new(),
            recent_emojis: settings::get_string_list("recentEmojis"),
            hovered_emoji: None,
            packs: Vec::new(),
            packs_loading: false,
            packs_loaded: false,
            packs_error: None,
            selected_pack: None,
            pack_stickers: HashMap::new(),
            sticker_results: None,
            recent_stickers,
            hovered_sticker: None,
            topics: Vec::new(),
            topics_loaded: false,
            gif_view: None,
            gifs: Vec::new(),
            loading: false,
            gif_more: false,
            gif_slow: false,
            gif_error: None,
            gif_keyword: String::new(),
        };
        this.rebuild_emoji_rows("");
        this
    }

    pub fn tab(&self) -> PickerTab {
        self.tab
    }

    pub fn search_focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        gpui::Focusable::focus_handle(self.search.read(cx), cx)
    }

    /// Chuyển tab: xoá ô tìm, nạp dữ liệu của tab (lần đầu).
    pub fn set_tab(&mut self, tab: PickerTab, cx: &mut Context<Self>) {
        self.tab = tab;
        self.search_gen += 1;
        self.loading = false;
        self.gif_more = false;
        let placeholder = match tab {
            PickerTab::Gif => "Tìm ảnh động",
            PickerTab::Sticker => "Tìm sticker phù hợp nhất",
            PickerTab::Emoji => "Tìm emoji (tên tiếng Anh, vd: heart, smile)",
        };
        self.search.update(cx, |input, cx| {
            input.set_text("", cx);
            input.set_placeholder(placeholder, cx);
        });
        self.sticker_results = None;
        self.gif_view = None;
        self.hovered_emoji = None;
        match tab {
            PickerTab::Emoji => self.rebuild_emoji_rows(""),
            PickerTab::Sticker => self.load_packs(cx),
            PickerTab::Gif => self.load_topics(cx),
        }
        cx.notify();
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).text().trim().to_string()
    }

    fn on_search_changed(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        self.search_gen += 1;
        let generation = self.search_gen;
        match self.tab {
            PickerTab::Emoji => {
                self.rebuild_emoji_rows(&query);
                self.emoji_scroll.scroll_to_item(0, ScrollStrategy::Top);
            }
            PickerTab::Sticker if query.is_empty() => {
                self.sticker_results = None;
                self.loading = false;
                self.gif_more = false;
            }
            PickerTab::Gif if query.is_empty() => {
                self.gif_view = None;
                self.loading = false;
                self.gif_more = false;
            }
            // Gõ xong ~0.4s mới gọi mạng.
            PickerTab::Sticker | PickerTab::Gif => {
                ui::after(cx, Duration::from_millis(400), move |this, cx| {
                    if this.search_gen == generation {
                        this.run_search(query, cx);
                    }
                });
            }
        }
        cx.notify();
    }

    fn run_search(&mut self, query: String, cx: &mut Context<Self>) {
        let generation = self.search_gen;
        let client = self.client.clone();
        self.loading = true;
        cx.notify();
        match self.tab {
            PickerTab::Sticker => ui::api(cx, move || client.search_stickers(&query), move |this, result, cx| {
                if this.search_gen == generation {
                    this.loading = false;
                    this.sticker_results = Some(result.unwrap_or_default());
                    cx.notify();
                }
            }),
            PickerTab::Gif => self.load_gifs(query.clone(), query, cx),
            PickerTab::Emoji => {}
        }
    }

    // ---- emoji -----------------------------------------------------------------------------

    fn rebuild_emoji_rows(&mut self, query: &str) {
        let mut rows = Vec::new();
        let mut anchors = Vec::new();
        let push_group = |title: &str, items: Vec<EmojiItem>, rows: &mut Vec<EmojiRow>| {
            rows.push(EmojiRow::Header(SharedString::from(title.to_string())));
            rows.extend(items.chunks(EMOJI_COLS).map(|chunk| EmojiRow::Emojis(chunk.to_vec())));
        };
        if query.is_empty() {
            let recent: Vec<EmojiItem> = self.recent_emojis.iter().filter_map(|e| find_emoji(e)).collect();
            anchors.push(0);
            if !recent.is_empty() {
                push_group("Thường được sử dụng", recent, &mut rows);
            }
            for (title, items) in GROUPS {
                anchors.push(rows.len());
                push_group(title, items.iter().map(|entry| (entry.0, entry.1)).collect(), &mut rows);
            }
        } else {
            let needle = query.to_lowercase();
            let found: Vec<EmojiItem> = GROUPS
                .iter()
                .flat_map(|(_, items)| items.iter())
                .filter(|entry| entry.1.contains(&needle) || entry.0 == query)
                .map(|entry| (entry.0, entry.1))
                .collect();
            if found.is_empty() {
                rows.push(EmojiRow::Header("Không tìm thấy emoji nào.".into()));
            } else {
                push_group("Kết quả", found, &mut rows);
            }
        }
        self.emoji_rows = rows;
        self.emoji_anchors = anchors;
    }

    fn pick_emoji(&mut self, emoji: &'static str, cx: &mut Context<Self>) {
        self.recent_emojis.retain(|e| e != emoji);
        self.recent_emojis.insert(0, emoji.to_string());
        self.recent_emojis.truncate(MAX_RECENT);
        settings::set_string_list("recentEmojis", self.recent_emojis.iter().cloned());
        cx.emit(PickerEvent::Emoji(emoji.to_string()));
    }

    fn render_emoji_row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        match &self.emoji_rows[ix] {
            EmojiRow::Header(title) => div()
                .h(px(EMOJI_CELL))
                .flex()
                .items_end()
                .pb(px(6.))
                .pl(px(4.))
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT_MUTED))
                .child(title.clone())
                .into_any_element(),
            EmojiRow::Emojis(items) => div()
                .h(px(EMOJI_CELL))
                .flex()
                .children(items.iter().enumerate().map(|(col, &(emoji, name))| {
                    div()
                        .id(("emoji", ix * EMOJI_COLS + col))
                        .size(px(EMOJI_CELL))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(theme::BG_SELECTED)))
                        .child(emoji::emoji(emoji, 28.0))
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered {
                                this.hovered_emoji = Some((emoji, name));
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| this.pick_emoji(emoji, cx)))
                }))
                .into_any_element(),
        }
    }

    fn render_emoji_tab(&self, cx: &mut Context<Self>) -> Div {
        let searching = self.emoji_anchors.is_empty();
        let rail = Self::rail().when(!searching, |rail| {
            let has_recent = self.emoji_anchors.get(1).copied().unwrap_or(0) > 0;
            rail.when(has_recent, |rail| {
                rail.child(
                    Self::rail_button("emoji-rail-recent", false)
                        .child(icons::icon("clock", 20.0, theme::TEXT_MUTED))
                        .tooltip(ui::tip("Thường được sử dụng"))
                        .on_click(cx.listener(|this, _, _, _| {
                            this.emoji_scroll.scroll_to_item_strict(0, ScrollStrategy::Top)
                        })),
                )
            })
            .children(GROUPS.iter().enumerate().map(|(g, (title, _))| {
                Self::rail_button(("emoji-rail", g), false)
                    .child(emoji::emoji(GROUP_GLYPHS[g.min(GROUP_GLYPHS.len() - 1)], 22.0))
                    .tooltip(ui::tip(*title))
                    .on_click(cx.listener(move |this, _, _, _| {
                        if let Some(&row) = this.emoji_anchors.get(g + 1) {
                            this.emoji_scroll.scroll_to_item_strict(row, ScrollStrategy::Top);
                        }
                    }))
            }))
        });
        let footer = self.hovered_emoji.or_else(|| self.recent_emojis.first().and_then(|e| find_emoji(e)));
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div().flex_1().min_h_0().flex().child(rail).child(
                    uniform_list(
                        "emoji-rows",
                        self.emoji_rows.len(),
                        cx.processor(|this, range: Range<usize>, _, cx| {
                            range.map(|ix| this.render_emoji_row(ix, cx)).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.emoji_scroll)
                    .flex_1()
                    .h_full()
                    .px(px(8.)),
                ),
            )
            .child(
                div()
                    .flex_none()
                    .h(px(44.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .bg(rgb(theme::BG_PANEL))
                    .when_some(footer, |d, (emoji, name)| {
                        d.child(emoji::emoji(emoji, 26.0)).child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(theme::TEXT_BRIGHT))
                                .child(format!(":{}:", name.replace(' ', "_"))),
                        )
                    }),
            )
    }

    // ---- sticker ---------------------------------------------------------------------------

    fn load_packs(&mut self, cx: &mut Context<Self>) {
        if self.packs_loaded {
            // Mở lại tab: ưu tiên "Thường dùng" nếu có, không thì giữ bộ đang xem.
            if self.selected_pack.is_none() && self.recent_stickers.is_empty() {
                if let Some(first) = self.packs.first().map(|p| p.id.clone()) {
                    self.select_pack(Some(first), cx);
                }
            }
            return;
        }
        if self.packs_loading {
            return;
        }
        self.packs_loading = true;
        self.packs_error = None;
        let client = self.client.clone();
        let load = move || {
            let recent = if client.is_mtproto() { client.recent_stickers().ok() } else { None };
            (client.sticker_packs(), recent)
        };
        ui::api(cx, load, |this, (result, recent), cx| {
            this.packs_loading = false;
            if let Some(recent) = recent {
                this.recent_stickers = recent;
            }
            if let Err(e) = &result {
                this.packs_error = Some(format!("Không tải được bộ sticker: {}", e.message));
            }
            if let Ok(mut packs) = result {
                packs.truncate(MAX_PACKS);
                this.packs = packs;
                this.packs_loaded = true;
                if this.recent_stickers.is_empty() {
                    if let Some(first) = this.packs.first().map(|p| p.id.clone()) {
                        this.select_pack(Some(first), cx);
                    }
                }
            }
            cx.notify();
        });
    }

    fn select_pack(&mut self, pack: Option<String>, cx: &mut Context<Self>) {
        self.selected_pack = pack.clone();
        self.sticker_results = None;
        self.packs_error = None;
        cx.notify();
        let Some(id) = pack else {
            return;
        };
        if self.pack_stickers.contains_key(&id) {
            return;
        }
        let client = self.client.clone();
        let cate = id.clone();
        ui::api(cx, move || client.sticker_pack(&cate), move |this, result, cx| {
            match result {
                Ok(stickers) => {
                    this.pack_stickers.insert(id, stickers);
                }
                Err(e) if this.selected_pack.as_ref() == Some(&id) => this.packs_error = Some(format!("Không tải được bộ này: {}", e.message)),
                Err(_) => {}
            }
            cx.notify();
        });
    }

    fn pick_sticker(&mut self, sticker: StickerInfo, cx: &mut Context<Self>) {
        self.recent_stickers.retain(|s| s.id != sticker.id);
        self.recent_stickers.insert(0, sticker.clone());
        self.recent_stickers.truncate(MAX_RECENT);
        if self.client.is_mtproto() {
            cx.emit(PickerEvent::Sticker(sticker));
            return;
        }
        settings::set(
            "recentStickers",
            Value::Array(
                self.recent_stickers
                    .iter()
                    .map(|s| {
                        json!({
                            "id": s.id, "cateId": s.cate_id, "type": s.r#type, "url": s.url,
                            "sprite": s.sprite_url, "frameMs": s.frame_ms,
                        })
                    })
                    .collect(),
            ),
        );
        cx.emit(PickerEvent::Sticker(sticker));
    }

    fn render_sticker_tab(&self, cx: &mut Context<Self>) -> Div {
        let searching = self.sticker_results.is_some() || self.loading;
        let (title, stickers): (SharedString, Vec<StickerInfo>) = if let Some(results) = &self.sticker_results {
            ("Kết quả".into(), results.clone())
        } else if let Some(id) = &self.selected_pack {
            let name = self.packs.iter().find(|p| &p.id == id).map(|p| p.name.clone()).unwrap_or_default();
            (name.into(), self.pack_stickers.get(id).cloned().unwrap_or_default())
        } else {
            ("Thường được sử dụng".into(), self.recent_stickers.clone())
        };
        let pending = self.loading
            || self.packs_loading
            || self.selected_pack.as_ref().is_some_and(|id| self.packs_error.is_none() && !self.pack_stickers.contains_key(id));
        let note: Option<SharedString> = if !stickers.is_empty() {
            None
        } else if pending && self.sticker_results.is_none() {
            Some("Đang tải…".into())
        } else if self.sticker_results.is_some() {
            Some("Không tìm thấy sticker nào.".into())
        } else if let Some(error) = self.packs_error.as_ref().filter(|_| self.sticker_results.is_none()) {
            Some(error.clone().into())
        } else if self.selected_pack.is_none() {
            Some("Chưa có sticker thường dùng — chọn một bộ ở cột bên trái.".into())
        } else {
            Some("Bộ sticker này trống.".into())
        };

        let rail = Self::rail()
            .child(
                Self::rail_button("sticker-rail-recent", !searching && self.selected_pack.is_none())
                    .child(icons::icon("clock", 20.0, theme::TEXT_MUTED))
                    .tooltip(ui::tip("Thường được sử dụng"))
                    .on_click(cx.listener(|this, _, _, cx| this.select_pack(None, cx))),
            )
            .children(self.packs.iter().enumerate().map(|(ix, pack)| {
                let id = pack.id.clone();
                let selected = !searching && self.selected_pack.as_deref() == Some(pack.id.as_str());
                Self::rail_button(("sticker-rail", ix), selected)
                    .map(|d| match pack.icon.is_empty() {
                        false => d.child(images::contain(&pack.icon, 28.0, 28.0, cx)),
                        // Bộ không có ảnh đại diện → chữ cái đầu của tên.
                        true => d
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(pack.name.trim().chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into())),
                    })
                    .tooltip(ui::tip(pack.name.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_pack(Some(id.clone()), cx)))
            }));

        let grid = div()
            .id("sticker-grid")
            .flex_1()
            .h_full()
            .min_w_0()
            .overflow_y_scroll()
            .px(px(8.))
            .pb(px(8.))
            .child(Self::section_title(title))
            .when_some(note, |d, note| d.child(Self::note(note)))
            .child(div().flex().flex_wrap().children(stickers.into_iter().enumerate().map(|(ix, sticker)| {
                let mut shown = sticker.clone();
                if !shown.url.is_empty() && self.hovered_sticker.as_ref() != Some(&sticker.id) {
                    shown.anim_url.clear();
                }
                let image = sticker_anim::sticker(("sticker-img", ix), &shown, STICKER_CELL - 12.0, cx);
                let hover_id = (!sticker.anim_url.is_empty()).then(|| sticker.id.clone());
                div()
                    .id(("sticker", ix))
                    .size(px(STICKER_CELL))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme::BG_SELECTED)))
                    .child(image)
                    .when_some(hover_id, |d, id| {
                        d.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered {
                                this.hovered_sticker = Some(id.clone());
                            } else if this.hovered_sticker.as_ref() == Some(&id) {
                                this.hovered_sticker = None;
                            }
                            cx.notify();
                        }))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_sticker(sticker.clone(), cx)))
            })));
        div().flex_1().min_h_0().flex().child(rail).child(grid)
    }

    // ---- GIF -------------------------------------------------------------------------------

    fn load_topics(&mut self, cx: &mut Context<Self>) {
        if self.topics_loaded {
            return;
        }
        self.topics_loaded = true;
        let client = self.client.clone();
        ui::api(cx, move || client.gif_topics(), |this, result, cx| {
            match result {
                Ok(topics) => this.topics = topics,
                Err(_) => this.topics_loaded = false,
            }
            cx.notify();
        });
    }

    /// Nạp GIF theo `keyword` (rỗng = thịnh hành) và hiện dưới nhãn `label`.
    fn load_gifs(&mut self, label: String, keyword: String, cx: &mut Context<Self>) {
        self.search_gen += 1;
        let generation = self.search_gen;
        self.gif_view = Some(label.into());
        self.gifs.clear();
        self.gif_more = false;
        self.gif_slow = false;
        self.gif_error = None;
        self.gif_keyword = keyword.clone();
        // Đã tìm từ khoá này trong phiên → hiện ngay.
        if !keyword.is_empty() {
            if let Some(cached) = self.client.cached_gifs(&keyword) {
                self.loading = false;
                self.gif_more = false;
                self.gifs = cached;
                cx.notify();
                return;
            }
        }
        self.loading = true;
        cx.notify();
        if keyword.is_empty() {
            let client = self.client.clone();
            ui::api(cx, move || client.gifs(""), move |this, result, cx| {
                if this.search_gen == generation {
                    this.loading = false;
                    match result {
                        Ok(list) => this.gifs = list,
                        Err(e) => this.gif_error = Some(format!("Không tải được ảnh động: {e}")),
                    }
                    cx.notify();
                }
            });
            return;
        }
        // Tìm theo từ khoá. Máy chủ Zalo đôi lúc phản hồi rất chậm (~30s) → sau 4s đổi dòng trạng thái
        // để người dùng biết vẫn đang chờ; lỗi → báo lỗi + nút thử lại (không nói "không tìm thấy").
        self.gif_more = true;
        self.gif_error = None;
        ui::after(cx, Duration::from_secs(4), move |this, cx| {
            if this.search_gen == generation && this.loading {
                this.gif_slow = true;
                cx.notify();
            }
        });
        let client = self.client.clone();
        ui::api(cx, move || client.gifs(&keyword), move |this, result, cx| {
            if this.search_gen == generation {
                this.loading = false;
                this.gif_more = false;
                this.gif_slow = false;
                match result {
                    Ok(list) => this.gifs = list,
                    Err(e) => this.gif_error = Some(format!("Không tải được ảnh động: {e}")),
                }
                cx.notify();
            }
        });
    }

    fn gif_tile(id: impl Into<gpui::ElementId>, label: SharedString, background: AnyElement) -> Stateful<Div> {
        div()
            .id(id)
            .relative()
            .w(px(GIF_COL_W))
            .h(px(104.))
            .flex_none()
            .rounded(px(6.))
            .overflow_hidden()
            .bg(rgb(theme::BLURPLE_DARK))
            .cursor_pointer()
            .child(background)
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(px(8.))
                    .bg(theme::alpha(0x000000, 0.45))
                    .hover(|s| s.bg(theme::alpha(0x000000, 0.25)))
                    .text_color(rgb(theme::WHITE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(15.))
                    .child(label),
            )
    }

    fn render_gif_tab(&self, cx: &mut Context<Self>) -> Div {
        let body = div().id("gif-scroll").flex_1().min_h_0().overflow_y_scroll().px(px(12.)).pb(px(12.));
        let Some(label) = self.gif_view.clone() else {
            // Trang chủ: ô "thịnh hành" + các chủ đề gợi ý của Zalo.
            let topics = self.topics.clone();
            return div().flex_1().min_h_0().flex().flex_col().child(
                body.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(8.))
                        .child(
                            Self::gif_tile("gif-trending", "Đang thịnh hành".into(), div().into_any_element())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.load_gifs("Đang thịnh hành".into(), String::new(), cx)
                                })),
                        )
                        .children(topics.into_iter().enumerate().map(|(ix, (name, keyword, icon))| {
                            let background = div()
                                .absolute()
                                .inset_0()
                                .child(images::cover(&icon, GIF_COL_W, 104.0, 6.0, cx))
                                .into_any_element();
                            let label = name.clone();
                            Self::gif_tile(("gif-topic", ix), name.into(), background)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.load_gifs(label.clone(), keyword.clone(), cx)
                                }))
                        })),
                ),
            );
        };

        // Kết quả: 2 cột kiểu masonry (ảnh xem trước tĩnh; ảnh động được gửi đi khi bấm).
        let mut columns: [(f32, Vec<AnyElement>); 2] = [(0.0, Vec::new()), (0.0, Vec::new())];
        for (ix, gif) in self.gifs.iter().enumerate() {
            let ratio = if gif.width > 0 && gif.height > 0 { gif.height as f32 / gif.width as f32 } else { 0.75 };
            let height = (GIF_COL_W * ratio).clamp(70.0, 300.0).round();
            let column = if columns[0].0 <= columns[1].0 { 0 } else { 1 };
            let picked = gif.clone();
            let thumb = if gif.preview.is_empty() { &gif.url } else { &gif.preview };
            columns[column].0 += height + 8.0;
            columns[column].1.push(
                div()
                    .id(("gif", ix))
                    .w(px(GIF_COL_W))
                    .h(px(height))
                    .flex_none()
                    .rounded(px(6.))
                    .overflow_hidden()
                    .cursor_pointer()
                    .border_2()
                    .border_color(rgb(theme::BG_SIDEBAR))
                    .hover(|s| s.border_color(rgb(theme::BLURPLE)))
                    .child(images::cover(thumb, GIF_COL_W - 4.0, height - 4.0, 4.0, cx))
                    .on_click(cx.listener(move |_, _, _, cx| cx.emit(PickerEvent::Gif(picked.clone()))))
                    .into_any_element(),
            );
        }
        let note: Option<SharedString> = if self.loading && self.gif_slow {
            Some("Máy chủ đang phản hồi chậm, vẫn đang tìm… (có thể mất tới ~30 giây)".into())
        } else if self.loading {
            Some("Đang tải…".into())
        } else if let Some(err) = &self.gif_error {
            Some(err.clone().into())
        } else if self.gifs.is_empty() {
            Some("Không tìm thấy ảnh động nào.".into())
        } else {
            None
        };
        let retry = (!self.loading && self.gif_error.is_some()).then(|| self.gif_view.clone());
        let retry_keyword = self.gif_keyword.clone();
        let searching = !self.query(cx).is_empty();
        let [left, right] = columns;
        div().flex_1().min_h_0().flex().flex_col().child(
            body.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    // Từ ô chủ đề vào → có nút quay lại; đang gõ tìm thì xoá chữ là về trang chủ.
                    .when(!searching, |d| {
                        d.child(
                            div()
                                .id("gif-back")
                                .size(px(26.))
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                                .child(icons::icon("chevron-left", 18.0, theme::TEXT_MUTED))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.search_gen += 1;
                                    this.loading = false;
                                    this.gif_more = false;
                                    this.gif_view = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(Self::section_title(label)),
            )
            .when_some(note, |d, note| d.child(Self::note(note)))
            // Lỗi tải → nút thử lại (bỏ cache phiên không cần: lỗi không được lưu).
            .when_some(retry.flatten(), |d, label| {
                let keyword = retry_keyword.clone();
                d.child(div().px(px(8.)).child(ui::secondary_button("gif-retry", "Thử lại").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.load_gifs(label.to_string(), keyword.clone(), cx)
                    },
                ))))
            })
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .child(div().flex().flex_col().gap(px(8.)).children(left.1))
                    .child(div().flex().flex_col().gap(px(8.)).children(right.1)),
            ),
        )
    }

    // ---- khung chung -----------------------------------------------------------------------

    fn rail() -> Stateful<Div> {
        div()
            .id("picker-rail")
            .w(px(RAIL_W))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(4.))
            .py(px(6.))
            .overflow_y_scroll()
            .bg(rgb(theme::BG_PANEL))
    }

    fn rail_button(id: impl Into<gpui::ElementId>, selected: bool) -> Stateful<Div> {
        div()
            .id(id)
            .size(px(34.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .cursor_pointer()
            .when(selected, |d| d.bg(rgb(theme::BG_SELECTED)))
            .hover(|s| s.bg(rgb(theme::BG_SELECTED)))
    }

    fn section_title(text: impl Into<SharedString>) -> Div {
        div()
            .py(px(8.))
            .pl(px(4.))
            .truncate()
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(theme::TEXT_MUTED))
            .child(text.into())
    }

    fn note(text: impl Into<SharedString>) -> Div {
        div().p(px(12.)).text_color(rgb(theme::TEXT_DIM)).child(text.into())
    }

    fn tab_button(&self, id: &'static str, label: &'static str, tab: PickerTab, cx: &mut Context<Self>) -> Stateful<Div> {
        let active = self.tab == tab;
        div()
            .id(id)
            .px(px(10.))
            .py(px(4.))
            .rounded(px(6.))
            .cursor_pointer()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(if active { theme::TEXT_BRIGHT } else { theme::TEXT_MUTED }))
            .when(active, |d| d.bg(rgb(theme::BG_SELECTED)))
            .hover(|s| s.bg(rgb(theme::BG_HOVER)).text_color(rgb(theme::TEXT_BRIGHT)))
            .child(label)
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.tab != tab {
                    this.set_tab(tab, cx);
                }
                let handle = this.search_focus_handle(cx);
                window.focus(&handle, cx);
            }))
    }
}

impl Render for MediaPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.tab {
            PickerTab::Gif => self.render_gif_tab(cx),
            PickerTab::Sticker => self.render_sticker_tab(cx),
            PickerTab::Emoji => self.render_emoji_tab(cx),
        };
        div()
            .id("media-picker")
            .w(px(PICKER_W))
            .h(px(PICKER_H))
            .flex()
            .flex_col()
            .bg(rgb(theme::BG_SIDEBAR))
            .border_1()
            .border_color(rgb(theme::BORDER))
            .rounded(px(8.))
            .shadow_lg()
            .overflow_hidden()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|_, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    cx.emit(PickerEvent::Close);
                }
            }))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap(px(6.))
                    .px(px(12.))
                    .pt(px(12.))
                    .child(self.tab_button("picker-tab-gif", "Ảnh động", PickerTab::Gif, cx))
                    .child(self.tab_button("picker-tab-sticker", "Sticker", PickerTab::Sticker, cx))
                    .child(self.tab_button("picker-tab-emoji", "Emoji", PickerTab::Emoji, cx)),
            )
            .child(
                div().flex_none().px(px(12.)).py(px(10.)).child(
                    ui::input_box(&self.search)
                        .gap(px(8.))
                        .child(icons::icon("search", 16.0, theme::TEXT_DIM)),
                ),
            )
            .child(body)
    }
}
