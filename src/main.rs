//! mc-manager: Minecraft server & mod manager.
//!
//! Entry point: initializes logging (console + `data/logs/app.log`),
//! creates the data directory layout, starts the tokio runtime and
//! launches the eframe/egui application.

// Release builds on Windows are GUI apps: no console window next to the
// main window. Debug builds keep the console for log output.
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod app;
mod christmas;
mod theme;
mod ui;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use eframe::egui::viewport::IconData;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The application icon, embedded at compile time. Used whenever no
/// `icon.png` is shipped next to the executable (always, in dev builds).
const EMBEDDED_ICON_PNG: &[u8] = include_bytes!("../assets/icon/icon.png");

/// Subdirectories created under the data directory at startup.
const DATA_SUBDIRS: [&str; 9] = [
    "libraries",
    "assets",
    "natives",
    "java",
    "servers",
    "installations",
    "backups",
    "logs",
    "mojang-cache",
];

fn main() -> anyhow::Result<()> {
    let data_dir = ensure_data_dir()?;
    init_logging(&data_dir)?;
    tracing::info!(data_dir = %data_dir.display(), "data directory ready");

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let handle = runtime.handle().clone();

    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([1280.0, 800.0])
        .with_title("Minecraft Manager");
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let result = eframe::run_native(
        "mc-manager",
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(move |cc| {
            Ok(Box::new(app::AppState::new(
                cc,
                data_dir.clone(),
                handle.clone(),
            )))
        }),
    );
    result.map_err(|err| anyhow::anyhow!("eframe: {err}"))?;

    // Shut the runtime down gracefully after the window closed.
    runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    Ok(())
}

/// Initialize the global tracing subscriber: a console layer plus a
/// file layer writing to `data/logs/app.log`.
///
/// The file is a single per-installation log (no date suffix) so the
/// path shown on the Settings tab is always exact; "Clear logs"
/// truncates it. The log level comes from the `MC_LOG` environment
/// variable (e.g. `MC_LOG=debug`), falling back to `RUST_LOG` and then
/// to `info`. All network calls are logged at `debug`, state mutations
/// at `info` and every failure at `error` with context (see the
/// `fail`/`tracing::error!` sites across the app and the lib clients).
fn init_logging(data_dir: &Path) -> anyhow::Result<()> {
    let filter = std::env::var("MC_LOG")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .and_then(|v| tracing_subscriber::EnvFilter::try_new(v.trim()).ok())
        .or_else(|| {
            std::env::var("RUST_LOG")
                .ok()
                .and_then(|v| tracing_subscriber::EnvFilter::try_new(&v).ok())
        })
        .unwrap_or_else(|| tracing_subscriber::EnvFilter::new("info"));

    let log_dir = data_dir.join("logs");
    std::fs::create_dir_all(&log_dir)
        .with_context(|| format!("failed to create log directory {}", log_dir.display()))?;
    let file_appender = tracing_appender::rolling::never(&log_dir, "app.log");

    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stdout)
                .with_target(false),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(file_appender)
                .with_target(false),
        )
        .init();
    Ok(())
}

/// Load the window/taskbar icon.
///
/// Prefers an `icon.png` sitting next to the executable so a packaged
/// release artifact can swap the icon without rebuilding; falls back to
/// the copy embedded into the binary at compile time. Decoding failures
/// are logged and result in no custom icon (egui's default is used).
fn window_icon() -> Option<IconData> {
    let exe_icon = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("icon.png")))
        .filter(|path| path.is_file())
        .and_then(|path| std::fs::read(&path).ok())
        .filter(|bytes| !bytes.is_empty());

    let (bytes, source) = match exe_icon {
        Some(bytes) => (bytes, "next to the executable"),
        None => (EMBEDDED_ICON_PNG.to_vec(), "embedded"),
    };

    decode_icon_png(&bytes).map(|(width, height, rgba)| {
        tracing::info!(source, width, height, "window icon loaded");
        IconData {
            rgba,
            width,
            height,
        }
    })
}

/// Decode a PNG into RGBA8 pixel data for use as a window icon.
///
/// Any 8-bit color type (RGB, RGBA, gray, gray+alpha) is accepted; the
/// result is always normalized to RGBA so `egui::IconData` is happy.
fn decode_icon_png(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    use std::io::Cursor;

    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;

    let size = reader.output_buffer_size()?;
    let mut buf = vec![0u8; size];
    let info = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..info.buffer_size()];

    let rgba = match info.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => {
            let (pixels, tail) = data.as_chunks::<3>();
            if !tail.is_empty() {
                return None;
            }
            let mut out = Vec::with_capacity(data.len() + data.len() / 3);
            for px in pixels {
                out.extend_from_slice(px);
                out.push(255);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(data.len() * 4);
            for &g in data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let (pixels, tail) = data.as_chunks::<2>();
            if !tail.is_empty() {
                return None;
            }
            let mut out = Vec::with_capacity(data.len() * 2);
            for px in pixels {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        other => {
            tracing::warn!(?other, "unsupported icon PNG color type");
            return None;
        }
    };

    Some((info.width, info.height, rgba))
}

/// Locate (and create) the application data directory, including all
/// expected subdirectories.
///
/// On Windows this is `%LOCALAPPDATA%\MCManager`; elsewhere it follows
/// the platform data directory (e.g. `~/.local/share/MCManager`).
fn ensure_data_dir() -> anyhow::Result<PathBuf> {
    let base = dirs::data_local_dir()
        .ok_or_else(|| anyhow::anyhow!("could not determine the local data directory"))?
        .join("MCManager");
    std::fs::create_dir_all(&base)
        .with_context(|| format!("failed to create data directory {}", base.display()))?;
    for sub in DATA_SUBDIRS {
        let dir = base.join(sub);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create data subdirectory {}", dir.display()))?;
    }
    Ok(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The embedded fallback icon must always decode: it is the last
    /// line of defence for the window/taskbar icon.
    #[test]
    fn embedded_icon_decodes_to_rgba() {
        let (width, height, rgba) =
            decode_icon_png(EMBEDDED_ICON_PNG).expect("embedded icon.png decodes");
        assert_eq!((width, height), (256, 256));
        assert_eq!(rgba.len(), 256 * 256 * 4);
    }

    /// `window_icon` must return an icon even when no `icon.png` is
    /// shipped next to the (test) executable — i.e. the embedded
    /// fallback path works.
    #[test]
    fn window_icon_loads() {
        let icon = window_icon().expect("window icon loads");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }
}
