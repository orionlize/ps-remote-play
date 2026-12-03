// SPDX-License-Identifier: AGPL-3.0-only
//! 诊断: the environment checks and the diagnostics bundle. Artboard
//! "Diagnostics".
//!
//! The checks are run on this machine by `backend`. The export writes a
//! text file to the downloads folder; until sessions are recorded it holds
//! only the version, the system, the checks and the settings, and says so.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, Context, FontWeight, IntoElement, ParentElement, Styled, Window, div, prelude::*,
    px,
};
use gpui_component::{IconName, h_flex, v_flex};

use crate::app::AppView;
use crate::model::*;
use crate::theme as t;
use crate::ui::{self, Rich, Tone};

impl AppView {
    pub fn render_diagnostics(&mut self, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let rechecking = self.busy.recheck;
        let summary = match (&self.env, self.checked_at) {
            (Some(env), Some(at)) => {
                let minutes = (crate::app::now(cx) - at).as_secs() / 60;
                let ago = if minutes == 0 {
                    "刚刚".to_owned()
                } else {
                    format!("{minutes} 分钟前")
                };
                let count = |state| env.checks.iter().filter(|c| c.state == state).count();
                let (ok, warn, info) = (
                    count(CheckState::Ok),
                    count(CheckState::Warn),
                    count(CheckState::Info),
                );
                let mut parts = vec![if warn + info == 0 {
                    format!("{ok} 项都正常")
                } else {
                    format!("{ok} 项正常")
                }];
                if warn > 0 {
                    parts.push(format!("{warn} 项需要处理"));
                }
                if info > 0 {
                    parts.push(format!("{info} 项提示"));
                }
                format!("{} · {ago}", parts.join("，"))
            }
            _ => "正在检查…".to_owned(),
        };

        let mut checks = ui::card().overflow_hidden().child(
            h_flex()
                .justify_between()
                .gap(px(12.))
                .px(px(20.))
                .py(px(16.))
                .child(
                    v_flex()
                        .child(ui::section_title("环境检查"))
                        .child(ui::small(summary).mt(px(2.))),
                )
                .child(
                    ui::secondary_button(
                        "recheck",
                        if rechecking {
                            "正在检查…"
                        } else {
                            "重新检查"
                        },
                    )
                    .icon(IconName::RefreshCw)
                    .loading(rechecking)
                    .on_click(cx.listener(|this, _, window, cx| this.recheck(window, cx))),
                ),
        );
        let mark = |state: CheckState| {
            let (fg, bg) = match state {
                CheckState::Ok => (t::ok(), t::ok_bg()),
                CheckState::Warn => (t::warn(), t::warn_bg()),
                CheckState::Info => (t::muted(), t::raised()),
            };
            let inner = match state {
                CheckState::Ok => ui::icon(IconName::Check, 14., fg).into_any_element(),
                CheckState::Warn => div().child("!").into_any_element(),
                CheckState::Info => div().child("i").into_any_element(),
            };
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(px(22.))
                .rounded_full()
                .bg(bg)
                .text_color(fg)
                .text_size(px(13.))
                .font_weight(FontWeight::BOLD)
                .child(inner)
        };
        let powersave = self.powersave().cloned();
        for c in self.env.iter().flat_map(|e| &e.checks) {
            if let (Some(p), CheckState::Warn, "Wi-Fi 省电") = (&powersave, c.state, c.name) {
                let fix = p.fix();
                checks = checks.child(
                    v_flex()
                        .gap(px(10.))
                        .px(px(20.))
                        .py(px(14.))
                        .border_t_1()
                        .border_color(t::divider())
                        .bg(t::warn_row())
                        .child(
                            h_flex()
                                .items_start()
                                .gap(px(12.))
                                .child(mark(CheckState::Warn))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            Rich::new()
                                                .strong("Wi-Fi 省电模式 ", t::text())
                                                .color(&format!("已开启（{}）", p.iface), t::warn()),
                                        )
                                        .child(ui::small(if p.connection.is_some() {
                                            "网卡会间歇休眠，收包周期性变慢，表现为有规律的卡顿。关掉它（需要管理员权限，改完重连 Wi-Fi）："
                                        } else {
                                            "网卡会间歇休眠，收包周期性变慢，表现为有规律的卡顿。关掉它（需要管理员权限，重启后要再关一次）："
                                        })),
                                ),
                        )
                        .child(div().ml(px(34.)).child(ui::command_line(
                            "copy-wifi-fix",
                            fix.clone(),
                            cx.listener(move |this, _, window, cx| this.copy(&fix, window, cx)),
                        ))),
                );
                continue;
            }
            checks = checks.child(
                h_flex()
                    .items_start()
                    .gap(px(12.))
                    .px(px(20.))
                    .py(px(14.))
                    .border_t_1()
                    .border_color(t::divider())
                    .when(c.state == CheckState::Warn, |d| d.bg(t::warn_row()))
                    .child(mark(c.state))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .flex_wrap()
                            .items_start()
                            .gap_x(px(16.))
                            .child(
                                div()
                                    .w(px(140.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(c.name),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(280.))
                                    .text_color(t::muted())
                                    .child(c.detail.clone()),
                            ),
                    ),
            );
        }

        let well = |title: &'static str, items: &[&'static str]| {
            ui::well()
                .flex_1()
                .min_w(px(260.))
                .gap(px(0.))
                .child(ui::caption(title))
                .child(ui::bullets(items))
        };
        let mut export = ui::card()
            .gap(px(14.))
            .p(px(20.))
            .child(
                v_flex()
                    .child(ui::section_title("导出诊断包"))
                    .child(ui::small("只在你点导出时生成，不会自动上传。").mt(px(2.))),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(12.))
                    .child(well(
                        "包含",
                        &[
                            "最近 3 次会话的日志和指标时间线（串流接上以后）",
                            "上面的环境检查结果",
                            "系统信息：内核、合成器、显卡驱动",
                        ],
                    ))
                    .child(well(
                        "已脱敏，不包含",
                        &[
                            "PSN 账号 ID 和 Remote Play 密钥",
                            "IP 地址、设备名和账号",
                            "画面和声音",
                        ],
                    )),
            );
        match &self.export {
            Some(Ok((path, bytes))) => {
                let path = path.clone();
                export = export.child(ui::notice(
                    Tone::Ok,
                    IconName::Check,
                    h_flex()
                        .flex_wrap()
                        .child("已保存 ")
                        .child(ui::mono(tilde(&path)))
                        .child(div().text_color(t::muted()).child(format!(
                            "（{}）· 现在只含版本、系统信息、检查结果和设置",
                            size(*bytes)
                        ))),
                    Some(
                        ui::secondary_button("reveal", "打开所在文件夹")
                            .h(px(32.))
                            .px(px(12.))
                            .on_click(move |_, _, cx| cx.reveal_path(&path))
                            .into_any_element(),
                    ),
                ));
            }
            Some(Err(e)) => {
                export = export.child(ui::banner(Tone::Error, Some("没能保存诊断包。"), e, None));
            }
            None => {}
        }
        export = export.child(
            h_flex()
                .flex_wrap()
                .gap(px(8.))
                .child(
                    ui::primary_button("export", "导出诊断包")
                        .icon(gpui_kit_assets::IconName::Download)
                        .on_click(cx.listener(|this, _, _, cx| this.export_bundle(cx))),
                )
                .child(
                    ui::secondary_button("feedback", "去 GitHub 反馈")
                        .h(px(40.))
                        .px(px(16.))
                        .icon(IconName::ExternalLink)
                        .on_click(|_, _, cx| {
                            cx.open_url(&format!("{}/issues/new", crate::pages::about::REPO))
                        }),
                ),
        );

        let body = v_flex()
            .gap(px(24.))
            .child(
                v_flex().child(ui::page_title("诊断")).child(
                    ui::muted("串流前查一遍环境；遇到卡顿、断线，导出诊断包附到 GitHub Issue 里。")
                        .mt(px(4.)),
                ),
            )
            .child(checks)
            .child(self.last_session(cx))
            .child(export);
        Self::page_body(820., body)
    }

    /// The last session's report, one line and a way in.
    fn last_session(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(r) = self.reports.first() else {
            return ui::card()
                .debug_selector(|| "last-session-empty".into())
                .flex_row()
                .items_center()
                .gap(px(16.))
                .px(px(20.))
                .py(px(16.))
                .child(ui::icon_tile(
                    gpui_kit_assets::IconName::Activity,
                    40.,
                    t::subtle(),
                ))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child("还没有串流记录"),
                        )
                        .child(ui::small(
                            "每局串流结束后会在这里生成报告：延迟、卡顿和断线，以及各自的原因。",
                        )),
                )
                .into_any_element();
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
                gpui_kit_assets::IconName::Activity,
                40.,
                t::muted(),
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(280.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(format!("最近一局：{}", r.headline())),
                    )
                    .child(ui::small(format!(
                        "{} · {} {}–{} · 平均延迟 {} ms · 断线 {} 次",
                        r.host,
                        r.day(&local_date()),
                        hh_mm(r.start),
                        hh_mm(r.end()),
                        r.avg_latency(),
                        r.cuts().count()
                    ))),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .when(self.reports.len() > 1, |d| {
                        d.child(
                            ui::secondary_button(
                                "open-reports",
                                format!("历史记录（{}）", self.reports.len()),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.go(crate::app::Screen::Reports, cx)
                            })),
                        )
                    })
                    .child(
                        ui::secondary_button("open-report", "查看报告").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.open_report(
                                    0,
                                    crate::app::Screen::Main(crate::app::Page::Diagnostics),
                                    cx,
                                )
                            },
                        )),
                    ),
            )
            .into_any_element()
    }

    /// Writes the bundle to the downloads folder and remembers the outcome.
    pub(crate) fn export_bundle(&mut self, cx: &mut Context<Self>) {
        let saved = self.write_bundle(&download_dir());
        self.export = Some(saved.map_err(|e| e.to_string().into()));
        cx.notify();
    }

    /// Writes the bundle into `dir` and returns where, and how big it is.
    pub(crate) fn write_bundle(&self, dir: &Path) -> std::io::Result<(PathBuf, u64)> {
        let now = LocalTime::now();
        let path = dir.join(format!("diag-{}.txt", now.stamp()));
        // Names on the tailnet are left out (the card promises that).
        let gateway = self.gateway.as_ref().map(|g| g.name.as_str());
        let redact = |s: &str| match gateway {
            Some(name) => s.replace(name, "〈网关〉"),
            None => s.to_owned(),
        };
        let s = &self.settings;
        let mut out = String::new();
        let mut line = |l: &str| {
            out.push_str(l);
            out.push('\n');
        };
        line(&format!("{} 诊断包", crate::APP_FULL_NAME));
        line(&format!("生成时间：{}", now.readable()));
        line(&format!(
            "版本：{} · 提交 {}",
            crate::VERSION,
            crate::COMMIT
        ));
        if let Some(g) = &self.gateway {
            line(&format!("网关版本：{}", g.version));
        }
        line(&format!("已配对的主机：{} 台", self.registered.len()));
        line("");
        line("还没记录串流会话，所以没有会话日志和指标时间线。");
        line("");
        line("== 系统");
        line(&format!("发行版：{}", os_name()));
        line(&format!(
            "内核：{}",
            read_trimmed("/proc/sys/kernel/osrelease")
        ));
        line(&format!("会话：{}", env_or("XDG_SESSION_TYPE")));
        line(&format!("桌面：{}", env_or("XDG_CURRENT_DESKTOP")));
        line("");
        line("== 环境检查");
        match &self.env {
            Some(env) => {
                for c in &env.checks {
                    line(&format!("{}：{}", c.name, redact(&c.public)));
                }
            }
            None => line("还没查完"),
        }
        line("");
        line("== 设置");
        line(&format!("串流预设：{}", s.preset.label()));
        line(&format!("补帧：{}", s.interp.label()));
        line(&format!("帧率：{} fps", s.fps));
        line(&format!(
            "持续弱网时：{}",
            if s.on_weak == OnWeak::Auto {
                "自动降档"
            } else {
                "先问我"
            }
        ));
        line(&format!("断流判定：{} ms", s.cut_ms));
        line(&format!("断开后保持会话：{} 分钟", s.keep_minutes));
        line(&format!(
            "连上后全屏：{}",
            if s.fullscreen { "是" } else { "否" }
        ));
        std::fs::write(&path, out)?;
        let bytes = std::fs::metadata(&path)?.len();
        Ok((path, bytes))
    }
}

