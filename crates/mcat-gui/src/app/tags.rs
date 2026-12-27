use std::collections::{HashMap, hash_map::Entry};

use eframe::egui::{self, Align, Button, Label, Layout, Rect, RichText, Ui, UiBuilder, pos2, vec2};

use super::{
    App, Model, View,
    albums::{page_title, visible_rows},
    duplicates::{file_name, group_card, progress, radio_style},
};
use crate::{
    mpd::{
        Action, Album, AlbumKey, TagAlbum, TagChange, TagChangeFile, TagMutation, TagProposal,
        TagQuery, TagSearch, TagSong, TagState, TagTracks, TagValues,
    },
    theme,
};

const CANCELLED: &str = "Search cancelled.";
const REPLACED: &str = "Another search replaced this one.";

#[derive(Default)]
pub(super) struct State {
    key: Option<AlbumKey>,
    wanted: Option<TagQuery>,
    last_query: Option<TagQuery>,
    start: Option<Start>,
    id: Option<u64>,
    notice: Option<String>,
    selected: Option<usize>,
    tracks: HashMap<usize, Tracks>,
    manual: Manual,
    latest_change: u64,
    journal: Journal,
}

#[derive(Default)]
struct Journal {
    serial: u64,
    dialog: Option<Confirmation>,
    pending: Option<(u64, ChangePage)>,
    result: Option<(u64, ChangePage)>,
    error: Option<(AlbumKey, String)>,
    titles: HashMap<AlbumKey, String>,
}

struct ChangePage {
    key: AlbumKey,
    before: String,
    after: Option<String>,
    show: bool,
}

struct Confirmation {
    mutation: TagMutation,
    preview: (Option<u64>, Option<usize>),
    page: ChangePage,
    heading: String,
    album: String,
    edition: String,
    counts: String,
    undo_detail: Option<Result<TagChange, String>>,
    focus_cancel: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    InFlight,
    Abandoned,
    AwaitingStatus,
}

enum Tracks {
    Loading,
    Loaded(TagTracks),
    Failed(String),
}

impl State {
    fn open(&mut self, key: &AlbumKey) {
        if self.key.as_ref() != Some(key) {
            let result = self
                .journal
                .result
                .as_ref()
                .filter(|(_, page)| page.shows(key));
            if let Some((_, page)) = result
                && let Some(title) = self.journal.titles.get(&page.key).cloned()
            {
                self.journal.titles.insert(key.clone(), title);
            }
            *self = Self {
                key: Some(key.clone()),
                wanted: result.is_none().then_some(TagQuery::FromTags),
                start: self.start,
                journal: std::mem::take(&mut self.journal),
                ..Self::default()
            };
        }
    }

    fn leave(&mut self, model: &Model) -> Option<Action> {
        self.journal.dialog = None;
        if self.start == Some(Start::InFlight) {
            self.start = Some(Start::Abandoned);
            self.notice = Some(CANCELLED.into());
        }
        let id = self.id?;
        if self.start == Some(Start::AwaitingStatus)
            || self
                .search(model)
                .is_some_and(|search| search.state == TagState::Searching)
        {
            self.id = None;
            self.notice = Some(CANCELLED.into());
            return Some(Action::CancelTags(id));
        }
        None
    }

    pub(super) fn disconnect(&mut self, keep_preview: bool) {
        self.journal.dialog = None;
        if let Some((_, page)) = self.journal.pending.take() {
            self.journal.error = Some((page.key, "Connection lost before the change was acknowledged. Check Recent changes after reconnecting.".into()));
        }
        self.wanted = None;
        self.start = None;
        if keep_preview {
            self.tracks
                .retain(|_, tracks| !matches!(tracks, Tracks::Loading));
        } else {
            self.id = None;
            self.notice = None;
            self.selected = None;
            self.tracks.clear();
        }
    }

    fn search<'a>(&self, model: &'a Model) -> Option<&'a TagSearch> {
        model
            .tag_search
            .as_ref()
            .filter(|search| self.id == Some(search.id))
    }

    fn request(&mut self, query: TagQuery) {
        self.journal.dialog = None;
        self.journal.error = None;
        if let Some((_, page)) = &mut self.journal.result
            && self.key.as_ref().is_some_and(|key| page.shows(key))
        {
            page.show = false;
        }
        self.wanted = Some(query);
        self.id = None;
        self.notice = None;
        self.selected = None;
        self.tracks.clear();
        self.manual.error = None;
    }

    fn next_search(&mut self, model: &Model) -> Option<Action> {
        if !model.connected
            || !model.can_fix_tags
            || (model.can_write_tags && !self.can_change(model))
            || self.result_page().is_some()
            || self.start.is_some()
            || model
                .tag_search
                .as_ref()
                .is_some_and(|search| search.state == TagState::Searching)
        {
            return None;
        }
        let key = self.key.as_ref()?;
        let query = self.wanted.take()?;
        self.latest_change = latest_change(model);
        self.last_query = Some(query.clone());
        self.start = Some(Start::InFlight);
        Some(Action::SearchTags {
            uri: key.directory.clone(),
            only: self.journal.search_title(model, key).map(str::to_owned),
            query,
        })
    }

    pub(super) fn started(&mut self, result: Result<u64, String>) -> Option<Action> {
        let start = self.start?;
        // The worker refreshes the daemon snapshot immediately after a start reply.
        self.start = Some(Start::AwaitingStatus);
        match result {
            Ok(id) => {
                if start == Start::Abandoned {
                    return Some(Action::CancelTags(id));
                }
                self.id = Some(id);
            }
            Err(error) if start == Start::InFlight => self.notice = Some(error),
            Err(_) => {}
        }
        None
    }

    pub(super) fn receive_status(&mut self, search: Option<&TagSearch>) {
        if self.start == Some(Start::AwaitingStatus) {
            self.start = None;
        }
        let Some(id) = self.id else { return };
        let Some(search) = search.filter(|search| search.id == id) else {
            self.journal.dialog = None;
            self.id = None;
            self.notice = Some(REPLACED.into());
            self.selected = None;
            self.tracks.clear();
            return;
        };
        if !self.manual.artist_edited {
            self.manual.artist.clone_from(&search.artist);
        }
        if !self.manual.album_edited {
            self.manual.album.clone_from(&search.album);
        }
        if search.state == TagState::Done && self.selected.is_none() {
            self.selected = search
                .albums
                .first()
                .and_then(|album| album.proposals.first())
                .map(|proposal| proposal.index);
        }
    }

    fn load_tracks(&mut self) -> Option<Action> {
        let search = self.id?;
        let proposal = self.selected?;
        let Entry::Vacant(slot) = self.tracks.entry(proposal) else {
            return None;
        };
        slot.insert(Tracks::Loading);
        Some(Action::LoadTagTracks { search, proposal })
    }

    pub(super) fn receive_tracks(
        &mut self,
        id: u64,
        proposal: usize,
        result: Result<TagTracks, String>,
    ) {
        if self.id == Some(id)
            && let Some(slot @ Tracks::Loading) = self.tracks.get_mut(&proposal)
        {
            *slot = match result {
                Ok(tracks) => Tracks::Loaded(tracks),
                Err(error) => Tracks::Failed(error),
            };
        }
    }

    pub(super) fn loaded(&self, model: &Model) -> bool {
        self.wanted.is_none()
            && self.start.is_none()
            && self
                .search(model)
                .is_none_or(|search| search.state != TagState::Searching)
            && self.selected.is_none_or(|index| {
                matches!(
                    self.tracks.get(&index),
                    Some(Tracks::Loaded(_) | Tracks::Failed(_))
                )
            })
    }

    fn can_change(&self, model: &Model) -> bool {
        model.connected
            && model.can_write_tags
            && self.journal.pending.is_none()
            && model
                .tag_changes
                .as_ref()
                .is_some_and(|changes| changes.iter().all(|change| !change.running))
    }

    fn apply_mutation(&self, model: &Model) -> Option<TagMutation> {
        let search = self.search(model)?;
        let proposal = self.selected?;
        (self.can_change(model)
            && search.state == TagState::Done
            && self.latest_change == latest_change(model)
            && self.result_page().is_none())
        .then_some(TagMutation::Apply {
            search: search.id,
            proposal,
            latest_change: self.latest_change,
        })
    }

    fn result_page(&self) -> Option<(u64, &ChangePage)> {
        let (id, page) = self.journal.result.as_ref()?;
        page.shows(self.key.as_ref()?).then_some((*id, page))
    }

    fn confirmation_valid(&self, model: &Model, dialog: &Confirmation) -> bool {
        if dialog.preview != self.preview_key(model) || !self.can_change(model) {
            return false;
        }
        match dialog.mutation {
            TagMutation::Apply { proposal, .. } => {
                self.apply_mutation(model) == Some(dialog.mutation)
                    && matches!(self.tracks.get(&proposal), Some(Tracks::Loaded(tracks))
                        if Preview::count(tracks).writable())
            }
            TagMutation::Undo { id, undoable } => {
                find_change(model, id)
                    .is_some_and(|change| change.can_undo && change.undoable() == undoable)
                    && dialog
                        .undo_detail
                        .as_ref()
                        .and_then(|result| result.as_ref().ok())
                        .is_none_or(|detail| {
                            detail.undoable() == undoable
                                && detail.files.iter().filter(|file| file.can_undo()).count()
                                    == undoable
                        })
            }
        }
    }

    fn preview_key(&self, model: &Model) -> (Option<u64>, Option<usize>) {
        (
            model.tag_search.as_ref().map(|search| search.id),
            self.selected,
        )
    }

    fn confirm(&mut self, model: &Model) -> Option<Action> {
        let dialog = self.journal.dialog.take()?;
        if !self.confirmation_valid(model, &dialog)
            || (matches!(dialog.mutation, TagMutation::Undo { .. })
                && !matches!(dialog.undo_detail, Some(Ok(_))))
        {
            return None;
        }
        self.journal.serial = self.journal.serial.wrapping_add(1);
        let request = self.journal.serial;
        self.journal.error = None;
        self.journal.pending = Some((request, dialog.page));
        Some(Action::ChangeTags {
            request,
            mutation: dialog.mutation,
        })
    }

    pub(super) fn change_started(&mut self, request: u64, reply: Result<u64, String>) {
        if self
            .journal
            .pending
            .as_ref()
            .is_none_or(|(id, _)| *id != request)
        {
            return;
        }
        let Some((_, page)) = self.journal.pending.take() else {
            return;
        };
        match reply {
            Ok(id) => self.journal.result = Some((id, page)),
            Err(error) => self.journal.error = Some((page.key, error)),
        }
    }

    pub(super) fn receive_change(&mut self, change: &TagChange) {
        let Some((id, page)) = &mut self.journal.result else {
            return;
        };
        if *id != change.id || change.running || change.written == 0 {
            return;
        }
        if page.after.is_none() && change.undo_of.is_some() {
            page.after = change
                .files
                .iter()
                .find(|file| {
                    file.status == "written"
                        && file.old.album == page.before
                        && file
                            .path
                            .strip_prefix(&page.key.directory)
                            .is_some_and(|path| path.starts_with('/'))
                })
                .map(|file| file.new.album.clone());
        }
        if let Some(title) = &page.after {
            self.journal.titles.insert(page.key.clone(), title.clone());
            if self.key.as_ref().is_some_and(|key| page.shows(key))
                && let Some(key) = &self.key
            {
                self.journal.titles.insert(key.clone(), title.clone());
            }
        }
    }

    pub(super) fn receive_undo_detail(&mut self, id: u64, result: Result<TagChange, String>) {
        if let Some(dialog) = &mut self.journal.dialog
            && matches!(dialog.mutation, TagMutation::Undo { id: expected, .. } if id == expected)
            && dialog.undo_detail.is_none()
        {
            dialog.undo_detail = Some(result);
        }
    }
}

