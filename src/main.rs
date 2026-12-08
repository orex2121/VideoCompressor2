#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod compressor;

use eframe::egui;

fn main() -> eframe::Result {
    let icon = image::load_from_memory(include_bytes!("../assets/camera.ico"))
        .ok()
        .map(|image| {
            let image = image.into_rgba8();
            let (width, height) = image.dimensions();
            egui::IconData {
                rgba: image.into_raw(),
                width,
                height,
            }
        });

    // Reopen where the user left off: config.json remembers the window's outer
    // position and inner size from the last close; a first run centers the default.
    let remembered = app::saved_window();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("StableDif Video Compressor")
        // Keep the native minimum small enough to fit a high-DPI secondary monitor.
        // The root scroll area handles the full editor canvas on smaller windows.
        .with_min_inner_size(app::MIN_INNER_SIZE)
        .with_icon(icon.unwrap_or_default());
    let centered = match remembered {
        Some([x, y, w, h]) => {
            viewport = viewport.with_position([x, y]).with_inner_size([w, h]);
            false
        }
        None => {
            viewport = viewport.with_inner_size([1180.0, 720.0]);
            true
        }
    };

    let options = eframe::NativeOptions {
        viewport,
        centered,
        ..Default::default()
    };

    eframe::run_native(
        "StableDif Video Compressor",
        options,
        Box::new(|cc| Ok(Box::new(app::VideoCompressorApp::new(cc)))),
    )
}
