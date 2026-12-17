// SPDX-License-Identifier: GPL-3.0-or-later
//
// "Ví QR" — tài khoản ngân hàng đã lưu (nút cạnh Hộp thư đến trên thanh tiêu đề). Nguồn:
//   - Thẻ "Tài khoản ngân hàng" trong hội thoại → nút "Lưu vào Ví QR" (gắn với hội thoại đó, hiện cả ở
//     sidebar phải của hội thoại).
//   - Tự tạo mã chuyển khoản theo chuẩn VietQR / NAPAS 247 (chọn ngân hàng, STK, chủ TK, số tiền, nội
//     dung) — xem trước QR ngay khi gõ.
// Mã QR vẽ tại chỗ từ chuỗi VietQR (ui::qr_view) — quét được bằng mọi app ngân hàng.

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, SharedString,
    Window, div, prelude::*, px, rgb,
};
use serde_json::json;

use crate::bridge::{AccountKind, ZcaClient};
use crate::bridge::bankcard::{self, BANKS, HolderLookup, SavedAccount};
use crate::theme;
use crate::ui::text_input::{InputEvent, TextInput};
use crate::ui::{self, AccountRef, AppEvent, emoji, icons, images, qr_view};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    View,
    Create,
}

pub struct WalletDialog {
    focus_handle: FocusHandle,
    /// Mọi kênh chat đang đăng nhập: Ví gộp tài khoản ngân hàng của tất cả; gửi cho người ở kênh nào cũng được.
    chats: Vec<AccountRef>,
    accounts: Vec<SavedAccount>,
    status: Option<SharedString>,
    selected: Option<i64>,
    mode: Mode,
    search: Entity<TextInput>,
    // ---- form tạo mã ----
    bank_bin: String,
    bank_search: Entity<TextInput>,
    account: Entity<TextInput>,
    holder: Entity<TextInput>,
    amount: Entity<TextInput>,
    purpose: Entity<TextInput>,
    form_error: Option<SharedString>,
    notice: Option<SharedString>,
}

