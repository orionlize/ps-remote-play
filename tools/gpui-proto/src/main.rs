// SPDX-License-Identifier: AGPL-3.0-only
//! GPUI over a Vulkan video subsurface (docs/m0.md, appendix on GPUI).
//!
//! Runs three phases on a timer, then reports the video plane's presentation
//! statistics for each, as the compositor reported them (wp_presentation):
//! 1. stream-static: video with a stats overlay redrawn twice a second;
//! 2. stream-animated: the overlay also animates, so GPUI redraws every frame;
//! 3. app-page: an opaque host list covers the video.
//!
//! Wayland only. The numbers mean something only while the output is lit: a
//! compositor that is not drawing (screen off, lid closed) throttles every
//! client to its fallback timer, about once a second on niri.
//!
//! Environment:
//! - `PROTO_SECONDS`: length of the whole run (default 11 s);
//! - `PROTO_WINDOWED`: stay windowed instead of going fullscreen;
//! - `PROTO_VIDEO_ABOVE`: stack the video above GPUI's surface, hiding the
//!   overlay, to see whether the compositor then scans it out directly
//!   (presentation flag 0x8, zero copy).

mod video;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use gpui::{
    App, Bounds, Context, Div, FontWeight, SharedString, Stateful, Window,
    WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowOptions, div, prelude::*,
    px, rgb, rgba, size,
};
use gpui_platform::application;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Static,
    Animated,
    Page,
    Done,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Static => "stream-static",
            Phase::Animated => "stream-animated",
            Phase::Page => "app-page",
            Phase::Done => "done",
        }
    }
}

#[derive(Default, Clone)]
struct Snapshot {
    fps: f64,
    p50: f64,
    p99: f64,
    max: f64,
    gaps: u64,
    discarded: u64,
    ui_fps: f64,
    device: String,
    extent: (u32, u32),
}

struct Host {
    name: &'static str,
    status: &'static str,
    rtt: &'static str,
    online: bool,
}

const HOSTS: [Host; 2] = [
    Host {
        name: "客厅 PS5",
        status: "在线 · 待机",
        rtt: "38 ms",
        online: true,
    },
    Host {
        name: "书房 PS5",
        status: "离线",
        rtt: "—",
        online: false,
    },
];

struct Proto {
    shared: Arc<video::Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    start: Instant,
    scale: f32,
    phase: Phase,
    marks: Vec<(Phase, u64)>,
    renders: Vec<u64>,
    show_stats: bool,
    selected: usize,
    snapshot: Snapshot,
    last_snapshot: Instant,
}

fn now_ns(clock: u32) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(clock as libc::clockid_t, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i]
}

struct Span {
    frames: usize,
    seconds: f64,
    intervals: Vec<f64>,
    /// Refreshes that showed the same video frame again.
    gaps: u64,
    /// Video frames submitted but never shown.
    dropped: u64,
    flags: u32,
    refresh_ms: f64,
}

/// Presentation statistics for frames shown in [from, to).
fn summarize(presented: &[video::Presented], from: u64, to: u64) -> Span {
    let to = to.max(from + 1);
    let shown: Vec<_> = presented
        .iter()
        .filter(|p| p.time_ns >= from && p.time_ns < to)
        .collect();
    let mut intervals = Vec::new();
    let mut gaps = 0;
    let mut dropped = 0;
    let mut flags = 0;
    for w in shown.windows(2) {
        intervals.push((w[1].time_ns - w[0].time_ns) as f64 / 1e6);
        gaps += w[1].msc.saturating_sub(w[0].msc + 1);
        dropped += w[1].frame.saturating_sub(w[0].frame + 1);
    }
    for p in &shown {
        flags |= p.flags;
    }
    intervals.sort_by(f64::total_cmp);
    Span {
        frames: shown.len(),
        seconds: (to - from) as f64 / 1e9,
        intervals,
        gaps,
        dropped,
        flags,
        refresh_ms: shown
            .last()
            .map(|p| p.refresh_ns as f64 / 1e6)
            .unwrap_or(0.0),
    }
}

/// Peak and current resident memory from /proc, in MiB.
fn memory() -> (u64, u64) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .map_or(0, |kb| kb / 1024)
    };
    (field("VmHWM:"), field("VmRSS:"))
}

