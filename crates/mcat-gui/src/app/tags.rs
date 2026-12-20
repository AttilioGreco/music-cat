use std::collections::{HashMap, hash_map::Entry};

use eframe::egui::{self, Align, Button, Label, Layout, Rect, RichText, Ui, UiBuilder, pos2, vec2};

use super::{
    App, Model, View,
    albums::{page_title, visible_rows},
    duplicates::{file_name, group_card, progress, radio_style},
};
use crate::{
    mpd::{
        Action, AlbumKey, TagAlbum, TagProposal, TagQuery, TagSearch, TagSong, TagState, TagTracks,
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
            *self = Self {
                key: Some(key.clone()),
                wanted: Some(TagQuery::FromTags),
                start: self.start,
                ..Self::default()
            };
        }
    }

    fn leave(&mut self, model: &Model) -> Option<Action> {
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

    pub(super) fn disconnect(&mut self) {
        self.wanted = None;
        self.start = None;
        self.id = None;
        self.notice = None;
        self.selected = None;
        self.tracks.clear();
    }

    fn search<'a>(&self, model: &'a Model) -> Option<&'a TagSearch> {
        model
            .tag_search
            .as_ref()
            .filter(|search| self.id == Some(search.id))
    }

    fn request(&mut self, query: TagQuery) {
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
        self.last_query = Some(query.clone());
        self.start = Some(Start::InFlight);
        Some(Action::SearchTags {
            uri: key.directory.clone(),
            only: key.title.clone(),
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
        if matches!(self.view, View::FixTags(_))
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
        let search = self.tags.search(&self.model);
        let songs = search.map_or_else(
            || {
                self.model
                    .albums
                    .as_ref()
                    .and_then(|albums| albums.iter().find(|album| &album.key == key))
                    .map_or(0, |album| album.tracks.len())
            },
            |search| search.songs,
        );
        let mut stop = None;
        egui::ScrollArea::vertical()
            .id_salt(("fix-tags", key))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} – {} · {}",
                        key.artist,
                        key.title,
                        song_count(songs)
                    ))
                    .weak(),
                );
                ui.label("Preview only: nothing is written to your files.");
                ui.add_space(theme::PLAYER_GAP);

                if let Some(search) = search
                    && search.skipped > 0
                {
                    let excluded = if search.skipped == 1 { "is" } else { "are" };
                    ui.label(format!(
                        "{} could not be read and {excluded} left out.",
                        song_count(search.skipped)
                    ));
                }

                let can_search = self.model.connected && self.model.can_fix_tags;
                let mut retry = false;
                if self.tags.wanted.is_some() {
                    ui.label("Waiting for another tag search to finish…");
                } else if let Some(search) = search {
                    match search.state {
                        TagState::Searching => {
                            group_card(ui, |ui| {
                                let counts =
                                    (search.total > 0).then_some((search.done, search.total));
                                let text = counts.map_or_else(
                                    || "Asking MusicBrainz…".to_owned(),
                                    |(done, total)| {
                                        format!("Asking MusicBrainz… {done} of {total} editions")
                                    },
                                );
                                if progress(ui, &text, counts, can_search) {
                                    stop = Some(search.id);
                                }
                            });
                            return;
                        }
                        TagState::Done if search.albums.is_empty() => {
                            ui.label("No matching album found. Try other words below.");
                        }
                        TagState::Done => {
                            self.tags.selected =
                                results(ui, search, self.tags.selected, &self.tags.tracks);
                        }
                        TagState::Failed => {
                            retry = search_again(ui, Some(&search.error), can_search)
                        }
                        TagState::Cancelled => {
                            retry = search_again(ui, Some(CANCELLED), can_search)
                        }
                    }
                } else if self.tags.start == Some(Start::InFlight)
                    || (self.tags.start == Some(Start::AwaitingStatus) && self.tags.id.is_some())
                {
                    ui.label("Asking MusicBrainz…");
                    return;
                } else {
                    retry = search_again(ui, self.tags.notice.as_deref(), can_search);
                }

                if let Some(query) = self.tags.manual.show(ui, can_search) {
                    self.tags.request(query);
                } else if retry {
                    self.tags
                        .request(self.tags.last_query.clone().unwrap_or(TagQuery::FromTags));
                }
            });
        if let Some(id) = stop {
            self.dispatch(Action::CancelTags(id));
        }
    }
}

fn search_again(ui: &mut Ui, message: Option<&str>, enabled: bool) -> bool {
    if let Some(message) = message {
        ui.label(message);
    }
    ui.add_enabled(enabled, Button::new("Search again"))
        .clicked()
}

