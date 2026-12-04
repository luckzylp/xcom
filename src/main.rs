//! XCOM 串口调试助手 — a cross-platform serial port assistant.
//!
//! A Rust + egui reimplementation of the ALIENTEK ATK-XCOM tool, with no
//! advertising and with an adaptive character-encoding detector.

// Do not open a console window alongside the GUI on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod encoding;
mod engine;
mod fonts;
mod hex;
mod highlight;
mod i18n;
mod logfile;
mod logstore;
mod multi;
mod protocol;
mod serial;
mod settings;
mod theme;
mod ui;

fn main() -> eframe::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let started = std::time::Instant::now();

    // The window title is set before the app is constructed, so the language
    // has to be resolved here rather than in `XcomApp::new`.
    let settings = settings::Settings::load();
    i18n::set_lang(settings.lang.unwrap_or_else(i18n::system_lang));
    log::info!(
        "界面语言 {:?}，窗口标题: {}",
        i18n::lang(),
        i18n::window_title()
    );

    // Alpha is what makes the rounded corners possible: the pixels we never
    // paint stay see-through.  Only needed where we supply the frame ourselves.
    let transparent = ui::window::PAINTS_OWN_BACKGROUND;
    let startup_fonts = settings.fonts.clone();

    // Mesa implements vsync on Wayland by waiting for the compositor's frame
    // callback at the end of `eglSwapBuffers`.  A minimized window receives no
    // frame callbacks, so that wait never returns and the whole event loop -
    // and with it the window - is frozen until the window comes back.  The
    // send engine keeps its timers on its own thread either way; this is about
    // the window staying responsive and draining what the engine reports.
    // Without vsync the swap no longer waits for the compositor; a composited
    // Wayland session cannot tear, and repaints still follow the frame times
    // the app asks for.
    let vsync = !wayland_session();

    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 780.0])
            .with_min_inner_size([880.0, 540.0])
            .with_transparent(transparent)
            // A stable app id lets the compositor associate the window with its
            // desktop entry (and therefore its icon).
            .with_app_id("xcom")
            .with_title(i18n::window_title()),
        glow_options: eframe::egui_glow::GlowConfiguration {
            vsync,
            ..Default::default()
        },
        ..Default::default()
    };
    log::info!("垂直同步: {vsync}");

    eframe::run_native(
        &i18n::window_title(),
        native_options,
        Box::new(|cc| {
            // Fonts must be installed before the first frame is laid out.
            match fonts::install(&cc.egui_ctx, &startup_fonts) {
                fonts::FontStatus::Loaded(family) => log::info!("已加载中文字体: {family}"),
                fonts::FontStatus::Missing => {
                    log::warn!("未找到中文字体，界面中文可能显示为方块")
                }
            }
            fonts::apply_text_sizes(&cc.egui_ctx, &startup_fonts);
            let app = app::XcomApp::new(cc);
            log::info!("启动完成用时 {:?}", started.elapsed());
            Ok(Box::new(app))
        }),
    )
}

/// Whether this process will talk to a Wayland compositor rather than X11.
///
/// winit prefers Wayland whenever the session provides it, and
/// `WINIT_UNIX_BACKEND` is the only way to force X11, so the vsync choice has
/// to mirror that decision rather than just check for a Wayland session.
fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
        && std::env::var("WINIT_UNIX_BACKEND").map_or(true, |backend| backend != "x11")
}