impl Proto {
    fn clock(&self) -> u32 {
        match self.shared.stats.lock().unwrap().clock_id {
            0 => libc::CLOCK_MONOTONIC as u32,
            c => c,
        }
    }

    fn tick(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        let total = std::env::var("PROTO_SECONDS")
            .ok()
            .and_then(|s| s.parse::<f32>().ok())
            .unwrap_or(11.0);
        let t = self.start.elapsed().as_secs_f32() / total * 11.0;
        let next = if t < 4.0 {
            Phase::Static
        } else if t < 8.0 {
            Phase::Animated
        } else if t < 11.0 {
            Phase::Page
        } else {
            Phase::Done
        };
        if next != self.phase {
            self.phase = next;
            self.marks.push((next, now_ns(self.clock())));
            println!(
                "PHASE {} t={:.2}",
                next.name(),
                self.start.elapsed().as_secs_f32()
            );
            cx.notify();
        }
        if self.phase == Phase::Done {
            self.finish(cx);
            return false;
        }
        if self.last_snapshot.elapsed() >= Duration::from_millis(500) {
            self.last_snapshot = Instant::now();
            self.snapshot = self.live();
            cx.notify();
        }
        true
    }

    /// The last second, for the overlay.
    fn live(&self) -> Snapshot {
        let now = now_ns(self.clock());
        let from = now.saturating_sub(1_000_000_000);
        let stats = self.shared.stats.lock().unwrap();
        let w = summarize(&stats.presented, from, now);
        let ui = self.renders.iter().filter(|&&r| r >= from).count();
        Snapshot {
            fps: w.frames as f64 / w.seconds,
            p50: percentile(&w.intervals, 0.5),
            p99: percentile(&w.intervals, 0.99),
            max: w.intervals.last().copied().unwrap_or(0.0),
            gaps: w.gaps,
            discarded: stats.discarded,
            ui_fps: ui as f64,
            device: stats.device.clone(),
            extent: stats.extent,
        }
    }

    fn stop_video(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !self.shared.stats.lock().unwrap().done && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if self.shared.stats.lock().unwrap().done {
            if let Some(t) = self.thread.take() {
                t.join().ok();
            }
        } else {
            println!("WARN video thread did not stop");
        }
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        self.stop_video();
        let stats = self.shared.stats.lock().unwrap();
        println!(
            "REPORT device={:?} format={:?} extent={:?} swapchains={} submitted={} presented={} discarded={} scale={}",
            stats.device,
            stats.format,
            stats.extent,
            stats.swapchains,
            stats.submitted,
            stats.presented.len(),
            stats.discarded,
            self.scale,
        );
        if let Some(e) = &stats.error {
            println!("ERROR {e}");
        }
        for pair in self.marks.windows(2) {
            let (phase, from) = pair[0];
            let (_, to) = pair[1];
            // Skip the first half second of each phase: the switch itself.
            let from = from + 500_000_000;
            let w = summarize(&stats.presented, from, to);
            let ui = self
                .renders
                .iter()
                .filter(|&&r| r >= from && r < to)
                .count();
            println!(
                "{:<16} video {:6.2} fps  interval p50 {:6.2} p99 {:6.2} max {:6.2} ms  repeated {:3}  dropped {:3}  flags {:#x}  refresh {:.3} ms  UI {:6.1}/s",
                phase.name(),
                w.frames as f64 / w.seconds,
                percentile(&w.intervals, 0.5),
                percentile(&w.intervals, 0.99),
                w.intervals.last().copied().unwrap_or(0.0),
                w.gaps,
                w.dropped,
                w.flags,
                w.refresh_ms,
                ui as f64 / w.seconds,
            );
        }
        drop(stats);
        let (peak, now) = memory();
        println!("MEMORY peak {peak} MiB, now {now} MiB");
        cx.quit();
    }

