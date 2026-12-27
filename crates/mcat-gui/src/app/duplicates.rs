use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

use super::{App, albums::page_title};
use crate::{
    mpd::{Action, DupeGroup, DupeSong, DupeState, Duplicates, JobStatus},
    theme,
};
use eframe::egui::{self, Align, Button, Frame, Label, Layout, RichText, ScrollArea, Ui};

#[derive(Default)]
pub(super) struct State {
    pub job: Job,
    songs: HashMap<(u64, usize), Songs<DupeSong>>,
    excluded: HashSet<usize>,
}

pub(super) enum Songs<T> {
    Loading,
    Loaded(Vec<T>),
    Failed,
}

pub(super) struct Confirmation {
    pub scan: u64,
    pub group: usize,
    pub keep: usize,
    pub focus_cancel: bool,
}

#[derive(Default)]
pub(super) struct Job {
    scan: Option<u64>,
    pub keep: HashMap<usize, usize>,
    pub dialog: Option<Confirmation>,
    poll_due: Option<Instant>,
    pub pending: bool,
}

impl Job {
    pub(super) fn receive<G: PartialEq>(
        &mut self,
        previous: Option<&JobStatus<G>>,
        status: &JobStatus<G>,
    ) -> bool {
        if status.scan.is_some() && self.scan != status.scan {
            self.scan = status.scan;
            self.keep.clear();
        }
        let changed = previous != Some(status);
        if changed {
            self.dialog = None;
        }
        self.pending = false;
        if status.state.busy() {
            self.poll_due
                .get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
        } else {
            self.poll_due = None;
        }
        changed
    }

    pub(super) fn disconnect(&mut self) {
        self.dialog = None;
        self.pending = false;
        self.poll_due = None;
    }

    pub(super) fn busy<G>(&self, status: Option<&JobStatus<G>>) -> bool {
        self.pending || status.is_some_and(|status| status.state.busy())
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
}

impl State {
    pub(super) fn receive(&mut self, previous: Option<&Duplicates>, duplicates: &Duplicates) {
        let scan = self.job.scan;
        if self.job.receive(
            previous.map(|previous| &previous.status),
            &duplicates.status,
        ) {
            self.songs.clear();
        }
        if self.job.scan != scan {
            self.excluded.clear();
        }
    }

    fn can_trash(
        &self,
        status: &JobStatus<DupeGroup>,
        permitted: bool,
        editions_busy: bool,
    ) -> bool {
        permitted && status.state == DupeState::Done && !self.job.pending && !editions_busy
    }

    fn trash_all_action(
        &self,
        duplicates: &Duplicates,
        permitted: bool,
        editions_busy: bool,
    ) -> Option<Action> {
        let status = &duplicates.status;
        let scan = status.scan?;
        if !duplicates.supports_trash_all || !self.can_trash(status, permitted, editions_busy) {
            return None;
        }
        let pairs = trash_pairs(&status.groups, &self.excluded, &self.job.keep);
        (!pairs.is_empty()).then_some(Action::TrashAllDuplicates { scan, pairs })
    }

    pub(super) fn receive_songs(&mut self, scan: u64, group: usize, songs: Option<Vec<DupeSong>>) {
        if let Some(slot) = self.songs.get_mut(&(scan, group)) {
            *slot = songs.map_or(Songs::Failed, Songs::Loaded);
        }
    }

    fn songs(&mut self, ui: &mut Ui, key: (u64, usize)) -> Option<Action> {
        song_panel(ui, self.songs.get(&key), |ui, songs| {
            song_rows(ui, songs.len(), |ui, row| {
                let song = &songs[row];
                let name = song.copies.first().map_or("", |path| file_name(path));
                detail_row(ui, name, &format_size(song.size), None);
            });
        })
        .then(|| self.load_songs(key))
    }

