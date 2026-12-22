use std::{collections::HashMap, path::Path};

use eframe::egui::{self, Align, Button, Label, Layout, RichText, ScrollArea, Ui};

use super::{
    App,
    duplicates::{
        Confirmation, Job, Songs, confirmation_buttons, detail_row, file_name, format_gb,
        format_size, group_card, moving_text, progress, radio_style, root_label, song_panel,
        song_rows, trash_result,
    },
    format_time,
};
use crate::{
    mpd::{Action, DupeState, Edition, EditionGroup, EditionSong, Editions},
    theme,
};

#[derive(Default)]
pub(super) struct State {
    pub job: Job,
    songs: HashMap<usize, SongPreview>,
    revision: u64,
}

struct SongPreview {
    revision: u64,
    songs: Songs<EditionSong>,
}

impl State {
    pub(super) fn receive(&mut self, previous: Option<&Editions>, status: &Editions) {
        if self.job.receive(previous, status) {
            self.songs.clear();
        }
    }

    pub(super) fn disconnect(&mut self) {
        self.job.disconnect();
        self.songs.clear();
    }

    pub(super) fn receive_songs(
        &mut self,
        group: usize,
        keep: usize,
        revision: u64,
        songs: Option<Vec<EditionSong>>,
    ) {
        if let Some(preview) = self.songs.get_mut(&group)
            && preview.revision == revision
        {
            preview.songs = songs.map_or(Songs::Failed, |mut songs| {
                let stays = songs
                    .iter()
                    .any(|song| song.edition != keep && song.kept.is_none());
                songs.retain(|song| {
                    if stays {
                        song.edition != keep && song.kept.is_none()
                    } else {
                        song.edition == keep
                    }
                });
                Songs::Loaded(songs)
            });
        }
    }

    fn songs(
        &mut self,
        ui: &mut Ui,
        (scan, group, keep): (u64, usize, usize),
        stays: u64,
    ) -> Option<Action> {
        let songs = self.songs.get(&group).map(|preview| &preview.songs);
        song_panel(ui, songs, |ui, songs| {
            song_rows(ui, songs.len(), |ui, row| {
                let song = &songs[row];
                let title = if song.title.is_empty() {
                    file_name(&song.path)
                } else {
                    &song.title
                };
                let detail = if stays > 0 {
                    Path::new(&song.path)
                        .parent()
                        .and_then(Path::to_str)
                        .map_or("", file_name)
                        .to_owned()
                } else {
                    format_time(song.time as f64)
                };
                detail_row(ui, title, &detail, Some(&song.path));
            });
        })
        .then(|| {
            self.revision += 1;
            self.songs.insert(
                group,
                SongPreview {
                    revision: self.revision,
                    songs: Songs::Loading,
                },
            );
            Action::LoadEditionSongs {
                scan,
                group,
                keep,
                revision: self.revision,
            }
        })
    }

    fn kept<'a>(&self, group: &'a EditionGroup) -> Option<&'a Edition> {
        self.job
            .keep
            .get(&group.index)
            .and_then(|keep| group.editions.iter().find(|edition| edition.index == *keep))
            .or_else(|| group.editions.first())
    }
}

impl App {
    pub(super) fn editions_tab(&mut self, ui: &mut Ui) {
        let Some(status) = &self.model.editions else {
            ui.label("Loading editions…");
            return;
        };
        if !self.model.can_trash_editions {
            ui.label("Editions can be moved only from the computer running the daemon.");
        }
        let mut actions = Vec::new();
        let busy = status.state.busy();
        if busy {
            let text = if status.state == DupeState::Scanning {
                "Comparing albums…".into()
            } else if status.done == 0 {
                "Checking the songs to keep…".into()
            } else {
                moving_text(status.done, status.total)
            };
            let counts =
                (status.state == DupeState::Trashing).then_some((status.done, status.total));
            if progress(ui, &text, counts, !self.editions.job.pending) {
                self.editions.job.pending = true;
                actions.push(Action::CancelEditions);
            }
        }

        let show_trash = self.model.can_trash_editions;
        let can_trash = show_trash
            && status.state == DupeState::Done
            && !self.editions.job.pending
            && !self.duplicates_busy();
        ui.add_enabled_ui(!busy, |ui| {
            if status.state == DupeState::Done || !status.groups.is_empty() {
                let extra: usize = status
                    .groups
                    .iter()
                    .map(|group| group.editions.len().saturating_sub(1))
                    .sum();
                let frees = status
                    .groups
                    .iter()
                    .filter_map(|group| self.editions.kept(group))
                    .map(|edition| edition.frees)
                    .sum();
                ui.label(
                    RichText::new(format!(
                        "{extra} extra editions · {} to free",
                        format_gb(frees)
                    ))
                    .weak(),
                );
            }
            if status.identical_unknown {
                ui.label(RichText::new("Search identical copies first to hide them here.").weak());
            }
            ui.add_space(theme::PLAYER_GAP);
            ScrollArea::vertical().id_salt("edition-groups").show(ui, |ui| {
                if let Some(moved) = status.moved {
                    let damaged = moved == 0
                        && status.skipped.iter().any(|(_, reason)| {
                            reason == "kept file does not play to the end"
                        });
                    trash_result(ui, moved, &status.skipped, damaged.then_some(
                        "Nothing was moved: the edition to keep has damaged songs. Choose another edition.",
                    ));
                }
                let message = match status.state {
                    DupeState::Idle => "Finds albums you own in several pressings. The search only reads the library.",
                    DupeState::Done if status.groups.is_empty() => "No repeated editions found.",
                    DupeState::Cancelled => "Edition search cancelled.",
                    DupeState::Failed => "The edition job failed.",
                    _ => "",
                };
                if !message.is_empty() {
                    ui.label(message);
                }
                if let Some(scan) = status.scan {
                    for group in &status.groups {
                        if let Some(action) = self.editions.group(
                            ui,
                            scan,
                            group,
                            show_trash,
                            can_trash,
                            status.state == DupeState::Done,
                        ) {
                            actions.push(action);
                        }
                    }
                }
            });
        });
        for action in actions {
            self.dispatch(action);
        }
    }

