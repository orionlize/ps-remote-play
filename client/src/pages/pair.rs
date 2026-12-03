// SPDX-License-Identifier: AGPL-3.0-only
//! 配对新主机: pick the console, give the PSN account ID and the 8 digits
//! the PS5 shows. With a gateway, the gateway pairs and keeps the keys
//! (FR-CON-02); without one, this computer does. Artboard "Pair".

use gpui::{AnyElement, Context, ParentElement, Styled, Window, div, prelude::*, px};
use gpui_component::input::{Input, OtpInput};
use gpui_component::{Disableable as _, IconName, Sizable as _, Size, h_flex, v_flex};

use crate::app::{AppView, Page, PairStage, PsnStage, Screen};
use crate::model::*;
use crate::theme as t;
use crate::ui::{self, Rich, Tone};

impl AppView {
    pub fn render_pair(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let candidates = self.pair_candidates();
        let busy = matches!(self.pair.stage, PairStage::Busy);
        let done = matches!(self.pair.stage, PairStage::Done(_));
        let locked = busy || done;

        let crumbs = h_flex()
            .text_size(px(13.))
            .child(
                ui::link("crumb-hosts", "主机")
                    .on_click(cx.listener(|this, _, _, cx| this.go(Screen::Main(Page::Hosts), cx))),
            )
            .child(div().text_color(t::subtle()).child(" / 配对新主机"));

        let header = v_flex()
            .child(crumbs)
            .child(ui::page_title("配对新主机").mt(px(6.)))
            .child(
                ui::muted(match &self.gateway {
                    Some(gw) => format!(
                        "每台 PS5 只需配对一次。由网关 {} 配对，密钥存在网关上；在外面经网关串流用的就是这份配对。",
                        gw.name
                    ),
                    None => format!(
                        "每台 PS5 只需配对一次。由这台电脑直接配对，密钥存在 {}（只有你能读）；连上网关后要在网关上再配对一次。",
                        keys_dir()
                    ),
                })
                .mt(px(4.)),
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
                .child(ui::radio_dot(on))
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
                .child(
                    div().flex_1().min_w_0().child(
                        Rich::new()
                            .strong("按地址添加", t::text())
                            .color(" · 没发现它时，填 PS5 在家里局域网的 IP", t::muted()),
                    ),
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
        if by_address {
            hosts = hosts.child(
                div().pl(px(44.)).child(
                    Input::new(&self.inputs.pair_addr)
                        .h(px(36.))
                        .font_family(t::MONO_FONT)
                        .text_size(px(13.))
                        .max_w(px(320.))
                        .disabled(locked),
                ),
            );
        }
        let section = || ui::card().gap(px(12.)).p(px(20.));
        let pick = section().child(ui::step_title(1, "选择主机")).child(hosts);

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

        let to_hosts = cx.listener(|this, _, _, cx| this.go(Screen::Main(Page::Hosts), cx));
        let buttons = match &self.pair.stage {
            PairStage::Done(_) => {
                h_flex().child(ui::primary_button("pair-done", "回到主机").on_click(to_hosts))
            }
            stage => {
                let label = match stage {
                    PairStage::Busy => "正在配对…",
                    PairStage::Failed(_) => "重新配对",
                    _ => "开始配对",
                };
                h_flex()
                    .gap(px(8.))
                    .child(
                        ui::primary_button("pair-start", label)
                            .loading(busy)
                            .disabled(busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.start_pairing(window, cx)),
                            ),
                    )
                    .child(
                        ui::secondary_button("pair-cancel", "取消")
                            .h(px(40.))
                            .px(px(16.))
                            .on_click(to_hosts),
                    )
            }
        };
        column = column.child(buttons.flex_wrap().items_center());
        Self::page_body(720., column)
    }
}

impl AppView {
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
