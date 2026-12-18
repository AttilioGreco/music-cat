use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use eframe::egui;

pub struct Screenshot {
    path: PathBuf,
    deadline: Instant,
    frames: u8,
}

impl Screenshot {
    pub fn from_env() -> Option<Self> {
        Some(Self {
            path: std::env::var_os("MCAT_GUI_SCREENSHOT")?.into(),
            deadline: Instant::now() + Duration::from_secs(3),
            frames: 0,
        })
    }

    pub fn ready(&mut self, ctx: &egui::Context, connected_and_loaded: bool) -> bool {
        self.frames = self.frames.saturating_add(1);
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || (connected_and_loaded && self.frames >= 3) {
            return true;
        }
        ctx.request_repaint_after(if connected_and_loaded {
            Duration::ZERO
        } else {
            remaining
        });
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
