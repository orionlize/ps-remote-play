// SPDX-License-Identifier: AGPL-3.0-only
//! 添加主机, a dialog over the hosts page: pick the console, name it if
//! you like, give the PSN account ID and the 8 digits the PS5 shows. With a
//! gateway, the gateway pairs and keeps the keys (FR-CON-02); without one,
//! this computer does. Also 重命名 for a console already added.

use gpui::{AnyElement, Context, KeyDownEvent, ParentElement, Styled, Window, div, prelude::*, px};
use gpui_component::input::{Input, OtpInput};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{Disableable as _, IconName, Sizable as _, Size, h_flex, v_flex};

use crate::app::{AppView, PairStage, PsnStage};
use crate::model::*;
use crate::theme as t;
use crate::ui::{self, Rich, Tone};

impl AppView {
    pub fn render_pair(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let candidates = self.pair_candidates();
        let busy = matches!(self.pair.stage, PairStage::Busy);
        let done = matches!(self.pair.stage, PairStage::Done(_));
        let locked = busy || done;

        let header = ui::dialog_header(
            ui::icon_tile(IconName::Plus, 40., t::accent_text()).bg(t::selected()),
            "添加主机",
            match &self.gateway {
                Some(gw) => format!(
                    "每台 PS5 只需配对一次。由网关 {} 配对，密钥存在网关上；在外面经网关串流用的就是这份配对。",
                    gw.name
                ),
                None => format!(
                    "每台 PS5 只需配对一次。由这台电脑直接配对，密钥存在 {}（只有你能读）。",
                    keys_dir()
                ),
            },
        );

        // 1. Which console.
        let row = |id: (&'static str, usize), on: bool| {
            h_flex()
                .debug_selector(move || format!("{}-{}", id.0, id.1))
                .id(id)
                .gap(px(12.))
                .px(px(14.))
                .py(px(12.))
                .rounded(px(10.))
                .border_1()
                .when(on, |d| d.bg(t::selected()).border_color(t::accent()))
                .when(!on, |d| {
                    d.bg(t::sidebar())
                        .border_color(t::divider())
                        .hover(|s| s.border_color(t::line_strong()))
                })
                .when(!locked, |d| d.cursor_pointer())
                // As tall as a line of text, so the dot stays on the title's
                // line when the row grows (按地址添加's address field).
                .child(
                    div()
                        .h(px(22.))
                        .flex()
                        .items_center()
                        .child(ui::radio_dot(on)),
                )
        };
        let by_address = self.pair.choice >= candidates.len();
        let mut hosts = v_flex().gap(px(8.));
        for (n, &ix) in candidates.iter().enumerate() {
            let h = &self.hosts[ix];
            let state = h.power.label();
            hosts = hosts.child(
                row(("pair-choice", n), self.pair.choice == n)
                    .child(
                        div().flex_1().min_w_0().child(
                            Rich::new()
                                .strong(&h.name, t::text())
                                .color(&format!(" · {} · {state}", h.addr), t::muted()),
                        ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(12.))
                            .text_color(t::muted())
                            .child(if self.gateway.is_some() {
                                "网关发现"
                            } else {
                                "在局域网发现"
                            }),
                    )
                    .when(!locked, |d| {
                        d.on_click(cx.listener(move |this, _, _, cx| {
                            this.pair.choice = n;
                            this.pair.error = None;
                            cx.notify();
                        }))
                    }),
            );
        }
        let manual = candidates.len();
        hosts = hosts.child(
            row(("pair-choice", manual), by_address)
                .items_start()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(10.))
                        .child(
                            Rich::new()
                                .strong("按地址添加", t::text())
                                .color(" · 没发现它时，填 PS5 在家里局域网的 IP", t::muted()),
                        )
                        // Under its own title, inside the row.
                        .when(by_address, |d| {
                            d.child(
                                Input::new(&self.inputs.pair_addr)
                                    .h(px(36.))
                                    .font_family(t::MONO_FONT)
                                    .text_size(px(13.))
                                    .max_w(px(320.))
                                    .disabled(locked),
                            )
                        }),
                )
                .when(!locked, |d| {
                    d.on_click(cx.listener(move |this, _, _, cx| {
                        this.pair.choice = manual;
                        this.pair.error = None;
                        cx.notify();
                    }))
                }),
        );
        let asleep = candidates
            .get(self.pair.choice)
            .map(|&ix| &self.hosts[ix])
            .filter(|h| h.power == Power::Standby);
        if let Some(h) = asleep {
            hosts = hosts.child(ui::notice(
                Tone::Warn,
                IconName::TriangleAlert,
                Rich::new().plain(&format!(
                    "{} 在待机。配对时 PS5 要开着，并停在「关联设备」那一页；还没配对的主机没法远程唤醒，先在 PS5 上按电源键开机。",
                    h.name
                )),
                None,
            ));
        }
        let section = || {
            v_flex()
                .gap(px(12.))
                .pt(px(20.))
                .border_t_1()
                .border_color(t::divider())
        };
        let pick = section()
            .child(ui::step_title(1, "选择主机"))
            .child(hosts)
            .child(
                v_flex()
                    .gap(px(6.))
                    .pt(px(8.))
                    .child(ui::caption("名称（可选）"))
                    .child(
                        Input::new(&self.inputs.pair_name)
                            .h(px(36.))
                            .max_w(px(360.))
                            .disabled(locked),
                    )
                    .child(ui::small(format!(
                        "主机页上显示这个名字，最多 {} 个字。",
                        consoles::NAME_MAX
                    ))),
            );

        // 2. Account ID.
        let psn_busy = matches!(self.pair.psn.stage, PsnStage::Busy);
        let mut account = section()
            .child(ui::step_title(2, "PSN 账号 ID"))
            .child(ui::muted(
                "用 PSN 登录自动获取（在浏览器里登录，本应用碰不到你的密码），或者手动填写。",
            ))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(
                        div().flex_1().min_w(px(280.)).child(
                            Input::new(&self.inputs.account)
                                .h(px(36.))
                                .font_family(t::MONO_FONT)
                                .text_size(px(13.))
                                .disabled(locked || psn_busy),
                        ),
                    )
                    .child(
                        ui::secondary_button("psn-login", "用 PSN 登录获取")
                            .icon(IconName::ExternalLink)
                            .disabled(locked || psn_busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_psn_login(window, cx)),
                            ),
                    ),
            );
        if let Some((filled, _)) = &self.pair.psn.filled {
            account = account.child(
                h_flex()
                    .gap(px(6.))
                    .text_size(px(13.))
                    .text_color(t::ok())
                    .child(ui::icon(IconName::Check, 14., t::ok()))
                    .child(filled.clone()),
            );
        }
        if !matches!(self.pair.psn.stage, PsnStage::Closed) {
            account = account.child(self.render_psn_login(locked, cx));
        }

        // 3. The digits.
        let pin = section()
            .child(ui::step_title(3, "PS5 上显示的 8 位数字"))
            .child(
                div().text_color(t::muted()).child(
                    Rich::new()
                        .plain("在 PS5 上打开 ")
                        .color("设定 → 系统 → 远程游玩 → 关联设备", t::text())
                        .plain("，把屏幕上的数字填到这里。"),
                ),
            )
            .child(
                h_flex().child(
                    OtpInput::new(&self.inputs.pin)
                        .groups(2)
                        .with_size(Size::Size(px(44.)))
                        .disabled(locked),
                ),
            );

        let mut column = v_flex()
            .gap(px(20.))
            .child(header)
            .child(pick)
            .child(account)
            .child(pin);
        if let Some(error) = &self.pair.error {
            column = column.child(ui::banner(Tone::Error, None, error, None));
        }
        match &self.pair.stage {
            PairStage::Failed(e) => {
                let (title, body) = match e {
                    PairError::Rejected => (
                        "PS5 拒绝了配对。",
                        "多半是数字或账号 ID 不对：数字每次打开「关联设备」都会变，账号 ID 要和 PS5 上登录的用户一致。".to_owned(),
                    ),
                    PairError::NoAnswer => (
                        "PS5 没有回应。",
                        "确认地址没填错、PS5 开着（不是待机），并且停在「关联设备」那一页。".to_owned(),
                    ),
                    PairError::Other(e) => ("没能配对。", e.clone()),
                };
                column = column.child(ui::banner(Tone::Error, Some(title), &body, None))
            }
            PairStage::Done(name) => {
                let title = format!("{name} 配对好了。");
                column = column.child(ui::banner(
                    Tone::Ok,
                    Some(title.as_str()),
                    "以后在主机页直接连接，待机时也能远程唤醒。",
                    None,
                ))
            }
            PairStage::Editing | PairStage::Busy => {}
        }

        let close = cx.listener(|this, _, _, cx| this.close_pair(cx));
        let buttons = match &self.pair.stage {
            PairStage::Done(_) => h_flex()
                .justify_end()
                .child(ui::primary_button("pair-done", "完成").on_click(close)),
            stage => {
                let label = match stage {
                    PairStage::Busy => "正在配对…",
                    PairStage::Failed(_) => "重新配对",
                    _ => "开始配对",
                };
                h_flex()
                    .justify_end()
                    .gap(px(8.))
                    .child(
                        ui::secondary_button("pair-cancel", "取消")
                            .h(px(40.))
                            .px(px(16.))
                            .disabled(busy)
                            .on_click(close),
                    )
                    .child(
                        ui::primary_button("pair-start", label)
                            .loading(busy)
                            .disabled(busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.start_pairing(window, cx)),
                            ),
                    )
            }
        };
        // The steps scroll; the buttons stay at the foot.
        let height = f32::from(window.viewport_size().height) - 200.;
        ui::dialog(
            "pair",
            680.,
            cx.listener(|this, _, _, cx| this.close_pair(cx)),
            v_flex()
                .gap(px(20.))
                .child(
                    div()
                        .id("pair-steps")
                        .max_h(px(height.max(240.)))
                        .overflow_y_scrollbar()
                        .child(column.pr(px(8.))),
                )
                .child(buttons.flex_wrap().items_center()),
        )
        .track_focus(&self.dialog_focus)
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                this.close_pair(cx);
            }
        }))
        .into_any_element()
    }
}

