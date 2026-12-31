// SPDX-License-Identifier: GPL-3.0-or-later
//
// MainWindow — cửa sổ chính Zacord: guild rail + sidebar hội thoại + khu chat + sidebar thông tin
// (layout kiểu Discord). Nối mọi sự kiện: chọn hội thoại, realtime SSE, ghim, dialog modal…
//
// Các tài khoản (kênh chat) chạy SONG SONG: Zalo (zca-server), Lotus Chat (locord-server) và Telegram
// (telecord-server). Mỗi tài khoản có bộ client + danh sách hội thoại + khu chat + sidebar phải + ô tìm kiếm
// + hộp thư riêng. Các trường `client`, `conv_list`, `chat`… của MainWindow luôn là tài khoản ĐANG DÙNG; các
// tài khoản còn lại nằm ở `others`. Bấm icon trên rail → `switch_account` hoán đổi bộ đang dùng với bộ của
// tài khoản được chọn. Sự kiện / callback bất đồng bộ của một tài khoản luôn chạy qua `with_account` để áp
// vào đúng bộ của nó dù tài khoản đó đang ẩn.
//
// Chia đôi màn hình: hai khung cạnh nhau, mỗi khung một tài khoản (`split_panes`). Bấm vào kênh thứ ba trên
// rail → kênh đó thế chỗ kênh của khung ĐANG DÙNG; khung kia giữ nguyên. Kéo icon kênh trên rail thả vào một
// khung → GHIM kênh vào bên đó (`split_pins`): từ đó kênh chỉ hiện ở đúng bên đã ghim. Nhiều kênh ghim chung một bên
// thì thay phiên nhau ở đó; không còn kênh nào cho bên kia → bên kia để trống (`split_empty`).
//
// Bố cục:  [rail 72] [sidebar ↔] | [ header trải full ]
//                                | [ chat      ↔ info ]

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use gpui::{
    Animation, AnimationExt, ElementId,
    AnyElement, AnyView, App, Context, CursorStyle, Decorations, DragMoveEvent, EmptyView, Entity, EntityId, EventEmitter,
    FocusHandle, Focusable, FontWeight, Image, ImageFormat, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit,
    Render, ResizeEdge, SharedString, Subscription, Tiling, Window, anchored, deferred, div, img, prelude::*, px, rgb,
};
use serde_json::Value;

use crate::bridge::{AccountKind, FriendSource, Message, ServerEvent, ThreadType, ZcaClient, jstr};
use crate::settings;
use crate::theme;
use crate::ui::FlyTarget;
use crate::ui::audio_player::{self, AudioPlayer};
use crate::ui::chat_folders::{FolderEdit, FolderEditor};
use crate::ui::contacts::ContactsDialog;
use crate::ui::create_group::CreateGroupDialog;
use crate::ui::conversation_list::{ConvListEvent, ConversationList};
use crate::ui::file_viewer::FileViewer;
use crate::ui::global_search::{GlobalSearch, GlobalSearchEvent};
use crate::ui::image_viewer::ImageViewer;
use crate::ui::info_panel::ConversationInfoPanel;
use crate::ui::login::{LoggedIn, LoginDialog};
use crate::ui::message_view::MessageView;
use crate::ui::settings_dialog::SettingsDialog;
use crate::ui::user_profile::UserProfileDialog;
use crate::ui::{self, AppEvent, ModalHost, icons, images};

const RAIL_W: f32 = 72.0;
const HANDLE_W: f32 = 4.0;
/// Cỡ logo dịch vụ ở góc avatar tài khoản trên rail (khớp ảnh `*-badge-22/44.png`).
const BADGE_LOGO: f32 = 22.0;
/// Khung chat cần tối thiểu chừng này px; không đủ chỗ cho cả sidebar phải → chế độ HẸP: ẩn sidebar
/// phải, nút "Thành viên" mở nó dạng popup nổi đè lên chat.
const MIN_CHAT_W: f32 = 480.0;
/// Chia đôi màn hình chỉ khi cửa sổ rộng tối thiểu chừng này (mỗi bên đủ chỗ cho danh sách + khung chat).
const SPLIT_MIN_W: f32 = 1100.0;
/// Chia đôi: bề rộng tối thiểu khung chat của mỗi bên (khi kéo vách).
const SPLIT_MIN_CHAT: f32 = 320.0;

/// Kéo vách ngăn sidebar trái / sidebar phải.
struct DragSidebar;
struct DragInfo;
/// Chia đôi màn hình: kéo vách danh sách | chat của khung 0 (trái) / 1 (phải).
struct DragSplitList(usize);
/// Chia đôi màn hình: kéo vách giữa hai khung.
struct DragSplitMid;
/// Kéo icon kênh chat từ rail vào một khung để ghim kênh vào bên đó.
struct DragChannel(AccountKind);

/// Icon kênh đi theo con trỏ khi kéo.
struct ChannelGhost(Arc<Image>);

impl Render for ChannelGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        // Lề bằng chỗ của icon trong ô rail → icon nằm ngay dưới con trỏ.
        div().pl(px((RAIL_W - 44.) / 2.)).pt(px(2.)).child(img(self.0.clone()).size(px(44.)).rounded(px(12.)).opacity(0.85))
    }
}

/// Bên được ghim (0 = trái, 1 = phải) của từng kênh khi chia đôi, theo `AccountKind::index`.
type SplitPins = [Option<usize>; 3];

struct ModalEntry {
    id: EntityId,
    view: AnyView,
    focus: FocusHandle,
    dismissable: bool,
    _subscription: Subscription,
}

/// Bộ thành phần của MỘT tài khoản (Zalo, Lotus Chat hoặc Telegram). Tài khoản đang dùng nằm trực tiếp trong
/// các trường cùng tên của `MainWindow`; các tài khoản khác nằm trong `MainWindow::others`.
struct AccountSlot {
    client: ZcaClient,
    conv_list: Entity<ConversationList>,
    chat: Entity<MessageView>,
    info_panel: Entity<ConversationInfoPanel>,
    search: Entity<GlobalSearch>,
    inbox: Entity<super::inbox_notifier::InboxNotifier>,
    info_panel_ready: bool,
    refresh_scheduled: bool,
    pin_timer_started: bool,
    auto_opened: bool,
    logged_in: bool,
    login_dialog: Option<gpui::WeakEntity<LoginDialog>>,
}

pub struct MainWindow {
    /// Các tài khoản KHÔNG đang dùng (xem `switch_account`).
    others: Vec<AccountSlot>,
    /// Tài khoản người dùng đang xem (khác `kind()` khi đang ở trong `with_account` của tài khoản ẩn).
    visible: AccountKind,
    /// Tài khoản đang hiện đã đăng nhập (realtime đang chạy).
    logged_in: bool,
    login_dialog: Option<gpui::WeakEntity<LoginDialog>>,
    client: ZcaClient,
    conv_list: Entity<ConversationList>,
    chat: Entity<MessageView>,
    info_panel: Entity<ConversationInfoPanel>, // sidebar phải
    search: Entity<GlobalSearch>,              // ô tìm kiếm trên thanh tiêu đề
    inbox: Entity<super::inbox_notifier::InboxNotifier>, // số + thông báo nhỏ của nút Hộp thư đến
    /// Hộp thư đến đang mở (chỉ cho phép MỘT popup dù bấm nút nhiều lần).
    inbox_dialog: Option<gpui::WeakEntity<super::inbox::InboxDialog>>,
    /// Ví QR đang mở (chỉ một popup).
    wallet_dialog: Option<gpui::WeakEntity<super::wallet::WalletDialog>>,
    clipboard_dialog: Option<gpui::WeakEntity<super::clipboard_manager::ClipboardManager>>,
    calendar_dialog: Option<gpui::WeakEntity<super::calendar::CalendarDialog>>,
    titlebar_drag: Rc<Cell<bool>>,             // đã nhấn chuột trên thanh tiêu đề (rê → kéo cửa sổ)
    player: Entity<AudioPlayer>,               // trình phát âm thanh toàn cục (thanh mini dưới header)
    info_panel_open: bool,                     // người dùng muốn sidebar phải mở? (nút "Thành viên")
    info_panel_ready: bool,                    // đã có hội thoại để hiển thị
    compact: bool,                             // khung hẹp (tính ở lần render gần nhất) → sidebar phải dạng popup
    info_overlay_open: bool,                   // popup sidebar phải đang mở (chỉ dùng ở chế độ hẹp)
    sidebar_w: f32,
    /// Chế độ chia đôi màn hình: hai kênh chat cạnh nhau (khi cả hai đã đăng nhập + cửa sổ đủ rộng).
    split: bool,
    /// Chia đôi: kênh của khung [trái, phải]. Kênh đang dùng luôn là một trong hai (xem `normalize_split`).
    split_panes: [AccountKind; 2],
    /// Chia đôi: kênh được ghim chỉ hiện ở đúng bên đã ghim. Hai kênh ghim cùng bên thì thay phiên nhau.
    split_pins: SplitPins,
    /// Người dùng đã tự chuyển kênh trong lần chạy này. Chưa thì hai khung luôn bám bố cục đã lưu (lúc khởi động các
    /// kênh đăng nhập xong lần lượt, khung tạm nhường chỗ rồi trở về đúng kênh).
    split_touched: bool,
    /// Khung còn lại để trống: mọi kênh khác đã đăng nhập đều ghim vào bên của kênh đang dùng.
    split_empty: bool,
    /// Lần vẽ gần nhất có đang chia đôi không (rail đánh dấu kênh của khung còn lại).
    split_shown: bool,
    /// Chia đôi: bề rộng danh sách hội thoại của khung [trái, phải] + tỉ lệ bề rộng khung trái (0..1).
    split_list_w: [f32; 2],
    split_ratio: f32,
    info_w: f32,
    modals: Vec<ModalEntry>,
    pending_focus: Option<FocusHandle>,
    /// Nội dung chọn từ Clipboard Manager, chờ chèn vào ô nhập tin ở lần vẽ tới.
    pending_paste: Option<String>,
    refresh_scheduled: bool, // debounce tải lại danh sách hội thoại
    pin_timer_started: bool,
    auto_opened: bool,
    /// Logo lớn của từng dịch vụ (khung mời đăng nhập), theo `AccountKind::index`.
    logo_icons: [Arc<Image>; 3],
    /// Logo dịch vụ nhỏ ở góc avatar tài khoản trên rail, vẽ sẵn đúng cỡ (thu nhỏ ảnh lớn lúc vẽ → mờ):
    /// `[Zalo, Lotus, Telegram][1x, 2x]`.
    badge_icons: [[Arc<Image>; 2]; 3],
    /// Logo dịch vụ cỡ ô rail (44px) khi chưa có avatar tài khoản: `[Zalo, Lotus, Telegram][1x, 2x]`.
    tile_icons: [[Arc<Image>; 2]; 3],
    /// Hệ số phóng của màn hình (đo lúc vẽ) → chọn bản logo 1x / 2x.
    scale_factor: f32,
    /// Menu chuột phải của một thư mục trên rail: (id thư mục, vị trí).
    rail_menu: Option<(String, gpui::Point<gpui::Pixels>)>,
    /// Menu chuột phải của icon kênh trên rail (ghim bên trái / phải).
    account_menu: Option<(AccountKind, gpui::Point<gpui::Pixels>)>,
    focus_handle: FocusHandle,
    /// Tăng mỗi lần khung cửa sổ đổi — chỉ lần đổi cuối cùng được ghi xuống settings.
    bounds_gen: u64,
    /// Khung các nút Hộp thư đến / Ví QR / Lịch (toạ độ cửa sổ, đo lúc vẽ) — đích của hiệu ứng FlyTo.
    fly_bounds: [Rc<Cell<Option<gpui::Bounds<gpui::Pixels>>>>; 3],
    /// Chỗ bấm chuột gần nhất (toạ độ cửa sổ) — điểm xuất phát của hiệu ứng FlyTo.
    last_click: Rc<Cell<gpui::Point<gpui::Pixels>>>,
    /// Hiệu ứng bay đang chạy: (điểm xuất phát, đích, lượt).
    fly: Option<(gpui::Point<gpui::Pixels>, FlyTarget, u64)>,
    /// Nút vừa nhận đồ bay tới + lượt (để nảy lên một lần).
    bump: Option<(FlyTarget, u64)>,
    fx_gen: u64,
    _subscriptions: Vec<Subscription>,
}

