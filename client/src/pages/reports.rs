// SPDX-License-Identifier: AGPL-3.0-only
//! 历史记录: every session report kept on disk, newest first; each row
//! opens its report. Reached from the 最近一局 card on 诊断.

use gpui::{AnyElement, Context, FontWeight, ParentElement, Styled, div, prelude::*, px};
use gpui_component::{IconName, h_flex, v_flex};

use crate::app::{AppView, Page, Screen};
use crate::backend::KEEP_REPORTS;
use crate::model::*;
use crate::theme as t;
use crate::ui;

impl AppView {
    pub fn render_reports(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let today = crate::pages::local_date();
        let back = h_flex().child(
            h_flex()
                .debug_selector(|| "reports-back".into())
                .id("reports-back")
                .gap(px(6.))
                .text_size(px(13.))
                .text_color(t::muted())
                .cursor_pointer()
                .hover(|s| s.text_color(t::text()))
                .child(ui::icon(IconName::ArrowLeft, 14., t::muted()))
                .child("诊断")
                .on_click(
                    cx.listener(|this, _, _, cx| this.go(Screen::Main(Page::Diagnostics), cx)),
                ),
        );
        let header = v_flex()
            .gap(px(12.))
            .child(back)
            .child(ui::page_title("历史记录"))
            .child(ui::small(if self.reports.is_empty() {
                "还没有串流记录。每局串流结束后会在这里留一份报告。".to_owned()
            } else {
                format!(
                    "{} 局，最近的在最上面。只保留最近 {KEEP_REPORTS} 局，点一行看那一局的报告。",
                    self.reports.len()
                )
            }));
        let rows = self.reports.iter().enumerate().map(|(i, r)| {
            let stutters = r.stutters().count();
            let cuts = r.cuts().count();
            let latency = match r.avg_latency() {
                0 => "延迟没测到".to_owned(),
                ms => format!("平均 {ms} ms"),
            };
            h_flex()
                .debug_selector(move || format!("report-row-{i}"))
                .id(("report-row", i))
                .flex_wrap()
                .items_center()
                .gap_x(px(16.))
                .gap_y(px(6.))
                .px(px(20.))
                .py(px(14.))
                .cursor_pointer()
                .hover(|s| s.bg(t::raised_hover()))
                .when(i > 0, |d| d.border_t_1().border_color(t::divider()))
                .child(
                    v_flex()
                        .flex_none()
                        .w(px(180.))
                        .child(div().font_weight(FontWeight::MEDIUM).child(format!(
                            "{} {}–{}",
                            r.day(&today),
                            hh_mm(r.start),
                            hh_mm(r.end())
                        )))
                        .child(
                            ui::caption(format!("{} · {} 分钟", r.host, r.minutes))
                                .text_color(t::muted()),
                        ),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(220.))
                        .child(div().child(r.headline()))
                        .child(
                            ui::caption(format!("{latency} · 卡顿 {stutters} 次 · 断线 {cuts} 次"))
                                .text_color(t::muted()),
                        ),
                )
                .child(ui::icon(IconName::ChevronRight, 16., t::subtle()))
                .on_click(
                    cx.listener(move |this, _, _, cx| this.open_report(i, Screen::Reports, cx)),
                )
        });
        let body = v_flex()
            .gap(px(20.))
            .child(header)
            .when(!self.reports.is_empty(), |d| {
                d.child(ui::card().overflow_hidden().children(rows))
            });
        Self::page_body(820., body)
    }
}
