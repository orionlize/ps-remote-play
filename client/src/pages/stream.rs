// SPDX-License-Identifier: AGPL-3.0-only
//! The stream screen. The picture is not GPUI's: it is our own Vulkan plane
//! over the window (stream::video), which goes under this page while it
//! draws the stream menu (Esc or Ctrl+Alt+M; Q in it disconnects) or what
//! shows when the way to the gateway drops
//! (artboards "长断·后台重连浮层" and "长断·会话已过期"; a direct stream
//! has no gateway to hold it, so it never gets there).
//! The requirements' overlay is to move into the Vulkan pipeline as egui
//! (docs/requirements.md 5.4); this GPUI menu stands in until then.

use std::time::Duration;

use gpui::{
    AnyElement, Context, FontWeight, Hsla, IntoElement, ParentElement, Styled, Window, div,
    prelude::*, px,
};
use gpui_component::spinner::Spinner;
use gpui_component::{IconName, Sizable as _, Size, h_flex, v_flex};

use crate::app::{AppView, Link, PANEL_AFTER, Page, Screen, Session};
use crate::model::*;
use crate::stream::hud::{Row, Tone as HudTone};
use crate::stream::{self, Hud, StreamStats};
use crate::theme as t;
use crate::ui::{self, Rich, Tone};

/// The gateway retries about this often while the network is down.
const RETRY_EVERY: u64 = 3;

/// Over the picture's top-left corner, drawn by the video plane
/// (stream::hud), as a table like a game overlay's: the frame rate on
/// screen, the network round trip, what frame synthesis adds to it, CPU and
/// memory; more with the detailed overlay. Under it a note from the gateway
/// (a step down), and for a while after the picture comes, how to get to
/// the menu. None: nothing to show.
pub fn hud(st: &StreamStats, overlay: Overlay, menu_hint: bool, note: Option<&str>) -> Option<Hud> {
    let mut rows = Vec::new();
    if overlay != Overlay::Off {
        let fps = if st.width == 0 {
            "--".to_owned()
        } else {
            format!("{:.0}", st.fps)
        };
        rows.push(Row::new("帧率").cell(fps, "FPS"));
        let rtt_tone = match st.rtt_ms {
            Some(ms) if ms >= 150.0 => HudTone::Bad,
            Some(ms) if ms >= 80.0 => HudTone::Warn,
            _ => HudTone::Plain,
        };
        let (rtt, unit) = rtt(st);
        rows.push(Row::new("延迟").cell(rtt, unit).tone(rtt_tone));
        let detail = overlay == Overlay::Detail && st.width != 0;
        if detail {
            rows.push(Row::new("码率").cell(format!("{:.1}", st.mbps), "Mbps"));
            rows.push(
                Row::new("解码")
                    .cell(format!("{:.1}", st.decode_ms), "ms")
                    .tagged("缓冲", format!("{:.0}", st.buffer_ms), "ms"),
            );
            // Lost on the way, and came but never shown.
            rows.push(
                Row::new("丢帧")
                    .cell(st.lost.to_string(), "")
                    .tone(if st.lost > 0 {
                        HudTone::Warn
                    } else {
                        HudTone::Plain
                    })
                    .tagged("跳帧", st.skipped.to_string(), ""),
            );
        }
        if let Some(delay) = st.synth_delay_ms {
            // What synthesis adds to the latency, first: what it's there for.
            let mut row = Row::new("补帧").cell(format!("+{delay:.1}"), "ms");
            if detail {
                if let Some(share) = made(st) {
                    row = row.tagged("占比", share, "%");
                }
                let make = st
                    .synth_make_ms
                    .map_or("--".to_owned(), |m| format!("{m:.1}"));
                row = row.tagged("生成", make, "ms");
            }
            rows.push(row);
        }
        let cpu = st.cpu.map_or("--".to_owned(), |c| format!("{c:.0}"));
        let app_cpu = st.app_cpu.map_or("--".to_owned(), |c| format!("{c:.0}"));
        rows.push(
            Row::new("CPU")
                .cell(cpu, "%")
                .tone(if st.cpu.is_some_and(|c| c >= 90.0) {
                    HudTone::Warn
                } else {
                    HudTone::Plain
                })
                .tagged("本应用", app_cpu, "%"),
        );
        let mem = match (st.mem_used_mb, st.mem_total_mb) {
            (Some(used), Some(total)) => format!("{:.1}/{:.0}", used / 1024.0, total / 1024.0),
            _ => "--".to_owned(),
        };
        let mem_tone = match (st.mem_used_mb, st.mem_total_mb) {
            (Some(used), Some(total)) if used >= 0.9 * total => HudTone::Warn,
            _ => HudTone::Plain,
        };
        let app_mem = st.app_mem_mb.map_or("--".to_owned(), |m| format!("{m:.0}"));
        rows.push(
            Row::new("内存")
                .cell(mem, "GB")
                .tone(mem_tone)
                .tagged("本应用", app_mem, "MB"),
        );
    }
    let mut notes = Vec::new();
    if let Some(n) = note {
        notes.push(n.to_owned());
    }
    if menu_hint {
        notes.push("按 Esc 打开菜单".to_owned());
    }
    (!rows.is_empty() || !notes.is_empty()).then_some(Hud { rows, notes })
}