    fn stream(&self, cx: &Context<Self>) -> impl IntoElement {
        let s = &self.snapshot;
        let t = self.start.elapsed().as_secs_f32();
        let animated = self.phase == Phase::Animated;
        div()
            .size_full()
            .relative()
            .text_color(rgb(0xffffff))
            .text_sm()
            .when(self.show_stats, |d| {
                d.child(
                    div()
                        .absolute()
                        .top_4()
                        .left_4()
                        .p_3()
                        .rounded_lg()
                        .bg(rgba(0x0c1014b8))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .child("客厅 PS5 · 串流中"),
                        )
                        .child(format!(
                            "视频 {:.1} fps · 帧间隔 p50 {:.2} / p99 {:.2} / 最大 {:.2} ms",
                            s.fps, s.p50, s.p99, s.max
                        ))
                        .child(format!(
                            "近 1 秒跳过的刷新 {} 次 · 丢弃 {} 帧",
                            s.gaps, s.discarded
                        ))
                        .child(format!("界面重绘 {:.0} 次/秒", s.ui_fps))
                        .child(format!("{} · {}×{}", s.device, s.extent.0, s.extent.1))
                        .child(
                            div()
                                .text_color(rgb(0x9aa4b2))
                                .child("RTT 38 ms · 码率 15.2 Mbps · 丢包 0.3%（模拟数据）"),
                        ),
                )
            })
            .when(animated, |d| {
                let phase = (t * 1.3).sin() * 0.5 + 0.5;
                d.child(
                    div()
                        .absolute()
                        .top_4()
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .w(px(360.))
                                .p_3()
                                .rounded_lg()
                                .bg(rgba(0x3a2a0ad0))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child("网络波动，正在恢复画面…")
                                .child(
                                    div()
                                        .h(px(6.))
                                        .w_full()
                                        .rounded_full()
                                        .bg(rgba(0xffffff30))
                                        .child(
                                            div()
                                                .h_full()
                                                .w(px(336. * phase))
                                                .rounded_full()
                                                .bg(rgb(0xf5b942)),
                                        ),
                                ),
                        ),
                )
            })
            .child(
                div()
                    .absolute()
                    .bottom_6()
                    .left_0()
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .p_2()
                            .rounded_lg()
                            .bg(rgba(0x0c1014b8))
                            .child(button(
                                "stats",
                                if self.show_stats {
                                    "隐藏统计"
                                } else {
                                    "显示统计"
                                },
                                false,
                                cx,
                                |this| this.show_stats = !this.show_stats,
                            ))
                            .child(button("quality", "画质：自动", false, cx, |_| {}))
                            .child(button("interp", "补帧：自动", false, cx, |_| {}))
                            .child(button("leave", "断开", true, cx, |_| {})),
                    ),
            )
    }

    fn page(&self, cx: &Context<Self>) -> impl IntoElement {
        let host = &HOSTS[self.selected];
        div()
            .size_full()
            .flex()
            .bg(rgb(0x15191e))
            .text_color(rgb(0xe6e9ee))
            .text_sm()
            .child(
                div()
                    .w(px(300.))
                    .h_full()
                    .bg(rgb(0x1b2027))
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            .mb_2()
                            .child("主机"),
                    )
                    .children(HOSTS.iter().enumerate().map(|(i, h)| {
                        let selected = i == self.selected;
                        div()
                            .id(("host", i))
                            .p_3()
                            .rounded_md()
                            .when(selected, |d| d.bg(rgb(0x26303c)))
                            .hover(|s| s.bg(rgb(0x222a33)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected = i;
                                cx.notify();
                            }))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(h.name))
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .text_color(rgb(0x9aa4b2))
                                    .child(div().size(px(8.)).mt(px(5.)).rounded_full().bg(
                                        if h.online {
                                            rgb(0x3ccf7a)
                                        } else {
                                            rgb(0x6b7480)
                                        },
                                    ))
                                    .child(h.status)
                                    .child(h.rtt),
                            )
                    }))
                    .child(div().p_3().text_color(rgb(0x8ab4ff)).child("+ 添加主机")),
            )
            .child(
                div()
                    .flex_1()
                    .p_8()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .text_2xl()
                            .font_weight(FontWeight::BOLD)
                            .child(host.name),
                    )
                    .child(div().text_color(rgb(0x9aa4b2)).child(host.status))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(button("connect", "连接", true, cx, |_| {}))
                            .child(button("wake", "唤醒", false, cx, |_| {})),
                    )
                    .child(
                        div()
                            .mt_4()
                            .w(px(520.))
                            .rounded_lg()
                            .bg(rgb(0x1b2027))
                            .flex()
                            .flex_col()
                            .children(
                                [
                                    ("分辨率", "1080p · 60 fps"),
                                    ("补帧", "自动（倍帧 + 丢帧补偿）"),
                                    ("网络", "Tailscale · 直连 · 38 ms"),
                                    ("中继", "国内 Peer Relay（备用）"),
                                ]
                                .into_iter()
                                .map(|(k, v)| {
                                    div()
                                        .px_4()
                                        .py_3()
                                        .flex()
                                        .justify_between()
                                        .border_b_1()
                                        .border_color(rgb(0x262d36))
                                        .child(k)
                                        .child(div().text_color(rgb(0x9aa4b2)).child(v))
                                }),
                            ),
                    ),
            )
    }
}