    pub(super) fn editions_dialog(&mut self, ctx: &egui::Context) {
        let can_trash = self.model.can_trash_editions && !self.duplicates_busy();
        let Some(dialog) = &mut self.editions.job.dialog else {
            return;
        };
        let selection = self.model.editions.as_ref().and_then(|status| {
            if status.scan != Some(dialog.scan) || status.state != DupeState::Done {
                return None;
            }
            let group = status
                .groups
                .iter()
                .find(|group| group.index == dialog.group)?;
            let kept = group
                .editions
                .iter()
                .find(|edition| edition.index == dialog.keep)?;
            Some((group, kept))
        });
        let Some((group, kept)) = selection else {
            self.editions.job.dialog = None;
            return;
        };
        let modal = egui::Modal::new(egui::Id::unique("editions-dialog"))
            .frame(theme::dialog_frame(&ctx.global_style()));
        let response = modal.show(ctx, |ui| {
            ui.set_width(theme::DIALOG_WIDTH);
            ui.label(theme::bold("Move other editions to trash?").size(theme::DIALOG_TITLE_SIZE));
            ui.add_space(theme::PLAYER_GAP);
            ui.label(theme::semibold("Edition kept"));
            for folder in &kept.folders {
                ui.add(Label::new(root_label(folder)).wrap());
            }
            ui.label(theme::semibold("Editions to empty"));
            let others = || {
                group
                    .editions
                    .iter()
                    .filter(|edition| edition.index != kept.index)
            };
            ScrollArea::vertical()
                .max_height(theme::PLAYER_HEIGHT)
                .show(ui, |ui| {
                    for folder in others().flat_map(|edition| &edition.folders) {
                        ui.add(Label::new(root_label(folder)).wrap());
                    }
                });
            let songs: u64 = others().map(|edition| edition.songs).sum();
            ui.label(format!(
                "Move up to {} songs · {}",
                songs.saturating_sub(kept.stays),
                format_size(kept.frees)
            ));
            stays_notice(ui, kept.stays);
            ui.label("The tracks match by title and length. Pressings can sound different.");
            confirmation_buttons(ui, dialog, can_trash && kept.frees > 0)
        });
        let (accepted, cancelled) = response.inner;
        if cancelled || response.should_close() {
            self.editions.job.dialog = None;
        } else if accepted {
            let action = Action::TrashEditions {
                scan: dialog.scan,
                group: dialog.group,
                keep: dialog.keep,
                seen: group.editions.iter().map(|edition| edition.index).collect(),
            };
            self.editions.job.dialog = None;
            self.editions.job.pending = true;
            self.dispatch(action);
        }
    }
}

impl State {
    fn group(
        &mut self,
        ui: &mut Ui,
        scan: u64,
        group: &EditionGroup,
        show_trash: bool,
        can_trash: bool,
        show_songs: bool,
    ) -> Option<Action> {
        let mut kept = self.kept(group)?;
        let mut action = None;
        ui.push_id((scan, group.index), |ui| {
            group_card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        theme::bold(format!("{} – {}", group.artist, group.title))
                            .size(theme::DIALOG_TITLE_SIZE),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} editions · {} to free",
                            group.editions.len(),
                            format_size(kept.frees)
                        ))
                        .weak(),
                    );
                });
                radio_style(ui, |ui| {
                    for edition in &group.editions {
                        if edition_radio(ui, edition, kept.index == edition.index)
                            && kept.index != edition.index
                        {
                            self.songs.remove(&group.index);
                            self.job.keep.insert(group.index, edition.index);
                            kept = edition;
                            ui.ctx().request_repaint();
                        }
                    }
                });
                stays_notice(ui, kept.stays);
                if show_trash
                    && ui
                        .add_enabled(
                            can_trash && kept.frees > 0,
                            Button::new(if group.editions.len() > 2 {
                                "Move other editions to trash"
                            } else {
                                "Move other edition to trash"
                            }),
                        )
                        .clicked()
                {
                    self.job.dialog = Some(Confirmation {
                        scan,
                        group: group.index,
                        keep: kept.index,
                        focus_cancel: true,
                    });
                }
                if show_songs {
                    action = egui::CollapsingHeader::new("Songs")
                        .show(ui, |ui| {
                            self.songs(ui, (scan, group.index, kept.index), kept.stays)
                        })
                        .body_returned
                        .flatten();
                }
            });
        });
        action
    }
}