impl AppView {
    /// 编辑主机 for a console already added: its name and note (备注).
    pub fn render_edit(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(h) = self.hosts.get(ix) else {
            return div().into_any_element();
        };
        let where_ = match (&self.gateway, h.paired) {
            (Some(gw), true) => format!(
                "名称和备注存在网关 {} 上，用这个网关的设备都会看到。",
                gw.name
            ),
            _ => "名称和备注存在这台电脑的配对记录里。".to_owned(),
        };
        let field = |label: &'static str, input, hint: String| {
            v_flex()
                .gap(px(6.))
                .child(ui::caption(label))
                .child(Input::new(input).h(px(36.)))
                .child(ui::small(hint))
        };
        ui::dialog(
            "edit-host",
            480.,
            cx.listener(|this, _, _, cx| this.close_edit(cx)),
            v_flex()
                .gap(px(16.))
                .child(ui::dialog_header(
                    ui::icon_tile(gpui_kit_assets::IconName::Pencil, 40., t::accent_text())
                        .bg(t::selected()),
                    format!("编辑{}", h.name),
                    where_,
                ))
                .child(field(
                    "名称",
                    &self.inputs.rename,
                    format!("主机卡片上的大字，最多 {} 个字。", consoles::NAME_MAX),
                ))
                .child(field(
                    "备注（可选）",
                    &self.inputs.note,
                    format!(
                        "写在名称下面，最多 {} 个字；清空就删掉备注。",
                        consoles::NOTE_MAX
                    ),
                ))
                .child(
                    h_flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            ui::secondary_button("edit-cancel", "取消")
                                .on_click(cx.listener(|this, _, _, cx| this.close_edit(cx))),
                        )
                        .child(
                            ui::primary_button("edit-save", "保存")
                                .h(px(36.))
                                .px(px(16.))
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.confirm_edit(window, cx)
                                    }),
                                ),
                        ),
                ),
        )
        .track_focus(&self.dialog_focus)
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
            match event.keystroke.key.as_str() {
                "escape" => this.close_edit(cx),
                "enter" => this.confirm_edit(window, cx),
                _ => {}
            }
        }))
        .into_any_element()
    }

    /// Under the account ID while Sony's sign-in page is open: where to
    /// paste the address it ends on.
    fn render_psn_login(&self, locked: bool, cx: &mut Context<Self>) -> AnyElement {
        let busy = matches!(self.pair.psn.stage, PsnStage::Busy);
        let mut panel = ui::well()
            .gap(px(10.))
            .child(
                div().text_color(t::muted()).child(
                    Rich::new()
                        .plain("浏览器里打开了 PSN 登录页。登录完成后，页面上只剩一个词 ")
                        .color("redirect", t::text())
                        .plain("，这时把地址栏里的整个网址复制，粘贴到下面。"),
                ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(
                        div().flex_1().min_w(px(280.)).child(
                            Input::new(&self.inputs.psn_redirect)
                                .h(px(36.))
                                .font_family(t::MONO_FONT)
                                .text_size(px(13.))
                                .disabled(locked || busy),
                        ),
                    )
                    .child(
                        ui::secondary_button(
                            "psn-fetch",
                            if busy {
                                "正在获取…"
                            } else {
                                "获取账号 ID"
                            },
                        )
                        .loading(busy)
                        .disabled(locked || busy)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.fetch_psn_account(window, cx)),
                        ),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_x(px(16.))
                    .gap_y(px(4.))
                    .text_size(px(13.))
                    .child(div().text_color(t::muted()).child("浏览器没打开？"))
                    .child(ui::link("psn-copy-url", "复制登录网址").on_click(
                        cx.listener(|this, _, window, cx| this.copy(&psn::login_url(), window, cx)),
                    ))
                    .child(ui::link("psn-reopen", "重新打开").on_click(
                        cx.listener(|this, _, window, cx| this.open_psn_login(window, cx)),
                    ))
                    .child(
                        ui::link("psn-cancel", "取消")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_psn_login(cx))),
                    ),
            );
        if let PsnStage::Failed(e) = &self.pair.psn.stage {
            let (title, body) = psn_error(e);
            panel = panel.child(ui::banner(Tone::Error, Some(title), &body, None));
        }
        panel.into_any_element()
    }
}