impl MainWindow {
    pub fn new(base_url: String, lotus_url: String, telegram_url: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.set_global(ModalHost(cx.weak_entity()));

        let mut subscriptions = Vec::new();
        let zalo = Self::build_account(ZcaClient::new(base_url), &mut subscriptions, cx);
        let others = vec![
            Self::build_account(ZcaClient::with_kind(AccountKind::Lotus, lotus_url), &mut subscriptions, cx),
            Self::build_account(ZcaClient::with_kind(AccountKind::Telegram, telegram_url), &mut subscriptions, cx),
        ];
        let AccountSlot { client, conv_list, chat, info_panel, search, inbox, .. } = zalo;

        let player = audio_player::init(cx);

        // Thông báo hệ thống chỉ hiện khi Zacord KHÔNG phải cửa sổ đang dùng → theo dõi focus cửa sổ.
        crate::desktop_notify::set_app_active(window.is_window_active());
        // Bấm vào thông báo hệ thống → đưa cửa sổ lên trước + mở đúng tab Hộp thư đến.
        if let Some(mut clicks) = crate::desktop_notify::take_click_receiver() {
            cx.spawn_in(window, async move |this, cx| {
                use futures::StreamExt;
                while let Some(tag) = clicks.next().await {
                    // Thông báo của kênh khác Zalo mang tiền tố "lotus:" / "telegram:" → chuyển sang tài khoản đó trước.
                    let (kind, tag) = match tag.split_once(':').and_then(|(slug, rest)| Some((AccountKind::from_slug(slug)?, rest))) {
                        Some((kind, rest)) => (kind, rest.to_string()),
                        None => (AccountKind::Zalo, tag),
                    };
                    let target = match tag.as_str() {
                        "mentions" => super::inbox_notifier::ToastTarget::Mentions,
                        "requests" => super::inbox_notifier::ToastTarget::Requests,
                        _ => super::inbox_notifier::ToastTarget::Unread,
                    };
                    let ok = this.update_in(cx, |this, window, cx| {
                        window.activate_window();
                        this.switch_account(kind, cx);
                        if this.logged_in {
                            this.open_inbox_at(Some(target), cx);
                        }
                    });
                    if ok.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }

        // Lota không nhận / không sửa được lịch hẹn Telegram → báo nhỏ ở danh sách đang xem.
        if let Some(mut notes) = crate::bridge::lota_mirror::take_report_receiver() {
            cx.spawn(async move |this, cx| {
                while let Some(note) = notes.next().await {
                    let shown = this.update(cx, |this: &mut Self, cx| this.conv_list.update(cx, |list, cx| list.show_toast(note, true, cx)));
                    if shown.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }

        subscriptions.extend([
            cx.observe_window_activation(window, |_, window, _| {
                crate::desktop_notify::set_app_active(window.is_window_active());
            }),
            // Di chuyển / đổi cỡ / phóng to cửa sổ → nhớ lại cho lần mở sau (gom các thay đổi liên tiếp).
            cx.observe_window_bounds(window, |this, window, cx| {
                this.bounds_gen += 1;
                let (generation, bounds, fullscreen) = (this.bounds_gen, window.window_bounds(), window.is_fullscreen());
                ui::after(cx, Duration::from_millis(400), move |this, _| {
                    if this.bounds_gen == generation {
                        crate::window_state::save(bounds, fullscreen);
                    }
                });
            }),
            // Tiến độ phát đổi → vẽ lại thanh mini + các thẻ âm thanh trong khung chat / popup.
            cx.observe(&player, |_, _, cx| cx.notify()),
        ]);

        let png = |bytes: &[u8]| Arc::new(Image::from_bytes(ImageFormat::Png, bytes.to_vec()));
        let this = MainWindow {
            others,
            visible: AccountKind::Zalo,
            logged_in: false,
            login_dialog: None,
            client,
            conv_list,
            chat,
            info_panel,
            search,
            inbox,
            inbox_dialog: None,
            fly_bounds: Default::default(),
            last_click: Rc::new(Cell::new(gpui::point(px(0.), px(0.)))),
            fly: None,
            bump: None,
            fx_gen: 0,
            wallet_dialog: None,
            clipboard_dialog: None,
            calendar_dialog: None,
            titlebar_drag: Rc::new(Cell::new(false)),
            player,
            info_panel_open: settings::get_bool("infoPanelOpen", true),
            info_panel_ready: false,
            compact: false,
            info_overlay_open: false,
            sidebar_w: settings::get_f32("sidebarWidth", 240.0).clamp(180.0, 600.0),
            split: settings::get_bool("splitView", false),
            split_panes: Self::load_split_panes(),
            split_pins: parse_pins(&settings::get_str("splitPins")),
            split_touched: false,
            split_empty: false,
            split_shown: false,
            split_list_w: [
                settings::get_f32("splitListW.zalo", 270.0).clamp(160.0, 600.0),
                settings::get_f32("splitListW.lotus", 270.0).clamp(160.0, 600.0),
            ],
            split_ratio: settings::get_f32("splitRatio", 0.5).clamp(0.2, 0.8),
            info_w: settings::get_f32("infoPanelWidth", 280.0).clamp(220.0, 520.0),
            modals: Vec::new(),
            pending_focus: None,
            pending_paste: None,
            refresh_scheduled: false,
            pin_timer_started: false,
            auto_opened: false,
            logo_icons: [
                png(include_bytes!("../../assets/zalo-logo.png")),
                png(include_bytes!("../../assets/lotus-chat-logo.png")),
                png(include_bytes!("../../assets/telegram-logo.png")),
            ],
            badge_icons: [
                [png(include_bytes!("../../assets/zalo-badge-22.png")), png(include_bytes!("../../assets/zalo-badge-44.png"))],
                [png(include_bytes!("../../assets/lotus-chat-badge-22.png")), png(include_bytes!("../../assets/lotus-chat-badge-44.png"))],
                [png(include_bytes!("../../assets/telegram-badge-22.png")), png(include_bytes!("../../assets/telegram-badge-44.png"))],
            ],
            tile_icons: [
                [png(include_bytes!("../../assets/zalo-tile-44.png")), png(include_bytes!("../../assets/zalo-tile-88.png"))],
                [png(include_bytes!("../../assets/lotus-chat-tile-44.png")), png(include_bytes!("../../assets/lotus-chat-tile-88.png"))],
                [png(include_bytes!("../../assets/telegram-tile-44.png")), png(include_bytes!("../../assets/telegram-tile-88.png"))],
            ],
            scale_factor: 1.0,
            rail_menu: None,
            account_menu: None,
            focus_handle: cx.focus_handle(),
            bounds_gen: 0,
            _subscriptions: subscriptions,
        };
        // Sau khi cửa sổ đã dựng: thử auto-login bằng phiên đã lưu. Zalo (tài khoản mặc định) chưa có
        // phiên → hiện QR; Lotus Chat / Telegram chưa có phiên → chờ người dùng bấm icon của nó trên rail.
        cx.defer(|cx| {
            if let Some(main) = cx.try_global::<ModalHost>().and_then(|h| h.0.upgrade()) {
                main.update(cx, |this, cx| {
                    this.restore_split_account();
                    for kind in AccountKind::ALL {
                        this.with_account(kind, cx, |this, cx| this.try_auto_login(kind == AccountKind::Zalo, cx));
                    }
                    // Dev: `ZACORD_ACCOUNT=lotus|telegram` mở sẵn tài khoản đó.
                    let wanted = std::env::var("ZACORD_ACCOUNT").ok().and_then(|v| AccountKind::from_slug(&v.to_lowercase()));
                    if let Some(kind) = wanted.filter(|k| *k != AccountKind::Zalo) {
                        this.switch_account(kind, cx);
                    }
                });
            }
        });
        this
    }

    // ---- tài khoản (Zalo / Lotus Chat) ---------------------------------------------------

    /// Hỏi lại trước khi đăng xuất tài khoản `kind`.
    fn confirm_logout(&mut self, kind: AccountKind, cx: &mut Context<Self>) {
        let name = self.account_list(kind).read(cx).account_identity().map(|(_, n)| n).unwrap_or_default();
        let who = if name.is_empty() { String::new() } else { format!(" “{name}”") };
        let dialog = cx.new(|cx| {
            super::message_dialogs::ConfirmDialog::new(
                format!("Đăng xuất {}", kind.service_name()),
                format!(
                    "Đăng xuất tài khoản {}{who} khỏi Zacord? Dữ liệu KHÔNG bị xoá: tin nhắn, ảnh / file đã lưu, \
                     tin hẹn giờ, thư mục, ghim, biệt danh, ghi chú vẫn giữ nguyên — quét mã QR đăng nhập lại là \
                     dùng tiếp như cũ.",
                    kind.service_name()
                ),
                "Đăng xuất",
                true,
                cx,
            )
        });
        cx.subscribe(&dialog, move |this, _, _: &super::message_dialogs::Confirmed, cx| {
            this.with_account(kind, cx, |this, cx| this.logout(cx));
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Đăng xuất tài khoản (đang ở vị trí "hiện" — gọi qua `with_account`): server ngắt phiên (không tự nối
    /// lại), app quên phiên đã lưu và chỉ dọn phần đang HIỂN THỊ (danh sách / khu chat / sidebar phải).
    /// Dữ liệu không bị xoá: tin nhắn ở DB server (theo uid tài khoản), media đã lưu, cấu hình local —
    /// đăng nhập lại cùng tài khoản là dùng tiếp. Các tài khoản khác không bị ảnh hưởng.
    fn logout(&mut self, cx: &mut Context<Self>) {
        let kind = self.kind();
        let client = self.client.clone();
        self.api_for(cx, move || client.logout(), move |_, result, cx| {
            if let Err(e) = result {
                log::warn!("đăng xuất {}: {}", kind.service_name(), e.message);
            }
            cx.notify();
        });
        settings::set(&self.client.setting_key("sessionId"), String::new().into());
        self.logged_in = false;
        crate::bridge::client::set_signed_in(&self.client, false);
        if kind == AccountKind::Lotus {
            crate::bridge::lota_mirror::set_lotus(None);
        }
        self.chat.update(cx, |chat, cx| chat.close_thread(cx));
        self.conv_list.update(cx, |list, cx| list.reset_session(cx));
        self.info_panel_ready = false;
        self.auto_opened = false;
        if self.visible == kind {
            self.info_overlay_open = false;
            self.rail_menu = None;
        }
        cx.notify();
    }

    /// Dựng bộ thành phần của một tài khoản + đăng ký sự kiện của chúng (mọi sự kiện được áp vào
    /// đúng tài khoản qua `with_account`, kể cả khi tài khoản đó đang ẩn).
    fn build_account(client: ZcaClient, subs: &mut Vec<Subscription>, cx: &mut Context<Self>) -> AccountSlot {
        let kind = client.kind();
        let conv_list = cx.new(|cx| ConversationList::new(client.clone(), cx));
        let chat = cx.new(|cx| MessageView::new(client.clone(), cx));
        let info_panel = cx.new(|cx| ConversationInfoPanel::new(client.clone(), cx));
        let search = cx.new(|cx| GlobalSearch::new(client.clone(), conv_list.clone(), cx));
        let inbox = cx.new(|cx| super::inbox_notifier::InboxNotifier::new(client.clone(), conv_list.clone(), cx));
        subs.extend([
            cx.subscribe(&conv_list, move |this, list, event: &ConvListEvent, cx| {
                this.with_account(kind, cx, |this, cx| this.on_conv_list_event(list, event, cx))
            }),
            // Rail (số chưa đọc của từng tài khoản, thư mục đang chọn) đọc từ danh sách hội thoại.
            cx.observe(&conv_list, |_, _, cx| cx.notify()),
            cx.subscribe(&chat, move |this, _, event: &AppEvent, cx| {
                this.with_account(kind, cx, |this, cx| this.on_app_event(None, event, cx))
            }),
            cx.subscribe(&info_panel, move |this, _, event: &AppEvent, cx| {
                this.with_account(kind, cx, |this, cx| this.on_app_event(None, event, cx))
            }),
            // Ô tìm kiếm trên thanh tiêu đề: mở hội thoại / nhảy tới tin.
            cx.subscribe(&search, move |this, _, event: &GlobalSearchEvent, cx| {
                this.with_account(kind, cx, |this, cx| this.on_search_event(event, cx))
            }),
            // Header của khu chat được MainWindow vẽ (trải hết chat + info) → vẽ lại khi chat đổi.
            cx.observe(&chat, |_, _, cx| cx.notify()),
            // Số / bong bóng thông báo trên nút Hộp thư đến.
            cx.observe(&inbox, |_, _, cx| cx.notify()),
        ]);
        AccountSlot {
            client,
            conv_list,
            chat,
            info_panel,
            search,
            inbox,
            info_panel_ready: false,
            refresh_scheduled: false,
            pin_timer_started: false,
            auto_opened: false,
            logged_in: false,
            login_dialog: None,
        }
    }

    /// Tài khoản đang hiện.
    fn kind(&self) -> AccountKind {
        self.client.kind()
    }

    /// Hoán đổi tài khoản đang dùng với tài khoản `kind` trong `others` (không làm gì nếu `kind` đang dùng).
    fn swap_account(&mut self, kind: AccountKind) {
        let Some(o) = self.others.iter_mut().find(|o| o.client.kind() == kind) else { return };
        std::mem::swap(&mut self.client, &mut o.client);
        std::mem::swap(&mut self.conv_list, &mut o.conv_list);
        std::mem::swap(&mut self.chat, &mut o.chat);
        std::mem::swap(&mut self.info_panel, &mut o.info_panel);
        std::mem::swap(&mut self.search, &mut o.search);
        std::mem::swap(&mut self.inbox, &mut o.inbox);
        std::mem::swap(&mut self.info_panel_ready, &mut o.info_panel_ready);
        std::mem::swap(&mut self.refresh_scheduled, &mut o.refresh_scheduled);
        std::mem::swap(&mut self.pin_timer_started, &mut o.pin_timer_started);
        std::mem::swap(&mut self.auto_opened, &mut o.auto_opened);
        std::mem::swap(&mut self.logged_in, &mut o.logged_in);
        std::mem::swap(&mut self.login_dialog, &mut o.login_dialog);
    }

    /// Bộ thành phần của tài khoản `kind` khi nó KHÔNG phải tài khoản đang dùng.
    fn slot(&self, kind: AccountKind) -> Option<&AccountSlot> {
        self.others.iter().find(|o| o.client.kind() == kind)
    }

    fn client_of(&self, kind: AccountKind) -> ZcaClient {
        self.slot(kind).map(|o| o.client.clone()).unwrap_or_else(|| self.client.clone())
    }

    /// Tài khoản `kind` đã đăng nhập chưa (dù đang dùng hay đang ẩn).
    fn is_logged_in(&self, kind: AccountKind) -> bool {
        if self.kind() == kind { self.logged_in } else { self.slot(kind).is_some_and(|o| o.logged_in) }
    }

    /// Chạy `f` với tài khoản `kind` tạm thời ở vị trí "đang dùng" (không đổi gì trên màn hình): mọi
    /// `self.client` / `self.conv_list`… trong `f` trỏ vào đúng tài khoản đó.
    fn with_account<R>(
        &mut self,
        kind: AccountKind,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Self, &mut Context<Self>) -> R,
    ) -> R {
        let current = self.kind();
        if current == kind {
            return f(self, cx);
        }
        let (focus, visible) = (self.pending_focus.take(), self.visible);
        self.swap_account(kind);
        let result = f(self, cx);
        if self.visible != visible {
            // `f` đã chuyển người dùng sang tài khoản khác (activate_pane) → ở lại tài khoản đó.
            self.swap_account(self.visible);
        } else {
            self.swap_account(current);
            // Việc của tài khoản ẩn không được giành focus của tài khoản đang dùng.
            self.pending_focus = focus;
        }
        result
    }

    /// `ui::api` nhưng kết quả áp vào ĐÚNG tài khoản đã gọi (dù người dùng đã chuyển tài khoản).
    fn api_for<T: Send + 'static>(
        &self,
        cx: &mut Context<Self>,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let kind = self.kind();
        ui::api(cx, work, move |this, result, cx| this.with_account(kind, cx, move |this, cx| done(this, result, cx)));
    }

    /// `ui::after` gắn với tài khoản đang hiện lúc hẹn giờ.
    fn after_for(&self, cx: &mut Context<Self>, delay: Duration, f: impl FnOnce(&mut Self, &mut Context<Self>) + 'static) {
        let kind = self.kind();
        ui::after(cx, delay, move |this, cx| this.with_account(kind, cx, f));
    }

    /// Các kênh chat đã đăng nhập (tài khoản đang xem trước) — cho Hộp thư đến / Lịch / Ví QR gộp dữ liệu.
    /// Chưa kênh nào đăng nhập → vẫn trả tài khoản đang xem.
    fn account_refs(&self) -> Vec<super::AccountRef> {
        let current = super::AccountRef { kind: self.kind(), client: self.client.clone(), conv_list: self.conv_list.clone() };
        let mut out: Vec<super::AccountRef> = self.logged_in.then(|| current.clone()).into_iter().collect();
        out.extend(self.others.iter().filter(|o| o.logged_in).map(|o| super::AccountRef {
            kind: o.client.kind(),
            client: o.client.clone(),
            conv_list: o.conv_list.clone(),
        }));
        // `others` đổi thứ tự mỗi lần chuyển tài khoản → xếp theo thứ tự kênh cố định (sau tài khoản đang xem).
        let first = usize::from(self.logged_in);
        out[first..].sort_by_key(|a| a.kind.index());
        if out.is_empty() {
            out.push(current);
        }
        out
    }

    /// Bộ đếm Hộp thư đến của các kênh đã đăng nhập (cùng thứ tự `account_refs`).
    fn inbox_notifiers(&self) -> Vec<Entity<super::inbox_notifier::InboxNotifier>> {
        let mut out: Vec<(usize, Entity<super::inbox_notifier::InboxNotifier>)> = Vec::new();
        if self.logged_in {
            out.push((0, self.inbox.clone()));
        }
        out.extend(self.others.iter().filter(|o| o.logged_in).map(|o| (1 + o.client.kind().index(), o.inbox.clone())));
        out.sort_by_key(|n| n.0);
        if out.is_empty() {
            out.push((0, self.inbox.clone()));
        }
        out.into_iter().map(|n| n.1).collect()
    }

    fn account_list(&self, kind: AccountKind) -> &Entity<ConversationList> {
        self.slot(kind).map(|o| &o.conv_list).unwrap_or(&self.conv_list)
    }

    /// Bấm icon tài khoản trên rail: hiện tài khoản đó (danh sách "tất cả hội thoại"); chưa đăng nhập →
    /// mở hộp đăng nhập. Đang chia đôi mà kênh này chưa nằm ở khung nào → nó thế chỗ kênh của khung đang dùng.
    fn switch_account(&mut self, kind: AccountKind, cx: &mut Context<Self>) {
        if self.kind() != kind {
            // Dialog đang mở thuộc tài khoản cũ (đăng nhập, hồ sơ…) → đóng trước khi đổi.
            self.close_all_modals(cx);
            self.place_in_split(kind);
            self.swap_account(kind);
            self.visible = kind;
            self.rail_menu = None;
            self.info_overlay_open = false;
            self.pending_focus = Some(self.chat.read(cx).input_focus_handle(cx));
        }
        if !self.logged_in {
            self.show_login(cx);
        }
        cx.notify();
    }

    // ---- chia đôi màn hình -----------------------------------------------------------------

    fn load_split_panes() -> [AccountKind; 2] {
        let saved = settings::get_str("splitPanes");
        let mut kinds = saved.split(',').filter_map(AccountKind::from_slug);
        match (kinds.next(), kinds.next()) {
            (Some(a), Some(b)) if a != b => [a, b],
            _ => [AccountKind::Zalo, AccountKind::Lotus],
        }
    }

    /// Khởi động khi bố cục đã lưu không có Zalo (vd Lotus | Telegram): dùng luôn kênh của khung trái nếu nó có
    /// phiên đã lưu, để hai khung hiện đúng như lần trước.
    fn restore_split_account(&mut self) {
        // Đọc lại cấu hình: lần vẽ đầu tiên có thể đã chỉnh `split_panes` theo Zalo.
        let saved = Self::load_split_panes();
        let kind = saved[0];
        if self.split && !saved.contains(&self.visible) && !settings::get_str(&kind.setting_key("sessionId")).is_empty() {
            self.swap_account(kind);
            self.visible = kind;
        }
    }

    /// Sắp chuyển sang kênh `kind`: nếu nó chưa nằm ở khung nào thì thế chỗ kênh ĐANG DÙNG (khung kia giữ
    /// nguyên). Gọi TRƯỚC khi hoán đổi tài khoản.
    fn place_in_split(&mut self, kind: AccountKind) {
        self.split_touched = true;
        // `visible` chứ không phải `kind()`: có thể đang ở trong `with_account` của tài khoản ẩn.
        let panes = panes_with(self.split_panes, self.visible, kind, &self.split_pins);
        self.set_split_panes(normalized_panes(panes, kind, &self.split_pins, |_| true));
    }

    fn set_split_panes(&mut self, panes: [AccountKind; 2]) {
        if panes != self.split_panes {
            self.split_panes = panes;
            // Chỉ lưu khi NGƯỜI DÙNG đổi kênh của khung; khung tạm nhường chỗ (`normalize_split`) thì không.
            settings::set("splitPanes", format!("{},{}", panes[0].slug(), panes[1].slug()).into());
        }
    }

    /// Ghim kênh `kind` vào khung `side` (0 = trái, 1 = phải). Đang chia đôi thì kênh hiện ngay ở bên đó.
    fn pin_to_side(&mut self, kind: AccountKind, side: usize, cx: &mut Context<Self>) {
        let (panes, pins) = pinned_panes(self.split_panes, self.split_pins, kind, side, self.split_shown);
        self.split_pins = pins;
        settings::set("splitPins", format_pins(&pins).into());
        if panes != self.split_panes {
            self.split_touched = true;
            self.set_split_panes(panes);
        }
        // Kênh vừa ghim thế chỗ khung đang dùng (kể cả khi kênh đang dùng ghim cùng bên, nay phải nhường) → nó
        // thành kênh đang dùng.
        let displaced = self.split_shown && self.visible != kind && pins[self.visible.index()] == Some(side);
        if displaced || !self.split_panes.contains(&self.visible) {
            self.activate_pane(kind, cx);
        }
        self.info_overlay_open = false;
        cx.notify();
    }

    fn unpin_side(&mut self, kind: AccountKind, cx: &mut Context<Self>) {
        self.split_pins[kind.index()] = None;
        settings::set("splitPins", format_pins(&self.split_pins).into());
        cx.notify();
    }

    /// Kênh của khung còn lại (không phải khung đang dùng).
    fn other_pane(&self) -> AccountKind {
        let current = self.kind();
        if self.split_panes[0] == current { self.split_panes[1] } else { self.split_panes[0] }
    }

    /// Giữ cho hai khung hợp lệ: kênh đang dùng luôn nằm ở một khung; khung còn lại chưa đăng nhập mà có kênh
    /// khác đã đăng nhập thì nhường chỗ cho kênh đó (vd đăng xuất Lotus khi đang chia đôi Zalo | Lotus và đã
    /// đăng nhập Telegram → Zalo | Telegram).
    fn normalize_split(&mut self) {
        let base = if self.split_touched { self.split_panes } else { Self::load_split_panes() };
        self.split_panes = normalized_panes(base, self.kind(), &self.split_pins, |k| self.is_logged_in(k));
        self.split_empty = other_is_empty(self.split_panes, self.kind(), &self.split_pins, |k| self.is_logged_in(k));
    }

    /// Đang chia đôi màn hình: người dùng bật + có ít nhất hai kênh đã đăng nhập + cửa sổ đủ rộng.
    fn split_active(&self, viewport_w: f32) -> bool {
        self.split && self.logged_in && (self.split_empty || self.is_logged_in(self.other_pane())) && viewport_w >= SPLIT_MIN_W
    }

    /// Chia đôi: (bề rộng sau rail, bề rộng khung bên trái) theo tỉ lệ đã lưu.
    fn split_geometry(&self, viewport_w: f32) -> (f32, f32) {
        let avail = viewport_w - RAIL_W;
        (avail, (avail * self.split_ratio).round())
    }

    fn toggle_split(&mut self, cx: &mut Context<Self>) {
        self.split = !self.split;
        settings::set("splitView", self.split.into());
        self.info_overlay_open = false;
        cx.notify();
    }

    /// Chuyển sang tài khoản `kind` mà không đóng dialog / không giành focus như `switch_account`: bấm vào
    /// khung của tài khoản đó khi chia đôi (khung đó thành "đang dùng": tìm kiếm, Ctrl+F, rail, sidebar phải…
    /// áp vào nó), hoặc mở một mục của tài khoản đó từ Hộp thư đến / Lịch / ô tìm kiếm.
    fn activate_pane(&mut self, kind: AccountKind, cx: &mut Context<Self>) {
        if self.visible != kind || self.kind() != kind {
            if self.visible != kind {
                self.place_in_split(kind);
            }
            self.swap_account(kind);
            self.visible = kind;
            self.rail_menu = None;
            self.info_overlay_open = false;
            cx.notify();
        }
    }

    /// Vùng thả icon kênh phủ khung `ix`: trong suốt, chỉ hiện khi đang kéo một kênh ngang qua khung này.
    fn split_drop_zone(ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id(("split-drop", ix))
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme::alpha(theme::BLURPLE, 0.25))
            .border_2()
            .border_color(rgb(theme::BLURPLE))
            .opacity(0.)
            .drag_over::<DragChannel>(|s, _, _, _| s.opacity(1.))
            .on_drop(cx.listener(move |this, drag: &DragChannel, _, cx| this.pin_to_side(drag.0, ix, cx)))
            .child(
                div()
                    .px(px(16.))
                    .py(px(10.))
                    .rounded(px(8.))
                    .bg(rgb(theme::BLURPLE))
                    .text_color(rgb(theme::WHITE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(if ix == 0 { "Ghim vào khung bên trái" } else { "Ghim vào khung bên phải" }),
            )
    }

    /// Khung không có kênh nào để hiện (mọi kênh đều ghim bên kia): lời nhắc + vẫn thả icon kênh vào được.
    fn split_empty_pane(ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let side = if ix == 0 { "trái" } else { "phải" };
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .px(px(24.))
            .bg(rgb(theme::BG_CHAT))
            .text_center()
            .child(icons::icon("split", 36.0, theme::TEXT_MUTED))
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::WHITE)).child(format!("Chưa có kênh nào cho khung bên {side}")))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child("Các kênh đang ghim chung một bên. Kéo icon kênh vào đây, hoặc chuột phải vào icon để bỏ ghim."),
            )
            .child(Self::split_drop_zone(ix, cx))
    }

    /// Hai khung cạnh nhau theo `split_panes` — mỗi khung [danh sách | header + chat] của một kênh chat.
    /// Khung đang dùng có vạch màu dịch vụ ở trên; sidebar phải (nếu bật) nổi trong khung đang dùng.
    fn render_split_panes(&mut self, viewport_w: f32, show_overlay: bool, overlay_w: f32, cx: &mut Context<Self>) -> AnyElement {
        let (avail, left_w) = self.split_geometry(viewport_w);
        let mut row = div().flex_1().min_w_0().h_full().flex();
        for (ix, kind) in self.split_panes.into_iter().enumerate() {
            // Cửa sổ thu nhỏ → danh sách co lại cho khung chat còn tối thiểu 240px.
            let pane_w = if ix == 0 { left_w } else { avail - left_w - HANDLE_W };
            let list_w = self.split_list_w[ix].min((pane_w - HANDLE_W - 240.0).max(160.0));
            let active = kind == self.kind();
            if ix == 1 {
                row = row.child(Self::splitter("split-mid").on_drag(DragSplitMid, |_, _, _, cx| cx.new(|_| EmptyView)));
            }
            if !active && self.split_empty {
                row = row.child(
                    div()
                        .when(ix == 0, |d| d.w(px(left_w)).flex_none())
                        .when(ix > 0, |d| d.flex_1())
                        .min_w_0()
                        .h_full()
                        .child(Self::split_empty_pane(ix, cx)),
                );
                continue;
            }
            let (list, chat, info) = match self.slot(kind) {
                Some(o) => (o.conv_list.clone(), o.chat.clone(), o.info_panel.clone()),
                None => (self.conv_list.clone(), self.chat.clone(), self.info_panel.clone()),
            };
            let header = chat.update(cx, |chat, cx| chat.render_header(cx));
            let accent = kind.accent();
            let overlay = (active && show_overlay).then(|| {
                div()
                    .absolute()
                    .inset_0()
                    .child(
                        div()
                            .id(("split-info-backdrop", ix))
                            .absolute()
                            .inset_0()
                            .bg(theme::alpha(0x000000, 0.35))
                            .occlude()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.info_overlay_open = false;
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .bottom_0()
                            .w(px(overlay_w))
                            .border_l_1()
                            .border_color(rgb(theme::BORDER))
                            .shadow_lg()
                            .occlude()
                            .child(info),
                    )
            });
            let pane = div()
                .id(("split-pane", ix))
                .when(ix == 0, |d| d.w(px(left_w)).flex_none())
                .when(ix > 0, |d| d.flex_1())
                .min_w_0()
                .h_full()
                .relative()
                .flex()
                .flex_col()
                // Bấm bất cứ đâu trong khung (kể cả nút, ô nhập) → khung này thành "đang dùng" trước khi
                // phần tử con xử lý cú bấm.
                .capture_any_mouse_down(cx.listener(move |this, _, _, cx| this.activate_pane(kind, cx)))
                .child(div().h(px(2.)).flex_none().bg(if active { rgb(accent) } else { rgb(theme::BG_RAIL) }))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .child(div().w(px(list_w)).h_full().flex_none().child(list))
                        .child(
                            Self::splitter(if ix == 0 { "split-list-0" } else { "split-list-1" })
                                .on_drag(DragSplitList(ix), |_, _, _, cx| cx.new(|_| EmptyView)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .flex()
                                .flex_col()
                                .child(header)
                                .when(active, |d| d.child(self.player.clone()))
                                .child(div().flex_1().min_h_0().relative().child(chat).children(overlay)),
                        ),
                )
                .child(Self::split_drop_zone(ix, cx));
            row = row.child(pane);
        }
        row.into_any_element()
    }

    fn on_search_event(&mut self, event: &GlobalSearchEvent, cx: &mut Context<Self>) {
        // Ô tìm gộp mọi kênh: kết quả của kênh khác → chuyển sang tài khoản đó trước. Tra cứu SĐT / link
        // zalo.me chỉ có ở Zalo.
        match event {
            GlobalSearchEvent::OpenConv { kind, .. } | GlobalSearchEvent::OpenUser { kind, .. } => self.activate_pane(*kind, cx),
            GlobalSearchEvent::ShowProfile { .. } => {
                self.activate_pane(AccountKind::Zalo, cx)
            }
            GlobalSearchEvent::Jump(_) => {}
        }
        match event {
            GlobalSearchEvent::OpenConv { id, .. } => {
                let id = id.clone();
                self.conv_list.update(cx, |list, cx| {
                    list.open_by_id(&id, cx);
                });
            }
            GlobalSearchEvent::Jump(src) => self.on_app_event(None, &AppEvent::JumpToMessage(src.clone()), cx),
            // Người trong danh bạ, hoặc tài khoản tìm qua SĐT / link zalo.me: đã có hội thoại thì mở nó, chưa thì mở chat mới.
            GlobalSearchEvent::OpenUser { uid, name, avatar, is_oa, .. } => {
                if !self.conv_list.update(cx, |list, cx| list.open_by_id(uid, cx)) {
                    self.close_all_modals(cx);
                    let title = if name.is_empty() { uid.clone() } else { name.clone() };
                    self.open_thread(uid.clone(), ThreadType::User, title, 0, avatar.clone(), *is_oa, false, cx);
                }
            }
            GlobalSearchEvent::ShowProfile { uid, name, avatar, source } => self.on_app_event(
                None,
                &AppEvent::OpenProfile {
                    uid: uid.clone(),
                    name: name.clone(),
                    avatar: avatar.clone(),
                    source: source.clone(),
                },
                cx,
            ),
        }
    }

    // ---- modal ---------------------------------------------------------------------------

    /// Đẩy một dialog lên ngăn xếp modal (dùng qua `ui::open_modal`).
    pub fn push_modal<V>(&mut self, view: Entity<V>, cx: &mut Context<Self>)
    where
        V: Render + Focusable + EventEmitter<AppEvent>,
    {
        self.push_modal_with(view, true, cx);
    }

    fn push_modal_with<V>(&mut self, view: Entity<V>, dismissable: bool, cx: &mut Context<Self>)
    where
        V: Render + Focusable + EventEmitter<AppEvent>,
    {
        let id = view.entity_id();
        let subscription =
            cx.subscribe(&view, move |this, _, event: &AppEvent, cx| this.on_app_event(Some(id), event, cx));
        let focus = view.focus_handle(cx);
        self.pending_focus = Some(focus.clone());
        self.modals.push(ModalEntry { id, view: view.into(), focus, dismissable, _subscription: subscription });
        cx.notify();
    }

    fn restore_focus(&mut self, cx: &mut Context<Self>) {
        self.pending_focus = Some(match self.modals.last() {
            Some(top) => top.focus.clone(),
            None => self.chat.read(cx).input_focus_handle(cx),
        });
    }

    fn close_modal(&mut self, id: EntityId, cx: &mut Context<Self>) {
        self.modals.retain(|m| m.id != id);
        self.restore_focus(cx);
        cx.notify();
    }

    fn close_top_modal(&mut self, cx: &mut Context<Self>) {
        if self.modals.last().is_some_and(|m| m.dismissable) {
            self.modals.pop();
            self.restore_focus(cx);
            cx.notify();
        }
    }

    fn close_all_modals(&mut self, cx: &mut Context<Self>) {
        self.modals.retain(|m| !m.dismissable);
        self.restore_focus(cx);
        cx.notify();
    }

    // ---- đăng nhập -----------------------------------------------------------------------

    /// Dùng phiên đã lưu nếu có; không có / hết hạn → hiện QR (`interactive`) hoặc chờ người dùng bấm
    /// icon tài khoản trên rail.
    fn try_auto_login(&mut self, interactive: bool, cx: &mut Context<Self>) {
        let saved = settings::get_str(&self.client.setting_key("sessionId"));
        if saved.is_empty() {
            if interactive {
                self.show_login(cx);
            }
            return;
        }
        self.client.set_session_id(saved.clone());
        let client = self.client.clone();
        self.api_for(
            cx,
            move || {
                client.wait_ready();
                // Phiên có thể đã được server auto-reconnect sẵn → kiểm tra trạng thái trước;
                // chưa live → thử reconnect bằng credentials đã lưu.
                match client.session_status(&saved) {
                    Ok(true) => Ok(()),
                    _ => client.reconnect(&saved).map(|_| ()),
                }
            },
            move |this, result, cx| {
                match result {
                    _ if this.logged_in => {} // vừa quét QR trong lúc chờ
                    Ok(()) => this.on_logged_in(cx),
                    // Lotus / Telegram chưa kết luận được (mạng chập chờn, máy chủ còn đang nối) → hỏi lại; chỉ 401
                    // mới là phải đăng nhập lại.
                    Err(e) if this.client.is_mtproto() && e.status != 401 => {
                        log::info!("{}: chưa nối lại được ({}) → thử lại", this.kind().service_name(), e.message);
                        this.after_for(cx, Duration::from_secs(3), move |this, cx| {
                            if !this.logged_in {
                                this.try_auto_login(interactive, cx);
                            }
                        });
                    }
                    Err(_) if interactive => this.show_login(cx),
                    Err(_) => {}
                }
            },
        );
    }

    fn show_login(&mut self, cx: &mut Context<Self>) {
        // Tài khoản đang ẩn → không bật hộp đăng nhập đè lên tài khoản người dùng đang xem; bấm icon của nó
        // trên rail sẽ mở lại.
        if self.kind() != self.visible {
            return;
        }
        self.open_login(cx);
    }

    /// Mở hộp đăng nhập của tài khoản đang ở vị trí "đang dùng" (kể cả khi nó đang ẩn).
    fn open_login(&mut self, cx: &mut Context<Self>) {
        // Hộp đăng nhập của tài khoản này đang mở → không mở thêm.
        if let Some(existing) = self.login_dialog.as_ref().and_then(|w| w.upgrade())
            && self.modals.iter().any(|m| m.id == existing.entity_id())
        {
            return;
        }
        let kind = self.kind();
        let dialog = cx.new(|cx| LoginDialog::new(self.client.clone(), cx));
        cx.subscribe(&dialog, move |this, dialog, event: &LoggedIn, cx| {
            this.close_modal(dialog.entity_id(), cx);
            this.with_account(kind, cx, |this, cx| {
                // Lưu phiên để lần sau tự đăng nhập, khỏi quét QR.
                settings::set(&this.client.setting_key("sessionId"), event.0.clone().into());
                this.login_dialog = None;
                this.on_logged_in(cx);
            });
        })
        .detach();
        self.login_dialog = Some(dialog.downgrade());
        // Đóng được (Esc / bấm ra ngoài) để chuyển sang tài khoản kia; mở lại bằng icon tài khoản trên rail
        // hoặc nút "Đăng nhập" trong khung trống.
        self.push_modal_with(dialog, true, cx);
    }

    fn on_logged_in(&mut self, cx: &mut Context<Self>) {
        let first_login = !self.logged_in;
        self.logged_in = true;
        crate::bridge::client::set_signed_in(&self.client, true);
        if self.client.is_lotus() {
            crate::bridge::lota_mirror::set_lotus(Some(self.client.clone()));
        }
        cx.notify();
        // Lần đăng nhập ĐẦU TIÊN trên máy này → baseline tất cả đã đọc (tránh hiện unread tràn lan).
        let baselined = self.client.setting_key("baselined");
        if !settings::get_bool(&baselined, false) {
            let client = self.client.clone();
            ui::api_detached(cx, move || client.mark_all_read());
            settings::set(&baselined, true.into());
        }

        // Hồ sơ tài khoản đang đăng nhập → user panel góc dưới sidebar.
        let client = self.client.clone();
        self.api_for(cx, move || client.account_info(), |this, result, cx| {
            if let Ok(info) = result {
                this.conv_list.update(cx, |list, cx| list.set_account(&info, cx));
            }
        });

        // Kho bảo mật (Lotus): biết trước hội thoại nào phải giấu (trước khi tin realtime kịp tới).
        self.reconcile_vault(cx);
        // Nạp danh sách hội thoại + bật realtime (một lần cho mỗi tài khoản).
        self.refresh_conversations(cx);
        if first_login {
            self.start_event_stream(cx);
        }
        // Xin server bù tin offline (phân trang) — xong server phát "resync" → UI reconcile.
        let client = self.client.clone();
        ui::api_detached(cx, move || client.request_backfill());

        // Tải lại một lần sau vài giây để lấy danh bạ/nhóm + backlog đã populate xong sau login.
        self.after_for(cx, Duration::from_secs(4), |this, cx| this.refresh_conversations(cx));

        // Đồng bộ ghim từ server: ngay bây giờ + định kỳ (để ghim/bỏ ghim trên điện thoại hiện theo).
        self.reconcile_pins(cx);
        self.after_for(cx, Duration::from_millis(4500), |this, cx| this.reconcile_pins(cx));
        if !self.pin_timer_started {
            self.pin_timer_started = true;
            let kind = self.kind();
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(45)).await;
                    let alive = this.update(cx, |this, cx| this.with_account(kind, cx, |this, cx| this.reconcile_pins(cx)));
                    if alive.is_err() {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn start_event_stream(&mut self, cx: &mut Context<Self>) {
        let mut events = self.client.start_event_stream();
        let kind = self.kind();
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                if this.update(cx, |this, cx| this.with_account(kind, cx, |this, cx| this.on_server_event(event, cx))).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Hộp thư đến (nút cạnh ô tìm kiếm trên thanh tiêu đề).
    /// Ví QR (nút cạnh Hộp thư đến). Đã mở → không mở thêm (chỉ đổi tài khoản đang chọn nếu cần).
    fn open_wallet(&mut self, select: Option<i64>, cx: &mut Context<Self>) {
        if let Some(existing) = self.wallet_dialog.as_ref().and_then(|w| w.upgrade()) {
            if self.modals.iter().any(|m| m.id == existing.entity_id()) {
                if let Some(id) = select {
                    existing.update(cx, |d, cx| d.select(id, cx));
                }
                return;
            }
        }
        let chats = self.account_refs();
        let dialog = cx.new(|cx| super::wallet::WalletDialog::new(chats, select, cx));
        self.wallet_dialog = Some(dialog.downgrade());
        self.push_modal(dialog, cx);
    }

    /// Phím tắt clipboard khi đang ở Zacord: popup Clipboard gọn (như ở ứng dụng khác) ngay dưới con trỏ chữ
    /// của ô nhập tin (không focus ô nhập tin → tại chuột); chọn mục → dán vào ô đang focus.
    fn open_clip_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.chat.read(cx).input.clone();
        let focused_input = input.read(cx).focus_handle(cx).is_focused(window);
        let caret = focused_input.then(|| input.read(cx).caret_point()).flatten();
        let (pt, line_h) = caret.unwrap_or((window.mouse_position(), px(0.)));
        let origin = window.bounds().origin;
        let (x, y) = (f32::from(origin.x + pt.x), f32::from(origin.y + pt.y) + 4.0);
        let top = y - f32::from(line_h) - 8.0;
        super::clip_popup::open_in_app(x as i32, y as i32, top as i32, window.window_handle(), cx);
    }

    /// Clipboard Manager (nút trên thanh tiêu đề). Chọn một mục → chép lại vào clipboard
    /// và dán vào ô nhập tin của hội thoại đang mở.
    fn open_clipboard_manager(&mut self, cx: &mut Context<Self>) {
        if let Some(existing) = self.clipboard_dialog.as_ref().and_then(|w| w.upgrade())
            && self.modals.iter().any(|m| m.id == existing.entity_id())
        {
            return;
        }
        let dialog = cx.new(super::clipboard_manager::ClipboardManager::new);
        cx.subscribe(&dialog, |this, _, ev: &super::clipboard_manager::ClipPaste, cx| {
            let text = ev.0.clone();
            crate::clip_history::copy_text(text.clone(), cx);
            if !this.chat.read(cx).current_thread().is_empty() {
                // Chèn ở lần vẽ tới (cần `window`) + đưa con trỏ về ô nhập.
                this.pending_paste = Some(text);
                cx.notify();
            }
        })
        .detach();
        self.clipboard_dialog = Some(dialog.downgrade());
        self.push_modal(dialog, cx);
    }

    /// Lịch (nút trên thanh tiêu đề): đã mở thì không mở thêm.
    fn open_calendar(&mut self, cx: &mut Context<Self>) {
        if let Some(existing) = self.calendar_dialog.as_ref().and_then(|w| w.upgrade())
            && self.modals.iter().any(|m| m.id == existing.entity_id())
        {
            return;
        }
        let accounts = self.account_refs();
        let current = self.chat.read(cx).current_thread().to_string();
        let dialog = cx.new(|cx| super::calendar::CalendarDialog::new(accounts, current, cx));
        self.calendar_dialog = Some(dialog.downgrade());
        self.push_modal(dialog, cx);
    }

    fn open_inbox(&mut self, cx: &mut Context<Self>) {
        self.open_inbox_at(None, cx);
    }

    /// Mở hộp thư đến (tab tuỳ chọn: bấm bong bóng thông báo → tab tương ứng). Đóng lại → nạp lại số đếm.
    fn open_inbox_at(&mut self, target: Option<super::inbox_notifier::ToastTarget>, cx: &mut Context<Self>) {
        for n in self.inbox_notifiers() {
            n.update(cx, |n, cx| n.dismiss_toast(cx));
        }
        // Đã mở sẵn → không mở thêm; bấm từ bong bóng thì chỉ chuyển sang tab tương ứng.
        if let Some(existing) = self.inbox_dialog.as_ref().and_then(|w| w.upgrade()) {
            if self.modals.iter().any(|m| m.id == existing.entity_id()) {
                if let Some(target) = target {
                    existing.update(cx, |d, cx| d.open_target(target, cx));
                }
                return;
            }
        }
        let (accounts, notifiers) = (self.account_refs(), self.inbox_notifiers());
        let dialog = cx.new(|cx| super::inbox::InboxDialog::new(accounts, notifiers.clone(), cx));
        self.inbox_dialog = Some(dialog.downgrade());
        if let Some(target) = target {
            dialog.update(cx, |d, cx| d.open_target(target, cx));
        }
        cx.subscribe(&dialog, move |_, _, event: &AppEvent, cx| {
            if matches!(event, AppEvent::CloseModal) {
                for n in &notifiers {
                    n.update(cx, |n, cx| n.refresh_all(cx));
                }
            }
        })
        .detach();
        self.push_modal(dialog, cx);
    }

    fn debug_open(&mut self, what: &str, cx: &mut Context<Self>) {
        match what {
            "settings" => self.on_conv_list_event(self.conv_list.clone(), &ConvListEvent::SettingsRequested, cx),
            "contacts" => self.on_conv_list_event(self.conv_list.clone(), &ConvListEvent::FriendsRequested, cx),
            // `newgroup` = mở hộp tạo nhóm, `newgroup:<n>` = chọn n người đầu danh bạ rồi tạo luôn.
            "newgroup" => self.on_conv_list_event(self.conv_list.clone(), &ConvListEvent::CreateGroupRequested, cx),
            w if w.starts_with("newgroup:") => {
                let n = w["newgroup:".len()..].parse().unwrap_or(0);
                let dialog = cx.new(|cx| CreateGroupDialog::new(self.client.clone(), cx));
                self.push_modal(dialog.clone(), cx);
                self.after_for(cx, Duration::from_secs(1), move |_, cx| dialog.update(cx, |d, cx| d.debug_create(n, cx)));
            }
            // `folder` = tạo thư mục mới, `folder:<id>` = sửa thư mục.
            w if w == "folder" || w.starts_with("folder:") => {
                let id = w.strip_prefix("folder:").map(str::to_string);
                self.open_folder_editor(id, None, cx);
            }
            "inbox" => self.open_inbox(cx),
            "wallet" => self.open_wallet(None, cx),
            "clipboard" => self.open_clipboard_manager(cx),
            "calendar" => self.open_calendar(cx),
            // Popup Clipboard gọn như khi bấm phím tắt trong Zacord.
            "clippopup" => cx.defer(|cx| {
                if let Some(w) = cx.windows().into_iter().next() {
                    let _ = w.update(cx, |_, window, cx| window.dispatch_action(Box::new(ui::OpenClipboardManager), cx));
                }
            }),
            "search" => self.search.update(cx, |s, cx| s.debug_open(cx)),
            "backuppw" | "backuppw:import" => {
                let mode = if what == "backuppw" { super::backup_password::Mode::Export } else { super::backup_password::Mode::Import };
                let dialog = cx.new(|cx| super::backup_password::BackupPasswordDialog::new(mode, cx));
                self.push_modal(dialog, cx);
            }
            "clipboard:settings" => {
                self.open_clipboard_manager(cx);
                if let Some(d) = self.clipboard_dialog.as_ref().and_then(|w| w.upgrade()) {
                    d.update(cx, |d, cx| d.show_settings(cx));
                }
            }
            w if w.starts_with("textsel:") => {
                let mut it = w["textsel:".len()..].split(':').filter_map(|n| n.parse::<usize>().ok());
                let (a, b, skip) = (it.next().unwrap_or(0), it.next().unwrap_or(10), it.next().unwrap_or(0));
                self.chat.update(cx, |chat, cx| chat.debug_select_last_text(a, b, skip, cx));
            }
            "settings:library" => {
                let dialog = cx.new(|cx| SettingsDialog::new(self.client_of(AccountKind::Zalo), self.client_of(AccountKind::Telegram), cx).with_library_page());
                self.push_modal(dialog, cx);
            }
            other if other.starts_with("video:") => {
                let event = AppEvent::PlayVideo { url: other["video:".len()..].to_string(), poster: String::new(), title: "Video thử".into() };
                self.on_app_event(None, &event, cx);
            }
            "wallet:create" => {
                self.open_wallet(None, cx);
                if let Some(w) = self.wallet_dialog.as_ref().and_then(|w| w.upgrade()) {
                    w.update(cx, |d, cx| d.start_create(cx));
                }
            }
            // toast — bong bóng thông báo mẫu cạnh nút hộp thư (chụp ảnh UI).
            "toast" => self.inbox.update(cx, |n, cx| n.demo_toast(cx)),
            // bookmark-fly / wallet-fly / calendar-fly — hiệu ứng bay vào nút trên thanh tiêu đề.
            "bookmark-fly" => {
                self.last_click.set(gpui::point(px(800.), px(600.)));
                self.start_fly(FlyTarget::Inbox, cx);
            }
            "wallet-fly" => {
                self.last_click.set(gpui::point(px(800.), px(600.)));
                self.start_fly(FlyTarget::Wallet, cx);
            }
            "scheduled-fly" => {
                self.last_click.set(gpui::point(px(800.), px(600.)));
                self.start_fly(FlyTarget::Scheduled, cx);
            }
            "calendar-fly" => {
                self.last_click.set(gpui::point(px(800.), px(600.)));
                self.start_fly(FlyTarget::Calendar, cx);
            }
            // stranger:<uid> — giả lập vừa huỷ kết bạn (chỉ đổi UI, không gọi server) để kiểm tra nhãn.
            other if other.starts_with("stranger:") => {
                let uid = other.trim_start_matches("stranger:").to_string();
                self.conv_list.update(cx, |list, cx| list.set_stranger(&uid, true, cx));
                self.chat.update(cx, |chat, cx| chat.set_stranger(&uid, true, cx));
            }
            "schedule" => self.chat.update(cx, |chat, cx| chat.open_schedule(cx)),
            // inbox:<unread|mentions|bookmarks|reminders|scheduled|requests> — mở sẵn một tab.
            other if other.starts_with("inbox:") => {
                let tab = other.trim_start_matches("inbox:").to_string();
                let (accounts, notifiers) = (self.account_refs(), self.inbox_notifiers());
                let dialog = cx.new(|cx| super::inbox::InboxDialog::new(accounts, notifiers, cx));
                dialog.update(cx, |d, cx| d.debug_select(&tab, cx));
                self.push_modal(dialog, cx);
            }
            "menu" => self.chat.update(cx, |chat, cx| chat.open_menu_for_last(cx)),
            // logout — hộp xác nhận đăng xuất; logout! — đăng xuất luôn (thử luồng dọn trạng thái).
            "logout" => self.confirm_logout(self.kind(), cx),
            "logout!" => self.logout(cx),
            // vault — hộp nhập mã kho bảo mật (Lotus); vault:<mã> — mở kho luôn (chụp ảnh màn kho).
            other if other == "vault" || other.starts_with("vault:") => {
                let pin = other.strip_prefix("vault:").unwrap_or("").to_string();
                self.conv_list.update(cx, |list, cx| list.debug_vault(&pin, cx));
            }
            // convmenu[:mute|invite] — menu chuột phải của hội thoại thứ 2 trong sidebar (+ flyout).
            other if other.starts_with("convmenu") => {
                let sub = other.strip_prefix("convmenu:").unwrap_or("").to_string();
                self.conv_list.update(cx, |list, cx| list.debug_open_menu(&sub, cx));
            }
            // picker:emoji|sticker|gif — mở bảng chọn; plus — menu [+]; pins — danh sách tin ghim; pin-jump — nhảy tới tin ghim cuối; attach:<path>,… — khay file chờ gửi.
            other if other.starts_with("picker:") || other.starts_with("attach:") || other == "plus" || other == "pins" || other == "pin-jump" || other == "readers" || other == "addtogroup" || other == "forward" || other == "select" || other == "edit" || other.starts_with("type:") => {
                let what = other.to_string();
                self.chat.update(cx, |chat, cx| chat.debug_open(&what, cx));
            }
            other if other.starts_with("viewer:") => {
                // viewer:<url1>,<url2>,… — mở lightbox với các ảnh này.
                let urls: Vec<String> = other["viewer:".len()..].split(',').map(str::to_string).collect();
                self.on_app_event(None, &AppEvent::ViewImages { full: urls.clone(), thumb: urls, index: 0 }, cx);
            }
            other if other.starts_with("file:") => {
                // file:<url>|<tên file> — mở popup xem file (FileViewer).
                let (url, name) = other["file:".len()..].split_once('|').unwrap_or((&other["file:".len()..], "file"));
                let ext = name.rsplit_once('.').map(|(_, e)| e.to_string()).unwrap_or_default();
                let event = AppEvent::ViewFile { url: url.to_string(), name: name.to_string(), ext, size: 0 };
                self.on_app_event(None, &event, cx);
            }
            other if other.starts_with("openwith:") => {
                // openwith:<url>|<tên file> — hộp "Mở bằng ứng dụng" (luôn hiện hộp chọn).
                let (url, name) = other["openwith:".len()..].split_once('|').unwrap_or((&other["openwith:".len()..], "file"));
                let ext = name.rsplit_once('.').map(|(_, e)| e.to_string()).unwrap_or_default();
                super::open_with::open_file(url.to_string(), name.to_string(), ext, true, cx);
            }
            other if other.starts_with("jump:") => {
                // jump:<msgId> — cuộn tới một tin trong hội thoại đang mở.
                let msg_id = other["jump:".len()..].to_string();
                self.chat.update(cx, |chat, cx| chat.scroll_to_message(msg_id, String::new(), cx));
            }
            other => {
                if let Some(uid) = other.strip_prefix("profile:") {
                    self.on_app_event(None, &AppEvent::profile(uid), cx);
                }
            }
        }
    }

    // ---- dữ liệu -------------------------------------------------------------------------

    fn refresh_conversations(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.api_for(cx, move || client.conversations(), |this, result, cx| {
            // Chưa nạp được lần nào (máy chủ của kênh không trả lời) → thử lại, không để danh sách trống mãi.
            if result.is_err() && this.logged_in && !this.auto_opened {
                this.after_for(cx, Duration::from_secs(5), |this, cx| {
                    if this.logged_in && !this.auto_opened {
                        this.refresh_conversations(cx);
                    }
                });
            }
            if let Ok(convs) = result {
                this.conv_list.update(cx, |list, cx| list.set_conversations(&convs, cx));
                // Dev: `ZACORD_OPEN_THREAD=<convId>` mở sẵn một hội thoại khi khởi động.
                if !this.auto_opened {
                    this.auto_opened = true;
                    this.inbox.update(cx, |n, cx| n.refresh_all(cx));
                    if let Ok(id) = std::env::var("ZACORD_OPEN_THREAD") {
                        this.conv_list.update(cx, |list, cx| list.open_by_id(&id, cx));
                    }
                    // Dev (thay cho harness preview của bản Qt): `ZACORD_OPEN_DIALOG=settings|contacts|
                    // inbox|menu|profile:<uid>|picker:<tab>|plus|attach:<path>` mở sẵn một dialog/menu sau khi nạp xong, để chụp ảnh UI.
                    if let Ok(what) = std::env::var("ZACORD_OPEN_DIALOG") {
                        this.after_for(cx, Duration::from_secs(3), move |this, cx| this.debug_open(&what, cx));
                    }
                }
            }
        });
    }

    /// Đồng bộ trạng thái GHIM từ server (2 chiều): tải /pinned-conversations rồi reconcile vào
    /// sidebar + nút header.
    fn reconcile_pins(&mut self, cx: &mut Context<Self>) {
        let client = self.client.clone();
        self.api_for(cx, move || client.pinned_conversations(), |this, result, cx| {
            // lỗi mạng/chưa đăng nhập → bỏ qua, lần sau thử lại
            let Ok(ids) = result else { return };
            this.conv_list.update(cx, |list, cx| list.sync_pinned(ids.into_iter().collect::<HashSet<_>>(), cx));
            this.sync_pin_button(cx);
        });
        self.reconcile_folders(cx);
    }

    /// Telegram: thư mục chat đặt trên Telegram (Cài đặt → Thư mục chat) → thư mục trên rail. Chạy cùng nhịp
    /// đồng bộ ghim (lúc đăng nhập, định kỳ, và khi máy chủ báo thư mục đổi).
    fn reconcile_folders(&mut self, cx: &mut Context<Self>) {
        if self.client.kind() != AccountKind::Telegram {
            return;
        }
        let client = self.client.clone();
        self.api_for(cx, move || client.folders(), |this, result, cx| {
            let Ok(folders) = result else { return };
            this.conv_list.update(cx, |list, cx| list.sync_server_folders(&folders, cx));
        });
    }

    /// Trạng thái kho bảo mật từ server (có mã chưa, hội thoại nào đang ẩn) → sidebar. Chỉ Lotus Chat.
    fn reconcile_vault(&mut self, cx: &mut Context<Self>) {
        if !self.client.is_lotus() {
            return;
        }
        let client = self.client.clone();
        self.api_for(cx, move || client.secure_folder_status(), |this, result, cx| {
            let Ok(status) = result else { return };
            this.conv_list.update(cx, |list, cx| list.set_vault_status(&status, cx));
        });
    }

    /// Nút 📌 header phản ánh trạng thái ghim của hội thoại đang mở.
    fn sync_pin_button(&mut self, cx: &mut Context<Self>) {
        let current = self.chat.read(cx).current_thread().to_string();
        if current.is_empty() {
            return;
        }
        let pinned = self.conv_list.read(cx).is_pinned(&current);
        self.chat.update(cx, |chat, cx| chat.set_pin_active(pinned, cx));
    }

    fn on_server_event(&mut self, event: ServerEvent, cx: &mut Context<Self>) {
        match event {
            // Tin mới → thêm vào chat (nếu đang mở) + cập nhật hội thoại + badge chưa đọc.
            ServerEvent::Message(m) => self.on_message_received(m, cx),
            ServerEvent::Edited(m) => {
                self.chat.update(cx, |chat, cx| chat.apply_edit(&m, cx));
                self.conv_list.update(cx, |list, cx| list.apply_edit(&m, cx));
            }
            // Thu hồi: đổi nội dung tin đang hiển thị thành "đã thu hồi".
            ServerEvent::Undo { conv_id, cli_msg_id, msg_id } => {
                self.chat.update(cx, |chat, cx| chat.mark_undone(&conv_id, &cli_msg_id, &msg_id, cx));
            }
            // Server resolve xong tên/avatar → CẬP NHẬT TẠI CHỖ (không reload list/chat → không nháy).
            ServerEvent::Directory(data) => {
                let parse = |key: &str| -> HashMap<String, (String, String)> {
                    data.get(key)
                        .and_then(Value::as_object)
                        .map(|o| o.iter().map(|(k, e)| (k.clone(), (jstr(e, "name"), jstr(e, "avatar")))).collect())
                        .unwrap_or_default()
                };
                let (profiles, groups) = (parse("profiles"), parse("groups"));
                if !profiles.is_empty() {
                    self.conv_list.update(cx, |list, cx| list.apply_profiles(&profiles, cx));
                    self.chat.update(cx, |chat, cx| chat.apply_profiles(&profiles, cx));
                }
                if !groups.is_empty() {
                    self.conv_list.update(cx, |list, cx| list.apply_groups(&groups, cx));
                    let chat_kind = self.kind();
                    self.chat.update(cx, |chat, cx| {
                        let open = chat.current_thread().to_string();
                        let no_alias = super::conversation_list::conv_alias(chat_kind, &open).is_empty();
                        if let Some((name, _)) = groups.get(&open).filter(|(name, _)| no_alias && !name.is_empty()) {
                            chat.set_title(&open, name.clone(), cx);
                        }
                    });
                }
                for changed in [&profiles, &groups] {
                    self.info_panel.update(cx, |panel, cx| panel.apply_identity(changed, cx));
                }
            }
            // Ai đó bày tỏ / gỡ cảm xúc → vẽ lại chip của tin đó (nếu đang hiển thị).
            ServerEvent::Reaction { msg_id, cli_msg_id, reactions, .. } => {
                self.chat.update(cx, |chat, cx| chat.apply_reactions(&msg_id, &cli_msg_id, reactions, cx));
            }
            ServerEvent::Unread(items) => self.conv_list.update(cx, |list, cx| list.apply_unread(&items, cx)),
            ServerEvent::Mute(conv_id, until) => self.conv_list.update(cx, |list, cx| list.apply_server_mute(&conv_id, until, cx)),
            // Ghim/bỏ ghim ở thiết bị khác → đồng-bộ-lại ngay (không chờ poll 45s).
            ServerEvent::PinChanged => self.reconcile_pins(cx),
            ServerEvent::PinnedMessagesChanged(conv_id) => {
                self.chat.update(cx, |chat, cx| chat.pinned_changed(&conv_id, cx));
            }
            ServerEvent::Seen(conv_id) => self.chat.update(cx, |chat, cx| chat.seen_changed(&conv_id, cx)),
            // Kho bảo mật đổi (ở đây hoặc thiết bị khác) → nạp lại danh sách ẩn.
            ServerEvent::SecureFolderChanged => self.reconcile_vault(cx),
            ServerEvent::Friendship { ids, is_friend } => {
                for uid in ids {
                    self.on_app_event(None, &AppEvent::FriendshipChanged { uid, is_friend }, cx);
                }
            }
            // Tiến độ tải tệp lên Zalo → dòng "Đang gửi… N%" trên ô nhập.
            ServerEvent::UploadProgress { upload_id, sent, total } => {
                self.chat.update(cx, |chat, cx| chat.on_upload_progress(&upload_id, sent, total, cx));
            }
            // Ảnh / video / file vừa lưu về máy → sidebar hiện dấu "đã lưu" ngay (hội thoại đang mở).
            ServerEvent::MediaSaved { conv_id } => {
                if conv_id == self.chat.read(cx).current_thread() {
                    self.info_panel.update(cx, |panel, cx| panel.refresh_local(cx));
                }
            }
            ServerEvent::StateChanged(_) => {}
            // SSE kết nối lại sau khi rớt → bù tin đã lỡ: nạp lại danh sách hội thoại + thread đang mở
            // (realtime chỉ đẩy tin MỚI, nên phải reconcile qua REST).
            ServerEvent::Reconnected => {
                self.reconcile_vault(cx);
                self.refresh_conversations(cx);
                self.inbox.update(cx, |n, cx| n.refresh_all(cx));
                self.chat.update(cx, |chat, cx| chat.reload_current(cx));
            }
        }
    }

    fn on_message_received(&mut self, m: Message, cx: &mut Context<Self>) {
        // Hội thoại trong kho bảo mật đang khoá (Lotus): không badge, không preview, không thông báo.
        if self.conv_list.read(cx).is_vault_locked(&m.conv_id) {
            return;
        }
        let is_open = m.conv_id == self.chat.read(cx).current_thread();
        self.chat.update(cx, |chat, cx| chat.append_if_current(&m, cx));
        // chỉ tăng badge khi KHÔNG đang mở; sự kiện vào/rời nhóm (Zalo group.event, Lotus service) không
        // tính là chưa đọc. Lotus: không tự cộng — số chưa đọc do máy chủ báo (ServerEvent::Unread).
        // Tin của chính mình (chuyển tiếp, gửi từ máy khác) cũng không tính.
        let mine = self.chat.read(cx).is_mine(&m);
        let counts_unread = !is_open && !mine && !m.lotus && m.r#type != "group.event";
        self.conv_list.update(cx, |list, cx| list.bump_conversation(&m, counts_unread, cx));
        self.inbox.update(cx, |n, cx| n.on_message(&m, is_open, cx));
        if is_open {
            // Sidebar phải: tin ảnh/file/link mới (kể cả của mình vừa gửi) → cập nhật block ngay.
            self.info_panel.update(cx, |panel, cx| panel.on_new_message(&m, cx));
            // đang mở → đã đọc luôn
            let (client, conv_id) = (self.client.clone(), m.conv_id.clone());
            ui::api_detached(cx, move || client.mark_read(&conv_id, 0));
        }
    }

    // ---- mở hội thoại --------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn open_thread(
        &mut self,
        thread_id: String,
        ty: ThreadType,
        title: String,
        unread: i64,
        avatar_url: String,
        is_oa: bool,
        is_stranger: bool,
        cx: &mut Context<Self>,
    ) {
        self.chat.update(cx, |chat, cx| {
            chat.open_thread(thread_id.clone(), ty, title.clone(), unread, is_oa, is_stranger, cx)
        });
        self.sync_pin_button(cx);
        self.conv_list.update(cx, |list, cx| list.set_selected(&thread_id, cx));
        // Sidebar phải: chat 1-1 → info user + media; nhóm → info nhóm + thành viên.
        self.info_panel.update(cx, |panel, cx| match ty {
            ThreadType::User => panel.show_user(thread_id, title, avatar_url, is_oa, is_stranger, cx),
            ThreadType::Group => panel.show_group(thread_id, title, avatar_url, cx),
        });
        self.info_panel_ready = true;
        self.pending_focus = Some(self.chat.read(cx).input_focus_handle(cx));
        cx.notify();
    }

    fn on_conv_list_event(&mut self, _: Entity<ConversationList>, event: &ConvListEvent, cx: &mut Context<Self>) {
        match event {
            // Hội thoại được chọn → mở trong khu chat (kèm số chưa đọc để dựng vạch "MỚI").
            ConvListEvent::Selected { thread_id, ty, title, unread, avatar_url, is_oa, is_stranger, .. } => {
                self.open_thread(
                    thread_id.clone(),
                    *ty,
                    title.clone(),
                    *unread,
                    avatar_url.clone(),
                    *is_oa,
                    *is_stranger,
                    cx,
                );
            }
            // "Bạn bè" → mở danh bạ; chọn một người → mở DM.
            ConvListEvent::FriendsRequested => {
                let dialog = cx.new(|cx| ContactsDialog::new(self.client.clone(), cx));
                self.push_modal(dialog, cx);
            }
            // "Tạo nhóm" → đặt tên + chọn người; tạo xong mở luôn nhóm.
            ConvListEvent::CreateGroupRequested => {
                let dialog = cx.new(|cx| CreateGroupDialog::new(self.client.clone(), cx));
                self.push_modal(dialog, cx);
            }
            // Bánh răng → mở popup Cài đặt (mục "Dữ liệu" có đồng bộ tin cũ từ điện thoại).
            ConvListEvent::SettingsRequested => {
                let dialog = cx.new(|cx| SettingsDialog::new(self.client_of(AccountKind::Zalo), self.client_of(AccountKind::Telegram), cx));
                self.push_modal(dialog, cx);
            }
            // Hội thoại mới chưa rõ tên/avatar → tải lại /conversations (debounce, gộp nhiều lần).
            // Menu chuột phải sidebar → ghim/bỏ ghim (chung luồng với nút 📌 header).
            ConvListEvent::TogglePin { thread_id, ty } => {
                self.on_app_event(None, &AppEvent::TogglePin { thread_id: thread_id.clone(), ty: *ty }, cx);
            }
            ConvListEvent::OpenProfile { uid, name, avatar } => {
                let event = AppEvent::OpenProfile {
                    uid: uid.clone(),
                    name: name.clone(),
                    avatar: avatar.clone(),
                    source: FriendSource::Chat,
                };
                self.on_app_event(None, &event, cx);
            }
            // Đặt/xoá biệt danh → đổi tiêu đề header + sidebar phải nếu đang mở đúng hội thoại đó.
            ConvListEvent::Renamed { thread_id, title } => {
                self.chat.update(cx, |chat, cx| chat.set_title(thread_id, title.clone(), cx));
                self.info_panel.update(cx, |panel, cx| panel.set_name(thread_id, title.clone(), cx));
            }
            ConvListEvent::Unfriended { thread_id } => {
                self.chat.update(cx, |chat, cx| chat.set_stranger(thread_id, true, cx));
                self.info_panel.update(cx, |panel, cx| panel.set_stranger(thread_id, true, cx));
            }
            ConvListEvent::NoteChanged => self.info_panel.update(cx, |_, cx| cx.notify()),
            ConvListEvent::EditFolder { folder_id, add_conv } => self.open_folder_editor(folder_id.clone(), add_conv.clone(), cx),
            // Hội thoại đang mở vừa bị khoá vào kho bảo mật → đóng khu chat + sidebar phải.
            ConvListEvent::CloseThread { thread_id } => {
                if self.chat.read(cx).current_thread() == thread_id {
                    self.chat.update(cx, |chat, cx| chat.close_thread(cx));
                    self.info_panel_ready = false;
                    cx.notify();
                }
            }
            ConvListEvent::LogoutRequested => self.confirm_logout(self.kind(), cx),
            ConvListEvent::NeedsRefresh => {
                if !self.refresh_scheduled {
                    self.refresh_scheduled = true;
                    self.after_for(cx, Duration::from_millis(1500), |this, cx| {
                        this.refresh_scheduled = false;
                        this.refresh_conversations(cx);
                    });
                }
            }
        }
    }

    /// Xử lý `AppEvent` từ khu chat, sidebar phải và mọi dialog. `source` = dialog phát (nếu có).
    fn on_app_event(&mut self, source: Option<EntityId>, event: &AppEvent, cx: &mut Context<Self>) {
        // Sự kiện của một tài khoản cụ thể (Hộp thư đến / Lịch / Ví QR gộp các kênh) → chuyển sang tài khoản đó.
        if let AppEvent::InAccount { kind, event } = event {
            self.activate_pane(*kind, cx);
            return self.on_app_event(source, event, cx);
        }
        // Nhảy tới tin của tài khoản khác (src.account = "zalo" | "lotus" | "telegram").
        if let AppEvent::JumpToMessage(src) = event {
            if let Some(kind) = AccountKind::from_slug(&jstr(src, "account")) {
                self.activate_pane(kind, cx);
            }
        }
        match event {
            AppEvent::InAccount { .. } => {} // đã xử lý ở trên
            AppEvent::CloseModal => {
                // Đóng TRỄ một nhịp: gỡ modal là huỷ entity của dialog, mọi sự kiện nó phát SAU
                // CloseModal trong cùng lượt (kết quả, yêu cầu sửa/xoá…) sẽ mất nếu gỡ ngay.
                if let Some(id) = source {
                    cx.defer(move |cx| {
                        if let Some(main) = cx.try_global::<ModalHost>().and_then(|h| h.0.upgrade()) {
                            main.update(cx, |this, cx| this.close_modal(id, cx));
                        }
                    });
                }
            }
            AppEvent::OpenDm { uid, name } => {
                self.close_all_modals(cx);
                let title = if name.is_empty() { uid.clone() } else { name.clone() };
                self.open_thread(uid.clone(), ThreadType::User, title, 0, String::new(), false, false, cx);
            }
            // Mở một nhóm (nhóm chung từ sidebar / hồ sơ).
            AppEvent::OpenGroup { gid, name } => {
                self.close_all_modals(cx);
                let title = if name.is_empty() { gid.clone() } else { name.clone() };
                self.open_thread(gid.clone(), ThreadType::Group, title, 0, String::new(), false, false, cx);
            }
            // Click avatar/tên người gửi → mở hồ sơ (kết bạn/nhắn tin).
            AppEvent::OpenProfile { uid, name, avatar, source } => {
                let (client, uid, name, avatar) = (self.client.clone(), uid.clone(), name.clone(), avatar.clone());
                let source = source.clone();
                let dialog =
                    cx.new(|cx| UserProfileDialog::new(client, uid, cx).with_hint(name, avatar, cx).with_source(source));
                self.push_modal(dialog, cx);
            }
            // Bay tới tin gốc của một nhắc hẹn: mở hội thoại (nếu chưa mở) rồi cuộn tới + nháy sáng tin.
            AppEvent::JumpToMessage(src) => {
                let conv_id = jstr(src, "convId");
                if conv_id.is_empty() {
                    return;
                }
                self.close_all_modals(cx);
                let ty = ThreadType::from_str(&jstr(src, "type"));
                let name = jstr(src, "name");
                let title = if name.is_empty() { conv_id.clone() } else { name };
                if self.chat.read(cx).current_thread() != conv_id {
                    self.open_thread(conv_id, ty, title, 0, String::new(), false, false, cx);
                }
                let (msg_id, cli_msg_id) = (jstr(src, "msgId"), jstr(src, "cliMsgId"));
                self.chat.update(cx, |chat, cx| chat.scroll_to_message(msg_id, cli_msg_id, cx));
            }
            AppEvent::RefreshConversations => self.refresh_conversations(cx),
            AppEvent::OpenWallet(select) => self.open_wallet(*select, cx),
            AppEvent::WalletChanged => self.info_panel.update(cx, |panel, cx| panel.reload_bank(cx)),
            AppEvent::Login(kind) => {
                self.with_account(*kind, cx, |this, cx| this.open_login(cx));
                // `with_account` trả focus về chỗ cũ → đưa lại cho hộp vừa mở.
                if let Some(top) = self.modals.last() {
                    self.pending_focus = Some(top.focus.clone());
                }
                cx.notify();
            }
            AppEvent::OpenBankLookupSettings => {
                let dialog = cx.new(|cx| SettingsDialog::new(self.client_of(AccountKind::Zalo), self.client_of(AccountKind::Telegram), cx).with_bank_page());
                self.push_modal(dialog, cx);
            }
            AppEvent::BankLookupKeysChanged => self.chat.update(cx, |chat, cx| chat.retry_bank_holders(cx)),
            AppEvent::FlyTo(target) => self.start_fly(*target, cx),
            AppEvent::FriendshipChanged { uid, is_friend } => {
                let (uid, stranger) = (uid.clone(), !*is_friend);
                self.conv_list.update(cx, |list, cx| list.set_stranger(&uid, stranger, cx));
                self.chat.update(cx, |chat, cx| chat.set_stranger(&uid, stranger, cx));
                self.info_panel.update(cx, |panel, cx| panel.set_stranger(&uid, stranger, cx));
                // Đồng bộ lại toàn bộ với server (hội thoại có thể đang dùng id khác của cùng người).
                self.refresh_conversations(cx);
            }
            AppEvent::PlayVideo { url, poster, title } => {
                // Có bản lưu trên máy → phát từ file (nhanh, không phụ thuộc link Zalo).
                let source = crate::bridge::local_media::path_for(url)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| url.clone());
                let dialog = cx.new(|cx| {
                    crate::ui::video_viewer::VideoViewer::new(source, poster.clone(), title.clone(), cx)
                });
                self.push_modal(dialog, cx);
            }
            AppEvent::ViewImages { full, thumb, index } => {
                let dialog = cx.new(|cx| ImageViewer::new(full.clone(), thumb.clone(), *index, cx));
                self.push_modal(dialog, cx);
            }
            AppEvent::ViewFile { url, name, ext, size } => {
                let dialog = cx.new(|cx| FileViewer::new(url.clone(), name.clone(), ext.clone(), *size, cx));
                self.push_modal(dialog, cx);
            }
            // Nút 📌 header → ghim/bỏ ghim hội thoại đang mở: cập nhật UI (local) NGAY, đồng thời đồng bộ
            // lên Zalo (/pin-conversation) để ghim bền & hiện trên điện thoại/máy khác.
            AppEvent::TogglePin { thread_id, ty } => {
                let pinned = self.conv_list.update(cx, |list, cx| list.toggle_pin(thread_id, cx));
                // Có thể ghim từ menu sidebar cho hội thoại KHÔNG đang mở → chỉ đồng bộ nút header theo
                // hội thoại hiện tại.
                self.sync_pin_button(cx);
                let (client, thread_id, ty) = (self.client.clone(), thread_id.clone(), *ty);
                ui::api_detached(cx, move || client.pin_conversation(&thread_id, ty, pinned));
            }
            // Nút "Thành viên" ở header → đóng/mở sidebar phải; nhớ lựa chọn cho các lần mở sau.
            // Khung hẹp → bật/tắt POPUP (không đổi lựa chọn đã lưu của chế độ rộng).
            AppEvent::ToggleInfoPanel => {
                if self.compact {
                    self.info_overlay_open = !self.info_overlay_open;
                } else {
                    self.info_panel_open = !self.info_panel_open;
                    settings::set("infoPanelOpen", self.info_panel_open.into());
                }
                cx.notify();
            }
        }
    }

    // ---- render --------------------------------------------------------------------------

    /// Mở hộp thoại tạo (`folder_id` None) / sửa thư mục hội thoại.
    fn open_folder_editor(&mut self, folder_id: Option<String>, add_conv: Option<String>, cx: &mut Context<Self>) {
        let (folder, catalog) = {
            let list = self.conv_list.read(cx);
            let folder = folder_id.as_ref().and_then(|id| list.folders().iter().find(|f| &f.id == id).cloned());
            (folder, list.conv_catalog())
        };
        let kind = self.client.kind();
        let editor = cx.new(|cx| FolderEditor::new(folder, add_conv, catalog, kind, cx));
        cx.subscribe(&editor, |this, _, event: &FolderEdit, cx| match event {
            FolderEdit::Save(folder) => {
                let (folder, id) = (folder.clone(), folder.id.clone());
                this.conv_list.update(cx, |list, cx| {
                    list.upsert_folder(folder, cx);
                    list.set_active_folder(Some(id), cx);
                });
            }
            FolderEdit::Delete { id, name } => this.confirm_delete_folder(id.clone(), name.clone(), cx),
        })
        .detach();
        ui::open_modal(editor, cx);
    }

    fn confirm_delete_folder(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        let dialog = cx.new(|cx| {
            super::message_dialogs::ConfirmDialog::new(
                "Xoá thư mục",
                format!("Xoá thư mục “{name}”? Các hội thoại bên trong KHÔNG bị xoá — chỉ bỏ cách phân loại này."),
                "Xoá thư mục",
                true,
                cx,
            )
        });
        cx.subscribe(&dialog, move |this, _, _: &super::message_dialogs::Confirmed, cx| {
            let id = id.clone();
            this.conv_list.update(cx, |list, cx| list.delete_folder(&id, cx));
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    /// Một ô trên rail: icon (khung bo góc, sáng khi đang chọn) + vạch chọn bên trái + badge chưa đọc + tên.
    fn rail_item(
        id: impl Into<gpui::ElementId>,
        icon: AnyElement,
        label: Option<String>,
        active: bool,
        accent: u32,
        (loud, muted): (i64, i64),
    ) -> gpui::Stateful<gpui::Div> {
        // Có tin chưa đọc ở hội thoại bật thông báo → badge đỏ (chỉ đếm những tin đó); chỉ còn hội thoại
        // tắt âm → badge xám với số của chúng.
        let (unread, badge_bg) = if loud > 0 { (loud, theme::RED) } else { (muted, theme::GREY_BTN) };
        div()
            .id(id)
            .relative()
            .w(px(RAIL_W))
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(3.))
            .cursor_pointer()
            // Vạch chọn kiểu Discord ở mép trái.
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px(if active { 8. } else { 18. }))
                    .w(px(4.))
                    .h(px(if active { 32. } else { 0. }))
                    .rounded_r(px(4.))
                    .bg(rgb(theme::WHITE)),
            )
            .child(
                div()
                    .relative()
                    .size(px(48.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .group("rail-tile")
                    .rounded(px(if active { 16. } else { 24. }))
                    .bg(rgb(if active { accent } else { theme::BG_CHAT }))
                    .hover(|s| s.rounded(px(16.)).bg(rgb(accent)))
                    .child(icon)
                    .when(unread > 0, |d| {
                        d.child(
                            div()
                                .absolute()
                                .top(px(-4.))
                                .right(px(-4.))
                                .min_w(px(18.))
                                .h(px(18.))
                                .px(px(4.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(9.))
                                .border_2()
                                .border_color(rgb(theme::BG_RAIL))
                                .bg(rgb(badge_bg))
                                .text_size(px(10.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(theme::WHITE))
                                .child(SharedString::from(if unread > 99 { "99+".to_string() } else { unread.to_string() })),
                        )
                    }),
            )
            .when_some(label, |d, label| {
                d.child(
                    div()
                        .w(px(RAIL_W - 6.))
                        .text_center()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(rgb(if active { theme::WHITE } else { theme::TEXT_MUTED }))
                        .child(SharedString::from(label)),
                )
            })
    }

    fn render_guild_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let list = self.conv_list.read(cx);
        let active = list.active_folder().map(str::to_string);
        let folders: Vec<(super::chat_folders::ChatFolder, (i64, i64))> =
            list.folders().iter().map(|f| (f.clone(), list.folder_unread(Some(f)))).collect();
        let menu_folder = self.rail_menu.as_ref().map(|(id, _)| id.clone());

        // Icon tài khoản: Zalo, Lotus Chat rồi Telegram. Bấm → hiện tài khoản đó với mọi hội thoại (đang chia
        // đôi: thế chỗ khung đang dùng nếu chưa nằm ở khung nào); badge = số chưa đọc của riêng tài khoản đó
        // (kể cả khi đang ẩn).
        let current = self.kind();
        let side_pane = (self.split_shown && !self.split_empty).then(|| self.other_pane());
        let accounts: Vec<AnyElement> = AccountKind::ALL
            .into_iter()
            .map(|kind| {
                let is_current = kind == current;
                let logged_in = self.is_logged_in(kind);
                let unread = if logged_in { self.account_list(kind).read(cx).folder_unread(None) } else { (0, 0) };
                // Nền ô khi chọn / rê chuột = màu thương hiệu của dịch vụ.
                let (id, label, accent) = (("rail-account", kind.index()), kind.short_name(), kind.accent());
                let tip = format!("{} — tất cả hội thoại", kind.service_name());
                // Đã đăng nhập + có hồ sơ → avatar của tài khoản (biết ngay đang dùng tài khoản nào), kèm logo
                // dịch vụ nhỏ ở góc dưới; chưa có → logo Zalo / Lotus Chat (mờ đi khi chưa đăng nhập).
                let identity = logged_in.then(|| self.account_list(kind).read(cx).account_identity()).flatten();
                let tip = match (&identity, logged_in) {
                    (Some((_, name)), _) => format!("{} — {name}", kind.service_name()),
                    (None, true) => tip,
                    (None, false) => format!("{} — chưa đăng nhập", kind.service_name()),
                };
                let pin = self.split_pins[kind.index()];
                let tip = match pin {
                    Some(0) => format!("{tip} · ghim khung trái khi chia đôi"),
                    Some(_) => format!("{tip} · ghim khung phải khi chia đôi"),
                    None if self.split_shown && logged_in => format!("{tip} · kéo vào một khung để ghim bên đó"),
                    None => tip,
                };
                let ghost = self.tile_icons[kind.index()][usize::from(self.scale_factor > 1.25)].clone();
                let tile = match identity {
                    Some((avatar, name)) => div()
                        .relative()
                        .size(px(44.))
                        .child(images::avatar(&avatar, &name, 44.0, cx))
                        // Viền màu nền rail tách logo khỏi avatar; ảnh vẽ đúng 22px (không co giãn → nét).
                        .child(
                            div()
                                .absolute()
                                .right(px(-6.))
                                .bottom(px(-6.))
                                .p(px(2.))
                                .rounded(px(8.))
                                .bg(rgb(theme::BG_RAIL))
                                .child(
                                    img(self.badge_icons[kind.index()][usize::from(self.scale_factor > 1.25)].clone())
                                    .size(px(BADGE_LOGO))
                                    .flex_none(),
                                ),
                        )
                        .into_any_element(),
                    None => img(self.tile_icons[kind.index()][usize::from(self.scale_factor > 1.25)].clone())
                        .size(px(44.))
                        .rounded(px(12.))
                        .object_fit(ObjectFit::Cover)
                        .when(!logged_in, |i| i.opacity(0.45))
                        .into_any_element(),
                };
                Self::rail_item(
                    id,
                    tile,
                    Some(label.into()),
                    is_current && (active.is_none() || !logged_in),
                    accent,
                    unread,
                )
                // Đang xem một thư mục của tài khoản này, hoặc tài khoản này đang hiện ở khung còn lại khi chia đôi
                // → vạch ngắn (kiểu Discord) đánh dấu tài khoản.
                .when((is_current && active.is_some() && logged_in) || side_pane == Some(kind), |d| {
                    d.child(div().absolute().left_0().top(px(18.)).w(px(4.)).h(px(12.)).rounded_r(px(4.)).bg(rgb(theme::WHITE)))
                })
                // Đang ghim: hình hai cột nhỏ ở góc trên trái, cột sáng là bên được ghim.
                .when_some(pin, |d, side| {
                    let half = |on: bool| div().flex_1().h_full().rounded(px(1.)).bg(rgb(if on { theme::WHITE } else { theme::GREY_BTN }));
                    d.child(
                        div()
                            .absolute()
                            .left(px(7.))
                            .top(px(-4.))
                            .w(px(20.))
                            .h(px(16.))
                            .p(px(3.))
                            .flex()
                            .gap(px(2.))
                            .rounded(px(4.))
                            .bg(rgb(theme::BLURPLE))
                            .child(half(side == 0))
                            .child(half(side == 1)),
                    )
                })
                .when(self.split_shown && logged_in, |d| {
                    d.on_drag(DragChannel(kind), move |_, _, _, cx| {
                        let icon = ghost.clone();
                        cx.new(|_| ChannelGhost(icon))
                    })
                })
                .when(logged_in, |d| {
                    d.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            this.rail_menu = None;
                            this.account_menu = Some((kind, e.position));
                            cx.notify();
                        }),
                    )
                })
                // Menu đang mở thì thôi chú thích (nó đè lên menu).
                .when(self.account_menu.is_none(), |d| d.tooltip(ui::tip(tip)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_account(kind, cx);
                    this.conv_list.update(cx, |list, cx| list.set_active_folder(None, cx));
                }))
                .into_any_element()
            })
            .collect();

        let mut items = div().id("rail-folders").flex_1().min_h_0().w_full().overflow_y_scroll().flex().flex_col().items_center().gap(px(10.)).pt(px(2.));
        for (ix, (folder, unread)) in folders.into_iter().enumerate() {
            let is_active = active.as_deref() == Some(folder.id.as_str()) || menu_folder.as_deref() == Some(folder.id.as_str());
            let accent = folder.color_rgb().unwrap_or(theme::BLURPLE);
            let icon_color = if is_active { theme::WHITE } else { folder.color_rgb().unwrap_or(theme::TEXT_MUTED) };
            let (id_click, id_menu) = (folder.id.clone(), folder.id.clone());
            items = items.child(
                Self::rail_item(
                    ("rail-folder", ix),
                    // Rê chuột → nền đổi sang màu thư mục → icon chuyển TRẮNG (cùng màu nền thì icon biến mất).
                    icons::icon(&folder.icon, 24.0, icon_color)
                        .group_hover("rail-tile", |s| s.text_color(rgb(theme::WHITE)))
                        .into_any_element(),
                    Some(folder.name.clone()),
                    is_active,
                    accent,
                    unread,
                )
                .tooltip(ui::tip(folder.name.clone()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let id = id_click.clone();
                    this.conv_list.update(cx, |list, cx| list.set_active_folder(Some(id), cx));
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                        this.rail_menu = Some((id_menu.clone(), e.position));
                        cx.notify();
                    }),
                ),
            );
        }
        // Tạo thư mục.
        items = items.child(
            div()
                .id("rail-add")
                .size(px(48.))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(24.))
                .bg(rgb(theme::BG_CHAT))
                .text_size(px(24.))
                .text_color(rgb(theme::GREEN))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(theme::GREEN)).text_color(rgb(theme::WHITE)).rounded(px(16.)))
                .child("+")
                .tooltip(ui::tip("Tạo thư mục hội thoại"))
                .on_click(cx.listener(|this, _, _, cx| this.open_folder_editor(None, None, cx))),
        );

        div()
            .w(px(RAIL_W))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.))
            .py(px(12.))
            .bg(rgb(theme::BG_RAIL))
            .children(accounts)
            .child(div().flex_none().w(px(32.)).h(px(2.)).rounded(px(1.)).bg(rgb(0x35363c)))
            .child(items)
            // Dưới cùng rail: bật / tắt chia đôi màn hình (hai kênh chat cạnh nhau).
            .child(div().flex_none().w(px(32.)).h(px(2.)).rounded(px(1.)).bg(rgb(0x35363c)))
            .child(self.render_split_toggle(cx))
            .children(self.render_rail_menu(cx))
            .children(self.render_account_menu(cx))
    }

    /// Nút chia đôi màn hình ở cuối rail (đang bật → nền màu nhấn, icon trắng).
    fn render_split_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self.split;
        let pane_name = |ix: usize| {
            let kind = self.split_panes[ix];
            if self.split_empty && kind != self.kind() { "(trống)" } else { kind.service_name() }
        };
        div()
            .id("rail-split")
            .size(px(48.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(if on { 16. } else { 24. }))
            .bg(rgb(if on { theme::BLURPLE } else { theme::BG_CHAT }))
            .cursor_pointer()
            .group("rail-split")
            .hover(|s| s.bg(rgb(theme::BLURPLE)).rounded(px(16.)))
            .child(
                icons::icon("split", 22.0, if on { theme::WHITE } else { theme::TEXT_MUTED })
                    .group_hover("rail-split", |s| s.text_color(rgb(theme::WHITE))),
            )
            .tooltip(ui::tip(if on {
                format!(
                    "Đang chia đôi màn hình {} | {} — bấm để tắt. Bấm kênh khác trên cột này để thay kênh của khung đang dùng.",
                    pane_name(0),
                    pane_name(1)
                )
            } else {
                "Chia đôi màn hình: chat hai kênh cùng lúc (cần đăng nhập ít nhất hai kênh, cửa sổ rộng)".to_string()
            }))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_split(cx)))
    }

    /// Menu chuột phải của icon kênh: ghim vào khung trái / phải khi chia đôi, bỏ ghim.
    fn render_account_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (kind, pos) = self.account_menu?;
        let pin = self.split_pins[kind.index()];
        let mut panel = ConversationList::menu_panel().id("account-menu").w(px(220.)).on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.account_menu = None;
            cx.notify();
        }));
        for (side, key, label) in [(0, "am-left", "Ghim vào khung bên trái"), (1, "am-right", "Ghim vào khung bên phải")] {
            let enabled = pin != Some(side);
            panel = panel.child(ConversationList::menu_item(key, label, enabled, false).when(enabled, |d| {
                d.on_click(cx.listener(move |this, _, _, cx| {
                    this.account_menu = None;
                    this.pin_to_side(kind, side, cx);
                }))
            }));
        }
        if pin.is_some() {
            panel = panel.child(ConversationList::menu_separator()).child(
                ConversationList::menu_item("am-unpin", "Bỏ ghim vị trí", true, false).on_click(cx.listener(move |this, _, _, cx| {
                    this.account_menu = None;
                    this.unpin_side(kind, cx);
                })),
            );
        }
        Some(
            deferred(anchored().position(pos).snap_to_window_with_margin(gpui::Edges::all(px(8.))).child(panel))
                .with_priority(1)
                .into_any_element(),
        )
    }

    /// Menu chuột phải của thư mục trên rail: Sửa · Lên / Xuống · Xoá.
    fn render_rail_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (id, pos) = self.rail_menu.clone()?;
        let list = self.conv_list.read(cx);
        let ix = list.folders().iter().position(|f| f.id == id)?;
        let name = list.folders()[ix].name.clone();
        // Thư mục đồng bộ từ Telegram: chỉ đổi được icon / màu ở đây; tên, nội dung, thứ tự, xoá làm trên Telegram.
        let synced = list.folders()[ix].is_synced();
        let (up, down) = (list.can_move_folder(&id, -1), list.can_move_folder(&id, 1));
        let item = |key: &'static str, label: &'static str, enabled: bool, danger: bool| ConversationList::menu_item(key, label, enabled, danger);
        let close = |this: &mut Self, cx: &mut Context<Self>| {
            this.rail_menu = None;
            cx.notify();
        };
        let (id1, id2, id3, id4) = (id.clone(), id.clone(), id.clone(), id.clone());
        let panel = ConversationList::menu_panel()
            .id("rail-menu")
            .w(px(200.))
            .on_mouse_down_out(cx.listener(move |this, _, _, cx| close(this, cx)))
            .child(item("rm-edit", if synced { "Đổi icon / màu" } else { "Sửa thư mục" }, true, false).on_click(cx.listener(move |this, _, _, cx| {
                close(this, cx);
                this.open_folder_editor(Some(id1.clone()), None, cx);
            })))
            .child(item("rm-up", "Chuyển lên", up, false).when(up, |d| {
                d.on_click(cx.listener(move |this, _, _, cx| {
                    close(this, cx);
                    let id = id2.clone();
                    this.conv_list.update(cx, |list, cx| list.move_folder(&id, -1, cx));
                }))
            }))
            .child(item("rm-down", "Chuyển xuống", down, false).when(down, |d| {
                d.on_click(cx.listener(move |this, _, _, cx| {
                    close(this, cx);
                    let id = id3.clone();
                    this.conv_list.update(cx, |list, cx| list.move_folder(&id, 1, cx));
                }))
            }))
            .child(ConversationList::menu_separator())
            .child(if synced {
                item("rm-synced", "Sửa / xoá trên app Telegram", false, false)
            } else {
                item("rm-delete", "Xoá thư mục", true, true).on_click(cx.listener(move |this, _, _, cx| {
                    close(this, cx);
                    this.confirm_delete_folder(id4.clone(), name.clone(), cx);
                }))
            });
        Some(
            deferred(anchored().position(pos).snap_to_window_with_margin(gpui::Edges::all(px(8.))).child(panel))
                .with_priority(1)
                .into_any_element(),
        )
    }

    /// Khung "Chưa đăng nhập <dịch vụ>" + nút mở hộp đăng nhập QR.
    fn render_login_prompt(&self, cx: &mut Context<Self>) -> AnyElement {
        let kind = self.kind();
        let icon = self.logo_icons[kind.index()].clone();
        div()
            .id("login-prompt")
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .left(px(RAIL_W))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(14.))
            .bg(rgb(theme::BG_CHAT))
            .occlude()
            .child(img(icon).size(px(96.)).rounded(px(24.)).object_fit(ObjectFit::Cover))
            .child(
                div()
                    .text_size(px(20.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child(SharedString::from(format!("Chưa đăng nhập {}", kind.service_name()))),
            )
            .child(
                div()
                    .text_color(rgb(theme::TEXT_MUTED))
                    .child(SharedString::from(format!(
                        "Quét mã QR bằng ứng dụng {} trên điện thoại để xem và nhắn tin ngay trong Zacord.",
                        kind.service_name()
                    ))),
            )
            .child(
                div()
                    .id("login-prompt-btn")
                    .mt(px(6.))
                    .px(px(20.))
                    .py(px(10.))
                    .rounded(px(4.))
                    .bg(rgb(theme::BLURPLE))
                    .text_color(rgb(theme::WHITE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .child("Đăng nhập")
                    .on_click(cx.listener(|this, _, _, cx| this.show_login(cx))),
            )
            .into_any_element()
    }

    fn splitter(id: &'static str) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .w(px(HANDLE_W))
            .h_full()
            .flex_none()
            .bg(rgb(theme::BG_RAIL))
            .cursor_col_resize()
            .hover(|s| s.bg(rgb(theme::BLURPLE)))
    }
}

impl Focusable for MainWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.scale_factor = window.scale_factor();
        if let Some(text) = self.pending_paste.take() {
            let input = self.chat.read(cx).input.clone();
            input.update(cx, |i, cx| i.insert_text(&text, window, cx));
            self.pending_focus = Some(input.read(cx).focus_handle(cx));
        }
        if let Some(focus) = self.pending_focus.take() {
            window.focus(&focus, cx);
        }
        // Bề rộng còn lại cho [chat | info] → quyết định docked hay popup.
        let viewport_w = f32::from(window.viewport_size().width);
        self.normalize_split();
        let split = self.split_active(viewport_w);
        self.split_shown = split;
        let body_w = if split {
            // Khung đang dùng: trái = phần theo tỉ lệ, phải = phần còn lại.
            let (avail, left_w) = self.split_geometry(viewport_w);
            let active_ix = usize::from(self.split_panes[0] != self.kind());
            (if active_ix == 0 { left_w } else { avail - left_w - HANDLE_W }) - self.split_list_w[active_ix]
        } else {
            viewport_w - RAIL_W - self.sidebar_w - HANDLE_W
        };
        // Chia đôi: sidebar phải luôn dạng popup trong khung đang dùng (không đủ chỗ làm cột).
        self.compact = split || body_w - self.info_w - HANDLE_W < MIN_CHAT_W;
        if !self.compact {
            self.info_overlay_open = false; // rộng ra lại → về dạng cột như cũ
        }
        let show_info = !self.compact && self.info_panel_open && self.info_panel_ready;
        let show_overlay = self.compact && self.info_overlay_open && self.info_panel_ready;
        let overlay_w = self.info_w.min(body_w - 48.0).max(220.0);
        let header = self.chat.update(cx, |chat, cx| chat.render_header(cx));
        // Ô tìm kiếm trên thanh tiêu đề tìm cả các kênh chat khác đang đăng nhập.
        let refs = self.account_refs();
        self.search.update(cx, |s, _| s.set_others(refs));
        let main_area: AnyElement = if split {
            self.render_split_panes(viewport_w, show_overlay, overlay_w, cx)
        } else {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
            .child(div().w(px(self.sidebar_w)).h_full().flex_none().child(self.conv_list.clone()))
                .child(Self::splitter("split-sidebar").on_drag(DragSidebar, |_, _, _, cx| cx.new(|_| EmptyView)))
            // Khối bên phải: header (full-width) ở trên, body [chat | info] ở dưới.
                .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(header)
                    // Thanh phát nhạc mini (tự ẩn khi không có gì đang phát) — không phụ thuộc hội thoại.
                    .child(self.player.clone())
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .relative()
                            .flex()
                            .child(div().flex_1().min_w_0().h_full().child(self.chat.clone()))
                            // Chế độ hẹp: sidebar phải nổi đè lên chat (popup) + lớp phủ mờ; bấm lớp phủ
                            // → đóng. Không làm co khung chat.
                            .when(show_overlay, |d| {
                                d.child(
                                    div()
                                        .id("info-overlay-backdrop")
                                        .absolute()
                                        .inset_0()
                                        .bg(theme::alpha(0x000000, 0.35))
                                        .occlude()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                this.info_overlay_open = false;
                                                cx.notify();
                                            }),
                                        ),
                                )
                                .child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .right_0()
                                        .bottom_0()
                                        .w(px(overlay_w))
                                        .border_l_1()
                                        .border_color(rgb(theme::BORDER))
                                        .shadow_lg()
                                        .occlude()
                                        .child(self.info_panel.clone()),
                                )
                            })
                            .when(show_info, |d| {
                                d.child(
                                    Self::splitter("split-info").on_drag(DragInfo, |_, _, _, cx| cx.new(|_| EmptyView)),
                                )
                                .child(
                                    div()
                                        .w(px(self.info_w))
                                        .h_full()
                                        .flex_none()
                                        .border_l_1()
                                        .border_color(rgb(theme::BORDER))
                                        .child(self.info_panel.clone()),
                                )
                            }),
                    ),
            )
                .into_any_element()
        };

        let body = div()
            .id("main-window")
            .track_focus(&self.focus_handle)
            .w_full()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .bg(rgb(theme::BG_CHAT))
            .text_color(rgb(theme::TEXT))
            .text_size(px(14.))
            .font_family(theme::FONT_UI)
            // Ctrl+F: tìm trong hội thoại đang mở (ô tìm kiếm trên thanh tiêu đề); Ctrl+K: tìm toàn bộ.
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let ks = &event.keystroke;
                // Phím tắt mở Clipboard (cấu hình được). Khi phím tắt toàn hệ thống đang bật trên X11 thì
                // phím bị giữ ở root window và đi qua clip_hotkey → HotkeyEvent::InApp; nhánh này phục vụ
                // lúc tắt phím toàn hệ thống / Wayland.
                if ui::keystroke_spec(ks) == ui::clipboard_hotkey(cx) {
                    this.open_clip_popup(window, cx);
                    cx.stop_propagation();
                    return;
                }
                if ks.modifiers.control && !ks.modifiers.alt && (ks.key == "f" || ks.key == "k") && this.modals.is_empty() {
                    let scope = if ks.key == "f" {
                        let chat = this.chat.read(cx);
                        let id = chat.current_thread();
                        (!id.is_empty()).then(|| (id.to_string(), chat.ty, chat.title.to_string()))
                    } else {
                        None
                    };
                    this.search.update(cx, |search, cx| search.focus_with_scope(scope, window, cx));
                    cx.stop_propagation();
                }
            }))
            // Esc đóng popup sidebar phải (chế độ hẹp).
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.info_overlay_open && this.modals.is_empty() {
                    this.info_overlay_open = false;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            // Kéo vách ngăn: nhớ bề rộng cột giữa các lần mở app.
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DragSidebar>, _, cx| {
                this.sidebar_w = (f32::from(event.event.position.x) - RAIL_W).clamp(180.0, 600.0);
                settings::set("sidebarWidth", this.sidebar_w.into());
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DragSplitList>, window, cx| {
                let ix = event.drag(cx).0;
                let (avail, left_w) = this.split_geometry(f32::from(window.viewport_size().width));
                let x = f32::from(event.event.position.x);
                let (start, pane_w) = if ix == 0 { (RAIL_W, left_w) } else { (RAIL_W + left_w + HANDLE_W, avail - left_w - HANDLE_W) };
                this.split_list_w[ix] = (x - start).clamp(160.0, (pane_w - SPLIT_MIN_CHAT).max(160.0));
                settings::set(if ix == 0 { "splitListW.zalo" } else { "splitListW.lotus" }, this.split_list_w[ix].into());
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DragSplitMid>, window, cx| {
                let (avail, _) = this.split_geometry(f32::from(window.viewport_size().width));
                let x = f32::from(event.event.position.x) - RAIL_W;
                // Mỗi khung giữ tối thiểu [danh sách + SPLIT_MIN_CHAT].
                let min_l = this.split_list_w[0] + HANDLE_W + SPLIT_MIN_CHAT;
                let max_l = avail - HANDLE_W - (this.split_list_w[1] + HANDLE_W + SPLIT_MIN_CHAT);
                if max_l > min_l {
                    this.split_ratio = (x.clamp(min_l, max_l) / avail).clamp(0.1, 0.9);
                    settings::set("splitRatio", this.split_ratio.into());
                }
                cx.notify();
            }))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<DragInfo>, window, cx| {
                let total = f32::from(window.viewport_size().width);
                this.info_w = (total - f32::from(event.event.position.x)).clamp(220.0, 520.0);
                settings::set("infoPanelWidth", this.info_w.into());
                cx.notify();
            }))
            .child(self.render_guild_rail(cx))
            .child(main_area)
            // Tài khoản đang hiện chưa đăng nhập → khung mời đăng nhập phủ lên sidebar + khu chat (rail vẫn
            // bấm được để chuyển tài khoản).
            .children((!self.logged_in).then(|| self.render_login_prompt(cx)))
            // Ngăn xếp modal: mỗi dialog một lớp phủ tối, canh giữa.
            .children(self.modals.iter().enumerate().map(|(ix, modal)| {
                div()
                    .id(("modal-layer", ix))
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme::alpha(0x000000, 0.7))
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_top_modal(cx);
                        }),
                    )
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            cx.stop_propagation();
                            this.close_top_modal(cx);
                        }
                    }))
                    .child(modal.view.clone())
            }));
        self.render_frame(body.into_any_element(), window, cx)
    }
}

