// SPDX-License-Identifier: AGPL-3.0-only
//! 连接家里的网关: the gateways a scan of this computer's networks finds,
//! each with 连接, or an address typed in; and the gateway in use, with the
//! way back to home-network-only. How the networks are joined (LAN, VPN,
//! overlay) is the user's business. Artboard "AddGateway".

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, Styled, Window, div, prelude::*,
    px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{Disableable as _, IconName, h_flex, v_flex};

use crate::app::{AppView, Page, Screen};
use crate::theme as t;
use crate::ui::{self, Rich, Tone};

impl AppView {
    pub fn render_gateway(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let brand = h_flex()
            .gap(px(10.))
            .child(ui::app_mark(32.))
            .child(
                div()
                    .text_size(px(15.))
                    .font_weight(FontWeight::BOLD)
                    .child(crate::APP_NAME),
            )
            .child(
                div()
                    .ml_auto()
                    .child(ui::link("gateway-back", "返回主机").on_click(
                        cx.listener(|this, _, _, cx| this.go(Screen::Main(Page::Hosts), cx)),
                    )),
            );

        let intro = v_flex()
            .child(
                div()
                    .text_size(px(26.))
                    .line_height(px(36.))
                    .font_weight(FontWeight::BOLD)
                    .child("连接家里的网关"),
            )
            .child(ui::muted("网关是放在家里、和 PS5 接在同一个局域网的常开设备，比如 NAS、软路由或迷你主机。它接住 PS5 的画面再转给你；这台电脑只要能连到网关的地址就行，在家走局域网，在外面走你自己的组网。").mt(px(8.)))
            .child(
                h_flex().mt(px(8.)).child(
                    div()
                        .id("deploy-guide")
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .text_color(t::accent_text())
                        .cursor_pointer()
                        .hover(|s| s.text_color(t::link_hover()))
                        .child("怎么部署网关")
                        .child(ui::icon(IconName::ExternalLink, 14., t::accent_text()))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.notify(window, cx, "部署指南在仓库的 docs/gateway.md：安装、systemd 或 Docker、配对");
                        })),
                ),
            );

        let mut column = v_flex()
            .w_full()
            .max_w(px(640.))
            .gap(px(20.))
            .child(brand)
            .child(intro);

        if let Some(gw) = &self.gateway {
            column = column.child(ui::notice(
                Tone::Info,
                gpui_kit_assets::IconName::Server,
                Rich::new()
                    .strong(&format!("正在用网关 {}", gw.name), t::text())
                    .color(
                        &format!(" · {} · {}", gw.address, gw.path.label()),
                        t::muted(),
                    ),
                Some(
                    ui::secondary_button("gateway-forget", "不用网关")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.forget_gateway(window, cx)),
                        )
                        .into_any_element(),
                ),
            ));
        }

        column = column.child(self.found_list(cx));

        let rule = || div().flex_1().h(px(1.)).bg(t::divider());
        column = column.child(
            h_flex()
                .gap(px(12.))
                .text_size(px(13.))
                .text_color(t::subtle())
                .child(rule())
                .child("或者手动填写")
                .child(rule()),
        );

        let mut manual = v_flex()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(13.))
                    .text_color(t::muted())
                    .child("网关的 IP 或主机名，可以带端口（默认 9420）"),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(
                        div().flex_1().min_w(px(260.)).child(
                            Input::new(&self.inputs.gateway_addr)
                                .h(px(36.))
                                .font_family(t::MONO_FONT)
                                .text_size(px(13.)),
                        ),
                    )
                    .child(
                        ui::secondary_button(
                            "gateway-manual",
                            if self.busy.gateway {
                                "正在连接…"
                            } else {
                                "连接"
                            },
                        )
                        .px(px(16.))
                        .loading(self.busy.gateway)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.connect_manual_gateway(window, cx)
                        })),
                    ),
            );
        if let Some(error) = &self.gateway_error {
            manual = manual.child(ui::banner(Tone::Error, None, error, None));
        }
        manual = manual.child(ui::small(
            "扫描只看这台电脑所在的网段。网关在别的网段，或经组网只能按名称访问时，在这里填。",
        ));
        column = column.child(manual);

        v_flex()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                h_flex()
                    .w_full()
                    .justify_center()
                    .px(px(16.))
                    .pt(px(56.))
                    .pb(px(56.))
                    .child(column),
            )
            .into_any_element()
    }

    fn found_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let scanning = self.busy.scanning;
        let found = self.found_gateways.as_deref().unwrap_or_default();
        let count = found.len();
        let busy = self.busy.gateway;
        let current = self.gateway.as_ref();
        let rows = found.iter().enumerate().map(|(i, gw)| {
            let in_use = current.is_some_and(|c| c.id == gw.id);
            let action = if in_use {
                ui::dot_label("正在用", t::ok())
                    .text_size(px(13.))
                    .into_any_element()
            } else {
                let addr = gw.address.clone();
                ui::secondary_button(("found-connect", i), "连接")
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.connect_gateway(addr.clone(), true, window, cx)
                    }))
                    .into_any_element()
            };
            let rtt = gw.rtt_ms.map_or(String::new(), |ms| format!(" · {ms} ms"));
            h_flex()
                .flex_wrap()
                .gap_x(px(14.))
                .gap_y(px(12.))
                .px(px(18.))
                .py(px(14.))
                .when(i + 1 < count, |r| r.border_b_1().border_color(t::divider()))
                .child(ui::icon_tile(
                    gpui_kit_assets::IconName::Server,
                    36.,
                    t::text(),
                ))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(220.))
                        .child(div().font_weight(FontWeight::MEDIUM).child(gw.name.clone()))
                        .child(
                            h_flex()
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(t::muted())
                                .child(div().font_family(t::MONO_FONT).child(gw.address.clone()))
                                .child(format!(" · v{}{rtt}", gw.version)),
                        ),
                )
                .child(action)
        });
        let empty = (count == 0).then(|| {
            div()
                .debug_selector(|| "found-empty".into())
                .px(px(18.))
                .py(px(14.))
                .text_color(t::muted())
                .child(if scanning || self.found_gateways.is_none() {
                    "正在扫描…"
                } else {
                    "这台电脑所在的网段里没找到网关。确认网关在运行，或在下面手动填写地址。"
                })
        });
        ui::card()
            .overflow_hidden()
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(12.))
                    .px(px(18.))
                    .py(px(14.))
                    .border_b_1()
                    .border_color(t::divider())
                    .child(ui::section_title("找到的网关"))
                    .child(
                        div().debug_selector(|| "rescan".into()).child(
                        Button::new("rescan")
                            .icon(IconName::RefreshCw)
                            .ghost()
                            .loading(scanning)
                            .tooltip("重新扫描")
                            .accessibility_label("重新扫描")
                            .size(px(32.))
                            .on_click(cx.listener(|this, _, _, cx| this.scan_gateways(cx))),
                        ),
                    ),
            )
            .children(rows)
            .children(empty)
            .child(
                div()
                    .px(px(18.))
                    .py(px(12.))
                    .bg(t::sidebar())
                    .border_t_1()
                    .border_color(t::divider())
                    .child(ui::small(
                        "在这台电脑所在的每个网段（局域网、VPN 或组网网卡）里问端口 9420 上有没有网关；网关不另做授权，能连上就能用。",
                    )),
            )
    }
}
