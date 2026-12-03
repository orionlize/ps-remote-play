// SPDX-License-Identifier: AGPL-3.0-only
//! 主机: a card for each PS5 added (paired here, or through the gateway),
//! then 添加主机; with none, 添加主机 alone in the middle. Artboards
//! "主机 / 卡片（无侧边栏）" and "主机 / 空状态".

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, Styled, Window, div,
    linear_color_stop, linear_gradient, prelude::*, px,
};
use gpui_component::{Disableable as _, IconName, h_flex, v_flex};

use crate::app::{AppView, PAGE_GUTTER, PAGE_MAX, Page, Screen};
use crate::model::*;
use crate::theme as t;
use crate::ui::{self, Tone};

/// The narrowest a host card gets before the grid drops a column.
const CARD_MIN: f32 = 300.;
const GRID_GAP: f32 = 20.;
/// Cards grow to fill the window up to this many columns.
const MAX_COLS: u16 = 4;

impl AppView {
    /// The consoles that get a card: paired where streams go from (here,
    /// or the gateway), and through a gateway this computer's own pairings
    /// it has not got yet.
    pub fn added_hosts(&self) -> Vec<usize> {
        (0..self.hosts.len())
            .filter(|&ix| self.hosts[ix].paired || self.hosts[ix].local_pairing)
            .collect()
    }

    pub fn render_hosts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let added = self.added_hosts();
        let banners = self.host_banners(cx);
        if added.is_empty() {
            return self.render_no_hosts(banners, cx);
        }

