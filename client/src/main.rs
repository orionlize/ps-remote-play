// SPDX-License-Identifier: AGPL-3.0-only
//! The Linux client's app pages (hosts, pairing, settings, diagnostics) in
//! GPUI. The stream itself is not drawn here: video goes on a Wayland
//! subsurface and its overlay is egui in our own Vulkan pipeline
//! (docs/requirements.md 5.4). With the home gateway connected, consoles
//! are paired, found, woken and streamed through it; without one, straight
//! from this computer on the home network.

mod app;
mod assets;
mod backend;
mod model;
mod pages;
mod stream;
mod theme;
mod ui;

#[cfg(test)]
mod tests;

use gpui::{
    AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions, px,
    size,
};
use gpui_component::Root;

/// The app's name where space is short (sidebar, gateway page).
pub const APP_NAME: &str = "Tether";
/// The full name: title bar, 关于, diagnostic bundles. "for PS5" says what
/// it's for without making Sony's mark part of the name.
pub const APP_FULL_NAME: &str = "Tether for PS5";
pub const VERSION: &str = env!("CLIENT_VERSION");
pub const COMMIT: &str = env!("CLIENT_GIT_COMMIT");
pub const COMMIT_DATE: &str = env!("CLIENT_GIT_DATE");

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{}", model::USAGE);
        return;
    }
    let args = match model::Args::parse(args.into_iter()) {
        Ok(a) => a,
        Err(e) => {
            eprint!("{e}\n\n{}", model::USAGE);
            std::process::exit(2);
        }
    };

    gpui_platform::application()
        .with_assets(assets::Assets)
        .run(move |cx| {
            gpui_component::init(cx);
            theme::apply(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let fullscreen = args.fullscreen;
            let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
            let options = WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some(APP_FULL_NAME.into()),
                    ..Default::default()
                }),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(900.), px(600.))),
                window_decorations: Some(WindowDecorations::Server),
                app_id: Some("tether".into()),
                ..Default::default()
            };
            cx.open_window(options, move |window, cx| {
                if fullscreen {
                    window.toggle_fullscreen();
                }
                let backend = std::sync::Arc::new(backend::Local::new());
                let view = cx.new(|cx| app::AppView::new(backend, args, window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            })
            .expect("open the window");
            cx.activate(true);
        });
}