    fn load_songs(&mut self, (scan, group): (u64, usize)) -> Action {
        self.songs.insert((scan, group), Songs::Loading);
        Action::LoadDuplicateSongs { scan, group }
    }
}

impl App {
    pub(super) fn duplicates_page(&mut self, ui: &mut Ui) {
        let mut scan = None;
        ui.horizontal_wrapped(|ui| {
            page_title(ui, "Duplicates");
            if self.model.can_list_duplicates && self.model.can_list_editions {
                ui.add_space(theme::PLAYER_GAP);
                for (editions, label) in [(false, "Identical copies"), (true, "Other editions")] {
                    if ui
                        .add(Button::selectable(self.show_editions == editions, label))
                        .clicked()
                    {
                        self.show_editions = editions;
                    }
                }
            }
            ui.add_space(theme::PLAYER_GAP);
            if self.shows_editions() {
                if let Some(status) = &self.model.editions
                    && search_button(
                        ui,
                        status.state,
                        self.editions.job.pending || self.duplicates_busy(),
                        "Find editions",
                    )
                {
                    self.editions.job.pending = true;
                    scan = Some(Action::ScanEditions);
                }
            } else if let Some(duplicates) = &self.model.duplicates
                && search_button(
                    ui,
                    duplicates.status.state,
                    self.duplicates.job.pending || self.editions_busy(),
                    "Find duplicates",
                )
            {
                self.duplicates.job.pending = true;
                scan = Some(Action::ScanDuplicates);
            }
        });
        if let Some(scan) = scan {
            self.dispatch(scan);
        }
        if self.shows_editions() {
            self.editions_tab(ui);
        } else {
            self.identical_copies_tab(ui);
        }
    }

    fn shows_editions(&self) -> bool {
        self.model.can_list_editions && (self.show_editions || !self.model.can_list_duplicates)
    }

    pub(super) fn duplicates_busy(&self) -> bool {
        self.duplicates.job.busy(
            self.model
                .duplicates
                .as_ref()
                .map(|duplicates| &duplicates.status),
        )
    }

    fn editions_busy(&self) -> bool {
        self.editions.job.busy(self.model.editions.as_ref())
    }

