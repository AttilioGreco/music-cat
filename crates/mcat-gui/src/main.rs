mod app;
mod mpd;
mod screenshot;
mod theme;

use eframe::egui;

fn main() -> eframe::Result {
    eframe::run_native(
        "music-cat",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size(theme::WINDOW_SIZE)
                .with_min_inner_size(theme::MIN_WINDOW_SIZE),
            ..Default::default()
        },
        Box::new(|cc| {
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(app::App::new(&cc.egui_ctx)?))
        }),
    )
}
