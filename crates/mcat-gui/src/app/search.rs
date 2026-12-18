use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use eframe::egui::{self, RichText, Ui};

use super::{
    App, IconButton, View,
    playlists::{Row, track_row, track_table_header},
};
use crate::{
    mpd::{Action, Playback, SearchResults},
    theme::{self, icons as icon},
};

const DEBOUNCE: Duration = Duration::from_millis(200);

type Results = Result<Arc<SearchResults>, String>;

#[derive(Default)]
pub(super) struct State {
    pub focus: bool,
    input: String,
    revision: u64,
    due: Option<Instant>,
    results: Option<Results>,
}

impl State {
    pub fn new(query: Option<&str>) -> Self {
        let mut state = Self::default();
        if let Some(query) = query {
            state.set_query(query.to_owned(), Instant::now());
        }
        state
    }

    fn query(&self) -> Option<&str> {
        let query = self.input.trim();
        query.chars().nth(1).map(|_| query)
    }

    fn set_query(&mut self, query: String, now: Instant) {
        if self.input != query {
            self.input = query;
            self.restart(now);
        }
        self.focus = true;
    }

    pub fn restart(&mut self, now: Instant) {
        self.revision += 1;
        self.results = None;
        self.due = self.query().map(|_| now + DEBOUNCE);
    }

    fn take_request(&mut self, now: Instant) -> Option<Action> {
        if self.due.is_none_or(|due| now < due) {
            return None;
        }
        self.due = None;
        Some(Action::Search {
            revision: self.revision,
            query: self.query()?.to_owned(),
        })
    }

    pub fn receive(&mut self, revision: u64, results: Results) {
        if revision == self.revision {
            self.results = Some(results);
        }
    }

    pub fn loaded(&self) -> bool {
        self.query().is_none() || self.results.is_some()
    }
}

impl App {
    pub(super) fn search_page(&mut self, ui: &mut Ui) {
        let now = Instant::now();
        if self.dialog.is_none()
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.search.set_query(String::new(), now);
        }
        let field = ui.make_persistent_id("library-search");
        if std::mem::take(&mut self.search.focus) {
            ui.memory_mut(|memory| memory.request_focus(field));
        }
        if search_field(
            ui,
            &mut self.search.input,
            field,
            "What do you want to listen to?",
        ) {
            self.search.restart(now);
        }
        if self.model.connected {
            if let Some(action) = self.search.take_request(now) {
                self.dispatch(action);
            } else if let Some(due) = self.search.due {
                ui.ctx()
                    .request_repaint_after(due.saturating_duration_since(now));
            }
        }
        ui.add_space(theme::PLAYER_GAP);
        match self.search.results.clone() {
            Some(Ok(results)) if results.total > 0 => self.search_results(ui, &results),
            Some(Ok(_)) => {
                ui.label(
                    RichText::new(format!("No results for “{}”", self.search.input.trim()))
                        .color(theme::SECONDARY),
                );
            }
            Some(Err(error)) => {
                ui.label(RichText::new(error).color(theme::ERROR));
            }
            None if self.search.query().is_none() => {
                ui.label(RichText::new("Search your library").color(theme::SECONDARY));
            }
            None if self.model.connected => {
                ui.label(RichText::new("Searching…").color(theme::SECONDARY));
            }
            None => {}
        }
    }

    fn search_results(&mut self, ui: &mut Ui, results: &SearchResults) {
        let revision = self.search.revision;
        if !results.artists.is_empty() {
            ui.label(theme::bold("Artists").size(theme::QUEUE_TITLE_SIZE));
            let width = (theme::SEARCH_ARTIST_CHIP_WIDTH.min(ui.available_width())
                - 2.0 * ui.spacing().button_padding.x)
                .max(0.0);
            ui.horizontal_wrapped(|ui| {
                for artist in &results.artists {
                    let label = egui::WidgetText::from(artist).into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        width,
                        egui::TextStyle::Button,
                    );
                    let chip = egui::Button::new(egui::WidgetText::from(label))
                        .corner_radius(theme::PILL)
                        .fill(theme::ELEVATED);
                    if ui.add(chip).on_hover_text(artist).clicked() {
                        self.navigate(View::Artist(artist.clone()));
                    }
                }
            });
            ui.add_space(theme::PLAYER_GAP);
        }
        if let Some(library) = self.model.albums.clone() {
            let albums = results
                .albums
                .iter()
                .filter_map(|key| library.iter().find(|album| &album.key == key))
                .collect::<Vec<_>>();
            if !albums.is_empty() {
                ui.label(theme::bold("Albums").size(theme::QUEUE_TITLE_SIZE));
                egui::ScrollArea::horizontal()
                    .id_salt(("search-albums", revision))
                    .show(ui, |ui| {
                        self.album_cards(
                            ui,
                            albums.into_iter(),
                            theme::SEARCH_ALBUM_CARD_WIDTH,
                            false,
                        );
                    });
                ui.add_space(theme::PLAYER_GAP);
            }
        }
        ui.horizontal(|ui| {
            ui.label(theme::bold("Songs").size(theme::QUEUE_TITLE_SIZE));
            if results.total > results.songs.len() {
                ui.label(
                    RichText::new(format!(
                        "Showing {} of {}",
                        results.songs.len(),
                        results.total
                    ))
                    .color(theme::SECONDARY),
                );
            }
        });
        track_table_header(ui, true, false);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
            egui::ScrollArea::vertical()
                .id_salt(("search-songs", revision))
                .show_rows(
                    ui,
                    theme::TRACK_ROW_HEIGHT,
                    results.songs.len(),
                    |ui, rows| {
                        for index in rows {
                            let track = &results.songs[index];
                            let state = Row {
                                current: self.model.connected && self.model.song.file == track.file,
                                playing: self.model.status.state == Playback::Playing,
                                show_album: true,
                                editable: false,
                                show_remove: false,
                                dragging: false,
                                drag_active: false,
                            };
                            let (row, _) = track_row(ui, track, index, &state);
                            if self.model.connected && row.double_clicked() {
                                self.dispatch(Action::AddAndPlay(track.file.clone()));
                            }
                            self.track_context_menu(&row, &track.file);
                        }
                    },
                );
        });
    }
}

