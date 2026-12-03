// SPDX-License-Identifier: AGPL-3.0-only
//! 关于: version, where the source of this exact build is (AGPL-3.0
//! section 13), third-party licenses, and the trademark notice. Artboard
//! "About".

use gpui::{AnyElement, Context, FontWeight, ParentElement, Styled, Window, div, prelude::*, px};
use gpui_component::{IconName, h_flex, v_flex};

use crate::app::AppView;
use crate::theme as t;
use crate::ui;

/// What this build links. The streaming dependencies join the table when the
/// stream is wired in (see the note under the table).
const THIRD_PARTY: [(&str, &str, &str); 3] = [
    ("GPUI", "界面框架", "Apache-2.0"),
    ("gpui-component", "界面组件", "Apache-2.0"),
    ("Lucide", "图标", "ISC"),
];

/// Where the source is (AGPL: the running version's must be reachable).
pub const REPO: &str = "https://github.com/orionlize/tether-ps5";

impl AppView {
    pub fn render_about(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let commit = crate::COMMIT;
        let clean = commit.trim_end_matches("-dirty");
        let version_line = format!(
            "{} · 提交 {commit} · {}",
            crate::VERSION,
            crate::COMMIT_DATE
        );
        let source_url = format!("{REPO}/tree/{clean}");

        let header = h_flex()
            .flex_wrap()
            .gap(px(16.))
            .child(ui::app_mark(56.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(260.))
                    .child(ui::page_title(crate::APP_FULL_NAME))
                    .child(
                        ui::muted("在网络不稳的地方玩家里的 PS5：延迟不累积，断线不掉会话。")
                            .mt(px(2.)),
                    )
                    .child(
                        ui::mono(version_line.clone())
                            .mt(px(2.))
                            .text_color(t::muted()),
                    ),
            )
            .child(
                ui::secondary_button("copy-version", "复制版本信息")
                    .icon(IconName::Copy)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let text = format!("{} {version_line}", crate::APP_FULL_NAME);
                        this.copy(&text, window, cx);
                    })),
            );

        let source = ui::card()
            .gap(px(12.))
            .p(px(20.))
            .child(ui::section_title("源代码"))
            .child(ui::muted("本程序以 AGPL-3.0-only 发布。你可以拿到正在运行的这个版本的完整源代码，并按同样的许可证修改、分发。"))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(320.))
                            .px(px(12.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .bg(t::bg())
                            .border_1()
                            .border_color(t::field_line())
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(ui::mono(source_url.clone())),
                    )
                    .child(
                        ui::secondary_button("open-source", "打开")
                            .icon(IconName::ExternalLink)
                            .on_click(move |_, _, cx| cx.open_url(&source_url)),
                    ),
            );

        let cell = |text: &'static str| div().px(px(20.)).py(px(10.)).child(text);
        let row = |name: &'static str, used: &'static str, license: &'static str, head: bool| {
            h_flex()
                .items_start()
                .border_t_1()
                .border_color(t::divider())
                .when(head, |d| {
                    d.text_color(t::subtle()).font_weight(FontWeight::MEDIUM)
                })
                .child(
                    cell(name)
                        .w(px(200.))
                        .flex_none()
                        .whitespace_nowrap()
                        .when(!head, |d| d.font_weight(FontWeight::MEDIUM)),
                )
                .child(
                    cell(used)
                        .flex_1()
                        .min_w_0()
                        .when(!head, |d| d.text_color(t::muted())),
                )
                .child(
                    cell(license)
                        .w(px(220.))
                        .flex_none()
                        .whitespace_nowrap()
                        .when(!head, |d| d.font_family(t::MONO_FONT)),
                )
        };
        let third_party = ui::card()
            .overflow_hidden()
            .child(
                h_flex()
                    .justify_between()
                    .gap(px(12.))
                    .px(px(20.))
                    .py(px(16.))
                    .child(ui::section_title("第三方组件"))
                    .child(ui::link("licenses", "查看许可证全文").on_click(cx.listener(
                        |this, _, window, cx| {
                            this.notify(window, cx, "许可证全文会随安装包一起提供，现在还没打包");
                        },
                    ))),
            )
            .child(
                v_flex()
                    .text_size(px(13.))
                    .line_height(px(20.))
                    .child(row("组件", "用途", "许可证", true))
                    .children(THIRD_PARTY.map(|(n, u, l)| row(n, u, l, false))),
            )
            .child(
                v_flex()
                    .gap(px(4.))
                    .px(px(20.))
                    .py(px(12.))
                    .bg(t::sidebar())
                    .border_t_1()
                    .border_color(t::divider())
                    .child(ui::small("接上串流后还会用到 chiaki-ng（AGPL-3.0，含 OpenSSL 例外）、FFmpeg（LGPL-2.1+）、Opus（BSD-3-Clause）和 SDL3（Zlib），到时列进上表。"))
                    .child(ui::small("Tailscale 是独立运行的程序，本应用只调用它的本地接口，不链接它的代码。")),
            );

        let body = v_flex()
            .gap(px(20.))
            .child(header)
            .child(source)
            .child(third_party)
            .child(ui::small(
                "本项目与 Sony Interactive Entertainment 无关。PlayStation 和 PS5 是 Sony Interactive Entertainment 的商标。",
            ));
        Self::page_body(820., body)
    }
}