        let gw = self.gateway.as_ref();
        let rediscovering = self.busy.rediscover;
        let preset = if self.settings.is_customized() {
            format!("{}（已微调）", self.settings.preset.label())
        } else {
            self.settings.preset.label().to_owned()
        };
        let mut summary = format!(
            "串流设置：{preset}，{}，补帧{}",
            self.settings.quality_summary(),
            self.settings.interp.label()
        );
        if let Some(Some(pad)) = self.env.as_ref().map(|e| e.controller.as_ref()) {
            summary.push_str(&format!("，手柄 {pad}"));
        }
        let recommend = gw.filter(|gw| gw.path != PathKind::Lan).map(|gw| {
            let (profile, hint) = recommended(Some(gw));
            ui::small(format!("推荐档位：{profile}（{hint}）"))
        });
        let header = h_flex()
            .flex_wrap()
            .items_end()
            .gap_x(px(16.))
            .gap_y(px(12.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(300.))
                    .gap(px(4.))
                    .child(
                        div()
                            .text_size(px(22.))
                            .line_height(px(28.))
                            .font_weight(FontWeight::BOLD)
                            .child("我的主机"),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_x(px(8.))
                            .text_size(px(13.))
                            .line_height(px(20.))
                            .text_color(t::muted())
                            .child(summary)
                            .child(
                                ui::link("change-profile", "去设置更改").on_click(cx.listener(
                                    |this, _, _, cx| this.go(Screen::Main(Page::Settings), cx),
                                )),
                            ),
                    )
                    .children(recommend),
            )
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
                .on_click(cx.listener(|this, _, window, cx| this.rediscover(true, window, cx))),
            );

        // As many columns as fit.
        let width = f32::from(window.viewport_size().width) - 2. * PAGE_GUTTER;
        let cols =
            (((width.min(PAGE_MAX) + GRID_GAP) / (CARD_MIN + GRID_GAP)) as u16).clamp(1, MAX_COLS);
        let mut grid = div().grid().grid_cols(cols).gap(px(GRID_GAP));
        for ix in added {
            grid = grid.child(self.host_card(ix, cx));
        }
        grid = grid.child(
            v_flex()
                .debug_selector(|| "pair-new".into())
                .id("pair-new")
                .min_h(px(280.))
                .items_center()
                .justify_center()
                .gap(px(12.))
                .rounded(px(14.))
                .border_1()
                .border_dashed()
                .border_color(t::field_line())
                .cursor_pointer()
                .hover(|s| s.bg(t::card()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(48.))
                        .rounded_full()
                        .bg(t::raised())
                        .child(ui::icon(IconName::Plus, 22., t::text())),
                )
                .child(div().font_weight(FontWeight::MEDIUM).child("添加主机"))
                .child(ui::caption("配对一台 PS5，每台只需一次"))
                .on_click(cx.listener(|this, _, window, cx| this.open_pair(None, window, cx))),
        );

        let body = v_flex()
            .gap(px(24.))
            .child(header)
            .children(banners)
            .child(grid);
        Self::page_body(body)
    }

    /// No PS5 added yet: 添加主机 in the middle of the page.
    fn render_no_hosts(&self, banners: Vec<AnyElement>, cx: &mut Context<Self>) -> AnyElement {
        let (title, hint) = match &self.gateway {
            None => (
                "添加你的第一台 PS5",
                "每台 PS5 配对一次，以后就能从这里唤醒和连接。配对时 PS5 要开着，和这台电脑在同一个局域网里。",
            ),
            Some(_) => (
                "网关还没有配对的主机",
                "每台 PS5 经网关配对一次，以后在外面也能唤醒和连接。配对时 PS5 要开着，和网关在同一个局域网里。",
            ),
        };
        let found = self.pair_candidates().len();
        let found = (found > 0).then(|| {
            ui::caption(match &self.gateway {
                None => format!("局域网里发现了 {found} 台还没配对的 PS5"),
                Some(gw) => format!("网关 {} 在局域网里发现了 {found} 台还没配对的 PS5", gw.name),
            })
            .text_color(t::subtle())
        });
        let center = v_flex()
            .max_w(px(440.))
            .items_center()
            .gap(px(20.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(96.))
                    .rounded(px(14.))
                    .border_1()
                    .border_color(t::selected_line())
                    .bg(linear_gradient(
                        160.,
                        linear_color_stop(t::selected(), 0.),
                        linear_color_stop(t::sidebar(), 1.),
                    ))
                    .child(ui::icon(
                        gpui_kit_assets::IconName::Gamepad2,
                        48.,
                        t::accent_text(),
                    )),
            )
            .child(
                v_flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(34.))
                            .line_height(px(41.))
                            .font_weight(FontWeight::BOLD)
                            .text_center()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(15.))
                            .line_height(px(24.))
                            .text_color(t::muted())
                            .text_center()
                            .child(hint),
                    ),
            )
            .child(
                div().mt(px(8.)).debug_selector(|| "pair-new".into()).child(
                    ui::primary_button("pair-first", "添加主机")
                        .icon(IconName::Plus)
                        .h(px(48.))
                        .px(px(32.))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.open_pair(None, window, cx)),
                        ),
                ),
            )
            .children(found);
        v_flex()
            .size_full()
            .when(!banners.is_empty(), |d| {
                d.child(
                    v_flex()
                        .w_full()
                        .gap(px(12.))
                        .px(px(PAGE_GUTTER))
                        .pt(px(24.))
                        .child(
                            v_flex()
                                .w_full()
                                .max_w(px(PAGE_MAX))
                                .mx_auto()
                                .gap(px(12.))
                                .children(banners),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(40.))
                    .child(center),
            )
            .into_any_element()
    }

    /// Wi-Fi power saving, a DERP path, a gateway that does not answer.
    fn host_banners(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut banners = Vec::new();
        if let (None, Some((addr, why))) = (&self.gateway, &self.gateway_down) {
            let retrying = self.busy.gateway;
            let addr = addr.clone();
            banners.push(
                ui::banner(
                    Tone::Warn,
                    Some(&format!("网关 {addr} 连不上")),
                    &format!(
                        " · {why}。先列出这台电脑在局域网里找到的 PS5；在外面要等网关连上才能串流。"
                    ),
                    Some(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                ui::warn_button(
                                    "gateway-retry",
                                    if retrying {
                                        "正在连接…"
                                    } else {
                                        "重试"
                                    },
                                )
                                .loading(retrying)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.connect_gateway(addr.clone(), false, window, cx)
                                    },
                                )),
                            )
                            .child(ui::warn_button("gateway-down-switch", "切换网关").on_click(
                                cx.listener(|this, _, _, cx| this.go(Screen::Gateway, cx)),
                            ))
                            .into_any_element(),
                    ),
                )
                .debug_selector(|| "gateway-down".into())
                .into_any_element(),
            );
        }
        if self.powersave().is_some() {
            banners.push(
                ui::banner(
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
                )
                .into_any_element(),
            );
        }
        if self
            .gateway
            .as_ref()
            .is_some_and(|gw| gw.path == PathKind::Derp)
        {
            banners.push(
                ui::banner(
                    Tone::Warn,
                    Some("经 DERP 中继连接网关（TCP）"),
                    " · 丢包时画面会明显卡顿。已按保守档位推荐；部署国内 Peer Relay 能改善。",
                    Some(
                        ui::warn_button("derp-guide", "部署指南")
                            .on_click(cx.listener(|this, _, _, cx| this.open_relay_guide(cx)))
                            .into_any_element(),
                    ),
                )
                .into_any_element(),
            );
        }
        banners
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

    /// The buttons along a card's foot, by the console's state; the last
    /// one takes the rest of the row.
    fn host_actions(&self, ix: usize, cx: &mut Context<Self>) -> gpui::Div {
        let h = &self.hosts[ix];
        let waking = self.busy.waking == Some(ix);
        let secondary = |id: (&'static str, usize), label: &'static str| {
            ui::secondary_button(id, label).h(px(40.)).px(px(16.))
        };
        let primary =
            |id: (&'static str, usize), label: &'static str| ui::primary_button(id, label).flex_1();
        let connect = cx.listener(move |this, _, window, cx| this.start_connect(ix, window, cx));
        let actions = h_flex().items_center().gap(px(8.));
        if !h.paired {
            // Through a gateway, a pairing only this computer has.
            let this_one = self.busy.syncing.is_some() && self.busy.syncing == h.mac;
            return actions.child(
                ui::secondary_button(
                    ("sync-host", ix),
                    if this_one {
                        "正在同步…"
                    } else {
                        "同步到网关"
                    },
                )
                .flex_1()
                .h(px(40.))
                .loading(this_one)
                .disabled(self.busy.syncing.is_some() && !this_one)
                .tooltip("把这台电脑上的配对交给网关保存，网关不用再和 PS5 配对一次")
                .on_click(
                    cx.listener(move |this, _, window, cx| this.sync_pairing(ix, window, cx)),
                ),
            );
        }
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

    /// One PS5: its state and delete over a picture band, then its name,
    /// one line on where it stands, and what can be done.
    fn host_card(&self, ix: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let h = &self.hosts[ix];
        let (label, fg, bg) = self.host_state(ix);
        let now = crate::app::now(cx);
        let meta = if !h.paired {
            "这台电脑配对过，网关还没有".to_owned()
        } else if let Some(other) = &h.in_use_by {
            format!("「{}」正在串流它，接管后那边会结束", other.device)
        } else if let Some(until) = h.kept_until {
            format!(
                "网关还保留着上次的会话，剩余 {}",
                mm_ss(remaining(until, now))
            )
        } else if h.power == Power::Offline {
            "没找到它：确认 PS5 通电、在同一个局域网里".to_owned()
        } else {
            match (&h.addr, &h.last_stream) {
                (a, Some(last)) if !a.is_empty() => format!("{a}，上次串流 {last}"),
                (a, None) if !a.is_empty() => a.clone(),
                (_, Some(last)) => format!("上次串流 {last}"),
                _ => "已配对".to_owned(),
            }
        };
        let dim = h.power == Power::Offline && h.paired;
        let hero = div()
            .relative()
            .h(px(132.))
            .flex()
            .items_center()
            .justify_center()
            .bg(linear_gradient(
                160.,
                linear_color_stop(if dim { t::raised() } else { t::selected() }, 0.),
                linear_color_stop(t::sidebar(), 1.),
            ))
            .child(ui::icon(
                gpui_kit_assets::IconName::Gamepad2,
                56.,
                if dim { t::subtle() } else { t::accent_text() },
            ))
            .child(
                div()
                    .absolute()
                    .top(px(12.))
                    .left(px(12.))
                    .child(ui::chip(label, fg, bg)),
            )
            .child(
                h_flex()
                    .absolute()
                    .top(px(8.))
                    .right(px(8.))
                    .gap(px(2.))
                    .child(
                        ui::icon_button(
                            ("edit", ix),
                            gpui_kit_assets::IconName::Pencil,
                            "编辑名称和备注",
                        )
                        .size(px(32.))
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.open_edit(ix, window, cx)),
                        ),
                    )
                    .when(h.paired, |d| {
                        d.child(
                            ui::icon_button(
                                ("forget", ix),
                                gpui_kit_assets::IconName::Trash,
                                "删除配对",
                            )
                            .size(px(32.))
                            .on_click(cx.listener(
                                move |this, _, window, cx| this.open_forget(ix, window, cx),
                            )),
                        )
                    }),
            );
        v_flex()
            .debug_selector(move || format!("host-card-{ix}"))
            .min_w_0()
            .rounded(px(14.))
            .border_1()
            .border_color(t::line())
            .bg(t::card())
            .overflow_hidden()
            .child(hero)
            .child(
                v_flex()
                    .gap(px(16.))
                    .p(px(20.))
                    .child(
                        v_flex()
                            .gap(px(4.))
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .line_height(px(22.))
                                    .font_weight(FontWeight::BOLD)
                                    .truncate()
                                    .child(h.name.clone()),
                            )
                            .children(h.note.clone().map(|note| {
                                h_flex()
                                    .debug_selector(move || format!("host-note-{ix}"))
                                    .gap(px(6.))
                                    .min_w_0()
                                    .text_size(px(13.))
                                    .line_height(px(20.))
                                    .child(ui::icon(
                                        gpui_kit_assets::IconName::StickyNote,
                                        14.,
                                        t::subtle(),
                                    ))
                                    .child(div().min_w_0().truncate().child(note))
                            }))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .line_height(px(20.))
                                    .text_color(t::muted())
                                    .child(meta),
                            ),
                    )
                    .child(self.host_actions(ix, cx)),
            )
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