impl Journal {
    fn title<'a>(&'a self, model: &Model, key: &'a AlbumKey) -> &'a str {
        self.search_title(model, key).unwrap_or(&key.title)
    }

    fn search_title<'a>(&'a self, model: &Model, key: &'a AlbumKey) -> Option<&'a str> {
        if library_album(model, key).is_some() {
            return Some(&key.title);
        }
        match self.titles.get(key) {
            Some(title) => (!title.is_empty()).then_some(title),
            None => Some(&key.title),
        }
    }
}

impl ChangePage {
    fn shows(&self, key: &AlbumKey) -> bool {
        self.show
            && (self.key == *key
                || (self.key.directory == key.directory
                    && (self.before == key.title || self.after.as_ref() == Some(&key.title))))
    }
}

fn latest_change(model: &Model) -> u64 {
    model
        .tag_changes
        .as_ref()
        .and_then(|changes| changes.first())
        .map_or(0, |change| change.id)
}

fn find_change(model: &Model, id: u64) -> Option<&TagChange> {
    model
        .tag_changes
        .as_ref()
        .and_then(|changes| changes.iter().find(|change| change.id == id))
}

fn library_album<'a>(model: &'a Model, key: &AlbumKey) -> Option<&'a Album> {
    model
        .albums
        .as_ref()?
        .iter()
        .find(|album| &album.key == key)
}

impl App {
    pub(super) fn tag_navigation(&mut self, view: &View) {
        if matches!(self.view, View::FixTags(_))
            && let Some(action) = self.tags.leave(&self.model)
        {
            self.dispatch(action);
        }
        if let View::FixTags(key) = view {
            self.tags.open(key);
        }
    }

    pub(super) fn update_tags(&mut self) {
        if self.model.connected
            && matches!(self.view, View::FixTags(_))
            && let Some(action) = self
                .tags
                .next_search(&self.model)
                .or_else(|| self.tags.load_tracks())
        {
            self.dispatch(action);
        }
    }

