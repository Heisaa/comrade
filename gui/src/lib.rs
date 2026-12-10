//! comrade in a desktop window, on GPUI (Zed's UI framework) and
//! gpui-component. The core runs on a tokio runtime of its own (`backend`);
//! the window draws what it sends (`model`, `window`) and sends it commands.

mod backend;
mod images;
mod keys;
mod model;
mod text;
mod window;

use std::process::ExitCode;

use gpui::{App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};
use gpui_component::Root;
use gpui_component::theme::{Theme, ThemeMode};

pub use backend::{OFFLINE_GRAPH, Source};

use crate::model::colors;
use crate::window::{Comrade, Fonts, color};

/// Open the window on `source` and run until it's closed.
pub fn run(source: Source) -> ExitCode {
    // Before any other thread starts.
    model::set_local_offset();
    if matches!(source, Source::Account)
        && let Err(e) = init_logging()
    {
        eprintln!("comrade-gui: {e}");
        return ExitCode::FAILURE;
    }
    let backend = match backend::Backend::new() {
        Ok(backend) => backend,
        Err(e) => {
            eprintln!("comrade-gui: {e}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = backend.handle();
    let fonts = Fonts::from_fontconfig();
    gpui_platform::application()
        .with_assets(gpui_kit_assets::Assets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            theme(&fonts, cx);
            let bounds = Bounds::centered(None, size(px(1280.0), px(800.0)), cx);
            let opened = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("comrade".into()),
                        ..Default::default()
                    }),
                    app_id: Some("comrade".into()),
                    ..Default::default()
                },
                move |window, cx| {
                    let view = cx.new(|cx| Comrade::new(source, runtime, fonts, window, cx));
                    cx.new(|cx| Root::new(view, window, cx))
                },
            );
            cx.spawn(async move |cx| {
                if let Err(e) = opened.await {
                    eprintln!("comrade-gui: couldn't open a window: {e:#}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            cx.on_window_closed(|cx, _| cx.quit()).detach();
        });
    drop(backend);
    ExitCode::SUCCESS
}

/// gpui-component's dark theme in comrade's colours and the desktop's
/// fonts, for its widgets (the compose box, buttons, the scroll bar).
fn theme(fonts: &Fonts, cx: &mut App) {
    Theme::change(ThemeMode::Dark, None, cx);
    let fonts = fonts.clone();
    Theme::update(cx, move |theme| {
        theme.font_family = fonts.sans;
        theme.mono_font_family = fonts.mono;
        theme.font_size = px(14.0);
        theme.radius = px(8.0);
        theme.colors.background = color(colors::BACKGROUND);
        theme.colors.foreground = color(colors::TEXT);
        theme.colors.muted_foreground = color(colors::DIM);
        theme.colors.border = color(colors::BORDER);
        theme.colors.input = color(colors::BORDER);
        theme.colors.ring = color(colors::BORDER);
        theme.colors.caret = color(colors::TEXT);
        theme.colors.selection = color(colors::ACCENT).opacity(0.3);
        // A thin thumb that shows itself only faintly.
        theme.colors.scrollbar = color(colors::BACKGROUND).opacity(0.0);
        theme.colors.scrollbar_thumb = color(colors::TEXT).opacity(0.12);
        theme.colors.scrollbar_thumb_hover = color(colors::TEXT).opacity(0.22);
        // The chat list's menu.
        theme.colors.popover = color(colors::SURFACE);
        theme.colors.popover_foreground = color(colors::TEXT);
        // Its item under the pointer: a little lighter than the menu.
        theme.colors.accent = color(colors::TEXT).opacity(0.08);
        theme.colors.accent_foreground = color(colors::TEXT);
        // The jump-to-newest button.
        theme.colors.secondary = color(colors::SURFACE);
        theme.colors.secondary_hover = color(colors::SELECTED);
        theme.colors.secondary_active = color(colors::SELECTED);
        theme.colors.secondary_foreground = color(colors::TEXT);
    });
}

/// Log to `~/.local/state/comrade/comrade.log`, as the terminal client
/// does. `COMRADE_LOG=debug` for more.
fn init_logging() -> comrade_core::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    use tracing_subscriber::EnvFilter;
    let paths = comrade_core::paths::Paths::from_env()?;
    paths.create_dirs()?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(paths.log_file())?;
    let filter = EnvFilter::try_from_env("COMRADE_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file))
        .try_init();
    Ok(())
}