/// Hai khung chia đôi sau khi người dùng chuyển từ kênh `current` sang kênh `next`: `next` đã nằm ở một khung
/// → giữ nguyên (chỉ đổi khung đang dùng); chưa → vào bên đã ghim, không ghim thì thế chỗ `current`.
fn panes_with(panes: [AccountKind; 2], current: AccountKind, next: AccountKind, pins: &SplitPins) -> [AccountKind; 2] {
    if panes.contains(&next) {
        return panes;
    }
    let ix = pins[next.index()].or_else(|| panes.iter().position(|k| *k == current)).unwrap_or(0);
    let mut out = panes;
    out[ix] = next;
    out
}

/// Hai khung hợp lệ cho kênh đang dùng `current`: nó luôn nằm ở một khung, đúng bên nếu có ghim; khung còn lại
/// chưa đăng nhập (hoặc bị ghim vào bên của `current`) mà có kênh khác đã đăng nhập thì nhường chỗ cho kênh đó.
/// Không có kênh nào nhận chỗ → xem `other_is_empty`.
fn normalized_panes(
    panes: [AccountKind; 2],
    current: AccountKind,
    pins: &SplitPins,
    logged_in: impl Fn(AccountKind) -> bool,
) -> [AccountKind; 2] {
    let at = panes.iter().position(|k| *k == current);
    let mut side = pins[current.index()].or(at).unwrap_or(0);
    // `current` phải sang bên kia theo ghim → kênh đang ở bên kia đổi chỗ với nó.
    let mut other = panes[1 - at.unwrap_or(side)];
    // Kênh hiện được ở khung còn lại khi `current` nằm ở bên `side`.
    let fits = |k: AccountKind, side: usize| k != current && logged_in(k) && pins[k.index()] != Some(side);
    let find = |side: usize| AccountKind::ALL.into_iter().find(|k| fits(*k, side));
    // `current` không ghim mà các kênh kia đều ghim vào bên nó đang đứng → nó nhường bên đó.
    if pins[current.index()].is_none() && find(side).is_none() && find(1 - side).is_some() {
        side = 1 - side;
    }
    if !fits(other, side) {
        other = find(side).unwrap_or(other);
    }
    if side == 0 { [current, other] } else { [other, current] }
}