    pub(super) fn tags_page(&mut self, ui: &mut Ui, key: &AlbumKey) {
        page_title(ui, "Fix tags");
        let model = &self.model;
        let tags = &mut self.tags;
        let search = tags.search(model);
        let songs = search.map_or_else(
            || library_album(model, key).map_or(0, |album| album.tracks.len()),
            |search| search.songs,
        );
        let mut stop = None;
        let undo = egui::ScrollArea::vertical()
            .id_salt(("fix-tags", key))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} – {} · {}",
                        key.artist,
                        tags.journal.title(model, key),
                        song_count(songs)
                    ))
                    .weak(),
                );
                ui.label(write_notice(model.can_write_tags));
                ui.add_space(theme::PLAYER_GAP);

                if let Some((origin, error)) = &tags.journal.error
                    && origin == key
                {
                    ui.label(RichText::new(error).color(theme::error()));
                }
                let result_undo = if let Some((id, _)) = tags.result_page() {
                    tags.change_card(ui, model, key, id)
                } else {
                    stop = tags.search_card(ui, model, key);
                    None
                };
                tags.recent_changes(ui, model, key).or(result_undo)
            })
            .inner;
        if let Some(id) = stop {
            self.dispatch(Action::CancelTags(id));
        }
        if let Some(action) = undo {
            self.dispatch(action);
        }
    }

    pub(super) fn tag_dialog(&mut self, ctx: &egui::Context) {
        let tags = &mut self.tags;
        let Some(mut dialog) = tags.journal.dialog.take() else {
            return;
        };
        if !tags.confirmation_valid(&self.model, &dialog) {
            return;
        }
        // egui remembers a modal's size by ID, and the two dialogs differ in height.
        let id = match dialog.mutation {
            TagMutation::Apply { .. } => "tag-write-dialog",
            TagMutation::Undo { .. } => "tag-undo-dialog",
        };
        let modal =
            egui::Modal::new(egui::Id::unique(id)).frame(theme::dialog_frame(&ctx.global_style()));
        let response = modal.show(ctx, |ui| {
            ui.set_width(theme::DIALOG_WIDTH);
            ui.label(theme::bold(&dialog.heading).size(theme::DIALOG_TITLE_SIZE));
            ui.add(Label::new(&dialog.album).wrap());
            if !dialog.edition.is_empty() {
                ui.label(&dialog.edition);
            }
            if !dialog.counts.is_empty() {
                ui.add(Label::new(&dialog.counts).wrap());
            }
            if matches!(dialog.mutation, TagMutation::Undo { .. }) {
                match &dialog.undo_detail {
                    None => {
                        ui.label("Loading…");
                    }
                    Some(Err(error)) => {
                        ui.label(RichText::new(error).color(theme::error()));
                    }
                    Some(Ok(detail)) => {
                        egui::ScrollArea::vertical()
                            .max_height(theme::TAG_UNDO_DETAILS_HEIGHT)
                            .show(ui, |ui| {
                                for file in detail.files.iter().filter(|file| file.can_undo()) {
                                    ui.add(Label::new(theme::bold(&file.path)).wrap());
                                    for change in undo_changes(file) {
                                        ui.add(Label::new(change).wrap());
                                    }
                                    ui.add_space(theme::TABLE_ROW_GAP);
                                }
                            });
                    }
                }
            }
            ui.label(match dialog.mutation {
                TagMutation::Apply { .. } => {
                    "Audio, covers and other tags stay as they are. You can undo this later."
                }
                TagMutation::Undo { .. } => "Audio, covers and other tags stay as they are.",
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (confirm, can_confirm) = match dialog.mutation {
                    TagMutation::Apply { .. } => ("Write tags", true),
                    TagMutation::Undo { .. } => ("Undo", matches!(dialog.undo_detail, Some(Ok(_)))),
                };
                let accepted = ui
                    .add_enabled(
                        can_confirm,
                        Button::new(RichText::new(confirm).color(theme::on_accent()))
                            .fill(theme::accent()),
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
            return;
        }
        tags.journal.dialog = Some(dialog);
        if accepted && let Some(action) = tags.confirm(&self.model) {
            self.dispatch(action);
        }
    }
}

impl State {
    fn search_card(&mut self, ui: &mut Ui, model: &Model, key: &AlbumKey) -> Option<u64> {
        let connected = model.connected && model.can_fix_tags;
        let can_search = connected && (!model.can_write_tags || self.can_change(model));
        if self.wanted.is_some() {
            ui.label(if model.can_write_tags && !can_search {
                "Waiting for tag changes to finish…"
            } else {
                "Waiting for another tag search to finish…"
            });
            return None;
        }
        let search = self.search(model);
        if let Some(search) = search
            && search.skipped > 0
        {
            let excluded = if search.skipped == 1 { "is" } else { "are" };
            ui.label(format!(
                "{} could not be read and {excluded} left out.",
                song_count(search.skipped)
            ));
        }
        let retry = match search.map(|search| (search.state, search)) {
            Some((TagState::Searching, search)) => {
                let mut stop = false;
                group_card(ui, |ui| {
                    let counts = (search.total > 0).then_some((search.done, search.total));
                    let text = counts.map_or_else(
                        || "Asking MusicBrainz…".to_owned(),
                        |(done, total)| format!("Asking MusicBrainz… {done} of {total} editions"),
                    );
                    stop = progress(ui, &text, counts, connected);
                });
                return stop.then_some(search.id);
            }
            Some((TagState::Done, search)) if search.albums.is_empty() => {
                ui.label("No matching album found. Try other words below.");
                false
            }
            Some((TagState::Done, search)) => {
                self.selected = results(ui, search, self.selected);
                self.show_preview(ui, model, key, search);
                model.can_write_tags
                    && self.latest_change != latest_change(model)
                    && search_again(
                        ui,
                        Some("Tags have changed. Refresh this preview before writing."),
                        can_search,
                    )
            }
            Some((TagState::Failed, search)) => search_again(ui, Some(&search.error), can_search),
            Some((TagState::Cancelled, _)) => search_again(ui, Some(CANCELLED), can_search),
            None if self.start == Some(Start::InFlight)
                || (self.start == Some(Start::AwaitingStatus) && self.id.is_some()) =>
            {
                ui.label("Asking MusicBrainz…");
                return None;
            }
            None => search_again(ui, self.notice.as_deref(), can_search),
        };
        if let Some(query) = self.manual.show(ui, can_search) {
            self.request(query);
        } else if retry {
            self.request(self.last_query.clone().unwrap_or(TagQuery::FromTags));
        }
        None
    }

    fn show_preview(&mut self, ui: &mut Ui, model: &Model, key: &AlbumKey, search: &TagSearch) {
        let Some(index) = self.selected else { return };
        let tracks = match self.tracks.get(&index) {
            Some(Tracks::Loaded(tracks)) => tracks,
            Some(Tracks::Failed(error)) => {
                ui.label(error);
                return;
            }
            _ => {
                if model.can_write_tags && self.latest_change == latest_change(model) {
                    ui.add_enabled(false, Button::new("Write tags"));
                }
                ui.label("Loading songs…");
                return;
            }
        };
        let mut write = false;
        let counts = Preview::count(tracks);
        let mutation = self.apply_mutation(model);
        preview(ui, tracks, counts, model.can_write_tags, |ui| {
            if let Some(notice) = other_album_notice(model, key, tracks) {
                ui.label(notice);
            }
            if !model.can_write_tags || self.latest_change != latest_change(model) {
                return;
            }
            if counts.reported > 0 {
                write = ui
                    .add_enabled(
                        mutation.is_some() && counts.writable(),
                        Button::new(format!("Write {}", song_count(counts.reported))),
                    )
                    .clicked();
            } else if counts.complete && counts.refused == 0 {
                ui.label("Everything already matches.");
            }
        });
        if write {
            self.journal.dialog = self.write_confirmation(model, key, search);
        }
    }

    fn write_confirmation(
        &self,
        model: &Model,
        key: &AlbumKey,
        search: &TagSearch,
    ) -> Option<Confirmation> {
        let mutation @ TagMutation::Apply { proposal, .. } = self.apply_mutation(model)? else {
            return None;
        };
        let Tracks::Loaded(tracks) = self.tracks.get(&proposal)? else {
            return None;
        };
        let counts = Preview::count(tracks);
        if !counts.writable() {
            return None;
        }
        let proposal = search
            .albums
            .iter()
            .find_map(|album| proposal_in(album, self.selected))?;
        // The album group describes its best edition, which may have a different title.
        let tags = &tracks
            .songs
            .iter()
            .find(|song| song.refused.is_empty() && song.changes.unwrap_or(0) > 0)?
            .new;
        let mut label = format!("{} – {}", tags.album_artist, tags.album);
        if !tags.year.is_empty() {
            label.push_str(&format!(" ({})", tags.year));
        }
        let mut summary = counts.summary();
        if let Some(notice) = other_album_notice(model, key, tracks) {
            summary.push('\n');
            summary.push_str(&notice);
        }
        Some(Confirmation {
            mutation,
            preview: self.preview_key(model),
            page: ChangePage {
                key: key.clone(),
                before: self.journal.title(model, key).to_owned(),
                after: Some(tags.album.clone()),
                show: true,
            },
            heading: format!("Write tags to {}?", song_count(counts.reported)),
            album: label,
            edition: edition_label(proposal),
            counts: summary,
            undo_detail: None,
            focus_cancel: true,
        })
    }

    fn change_card(
        &mut self,
        ui: &mut Ui,
        model: &Model,
        key: &AlbumKey,
        id: u64,
    ) -> Option<Action> {
        let change = change_detail(model, id);
        let mut undo = None;
        group_card(ui, |ui| {
            if model.tag_changes.is_none() {
                ui.label("Waiting for tag change details…");
                return;
            }
            if let Some(change) = find_change(model, id).filter(|change| change.running) {
                ui.label(format!("Writing tags… {} of {}", change.done, change.total));
                let fraction = change.done as f32 / change.total.max(1) as f32;
                ui.scope(|ui| {
                    ui.visuals_mut().extreme_bg_color = theme::surface();
                    ui.add(egui::ProgressBar::new(fraction).desired_height(theme::PLAYER_GAP));
                });
                return;
            }
            let can_change = self.can_change(model);
            let Some(change) = change else {
                if search_again(
                    ui,
                    Some("The details of this change are no longer available."),
                    can_change && model.can_fix_tags,
                ) {
                    self.request(TagQuery::FromTags);
                }
                return;
            };
            ui.label(format!("Wrote {}.", song_count(change.written)));
            if change.skipped > 0 || change.conflict > 0 {
                ui.label(format!(
                    "{} skipped · {} in conflict",
                    change.skipped, change.conflict
                ));
            }
            for file in &change.files {
                if matches!(file.status.as_str(), "skipped" | "conflict") {
                    let reason = match file.reason.as_str() {
                        "in use" => "in use: stop the music and search again",
                        "" => file.status.as_str(),
                        reason => reason,
                    };
                    ui.add(Label::new(format!("{} · {reason}", file.path)).wrap());
                }
            }
            ui.horizontal(|ui| {
                if let Some(change) = find_change(model, id) {
                    undo = self.undo_button(ui, model, key, change, can_change);
                }
                if ui
                    .add_enabled(
                        can_change && model.can_fix_tags,
                        Button::new("Search again"),
                    )
                    .clicked()
                {
                    self.request(TagQuery::FromTags);
                }
            });
        });
        undo
    }

    fn recent_changes(&mut self, ui: &mut Ui, model: &Model, key: &AlbumKey) -> Option<Action> {
        let changes = model
            .tag_changes
            .as_ref()
            .filter(|changes| !changes.is_empty())?;
        let mut undo = None;
        ui.add_space(theme::PLAYER_GAP);
        group_card(ui, |ui| {
            ui.label(theme::bold("Recent changes"));
            for change in changes.iter().take(5) {
                ui.horizontal_wrapped(|ui| {
                    let date = chrono::DateTime::from_timestamp(change.created, 0).map_or_else(
                        || format!("Unix time {}", change.created),
                        |time| {
                            time.with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M")
                                .to_string()
                        },
                    );
                    ui.label(format!(
                        "{date} · {} · {}",
                        change.label,
                        song_count(change.written)
                    ));
                    if change.undo_of.is_some() {
                        ui.label("undo");
                    }
                    if change.running {
                        ui.label("writing…");
                    } else if !change.can_undo && change.written > 0 {
                        ui.label("undone");
                    }
                    if let Some(action) =
                        self.undo_button(ui, model, key, change, self.can_change(model))
                    {
                        undo = Some(action);
                    }
                });
            }
        });
        undo
    }

    fn undo_button(
        &mut self,
        ui: &mut Ui,
        model: &Model,
        key: &AlbumKey,
        change: &TagChange,
        enabled: bool,
    ) -> Option<Action> {
        if !change.can_undo
            || change.undoable() == 0
            || !ui.add_enabled(enabled, Button::new("Undo")).clicked()
        {
            return None;
        }
        Some(self.open_undo(model, key, change))
    }

    fn open_undo(&mut self, model: &Model, key: &AlbumKey, change: &TagChange) -> Action {
        let undoable = change.undoable();
        let after = self
            .journal
            .result
            .as_ref()
            .filter(|(id, page)| *id == change.id && page.key.directory == key.directory)
            .map(|(_, page)| page.before.clone());
        self.journal.dialog = Some(Confirmation {
            mutation: TagMutation::Undo {
                id: change.id,
                undoable,
            },
            preview: self.preview_key(model),
            page: ChangePage {
                key: key.clone(),
                before: self.journal.title(model, key).to_owned(),
                after,
                show: true,
            },
            heading: format!("Put the old tags back on {}?", song_count(undoable)),
            album: change.label.clone(),
            edition: String::new(),
            counts: String::new(),
            undo_detail: None,
            focus_cancel: true,
        });
        Action::LoadTagChange(change.id)
    }
}

fn change_detail(model: &Model, id: u64) -> Option<&TagChange> {
    model.tag_change.as_ref().filter(|change| change.id == id)
}

fn write_notice(can_write: bool) -> &'static str {
    if can_write {
        "Nothing is written until you confirm."
    } else {
        "Preview only: nothing is written to your files."
    }
}

fn search_again(ui: &mut Ui, message: Option<&str>, enabled: bool) -> bool {
    if let Some(message) = message {
        ui.label(message);
    }
    ui.add_enabled(enabled, Button::new("Search again"))
        .clicked()
}

fn results(ui: &mut Ui, search: &TagSearch, selected: Option<usize>) -> Option<usize> {
    let mut next = selected;
    group_card(ui, |ui| {
        radio_style(ui, |ui| {
            for album in &search.albums {
                let Some(best) = album.proposals.first() else {
                    continue;
                };
                if album_radio(
                    ui,
                    album,
                    best,
                    search.songs,
                    proposal_in(album, selected).is_some(),
                ) {
                    next = Some(best.index);
                }
                if album.proposals.len() > 1
                    && let Some(proposal) = proposal_in(album, selected)
                {
                    egui::ComboBox::from_id_salt(("edition", best.index))
                        .selected_text(edition_label(proposal))
                        .truncate()
                        .show_ui(ui, |ui| {
                            for proposal in &album.proposals {
                                ui.selectable_value(
                                    &mut next,
                                    Some(proposal.index),
                                    edition_label(proposal),
                                );
                            }
                        });
                }
            }
        });
        if let Some(proposal) = search
            .albums
            .iter()
            .find_map(|album| proposal_in(album, next))
        {
            proposal_notices(ui, proposal, search.ambiguous);
        }
    });
    if next != selected {
        ui.ctx().request_repaint();
    }
    next
}

fn proposal_in(album: &TagAlbum, selected: Option<usize>) -> Option<&TagProposal> {
    album
        .proposals
        .iter()
        .find(|proposal| Some(proposal.index) == selected)
}

fn album_radio(
    ui: &mut Ui,
    album: &TagAlbum,
    best: &TagProposal,
    songs: usize,
    selected: bool,
) -> bool {
    let name = format!(
        "{}%  {} – {}",
        best.similarity.floor(),
        album.artist,
        album.title
    );
    let count = format!("{} of {}", best.pairs, song_count(songs));
    let detail = if album.year.is_empty() {
        count
    } else {
        format!("{} · {count}", album.year)
    };
    ui.allocate_ui_with_layout(
        vec2(ui.available_width(), theme::TABLE_HEADER_HEIGHT),
        Layout::right_to_left(Align::Center),
        |ui| {
            ui.label(RichText::new(detail).weak());
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.radio(selected, &name).on_hover_text(name).clicked()
            })
            .inner
        },
    )
    .inner
}

