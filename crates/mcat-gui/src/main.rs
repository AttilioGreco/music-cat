// A release build must not open a terminal window next to the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod mpd;
mod screenshot;
mod service;
mod theme;

use eframe::egui;

fn main() -> eframe::Result {
    eframe::run_native(
        "music-cat",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size(theme::WINDOW_SIZE)
                .with_min_inner_size(theme::MIN_WINDOW_SIZE)
                // Wayland finds the icon through the desktop file with this name.
                .with_app_id("mcat-gui")
                .with_icon(
                    eframe::icon_data::from_png_bytes(include_bytes!("../icons/128x128@2x.png"))
                        .expect("bundled icon is a valid PNG"),
                ),
            ..Default::default()
        },
        Box::new(|cc| {
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(app::App::new(&cc.egui_ctx)?))
        }),
    )
}
