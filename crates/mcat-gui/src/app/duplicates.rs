use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};

use super::{App, albums::page_title};
use crate::{
    mpd::{Action, DupeGroup, DupeSong, DupeState, Duplicates},
    theme,
};
use eframe::egui::{self, Align, Button, Frame, Label, Layout, RichText, ScrollArea, Ui};

#[derive(Default)]
pub(super) struct State {
    keep: HashMap<usize, usize>,
    songs: HashMap<(u64, usize), Songs>,
    dialog: Option<Confirmation>,
    poll_due: Option<Instant>,
    pending: bool,
}

enum Songs {
    Loading,
    Loaded(Vec<DupeSong>),
    Failed,
}

struct Confirmation {
    scan: u64,
    group: usize,
    keep: usize,
    focus_cancel: bool,
}

impl State {
    pub(super) fn receive(&mut self, previous: Option<&Duplicates>, status: &Duplicates) {
        if previous.is_none_or(|old| old.scan != status.scan) {
            self.keep.clear();
        }
        if previous != Some(status) {
            self.songs.clear();
            self.close_dialog();
        }
        self.pending = false;
        if status.state.busy() {
            self.poll_due
                .get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
        } else {
            self.poll_due = None;
        }
    }

    pub(super) fn receive_songs(&mut self, scan: u64, group: usize, songs: Option<Vec<DupeSong>>) {
        if let Some(slot) = self.songs.get_mut(&(scan, group)) {
            *slot = songs.map_or(Songs::Failed, Songs::Loaded);
        }
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) -> bool {
        let Some(due) = self.poll_due else {
            return false;
        };
        let remaining = due.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            self.poll_due = None;
            true
        } else {
            ctx.request_repaint_after(remaining);
            false
        }
    }

    pub(super) fn has_dialog(&self) -> bool {
        self.dialog.is_some()
    }

    pub(super) fn close_dialog(&mut self) {
        self.dialog = None;
    }

    fn songs(&mut self, ui: &mut Ui, key: (u64, usize)) -> Option<Action> {
        match self.songs.get(&key) {
            Some(Songs::Loaded(songs)) => {
                song_rows(ui, songs.len(), |ui, row| {
                    let song = &songs[row];
                    let name = song.copies.first().map_or("", |path| file_name(path));
                    detail_row(ui, name, &format_size(song.size));
                });
                None
            }
            Some(Songs::Loading) => {
                ui.label("Loading songs…");
                None
            }
            Some(Songs::Failed) => {
                ui.label("Could not load songs.");
                ui.button("Retry").clicked().then(|| self.load_songs(key))
            }
            None => {
                ui.label("Loading songs…");
                Some(self.load_songs(key))
            }
        }
    }

    fn load_songs(&mut self, (scan, group): (u64, usize)) -> Action {
        self.songs.insert((scan, group), Songs::Loading);
        Action::LoadDuplicateSongs { scan, group }
    }
}