fn edition_label(proposal: &TagProposal) -> String {
    let tracks = if proposal.tracks == 1 {
        "1 track".into()
    } else {
        format!("{} tracks", proposal.tracks)
    };
    let percent = format!("{}%", proposal.similarity.floor());
    [
        proposal.date.as_str(),
        &proposal.format,
        &proposal.country,
        &tracks,
        &percent,
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" · ")
}

fn proposal_notices(ui: &mut Ui, proposal: &TagProposal, ambiguous: bool) {
    if proposal.similarity < 75.0 {
        ui.label("Not sure: check the songs before trusting this match.");
    }
    if ambiguous {
        ui.label("Two different albums match almost equally well.");
    }
    match proposal.extra {
        0 => {}
        1 => {
            ui.label("1 of your songs is not in this edition and would stay as it is.");
        }
        n => {
            ui.label(format!(
                "{n} of your songs are not in this edition and would stay as they are."
            ));
        }
    }
    match proposal.missing {
        0 => {}
        1 => {
            ui.label("1 song of this edition is missing from your folder.");
        }
        n => {
            ui.label(format!(
                "{n} songs of this edition are missing from your folder."
            ));
        }
    }
}

fn song_count(n: usize) -> String {
    if n == 1 {
        "1 song".into()
    } else {
        format!("{n} songs")
    }
}

fn other_album_notice(model: &Model, key: &AlbumKey, tracks: &TagTracks) -> Option<String> {
    let album = library_album(model, key)?;
    let count = tracks
        .songs
        .iter()
        .filter(|song| {
            song.refused.is_empty()
                && song.changes.is_some_and(|count| count > 0)
                && !album.tracks.iter().any(|track| track.file == song.file)
        })
        .count();
    (count > 0).then(|| format!("Includes {} shown under another album.", song_count(count)))
}

const SHARED_FIELDS: usize = 9;
const FIRST_ID: usize = 5;

#[derive(Clone, Copy)]
struct Change<'a> {
    key: &'static str,
    field: &'static str,
    old: &'a str,
    new: &'a str,
}

impl Change<'_> {
    fn equal(self, a: &str, b: &str) -> bool {
        let separator = match self.field {
            "Track" | "Disc" => '/',
            "Year" => '-',
            _ => return a == b,
        };
        let number = |value: &str| {
            value
                .split(separator)
                .next()
                .unwrap_or_default()
                .trim()
                .parse::<u32>()
        };
        !a.contains("; ") && (a == b || number(a).is_ok_and(|a| number(b) == Ok(a)))
    }

    fn differs(self) -> bool {
        !self.new.trim().is_empty()
            && !(self.new == "0" && matches!(self.field, "Track" | "Disc"))
            && !self.equal(self.old, self.new)
    }

    fn visible(self) -> bool {
        self.differs() && (!self.field.starts_with("MusicBrainz ") || !self.old.is_empty())
    }

    fn label(self) -> String {
        let old = if self.old.is_empty() {
            "(empty)"
        } else {
            self.old
        };
        let new = if self.new.is_empty() {
            "(empty)"
        } else {
            self.new
        };
        format!("{}: {old} → {new}", self.field)
    }
}

