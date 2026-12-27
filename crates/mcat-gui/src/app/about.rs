use std::{
    fmt::Write as _,
    path::Path,
    sync::mpsc::{Receiver, TryRecvError},
};

use eframe::egui::{self, Align, Layout, RichText};

use super::App;
use crate::{
    mpd::DaemonInfo,
    service::{self, Installed},
    theme,
};

pub(super) struct About {
    pending: Option<Receiver<Option<Installed>>>,
    installed: Option<Installed>,
}

impl About {
    pub(super) fn loaded(&self) -> bool {
        self.pending.is_none()
    }

    fn poll(&mut self) {
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(installed) => {
                    self.installed = installed;
                    self.pending = None;
                }
                Err(TryRecvError::Disconnected) => self.pending = None,
                Err(TryRecvError::Empty) => {}
            }
        }
    }
}

impl App {
    pub(super) fn open_about(&mut self, ctx: &egui::Context) {
        self.about = Some(About {
            pending: service::spawn(ctx, service::installed).ok(),
            installed: None,
        });
    }

    pub(super) fn about_dialog(&mut self, ctx: &egui::Context) {
        let Some(about) = &mut self.about else {
            return;
        };
        about.poll();
        let details = Details::new(
            self.model.connected,
            self.model.daemon.as_ref(),
            &self.mpd.address,
            about.installed.as_ref(),
        );
        let modal = egui::Modal::new(egui::Id::unique("about-dialog"))
            .frame(theme::dialog_frame(&ctx.global_style()));
        let response = modal.show(ctx, |ui| {
            ui.set_width(theme::ABOUT_WIDTH);
            ui.label(theme::bold("About").size(theme::DIALOG_TITLE_SIZE));
            egui::ScrollArea::vertical()
                .max_height(theme::ABOUT_CONTENT_HEIGHT)
                .show(ui, |ui| {
                    egui::Grid::new("about-details")
                        .num_columns(2)
                        .min_col_width(0.0)
                        .max_col_width(theme::ABOUT_WIDTH - theme::ABOUT_LABEL_WIDTH)
                        .show(ui, |ui| {
                            for (label, value) in &details.rows {
                                ui.label(RichText::new(*label).color(theme::secondary()));
                                ui.add(egui::Label::new(value).wrap().selectable(true));
                                ui.end_row();
                            }
                        });
                    for warning in &details.warnings {
                        ui.add(egui::Label::new(*warning).wrap().selectable(true));
                    }
                });
            // A fixed height: the dialog would otherwise keep the space of its taller first frame.
            let row = egui::vec2(ui.available_width(), theme::CONTROL_SIZE);
            ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
                let close = ui.button("Close").clicked();
                if ui.button("Copy").clicked() {
                    ctx.copy_text(details.copy_text());
                }
                close
            })
            .inner
        });
        if response.inner || response.should_close() {
            self.about = None;
        }
    }
}

struct Details {
    rows: Vec<(&'static str, String)>,
    warnings: Vec<&'static str>,
}

impl Details {
    fn new(
        connected: bool,
        daemon: Option<&DaemonInfo>,
        address: &str,
        installed: Option<&Installed>,
    ) -> Self {
        let version = match daemon {
            Some(d) if d.commit.is_empty() => format!("{} (built {})", d.version, d.built),
            Some(d) => format!("{} ({}, built {})", d.version, d.commit, d.built),
            None if connected => "Another MPD server, or an older music-cat".into(),
            None => "Not connected".into(),
        };
        let mut rows = vec![
            ("This window", mcat_version::LONG.into()),
            ("Daemon", version),
            ("Address", address.into()),
        ];
        let mut warnings = Vec::new();
        if let Some(daemon) = daemon {
            if let Some(exe) = &daemon.exe {
                rows.push(("File", exe.clone()));
            }
            if let Some(pid) = daemon.pid {
                rows.push(("Running", format!("process {pid}")));
            }
            if let Some(config) = &daemon.config {
                rows.push(("Settings", config.clone()));
            }
            if (daemon.version.as_str(), daemon.commit.as_str())
                != (mcat_version::VERSION, mcat_version::COMMIT)
            {
                warnings.push("The daemon is a different build from this window: restart it.");
            }
        }
        let summary = match installed {
            Some(status) if status.enabled && status.running => "Starts at login, running",
            Some(status) if status.enabled => "Starts at login, stopped",
            Some(_) => "Not installed",
            None => "Unknown",
        };
        let mut summary = summary.to_owned();
        if let Some(exe) = installed.and_then(|status| status.exe.as_deref()) {
            let _ = write!(summary, "\n{}", exe.display());
            if let Some(running) = daemon.and_then(|daemon| daemon.exe.as_deref())
                && !service::same_executable(Path::new(running), exe)
            {
                warnings.push("The running daemon is not the installed one.");
            }
        }
        rows.push(("Installed", summary));
        Self { rows, warnings }
    }

    fn copy_text(&self) -> String {
        let mut text = String::new();
        for (label, value) in &self.rows {
            let _ = writeln!(text, "{label}\t{value}");
        }
        for warning in &self.warnings {
            let _ = writeln!(text, "{warning}");
        }
        text
    }
}

#[test]
fn about_copy_includes_both_warnings() {
    let daemon = DaemonInfo {
        version: "0.0.0".into(),
        commit: "ee51bc8".into(),
        built: "2026-01-02".into(),
        exe: Some("/running/mcatd".into()),
        pid: Some(1234),
        config: Some("/settings/music-cat.toml".into()),
    };
    let installed = Installed {
        enabled: true,
        running: false,
        exe: Some("/installed/mcatd".into()),
    };
    let details = Details::new(true, Some(&daemon), "127.0.0.1:6600", Some(&installed));
    assert_eq!(
        details.copy_text(),
        format!(
            "This window\t{}\n\
             Daemon\t0.0.0 (ee51bc8, built 2026-01-02)\n\
             Address\t127.0.0.1:6600\n\
             File\t/running/mcatd\n\
             Running\tprocess 1234\n\
             Settings\t/settings/music-cat.toml\n\
             Installed\tStarts at login, stopped\n/installed/mcatd\n\
             The daemon is a different build from this window: restart it.\n\
             The running daemon is not the installed one.\n",
            mcat_version::LONG
        )
    );
}
