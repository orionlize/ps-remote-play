// SPDX-License-Identifier: AGPL-3.0-only
//! 会话报告: how one session went and why it stalled (FR-OBS-04/05).
//! Reached from 诊断 and from the dialogs that end a stream. Artboard
//! "会话报告". The last session's, as SessionLog wrote it down; empty
//! until a stream has ended.

use std::time::Duration;

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, SharedString, Styled, Window, div,
    prelude::*, px,
};
use gpui_component::tooltip::Tooltip;
use gpui_component::{h_flex, v_flex};

use crate::app::{AppView, Page, Screen};
use crate::model::*;
use crate::theme as t;
use crate::ui::{self, Rich, Tone};

/// The chart's scale: 200 ms fills the plot.
const PLOT_H: f32 = 160.;
const PLOT_MS: f32 = 200.;
const AXIS_W: f32 = 48.;

fn kind_color(kind: StallKind) -> gpui::Hsla {
    match kind {
        StallKind::Stutter => t::warn(),
        StallKind::Cut => t::err(),
    }
}

fn secs(ms: u32) -> String {
    seconds(Duration::from_millis(ms as u64))
}

/// A bar or a dot with a tooltip; the hit target is the whole column.
fn tip(text: SharedString) -> impl Fn(&mut Window, &mut gpui::App) -> gpui::AnyView + 'static {
    move |window, cx| Tooltip::new(text.clone()).build(window, cx)
}

impl AppView {
    pub fn render_report(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(r) = self.shown_report() else {
            return Self::page_body(
                720.,
                v_flex()
                    .debug_selector(|| "report-empty".into())
                    .gap(px(12.))
                    .child(back_link(self.report_back, cx))
                    .child(ui::page_title("会话报告"))
                    .child(ui::muted(
                        "还没有串流记录。每局串流结束后会在这里生成报告：每分钟的延迟、每次卡顿和断线的时间、时长和原因。",
                    )),
            );
        };
        let mut subline = format!(
            "{} · {} {}–{}，{} 分钟 · {} · {}",
            r.host,
            r.day(&crate::pages::local_date()),
            hh_mm(r.start),
            hh_mm(r.end()),
            r.minutes,
            r.route,
            r.profile
        );
        if let Some(by) = &r.taken_over_by {
            subline.push_str(&format!(" · {} 被 {by} 接管", hh_mm(r.end())));
        }

        let header = v_flex()
            .gap(px(12.))
            .child(back_link(self.report_back, cx))
            .child(
                h_flex()
                    .flex_wrap()
                    .items_end()
                    .gap_x(px(16.))
                    .gap_y(px(12.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(360.))
                            .child(ui::page_title(r.headline()))
                            .child(ui::small(subline).mt(px(4.))),
                    )
                    .child(
                        ui::secondary_button("report-export", "导出诊断包")
                            .icon(gpui_kit_assets::IconName::Download)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.export_bundle(cx);
                                let text = match &this.export {
                                    Some(Ok((path, _))) => {
                                        format!("诊断包已保存到 {}", crate::pages::tilde(path))
                                    }
                                    Some(Err(e)) => format!("没能保存诊断包：{e}"),
                                    None => return,
                                };
                                this.notify(window, cx, text);
                            })),
                    ),
            );

        let mut body = v_flex()
            .gap(px(20.))
            .child(header)
            .child(report_summary(r))
            .children(r.advice(self.powersave().is_some()).map(|advice| {
                ui::notice(
                    Tone::Info,
                    gpui_kit_assets::IconName::Lightbulb,
                    Rich::new().plain(&advice),
                    Some(
                        ui::secondary_button("report-network", "查看网络诊断")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.go(Screen::Main(Page::Diagnostics), cx)
                            }))
                            .into_any_element(),
                    ),
                )
            }));
        body = body.child(report_chart(r)).child(report_table(r));
        Self::page_body(1048., body)
    }
}

/// Back to 诊断 or 历史记录, whichever opened the report.
fn back_link(back: Screen, cx: &mut Context<AppView>) -> impl IntoElement {
    let label = if back == Screen::Reports {
        "历史记录"
    } else {
        "诊断"
    };
    h_flex().child(
        h_flex()
            .debug_selector(|| "report-back".into())
            .id("report-back")
            .gap(px(6.))
            .text_size(px(13.))
            .text_color(t::muted())
            .cursor_pointer()
            .hover(|s| s.text_color(t::text()))
            .child(ui::icon(
                gpui_component::IconName::ArrowLeft,
                14.,
                t::muted(),
            ))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| this.go(back, cx))),
    )
}