fn changes<'a>(old: &'a TagValues, new: &'a TagValues) -> [Change<'a>; SHARED_FIELDS + 1] {
    [
        ("album", "Album", &old.album, &new.album),
        (
            "albumartist",
            "Album artist",
            &old.album_artist,
            &new.album_artist,
        ),
        ("artist", "Artist", &old.artist, &new.artist),
        ("year", "Year", &old.year, &new.year),
        ("disc", "Disc", &old.disc, &new.disc),
        (
            "release",
            "MusicBrainz release ID",
            &old.release,
            &new.release,
        ),
        (
            "releasegroup",
            "MusicBrainz release group ID",
            &old.release_group,
            &new.release_group,
        ),
        (
            "recording",
            "MusicBrainz recording ID",
            &old.recording,
            &new.recording,
        ),
        (
            "releasetrack",
            "MusicBrainz release track ID",
            &old.release_track,
            &new.release_track,
        ),
        ("track", "Track", &old.track, &new.track),
    ]
    .map(|(key, field, old, new)| Change {
        key,
        field,
        old,
        new,
    })
}

fn undo_changes(file: &TagChangeFile) -> Vec<String> {
    let (old, new) = (&file.old, &file.new);
    let mut ids = false;
    let mut labels = Vec::new();
    let title = Change {
        key: "title",
        field: "Title",
        old: &new.title,
        new: &old.title,
    };
    for change in std::iter::once(title).chain(changes(new, old)) {
        if change.old != change.new {
            if change.field.starts_with("MusicBrainz ") && change.new.is_empty() {
                ids = true;
            } else {
                labels.push(change.label());
            }
        }
    }
    if ids {
        labels.push("MusicBrainz IDs will be restored.".into());
    }
    labels
}

fn shared_changes(songs: &[TagSong]) -> [Option<Change<'_>>; SHARED_FIELDS] {
    let mut shared = [None; SHARED_FIELDS];
    let mut songs = songs.iter().filter(|song| song.refused.is_empty());
    if let Some(first) = songs.next() {
        if first.changes == Some(0) {
            return shared;
        }
        for (slot, change) in shared.iter_mut().zip(changes(&first.old, &first.new)) {
            *slot = change.visible().then_some(change);
        }
        for song in songs {
            if song.changes == Some(0) {
                return [None; SHARED_FIELDS];
            }
            for (slot, change) in shared.iter_mut().zip(changes(&song.old, &song.new)) {
                if slot.is_some_and(|common| change.old != common.old || change.new != common.new) {
                    *slot = None;
                }
            }
        }
    }
    shared
}

fn song_changes(song: &TagSong, shared: &[Option<Change<'_>>; SHARED_FIELDS]) -> String {
    changes(&song.old, &song.new)
        .into_iter()
        .enumerate()
        .filter(|(index, change)| {
            change.visible() && shared.get(*index).is_none_or(Option::is_none)
        })
        .map(|(_, change)| change.label())
        .collect::<Vec<_>>()
        .join(" · ")
}

#[derive(Clone, Copy, Default)]
struct Preview {
    changed: usize,
    matching: usize,
    refused: usize,
    added_ids: usize,
    reported: usize,
    complete: bool,
}

impl Preview {
    fn count(tracks: &TagTracks) -> Self {
        let mut counts = Self {
            complete: true,
            ..Self::default()
        };
        for song in &tracks.songs {
            if !song.refused.is_empty() {
                counts.refused += 1;
                continue;
            }
            let changes = changes(&song.old, &song.new);
            let mut shown_fields = changes
                .iter()
                .filter(|change| change.differs())
                .map(|change| change.key)
                .chain(title_changes(song).then_some("title"));
            let shown = shown_fields.clone().count();
            let count = song.changes.unwrap_or(shown);
            counts.changed += usize::from(count > 0);
            counts.matching += usize::from(count == 0);
            counts.reported += usize::from(song.changes.is_some_and(|count| count > 0));
            counts.complete &= match &song.fields {
                Some(fields) => {
                    song.changes == Some(shown)
                        && fields.len() == shown
                        && shown_fields.all(|key| fields.contains(key))
                }
                None => false,
            };
            if count > 0
                && changes[FIRST_ID..SHARED_FIELDS]
                    .iter()
                    .any(|change| change.old.is_empty() && change.differs())
            {
                counts.added_ids += 1;
            }
        }
        counts
    }

    fn writable(self) -> bool {
        self.complete && self.reported > 0
    }

    fn summary(self) -> String {
        let Self {
            changed, matching, ..
        } = self;
        let verb = if matching == 1 { "matches" } else { "match" };
        let mut summary = format!(
            "{} would change, {matching} already {verb}.",
            song_count(changed)
        );
        if self.refused > 0 {
            summary.push_str(&format!(" {} will be skipped.", song_count(self.refused)));
        }
        if self.added_ids > 0 {
            summary.push_str(&format!(
                " MusicBrainz IDs will be added to {}.",
                song_count(self.added_ids)
            ));
        }
        summary
    }
}

fn title_changes(song: &TagSong) -> bool {
    !song.new.title.trim().is_empty() && song.old.title != song.new.title
}

fn preview(
    ui: &mut Ui,
    tracks: &TagTracks,
    counts: Preview,
    can_write: bool,
    button: impl FnOnce(&mut Ui),
) {
    let mut summary = counts.summary();
    if counts.added_ids == 0 && !can_write && tracks.songs.iter().all(|song| song.changes.is_none())
    {
        summary.push_str(" MusicBrainz IDs would be added too.");
    }
    ui.label(RichText::new(summary).weak());
    button(ui);
    if can_write && !counts.complete {
        ui.label("The daemon did not provide a complete tag preview.");
    }

    let shared = shared_changes(&tracks.songs);
    if shared.iter().any(Option::is_some) {
        group_card(ui, |ui| {
            ui.label(theme::bold("For all songs"));
            for change in shared.iter().flatten() {
                ui.add(Label::new(change.label()).truncate());
            }
        });
    }

    let songs: Vec<_> = tracks
        .songs
        .iter()
        .filter(|song| song.refused.is_empty())
        .collect();
    let mut discs = songs
        .iter()
        .map(|song| song.new.disc.as_str())
        .chain(
            tracks
                .missing
                .iter()
                .filter_map(|track| track.split_once('-').map(|(disc, _)| disc)),
        )
        .filter(|disc| !disc.is_empty());
    let multiple_discs = discs
        .next()
        .is_some_and(|first| discs.any(|disc| disc != first));
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
        let headers = ["#", "Now", "New"].map(|text| RichText::new(text).weak());
        preview_row(ui, theme::TABLE_HEADER_HEIGHT, headers, None);
        visible_rows(
            ui,
            theme::TAG_PREVIEW_ROW_HEIGHT,
            songs.len(),
            |ui, rows| {
                for index in rows {
                    let song = songs[index];
                    let number = if multiple_discs {
                        format!("{}-{}", song.new.disc, song.new.track)
                    } else {
                        song.new.track.clone()
                    };
                    let now = if song.old.title.is_empty() {
                        RichText::new(file_name(&song.file)).weak()
                    } else {
                        RichText::new(&song.old.title)
                    };
                    let new = if title_changes(song) && song.changes != Some(0) {
                        theme::bold(&song.new.title).color(theme::accent())
                    } else {
                        RichText::new(&song.old.title).weak()
                    };
                    let detail = (song.changes != Some(0)).then(|| song_changes(song, &shared));
                    preview_row(
                        ui,
                        theme::TAG_PREVIEW_ROW_HEIGHT,
                        [RichText::new(number), now, new],
                        detail.filter(|detail| !detail.is_empty()),
                    );
                }
            },
        );
    });

    if counts.refused > 0 {
        group_card(ui, |ui| {
            ui.label(theme::bold("Will be skipped"));
            for song in tracks.songs.iter().filter(|song| !song.refused.is_empty()) {
                ui.add(Label::new(format!("{} · {}", song.file, song.refused)).wrap());
            }
        });
    }
    track_list(ui, "Not in this edition", &tracks.extra, file_name);
    track_list(ui, "Missing songs", &tracks.missing, |track| track);
}