    fn identical_copies_tab(&mut self, ui: &mut Ui) {
        if !self.model.can_list_duplicates {
            if self.model.connected {
                ui.label("This server does not support duplicate searches.");
            }
            return;
        }
        if !self.model.can_trash_duplicates {
            ui.label("Copies can be moved only from the computer running the daemon.");
        }
        let Some(duplicates) = &self.model.duplicates else {
            ui.label("Loading duplicates…");
            return;
        };
        let status = &duplicates.status;
        let permitted = self.model.can_trash_duplicates;
        let mut actions = Vec::new();
        let editions_busy = self.editions_busy();
        let busy = status.state.busy();
        if busy {
            let text = if status.state == DupeState::Scanning {
                format!(
                    "Comparing files… {:.1} of {:.1} GB",
                    gb(status.done),
                    gb(status.total)
                )
            } else {
                moving_text(status.done, status.total)
            };
            if progress(
                ui,
                &text,
                Some((status.done, status.total)),
                !self.duplicates.job.pending,
            ) {
                self.duplicates.job.pending = true;
                actions.push(Action::CancelDuplicates);
            }
        }
        ui.add_enabled_ui(!busy, |ui| {
            if status.state == DupeState::Done || !status.groups.is_empty() {
                let copies: u64 = status.groups.iter().map(extra_copies).sum();
                let bytes: u64 = status.groups.iter().map(|group| group.bytes).sum();
                ui.label(
                    RichText::new(format!("{copies} identical songs · {}", format_gb(bytes)))
                        .weak(),
                );
            }
            if duplicates.supports_trash_all {
                let action = self
                    .duplicates
                    .trash_all_action(duplicates, permitted, editions_busy);
                if ui
                    .add_enabled(
                        action.is_some(),
                        trash_button("Move all other copies to trash"),
                    )
                    .clicked()
                    && let Some(action) = action
                {
                    self.duplicates.job.pending = true;
                    actions.push(action);
                }
            }
            ui.add_space(theme::PLAYER_GAP);
            let can_trash = self.duplicates.can_trash(status, permitted, editions_busy);
            ScrollArea::vertical()
                .id_salt("duplicate-groups")
                .show(ui, |ui| {
                    if let Some(moved) = status.moved {
                        trash_result(ui, moved, &status.skipped, None);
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
                            ui.push_id(key, |ui| {
                                group_card(ui, |ui| {
                                    if duplicates.supports_trash_all {
                                        let mut included =
                                            !self.duplicates.excluded.contains(&group.index);
                                        if ui.checkbox(&mut included, "Include").changed() {
                                            if included {
                                                self.duplicates.excluded.remove(&group.index);
                                            } else {
                                                self.duplicates.excluded.insert(group.index);
                                            }
                                        }
                                    }
                                    let keep =
                                        self.duplicates.job.keep.entry(group.index).or_default();
                                    if group_controls(ui, group, keep, permitted, can_trash) {
                                        self.duplicates.job.dialog = Some(Confirmation {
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
                        }
                    }
                });
        });
        for action in actions {
            self.dispatch(action);
        }
    }

    pub(super) fn duplicates_dialog(&mut self, ctx: &egui::Context) {
        let can_trash = self.model.can_trash_duplicates && !self.editions_busy();
        let Some(dialog) = &mut self.duplicates.job.dialog else {
            return;
        };
        let Some(group) = self.model.duplicates.as_ref().and_then(|duplicates| {
            let status = &duplicates.status;
            (status.scan == Some(dialog.scan) && status.state == DupeState::Done)
                .then(|| {
                    status
                        .groups
                        .iter()
                        .find(|group| group.index == dialog.group)
                })
                .flatten()
        }) else {
            self.duplicates.job.dialog = None;
            return;
        };
        let Some(kept) = group.roots.get(dialog.keep) else {
            self.duplicates.job.dialog = None;
            return;
        };
        let key = (dialog.scan, dialog.group);
        let songs = self.duplicates.songs.get(&key);
        let mut retry = false;
        let modal = egui::Modal::new(egui::Id::unique("duplicates-dialog"))
            .frame(theme::dialog_frame(&ctx.global_style()));
        let response = modal.show(ctx, |ui| {
            ui.set_width(theme::DIALOG_WIDTH);
            ui.label(theme::bold("Move copies to trash?").size(theme::DIALOG_TITLE_SIZE));
            ui.add_space(theme::PLAYER_GAP);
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
            confirmation_buttons(
                ui,
                dialog,
                can_trash && matches!(songs, Some(Songs::Loaded(_))),
            )
        });
        let (accepted, cancelled) = response.inner;
        if cancelled || response.should_close() {
            self.duplicates.job.dialog = None;
        } else if accepted {
            let action = Action::TrashDuplicates {
                scan: dialog.scan,
                group: dialog.group,
                keep: dialog.keep,
            };
            self.duplicates.job.dialog = None;
            self.duplicates.job.pending = true;
            self.dispatch(action);
        } else if retry {
            let action = self.duplicates.load_songs(key);
            self.dispatch(action);
        }
    }
}

fn trash_pairs(
    groups: &[DupeGroup],
    excluded: &HashSet<usize>,
    keep: &HashMap<usize, usize>,
) -> Vec<(usize, usize)> {
    groups
        .iter()
        .filter(|group| !excluded.contains(&group.index))
        .map(|group| {
            (
                group.index,
                keep.get(&group.index).copied().unwrap_or_default(),
            )
        })
        .collect()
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
    radio_style(ui, |ui| {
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

fn search_button(ui: &mut Ui, state: DupeState, blocked: bool, idle_label: &str) -> bool {
    !state.busy()
        && ui
            .add_enabled(
                !blocked,
                Button::new(if state == DupeState::Idle {
                    idle_label
                } else {
                    "Search again"
                }),
            )
            .clicked()
}

pub(super) fn group_card(ui: &mut Ui, contents: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(theme::surface())
        .corner_radius(theme::CARD)
        .inner_margin(theme::NOTICE_MARGIN)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            contents(ui);
        });
    ui.add_space(theme::PLAYER_GAP);
}

pub(super) fn radio_style(ui: &mut Ui, contents: impl FnOnce(&mut Ui)) {
    ui.scope(|ui| {
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
        ui.visuals_mut().widgets.inactive.bg_stroke = egui::Stroke::new(1.0, theme::secondary());
        contents(ui);
    });
}

pub(super) fn confirmation_buttons(
    ui: &mut Ui,
    dialog: &mut Confirmation,
    can_trash: bool,
) -> (bool, bool) {
    ui.label("You can restore them from the trash. Disk space is freed when you empty it.");
    destructive_confirmation_buttons(ui, &mut dialog.focus_cancel, "Move to trash", can_trash)
}

pub(super) fn destructive_confirmation_buttons(
    ui: &mut Ui,
    focus_cancel: &mut bool,
    label: &str,
    enabled: bool,
) -> (bool, bool) {
    ui.add_space(theme::PLAYER_GAP);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let accepted = ui.add_enabled(enabled, trash_button(label)).clicked();
        let cancel = ui.button("Cancel");
        if std::mem::take(focus_cancel) {
            cancel.request_focus();
        }
        (accepted, cancel.clicked())
    })
    .inner
}

fn trash_button(label: &str) -> Button<'_> {
    Button::new(RichText::new(label).color(egui::Color32::WHITE)).fill(theme::error_fill())
}

pub(super) fn moving_text(done: u64, total: u64) -> String {
    format!("Moving to trash… {done} of {total}")
}

pub(super) fn progress(
    ui: &mut Ui,
    text: &str,
    counts: Option<(u64, u64)>,
    can_stop: bool,
) -> bool {
    ui.label(text);
    if let Some((done, total)) = counts {
        let fraction = if total == 0 {
            0.0
        } else {
            done as f32 / total as f32
        };
        ui.scope(|ui| {
            // The default track has the page color.
            ui.visuals_mut().extreme_bg_color = theme::surface();
            ui.add(egui::ProgressBar::new(fraction).desired_height(theme::PLAYER_GAP));
        });
    }
    ui.add_enabled(can_stop, Button::new("Stop")).clicked()
}

pub(super) fn trash_result(
    ui: &mut Ui,
    moved: u64,
    skipped: &[(String, String)],
    note: Option<&str>,
) {
    ui.label(format!("Moved {moved} songs to the trash."));
    if let Some(note) = note {
        ui.label(note);
    }
    if !skipped.is_empty() {
        egui::CollapsingHeader::new(format!("{} skipped", skipped.len()))
            .id_salt("duplicate-skips")
            .show(ui, |ui| {
                song_rows(ui, skipped.len(), |ui, row| {
                    let (path, reason) = &skipped[row];
                    detail_row(ui, path, reason, None);
                });
            });
    }
    ui.add_space(theme::PLAYER_GAP);
}

pub(super) fn song_panel<T>(
    ui: &mut Ui,
    songs: Option<&Songs<T>>,
    contents: impl FnOnce(&mut Ui, &[T]),
) -> bool {
    match songs {
        Some(Songs::Loaded(songs)) => {
            contents(ui, songs);
            false
        }
        Some(Songs::Failed) => {
            ui.label("Could not load songs.");
            ui.button("Retry").clicked()
        }
        _ => {
            ui.label("Loading songs…");
            songs.is_none()
        }
    }
}

pub(super) fn song_rows(ui: &mut Ui, len: usize, mut row: impl FnMut(&mut Ui, usize)) {
    ScrollArea::vertical()
        .max_height(theme::MENU_MAX_HEIGHT)
        .show_rows(ui, theme::CONTROL_SIZE, len, |ui, rows| {
            for index in rows {
                row(ui, index);
            }
        });
}

pub(super) fn detail_row(ui: &mut Ui, name: &str, detail: &str, hover: Option<&str>) {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), theme::CONTROL_SIZE),
        Layout::right_to_left(Align::Center),
        |ui| {
            ui.set_min_height(theme::CONTROL_SIZE);
            ui.add(Label::new(RichText::new(detail).weak()).truncate());
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(Label::new(name).truncate());
            });
        },
    )
    .response
    .on_hover_text(hover.map_or_else(|| format!("{name}\n{detail}"), str::to_owned));
}