/// `XDG_DOWNLOAD_DIR` from user-dirs.dirs, else ~/Downloads, else home.
fn download_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/".into());
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    let from_xdg = std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|dirs| {
            dirs.lines()
                .find_map(|l| l.trim().strip_prefix("XDG_DOWNLOAD_DIR="))
                .map(|v| v.trim_matches('"').to_owned())
        })
        .map(|v| match v.strip_prefix("$HOME") {
            Some(rest) => home.join(rest.trim_start_matches('/')),
            None => PathBuf::from(v),
        });
    [from_xdg, Some(home.join("Downloads"))]
        .into_iter()
        .flatten()
        .find(|d| d.is_dir())
        .unwrap_or(home)
}

/// "~/下载/diag-….txt" rather than the full path with the user name.
pub(crate) fn tilde(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home.as_deref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

fn size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024. * 1024.))
    }
}

fn read_trimmed(path: &str) -> String {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "未知".into())
}

fn env_or(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| "未知".into())
}

fn os_name() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                .map(|v| v.trim_matches('"').to_owned())
        })
        .unwrap_or_else(|| "未知".into())
}

/// Seconds since local midnight.
pub(crate) fn local_time_of_day() -> u32 {
    let t = LocalTime::now().0;
    (t.tm_hour * 3600 + t.tm_min * 60 + t.tm_sec) as u32
}