/// Khung còn lại phải để trống: có kênh khác đã đăng nhập, nhưng đều ghim vào bên của `current`.
fn other_is_empty(panes: [AccountKind; 2], current: AccountKind, pins: &SplitPins, logged_in: impl Fn(AccountKind) -> bool) -> bool {
    let side = usize::from(panes[0] != current);
    let mut others = AccountKind::ALL.into_iter().filter(|k| *k != current && logged_in(*k)).peekable();
    others.peek().is_some() && others.all(|k| pins[k.index()] == Some(side))
}

/// Hai khung + các ghim sau khi ghim `kind` vào `side`; ghim của các kênh khác giữ nguyên (nhiều kênh chung một bên
/// được). Kênh đang ở khung bên kia → hai khung đổi chỗ (kênh bị đẩy sang mà cũng ghim ở `side` thì
/// `normalized_panes` thay nó bằng kênh khác). Chưa nằm ở khung nào → thế chỗ khung `side` khi `show`.
fn pinned_panes(
    mut panes: [AccountKind; 2],
    mut pins: SplitPins,
    kind: AccountKind,
    side: usize,
    show: bool,
) -> ([AccountKind; 2], SplitPins) {
    pins[kind.index()] = Some(side);
    if panes[1 - side] == kind {
        panes.swap(0, 1);
    } else if show {
        panes[side] = kind;
    }
    (panes, pins)
}

