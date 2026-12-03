// SPDX-License-Identifier: AGPL-3.0-only
//! 主机: the gateway, a big card for the first paired console, and a row
//! for each other console paired or found on the home network. Artboard
//! "Main".

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, Styled, Window, div, prelude::*,
    px,
};
use gpui_component::{Disableable as _, IconName, h_flex, v_flex};

use crate::app::{AppView, Page, Screen};
use crate::model::*;
use crate::theme as t;
use crate::ui::{self, Rich, Tone};

const OFFLINE_HINT: &str = "在局域网里没找到它。确认 PS5 已通电、和这台电脑在同一个局域网里；在待机状态下唤醒，需要在 PS5 上打开「设定 → 系统 → 省电 → 待机模式中可使用的功能」里的「与互联网保持连接」和「启动可通过网络打开PS5」。";

impl AppView {
    pub fn render_hosts(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let gw = self.gateway.as_ref();
        let rediscovering = self.busy.rediscover;
        let header = h_flex()
            .flex_wrap()
            .items_end()
            .gap_x(px(16.))
            .gap_y(px(12.))
            .mb(px(8.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(300.))
                    .child(ui::page_title("主机"))
                    .child(
                        ui::muted(match gw {
                            Some(gw) => format!("网关 {} 在家里局域网发现的 PS5", gw.name),
                            None => "这台电脑配对过的 PS5，和在局域网里发现的 PS5".to_owned(),
                        })
                        .mt(px(4.)),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        ui::secondary_button(
                            "rediscover",
                            if rediscovering {
                                "正在发现…"
                            } else {
                                "重新发现"
                            },
                        )
                        .icon(IconName::RefreshCw)
                        .loading(rediscovering)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.rediscover(true, window, cx)),
                        ),
                    )
                    .child(
                        ui::secondary_button("pair-new", "配对新主机")
                            .icon(IconName::Plus)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.open_pair(None, window, cx)),
                            ),
                    ),
            );

        let mut body = v_flex().gap(px(16.)).child(header);
        if self.powersave().is_some() {
            body = body.child(ui::banner(
                Tone::Warn,
                Some("Wi-Fi 省电模式已开启"),
                " · 网卡会间歇休眠，串流时出现规律性卡顿。",
                Some(
                    ui::warn_button("wifi-fix", "查看关闭方法")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.go(Screen::Main(Page::Diagnostics), cx)
                        }))
                        .into_any_element(),
                ),
            ));
        }
        if gw.is_some_and(|gw| gw.path == PathKind::Derp) {
            body = body.child(ui::banner(
                Tone::Warn,
                Some("经 DERP 中继连接网关（TCP）"),
                " · 丢包时画面会明显卡顿。已按保守档位推荐；部署国内 Peer Relay 能改善。",
                Some(
                    ui::warn_button("derp-guide", "部署指南")
                        .on_click(cx.listener(|this, _, _, cx| this.open_relay_guide(cx)))
                        .into_any_element(),
                ),
            ));
        }
        body = body.child(self.gateway_card(gw, cx));

        let primary = self.primary_host();
        let (title, hint) = match gw {
            None => (
                "还没有配对的主机",
                "每台 PS5 配对一次，以后就能从这里唤醒和连接。配对时 PS5 要开着，和这台电脑在同一个局域网里。",
            ),
            Some(_) if self.hosts.iter().any(|h| h.local_pairing) => (
                "网关还没有配对的主机",
                "这台电脑配对过的 PS5 连上网关就会自动同步过去，不用在 PS5 上再输一次 PIN；没同步成的点下面的「同步到网关」再试。",
            ),
            Some(_) => (
                "网关还没有配对的主机",
                "每台 PS5 经网关配对一次，以后在外面也能唤醒和连接。配对时 PS5 要开着，和网关在同一个局域网里。",
            ),
        };
        body = match primary {
            Some(ix) => body.child(self.host_card(ix, gw, cx)),
            None => body.child(
                ui::card()
                    .gap(px(12.))
                    .p(px(24.))
                    .child(ui::section_title(title))
                    .child(ui::muted(hint))
                    .child(h_flex().child(
                        ui::primary_button("pair-first", "配对新主机").on_click(
                            cx.listener(|this, _, window, cx| this.open_pair(None, window, cx)),
                        ),
                    )),
            ),
        };
        for ix in (0..self.hosts.len()).filter(|&ix| Some(ix) != primary) {
            body = body.child(self.host_row(ix, cx));
        }
        Self::page_body(960., body)
    }

    fn gateway_card(&self, gw: Option<&Gateway>, cx: &mut Context<Self>) -> AnyElement {
        if let (None, Some((addr, why))) = (gw, &self.gateway_down) {
            let retrying = self.busy.gateway;
            let addr = addr.clone();
            return ui::card()
                .debug_selector(|| "gateway-down".into())
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_x(px(16.))
                .gap_y(px(12.))
                .px(px(20.))
                .py(px(16.))
                .child(ui::icon_tile(gpui_kit_assets::IconName::Server, 40., t::warn()))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(260.))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child(format!("网关 {addr} 连不上")),
                        )
                        .child(ui::small(format!(
                            "{why}。下面先列出这台电脑在局域网里找到的 PS5；在外面要等网关连上才能串流。"
                        ))),
                )
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(
                            ui::secondary_button("gateway-retry", if retrying { "正在连接…" } else { "重试" })
                                .loading(retrying)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.connect_gateway(addr.clone(), false, window, cx)
                                })),
                        )
                        .child(
                            ui::secondary_button("open-gateway", "切换网关")
                                .on_click(cx.listener(|this, _, _, cx| this.go(Screen::Gateway, cx))),
                        ),
                )
                .into_any_element();
        }
        let Some(gw) = gw else {
            return ui::card()
                .debug_selector(|| "gateway-empty".into())
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_x(px(16.))
                .gap_y(px(12.))
                .px(px(20.))
                .py(px(16.))
                .child(ui::icon_tile(gpui_kit_assets::IconName::Server, 40., t::subtle()))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(260.))
                        .child(div().font_weight(FontWeight::MEDIUM).child("还没连接网关"))
                        .child(ui::small(
                            "现在只能在家里用：这台电脑直接在局域网里找 PS5、唤醒它。在外面串流要先连上家里的网关。",
                        )),
                )
                .child(
                    ui::secondary_button("open-gateway", "连接网关")
                        .on_click(cx.listener(|this, _, _, cx| this.go(Screen::Gateway, cx))),
                )
                .into_any_element();
        };
        ui::card()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_x(px(32.))
            .gap_y(px(12.))
            .px(px(20.))
            .py(px(16.))
            .child(
                h_flex()
                    .flex_1()
                    .min_w(px(260.))
                    .gap(px(12.))
                    .child(ui::icon_tile(
                        gpui_kit_assets::IconName::Server,
                        40.,
                        t::muted(),
                    ))
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(format!("网关 {}", gw.name)),
                            )
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(18.))
                                    .text_color(t::muted())
                                    .child(format!(
                                        "{} · 断开后保持会话 {} 分钟",
                                        gw.address, self.settings.keep_minutes
                                    )),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_x(px(32.))
                    .gap_y(px(8.))
                    .child(ui::stat("线路", gw.path.label(), Self::path_color(gw.path)))
                    .child(ui::stat(
                        "往返延迟",
                        gw.rtt_ms.map_or("--".to_owned(), |ms| format!("{ms} ms")),
                        t::text(),
                    ))
                    .child(ui::stat("网关版本", gw.version.clone(), t::text())),
            )
            .child(
                ui::link("switch-gateway", "切换网关")
                    .text_size(px(13.))
                    .on_click(cx.listener(|this, _, _, cx| this.go(Screen::Gateway, cx))),
            )
            .into_any_element()
    }

    fn host_state(&self, ix: usize) -> (String, gpui::Hsla, gpui::Hsla) {
        let h = &self.hosts[ix];
        let waking = self.busy.waking == Some(ix);
        let (label, fg, bg) = if let Some(other) = &h.in_use_by {
            return (format!("{} 使用中", other.device), t::warn(), t::warn_bg());
        } else if h.kept_until.is_some() {
            ("会话保持中", t::accent_text(), t::selected())
        } else if waking {
            ("正在唤醒", t::standby_text(), t::standby_bg())
        } else {
            let label = h.power.label();
            match h.power {
                Power::Standby => (label, t::standby_text(), t::standby_bg()),
                Power::Ready => (label, t::ok(), t::ok_bg()),
                Power::Offline | Power::Unknown => (label, t::muted(), t::raised()),
            }
        };
        (label.into(), fg, bg)
    }

    /// The buttons for a paired console, by its state.
    fn host_actions(&self, ix: usize, size: f32, cx: &mut Context<Self>) -> gpui::Div {
        let h = &self.hosts[ix];
        let waking = self.busy.waking == Some(ix);
        let secondary = |id: (&'static str, usize), label: &'static str| {
            ui::secondary_button(id, label).h(px(size)).px(px(16.))
        };
        let primary = |id: (&'static str, usize), label: &'static str| {
            ui::primary_button(id, label).h(px(size))
        };
        let connect = cx.listener(move |this, _, window, cx| this.start_connect(ix, window, cx));
        let actions = h_flex().flex_wrap().items_center().gap(px(8.)).child(
            ui::icon_button(("forget", ix), gpui_kit_assets::IconName::Trash, "删除配对")
                .size(px(size))
                .on_click(cx.listener(move |this, _, window, cx| this.open_forget(ix, window, cx))),
        );
        if h.in_use_by.is_some() {
            return actions.child(primary(("takeover", ix), "接管").on_click(
                cx.listener(move |this, _, window, cx| this.open_takeover(ix, window, cx)),
            ));
        }
        if h.kept_until.is_some() {
            return actions
                .child(secondary(("end-session", ix), "结束会话").on_click(
                    cx.listener(move |this, _, window, cx| this.end_kept(ix, window, cx)),
                ))
                .child(
                    primary(("resume", ix), "继续串流")
                        .icon(IconName::Play)
                        .on_click(connect),
                );
        }
        match h.power {
            Power::Standby => actions
                .child(
                    secondary(
                        ("wake", ix),
                        if waking {
                            "正在唤醒…"
                        } else {
                            "仅唤醒"
                        },
                    )
                    .loading(waking)
                    .on_click(cx.listener(move |this, _, window, cx| this.wake(ix, window, cx))),
                )
                .child(
                    primary(("wake-connect", ix), "唤醒并连接")
                        .icon(gpui_kit_assets::IconName::Power)
                        .disabled(waking)
                        .on_click(connect),
                ),
            Power::Ready => actions.child(
                primary(("connect", ix), "连接")
                    .icon(IconName::Play)
                    .on_click(connect),
            ),
            Power::Offline => actions
                .child(
                    secondary(("rediscover-host", ix), "重新发现")
                        .loading(self.busy.rediscover)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.rediscover(true, window, cx)),
                        ),
                )
                .child(primary(("connect", ix), "连接").disabled(true)),
            Power::Unknown => actions.child(
                primary(("connect", ix), "连接")
                    .icon(IconName::Play)
                    .disabled(true),
            ),
        }
    }

    fn host_card(
        &self,
        ix: usize,
        gw: Option<&Gateway>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let h = &self.hosts[ix];
        let (label, fg, bg) = self.host_state(ix);
        let mut meta = if h.addr.is_empty() {
            "已配对".to_owned()
        } else {
            format!("{} · 已配对", h.addr)
        };
        if let Some(last) = &h.last_stream {
            meta.push_str(&format!(" · 上次串流：{last}"));
        }
        let header = h_flex()
            .flex_wrap()
            .items_start()
            .gap(px(16.))
            .child(ui::icon_tile(
                gpui_kit_assets::IconName::Gamepad2,
                56.,
                t::text(),
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(260.))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .line_height(px(28.))
                                    .font_weight(FontWeight::BOLD)
                                    .child(h.name.clone()),
                            )
                            .child(ui::chip(label, fg, bg)),
                    )
                    .child(
                        div()
                            .mt(px(4.))
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .text_color(t::muted())
                            .child(meta),
                    ),
            )
            .child(self.host_actions(ix, 40., cx));

        let now = crate::app::now(cx);
        let notice = if let Some(other) = &h.in_use_by {
            Some(ui::notice(
                Tone::Warn,
                IconName::TriangleAlert,
                Rich::new().plain(&format!(
                    "另一台设备「{}」正在串流这台 PS5。一台 PS5 同时只能由一台设备控制。",
                    other.device
                )),
                None,
            ))
        } else if let Some(until) = h.kept_until {
            Some(ui::notice(
                Tone::Info,
                gpui_kit_assets::IconName::Clock,
                Rich::new()
                    .plain("网关还保持着上次的会话，剩余 ")
                    .bold(&mm_ss(remaining(until, now)), t::accent_text())
                    .plain("。继续串流不用重新握手，约 1 秒出画；时间到了网关会结束会话。"),
                None,
            ))
        } else if h.power == Power::Offline {
            Some(ui::notice(
                Tone::Neutral,
                IconName::Info,
                Rich::new().plain(OFFLINE_HINT),
                None,
            ))
        } else {
            None
        };

        let (profile, hint) = recommended(gw);
        let preset_name = if self.settings.is_customized() {
            format!("{}（已微调）", self.settings.preset.label())
        } else {
            self.settings.preset.label().to_owned()
        };
        let interp = self.settings.interp;
        let well = || ui::well().flex_1().min_w(px(240.));
        let wells = div()
            .flex()
            .flex_wrap()
            .gap(px(12.))
            .child(
                well()
                    .child(ui::caption("推荐档位"))
                    .child(div().font_weight(FontWeight::MEDIUM).child(profile))
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(t::muted())
                            .child(hint),
                    ),
            )
            .child(
                well()
                    .child(ui::caption("串流设置（全局）"))
                    .child(div().font_weight(FontWeight::MEDIUM).child(format!(
                        "{preset_name} · {}",
                        self.settings.quality_summary()
                    )))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(t::muted())
                            .child("所有 PS5 共用 · ")
                            .child(
                                ui::link("change-profile", "去设置更改").on_click(cx.listener(
                                    |this, _, _, cx| this.go(Screen::Main(Page::Settings), cx),
                                )),
                            ),
                    ),
            )
            .child(
                well()
                    .child(ui::caption("补帧（全局）"))
                    .child(div().font_weight(FontWeight::MEDIUM).child(interp.label()))
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(18.))
                            .text_color(t::muted())
                            .child(interp.effect(DISPLAY_HZ, self.settings.fps)),
                    ),
            );

        ui::card()
            .gap(px(20.))
            .p(px(24.))
            .rounded(px(14.))
            .child(header)
            .children(notice)
            .child(wells)
    }

    /// A console other than the big card's: unpaired ones offer pairing.
    fn host_row(&self, ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let h = &self.hosts[ix];
        let (state, _, _) = self.host_state(ix);
        let meta = if h.paired {
            format!("{} · {state} · 已配对", h.addr)
        } else if h.local_pairing {
            format!("{} · {state} · 这台电脑配对过，网关还没有", h.addr)
        } else {
            format!("{} · {state} · 还没配对", h.addr)
        };
        let action = if h.paired {
            self.host_actions(ix, 36., cx).into_any_element()
        } else if h.local_pairing {
            let this_one = self.busy.syncing.is_some() && self.busy.syncing == h.mac;
            ui::secondary_button(
                ("sync-host", ix),
                if this_one {
                    "正在同步…"
                } else {
                    "同步到网关"
                },
            )
            .loading(this_one)
            .disabled(self.busy.syncing.is_some() && !this_one)
            .tooltip("把这台电脑上的配对交给网关保存，网关不用再和 PS5 配对一次")
            .on_click(cx.listener(move |this, _, window, cx| this.sync_pairing(ix, window, cx)))
            .into_any_element()
        } else {
            ui::secondary_button(("pair-host", ix), "配对")
                .on_click(
                    cx.listener(move |this, _, window, cx| this.open_pair(Some(ix), window, cx)),
                )
                .into_any_element()
        };
        ui::card()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_x(px(16.))
            .gap_y(px(12.))
            .px(px(20.))
            .py(px(16.))
            .child(ui::icon_tile(
                gpui_kit_assets::IconName::Gamepad2,
                40.,
                t::muted(),
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(240.))
                    .child(div().font_weight(FontWeight::MEDIUM).child(h.name.clone()))
                    .child(
                        div()
                            .text_size(px(13.))
                            .line_height(px(18.))
                            .text_color(t::muted())
                            .child(meta),
                    ),
            )
            .child(action)
    }

    pub fn open_takeover(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.takeover = Some(ix);
        self.dialog_focus.focus(window, cx);
        cx.notify();
    }

    fn close_takeover(&mut self, cx: &mut Context<Self>) {
        self.takeover = None;
        cx.notify();
    }

    /// "客厅 PS5 正在被另一台设备使用" over the hosts page (FR-GW-05).
    /// Artboard "会话接管·新设备确认".
    pub fn render_takeover(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let h = &self.hosts[ix];
        let Some(other) = h.in_use_by.clone() else {
            return div().into_any_element();
        };
        let played = if other.minutes == 0 {
            "刚开始串流".to_owned()
        } else {
            format!("已串流 {} 分钟", other.minutes)
        };
        // The gateway ends the other stream as ours starts: the connecting
        // page takes it from here.
        let footer = h_flex()
            .justify_end()
            .gap(px(8.))
            .child(
                ui::secondary_button("takeover-cancel", "取消")
                    .on_click(cx.listener(|this, _, _, cx| this.close_takeover(cx))),
            )
            .child(
                ui::primary_button("takeover-confirm", "接管")
                    .h(px(36.))
                    .px(px(16.))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_takeover(ix, window, cx)
                    })),
            );
        ui::dialog(
            "takeover",
            480.,
            cx.listener(|this, _, _, cx| this.close_takeover(cx)),
            v_flex()
                .gap(px(16.))
                .child(ui::dialog_header(
                    ui::icon_tile(gpui_kit_assets::IconName::ArrowLeftRight, 40., t::warn())
                        .bg(t::warn_bg()),
                    format!("{} 正在被另一台设备使用", h.name),
                    "一台 PS5 同时只能有一个控制端。",
                ))
                .child(ui::device_row(
                    other.device.clone(),
                    // No accounts in the client: any device that reaches
                    // the gateway may take over, so none is named here.
                    played,
                    Some(
                        ui::dot_label("在线", t::ok())
                            .text_size(px(12.))
                            .text_color(t::ok()),
                    ),
                ))
                .child(ui::bullets(&[
                    format!("接管后 {} 的串流马上结束，那边会看到提示", other.device),
                    "PS5 上的游戏不受影响，从当前画面继续".to_owned(),
                ]))
                .child(footer),
        )
        .track_focus(&self.dialog_focus)
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                this.close_takeover(cx);
            }
        }))
        .into_any_element()
    }

    /// "串流已结束：另一台设备接管了客厅 PS5", on the device that lost it.
    /// Artboard "原设备被接管".
    pub fn render_taken_over(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = &self.ended else {
            return div().into_any_element();
        };
        let host = e.host;
        let close = |this: &mut Self, cx: &mut Context<Self>| {
            this.ended = None;
            cx.notify();
        };
        ui::dialog(
            "taken-over",
            480.,
            cx.listener(move |this, _, _, cx| close(this, cx)),
            v_flex()
                .gap(px(16.))
                .child(ui::dialog_header(
                    ui::icon_tile(gpui_kit_assets::IconName::ArrowLeftRight, 40., t::warn())
                        .bg(t::warn_bg()),
                    format!("串流已结束：另一台设备接管了{}", self.hosts[host].name),
                    "你这边的按键已全部松开。",
                ))
                .child(ui::device_row(
                    e.by.clone(),
                    format!("{} 接管，你这局玩了 {} 分钟", e.at, e.minutes),
                    None,
                ))
                .child(ui::small(format!(
                    "想接着玩可以接管回来，{} 会收到同样的提示。",
                    e.by
                )))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(
                            ui::link("ended-report", "看这局报告")
                                .text_size(px(13.))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.ended = None;
                                    this.open_report(0, Screen::Main(Page::Diagnostics), cx);
                                })),
                        )
                        .child(div().flex_1())
                        .child(ui::secondary_button("ended-takeback", "接管回来").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.ended = None;
                                this.open_takeover(host, window, cx);
                            }),
                        ))
                        .child(
                            ui::primary_button("ended-ok", "知道了")
                                .h(px(36.))
                                .px(px(16.))
                                .on_click(cx.listener(move |this, _, _, cx| close(this, cx))),
                        ),
                ),
        )
        .track_focus(&self.dialog_focus)
        .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                close(this, cx);
            }
        }))
        .into_any_element()
    }

    /// "删除客厅 PS5？": deletes the pairing saved on this computer, or
    /// through a gateway the gateway's.
    pub fn render_forget(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(h) = self.hosts.get(ix) else {
            return div().into_any_element();
        };
        let (what, notes) = match &self.gateway {
            None => (
                "删掉这台电脑上保存的配对密钥。以后要再用它，得重新配对。",
                vec![
                    "PS5 上不会变：「设定 → 系统 → 远程游玩 → 关联设备」里还列着这台电脑，可以在那里删掉".to_owned(),
                    "用 probe 配对的也是同一份记录，会一起删掉".to_owned(),
                ],
            ),
            Some(gw) => {
                let mut notes = vec!["PS5 上不会变：「设定 → 系统 → 远程游玩 → 关联设备」里还列着它".to_owned()];
                if self.local.iter().any(|r| h.mac.as_deref() == Some(r.mac.as_str())) {
                    notes.push(format!(
                        "这台电脑上的配对不受影响，也不会再自动同步给网关 {}；要用时点「同步到网关」",
                        gw.name
                    ));
                }
                ("删掉网关上保存的配对密钥。以后要经网关用它，得重新配对或同步。", notes)
            }
        };
        ui::dialog(
            "forget",
            480.,
            cx.listener(|this, _, _, cx| this.close_forget(cx)),
            v_flex()
                .gap(px(16.))
                .child(ui::dialog_header(
                    ui::icon_tile(gpui_kit_assets::IconName::Trash, 40., t::err()).bg(t::err_bg()),
                    format!("删除{} 的配对？", h.name),
                    what,
                ))
                .child(ui::bullets(&notes))
                .child(
                    h_flex()
                        .justify_end()
                        .gap(px(8.))
                        .child(
                            ui::secondary_button("forget-cancel", "取消")
                                .on_click(cx.listener(|this, _, _, cx| this.close_forget(cx))),
                        )
                        .child(ui::danger_button("forget-confirm", "删除").on_click(
                            cx.listener(|this, _, window, cx| this.confirm_forget(window, cx)),
                        )),
                ),
        )
        .track_focus(&self.dialog_focus)
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
            if event.keystroke.key == "escape" {
                this.close_forget(cx);
            }
        }))
        .into_any_element()
    }
}