/// Of the pictures shown, how many percent frame synthesis made: "3.4", "50".
fn made(st: &StreamStats) -> Option<String> {
    let pct = st.made_share? * 100.0;
    Some(if pct < 10.0 {
        format!("{pct:.1}")
    } else {
        format!("{pct:.0}")
    })
}

/// What frame synthesis the stream runs right now, for the menu.
fn synthesis_label(info: &stream::StreamInfo) -> &'static str {
    match (info.auto_synthesis, info.synthesis) {
        (_, stream::Synthesis::Off) => "补帧关闭",
        (true, stream::Synthesis::Conceal) => "补帧：自动（缺帧补偿）",
        (true, stream::Synthesis::Double) => "补帧：自动（倍帧）",
        (true, stream::Synthesis::Lowlat) => "补帧：自动（低延迟倍帧）",
        (false, stream::Synthesis::Conceal) => "补帧：缺帧补偿",
        (false, stream::Synthesis::Double) => "补帧：倍帧",
        (false, stream::Synthesis::Lowlat) => "补帧：低延迟倍帧",
    }
}

/// The round trip and its unit.
fn rtt(st: &StreamStats) -> (String, &'static str) {
    match st.rtt_ms {
        None => ("--".to_owned(), "ms"),
        Some(ms) if ms < 1.0 => ("<1".to_owned(), "ms"),
        Some(ms) => (format!("{ms:.0}"), "ms"),
    }
}

/// A small pill on the HUD: the break badges and the menu keys.
fn hud_pill(border: Option<Hsla>) -> gpui::Div {
    h_flex()
        .flex_none()
        .gap(px(8.))
        .px(px(12.))
        .py(px(4.))
        .rounded(px(8.))
        .bg(t::hud())
        .when_some(border, |d, c| d.border_1().border_color(c))
        .text_size(px(13.))
        .line_height(px(18.))
        .font_weight(FontWeight::MEDIUM)
}

fn step(mark: AnyElement, title: String, detail: &str, pending: bool) -> gpui::Div {
    h_flex()
        .items_start()
        .gap(px(12.))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(20.))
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
                        .text_color(if pending { t::subtle() } else { t::text() })
                        .child(title),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(if pending { t::subtle() } else { t::muted() })
                        .child(detail.to_owned()),
                ),
        )
}

fn done_mark() -> AnyElement {
    div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(20.))
        .rounded_full()
        .bg(t::ok_bg())
        .child(ui::icon(IconName::Check, 12., t::ok()))
        .into_any_element()
}