impl App {
    pub(super) fn duplicates_page(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            page_title(ui, "Duplicates");
            ui.add_space(theme::PLAYER_GAP);
            if let Some(status) = &self.model.duplicates
                && !status.state.busy()
                && ui
                    .add_enabled(
                        !self.duplicates.pending,
                        Button::new(if status.state == DupeState::Idle {
                            "Find duplicates"
                        } else {
                            "Search again"
                        }),
                    )
                    .clicked()
            {
                self.duplicates.pending = true;
                self.dispatch(Action::ScanDuplicates);
            }
        });
        if !self.model.can_list_duplicates {
            if self.model.connected {
                ui.label("This server does not support duplicate searches.");
            }
            return;
        }
        if !self.model.can_trash_duplicates {
            ui.label("Copies can be moved only from the computer running the daemon.");
        }
        let Some(status) = &self.model.duplicates else {
            ui.label("Loading duplicates…");
            return;
        };
        let mut actions = Vec::new();
        if status.state.busy() {
            if progress(ui, status, !self.duplicates.pending) {
                self.duplicates.pending = true;
                actions.push(Action::CancelDuplicates);
            }
        } else {
            if status.state == DupeState::Done || !status.groups.is_empty() {
                let copies: u64 = status.groups.iter().map(extra_copies).sum();
                let bytes: u64 = status.groups.iter().map(|group| group.bytes).sum();
                ui.label(
                    RichText::new(format!("{copies} identical songs · {}", format_gb(bytes)))
                        .weak(),
                );
            }
            ui.add_space(theme::PLAYER_GAP);
            ScrollArea::vertical()
                .id_salt("duplicate-groups")
                .show(ui, |ui| {
                    if let Some(moved) = status.moved {
                        trash_result(ui, moved, &status.skipped);
                    }
                    let empty = match status.state {
                        DupeState::Idle => "The search only reads files and takes about a minute.",
                        DupeState::Done if status.groups.is_empty() => "No duplicates found.",
                        DupeState::Cancelled => "Duplicate search cancelled.",
                        DupeState::Failed => "The duplicate job failed.",
                        _ => "",
                    };
                    if !empty.is_empty() {
                        ui.label(empty);
                    }
                    if let Some(scan) = status.scan {
                        for group in &status.groups {
                            let key = (scan, group.index);
                            let can_trash = self.model.can_trash_duplicates
                                && status.state == DupeState::Done
                                && !self.duplicates.pending;
                            ui.push_id(key, |ui| {
                                Frame::new()
                                    .fill(theme::SURFACE)
                                    .corner_radius(theme::CARD)
                                    .inner_margin(theme::NOTICE_MARGIN)
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        let keep =
                                            self.duplicates.keep.entry(group.index).or_default();
                                        if group_controls(
                                            ui,
                                            group,
                                            keep,
                                            self.model.can_trash_duplicates,
                                            can_trash,
                                        ) {
                                            self.duplicates.dialog = Some(Confirmation {
                                                scan,
                                                group: group.index,
                                                keep: *keep,
                                                focus_cancel: true,
                                            });
                                            if !self.duplicates.songs.contains_key(&key) {
                                                actions.push(self.duplicates.load_songs(key));
                                            }
                                        }
                                        if status.state == DupeState::Done
                                            && let Some(Some(action)) =
                                                egui::CollapsingHeader::new("Songs")
                                                    .show(ui, |ui| self.duplicates.songs(ui, key))
                                                    .body_returned
                                        {
                                            actions.push(action);
                                        }
                                    });
                            });
                            ui.add_space(theme::PLAYER_GAP);
                        }
                    }
                });
        }
        for action in actions {
            self.dispatch(action);
        }
    }

    pub(super) fn duplicates_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.duplicates.dialog else {
            return;
        };
        let Some(group) = self.model.duplicates.as_ref().and_then(|status| {
            (status.scan == Some(dialog.scan) && status.state == DupeState::Done)
                .then(|| {
                    status
                        .groups
                        .iter()
                        .find(|group| group.index == dialog.group)
                })
                .flatten()
        }) else {
            self.duplicates.close_dialog();
            return;
        };
        let Some(kept) = group.roots.get(dialog.keep) else {
            self.duplicates.close_dialog();
            return;
        };
        let key = (dialog.scan, dialog.group);
        let songs = self.duplicates.songs.get(&key);
        let mut retry = false;
        let response = egui::Modal::new(egui::Id::unique("duplicates-dialog")).show(ctx, |ui| {
            ui.set_width(theme::DIALOG_WIDTH);
            ui.label(theme::bold("Move copies to trash?").size(theme::DIALOG_TITLE_SIZE));
            match songs {
                Some(Songs::Loaded(songs)) => {
                    let copies: usize = songs
                        .iter()
                        .map(|song| song.copies.len().saturating_sub(1))
                        .sum();
                    ui.label(format!(
                        "Move up to {copies} songs · {}",
                        format_size(group.bytes)
                    ));
                }
                Some(Songs::Failed) => {
                    ui.label("Could not load songs.");
                    retry = ui.button("Retry").clicked();
                }
                _ => {
                    ui.label("Loading songs…");
                }
            }
            ui.label(theme::semibold("Folder kept"));
            ui.add(Label::new(root_label(kept)).wrap());
            ui.label(theme::semibold(if group.roots.len() > 2 {
                "Folders to empty"
            } else {
                "Folder to empty"
            }));
            ScrollArea::vertical()
                .max_height(theme::PLAYER_HEIGHT)
                .show(ui, |ui| {
                    for (index, root) in group.roots.iter().enumerate() {
                        if index != dialog.keep {
                            ui.add(Label::new(root_label(root)).wrap());
                        }
                    }
                });
            ui.label("You can restore them from the trash. Disk space is freed when you empty it.");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let accepted = ui
                    .add_enabled(
                        matches!(songs, Some(Songs::Loaded(_))),
                        Button::new(RichText::new("Move to trash").color(theme::ERROR)),
                    )
                    .clicked();
                let cancel = ui.button("Cancel");
                if std::mem::take(&mut dialog.focus_cancel) {
                    cancel.request_focus();
                }
                (accepted, cancel.clicked())
            })
            .inner
        });
        let (accepted, cancelled) = response.inner;
        if cancelled || response.should_close() {
            self.duplicates.close_dialog();
        } else if accepted {
            let action = Action::TrashDuplicates {
                scan: dialog.scan,
                group: dialog.group,
                keep: dialog.keep,
            };
            self.duplicates.close_dialog();
            self.duplicates.pending = true;
            self.dispatch(action);
        } else if retry {
            let action = self.duplicates.load_songs(key);
            self.dispatch(action);
        }
    }
}

