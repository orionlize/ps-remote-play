// SPDX-License-Identifier: AGPL-3.0-only
//! 部署 Peer Relay: how to put a Tailscale peer relay on a cloud server in
//! mainland China, so a client that can't reach the gateway directly relays
//! over UDP instead of DERP. Reached from the DERP banner on the hosts page
//! and from the gateway page. The same guide, longer, is docs/gateway.md
//! "Peer Relay（国内云服务器）". No artboard yet.

use gpui::{
    AnyElement, Context, ElementId, FontWeight, ParentElement, Styled, Window, div, prelude::*, px,
};
use gpui_component::{IconName, h_flex, v_flex};

use crate::app::{AppView, Screen};
use crate::model::*;
use crate::theme as t;
use crate::ui::{self, Tone};

const PORT: &str = "40000";

const INSTALL: &str = "curl -fsSL https://tailscale.com/install.sh | sh";
const UP: &str = "sudo tailscale up --auth-key=tskey-auth-... --advertise-tags=tag:relay --hostname=relay --netfilter-mode=off --accept-dns=false";
const ENABLE: &str = "sudo tailscale set --relay-server-port=40000";
const UFW: &str = "sudo ufw allow 40000/udp";
const FIREWALLD: &str =
    "sudo firewall-cmd --permanent --add-port=40000/udp && sudo firewall-cmd --reload";
const STATUS: &str = "tailscale status | grep peer-relay";
const DISABLE: &str = "sudo tailscale set --relay-server-port=\"\"";

const TAGS: &str = r#""tagOwners": {
  "tag:relay":      ["autogroup:admin"],
  "tag:ps-gateway": ["autogroup:admin"]
}"#;

const GRANT: &str = r#""grants": [
  {
    "src": ["tag:ps-gateway", "autogroup:member"],
    "dst": ["tag:relay"],
    "app": { "tailscale.com/cap/relay": [] }
  }
]"#;

/// Hourly traffic out of the relay: bitrate × 3600 / 8 / 1000, plus 10–25 %
/// FEC.
const COST: [(&str, &str, &str); 4] = [
    ("1080p60 高", "15 Mbit/s", "7.4–8.4 GB"),
    ("1080p60", "10 Mbit/s", "5.0–5.6 GB"),
    ("720p60", "6 Mbit/s", "3.0–3.4 GB"),
    ("540p60", "2.5 Mbit/s", "1.2–1.4 GB"),
];

const TROUBLE: [(&str, &str); 4] = [
    (
        "一直走 DERP",
        "两端和中继的 tailscale version 都要 ≥ 1.86；grant 的 src 要同时包含网关和这台电脑（打了标签的网关不属于 autogroup:member）；中继在 tailscale status 里要在线。",
    ),
    (
        "中继在线，还是走 DERP",
        "安全组和系统防火墙都要放行这个 UDP 端口，来源 0.0.0.0/0。在中继上 sudo tcpdump -ni any udp port 40000，看能不能收到包。",
    ),
    (
        "走上了，但丢包多、码率上不去",
        "云服务器的出方向带宽不够（轻量服务器的峰值带宽常常不保证），或者运营商限 UDP；往返时间明显高于直连时，换离两端更近的地域。",
    ),
    (
        "晚上更差",
        "跨运营商拥塞：换 BGP 多线机房，或者换和你家同一运营商的地域。",
    ),
];

impl AppView {
    pub fn open_relay_guide(&mut self, cx: &mut Context<Self>) {
        self.relay_back = self.screen;
        self.go(Screen::RelayGuide, cx);
    }