/// Pill-shaped text field with a clear button; returns whether the text changed.
pub(super) fn search_field(ui: &mut Ui, text: &mut String, id: egui::Id, hint: &str) -> bool {
    egui::Frame::new()
        .fill(theme::ELEVATED)
        .corner_radius(theme::PILL)
        .inner_margin(theme::SEARCH_FIELD_MARGIN)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add_sized(
                    egui::Vec2::splat(theme::CONTROL_SIZE),
                    egui::Label::new(
                        theme::icon(icon::SEARCH, theme::CONTROL_ICON_SIZE).color(theme::SECONDARY),
                    ),
                );
                let show_clear = !text.is_empty();
                let clear_width = if show_clear {
                    theme::CONTROL_SIZE + ui.spacing().item_spacing.x
                } else {
                    0.0
                };
                let width = (ui.available_width() - clear_width).max(0.0);
                let changed = ui
                    .add(
                        egui::TextEdit::singleline(text)
                            .id(id)
                            .frame(egui::Frame::NONE)
                            .min_size(egui::vec2(0.0, theme::CONTROL_SIZE))
                            .align(egui::Align2::LEFT_CENTER)
                            .desired_width(width)
                            .hint_text(hint),
                    )
                    .changed();
                let clear = show_clear && ui.add(IconButton(icon::X, "Clear", false)).clicked();
                if clear {
                    text.clear();
                    ui.memory_mut(|memory| memory.request_focus(id));
                }
                changed || clear
            })
            .inner
        })
        .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_debounces_latest_query_and_ignores_short_input() {
        let mut state = State::default();
        let start = Instant::now();
        state.set_query("é ".into(), start);
        assert!(state.take_request(start + DEBOUNCE).is_none());
        state.set_query("ér".into(), start);
        let last_edit = start + Duration::from_millis(100);
        state.set_query(" éra ".into(), last_edit);
        assert!(state.take_request(start + DEBOUNCE).is_none());
        let due = last_edit + DEBOUNCE;
        assert!(matches!(
            state.take_request(due),
            Some(Action::Search { query, .. }) if query == "éra"
        ));
        assert!(state.take_request(due).is_none());
    }

    #[test]
    fn search_drops_stale_responses_after_edits_and_clear() {
        let mut state = State::default();
        let now = Instant::now();
        state.set_query("romeo".into(), now);
        let Some(Action::Search { revision: old, .. }) = state.take_request(now + DEBOUNCE) else {
            panic!("expected first search request");
        };
        state.set_query("rome".into(), now);
        state.set_query("romeo".into(), now);
        let Some(Action::Search {
            revision: latest, ..
        }) = state.take_request(now + DEBOUNCE)
        else {
            panic!("expected latest search request");
        };
        state.receive(old, Ok(Arc::new(SearchResults::default())));
        assert!(!state.loaded());
        state.receive(latest, Ok(Arc::new(SearchResults::default())));
        assert!(state.results.as_ref().is_some_and(Result::is_ok));
        state.set_query(String::new(), now);
        state.receive(latest, Ok(Arc::new(SearchResults::default())));
        assert!(state.results.is_none());
        assert!(state.take_request(now + DEBOUNCE).is_none());
    }
}