pub(super) fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

pub(super) fn root_label(root: &str) -> &str {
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

pub(super) fn format_gb(bytes: u64) -> String {
    format!("{:.1} GB", gb(bytes))
}

pub(super) fn format_size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.1} KB", bytes as f64 / 1_000.0),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
        _ => format_gb(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished_scan() -> Duplicates {
        Duplicates {
            supports_trash_all: true,
            status: JobStatus {
                scan: Some(12),
                state: DupeState::Done,
                done: 0,
                total: 0,
                moved: None,
                skipped: Vec::new(),
                identical_unknown: false,
                groups: [3, 5, 9]
                    .into_iter()
                    .map(|index| DupeGroup {
                        index,
                        songs: 1,
                        bytes: 100,
                        roots: vec!["first".into(), "second".into()],
                    })
                    .collect(),
            },
        }
    }

    #[test]
    fn bulk_trash_sends_included_groups_with_their_selected_keeps() {
        let mut duplicates = finished_scan();
        let mut state = State::default();
        state.receive(None, &duplicates);
        state.excluded.insert(5);
        state.job.keep.extend([(3, 1), (5, 1)]);

        let Some(Action::TrashAllDuplicates { scan, pairs }) =
            state.trash_all_action(&duplicates, true, false)
        else {
            panic!("expected a bulk trash action");
        };
        assert_eq!(scan, 12);
        assert_eq!(pairs, [(3, 1), (9, 0)]);

        duplicates.status.scan = Some(13);
        state.receive(None, &duplicates);
        let Some(Action::TrashAllDuplicates { scan, pairs }) =
            state.trash_all_action(&duplicates, true, false)
        else {
            panic!("expected a bulk trash action for the new scan");
        };
        assert_eq!(scan, 13);
        assert_eq!(pairs, [(3, 0), (5, 0), (9, 0)]);
    }

    #[test]
    fn bulk_trash_button_requires_a_finished_permitted_scan_with_included_groups() {
        let mut duplicates = finished_scan();
        let mut state = State::default();
        assert!(state.trash_all_action(&duplicates, true, false).is_some());
        assert!(state.trash_all_action(&duplicates, false, false).is_none());
        assert!(state.trash_all_action(&duplicates, true, true).is_none());

        state.job.pending = true;
        assert!(state.trash_all_action(&duplicates, true, false).is_none());
        state.job.pending = false;

        duplicates.supports_trash_all = false;
        assert!(state.trash_all_action(&duplicates, true, false).is_none());
        duplicates.supports_trash_all = true;

        for unfinished in [
            DupeState::Scanning,
            DupeState::Trashing,
            DupeState::Cancelled,
        ] {
            duplicates.status.state = unfinished;
            assert!(state.trash_all_action(&duplicates, true, false).is_none());
        }
        duplicates.status.state = DupeState::Done;

        state.excluded.extend([3, 5, 9]);
        assert!(state.trash_all_action(&duplicates, true, false).is_none());
        state.excluded.remove(&5);
        assert!(state.trash_all_action(&duplicates, true, false).is_some());

        duplicates.status.scan = None;
        assert!(state.trash_all_action(&duplicates, true, false).is_none());
    }
}
