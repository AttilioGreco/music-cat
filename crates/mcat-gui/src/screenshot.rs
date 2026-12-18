use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use eframe::egui;

pub struct Screenshot {
    path: PathBuf,
    deadline: Instant,
    loaded_since: Option<Instant>,
}

impl Screenshot {
    pub fn from_env() -> Option<Self> {
        Some(Self {
            path: std::env::var_os("MCAT_GUI_SCREENSHOT")?.into(),
            deadline: Instant::now() + Duration::from_secs(8),
            loaded_since: None,
        })
    }

    pub fn ready(&mut self, ctx: &egui::Context, connected_and_loaded: bool) -> bool {
        let now = Instant::now();
        let remaining = self.deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return true;
        }
        let wait = if connected_and_loaded {
            let loaded_since = self.loaded_since.get_or_insert(now);
            Duration::from_millis(220).saturating_sub(now.duration_since(*loaded_since))
        } else {
            self.loaded_since = None;
            remaining
        };
        if wait.is_zero() {
            return true;
        }
        ctx.request_repaint_after(wait.min(remaining));
        false
    }

    pub fn capture(self, ctx: &egui::Context) {
        let close_ctx = ctx.clone();
        ctx.request_screenshot(move |shot| {
            if let Err(error) = image::save_buffer_with_format(
                &self.path,
                shot.as_raw(),
                shot.width() as u32,
                shot.height() as u32,
                image::ColorType::Rgba8,
                image::ImageFormat::Png,
            ) {
                eprintln!("Could not save screenshot {}: {error}", self.path.display());
            }
            close_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        });
    }
}