/// "zalo:left,lotus:right" ↔ ghim của từng kênh.
fn parse_pins(saved: &str) -> SplitPins {
    let mut pins = SplitPins::default();
    for (slug, side) in saved.split(',').filter_map(|p| p.split_once(':')) {
        if let Some(kind) = AccountKind::from_slug(slug) {
            pins[kind.index()] = match side {
                "left" => Some(0),
                "right" => Some(1),
                _ => None,
            };
        }
    }
    pins
}

fn format_pins(pins: &SplitPins) -> String {
    let one = |k: AccountKind| pins[k.index()].map(|side| format!("{}:{}", k.slug(), if side == 0 { "left" } else { "right" }));
    AccountKind::ALL.into_iter().filter_map(one).collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use AccountKind::{Lotus, Telegram, Zalo};

    const NONE: SplitPins = [None; 3];

    #[test]
    fn third_channel_replaces_the_active_pane() {
        // Đang chia đôi Zalo | Lotus, khung Zalo đang dùng, bấm Telegram → Telegram | Lotus.
        assert_eq!(panes_with([Zalo, Lotus], Zalo, Telegram, &NONE), [Telegram, Lotus]);
        // Khung Lotus (bên phải) đang dùng, bấm Telegram → Zalo | Telegram.
        assert_eq!(panes_with([Zalo, Lotus], Lotus, Telegram, &NONE), [Zalo, Telegram]);
        // Bấm kênh đã nằm ở khung kia → không đổi chỗ, chỉ đổi khung đang dùng.
        assert_eq!(panes_with([Zalo, Lotus], Zalo, Lotus, &NONE), [Zalo, Lotus]);
        // Rồi bấm lại Zalo khi đang ở Telegram | Lotus (Telegram đang dùng) → Zalo | Lotus.
        assert_eq!(panes_with([Telegram, Lotus], Telegram, Zalo, &NONE), [Zalo, Lotus]);
    }

    #[test]
    fn panes_stay_valid() {
        let all = |_| true;
        assert_eq!(normalized_panes([Zalo, Lotus], Zalo, &NONE, all), [Zalo, Lotus]);
        assert_eq!(normalized_panes([Zalo, Lotus], Lotus, &NONE, all), [Zalo, Lotus]);
        // Kênh đang dùng không nằm ở khung nào (cấu hình cũ / lỗi) → đưa vào khung trái.
        assert_eq!(normalized_panes([Zalo, Lotus], Telegram, &NONE, all), [Telegram, Lotus]);
        // Lotus chưa đăng nhập nhưng Telegram đã đăng nhập → Zalo | Telegram.
        assert_eq!(normalized_panes([Zalo, Lotus], Zalo, &NONE, |k| k != Lotus), [Zalo, Telegram]);
        assert_eq!(normalized_panes([Lotus, Zalo], Zalo, &NONE, |k| k != Lotus), [Telegram, Zalo]);
        // Chỉ một kênh đăng nhập → giữ nguyên (không chia đôi được).
        assert_eq!(normalized_panes([Zalo, Lotus], Zalo, &NONE, |k| k == Zalo), [Zalo, Lotus]);
    }

    #[test]
    fn pinned_channel_stays_on_its_side() {
        let all = |_| true;
        // Kéo Zalo (đang ở trái) sang phải → hai khung đổi chỗ.
        let (panes, pins) = pinned_panes([Zalo, Lotus], NONE, Zalo, 1, true);
        assert_eq!((panes, pins), ([Lotus, Zalo], [Some(1), None, None]));
        // Khung trái đang dùng, bấm Telegram → thay Lotus; rồi bấm Zalo / Lotus: Zalo vẫn ở phải.
        assert_eq!(panes_with(panes, Lotus, Telegram, &pins), [Telegram, Zalo]);
        assert_eq!(panes_with([Lotus, Telegram], Lotus, Zalo, &pins), [Lotus, Zalo]);
        assert_eq!(normalized_panes([Zalo, Lotus], Zalo, &pins, all), [Lotus, Zalo]);
        // Kéo Telegram vào bên phải → thế chỗ Zalo, hai kênh cùng ghim phải thay phiên nhau.
        let (panes, pins) = pinned_panes(panes, pins, Telegram, 1, true);
        assert_eq!((panes, pins), ([Lotus, Telegram], [Some(1), None, Some(1)]));
        assert_eq!(panes_with(panes, Lotus, Zalo, &pins), [Lotus, Zalo]);
        // Lotus đăng xuất: Zalo và Telegram cùng ghim phải → không ép kênh nào sang trái.
        assert_eq!(normalized_panes(panes, Telegram, &pins, |k| k != Lotus), [Lotus, Telegram]);
        // Chưa chia đôi: ghim kênh ngoài khung chỉ nhớ, không đổi kênh đang xem.
        assert_eq!(pinned_panes([Zalo, Lotus], NONE, Telegram, 0, false), ([Zalo, Lotus], [None, None, Some(0)]));
    }

    #[test]
    fn many_channels_share_a_side() {
        let all = |_| true;
        // Lotus đã ghim phải, kéo thêm Zalo sang phải → Lotus vẫn giữ ghim, Telegram lấp khung trái.
        let (panes, pins) = pinned_panes([Zalo, Lotus], [None, Some(1), None], Zalo, 1, true);
        assert_eq!(pins, [Some(1), Some(1), None]);
        let panes = normalized_panes(panes, Zalo, &pins, all);
        assert_eq!(panes, [Telegram, Zalo]);
        assert!(!other_is_empty(panes, Zalo, &pins, all));
        // Bấm Lotus dù đang dùng khung nào → vào khung phải, Telegram ở yên bên trái.
        for current in [Telegram, Zalo] {
            assert_eq!(normalized_panes(panes_with(panes, current, Lotus, &pins), Lotus, &pins, all), [Telegram, Lotus]);
        }
        // Chỉ Zalo và Lotus đăng nhập, cùng ghim phải → khung trái trống; bấm qua lại vẫn ở bên phải.
        let two = |k| k != Telegram;
        for current in [Zalo, Lotus] {
            let panes = normalized_panes([Zalo, Lotus], current, &pins, two);
            assert_eq!(panes[1], current);
            assert!(other_is_empty(panes, current, &pins, two));
        }
        // Cả ba cùng ghim phải → cũng vậy.
        let pins = [Some(1); 3];
        let panes = normalized_panes([Telegram, Zalo], Telegram, &pins, all);
        assert_eq!(panes[1], Telegram);
        assert!(other_is_empty(panes, Telegram, &pins, all));
        // Kênh đang dùng không ghim, các kênh kia đều ghim đúng bên nó đứng → nó nhường bên đó.
        assert_eq!(normalized_panes([Zalo, Lotus], Zalo, &[None, Some(0), Some(0)], all), [Lotus, Zalo]);
        // Chỉ một kênh đăng nhập → không phải khung trống (không chia đôi).
        assert!(!other_is_empty([Zalo, Lotus], Zalo, &pins, |k| k == Zalo));
    }

    #[test]
    fn pins_round_trip() {
        let pins = [Some(0), None, Some(1)];
        assert_eq!(format_pins(&pins), "zalo:left,telegram:right");
        assert_eq!(parse_pins(&format_pins(&pins)), pins);
        assert_eq!(parse_pins(""), NONE);
        assert_eq!(parse_pins("x:left,lotus:giua"), NONE);
    }
}