fn spinning_mark() -> AnyElement {
    Spinner::new()
        .icon(IconName::LoaderCircle)
        .color(t::accent_text())
        .with_size(Size::Size(px(18.)))
        .into_any_element()
}

fn pending_mark() -> AnyElement {
    div()
        .size(px(16.))
        .rounded_full()
        .border_2()
        .border_color(t::field_line())
        .into_any_element()
}

impl AppView {
    pub fn render_streaming(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(s) = &self.session else {
            return div().into_any_element();
        };
        let now = crate::app::now(cx);
        let name = self.hosts[s.host].name.clone();
        let playing = s.link == Link::Playing;
        let video = self.live.as_ref().is_some_and(|l| l.video);
        // The stand-in's text would show through the translucent panels, where
        // the real stream has a frozen picture.
        let covered = match s.link {
            Link::Lost { since, .. } => now.saturating_duration_since(since) >= PANEL_AFTER,
            Link::Resuming { .. } | Link::Expired { .. } => true,
            Link::Playing | Link::Recovered { .. } => false,
        };

        // Without our video plane (not Wayland), the stream runs but can't
        // be shown.
        let stand_in = v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap(px(12.))
            .px(px(16.))
            .child(ui::icon(gpui_kit_assets::IconName::Gamepad2, 40., t::subtle()))
            .child(
                div()
                    .text_size(px(18.))
                    .line_height(px(26.))
                    .font_weight(FontWeight::BOLD)
                    .child(format!("已连上{name}")),
            )
            .child(
                ui::small("画面只能在 Wayland 会话里显示，这个窗口用的是别的显示方式。手柄和声音照常工作。")
                    .max_w(px(520.))
                    .text_center(),
            )
            .when(self.gateway.is_some(), |d| {
                d.child(ui::small(format!(
                    "断开后网关保持会话 {} 分钟，这段时间里回来约 1 秒出画。",
                    self.settings.keep_minutes
                )))
            })
            .when(playing, |d| {
                d.child(
                    div().mt(px(12.)).child(
                        ui::primary_button("disconnect", "断开").on_click(
                            cx.listener(|this, _, window, cx| this.disconnect(window, cx)),
                        ),
                    ),
                )
            });

        let mut root = div()
            .id("stream")
            .size_full()
            .relative()
            .track_focus(&self.stream_focus)
            .on_key_down(cx.listener(Self::stream_key_down))
            .on_key_up(cx.listener(Self::stream_key_up))
            .bg(gpui::black())
            .when(!video && !covered, |d| d.child(stand_in));

        if playing && self.stream_menu {
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(px(24.))
                    .bg(t::scrim_soft())
                    .child(self.render_stream_menu(&name, cx)),
            );
        }