fn report_summary(r: &SessionReport) -> impl IntoElement {
    let row = |first: bool, label: &'static str, value: String, note: String| {
        h_flex()
            .flex_wrap()
            .justify_between()
            .gap_x(px(16.))
            .px(px(20.))
            .py(px(14.))
            .when(!first, |d| d.border_t_1().border_color(t::divider()))
            .child(div().text_color(t::muted()).child(label))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(div().font_weight(FontWeight::BOLD).child(value))
                    .child(ui::caption(note).text_color(t::muted())),
            )
    };
    let long: Vec<String> = r.long_cuts().map(|s| secs(s.ms)).collect();
    let frozen_note = if long.is_empty() {
        String::new()
    } else {
        format!("含 {} 长断", long.join("、"))
    };
    let (peak_minute, peak) = r.peak();
    ui::card()
        .flex_row()
        .flex_wrap()
        .overflow_hidden()
        .child(
            v_flex()
                .flex_none()
                .w(px(280.))
                .justify_center()
                .px(px(24.))
                .py(px(20.))
                .border_r_1()
                .border_color(t::divider())
                .child(div().text_color(t::muted()).child("卡顿"))
                .child(
                    h_flex()
                        .items_end()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(51.))
                                .line_height(px(60.))
                                .font_weight(FontWeight::BOLD)
                                .child(r.stutters().count().to_string()),
                        )
                        .child(div().pb(px(10.)).text_color(t::muted()).child("次")),
                )
                .child(ui::caption(r.stutter_summary()).text_color(t::muted())),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w(px(360.))
                .justify_center()
                .child(row(
                    true,
                    "画面冻结",
                    format!("共 {}", secs(r.frozen_ms())),
                    frozen_note,
                ))
                .child(if peak == 0 {
                    row(false, "估算延迟", "没测到".into(), String::new())
                } else {
                    row(
                        false,
                        "估算延迟",
                        format!("平均 {} ms", r.avg_latency()),
                        format!("峰值 {peak} ms（{}）", r.minute_label(peak_minute)),
                    )
                })
                .child(row(
                    false,
                    "断线",
                    format!("{} 次", r.cuts().count()),
                    r.cut_summary(),
                )),
        )
}