impl EventEmitter<AppEvent> for WalletDialog {}
impl Focusable for WalletDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Số tiền dạng "445.000".
fn pretty_amount(raw: &str) -> String {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let mut out = String::new();
    for (i, c) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push('.');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

/// STK chia nhóm 4 số cho dễ đọc.
fn pretty_account(acc: &str) -> String {
    acc.chars().collect::<Vec<_>>().chunks(4).map(|c| c.iter().collect::<String>()).collect::<Vec<_>>().join(" ")
}

impl WalletDialog {
    pub fn new(chats: Vec<AccountRef>, select: Option<i64>, cx: &mut Context<Self>) -> Self {
        let input = |placeholder: &str, cx: &mut Context<Self>| {
            let e = cx.new(|cx| TextInput::new(placeholder.to_string(), cx));
            cx.subscribe(&e, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Changed) {
                    this.form_error = None;
                    cx.notify();
                }
            })
            .detach();
            e
        };
        let search = input("Tìm theo ngân hàng, số TK, tên…", cx);
        let bank_search = input("Tìm ngân hàng (vd: vcb, mb, techcom)…", cx);
        let account = input("Số tài khoản", cx);
        let holder = input("Tên chủ tài khoản (bấm \"Tra cứu từ ngân hàng\")", cx);
        let amount = input("Số tiền (để trống = người chuyển tự nhập)", cx);
        let purpose = input("Nội dung chuyển khoản (không bắt buộc)", cx);
        let mut this = WalletDialog {
            focus_handle: cx.focus_handle(),
            chats,
            accounts: Vec::new(),
            status: Some("Đang tải…".into()),
            selected: select,
            mode: Mode::View,
            search,
            bank_bin: String::new(),
            bank_search,
            account,
            holder,
            amount,
            purpose,
            form_error: None,
            notice: None,
        };
        this.reload(cx);
        this
    }

    /// Chọn sẵn tài khoản `id` (mở từ sidebar phải).
    pub fn select(&mut self, id: i64, cx: &mut Context<Self>) {
        self.selected = Some(id);
        self.mode = Mode::View;
        cx.notify();
    }

    /// Mở thẳng form tạo mã.
    pub fn start_create(&mut self, cx: &mut Context<Self>) {
        self.mode = Mode::Create;
        cx.notify();
    }

    /// Nơi lưu tài khoản tự tạo: kho Ví QR của Zalo (zca-server); không có Zalo → kênh đầu tiên.
    fn store_client(&self) -> ZcaClient {
        self.client_for(AccountKind::Zalo).unwrap_or_else(|| self.chats[0].client.clone())
    }

    fn client_for(&self, kind: AccountKind) -> Option<ZcaClient> {
        self.chats.iter().find(|c| c.kind == kind).map(|c| c.client.clone())
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let clients: Vec<ZcaClient> = self.chats.iter().map(|c| c.client.clone()).collect();
        ui::api(
            cx,
            move || -> crate::bridge::ApiResult<Vec<SavedAccount>> {
                // Gộp mọi kênh, bỏ trùng (cùng ngân hàng + số TK). Kênh chưa có Ví (máy chủ trả rỗng) không lỗi.
                let mut all: Vec<SavedAccount> = Vec::new();
                for c in &clients {
                    for mut a in c.bank_accounts(None)? {
                        if all.iter().any(|x| x.bin == a.bin && x.account == a.account) {
                            continue;
                        }
                        a.kind = c.kind();
                        all.push(a);
                    }
                }
                Ok(all)
            },
            |this, result, cx| {
            match result {
                Ok(list) => {
                    this.status = None;
                    if this.selected.is_none_or(|id| !list.iter().any(|a| a.id == id)) {
                        this.selected = list.first().map(|a| a.id);
                    }
                    this.accounts = list;
                }
                Err(e) => this.status = Some(format!("Lỗi tải Ví QR: {}", e.message).into()),
            }
            cx.notify();
            },
        );
    }

    fn flash(&mut self, text: String, cx: &mut Context<Self>) {
        self.notice = Some(text.into());
        cx.notify();
        ui::after(cx, std::time::Duration::from_secs(3), |this, cx| {
            this.notice = None;
            cx.notify();
        });
    }

    fn copy(&mut self, value: String, label: &str, cx: &mut Context<Self>) {
        crate::clip_history::copy_text(value, cx);
        self.flash(format!("Đã sao chép {label}"), cx);
    }

    /// "Gửi cho…": chọn người trong danh bạ → gửi thông tin chuyển khoản dạng chữ + thẻ ngân hàng Zalo.
    fn send_to_flow(&mut self, a: SavedAccount, cx: &mut Context<Self>) {
        use crate::bridge::ThreadType;
        use crate::ui::message_dialogs::{PickItem, PickListDialog, PickResult};
        let loaders: Vec<ZcaClient> = self.chats.iter().map(|c| c.client.clone()).collect();
        let multi = loaders.len() > 1;
        let dialog = cx.new(|cx| {
            PickListDialog::new(
                "Gửi thông tin chuyển khoản",
                format!("{} · {} — chọn người nhận:", a.bank_label(), a.account),
                "Gửi",
                "(Danh bạ trống)",
                move || {
                    // Danh bạ của mọi kênh; id = "<kênh>:<uid>" để gửi qua đúng tài khoản.
                    let mut items = Vec::new();
                    for loader in &loaders {
                        let contacts = loader.contacts().map_err(|e| format!("Lỗi tải danh bạ: {e}"))?;
                        let kind = loader.kind();
                        items.extend(contacts.into_iter().filter(|c| !c.user_id.is_empty()).map(|c| {
                            let name = if c.display_name.is_empty() { c.user_id.clone() } else { c.display_name };
                            PickItem {
                                label: if multi { format!("{name} · {}", kind.service_name()) } else { name },
                                avatar: c.avatar,
                                id: format!("{}:{}", kind.setting_key(""), c.user_id),
                                ty: ThreadType::User,
                                checked: false,
                            }
                        }));
                    }
                    Ok(items)
                },
                cx,
            )
        });
        cx.subscribe(&dialog, move |this, _, result: &PickResult, cx| {
            let targets: Vec<(String, String)> = result.0.iter().map(|i| (i.id.clone(), i.label.clone())).collect();
            if targets.is_empty() {
                return;
            }
            this.notice = Some(format!("Đang gửi cho {} người…", targets.len()).into());
            cx.notify();
            let (clients, a, text) =
                (this.chats.iter().map(|c| c.client.clone()).collect::<Vec<_>>(), a.clone(), a.share_text());
            ui::api(
                cx,
                move || {
                    let mut failed = Vec::new();
                    for (key, name) in &targets {
                        // key = "<tiền tố kênh>:<uid>" (Zalo: ":<uid>", Lotus: "lotus.:<uid>").
                        let (prefix, id) = key.rsplit_once(':').unwrap_or(("", key.as_str()));
                        let Some(client) = clients.iter().find(|c| c.kind().setting_key("") == prefix) else {
                            failed.push(name.clone());
                            continue;
                        };
                        let sent = client.send_text(id, ThreadType::User, &text, &serde_json::Value::Null, &[]);
                        // Thẻ ngân hàng gốc của Zalo (QR + nút chuyển khoản) — lỗi thì vẫn đã có tin chữ.
                        if client.kind() == AccountKind::Zalo {
                            let _ = client.send_bank_card(id, ThreadType::User, &a.bin, &a.account, &a.holder);
                        }
                        if sent.is_err() {
                            failed.push(name.clone());
                        }
                    }
                    (targets.len(), failed)
                },
                |this, (total, failed), cx| {
                    this.notice = None;
                    if failed.is_empty() {
                        this.flash(format!("Đã gửi thông tin chuyển khoản cho {total} người"), cx);
                    } else {
                        this.flash(format!("Gửi lỗi cho: {}", failed.join(", ")), cx);
                    }
                },
            );
        })
        .detach();
        ui::open_modal(dialog, cx);
    }

    fn delete(&mut self, id: i64, cx: &mut Context<Self>) {
        let kind = self.accounts.iter().find(|a| a.id == id).map_or(AccountKind::Zalo, |a| a.kind);
        let Some(client) = self.client_for(kind) else { return };
        ui::api(cx, move || client.delete_bank_account(id), |this, _, cx| {
            this.selected = None;
            this.reload(cx);
            cx.emit(AppEvent::WalletChanged);
        });
    }

    /// Dữ liệu form hiện tại → (bin, stk, chủ TK, số tiền, nội dung) nếu đủ để tạo QR.
    fn form_values(&self, cx: &App) -> Option<(String, String, String, String, String)> {
        let acc: String = self.account.read(cx).text().chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if self.bank_bin.is_empty() || acc.is_empty() {
            return None;
        }
        Some((
            self.bank_bin.clone(),
            acc,
            self.holder.read(cx).text().trim().to_uppercase(),
            self.amount.read(cx).text().chars().filter(|c| c.is_ascii_digit()).collect(),
            self.purpose.read(cx).text().trim().to_string(),
        ))
    }

    /// Form tạo mã: tra tên chủ TK từ ngân hàng rồi điền vào ô "Chủ tài khoản".
    fn lookup_form_holder(&mut self, cx: &mut Context<Self>) {
        let Some((bin, acc, ..)) = self.form_values(cx) else {
            self.form_error = Some("Chọn ngân hàng và nhập số tài khoản trước khi tra cứu.".into());
            cx.notify();
            return;
        };
        self.form_error = None;
        self.notice = Some("Đang tra cứu tên chủ tài khoản…".into());
        cx.notify();
        ui::api(cx, move || bankcard::lookup_holder(&bin, &acc), |this, result, cx| {
            this.notice = None;
            match result {
                HolderLookup::Found(name) => this.holder.update(cx, |i, cx| i.set_text(name, cx)),
                HolderLookup::NoKey => {
                    this.form_error = Some("Chưa có key VietQR — mở Cài đặt → Tra cứu tài khoản.".into())
                }
                HolderLookup::Failed(e) => this.form_error = Some(format!("Không tra cứu được: {e}").into()),
            }
            cx.notify();
        });
    }

    /// Màn chi tiết: tra tên chủ TK thật; tìm được → ghi đè vào bản lưu (upsert cùng khoá).
    fn verify_holder(&mut self, a: SavedAccount, cx: &mut Context<Self>) {
        bankcard::clear_failed_lookups();
        self.notice = Some("Đang tra cứu tên chủ tài khoản…".into());
        cx.notify();
        let Some(client) = self.client_for(a.kind) else { return };
        ui::api(
            cx,
            move || {
                let found = bankcard::lookup_holder(&a.bin, &a.account);
                if let HolderLookup::Found(name) = &found {
                    if *name != a.holder {
                        let _ = client.save_bank_account(json!({
                            "convId": a.conv_id, "bin": a.bin, "bankName": a.bank_name, "account": a.account,
                            "holder": name, "amount": a.amount, "purpose": a.purpose, "vietqr": a.vietqr,
                            "logo": a.logo, "label": a.label, "msgId": a.msg_id, "cliMsgId": a.cli_msg_id,
                        }));
                    }
                }
                found
            },
            |this, result, cx| {
                this.notice = None;
                match result {
                    HolderLookup::Found(_) => {
                        this.reload(cx);
                        cx.emit(AppEvent::WalletChanged);
                    }
                    HolderLookup::NoKey => cx.emit(AppEvent::OpenBankLookupSettings),
                    HolderLookup::Failed(e) => this.flash(format!("Không tra cứu được: {e}"), cx),
                }
                cx.notify();
            },
        );
    }

    fn save_created(&mut self, cx: &mut Context<Self>) {
        let Some((bin, acc, holder, amount, purpose)) = self.form_values(cx) else {
            self.form_error = Some("Chọn ngân hàng và nhập số tài khoản.".into());
            cx.notify();
            return;
        };
        let full = BANKS.iter().find(|(b, _, _)| *b == bin).map(|(_, _, f)| *f).unwrap_or("");
        let body = json!({
            "convId": "", "bin": bin, "bankName": full, "account": acc, "holder": holder,
            "amount": amount, "purpose": bankcard::ascii_purpose(&purpose),
            "vietqr": bankcard::napas_qr(&bin, &acc, &amount, &purpose), "label": "Tự tạo",
        });
        let client = self.store_client();
        ui::api(cx, move || client.save_bank_account(body), |this, result, cx| match result {
            Ok(v) => {
                this.selected = v.get("id").and_then(|x| x.as_i64());
                this.mode = Mode::View;
                for input in [&this.account, &this.holder, &this.amount, &this.purpose] {
                    input.update(cx, |i, cx| i.clear(cx));
                }
                this.reload(cx);
                this.flash("Đã lưu mã QR vào Ví".into(), cx);
                cx.emit(AppEvent::WalletChanged);
                cx.emit(AppEvent::FlyTo(super::FlyTarget::Wallet));
            }
            Err(e) => {
                this.form_error = Some(format!("Không lưu được: {}", e.message).into());
                cx.notify();
            }
        });
    }

    // ---- render ------------------------------------------------------------------------------

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let q = ui::fold_vn(self.search.read(cx).text().trim());
        let chats: Vec<(AccountKind, &crate::ui::conversation_list::ConversationList)> =
            self.chats.iter().map(|c| (c.kind, c.conv_list.read(cx))).collect();
        let conv_info = |kind: AccountKind, id: &str| {
            chats.iter().find(|(k, _)| *k == kind).and_then(|(_, l)| l.conv_info(id))
        };
        let rows: Vec<(SavedAccount, String)> = self
            .accounts
            .iter()
            .map(|a| {
                let source = if a.conv_id.is_empty() {
                    a.label.clone()
                } else {
                    conv_info(a.kind, &a.conv_id).map(|(t, _, _)| t).unwrap_or_default()
                };
                (a.clone(), source)
            })
            .filter(|(a, source)| {
                q.is_empty()
                    || ui::fold_vn(&format!("{} {} {} {} {}", a.bank_label(), a.bank_name, a.account, a.holder, source)).contains(&q)
            })
            .collect();
        let mut list = div().id("wallet-list").flex_1().min_h_0().overflow_y_scroll().flex().flex_col().gap(px(2.)).p(px(6.));
        if let Some(status) = self.status.clone() {
            list = list.child(div().p(px(10.)).text_size(px(13.)).text_color(rgb(theme::TEXT_DIM)).child(status));
        } else if rows.is_empty() {
            list = list.child(
                div()
                    .p(px(12.))
                    .text_size(px(13.))
                    .text_color(rgb(theme::TEXT_DIM))
                    .child(if self.accounts.is_empty() {
                        "Ví trống. Bấm \"Lưu vào Ví QR\" trên thẻ tài khoản ngân hàng trong hội thoại, hoặc tạo mã mới."
                    } else {
                        "Không có tài khoản nào khớp."
                    }),
            );
        }
        for (a, source) in rows {
            let id = a.id;
            let on = self.selected == Some(id) && self.mode == Mode::View;
            list = list.child(
                div()
                    .id(("wallet-row", id as usize))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(8.))
                    .py(px(8.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .when(on, |d| d.bg(rgb(theme::BG_SELECTED)))
                    .when(!on, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                    .child(bank_badge(&a, 34.0, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(13.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .child(SharedString::from(format!("{} · {}", a.bank_label(), a.account))),
                            )
                            .child(
                                div().truncate().text_size(px(12.)).text_color(rgb(theme::TEXT_MUTED)).child(SharedString::from(
                                    if a.holder.is_empty() { "(chưa có tên chủ TK)".to_string() } else { a.holder.clone() },
                                )),
                            )
                            .when(!source.is_empty(), |d| {
                                d.child(div().truncate().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child(SharedString::from(source)))
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected = Some(id);
                        this.mode = Mode::View;
                        cx.notify();
                    })),
            );
        }
        div()
            .w(px(300.))
            .h_full()
            .flex()
            .flex_col()
            .flex_none()
            .border_r_1()
            .border_color(rgb(theme::BORDER))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .p(px(10.))
                    .child(ui::input_box(&self.search))
                    .child(
                        ui::primary_button("wallet-create", "＋ Tạo mã QR chuyển khoản")
                            .py(px(8.))
                            .on_click(cx.listener(|this, _, _, cx| this.start_create(cx))),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(a) = self.selected.and_then(|id| self.accounts.iter().find(|a| a.id == id)).cloned() else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.))
                .child(emoji::emoji("💳", 48.0))
                .child(div().text_color(rgb(theme::TEXT_MUTED)).child("Chọn một tài khoản để xem mã QR"))
                .into_any_element();
        };
        let id = a.id;
        let (share, qr, a_send) = (a.share_text(), a.vietqr.clone(), a.clone());
        let source = (!a.conv_id.is_empty())
            .then(|| self.chats.iter().find(|c| c.kind == a.kind).and_then(|c| c.conv_list.read(cx).conv_info(&a.conv_id)))
            .flatten();
        let jump = source.as_ref().map(|(title, _, ty)| {
            AppEvent::JumpToMessage(json!({
                "account": if a.kind == AccountKind::Lotus { "lotus" } else { "zalo" },
                "convId": a.conv_id,
                "type": if *ty == crate::bridge::ThreadType::Group { "group" } else { "user" },
                "name": title, "msgId": a.msg_id, "cliMsgId": a.cli_msg_id,
            }))
        });
        let field = |label: &'static str, value: String, big: bool| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child(label))
                .child(
                    div()
                        .text_size(px(if big { 20. } else { 14. }))
                        .font_weight(if big { FontWeight::BOLD } else { FontWeight::SEMIBOLD })
                        .text_color(rgb(theme::TEXT_BRIGHT))
                        .child(SharedString::from(value)),
                )
        };
        div()
            .id("wallet-detail")
            .flex_1()
            .min_w_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(16.))
            .p(px(20.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(bank_badge(&a, 40.0, cx))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(16.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(theme::TEXT_BRIGHT))
                                    .child(SharedString::from(a.bank_label())),
                            )
                            .child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_MUTED)).child(SharedString::from(
                                if a.bank_name.is_empty() { format!("BIN {}", a.bin) } else { a.bank_name.clone() },
                            ))),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(px(20.))
                    // Trái: mã QR
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(8.))
                            .child(div().p(px(10.)).rounded(px(12.)).bg(rgb(theme::WHITE)).child(qr_view::qr(&qr, 220.0)))
                            .child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_MUTED)).child("Quét bằng app ngân hàng bất kỳ"))
                            .child(div().text_size(px(11.)).text_color(rgb(theme::TEXT_DIM)).child("VietQR · NAPAS 247")),
                    )
                    // Phải: thông tin + thao tác
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_col()
                            .gap(px(10.))
                            .p(px(14.))
                            .rounded(px(8.))
                            .bg(rgb(theme::BG_SIDEBAR))
                            .child(field("Số tài khoản", pretty_account(&a.account), true))
                            .child({
                                let verified = matches!(
                                    bankcard::cached_holder(&a.bin, &a.account),
                                    Some(HolderLookup::Found(ref n)) if *n == a.holder
                                );
                                let a2 = a.clone();
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(field(
                                        "Chủ tài khoản",
                                        if a.holder.is_empty() { "Chưa có".to_string() } else { a.holder.clone() },
                                        false,
                                    ))
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(6.))
                                            .text_size(px(11.))
                                            .child(if verified {
                                                div().text_color(rgb(theme::GREEN)).child("✓ Tra cứu từ ngân hàng (NAPAS)")
                                            } else {
                                                div().text_color(rgb(theme::TEXT_DIM)).child("Chưa xác minh với ngân hàng —")
                                            })
                                            .when(!verified, |d| {
                                                d.child(
                                                    div()
                                                        .id("wallet-verify")
                                                        .text_color(rgb(theme::LINK))
                                                        .cursor_pointer()
                                                        .hover(|s| s.underline())
                                                        .child("Tra cứu")
                                                        .on_click(cx.listener(move |this, _, _, cx| this.verify_holder(a2.clone(), cx))),
                                                )
                                            }),
                                    )
                            })
                            .when(!a.amount.is_empty(), |d| d.child(field("Số tiền", format!("{} ₫", pretty_amount(&a.amount)), false)))
                            .when(!a.purpose.is_empty(), |d| d.child(field("Nội dung", a.purpose.clone(), false)))
                            .when_some(source.as_ref(), |d, (title, _, _)| d.child(field("Lưu từ hội thoại", title.clone(), false))),
                    )
                    .when_some(self.notice.clone(), |d, n| d.child(div().text_size(px(13.)).text_color(rgb(theme::GREEN)).child(n)))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(8.))
                            .child(
                                ui::secondary_button("wallet-copy-acc", "Sao chép thông tin")
                                    .on_click(cx.listener(move |this, _, _, cx| this.copy(share.clone(), "thông tin chuyển khoản", cx))),
                            )
                            .child(
                                ui::primary_button("wallet-send-to", "Gửi cho…")
                                    .on_click(cx.listener(move |this, _, _, cx| this.send_to_flow(a_send.clone(), cx))),
                            )
                            .child(
                                ui::secondary_button("wallet-copy-qr", "Sao chép mã VietQR")
                                    .on_click(cx.listener(move |this, _, _, cx| this.copy(qr.clone(), "chuỗi VietQR", cx))),
                            )
                            .when_some(jump, |d, jump| {
                                d.child(ui::secondary_button("wallet-goto", "Đi tới tin nhắn").on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(jump.clone());
                                    cx.emit(AppEvent::CloseModal);
                                })))
                            })
                            .child(
                                div()
                                    .id("wallet-del")
                                    .px(px(14.))
                                    .py(px(8.))
                                    .rounded(px(4.))
                                    .text_size(px(14.))
                                    .text_color(rgb(theme::RED))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(theme::RED)).text_color(rgb(theme::WHITE)))
                                    .child("Xoá khỏi Ví")
                                    .on_click(cx.listener(move |this, _, _, cx| this.delete(id, cx))),
                            ),
                    )
                    ),
            )
            .into_any_element()
    }

    fn render_create(&self, cx: &mut Context<Self>) -> AnyElement {
        let q = ui::fold_vn(self.bank_search.read(cx).text().trim());
        let banks: Vec<&(&str, &str, &str)> = BANKS
            .iter()
            .filter(|(bin, short, full)| q.is_empty() || ui::fold_vn(&format!("{short} {full} {bin}")).contains(&q))
            .collect();
        let selected_bank = BANKS.iter().find(|(b, _, _)| *b == self.bank_bin);
        let preview = self.form_values(cx).map(|(bin, acc, _, amount, purpose)| bankcard::napas_qr(&bin, &acc, &amount, &purpose));
        let label = |t: &'static str| div().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_MUTED)).child(t);
        let bank_list = div()
            .id("wallet-banks")
            .h(px(150.))
            .overflow_y_scroll()
            .rounded(px(6.))
            .bg(rgb(theme::BG_RAIL))
            .p(px(4.))
            .children(banks.into_iter().map(|&(bin, short, full)| {
                let on = self.bank_bin == bin;
                div()
                    .id(SharedString::from(format!("bank-{bin}")))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .when(on, |d| d.bg(rgb(theme::BLURPLE)))
                    .when(!on, |d| d.hover(|s| s.bg(rgb(theme::BG_HOVER))))
                    .child(div().w(px(110.)).flex_none().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_BRIGHT)).child(short))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(12.)).text_color(rgb(if on { theme::WHITE } else { theme::TEXT_MUTED })).child(full))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.bank_bin = bin.to_string();
                        this.form_error = None;
                        cx.notify();
                    }))
            }));
        let form = div()
            .w(px(300.))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(label("NGÂN HÀNG"))
            .child(ui::input_box(&self.bank_search))
            .child(bank_list)
            .when_some(selected_bank, |d, (_, short, full)| {
                d.child(div().text_size(px(12.)).text_color(rgb(theme::GREEN)).child(SharedString::from(format!("✓ {short} — {full}"))))
            })
            .child(label("SỐ TÀI KHOẢN"))
            .child(ui::input_box(&self.account))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(label("CHỦ TÀI KHOẢN"))
                    .child(
                        div()
                            .id("wallet-lookup")
                            .text_size(px(12.))
                            .text_color(rgb(theme::LINK))
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .child("Tra cứu từ ngân hàng")
                            .on_click(cx.listener(|this, _, _, cx| this.lookup_form_holder(cx))),
                    ),
            )
            .child(ui::input_box(&self.holder))
            .child(label("SỐ TIỀN (VND)"))
            .child(ui::input_box(&self.amount))
            .child(label("NỘI DUNG"))
            .child(ui::input_box(&self.purpose))
            .when_some(self.form_error.clone(), |d, e| d.child(div().text_size(px(13.)).text_color(rgb(theme::RED)).child(e)))
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .pt(px(4.))
                    .child(ui::secondary_button("wallet-cancel", "Huỷ").on_click(cx.listener(|this, _, _, cx| {
                        this.mode = Mode::View;
                        cx.notify();
                    })))
                    .child(ui::primary_button("wallet-save", "Lưu vào Ví").on_click(cx.listener(|this, _, _, cx| this.save_created(cx)))),
            );
        let amount_text = self.amount.read(cx).text().to_string();
        let purpose_text = bankcard::ascii_purpose(&self.purpose.read(cx).text());
        let preview_box = div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.))
            .pt(px(24.))
            .child(div().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme::TEXT_MUTED)).child("XEM TRƯỚC"))
            .child(match &preview {
                Some(qr) => div().p(px(10.)).rounded(px(12.)).bg(rgb(theme::WHITE)).child(qr_view::qr(qr, 220.0)).into_any_element(),
                None => div()
                    .size(px(240.))
                    .rounded(px(12.))
                    .border_2()
                    .border_dashed()
                    .border_color(rgb(theme::BORDER))
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(px(20.))
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(13.))
                            .text_color(rgb(theme::TEXT_DIM))
                            .child("Chọn ngân hàng và nhập số tài khoản để tạo mã"),
                    )
                    .into_any_element(),
            })
            .when(preview.is_some(), |d| {
                d.child(div().text_size(px(12.)).text_color(rgb(theme::TEXT_MUTED)).child(SharedString::from(
                    match (pretty_amount(&amount_text).as_str(), purpose_text.trim()) {
                        ("", "") => "QR tĩnh — người chuyển tự nhập số tiền".to_string(),
                        ("", p) => format!("Nội dung: {p}"),
                        (a, "") => format!("Số tiền: {a} ₫"),
                        (a, p) => format!("{a} ₫ · {p}"),
                    },
                )))
            });
        div()
            .id("wallet-create-pane")
            .flex_1()
            .min_w_0()
            .overflow_y_scroll()
            .flex()
            .gap(px(20.))
            .p(px(20.))
            .child(form)
            .child(preview_box)
            .into_any_element()
    }
}