    pub fn render_relay_guide(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let header = h_flex()
            .flex_wrap()
            .items_start()
            .gap(px(16.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(320.))
                    .child(ui::page_title("部署 Peer Relay"))
                    .child(
                        ui::muted("在国内云服务器上放一台 Tailscale 中继。打不通直连时，客户端和网关经它用 UDP 中转，不再落到 DERP（TCP，丢一个包后面全要等）。")
                            .mt(px(4.)),
                    ),
            )
            .child(ui::link("relay-back", "返回").mt(px(6.)).on_click(cx.listener(
                |this, _, _, cx| {
                    let back = this.relay_back;
                    this.go(back, cx)
                },
            )));

        let status = match self.gateway.as_ref().map(|g| (g.path, g.name.clone())) {
            Some((PathKind::Derp, name)) => ui::banner(
                Tone::Warn,
                Some(&format!("现在经 DERP 连网关 {name}")),
                " · 部署好中继后断开重连一次，路径会变成 Peer Relay。",
                None,
            ),
            Some((PathKind::PeerRelay, name)) => ui::banner(
                Tone::Ok,
                Some(&format!("现在已经经 Peer Relay 连网关 {name}")),
                " · 中继在工作。",
                None,
            ),
            Some((PathKind::Direct, name)) => ui::banner(
                Tone::Ok,
                Some(&format!("现在直连网关 {name}")),
                " · 直连时不经过中继。常用的网络（公司、手机热点）总走 DERP 时再部署。",
                None,
            ),
            Some((PathKind::Lan, _)) => ui::banner(
                Tone::Info,
                None,
                "现在在家，经局域网连网关，用不到中继。到外面连上后再看路径。",
                None,
            ),
            _ => ui::banner(
                Tone::Info,
                None,
                "偶尔走一次 DERP 不用管，Tailscale 过几秒会自己打通直连。主机页总提示“经 DERP 中继”时才值得部署。",
                None,
            ),
        };

        let gw_name = self
            .gateway
            .as_ref()
            .map(|g| g.address.clone())
            .unwrap_or_else(|| "<网关>".into());
        let ping = format!("tailscale ping {gw_name}");

        let pick = Self::relay_section(
            None,
            "选云服务器",
            v_flex().child(ui::bullets(&[
                "地域离你家和你常在的地方都近，最好是 BGP 多线（三网直连）。先从家里和手机热点各 ping 一下厂商的测速 IP，两段加起来最好在 30 ms 以内。",
                "出方向带宽：1080p 约 20 Mbit/s，720p 约 8 Mbit/s，同时串流的人数乘上去。",
                "最低配置（1 核 1 GB）就够，只转发 UDP。已经自建了 DERP 的那台可以直接兼任。",
                "中继只转发 WireGuard 加密过的包，看不到画面，也拿不到配对密钥；不用装网关。",
            ])),
        );

        let steps = [
            Self::relay_section(
                Some(1),
                "定义标签",
                v_flex()
                    .gap(px(10.))
                    .child(ui::muted("在 Tailscale 管理后台的访问策略里加上。网关没打标签时，把后面的 tag:ps-gateway 换成它的主机名或 Tailscale IP。"))
                    .child(Self::code_block("copy-relay-tags", TAGS, cx)),
            ),
            Self::relay_section(
                Some(2),
                "在云服务器上装 Tailscale 并登录",
                v_flex()
                    .gap(px(10.))
                    .child(self.relay_command("copy-relay-install", INSTALL, cx))
                    .child(self.relay_command("copy-relay-up", UP, cx))
                    .child(ui::banner(
                        Tone::Warn,
                        Some("最后两个参数别漏"),
                        " · 不加时 Tailscale 会丢掉所有来自 100.64.0.0/10、又不走 tailscale0 的包，而阿里云的网页远程连接（Workbench，100.104.0.0/16）和内网 DNS（100.100.2.136）正好在这段里，执行完就连不上了。已经连不上的话，从云控制台的 VNC 登录，sudo tailscale down，再带上参数重新 up。",
                        None,
                    ))
                    .child(ui::bullets(&[
                        "认证密钥在管理后台 Settings → Keys 生成，勾上 tag:relay；不用开浏览器，打了标签的设备也不会过期。",
                        "要 1.86 以上，网关和这台电脑也一样（tailscale version）。",
                        "pkgs.tailscale.com 太慢时，到 pkgs.tailscale.com/stable/#static 下静态包传上去。登录老失败就考虑 Headscale（0.29.0 起支持中继）。",
                    ])),
            ),
            Self::relay_section(
                Some(3),
                "开启中继",
                v_flex()
                    .gap(px(10.))
                    .child(self.relay_command("copy-relay-enable", ENABLE, cx))
                    .child(ui::small(format!("端口 {PORT} 可以换成别的 UDP 端口；设置会被记住，重启后仍然生效。"))),
            ),
            Self::relay_section(
                Some(4),
                "放行 UDP 端口",
                v_flex()
                    .gap(px(10.))
                    .child(ui::muted(format!("云服务器控制台的安全组加一条入方向规则：UDP {PORT}，来源 0.0.0.0/0（开了 IPv6 再加 ::/0）。来源不能只填 tailnet 的地址，两端是用公网地址连中继的。系统里也开着防火墙的话：")))
                    .child(self.relay_command("copy-relay-ufw", UFW, cx))
                    .child(self.relay_command("copy-relay-firewalld", FIREWALLD, cx))
                    .child(ui::small("上面一条是 Ubuntu / Debian，下面一条是 CentOS / Rocky / Alibaba Cloud Linux。")),
            ),
            Self::relay_section(
                Some(5),
                "允许经它中转",
                v_flex()
                    .gap(px(10.))
                    .child(ui::muted("访问策略里再加一条 grant：src 是要经中继转发的设备，dst 是中继。"))
                    .child(Self::code_block("copy-relay-grant", GRANT, cx))
                    .child(ui::bullets(&[
                        "打了标签的设备不属于 autogroup:member，网关的标签要单独写进 src。",
                        "src 别写成 \"*\"：那样所有设备都会经它中转，流量都算在这台服务器头上。",
                        "不用另外给中继开访问权限；这台电脑到网关 9420 端口的规则照旧。",
                    ])),
            ),
            Self::relay_section(
                Some(6),
                "验证",
                v_flex()
                    .gap(px(10.))
                    .child(ui::muted("在外面（手机热点最容易打不通直连）连上 Tailscale，在这台电脑上运行，看到 via peer-relay 就对了："))
                    .child(self.relay_command("copy-relay-ping", &ping, cx))
                    .child(self.relay_command("copy-relay-status", STATUS, cx))
                    .child(ui::small("然后重新连网关：主机页的路径显示 Peer Relay，推荐档位回到 1080p 10 Mbps。")),
            ),
        ];

        let cost_rows = COST.iter().enumerate().map(|(i, (tier, rate, hour))| {
            h_flex()
                .gap(px(12.))
                .py(px(8.))
                .when(i > 0, |r| r.border_t_1().border_color(t::divider()))
                .child(div().w(px(120.)).child(*tier))
                .child(div().w(px(110.)).text_color(t::muted()).child(*rate))
                .child(
                    div()
                        .font_family(t::MONO_FONT)
                        .text_size(px(13.))
                        .child(*hour),
                )
        });
        let cost = Self::relay_section(
            None,
            "流量成本",
            v_flex()
                .gap(px(10.))
                .child(ui::muted("经中继时，串流的每个字节都要从云服务器发出去一次，云服务器一般按出方向计费。每小时流量约等于码率 × 450 MB，再加 10–25% 的 FEC 冗余："))
                .child(v_flex().text_size(px(13.)).children(cost_rows))
                .child(ui::bullets(&[
                    "固定带宽、不限流量的套餐：费用固定，带宽要够峰值（1080p 约 20 Mbit/s）。",
                    "按流量计费：每小时流量乘单价。每天玩 2 小时，1080p 一个月约 450–500 GB，这时固定带宽通常更划算。",
                    "打通直连的时间不经过中继，不产生这部分流量。",
                ])),
        );

        let trouble = Self::relay_section(
            None,
            "排查",
            v_flex()
                .gap(px(12.))
                .children(TROUBLE.iter().map(|(what, check)| {
                    v_flex()
                        .child(div().font_weight(FontWeight::MEDIUM).child(*what))
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(t::muted())
                                .child(*check),
                        )
                })),
        );

