// SPDX-License-Identifier: AGPL-3.0-only
//! 连接中: waking the console, logging in, and the first picture, with the
//! time each takes, and what to do when one fails. Artboard "Connecting".
//! When the console's user has a login passcode, the login step waits for it
//! here (no artboard yet: the steps card's look, with the pairing page's
//! digit boxes).

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement,
    SharedString, Styled, Window, div, px,
};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::OtpInput;
use gpui_component::spinner::Spinner;
use gpui_component::{Disableable as _, IconName, Sizable as _, Size, h_flex, v_flex};

use crate::app::{AppView, ConnectFailure, Passcode, WAKE_TIMEOUT};
use crate::model::*;
use crate::theme as t;
use crate::ui;

const WAKE_HELP: &str = "远程唤醒需要在 PS5 上打开：设定 → 系统 → 省电 → 待机模式中可使用的功能，里面的「与互联网保持连接」和「启动可通过网络打开PS5」。如果 PS5 已完全关机（不是待机），只能在家里按电源键开机。";

fn step_mark(icon: impl Into<gpui_component::Icon>, fg: gpui::Hsla, bg: gpui::Hsla) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(22.))
        .rounded_full()
        .bg(bg)
        .child(ui::icon(icon, 14., fg))
}

impl AppView {
    pub fn render_connecting(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(c) = &self.connect else {
            return div().into_any_element();
        };
        let Some(h) = self.hosts.get(c.host) else {
            return div().into_any_element();
        };
        let now = crate::app::now(cx);
        let gw = self.gateway.as_ref();
        let (profile, _) = recommended(gw);
        let route = match gw {
            Some(gw) => match gw.rtt_ms {
                Some(ms) => format!("{profile} · 经 {}（{} {ms} ms）", gw.name, gw.path.label()),
                None => format!("{profile} · 经 {}（{}）", gw.name, gw.path.label()),
            },
            None => format!("{profile} · 局域网直连 {}", h.addr),
        };
        let heading = if c.failed.is_some() {
            format!("没能连上{}", h.name)
        } else {
            format!("正在连接{}", h.name)
        };

        // The console waits for the passcode to be typed (or for the one
        // typed to be checked); one remembered here goes by itself.
        let typing = c.failed.is_none()
            && matches!(
                c.passcode,
                Some(Passcode::Asking { .. } | Passcode::Sent { .. })
            );
        let asking = c.failed.is_none() && matches!(c.passcode, Some(Passcode::Asking { .. }));

        let steps = c.steps.iter().enumerate().map(|(i, s)| {
            let done = i < c.current;
            let failed = c.failed.is_some() && i == c.current;
            let active = c.failed.is_none() && i == c.current;
            let pending = i > c.current;
            let mark = if done {
                step_mark(IconName::Check, t::ok(), t::ok_bg()).into_any_element()
            } else if failed {
                step_mark(IconName::Close, t::err(), t::err_bg()).into_any_element()
            } else if active && asking {
                step_mark(
                    gpui_kit_assets::IconName::LockKeyhole,
                    t::warn_text(),
                    t::warn_bg(),
                )
                .into_any_element()
            } else if active {
                Spinner::new()
                    .icon(IconName::LoaderCircle)
                    .color(t::accent_text())
                    .with_size(Size::Size(px(20.)))
                    .into_any_element()
            } else {
                div()
                    .size(px(18.))
                    .rounded_full()
                    .border_2()
                    .border_color(t::field_line())
                    .into_any_element()
            };
            let time = if done {
                s.took.map(seconds).unwrap_or_default()
            } else if failed {
                match c.failed {
                    Some(ConnectFailure::NotReady) => seconds(WAKE_TIMEOUT),
                    _ => String::new(),
                }
            } else if active && !asking {
                seconds(now - c.since)
            } else {
                String::new()
            };
            let detail = if failed {
                match c.failed {
                    Some(ConnectFailure::NotReady) => "30 秒内没有回应".into(),
                    Some(ConnectFailure::Stream(_)) => "没能开始串流".into(),
                    _ => "出错了".into(),
                }
            } else {
                s.detail.clone()
            };
            h_flex()
                .items_start()
                .gap(px(14.))
                .px(px(20.))
                .py(px(14.))
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .size(px(24.))
                        .mt(px(1.))
                        .child(mark),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if pending {
                                    t::subtle()
                                } else if failed {
                                    t::err()
                                } else {
                                    t::text()
                                })
                                .child(s.title),
                        )
                        .child(
                            div()
                                .text_size(px(13.))
                                .line_height(px(20.))
                                .text_color(if pending { t::subtle() } else { t::muted() })
                                .child(detail),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(t::MONO_FONT)
                        .text_size(px(13.))
                        .text_color(t::muted())
                        .child(time),
                )
        });

        let mut column = v_flex()
            .w_full()
            .max_w(px(560.))
            .gap(px(24.))
            .child(
                h_flex()
                    .gap(px(16.))
                    .child(
                        ui::icon_tile(gpui_kit_assets::IconName::Gamepad2, 56., t::text())
                            .bg(t::card())
                            .border_1()
                            .border_color(t::line()),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(ui::page_title(heading))
                            .child(ui::muted(route).mt(px(2.))),
                    ),
            )
            .child(ui::card().rounded(px(14.)).py(px(8.)).children(steps));

        if typing {
            column = column.child(self.render_passcode(cx));
        }

        if let Some(failure) = &c.failed {
            let (title, body): (&str, SharedString) = match failure {
                ConnectFailure::NotReady => ("PS5 30 秒内没有醒来", WAKE_HELP.into()),
                ConnectFailure::Other(e) => ("没能唤醒 PS5", e.clone()),
                ConnectFailure::Stream(e) => ("没能开始串流", e.clone()),
            };
            column = column.child(
                v_flex()
                    .gap(px(8.))
                    .px(px(18.))
                    .py(px(16.))
                    .rounded(px(12.))
                    .bg(t::err_bg())
                    .border_1()
                    .border_color(t::err_line())
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t::err())
                            .child(title),
                    )
                    .child(div().child(body)),
            );
        } else if !typing {
            let lead = if self.settings.fullscreen {
                "连上后进入全屏。串流中按"
            } else {
                "连上后在这个窗口里串流。串流中按"
            };
            column = column.child(
                h_flex()
                    .flex_wrap()
                    .gap(px(6.))
                    .text_color(t::muted())
                    .child(lead)
                    .child(ui::menu_keys())
                    .child("呼出串流菜单，在菜单里断开。"),
            );
        }

        let buttons = if c.failed.is_some() {
            h_flex()
                .gap(px(8.))
                .child(
                    ui::primary_button("retry", "重试")
                        .icon(IconName::RefreshCw)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.retry_connect(window, cx)),
                        ),
                )
                .child(
                    ui::secondary_button("back", "返回主机")
                        .h(px(40.))
                        .px(px(16.))
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_connect(cx))),
                )
        } else {
            let cancel = ui::secondary_button("cancel", "取消")
                .h(px(40.))
                .px(px(16.))
                .on_click(cx.listener(|this, _, _, cx| this.cancel_connect(cx)));
            let unlock = typing.then(|| {
                let sent = !asking;
                let complete = self.inputs.login_pin.read(cx).value().len() == 4;
                ui::primary_button("unlock", if sent { "正在解锁" } else { "解锁" })
                    .icon(gpui_kit_assets::IconName::LockKeyholeOpen)
                    .loading(sent)
                    .disabled(sent || !complete)
                    .on_click(cx.listener(|this, _, window, cx| this.submit_passcode(window, cx)))
            });
            h_flex().gap(px(8.)).children(unlock).child(cancel)
        };
        column = column.child(buttons);

        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .px(px(16.))
            .py(px(48.))
            .child(column)
            .into_any_element()
    }
}