fn group_controls(
    ui: &mut Ui,
    group: &DupeGroup,
    keep: &mut usize,
    show_trash: bool,
    can_trash: bool,
) -> bool {
    ui.horizontal_wrapped(|ui| {
        if let Some(root) = group.roots.get(*keep) {
            ui.label(theme::bold(file_name(root_label(root))).size(theme::DIALOG_TITLE_SIZE));
        }
        ui.label(
            RichText::new(format!(
                "{} songs · {}",
                group.songs,
                format_gb(group.bytes)
            ))
            .weak(),
        );
    });
    ui.scope(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        ui.visuals_mut().widgets.inactive.bg_stroke = egui::Stroke::new(1.0, theme::SECONDARY);
        for (index, root) in group.roots.iter().enumerate() {
            let response = ui
                .radio(*keep == index, root_label(root))
                .on_hover_text(root_label(root));
            if response.clicked() {
                *keep = index;
            }
        }
    });
    show_trash
        && ui
            .add_enabled(
                can_trash && group.roots.len() >= 2,
                Button::new(if group.roots.len() > 2 {
                    "Move other copies to trash"
                } else {
                    "Move other copy to trash"
                }),
            )
            .clicked()
}

fn progress(ui: &mut Ui, status: &Duplicates, can_stop: bool) -> bool {
    let fraction = if status.total == 0 {
        0.0
    } else {
        status.done as f32 / status.total as f32
    };
    let text = if status.state == DupeState::Scanning {
        format!(
            "Comparing files… {:.1} of {:.1} GB",
            gb(status.done),
            gb(status.total)
        )
    } else {
        format!("Moving to trash… {} of {}", status.done, status.total)
    };
    ui.label(text);
    ui.scope(|ui| {
        // The default track has the page color.
        ui.visuals_mut().extreme_bg_color = theme::SURFACE;
        ui.add(egui::ProgressBar::new(fraction).desired_height(theme::PLAYER_GAP));
    });
    ui.add_enabled(can_stop, Button::new("Stop")).clicked()
}

fn trash_result(ui: &mut Ui, moved: u64, skipped: &[(String, String)]) {
    ui.label(format!("Moved {moved} songs to the trash."));
    if !skipped.is_empty() {
        egui::CollapsingHeader::new(format!("{} skipped", skipped.len()))
            .id_salt("duplicate-skips")
            .show(ui, |ui| {
                song_rows(ui, skipped.len(), |ui, row| {
                    let (path, reason) = &skipped[row];
                    detail_row(ui, path, reason);
                });
            });
    }
    ui.add_space(theme::PLAYER_GAP);
}

fn song_rows(ui: &mut Ui, len: usize, mut row: impl FnMut(&mut Ui, usize)) {
    ScrollArea::vertical()
        .max_height(theme::MENU_MAX_HEIGHT)
        .show_rows(ui, theme::CONTROL_SIZE, len, |ui, rows| {
            for index in rows {
                row(ui, index);
            }
        });
}

fn detail_row(ui: &mut Ui, name: &str, detail: &str) {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), theme::CONTROL_SIZE),
        Layout::right_to_left(Align::Center),
        |ui| {
            ui.set_min_height(theme::CONTROL_SIZE);
            ui.add(Label::new(RichText::new(detail).weak()).truncate());
            ui.add(Label::new(name).truncate());
        },
    )
    .response
    .on_hover_text(format!("{name}\n{detail}"));
}

fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

fn root_label(root: &str) -> &str {
    if root.is_empty() {
        "Music library"
    } else {
        root
    }
}

fn extra_copies(group: &DupeGroup) -> u64 {
    group.songs * group.roots.len().saturating_sub(1) as u64
}

fn gb(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000_000.0
}

fn format_gb(bytes: u64) -> String {
    format!("{:.1} GB", gb(bytes))
}

fn format_size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1_000.0),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
        _ => format_gb(bytes),
    }
}