/// What went wrong with the PSN sign-in, and what to do about it.
fn psn_error(e: &psn::Error) -> (&'static str, String) {
    match e {
        psn::Error::NotRedirect => (
            "这不是登录完成后的网址。",
            format!("要复制的网址以 {} 开头。", psn::REDIRECT),
        ),
        psn::Error::NoCode => (
            "网址里没有登录码。",
            "等页面只剩 redirect 一个词以后，再复制地址栏。".into(),
        ),
        psn::Error::Denied(why) => (
            "PSN 没有完成登录。",
            format!("Sony 的回复：{why}。点「重新打开」再登录一次。"),
        ),
        psn::Error::CodeRejected => (
            "登录码已经失效。",
            "登录码只能用一次，几分钟后就过期。点「重新打开」再登录一次。".into(),
        ),
        psn::Error::Network(e) => (
            "连不上 PSN。",
            format!("{e}。检查网络或代理后点「获取账号 ID」重试，也可以手动填写账号 ID。"),
        ),
        psn::Error::Server(e) => (
            "PSN 的回复看不懂。",
            format!("{e}。稍后再试，或者手动填写账号 ID。"),
        ),
    }
}

/// Where the pairings are kept, as the page shows it.
fn keys_dir() -> String {
    consoles::store::dir()
        .map(|d| crate::pages::tilde(&d))
        .unwrap_or_else(|_| "~/.config/ps-streaming/hosts".into())
}