/// Mean latency per minute as bars, with the stalls on a lane below.
fn report_chart(r: &SessionReport) -> impl IntoElement {
    let (peak_minute, peak) = r.peak();
    let bars = r.latency.iter().enumerate().map(|(i, &ms)| {
        let h = (ms as f32 / PLOT_MS * PLOT_H).clamp(2., PLOT_H);
        div()
            .id(("bar", i))
            .flex_1()
            .h_full()
            .flex()
            .items_end()
            .tooltip(tip(if ms == 0 {
                format!("{} · 没测到", r.minute_label(i)).into()
            } else {
                format!("{} · 平均 {ms} ms", r.minute_label(i)).into()
            }))
            .child(
                div()
                    .w_full()
                    .h(px(h))
                    .rounded_t(px(4.))
                    .bg(t::accent_text()),
            )
    });
    let lane = (0..r.latency.len()).map(|i| {
        let here: Vec<&Stall> = r.stalls.iter().filter(|s| r.minute_of(s) == i).collect();
        let slot = div()
            .flex_1()
            .flex()
            .justify_center()
            .items_center()
            .h(px(16.));
        match here.first() {
            None => slot.into_any_element(),
            Some(first) => {
                // A break outranks a stutter in the same minute.
                let kind = if here.iter().any(|s| s.kind == StallKind::Cut) {
                    StallKind::Cut
                } else {
                    first.kind
                };
                let text = here
                    .iter()
                    .map(|s| {
                        format!(
                            "{} {} {} · {}",
                            hh_mm_ss(s.at),
                            s.kind.label(),
                            secs(s.ms),
                            s.cause.label()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                slot.id(("event", i))
                    .tooltip(tip(text.into()))
                    .child(div().size(px(8.)).rounded_full().bg(kind_color(kind)))
                    .into_any_element()
            }
        }
    });
    let axis_label = |text: &'static str| {
        div()
            .text_size(px(11.))
            .line_height(px(14.))
            .text_color(t::subtle())
            .child(text)
    };
    let x_labels = {
        let mut marks = vec![hh_mm(r.start)];
        let first_ten = (r.start / 600 + 1) * 600;
        marks.extend(
            (first_ten..r.end())
                .step_by(600)
                .filter(|&m| m - r.start >= 300 && r.end() - m >= 300)
                .map(hh_mm),
        );
        marks.push(hh_mm(r.end()));
        marks
    };

    ui::card()
        .gap(px(12.))
        .p(px(20.))
        .child(
            h_flex()
                .justify_between()
                .child(ui::section_title("每分钟平均延迟（估算）"))
                .child(
                    h_flex()
                        .gap(px(16.))
                        .text_size(px(12.))
                        .text_color(t::muted())
                        .child(ui::dot_label("卡顿", t::warn()))
                        .child(ui::dot_label("断线", t::err())),
                ),
        )
        .child(
            h_flex()
                .mt(px(8.))
                .child(
                    v_flex()
                        .flex_none()
                        .w(px(AXIS_W))
                        .pr(px(8.))
                        .items_end()
                        .justify_between()
                        // Labels sit centred on their lines.
                        .mt(px(-7.))
                        .mb(px(-7.))
                        .h(px(PLOT_H + 14.))
                        .child(axis_label("200 ms"))
                        .child(axis_label("100"))
                        .child(axis_label("0")),
                )
                .child(
                    div()
                        .flex_1()
                        .h(px(PLOT_H))
                        .relative()
                        .border_b_1()
                        .border_color(t::line_strong())
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .top(px(PLOT_H / 2.))
                                .h(px(1.))
                                .bg(t::divider()),
                        )
                        .child(div().absolute().inset_0().flex().gap(px(2.)).children(bars)),
                ),
        )
        .child(h_flex().ml(px(AXIS_W)).gap(px(2.)).children(lane))
        .child(
            h_flex()
                .ml(px(AXIS_W))
                .justify_between()
                .children(x_labels.into_iter().map(|l| {
                    div()
                        .text_size(px(11.))
                        .line_height(px(14.))
                        .text_color(t::subtle())
                        .child(l)
                })),
        )
        .when(peak > 0, |d| {
            d.child(
                ui::small(format!(
                    "{} {} {peak} ms。",
                    r.minute_label(peak_minute),
                    r.peak_note
                ))
                .mt(px(4.)),
            )
        })
        .child(
            ui::caption("延迟按往返时间加抖动缓冲、解码和补帧的耗时估算，不含 PS5 编码和显示器。")
                .text_color(t::subtle()),
        )
}

fn report_table(r: &SessionReport) -> impl IntoElement {
    let cols = |time: AnyElement,
                kind: AnyElement,
                len: AnyElement,
                cause: AnyElement,
                note: AnyElement| {
        h_flex()
            .gap(px(16.))
            .px(px(20.))
            .child(div().w(px(84.)).flex_none().child(time))
            .child(div().w(px(80.)).flex_none().child(kind))
            .child(div().w(px(64.)).flex_none().flex().justify_end().child(len))
            .child(div().w(px(112.)).flex_none().child(cause))
            .child(div().flex_1().min_w_0().child(note))
    };
    let head = |s: &'static str| ui::caption(s).into_any_element();
    let rows = r.stalls.iter().map(|s| {
        cols(
            div()
                .font_family(t::MONO_FONT)
                .text_size(px(13.))
                .child(hh_mm_ss(s.at))
                .into_any_element(),
            ui::dot_label(s.kind.label(), kind_color(s.kind)).into_any_element(),
            div()
                .font_weight(FontWeight::MEDIUM)
                .child(secs(s.ms))
                .into_any_element(),
            div()
                .font_weight(FontWeight::MEDIUM)
                .child(s.cause.label())
                .into_any_element(),
            div()
                .text_color(t::muted())
                .child(s.note.clone())
                .into_any_element(),
        )
        .py(px(10.))
        .border_t_1()
        .border_color(t::divider())
    });
    ui::card()
        .overflow_hidden()
        .child(
            h_flex()
                .flex_wrap()
                .items_center()
                .gap(px(10.))
                .px(px(20.))
                .pt(px(18.))
                .pb(px(12.))
                .child(ui::section_title("每次卡顿的原因"))
                .child(ui::small(r.cause_summary())),
        )
        .child(
            cols(
                head("时间"),
                head("类型"),
                head("时长"),
                head("原因"),
                head("说明"),
            )
            .py(px(8.))
            .border_t_1()
            .border_color(t::divider()),
        )
        .children(rows)
}