fn results(
    ui: &mut Ui,
    search: &TagSearch,
    selected: Option<usize>,
    tracks: &HashMap<usize, Tracks>,
) -> Option<usize> {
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
    match next.and_then(|index| tracks.get(&index)) {
        Some(Tracks::Loaded(tracks)) => preview(ui, tracks),
        Some(Tracks::Failed(error)) => {
            ui.label(error);
        }
        Some(Tracks::Loading) | None if next.is_some() => {
            ui.label("Loading songs…");
        }
        _ => {}
    }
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

const SHARED_FIELDS: usize = 5;

#[derive(Clone, Copy)]
struct Change<'a> {
    field: &'static str,
    old: &'a str,
    new: &'a str,
}

impl Change<'_> {
    fn equal(self, a: &str, b: &str) -> bool {
        if matches!(self.field, "Track" | "Disc" | "Year")
            && let (Ok(a), Ok(b)) = (a.parse::<i64>(), b.parse::<i64>())
        {
            return a == b;
        }
        a == b
    }

    fn differs(self) -> bool {
        !self.equal(self.old, self.new)
    }

    fn label(self) -> String {
        let old = if self.old.is_empty() {
            "(empty)"
        } else {
            self.old
        };
        format!("{}: {old} → {}", self.field, self.new)
    }
}

fn changes(song: &TagSong) -> [Change<'_>; SHARED_FIELDS + 1] {
    let (old, new) = (&song.old, &song.new);
    [
        ("Album", &old.album, &new.album),
        ("Album artist", &old.album_artist, &new.album_artist),
        ("Artist", &old.artist, &new.artist),
        ("Year", &old.year, &new.year),
        ("Disc", &old.disc, &new.disc),
        ("Track", &old.track, &new.track),
    ]
    .map(|(field, old, new)| Change { field, old, new })
}

fn shared_changes(songs: &[TagSong]) -> [Option<Change<'_>>; SHARED_FIELDS] {
    let mut shared = [None; SHARED_FIELDS];
    if let Some((first, rest)) = songs.split_first() {
        for (slot, change) in shared.iter_mut().zip(changes(first)) {
            *slot = change.differs().then_some(change);
        }
        for song in rest {
            for (slot, change) in shared.iter_mut().zip(changes(song)) {
                if slot.is_some_and(|common| {
                    !change.equal(change.old, common.old) || !change.equal(change.new, common.new)
                }) {
                    *slot = None;
                }
            }
        }
    }
    shared
}

fn song_changes(song: &TagSong, shared: &[Option<Change<'_>>; SHARED_FIELDS]) -> String {
    changes(song)
        .into_iter()
        .enumerate()
        .filter(|(index, change)| {
            change.differs() && shared.get(*index).is_none_or(Option::is_none)
        })
        .map(|(_, change)| change.label())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn preview(ui: &mut Ui, tracks: &TagTracks) {
    let shared = shared_changes(&tracks.songs);
    if shared.iter().any(Option::is_some) {
        group_card(ui, |ui| {
            ui.label(theme::bold("For all songs"));
            for change in shared.iter().flatten() {
                ui.add(Label::new(change.label()).truncate());
            }
        });
    }

    let changed = tracks
        .songs
        .iter()
        .filter(|song| {
            song.old.title != song.new.title || changes(song).into_iter().any(Change::differs)
        })
        .count();
    let matching = tracks.songs.len() - changed;
    let verb = if matching == 1 { "matches" } else { "match" };
    ui.label(
        RichText::new(format!(
            "{} would change, {matching} already {verb}. MusicBrainz IDs would be added too.",
            song_count(changed),
        ))
        .weak(),
    );

    let mut discs = tracks
        .songs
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
            tracks.songs.len(),
            |ui, rows| {
                for index in rows {
                    let song = &tracks.songs[index];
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
                    let new = if song.old.title != song.new.title {
                        theme::bold(&song.new.title).color(theme::ACCENT)
                    } else {
                        RichText::new(&song.new.title).weak()
                    };
                    let detail = song_changes(song, &shared);
                    preview_row(
                        ui,
                        theme::TAG_PREVIEW_ROW_HEIGHT,
                        [RichText::new(number), now, new],
                        Some(detail).filter(|detail| !detail.is_empty()),
                    );
                }
            },
        );
    });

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
            ["Album: (empty) → New album", "Disc: 01 → 2"],
        );
        assert_eq!(
            song_changes(&songs[0], &shared),
            "Artist: First artist → New artist"
        );
        assert_eq!(
            song_changes(&songs[1], &shared),
            "Artist: Second artist → New artist · Track: 01 → 4"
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
            matches!(state.next_search(&model), Some(Action::SearchTags { only, .. }) if only == "First")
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
            matches!(state.next_search(&model), Some(Action::SearchTags { only, query: TagQuery::FromTags, .. }) if only == "Second")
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