        match s.link {
            Link::Playing => {}
            Link::Expired {
                played,
                reconnecting,
            } => {
                root = root.child(self.render_expired(s, played, reconnecting.is_some(), cx));
            }
            Link::Lost { since, .. } | Link::Resuming { since, .. } => {
                let cut = now.saturating_duration_since(since);
                let resuming = matches!(s.link, Link::Resuming { .. });
                let badge = hud_pill(Some(t::warn_line()))
                    .text_color(t::warn_text())
                    .child(ui::icon(
                        gpui_kit_assets::IconName::WifiOff,
                        16.,
                        t::warn_text(),
                    ))
                    .child(format!("画面已冻结 · 断线 {}", mm_ss(cut)));
                let panel = (cut >= PANEL_AFTER || resuming)
                    .then(|| self.render_reconnect(since, resuming, cx));
                root = root.child(
                    v_flex()
                        .absolute()
                        .inset_0()
                        .px(px(24.))
                        .py(px(20.))
                        .when(panel.is_some(), |d| d.bg(t::scrim_soft()))
                        .child(self.hud_bar(badge.into_any_element()))
                        .children(panel.map(|p| {
                            div()
                                .flex_1()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(p)
                        })),
                );
            }
            Link::Recovered { cut, .. } => {
                let badge = hud_pill(Some(t::ok_line()))
                    .text_color(t::ok())
                    .child(ui::icon(IconName::Check, 16., t::ok()))
                    .child(format!("已恢复 · 断线 {}，从最新画面继续", mm_ss(cut)));
                root = root.child(
                    div()
                        .absolute()
                        .inset_0()
                        .px(px(24.))
                        .py(px(20.))
                        .child(self.hud_bar(badge.into_any_element())),
                );
            }
        }
        root.into_any_element()
    }

    /// 串流菜单 (Esc or Ctrl+Alt+M): what the stream runs at, the gamepad or
    /// the keys standing in for one, and the way out (Q).
    fn render_stream_menu(&self, name: &str, cx: &mut Context<Self>) -> AnyElement {
        let st = self.stats;
        let way = self.live.as_ref().map_or_else(String::new, |l| {
            let info = l.stream.info();
            let via = match (&self.gateway, info.gateway) {
                (Some(gw), true) => format!("经网关 {} · ", gw.name),
                _ => String::new(),
            };
            format!(
                "{via}{} · {} · {}",
                info.path.label(),
                stream::profile::describe(&info.profile),
                synthesis_label(&info)
            )
        });
        // The gateway's suggestion, when 弱网时 is 先问我.
        let downgrade = self.downgrade.as_ref().map(|to| {
            ui::notice(
                Tone::Warn,
                IconName::TriangleAlert,
                Rich::new().plain(&format!("这条路带不动现在的码率，网关建议降到 {to}。")),
                Some(
                    ui::warn_button("menu-downgrade", "降档")
                        .on_click(cx.listener(|this, _, _, cx| this.accept_downgrade(cx)))
                        .into_any_element(),
                ),
            )
        });
        let numbers = if st.width == 0 {
            "正在统计…".to_owned()
        } else {
            let mut line = format!(
                "{}×{} · {:.0} 帧/秒 · 延迟 {} · {:.1} Mbps · 解码 {:.1} ms · 缓冲 {:.0} ms · 丢帧 {} · 跳帧 {}",
                st.width,
                st.height,
                st.fps,
                {
                    let (v, u) = rtt(&st);
                    format!("{v} {u}")
                },
                st.mbps,
                st.decode_ms,
                st.buffer_ms,
                st.lost,
                st.skipped
            );
            if let Some(share) = made(&st) {
                line.push_str(&format!(" · 补帧 {share}"));
            }
            line
        };
        let pad = match &self.gamepad {
            Some(n) => ui::dot_label(format!("手柄：{n}"), t::ok()).into_any_element(),
            None => v_flex()
                .gap(px(8.))
                .child(ui::dot_label("没有手柄，用键盘操作", t::warn()))
                .child(
                    div()
                        .grid()
                        .grid_cols(2)
                        .gap_x(px(16.))
                        .gap_y(px(4.))
                        .text_size(px(13.))
                        .children(stream::keys::LEGEND.iter().map(|(k, b)| {
                            h_flex()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .w(px(84.))
                                        .flex_none()
                                        .font_family(t::MONO_FONT)
                                        .text_color(t::muted())
                                        .child(*k),
                                )
                                .child(*b)
                        })),
                )
                .into_any_element(),
        };
        v_flex()
            .id("stream-menu")
            .occlude()
            .w_full()
            .max_w(px(520.))
            .gap(px(16.))
            .p(px(24.))
            .rounded(px(14.))
            .bg(t::hud())
            .border_1()
            .border_color(t::line_strong())
            .child(
                v_flex()
                    .child(
                        div()
                            .text_size(px(18.))
                            .line_height(px(26.))
                            .font_weight(FontWeight::BOLD)
                            .child(name.to_owned()),
                    )
                    .child(ui::caption(way).text_color(t::muted()))
                    .child(
                        div()
                            .mt(px(4.))
                            .font_family(t::MONO_FONT)
                            .text_size(px(13.))
                            .child(numbers),
                    ),
            )
            .children(downgrade)
            .child(pad)
            .child(
                h_flex()
                    .gap(px(8.))
                    .pt(px(16.))
                    .border_t_1()
                    .border_color(t::divider())
                    .child(
                        h_flex()
                            .flex_1()
                            .flex_wrap()
                            .gap(px(6.))
                            .text_size(px(13.))
                            .text_color(t::muted())
                            .child(ui::kbd("Esc"))
                            .child("继续")
                            .child(div().w(px(6.)))
                            .child(ui::kbd("Q"))
                            .child("断开"),
                    )
                    .child(
                        ui::secondary_button("menu-resume", "继续")
                            .on_click(cx.listener(|this, _, _, cx| this.close_stream_menu(cx))),
                    )
                    .child(
                        ui::primary_button("menu-disconnect", "断开").on_click(
                            cx.listener(|this, _, window, cx| this.disconnect(window, cx)),
                        ),
                    ),
            )
            .into_any_element()
    }

    fn hud_bar(&self, badge: AnyElement) -> gpui::Div {
        h_flex()
            .justify_between()
            .items_center()
            .child(badge)
            .child(
                hud_pill(None)
                    .font_weight(FontWeight::NORMAL)
                    .child(ui::caption("串流菜单").text_color(t::muted()))
                    .child(ui::menu_keys()),
            )
    }

    /// The panel from three seconds into a break: the gateway holds the
    /// session while we reconnect (FR-INT-02/05/06).
    fn render_reconnect(
        &self,
        since: std::time::Instant,
        resuming: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = crate::app::now(cx);
        let keep = Duration::from_secs(self.settings.keep_minutes as u64 * 60);
        let left = remaining(since + keep, now);
        let gw = self
            .gateway
            .as_ref()
            .map(|g| g.name.clone())
            .unwrap_or_default();
        let tries = (now.saturating_duration_since(since).as_secs() / RETRY_EVERY).max(1);

        let reconnect_step = if resuming {
            step(
                done_mark(),
                format!("已连上 {gw}"),
                "凭会话令牌续上，网关已请 PS5 刷新画面",
                false,
            )
        } else {
            step(
                spinning_mark(),
                format!("正在重连 {gw}"),
                "本机 Wi-Fi 断开了，网络一恢复就立即重试",
                false,
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(t::muted())
                    .child(format!("第 {tries} 次")),
            )
        };
        let last_step = step(
            if resuming {
                spinning_mark()
            } else {
                pending_mark()
            },
            "从最新画面继续".into(),
            "断线期间的画面和输入都丢掉，不回放",
            !resuming,
        );

        let footer = h_flex()
            .justify_between()
            .items_center()
            .gap(px(8.))
            .pt(px(16.))
            .border_t_1()
            .border_color(t::divider())
            .child(ui::caption("网络恢复后自动接上，不用操作").text_color(t::muted()));
        let footer =
            if resuming {
                footer.child(ui::busy_row("正在恢复画面"))
            } else {
                footer.child(
                    h_flex()
                        .gap(px(8.))
                        .child(ui::secondary_button("lost-disconnect", "断开").on_click(
                            cx.listener(|this, _, window, cx| this.disconnect(window, cx)),
                        ))
                        .child(
                            ui::secondary_button("lost-retry", "立即重试")
                                .on_click(cx.listener(|this, _, _, cx| this.retry_link(cx))),
                        ),
                )
            };

        v_flex()
            .id("reconnect-panel")
            .occlude()
            .w_full()
            .max_w(px(520.))
            .gap(px(20.))
            .p(px(24.))
            .rounded(px(14.))
            .bg(t::hud())
            .border_1()
            .border_color(t::line_strong())
            .child(ui::dialog_header(
                ui::icon_tile(gpui_kit_assets::IconName::WifiOff, 40., t::warn()).bg(t::warn_bg()),
                "网络断了，正在后台重连",
                "游戏还在 PS5 上运行，网关替你保着会话。",
            ))
            .child(
                h_flex()
                    .gap(px(16.))
                    .px(px(20.))
                    .py(px(16.))
                    .rounded(px(12.))
                    .bg(t::selected())
                    .border_1()
                    .border_color(t::selected_line())
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(34.))
                            .line_height(px(40.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(t::accent_text())
                            .child(mm_ss(left)),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child("网关还会保留会话"),
                            )
                            .child(
                                ui::caption("这段时间里连回来约 1 秒出画，不用重新握手")
                                    .text_color(t::muted()),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(step(
                        done_mark(),
                        "按键已全部松开".into(),
                        &format!(
                            "断流 {} ms 时摇杆回中，PS5 上不会卡键",
                            self.settings.cut_ms
                        ),
                        false,
                    ))
                    .child(reconnect_step)
                    .child(last_step),
            )
            .child(footer)
            .into_any_element()
    }

    /// The gateway stopped holding the session. Artboard "长断·会话已过期".
    fn render_expired(
        &self,
        s: &Session,
        played: Duration,
        reconnecting: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = self.hosts[s.host].name.clone();
        let keep = self.settings.keep_minutes;
        let fact = |label: &'static str, value: String| {
            v_flex()
                .flex_1()
                .min_w(px(100.))
                .child(ui::caption(label))
                .child(
                    div()
                        .mt(px(2.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(value),
                )
        };
        let actions =
            if reconnecting {
                h_flex()
                    .justify_between()
                    .gap(px(8.))
                    .child(ui::busy_row(format!("正在连接{name}，建立新会话")))
                    .child(ui::secondary_button("expired-cancel", "取消").on_click(
                        cx.listener(|this, _, window, cx| this.reconnect(false, window, cx)),
                    ))
            } else {
                h_flex()
                    .gap(px(8.))
                    .child(
                        ui::link("expired-report", "看这局报告")
                            .text_size(px(13.))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.end_stream(Screen::Report, window, cx)
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        ui::secondary_button("expired-hosts", "回到主机").on_click(cx.listener(
                            |this, _, window, cx| {
                                this.end_stream(Screen::Main(Page::Hosts), window, cx)
                            },
                        )),
                    )
                    .child(
                        ui::primary_button("expired-reconnect", "重新连接")
                            .h(px(36.))
                            .px(px(16.))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.reconnect(true, window, cx)),
                            ),
                    )
            };
        ui::dialog(
            "expired",
            480.,
            |_, _, _| {},
            v_flex()
                .gap(px(16.))
                .child(ui::dialog_header(
                    ui::icon_tile(gpui_kit_assets::IconName::TimerOff, 40., t::muted()),
                    format!("会话已结束：网关等了 {keep} 分钟"),
                    format!("断线太久，网关已结束{name} 的串流会话。游戏没有退出，还停在 PS5 上。"),
                ))
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap(px(16.))
                        .px(px(16.))
                        .py(px(12.))
                        .rounded(px(10.))
                        .bg(t::sidebar())
                        .border_1()
                        .border_color(t::divider())
                        .child(fact("这局串流", format!("{} 分钟", played.as_secs() / 60)))
                        .child(fact("断线", format!("{} 次", s.cuts)))
                        .children(
                            s.last_cut
                                .clone()
                                .map(|at| fact("最后一次断线", format!("{at} 起"))),
                        ),
                )
                .child(
                    ui::dot_label(
                        "网络已恢复。重新连接要和 PS5 重新握手，约 5–10 秒。",
                        t::ok(),
                    )
                    .text_size(px(13.)),
                )
                .child(actions)
                .child(ui::caption(format!(
                    "保留时长在「设置 → 网络与断线 → 断开后保持会话」里改，现在是 {keep} 分钟。"
                ))),
        )
        .into_any_element()
    }
}