impl AppView {
    /// The console's user has a login passcode: the digits, whether to
    /// remember them here, and why the last ones were turned down.
    fn render_passcode(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (sent, wrong) = match self.connect.as_ref().and_then(|c| c.passcode.as_ref()) {
            Some(Passcode::Asking { wrong }) => (false, *wrong),
            _ => (true, None),
        };
        ui::card()
            .rounded(px(14.))
            .gap(px(16.))
            .px(px(20.))
            .py(px(18.))
            .child(
                h_flex()
                    .items_start()
                    .gap(px(14.))
                    .child(ui::icon_tile(
                        gpui_kit_assets::IconName::LockKeyhole,
                        40.,
                        t::accent_text(),
                    ))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("输入 PS5 登录密码"),
                            )
                            .child(ui::muted(
                                "PS5 上这位用户设了 4 位登录密码，主机停在登录这一步等它。输入后远程解锁，不用到主机跟前。",
                            )),
                    ),
            )
            .child(
                h_flex().child(
                    OtpInput::new(&self.inputs.login_pin)
                        .with_size(Size::Size(px(44.)))
                        .disabled(sent),
                ),
            )
            .children(wrong.map(|why| {
                h_flex()
                    .id("passcode-wrong")
                    .debug_selector(|| "passcode-wrong".into())
                    .gap(px(8.))
                    .text_color(t::err())
                    .child(ui::icon(IconName::CircleX, 16., t::err()))
                    .child(why)
            }))
            .child(
                h_flex().child(
                    div().debug_selector(|| "remember-passcode".into()).child(
                        Checkbox::new("remember-passcode")
                            .label("在这台电脑上记住，下次自动解锁")
                            .checked(self.remember_passcode)
                            .disabled(sent)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.remember_passcode = *checked;
                                cx.notify();
                            })),
                    ),
                ),
            )
    }
}