fn edition_radio(ui: &mut Ui, edition: &Edition, selected: bool) -> bool {
    let quality = if edition.lossless {
        "Lossless".to_owned()
    } else {
        format!("{} kbps", edition.bitrate)
    };
    let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
        ui.label(RichText::new(format!("{} songs · {quality}", edition.songs)).weak());
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.radio(selected, edition_label(&edition.folders, &edition.album))
                .on_hover_ui(|ui| {
                    for folder in &edition.folders {
                        ui.add(Label::new(root_label(folder)).wrap());
                    }
                })
                .clicked()
        })
        .inner
    })
    .inner
}

fn edition_label<'a>(folders: &'a [String], album: &'a str) -> &'a str {
    let Some((first, rest)) = folders.split_first() else {
        return album;
    };
    let first = Path::new(first);
    first
        .ancestors()
        .find(|parent| {
            parent.file_name().is_some()
                && rest
                    .iter()
                    .all(|folder| Path::new(folder).starts_with(parent))
        })
        .unwrap_or(first)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(album)
}

fn stays_notice(ui: &mut Ui, stays: u64) {
    if stays > 0 {
        ui.label(format!(
            "{stays} songs are not in this edition and will stay where they are."
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(scan: u64, editions: &[usize]) -> Editions {
        Editions {
            scan: Some(scan),
            state: DupeState::Done,
            done: 0,
            total: 0,
            moved: None,
            skipped: Vec::new(),
            identical_unknown: false,
            groups: vec![EditionGroup {
                index: 4,
                editions: editions
                    .iter()
                    .map(|&index| Edition {
                        index,
                        ..Edition::default()
                    })
                    .collect(),
                ..EditionGroup::default()
            }],
        }
    }

    #[test]
    fn edition_keep_choice_survives_refresh_until_scan_changes() {
        let mut state = State::default();
        let initial = status(1, &[2, 5, 6]);
        state.receive(None, &initial);
        assert_eq!(state.kept(&initial.groups[0]).unwrap().index, 2);

        state.job.keep.insert(4, 5);
        let refreshed = status(1, &[5, 6]);
        state.receive(Some(&initial), &refreshed);
        assert_eq!(state.kept(&refreshed.groups[0]).unwrap().index, 5);
        state.receive(Some(&refreshed), &initial);
        assert_eq!(state.kept(&initial.groups[0]).unwrap().index, 5);

        state.disconnect();
        state.receive(None, &initial);
        assert_eq!(state.kept(&initial.groups[0]).unwrap().index, 5);

        let new_scan = status(2, &[2, 5, 6]);
        state.receive(Some(&initial), &new_scan);
        assert_eq!(state.kept(&new_scan.groups[0]).unwrap().index, 2);
    }

    #[test]
    fn edition_folder_label_uses_deepest_common_folder() {
        let label = |paths: &[&str]| {
            edition_label(
                &paths.iter().map(|path| (*path).into()).collect::<Vec<_>>(),
                "Album tag",
            )
            .to_owned()
        };
        assert_eq!(label(&["Artist/Pressing"]), "Pressing");
        assert_eq!(
            label(&["Artist/Pressing/CD1", "Artist/Pressing/CD2"]),
            "Pressing"
        );
        assert_eq!(label(&["Pressing A/CD1", "Pressing B/CD2"]), "CD1");
        assert_eq!(
            label(&["Artist/Pressing", "Artist/Pressing/CD2"]),
            "Pressing"
        );
        assert_eq!(label(&[""]), "Album tag");
        assert_eq!(label(&[]), "Album tag");
    }

    #[test]
    fn edition_song_replies_ignore_superseded_requests_and_show_stays() {
        let mut state = State::default();
        state.songs.insert(
            4,
            SongPreview {
                revision: 3,
                songs: Songs::Loading,
            },
        );
        state.receive_songs(4, 5, 1, Some(Vec::new()));
        state.receive_songs(4, 2, 2, None);
        assert!(matches!(state.songs[&4].songs, Songs::Loading));
        let songs = vec![
            EditionSong {
                edition: 5,
                path: "kept".into(),
                ..EditionSong::default()
            },
            EditionSong {
                edition: 2,
                path: "matched".into(),
                kept: Some("kept".into()),
                ..EditionSong::default()
            },
            EditionSong {
                edition: 2,
                path: "stays".into(),
                ..EditionSong::default()
            },
        ];
        state.receive_songs(4, 5, 3, Some(songs));
        assert!(
            matches!(&state.songs[&4].songs, Songs::Loaded(songs) if songs.len() == 1 && songs[0].path == "stays")
        );
    }
}
