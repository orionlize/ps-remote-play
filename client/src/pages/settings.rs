// SPDX-License-Identifier: AGPL-3.0-only
//! 设置: the defaults for every console. Artboard "Settings".

use gpui::{AnyElement, Context, FontWeight, ParentElement, Styled, Window, div, prelude::*, px};
use gpui_component::input::Input;
use gpui_component::select::Select;
use gpui_component::switch::Switch;
use gpui_component::{IndexPath, h_flex, v_flex};

use crate::app::AppView;
use crate::model::*;
use crate::theme as t;
use crate::ui;

impl AppView {
    pub fn render_settings(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.settings;

        let presets = div().flex().flex_wrap().gap(px(12.)).children(Preset::ALL.map(|p| {
            let on = s.preset == p;
            v_flex()
                .id(("preset", p as usize))
                .flex_1()
                .min_w(px(220.))
                .gap(px(6.))
                .p(px(16.))
                .rounded(px(12.))
                .border_1()
                .cursor_pointer()
                .when(on, |d| d.bg(t::selected()).border_color(t::accent()))
                .when(!on, |d| {
                    d.bg(t::card())
                        .border_color(t::line())
                        .hover(|s| s.border_color(t::line_strong()))
                })
                .child(
                    h_flex()
                        .gap(px(8.))
                        .child(div().font_weight(FontWeight::BOLD).child(p.label()))
                        .when(p == Preset::Balanced, |d| {
                            d.child(
                                div()
                                    .ml_auto()
                                    .text_size(px(12.))
                                    .text_color(t::muted())
                                    .child("默认"),
                            )
                        }),
                )
                .child(ui::small(p.description()))
                .child(
                    div()
                        .text_size(px(12.))
                        .line_height(px(18.))
                        .text_color(t::subtle())
                        .child(p.facts()),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.preset = p;
                    cx.notify();
                }))
        }));

        let interps = Interp::ALL.map(|m| {
            let on = s.interp == m;
            let name = if m == Interp::Auto { "自动（推荐）" } else { m.label() };
            h_flex()
                .id(("interp", m as usize))
                .items_start()
                .gap(px(14.))
                .px(px(20.))
                .py(px(14.))
                .border_t_1()
                .border_color(t::divider())
                .cursor_pointer()
                .when(on, |d| d.bg(t::row_on()))
                .when(!on, |d| d.hover(|s| s.bg(t::sidebar())))
                .child(div().mt(px(2.)).child(ui::radio_dot(on)))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().font_weight(FontWeight::MEDIUM).child(name))
                        .child(ui::small(m.description())),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(13.))
                        .text_color(if m == Interp::Double { t::warn() } else { t::muted() })
                        .child(m.cost()),
                )
                .on_click(cx.listener(move |this, _, window, cx| this.set_interp(m, window, cx)))
        });
        let interp = ui::card()
            .overflow_hidden()
            .child(
                v_flex()
                    .px(px(20.))
                    .pt(px(16.))
                    .pb(px(12.))
                    .child(ui::section_title("补帧"))
                    .child(ui::small(
                        "缺帧时补一帧，让画面不卡；倍帧在两帧之间多插一帧，更顺滑但会多一点延迟。",
                    )),
            )
            .children(interps);

        let select = |state: &crate::app::Choice| Select::new(state).h(px(36.)).w_full();
        let fps_ix = if s.fps == 30 { 1 } else { 0 };
        let quality = ui::settings_card("画质")
            .child(ui::setting_row(
                "分辨率",
                "“自动”按连接前测得的带宽选，弱网时可以手动压低",
                select(&self.inputs.resolution),
            ))
            .child(ui::setting_row(
                "帧率",
                "30 fps 省一半带宽，配合倍帧在本机补回 60",
                ui::segmented(
                    "fps",
                    &["60 fps", "30 fps"],
                    fps_ix,
                    cx.listener(|this, i: &usize, _, cx| {
                        this.settings.fps = if *i == 1 { 30 } else { 60 };
                        cx.notify();
                    }),
                ),
            ))
            .child(ui::setting_row(
                "码率",
                "走中继或按流量计费时调低，20 Mbps 一小时约 9 GB",
                select(&self.inputs.bitrate),
            ))
            .child(ui::setting_row(
                "编码",
                "HEVC 同码率下画质更好；解码太慢时改 H.264",
                select(&self.inputs.codec),
            ));

        let cut_ms = v_flex()
            .gap(px(4.))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(
                        div().flex_1().child(
                            Input::new(&self.inputs.cut_ms)
                                .h(px(36.))
                                .font_family(t::MONO_FONT)
                                .text_size(px(13.)),
                        ),
                    )
                    .child(div().text_color(t::muted()).child("毫秒")),
            )
            .children(self.cut_ms_error.clone().map(|e| {
                div()
                    .text_size(px(12.))
                    .line_height(px(18.))
                    .text_color(t::err())
                    .child(e)
            }));
        let network = ui::settings_card("网络与断线")
            .child(ui::setting_row(
                "持续弱网时",
                "用更低的档位重建 PS5 会话，画面会停 3 秒左右",
                ui::segmented(
                    "on-weak",
                    &["先问我", "自动降档"],
                    if s.on_weak == OnWeak::Auto { 1 } else { 0 },
                    cx.listener(|this, i: &usize, _, cx| {
                        this.settings.on_weak = if *i == 1 { OnWeak::Auto } else { OnWeak::Ask };
                        cx.notify();
                    }),
                ),
            ))
            .child(ui::setting_row(
                "断流判定",
                "多久收不到数据，就冻结画面、松开所有按键",
                cut_ms,
            ))
            .child(ui::setting_row(
                "抖动缓冲上限",
                "网络好时缓冲趋近 0；上限越高越不容易卡，但延迟会多",
                select(&self.inputs.jitter),
            ))
            .child(ui::setting_row(
                "断开后保持会话",
                "网关替你挂着 PS5 会话，这段时间里回来约 1 秒出画",
                select(&self.inputs.keep),
            ));

        let input = ui::settings_card("输入")
            .child(ui::setting_row(
                "手柄",
                "DualSense、DS4、Xbox 和通用手柄都能用",
                h_flex()
                    .gap(px(8.))
                    .child(div().size(px(8.)).rounded_full().bg(t::ok()))
                    .child("DualSense · USB"),
            ))
            .child(ui::setting_row(
                "断线时松开按键",
                "断流时松开所有按键、摇杆回中，角色不会一直跑",
                ui::muted("始终开启"),
            ))
            .child(ui::setting_row(
                "呼出串流菜单",
                "串流中调补帧、画质，或断开",
                h_flex().gap(px(6.)).child(ui::menu_keys()).child(
                    div().ml_auto().child(ui::link("change-keys", "修改").on_click(cx.listener(
                        |this, _, window, cx| this.notify(window, cx, "改快捷键还没做"),
                    ))),
                ),
            ));

        let overlay_ix = match s.overlay {
            Overlay::Off => 0,
            Overlay::Simple => 1,
            Overlay::Detail => 2,
        };
        let stream = ui::settings_card("串流画面")
            .child(ui::setting_row(
                "统计浮层",
                "简洁：信号格和延迟；详细：码率、丢包、补帧等全部指标",
                ui::segmented(
                    "overlay",
                    &["关闭", "简洁", "详细"],
                    overlay_ix,
                    cx.listener(|this, i: &usize, _, cx| {
                        this.settings.overlay = [Overlay::Off, Overlay::Simple, Overlay::Detail][*i];
                        cx.notify();
                    }),
                ),
            ))
            .child(ui::setting_row(
                "连上后全屏",
                "关掉则在当前窗口里串流",
                Switch::new("fullscreen")
                    .checked(s.fullscreen)
                    .accessibility_label("连上后全屏")
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.settings.fullscreen = *checked;
                        cx.notify();
                    })),
            ));

        let body = v_flex()
            .gap(px(24.))
            .child(
                v_flex()
                    .child(ui::page_title("设置"))
                    .child(
                        ui::muted("这里是所有主机的默认值。主机页可以给单台主机另选预设和补帧。")
                            .mt(px(4.)),
                    ),
            )
            .child(
                v_flex()
                    .gap(px(12.))
                    .child(ui::section_title("串流预设"))
                    .child(presets),
            )
            .child(interp)
            .child(quality)
            .child(network)
            .child(input)
            .child(stream)
            .child(ui::caption("设置只在这次运行里有效，还不会保存。"));
        Self::page_body(820., body)
    }

    /// The default mode; a console that follows the default shows it too.
    fn set_interp(&mut self, mode: Interp, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.interp = mode;
        let follows = self.primary_host().is_some_and(|h| self.hosts[h].interp.is_none());
        if follows {
            let row = Interp::ALL.iter().position(|&m| m == mode).unwrap_or(0);
            self.inputs.host_interp.update(cx, |state, cx| {
                state.set_selected_index(Some(IndexPath::new(row)), window, cx)
            });
        }
        cx.notify();
    }
}