fn button(
    id: &'static str,
    label: impl Into<SharedString>,
    primary: bool,
    cx: &Context<Proto>,
    on_click: impl Fn(&mut Proto) + 'static,
) -> Stateful<Div> {
    let (bg, hover) = if primary {
        (rgb(0x2f6fed), rgb(0x4580f5))
    } else {
        (rgba(0xffffff1f), rgba(0xffffff38))
    };
    div()
        .id(id)
        .px_4()
        .py_2()
        .rounded_md()
        .bg(bg)
        .hover(move |s| s.bg(hover))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| {
            on_click(this);
            cx.notify();
        }))
        .child(label.into())
}

impl Render for Proto {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.renders.push(now_ns(self.clock()));
        let vs = window.viewport_size();
        self.scale = window.scale_factor();
        let want = Some((
            f32::from(vs.width).round() as u32,
            f32::from(vs.height).round() as u32,
            self.scale,
        ));
        {
            let mut size = self.shared.size.lock().unwrap();
            if *size != want {
                *size = want;
            }
        }
        if self.phase == Phase::Animated {
            window.request_animation_frame();
        }
        match self.phase {
            Phase::Page => self.page(cx).into_any_element(),
            _ => self.stream(cx).into_any_element(),
        }
    }
}

fn main() {
    env_logger::init();
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1280.), px(720.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_background: WindowBackgroundAppearance::Transparent,
                window_decorations: Some(WindowDecorations::Server),
                app_id: Some("ps-gpui-proto".into()),
                ..Default::default()
            },
            |window, cx| {
                let handles = {
                    let wh = window.window_handle().expect("window handle");
                    let dh = window.display_handle().expect("display handle");
                    match (wh.as_raw(), dh.as_raw()) {
                        (RawWindowHandle::Wayland(w), RawDisplayHandle::Wayland(d)) => {
                            video::Handles {
                                display: d.display.as_ptr(),
                                surface: w.surface.as_ptr(),
                                above: std::env::var_os("PROTO_VIDEO_ABOVE").is_some(),
                            }
                        }
                        _ => panic!("needs a Wayland session"),
                    }
                };
                let shared = Arc::new(video::Shared::default());
                let thread = video::spawn(handles, shared.clone());
                let closing = shared.clone();
                window.on_window_should_close(cx, move |_, _| {
                    closing.stop.store(true, Ordering::Release);
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !closing.stats.lock().unwrap().done && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    true
                });
                if std::env::var_os("PROTO_WINDOWED").is_none() {
                    window.toggle_fullscreen();
                }
                let view = cx.new(|_| Proto {
                    shared,
                    thread: Some(thread),
                    start: Instant::now(),
                    scale: 1.0,
                    phase: Phase::Static,
                    marks: vec![(Phase::Static, now_ns(libc::CLOCK_MONOTONIC as u32))],
                    renders: Vec::new(),
                    show_stats: true,
                    selected: 0,
                    snapshot: Snapshot::default(),
                    last_snapshot: Instant::now(),
                });
                println!("PHASE {} t=0.00", Phase::Static.name());
                let weak = view.downgrade();
                window
                    .spawn(cx, async move |cx| {
                        loop {
                            cx.background_executor()
                                .timer(Duration::from_millis(50))
                                .await;
                            let keep = weak
                                .update_in(cx, |view, window, cx| view.tick(window, cx))
                                .unwrap_or(false);
                            if !keep {
                                break;
                            }
                        }
                    })
                    .detach();
                view
            },
        )
        .unwrap();
        cx.activate(true);
    });
}