/// Bề dày vùng kéo đổi kích thước ở mép cửa sổ (khi app tự vẽ khung).
const RESIZE_EDGE: f32 = 6.0;
const TITLEBAR_H: f32 = 42.0;
/// Thời lượng hiệu ứng bay vào nút trên thanh tiêu đề (đánh dấu tin / lưu QR / tạo lịch hẹn).
const FLY_MS: u64 = 1300;
/// Thời lượng nút đích nảy lên khi đồ bay tới.
const BUMP_MS: u64 = 600;

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

fn ease_in_out(t: f32) -> f32 {
    if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
}

impl MainWindow {
    /// Khung cửa sổ do app tự vẽ (client-side decorations): thanh tiêu đề (ô tìm kiếm ở giữa + nút cửa
    /// sổ) + thân + các dải mép kéo đổi kích thước. WM không cho tự vẽ khung (Decorations::Server) →
    /// vẫn có thanh trên cùng chứa ô tìm kiếm, chỉ bỏ nút cửa sổ / dải mép.
    fn render_frame(&mut self, body: AnyElement, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let decorations = window.window_decorations();
        let (csd, tiling) = match decorations {
            Decorations::Client { tiling } => (true, tiling),
            Decorations::Server => (false, Tiling::default()),
        };
        window.set_client_inset(px(0.));
        let maximized = window.is_maximized();
        let titlebar = self.render_titlebar(csd, maximized, cx);
        let mut root = div()
            .id("window-frame")
            // Ctrl+Shift+C: copy đoạn bôi đen trong tin nhắn; OpenClipboardManager: từ phím tắt toàn hệ thống.
            .on_action(cx.listener(|this, _: &ui::CopySelection, _, cx| {
                if !this.chat.update(cx, |chat, cx| chat.copy_selection(cx)) {
                    cx.propagate();
                }
            }))
            // Phím tắt clipboard khi đang ở Zacord (qua clip_hotkey) → popup gọn tại con trỏ chữ.
            .on_action(cx.listener(|this, _: &ui::OpenClipboardManager, window, cx| this.open_clip_popup(window, cx)))
            // Ghi chỗ bấm chuột gần nhất (pha capture → thấy cả cú bấm trong modal) — điểm xuất phát
            // của hiệu ứng FlyTo.
            .capture_any_mouse_down({
                let last_click = self.last_click.clone();
                move |ev: &MouseDownEvent, _, _| last_click.set(ev.position)
            })
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(theme::BG_RAIL))
            // Font + màu chữ cho TOÀN cửa sổ (cả thanh tiêu đề) — thiếu thì chữ ô tìm kiếm đen và
            // dấu tiếng Việt vẽ bằng font dự phòng lệch vị trí.
            .font_family(theme::FONT_UI)
            .text_color(rgb(theme::TEXT))
            .text_size(px(14.))
            .child(titlebar)
            .child(body)
            .children(self.render_toast(cx))
            .children(self.render_fly());
        // Vùng kéo đổi kích thước: xét TỪNG cạnh. Cửa sổ ghim nửa màn hình (GNOME/Pop: tiled trên-dưới-
        // phải) vẫn kéo được cạnh còn tự do (cạnh trái); phóng to hẳn → mọi cạnh đều ghim → không có vùng kéo.
        let free_top = !maximized && !tiling.top;
        let free_bottom = !maximized && !tiling.bottom;
        let free_left = !maximized && !tiling.left;
        let free_right = !maximized && !tiling.right;
        if csd && !maximized && !tiling.is_tiled() {
            root = root.border_1().border_color(rgb(theme::BORDER));
        }
        if csd {
            let strip = |id: &'static str, edge: ResizeEdge, cursor: CursorStyle| {
                div()
                    .id(id)
                    .absolute()
                    .cursor(cursor)
                    .occlude()
                    .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                        cx.stop_propagation();
                        window.start_window_resize(edge);
                    })
            };
            let e = px(RESIZE_EDGE);
            let c = px(RESIZE_EDGE * 2.5);
            root = root
                .when(free_top, |d| d.child(strip("rz-top", ResizeEdge::Top, CursorStyle::ResizeUpDown).top_0().left(c).right(c).h(e)))
                .when(free_bottom, |d| {
                    d.child(strip("rz-bottom", ResizeEdge::Bottom, CursorStyle::ResizeUpDown).bottom_0().left(c).right(c).h(e))
                })
                .when(free_left, |d| {
                    d.child(strip("rz-left", ResizeEdge::Left, CursorStyle::ResizeLeftRight).left_0().top(c).bottom(c).w(e))
                })
                .when(free_right, |d| {
                    d.child(strip("rz-right", ResizeEdge::Right, CursorStyle::ResizeLeftRight).right_0().top(c).bottom(c).w(e))
                })
                .when(free_top && free_left, |d| {
                    d.child(strip("rz-tl", ResizeEdge::TopLeft, CursorStyle::ResizeUpLeftDownRight).top_0().left_0().size(c))
                })
                .when(free_top && free_right, |d| {
                    d.child(strip("rz-tr", ResizeEdge::TopRight, CursorStyle::ResizeUpRightDownLeft).top_0().right_0().size(c))
                })
                .when(free_bottom && free_left, |d| {
                    d.child(strip("rz-bl", ResizeEdge::BottomLeft, CursorStyle::ResizeUpRightDownLeft).bottom_0().left_0().size(c))
                })
                .when(free_bottom && free_right, |d| {
                    d.child(strip("rz-br", ResizeEdge::BottomRight, CursorStyle::ResizeUpLeftDownRight).bottom_0().right_0().size(c))
                });
        }
        root.into_any_element()
    }

    fn start_fly(&mut self, target: FlyTarget, cx: &mut Context<Self>) {
        self.fx_gen += 1;
        let generation = self.fx_gen;
        self.fly = Some((self.last_click.get(), target, generation));
        cx.notify();
        // Tới nơi → nút đích nảy lên; hết hiệu ứng → gỡ lớp phủ.
        ui::after(cx, Duration::from_millis(FLY_MS), move |this, cx| {
            if this.fly.is_some_and(|(_, _, g)| g == generation) {
                this.fly = None;
                this.bump = Some((target, generation));
                cx.notify();
            }
        });
    }

    fn fly_slot(target: FlyTarget) -> usize {
        match target {
            FlyTarget::Inbox | FlyTarget::Scheduled => 0,
            FlyTarget::Wallet => 1,
            FlyTarget::Calendar => 2,
        }
    }

    /// Biểu tượng (✉️ / 💳 / 📅) xuất hiện ở chỗ vừa bấm, thu nhỏ lại rồi bay theo đường cong lên nút
    /// đích trên thanh tiêu đề, mờ dần khi chạm đích.
    fn render_fly(&self) -> Option<AnyElement> {
        let (from, target, generation) = self.fly?;
        let to = self.fly_bounds[Self::fly_slot(target)].get()?.center();
        let (x0, y0) = (f32::from(from.x), f32::from(from.y));
        let (x1, y1) = (f32::from(to.x), f32::from(to.y));
        // Điểm điều khiển Bézier: cao hơn cả hai đầu → đường bay vồng lên rồi rơi vào nút.
        let (cx_, cy_) = ((x0 + x1) / 2.0 + (x0 - x1) * 0.15, y1.min(y0) - 60.0);
        let icon = super::emoji::image(target.emoji())?;
        let fly = div()
            .absolute()
            .child(img(icon).size_full().object_fit(ObjectFit::Contain))
            .with_animation(
                ElementId::Name(SharedString::from(format!("fly-{generation}"))),
                Animation::new(Duration::from_millis(FLY_MS)),
                move |el, t| {
                    // 0–25%: hiện ra + thu nhỏ tại chỗ; 25–100%: bay (ease-in-out), nhỏ dần, mờ ở cuối.
                    let shrink = (t / 0.25).min(1.0);
                    let size = if t < 0.25 { 64.0 - 28.0 * ease_out(shrink) } else { 36.0 - 16.0 * ((t - 0.25) / 0.75) };
                    let u = ease_in_out(((t - 0.25) / 0.75).clamp(0.0, 1.0));
                    let bx = (1.0 - u) * (1.0 - u) * x0 + 2.0 * (1.0 - u) * u * cx_ + u * u * x1;
                    let by = (1.0 - u) * (1.0 - u) * y0 + 2.0 * (1.0 - u) * u * cy_ + u * u * y1;
                    let opacity: f32 = if t < 0.08 { t / 0.08 } else if t > 0.85 { (1.0 - t) / 0.15 } else { 1.0 };
                    el.left(px(bx - size / 2.0)).top(px(by - size / 2.0)).size(px(size)).opacity(opacity.clamp(0.0, 1.0))
                },
            );
        // Trên cả modal (Ví QR / Lịch đang mở) để thấy đường bay tới nút.
        Some(gpui::deferred(fly).with_priority(10).into_any_element())
    }

    /// Bọc một nút trên thanh tiêu đề: đo khung (đích bay) + nảy lên khi vừa nhận đồ bay tới.
    fn fly_target_button(&self, target: FlyTarget, button: impl IntoElement) -> AnyElement {
        let bounds = self.fly_bounds[Self::fly_slot(target)].clone();
        let inner: AnyElement = match self.bump {
            Some((t, generation)) if Self::fly_slot(t) == Self::fly_slot(target) => div()
                .relative()
                .rounded(px(6.))
                .child(button)
                .with_animation(
                    ElementId::Name(SharedString::from(format!("fly-bump-{generation}"))),
                    Animation::new(Duration::from_millis(BUMP_MS)),
                    |el, t| {
                        let lift = (t * std::f32::consts::PI).sin() * 4.0 * (1.0 - t * 0.4);
                        el.top(px(-lift)).bg(theme::mix(theme::BG_RAIL, theme::BLURPLE, (1.0 - t) * 0.6))
                    },
                )
                .into_any_element(),
            _ => button.into_any_element(),
        };
        div()
            .relative()
            .flex_none()
            .child(gpui::canvas(move |b, _, _| bounds.set(Some(b)), |_, _, _, _| {}).absolute().size_full())
            .child(inner)
            .into_any_element()
    }

    /// Bong bóng thông báo mới (tin nhắn / đề cập / lời mời kết bạn): thẻ nhỏ ở GÓC DƯỚI BÊN PHẢI,
    /// ngay trên ô soạn tin — không che danh sách hội thoại, tiêu đề hay tin đang đọc. Vạch màu bên trái
    /// theo loại; bấm → mở Hộp thư đến đúng tab; ✕ → ẩn. Tự ẩn sau TOAST_MS (inbox_notifier).
    fn render_toast(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // Bong bóng của kênh nào đang có (tài khoản đang xem trước).
        let notifier = self.inbox_notifiers().into_iter().find(|n| n.read(cx).toast.is_some())?;
        let toast = notifier.read(cx).toast.clone()?;
        let target = toast.target;
        let accent = match target {
            super::inbox_notifier::ToastTarget::Unread => theme::BLURPLE,
            super::inbox_notifier::ToastTarget::Mentions => theme::YELLOW,
            super::inbox_notifier::ToastTarget::Requests => theme::GREEN,
        };
        let card = div()
            .id("inbox-toast")
            .absolute()
            .right(px(16.))
            .bottom(px(84.))
            .w(px(300.))
            .flex()
            .overflow_hidden()
            .rounded(px(8.))
            .bg(rgb(theme::BG_SIDEBAR))
            .border_1()
            .border_color(rgb(theme::SEP))
            .shadow_lg()
            .cursor_pointer()
            .occlude()
            .hover(|s| s.bg(rgb(theme::BG_ROW_HOVER)))
            .child(div().flex_none().w(px(3.)).bg(rgb(accent)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_start()
                    .gap(px(8.))
                    .py(px(8.))
                    .pl(px(10.))
                    .pr(px(6.))
                    .child(div().flex_none().pt(px(1.)).child(super::emoji::emoji(toast.icon, 16.0)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .truncate()
                                    .child(toast.title.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .text_color(rgb(theme::TEXT_MUTED))
                                    .line_clamp(2)
                                    .child(super::emoji::rich_text(toast.body.clone(), 12.0)),
                            ),
                    )
                    .child(
                        div()
                            .id("inbox-toast-close")
                            .flex_none()
                            .size(px(18.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .hover(|s| s.bg(rgb(theme::BG_BTN_HOVER)))
                            .child(icons::icon("close", 10.0, theme::TEXT_DIM))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                for n in this.inbox_notifiers() {
                                    n.update(cx, |n, cx| n.dismiss_toast(cx));
                                }
                            })),
                    ),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.open_inbox_at(Some(target), cx)));
        Some(gpui::deferred(card).with_priority(4).into_any_element())
    }

    /// Nút Hộp thư đến trên thanh tiêu đề: số thông báo cần xem (chưa đọc + đề cập + lời mời kết bạn).
    fn render_inbox_button(&self, cx: &mut Context<Self>) -> AnyElement {
        // Cộng số của mọi kênh chat đang đăng nhập (Hộp thư đến gộp Zalo + Lotus).
        let mut counts = super::inbox_notifier::InboxCounts::default();
        for n in self.inbox_notifiers() {
            let c = n.read(cx).counts(cx);
            counts.unread += c.unread;
            counts.mentions += c.mentions;
            counts.bookmarks += c.bookmarks;
            counts.reminders += c.reminders;
            counts.scheduled += c.scheduled;
            counts.requests += c.requests;
        }
        let count = counts.badge();
        // Cùng số đó lên icon ứng dụng ở dock / taskbar (chỉ gửi khi đổi).
        crate::badge::set(count);
        let parts: Vec<String> = [
            (counts.unread, "hội thoại chưa đọc"),
            (counts.mentions, "đề cập"),
            (counts.requests, "lời mời kết bạn"),
            (counts.reminders, "nhắc hẹn"),
            (counts.scheduled, "tin đã lên lịch"),
            (counts.bookmarks, "tin đánh dấu"),
        ]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, label)| format!("{n} {label}"))
        .collect();
        let tip = if parts.is_empty() { "Hộp thư đến".to_string() } else { format!("Hộp thư đến — {}", parts.join(" · ")) };
        let button = ui::icon_button("titlebar-inbox", "inbox", tip)
            .on_click(cx.listener(|this, _, _, cx| this.open_inbox(cx)));
        let button = self.fly_target_button(FlyTarget::Inbox, button);
        div()
            .relative()
            .flex_none()
            .child(button)
            .when(count > 0, |d| {
                d.child(
                    div()
                        .absolute()
                        .top(px(-2.))
                        .right(px(-4.))
                        .min_w(px(17.))
                        .h(px(17.))
                        .px(px(4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(rgb(theme::RED))
                        .border_2()
                        .border_color(rgb(theme::BG_RAIL))
                        .text_size(px(10.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(theme::WHITE))
                        .child(gpui::SharedString::from(if count > 99 { "99+".to_string() } else { count.to_string() })),
                )
            })
            .into_any_element()
    }

    /// Thanh tiêu đề: [Zacord ……][ô tìm kiếm][…… ─ □ ✕]. Rê chuột khi đang nhấn → kéo cửa sổ; bấm đúp →
    /// phóng to/thu lại; chuột phải → menu cửa sổ của hệ thống.
    fn render_titlebar(&self, csd: bool, maximized: bool, cx: &mut Context<Self>) -> AnyElement {
        let (drag_down, drag_move, drag_up) = (self.titlebar_drag.clone(), self.titlebar_drag.clone(), self.titlebar_drag.clone());
        let control = |id: &'static str, icon: &'static str, danger: bool| {
            div()
                .id(id)
                .w(px(46.))
                .h_full()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| if danger { s.bg(rgb(0xe81123)) } else { s.bg(rgb(theme::BG_HOVER)) })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(icons::icon(icon, 16.0, theme::TEXT))
        };
        div()
            .id("titlebar")
            .h(px(TITLEBAR_H))
            .w_full()
            .flex()
            .flex_none()
            .items_center()
            .bg(rgb(theme::BG_RAIL))
            .on_mouse_down(MouseButton::Left, move |_, _, _| drag_down.set(true))
            .on_mouse_up(MouseButton::Left, move |_, _, _| drag_up.set(false))
            .on_mouse_move(move |e: &MouseMoveEvent, window, _| {
                if drag_move.get() && e.pressed_button == Some(MouseButton::Left) {
                    drag_move.set(false);
                    window.start_window_move();
                }
            })
            .on_click(|e, window, _| {
                if e.click_count() >= 2 {
                    window.zoom_window();
                }
            })
            .on_mouse_down(MouseButton::Right, |e, window, _| window.show_window_menu(e.position))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pl(px(14.))
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme::TEXT_MUTED))
                    .truncate()
                    .child("Zacord"),
            )
            .child(
                div()
                    .flex_none()
                    // Bấm vào ô tìm kiếm không được tính là kéo cửa sổ.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    // Clipboard Manager: lịch sử nội dung đã copy — ngay trước ô tìm kiếm.
                    .child(
                        ui::icon_button(
                            "titlebar-clipboard",
                            "clipboard",
                            format!("Clipboard — nội dung đã copy ({})", crate::clip_hotkey::label(&ui::clipboard_hotkey(cx))),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.open_clipboard_manager(cx))),
                    )
                    .child(self.search.clone())
                    // Hộp thư đến (nhắc hẹn mọi hội thoại) — ngay cuối ô tìm kiếm.
                    .child(self.render_inbox_button(cx))
                    // Ví QR: tài khoản ngân hàng đã lưu + tạo mã chuyển khoản.
                    .child(self.fly_target_button(
                        FlyTarget::Wallet,
                        ui::icon_button("titlebar-wallet", "wallet", "Ví QR — tài khoản ngân hàng & mã chuyển khoản")
                            .on_click(cx.listener(|this, _, _, cx| this.open_wallet(None, cx))),
                    ))
                    // Lịch: dương + âm lịch, cuộc hẹn (nhắc hẹn) theo ngày.
                    .child(self.fly_target_button(
                        FlyTarget::Calendar,
                        ui::icon_button("titlebar-calendar", "calendar", "Lịch — âm/dương lịch & cuộc hẹn theo ngày")
                            .on_click(cx.listener(|this, _, _, cx| this.open_calendar(cx))),
                    )),
            )
            .child(
                div().flex_1().min_w_0().h_full().flex().justify_end().when(csd, |d| {
                    d.child(control("win-min", "win-min", false).on_click(|_, window, _| window.minimize_window()))
                        .child(
                            control("win-max", if maximized { "win-restore" } else { "win-max" }, false)
                                .on_click(|_, window, _| window.zoom_window()),
                        )
                        .child(control("win-close", "close", true).on_click(|_, window, _| window.remove_window()))
                }),
            )
            .into_any_element()
    }
}