/// Today, "2026-12-02".
pub(crate) fn local_date() -> String {
    let t = LocalTime::now().0;
    format!(
        "{:04}-{:02}-{:02}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday
    )
}

struct LocalTime(libc::tm);

impl LocalTime {
    fn now() -> LocalTime {
        // SAFETY: `time` with a null pointer only returns the time, and
        // `localtime_r` writes into the `tm` we own; it is the thread-safe
        // variant, so no static buffer is shared.
        unsafe {
            let t = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&t, &mut tm);
            LocalTime(tm)
        }
    }

    /// 20261128-204112, for the file name.
    fn stamp(&self) -> String {
        let t = &self.0;
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            t.tm_year + 1900,
            t.tm_mon + 1,
            t.tm_mday,
            t.tm_hour,
            t.tm_min,
            t.tm_sec
        )
    }

    /// 2026-11-28 20:41:12 +0800
    fn readable(&self) -> String {
        let t = &self.0;
        let off = t.tm_gmtoff / 60;
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {}{:02}{:02}",
            t.tm_year + 1900,
            t.tm_mon + 1,
            t.tm_mday,
            t.tm_hour,
            t.tm_min,
            t.tm_sec,
            if off < 0 { '-' } else { '+' },
            off.abs() / 60,
            off.abs() % 60
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(512), "512 B");
        assert_eq!(size(2150), "2.1 KB");
        assert_eq!(size(1_258_291), "1.2 MB");
    }

    #[test]
    fn stamp_shape() {
        let s = LocalTime::now().stamp();
        assert_eq!(s.len(), 15);
        assert_eq!(&s[8..9], "-");
    }
}