fn preview_row(ui: &mut Ui, height: f32, cells: [RichText; 3], detail: Option<String>) {
    let (_, rect) = ui.allocate_space(vec2(ui.available_width(), height));
    let gap = ui.spacing().item_spacing.x;
    let number_width = theme::TRACK_NUMBER_WIDTH;
    let title_width = (rect.width() - number_width - gap - gap).max(0.0);
    let now_width = title_width * theme::TAG_PREVIEW_NOW_SHARE;
    let mut x = rect.left();
    let mut detail = detail;
    for (index, (text, width)) in cells
        .into_iter()
        .zip([number_width, now_width, title_width - now_width])
        .enumerate()
    {
        let cell = Rect::from_min_size(pos2(x, rect.top()), vec2(width, height));
        let mut column = ui.new_child(
            UiBuilder::new()
                .max_rect(cell)
                .layout(Layout::top_down(Align::Min)),
        );
        column.add(Label::new(text).truncate());
        if index == 2
            && let Some(detail) = detail.take()
        {
            column.add(
                Label::new(RichText::new(detail).size(theme::SMALL_FONT_SIZE).weak()).truncate(),
            );
        }
        x += width + gap;
    }
}

fn track_list(ui: &mut Ui, title: &str, tracks: &[String], label: fn(&str) -> &str) {
    if !tracks.is_empty() {
        ui.push_id(title, |ui| {
            ui.label(theme::bold(title));
            visible_rows(ui, theme::TABLE_HEADER_HEIGHT, tracks.len(), |ui, rows| {
                for index in rows {
                    let (_, rect) =
                        ui.allocate_space(vec2(ui.available_width(), theme::TABLE_HEADER_HEIGHT));
                    let mut row = ui.new_child(
                        UiBuilder::new()
                            .max_rect(rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    row.add(Label::new(label(&tracks[index])).truncate());
                }
            });
        });
    }
}

#[derive(Default)]
struct Manual {
    artist: String,
    album: String,
    release: String,
    artist_edited: bool,
    album_edited: bool,
    error: Option<&'static str>,
}

impl Manual {
    fn show(&mut self, ui: &mut Ui, can_search: bool) -> Option<TagQuery> {
        ui.add_space(theme::PLAYER_GAP);
        egui::CollapsingHeader::new("Search with other words")
            .show(ui, |ui| {
                let artist = text_field(ui, "Artist", &mut self.artist);
                let album = text_field(ui, "Album", &mut self.album);
                let release = text_field(ui, "MusicBrainz release link or ID", &mut self.release);
                self.artist_edited |= artist.changed();
                self.album_edited |= album.changed();
                if release.changed() {
                    self.error = None;
                }

                let enabled = can_search
                    && [&self.artist, &self.album, &self.release]
                        .iter()
                        .any(|text| !text.trim().is_empty());
                let enter = [artist, album, release]
                    .iter()
                    .any(|field| field.lost_focus())
                    && ui.input(|input| input.key_pressed(egui::Key::Enter));
                let clicked = ui.add_enabled(enabled, Button::new("Search")).clicked();
                let query = if enabled && (clicked || enter) {
                    self.query()
                } else {
                    None
                };
                if let Some(error) = self.error {
                    ui.label(error);
                }
                query
            })
            .body_returned
            .flatten()
    }

    fn query(&mut self) -> Option<TagQuery> {
        if self.release.trim().is_empty() {
            return Some(TagQuery::Words {
                artist: self.artist.trim().into(),
                album: self.album.trim().into(),
            });
        }
        if let Some(id) = release_id(&self.release) {
            return Some(TagQuery::Release(id.into()));
        }
        self.error = Some("That is not a MusicBrainz release link or ID.");
        None
    }
}

fn text_field(ui: &mut Ui, label: &str, text: &mut String) -> egui::Response {
    let label = ui.label(label);
    ui.text_edit_singleline(text).labelled_by(label.id)
}

fn release_id(text: &str) -> Option<&str> {
    let text = text.trim();
    let id = if text.contains('/') {
        let url = if let Some((scheme, url)) = text
            .split_once("://")
            .filter(|(scheme, _)| !scheme.contains('/'))
        {
            if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
                return None;
            }
            url
        } else {
            text.strip_prefix("//").unwrap_or(text)
        };
        let (host, path) = url.split_once('/')?;
        if !host.eq_ignore_ascii_case("musicbrainz.org")
            && !host.eq_ignore_ascii_case("www.musicbrainz.org")
        {
            return None;
        }
        path.strip_prefix("release/")?
            .split(['/', '?', '#'])
            .next()?
    } else {
        text
    };
    (id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        }))
    .then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_does_not_share_different_dates_of_one_year() {
        let mut songs = [TagSong::default(), TagSong::default()];
        for (song, date) in songs.iter_mut().zip(["1999-12-31", "1999-01-01"]) {
            song.old.year = date.into();
            song.new.year = "2000".into();
        }
        assert!(shared_changes(&songs).iter().all(Option::is_none));
    }

    #[test]
    fn preview_splits_shared_and_per_song_changes() {
        let mut songs = [TagSong::default(), TagSong::default()];
        for song in &mut songs {
            song.new.album = "New album".into();
            song.new.artist = "New artist".into();
            song.new.disc = "2".into();
            song.old.track = "01".into();
            song.new.track = "1".into();
            song.old.year = "02000".into();
            song.new.year = "2000".into();
        }
        songs[0].old.artist = "First artist".into();
        songs[1].old.artist = "Second artist".into();
        songs[0].old.disc = "01".into();
        songs[1].old.disc = "1".into();
        songs[1].new.track = "4".into();
        let shared = shared_changes(&songs);
        assert_eq!(
            shared
                .iter()
                .flatten()
                .map(|change| change.label())
                .collect::<Vec<_>>(),
            ["Album: (empty) → New album"],
        );
        assert_eq!(
            song_changes(&songs[0], &shared),
            "Artist: First artist → New artist · Disc: 01 → 2"
        );
        assert_eq!(
            song_changes(&songs[1], &shared),
            "Artist: Second artist → New artist · Disc: 1 → 2 · Track: 01 → 4"
        );
        assert!(shared_changes(&[]).iter().all(Option::is_none));
    }

    #[test]
    fn accepts_only_musicbrainz_release_ids_and_links() {
        let id = "2c589f64-1443-4882-9dd0-04e7d6248c08";
        for input in [
            id.to_owned(),
            format!("https://musicbrainz.org/release/{id}/cover-art"),
            format!("https://musicbrainz.org/release/{id}?foo=bar"),
            format!("musicbrainz.org/release/{id}?next=https://example.com"),
            format!("musicbrainz.org/release/{id}#details"),
        ] {
            assert_eq!(release_id(&input), Some(id));
        }
        for input in [
            format!("https://musicbrainz.org/release-group/{id}"),
            format!("https://example.com/release/{id}"),
            format!("https://musicbrainz.org/release/{id}junk"),
            "junk".into(),
        ] {
            assert_eq!(release_id(&input), None);
        }
    }

    #[test]
    fn cancels_late_start_for_previous_album_and_sends_waiting_query() {
        let mut state = State::default();
        let mut model = Model {
            connected: true,
            can_fix_tags: true,
            ..Model::default()
        };
        let mut key = AlbumKey {
            artist: "Artist".into(),
            title: "First".into(),
            directory: "first".into(),
        };
        state.open(&key);
        assert!(
            matches!(state.next_search(&model), Some(Action::SearchTags { only, .. }) if only.as_deref() == Some("First"))
        );

        assert!(state.leave(&model).is_none());
        key.title = "Second".into();
        state.open(&key);
        assert!(state.next_search(&model).is_none());
        assert!(matches!(state.started(Ok(7)), Some(Action::CancelTags(7))));
        assert_eq!(state.id, None);
        assert!(state.next_search(&model).is_none());

        model.tag_search = Some(status(7, TagState::Searching));
        state.receive_status(model.tag_search.as_ref());
        assert!(state.next_search(&model).is_none());

        model.tag_search = Some(status(7, TagState::Cancelled));
        state.receive_status(model.tag_search.as_ref());
        assert!(
            matches!(state.next_search(&model), Some(Action::SearchTags { only, query: TagQuery::FromTags, .. }) if only.as_deref() == Some("Second"))
        );
        assert!(state.next_search(&model).is_none());
    }

    #[test]
    fn accepts_tracks_once_and_only_for_our_search() {
        let mut state = State {
            id: Some(7),
            selected: Some(3),
            ..State::default()
        };
        assert!(matches!(
            state.load_tracks(),
            Some(Action::LoadTagTracks {
                search: 7,
                proposal: 3
            })
        ));
        state.receive_tracks(6, 3, Ok(TagTracks::default()));
        assert!(matches!(state.tracks.get(&3), Some(Tracks::Loading)));
        state.receive_tracks(7, 3, Ok(TagTracks::default()));
        assert!(matches!(state.tracks.get(&3), Some(Tracks::Loaded(_))));
        assert!(state.load_tracks().is_none());
    }

    #[test]
    fn recognises_replaced_search() {
        let mut state = State {
            id: Some(7),
            selected: Some(3),
            ..State::default()
        };
        state.receive_status(Some(&status(8, TagState::Searching)));
        assert_eq!(state.notice.as_deref(), Some(REPLACED));
        assert_eq!(state.id, None);
        assert_eq!(state.selected, None);
    }

    fn write_preview() -> (State, Model, AlbumKey) {
        let key = AlbumKey {
            directory: "records".into(),
            artist: "Artist".into(),
            title: "Original".into(),
        };
        let mut search = status(42, TagState::Done);
        search.albums.push(TagAlbum {
            title: "Another edition".into(),
            proposals: vec![TagProposal {
                index: 7,
                ..TagProposal::default()
            }],
            ..TagAlbum::default()
        });
        let model = Model {
            connected: true,
            can_fix_tags: true,
            can_write_tags: true,
            tag_search: Some(search),
            tag_changes: Some(Vec::new()),
            ..Model::default()
        };
        let mut state = State {
            key: Some(key.clone()),
            id: Some(42),
            selected: Some(7),
            ..State::default()
        };
        let mut song = TagSong {
            changes: Some(1),
            fields: Some([String::from("album")].into()),
            ..TagSong::default()
        };
        song.new.album = "Renamed".into();
        state.tracks.insert(
            7,
            Tracks::Loaded(TagTracks {
                songs: vec![song],
                ..TagTracks::default()
            }),
        );
        state.journal.dialog =
            state.write_confirmation(&model, &key, model.tag_search.as_ref().unwrap());
        (state, model, key)
    }

    #[test]
    fn confirmation_dispatches_the_previewed_search_and_edition() {
        let (mut state, model, _) = write_preview();
        let action = state.confirm(&model);
        assert!(matches!(
            action,
            Some(Action::ChangeTags {
                request: 1,
                mutation: TagMutation::Apply {
                    search: 42,
                    proposal: 7,
                    latest_change: 0
                },
            })
        ));
        state.change_started(0, Ok(100));
        assert!(state.result_page().is_none());
        state.change_started(1, Err("library is being updated".into()));
        assert_eq!(
            state.journal.error.as_ref().unwrap().1,
            "library is being updated"
        );
        assert!(state.apply_mutation(&model).is_some());
        assert!(matches!(state.tracks.get(&7), Some(Tracks::Loaded(_))));
    }

    #[test]
    fn confirmation_closes_when_search_selection_or_connection_changes() {
        let (mut state, mut model, _) = write_preview();
        state.receive_status(Some(&status(43, TagState::Done)));
        assert!(state.journal.dialog.is_none());
        assert!(state.confirm(&model).is_none());

        let (mut state, _, _) = write_preview();
        state.selected = Some(8);
        assert!(state.confirm(&model).is_none());

        let (mut state, _, _) = write_preview();
        model.connected = false;
        state.disconnect(true);
        assert!(state.journal.dialog.is_none());
        assert!(state.confirm(&model).is_none());
    }

    #[test]
    fn progress_recovers_after_reconnect_and_rename_then_undo_restores_search_title() {
        let (mut state, mut model, key) = write_preview();
        assert!(state.confirm(&model).is_some());
        state.change_started(1, Ok(10));
        assert!(state.apply_mutation(&model).is_none());
        model.tag_change = Some(TagChange {
            id: 11,
            running: true,
            ..TagChange::default()
        });
        assert!(change_detail(&model, 10).is_none());
        model.tag_change = Some(TagChange {
            id: 10,
            running: true,
            done: 1,
            total: 2,
            ..TagChange::default()
        });
        model.tag_changes = Some(vec![TagChange {
            id: 10,
            running: true,
            ..TagChange::default()
        }]);
        assert!(change_detail(&model, 10).unwrap().running);
        assert!(!state.can_change(&model));

        state.disconnect(true);
        model.connected = false;
        assert!(!state.can_change(&model));
        state.leave(&model);
        state.open(&AlbumKey {
            directory: "another".into(),
            ..key.clone()
        });
        state.open(&key);
        assert_eq!(state.result_page().map(|(id, _)| id), Some(10));
        model.connected = true;
        model.tag_search = None;
        model.tag_changes = Some(vec![TagChange {
            id: 10,
            written: 1,
            can_undo: true,
            ..TagChange::default()
        }]);
        model.tag_change = Some(TagChange {
            id: 10,
            written: 1,
            ..TagChange::default()
        });
        state.receive_change(change_detail(&model, 10).unwrap());
        assert!(!change_detail(&model, 10).unwrap().running);
        assert!(model.albums.is_none());
        assert!(state.result_page().is_some());
        let renamed = AlbumKey {
            title: "Renamed".into(),
            ..key.clone()
        };
        state.open(&renamed);
        assert_eq!(state.result_page().map(|(id, _)| id), Some(10));
        state.open(&key);
        state.request(TagQuery::FromTags);
        assert!(
            matches!(state.next_search(&model), Some(Action::SearchTags { uri, only, .. })
            if uri == "records" && only.as_deref() == Some("Renamed"))
        );

        assert!(matches!(
            state.open_undo(&model, &key, find_change(&model, 10).unwrap()),
            Action::LoadTagChange(10)
        ));
        state.receive_undo_detail(
            10,
            Ok(TagChange {
                id: 10,
                written: 1,
                can_undo: true,
                files: vec![TagChangeFile {
                    status: "written".into(),
                    ..Default::default()
                }],
                ..TagChange::default()
            }),
        );
        assert!(matches!(
            state.confirm(&model),
            Some(Action::ChangeTags {
                request: 2,
                mutation: TagMutation::Undo {
                    id: 10,
                    undoable: 1
                },
            })
        ));
        state.change_started(2, Ok(12));
        model.tag_change = Some(TagChange {
            id: 12,
            undo_of: Some(10),
            written: 1,
            ..TagChange::default()
        });
        state.receive_change(change_detail(&model, 12).unwrap());
        state.start = None;
        state.request(TagQuery::FromTags);
        assert!(
            matches!(state.next_search(&model), Some(Action::SearchTags { only, .. }) if only.as_deref() == Some("Original"))
        );
    }

    #[test]
    fn foreign_changes_disable_writing_and_old_daemons_keep_the_preview() {
        let (mut state, mut model, key) = write_preview();
        model.tag_changes = Some(vec![TagChange {
            id: 1,
            running: true,
            ..TagChange::default()
        }]);
        assert!(!state.can_change(&model));
        assert!(state.confirm(&model).is_none());
        model.tag_changes.as_mut().unwrap()[0].running = false;
        assert!(state.can_change(&model));
        assert!(state.apply_mutation(&model).is_none());
        model.can_write_tags = false;
        assert_eq!(
            write_notice(model.can_write_tags),
            "Preview only: nothing is written to your files."
        );
        assert!(
            state
                .write_confirmation(&model, &key, model.tag_search.as_ref().unwrap())
                .is_none()
        );
        assert!(state.search(&model).is_some());
    }

    #[test]
    fn preview_shows_full_old_number_text() {
        let mut song = TagSong::default();
        song.old.year = "1999-12-31".into();
        song.new.year = "2000".into();
        assert_eq!(
            song_changes(&song, &[None; SHARED_FIELDS]),
            "Year: 1999-12-31 → 2000"
        );
        song.old.year = "2001-09-24; 1997".into();
        song.new.year = "2001".into();
        song.old.track = "1/9; 2".into();
        song.new.track = "1".into();
        song.old.disc = "1/2; 3".into();
        song.new.disc = "1".into();
        assert_eq!(
            song_changes(&song, &[None; SHARED_FIELDS]),
            "Year: 2001-09-24; 1997 → 2001 · Disc: 1/2; 3 → 1 · Track: 1/9; 2 → 1"
        );
    }

    #[test]
    fn undo_waits_for_details_before_dispatching() {
        let (mut state, mut model, key) = write_preview();
        model.tag_changes = Some(vec![TagChange {
            id: 10,
            written: 2,
            can_undo: true,
            undoable: Some(1),
            ..TagChange::default()
        }]);
        let open = |state: &mut State, model: &Model| {
            assert!(matches!(
                state.open_undo(model, &key, find_change(model, 10).unwrap()),
                Action::LoadTagChange(10)
            ));
        };
        open(&mut state, &model);
        assert_eq!(
            state.journal.dialog.as_ref().unwrap().heading,
            "Put the old tags back on 1 song?"
        );
        state.receive_undo_detail(11, Err("another change".into()));
        assert!(state.journal.dialog.as_ref().unwrap().undo_detail.is_none());
        assert!(state.confirm(&model).is_none());

        open(&mut state, &model);
        state.receive_undo_detail(10, Err("no such change".into()));
        let dialog = state.journal.dialog.as_ref().unwrap();
        assert!(matches!(&dialog.undo_detail, Some(Err(error)) if error == "no such change"));
        assert!(state.confirmation_valid(&model, dialog));
        assert!(state.confirm(&model).is_none());

        open(&mut state, &model);
        let file = TagChangeFile {
            path: "records/second-copy/one.flac".into(),
            can_undo: Some(true),
            old: TagValues {
                title: "Original title".into(),
                year: "1999-12-31; 1998".into(),
                release: "old-release".into(),
                release_group: "old-group".into(),
                release_track: "old-track".into(),
                ..TagValues::default()
            },
            new: TagValues {
                title: "Updated title".into(),
                year: "2000-01-01; 2000".into(),
                disc: "1".into(),
                recording: "recording".into(),
                release: "release".into(),
                release_group: "group".into(),
                release_track: "track".into(),
                ..TagValues::default()
            },
            ..Default::default()
        };
        assert_eq!(
            undo_changes(&file),
            [
                "Title: Updated title → Original title",
                "Year: 2000-01-01; 2000 → 1999-12-31; 1998",
                "Disc: 1 → (empty)",
                "MusicBrainz release ID: release → old-release",
                "MusicBrainz release group ID: group → old-group",
                "MusicBrainz release track ID: track → old-track",
                "MusicBrainz IDs will be restored.",
            ]
        );
        state.receive_undo_detail(
            10,
            Ok(TagChange {
                id: 10,
                undoable: Some(1),
                files: vec![file],
                ..TagChange::default()
            }),
        );
        assert!(state.confirmation_valid(&model, state.journal.dialog.as_ref().unwrap()));
        model.tag_changes.as_mut().unwrap()[0].undoable = Some(2);
        assert!(!state.confirmation_valid(&model, state.journal.dialog.as_ref().unwrap()));
        assert!(state.confirm(&model).is_none());
    }

    #[test]
    fn missing_result_details_do_not_block_searches() {
        let (mut state, mut model, key) = write_preview();
        assert!(state.confirm(&model).is_some());
        state.change_started(1, Ok(10));
        model.tag_search = None;
        assert!(state.result_page().is_some());
        assert!(state.can_change(&model));
        state.open(&AlbumKey {
            directory: "another".into(),
            ..key.clone()
        });
        assert!(state.next_search(&model).is_some());
        model.tag_change = Some(TagChange {
            id: 10,
            running: true,
            ..TagChange::default()
        });
        state.start = None;
        state.open(&key);
        state.request(TagQuery::FromTags);
        assert!(state.next_search(&model).is_some());
    }

    #[test]
    fn search_again_uses_old_title_while_old_album_exists() {
        let (mut state, mut model, key) = write_preview();
        assert!(state.confirm(&model).is_some());
        state.change_started(1, Ok(10));
        model.tag_change = Some(TagChange {
            id: 10,
            written: 9,
            skipped: 1,
            ..TagChange::default()
        });
        state.receive_change(change_detail(&model, 10).unwrap());
        model.albums = Some(std::sync::Arc::new(vec![crate::mpd::Album {
            key: key.clone(),
            hint: String::new(),
            year: String::new(),
            tracks: Vec::new(),
            duration: 0.0,
        }]));
        state.request(TagQuery::FromTags);
        assert!(
            matches!(state.next_search(&model), Some(Action::SearchTags { only, .. })
                if only.as_deref() == Some("Original"))
        );
    }

    #[test]
    fn write_confirmation_mentions_writable_songs_outside_open_album() {
        let (mut state, mut model, key) = write_preview();
        let Some(Tracks::Loaded(tracks)) = state.tracks.get_mut(&7) else {
            panic!("expected preview");
        };
        tracks.songs[0].file = "records/other.flac".into();
        tracks.songs.push(TagSong {
            file: "records/refused.flac".into(),
            refused: "unsupported".into(),
            changes: Some(1),
            ..TagSong::default()
        });
        tracks.songs.push(TagSong {
            file: "records/matches.flac".into(),
            changes: Some(0),
            fields: Some(Default::default()),
            ..TagSong::default()
        });
        let search = model.tag_search.as_ref().unwrap();
        let notice = "Includes 1 song shown under another album.";
        assert!(
            !state
                .write_confirmation(&model, &key, search)
                .unwrap()
                .counts
                .contains(notice)
        );
        model.albums = Some(std::sync::Arc::new(vec![crate::mpd::Album {
            key: key.clone(),
            hint: String::new(),
            year: String::new(),
            tracks: Vec::new(),
            duration: 0.0,
        }]));
        assert!(
            state
                .write_confirmation(&model, &key, search)
                .unwrap()
                .counts
                .contains(notice)
        );
    }

    #[test]
    fn preview_requires_exact_reported_fields() {
        let mut tracks = TagTracks {
            songs: vec![TagSong {
                new: TagValues {
                    title: "New title".into(),
                    recording: "new-id".into(),
                    ..TagValues::default()
                },
                changes: Some(2),
                fields: Some(["title", "recording"].map(String::from).into()),
                ..TagSong::default()
            }],
            ..TagTracks::default()
        };
        assert!(Preview::count(&tracks).writable());
        tracks.songs[0].fields = Some(["artist", "recording"].map(String::from).into());
        let counts = Preview::count(&tracks);
        assert!(!counts.complete);
        assert!(!counts.writable());

        tracks.songs[0].fields = Some(Default::default());
        tracks.songs[0].changes = Some(0);
        assert!(!Preview::count(&tracks).complete);
        tracks.songs[0].fields = None;
        assert!(!Preview::count(&tracks).complete);
        tracks.songs[0].changes = Some(2);
        assert!(!Preview::count(&tracks).writable());
    }

    #[test]
    fn preview_counts_new_ids_refusals_and_equivalent_spelling() {
        let mut tracks = TagTracks {
            songs: (0..3).map(|_| TagSong::default()).collect(),
            ..TagTracks::default()
        };
        let [identified, matching, refused] = tracks.songs.as_mut_slice() else {
            unreachable!()
        };
        identified.new.recording = "new-id".into();
        identified.changes = Some(1);
        identified.fields = Some([String::from("recording")].into());
        assert!(song_changes(identified, &[None; SHARED_FIELDS]).is_empty());
        matching.old.track = " 01/9".into();
        matching.new.track = "1".into();
        matching.old.year = "02000-01-01".into();
        matching.new.year = "2000".into();
        assert!(song_changes(matching, &[None; SHARED_FIELDS]).is_empty());
        matching.changes = Some(0);
        matching.fields = Some(Default::default());
        refused.refused = "unsupported".into();
        refused.changes = Some(0);
        let counts = Preview::count(&tracks);
        assert_eq!(
            (
                counts.changed,
                counts.matching,
                counts.refused,
                counts.added_ids
            ),
            (1, 1, 1, 1)
        );
        assert!(counts.writable());
        tracks.songs[0].old.recording = "different-id".into();
        assert!(
            song_changes(&tracks.songs[0], &[None; SHARED_FIELDS])
                .contains("different-id → new-id")
        );
        tracks.songs[0].changes = Some(2);
        assert!(!Preview::count(&tracks).writable());
    }

    fn status(id: u64, state: TagState) -> TagSearch {
        TagSearch {
            id,
            state,
            done: 0,
            total: 0,
            error: String::new(),
            artist: String::new(),
            album: String::new(),
            songs: 0,
            skipped: 0,
            ambiguous: false,
            albums: Vec::new(),
        }
    }
}