/// Ô logo ngân hàng: ảnh logo (thẻ Zalo có) hoặc chữ viết tắt trên nền màu theo BIN.
fn bank_badge(a: &SavedAccount, size: f32, cx: &mut App) -> AnyElement {
    if !a.logo.is_empty() {
        return div()
            .size(px(size))
            .flex_none()
            .rounded(px(8.))
            .bg(rgb(theme::WHITE))
            .p(px(3.))
            .child(images::cover(&a.logo, size - 6.0, size - 6.0, 4.0, cx))
            .into_any_element();
    }
    let label = a.bank_label();
    let initials: String = label.split_whitespace().filter_map(|w| w.chars().next()).take(2).collect::<String>().to_uppercase();
    div()
        .size(px(size))
        .flex_none()
        .rounded(px(8.))
        .bg(theme::avatar_color(&a.bin))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(size * 0.36))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(theme::WHITE))
        .child(SharedString::from(if initials.is_empty() { "₫".to_string() } else { initials }))
        .into_any_element()
}

impl Render for WalletDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let head = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(16.))
            .py(px(12.))
            .border_b_1()
            .border_color(rgb(theme::BORDER))
            .child(icons::icon("wallet", 22.0, theme::TEXT_BRIGHT))
            .child(
                div()
                    .flex_1()
                    .text_size(px(18.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme::TEXT_BRIGHT))
                    .child(if self.mode == Mode::Create { "Ví QR — Tạo mã chuyển khoản" } else { "Ví QR" }),
            )
            .child(ui::icon_button("wallet-close", "close", "Đóng").on_click(cx.listener(|_, _, _, cx| cx.emit(AppEvent::CloseModal))));
        let right = if self.mode == Mode::Create { self.render_create(cx) } else { self.render_detail(cx) };
        ui::dialog_card(900.)
            .h(px(640.))
            .track_focus(&self.focus_handle)
            .child(head)
            .child(div().flex_1().min_h_0().flex().child(self.render_list(cx)).child(right))
    }
}
