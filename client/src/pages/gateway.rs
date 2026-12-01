// SPDX-License-Identifier: AGPL-3.0-only
//! 连接家里的网关: lists the devices `tailscale status` shows. There is no
//! gateway program yet (M1), so none of them can be picked and the manual
//! address says so. Artboard "AddGateway".

use gpui::{AnyElement, Context, FontWeight, IntoElement, ParentElement, Styled, Window, div, prelude::*, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{IconName, h_flex, v_flex};

use crate::app::{AppView, Page, Screen};
use crate::model::*;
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
            .child(div().ml_auto().child(
                ui::link("gateway-back", "返回主机").on_click(cx.listener(|this, _, _, cx| {
                    this.go(Screen::Main(Page::Hosts), cx)
                })),
            ));

        let intro = v_flex()
            .child(
                div()
                    .text_size(px(26.))
                    .line_height(px(36.))
                    .font_weight(FontWeight::BOLD)
                    .child("连接家里的网关"),
            )
            .child(ui::muted("网关是放在家里、和 PS5 接在同一个局域网的常开设备，比如 NAS、软路由或迷你主机。你在外面时，客户端经 Tailscale 连到网关，由网关接住 PS5 的画面再转给你。").mt(px(8.)))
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
                            this.notify(window, cx, "部署指南还没写好，会放在仓库的 docs 目录里");
                        })),
                ),
            );

        let mut column = v_flex()
            .w_full()
            .max_w(px(640.))
            .gap(px(20.))
            .child(brand)
            .child(intro);

        match &self.tailscale {
            Tailscale::Running { device } => {
                column = column
                    .child(ui::notice(
                        Tone::Ok,
                        IconName::Check,
                        Rich::new()
                            .strong("本机 Tailscale 已连接", t::ok())
                            .color(&format!(" · 设备名 {device}"), t::muted()),
                        None,
                    ))
                    .child(self.device_list(cx));
            }
            missing => {
                let checking = self.busy.tailscale;
                let (title, body) = match missing {
                    Tailscale::NotInstalled => (
                        "没有检测到 Tailscale",
                        "在外面连网关要用 Tailscale：先在本机安装（tailscale.com/download）并登录，网关和这台电脑要在同一个 Tailscale 网络里。装好后运行：",
                    ),
                    _ => (
                        "本机 Tailscale 没在运行",
                        "在外面连网关要用 Tailscale，网关和这台电脑要在同一个 Tailscale 网络里。运行：",
                    ),
                };
                column = column.child(
                    v_flex()
                        .gap(px(12.))
                        .px(px(18.))
                        .py(px(16.))
                        .rounded(px(12.))
                        .bg(t::warn_bg())
                        .border_1()
                        .border_color(t::warn_line())
                        .child(
                            h_flex()
                                .gap(px(10.))
                                .child(ui::icon(IconName::TriangleAlert, 18., t::warn()))
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(t::warn())
                                        .child(title),
                                ),
                        )
                        .child(div().child(body))
                        .child(ui::command_line(
                            "copy-ts-up",
                            "sudo tailscale up",
                            cx.listener(|this, _, window, cx| this.copy("sudo tailscale up", window, cx)),
                        ))
                        .child(
                            h_flex().child(
                                ui::warn_button(
                                    "ts-recheck",
                                    if checking { "正在检测…" } else { "重新检测" },
                                )
                                .h(px(36.))
                                .px(px(14.))
                                .loading(checking)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.refresh_tailscale(window, cx)
                                })),
                            ),
                        ),
                );
            }
        }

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
                    .child("MagicDNS 名称、Tailscale IP，或网关在家里局域网的 IP"),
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
                        ui::secondary_button("gateway-manual", "连接")
                            .px(px(16.))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.connect_manual_gateway(cx)),
                            ),
                    ),
            );
        if let Some(error) = &self.gateway_error {
            manual = manual.child(ui::banner(Tone::Error, None, error, None));
        }
        manual = manual.child(
            ui::small("在家里可以直接填网关的局域网 IP（比如 192.168.1.2），不用 Tailscale。"),
        );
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

    fn device_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rescanning = self.busy.tailscale;
        let count = self.devices.len();
        let rows = self.devices.iter().enumerate().map(|(i, d)| {
            let online = d.status == DeviceStatus::Online;
            let icon = match d.kind {
                DeviceKind::Server => gpui_kit_assets::IconName::Server,
                DeviceKind::Computer => gpui_kit_assets::IconName::Monitor,
                DeviceKind::Phone => gpui_kit_assets::IconName::Smartphone,
            };
            h_flex()
                .flex_wrap()
                .gap_x(px(14.))
                .gap_y(px(12.))
                .px(px(18.))
                .py(px(14.))
                .when(i + 1 < count, |r| r.border_b_1().border_color(t::divider()))
                .child(ui::icon_tile(
                    icon,
                    36.,
                    if online { t::text() } else { t::subtle() },
                ))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w(px(220.))
                        .child(div().font_weight(FontWeight::MEDIUM).child(d.name.clone()))
                        .child(
                            h_flex()
                                .text_size(px(12.))
                                .line_height(px(18.))
                                .text_color(t::muted())
                                .child(div().font_family(t::MONO_FONT).child(d.ip.clone()))
                                .child(if online { " · 在线" } else { " · 离线" }),
                        ),
                )
        });
        let empty = (count == 0).then(|| {
            div()
                .px(px(18.))
                .py(px(14.))
                .text_color(t::muted())
                .child("这个 Tailscale 网络里还没有别的设备。")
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
                    .child(ui::section_title("Tailscale 网络里的设备"))
                    .child(
                        Button::new("rescan")
                            .icon(IconName::RefreshCw)
                            .ghost()
                            .loading(rescanning)
                            .tooltip("重新扫描")
                            .accessibility_label("重新扫描")
                            .size(px(32.))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_tailscale(window, cx)
                            })),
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
                        "列出本机 Tailscale 能看到的设备。网关程序还在开发，暂时认不出哪台在跑网关；网关不另做授权，能连上就能用。",
                    )),
            )
    }
}