        let footer = v_flex()
            .gap(px(8.))
            .child(
                h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(ui::small("停用："))
                    .child(div().flex_1().min_w(px(280.)).child(self.relay_command(
                        "copy-relay-disable",
                        DISABLE,
                        cx,
                    ))),
            )
            .child(ui::caption(
                "完整说明（静态地址、Docker、缓冲区、流量监控）在仓库的 docs/gateway.md「Peer Relay」一节。",
            ));

        let body = v_flex()
            .gap(px(20.))
            .child(header)
            .child(status)
            .child(pick)
            .children(steps)
            .child(cost)
            .child(trouble)
            .child(footer);
        Self::page_body(820., body)
    }

    fn relay_section(step: Option<u32>, title: &str, content: impl IntoElement) -> gpui::Div {
        let title = match step {
            Some(n) => ui::step_title(n, title.to_owned()),
            None => ui::section_title(title.to_owned()),
        };
        ui::card()
            .gap(px(12.))
            .p(px(20.))
            .child(title)
            .child(content)
    }

    fn relay_command(&self, id: &'static str, command: &str, cx: &mut Context<Self>) -> gpui::Div {
        let text = command.to_owned();
        ui::command_line(
            id,
            command.to_owned(),
            cx.listener(move |this, _, window, cx| this.copy(&text, window, cx)),
        )
    }

    /// Several lines of policy JSON, kept as written, with a copy button.
    fn code_block(id: &'static str, code: &'static str, cx: &mut Context<Self>) -> gpui::Div {
        h_flex()
            .items_start()
            .gap(px(8.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .px(px(12.))
                    .py(px(10.))
                    .rounded(px(8.))
                    .bg(t::bg())
                    .border_1()
                    .border_color(t::field_line())
                    .overflow_hidden()
                    .children(
                        code.lines()
                            .map(|line| ui::mono(line.to_owned()).whitespace_nowrap()),
                    ),
            )
            .child(
                ui::icon_button(ElementId::from(id), IconName::Copy, "复制")
                    .on_click(cx.listener(move |this, _, window, cx| this.copy(code, window, cx))),
            )
    }
}
