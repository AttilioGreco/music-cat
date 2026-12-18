use std::{collections::HashSet, sync::Arc};

use eframe::egui::{self, Align, Layout, Rect, RichText, Ui, UiBuilder, Vec2};

use super::{
    App, IconButton, PlayButton, View,
    albums::{Header, card_grid, card_response, card_row, page_header, page_title},
    covers::CoverImage,
    search::search_field,
};
use crate::{
    mpd::{Action, Artist, ArtistDetails, CoverKey},
    theme::{self, icons as icon},
};

type Details = Result<Arc<ArtistDetails>, String>;

#[derive(Default)]
pub(super) struct State {
    filter: String,
    revision: u64,
    requested: bool,
    details: Option<Details>,
}

impl State {
    pub fn invalidate(&mut self) {
        self.revision += 1;
        self.requested = false;
        self.details = None;
    }

    pub fn receive(&mut self, revision: u64, details: Details) {
        if revision == self.revision {
            self.details = Some(details);
        }
    }

    pub fn loaded(&self) -> bool {
        self.details.is_some()
    }
}

impl App {
    pub(super) fn artists_page(&mut self, ui: &mut Ui) {
        page_title(ui, "Artists");
        let field = ui.make_persistent_id("artists-filter");
        let changed = search_field(ui, &mut self.artists.filter, field, "Filter artists");
        ui.add_space(theme::PLAYER_GAP);

        let artists = match self.model.artists.clone() {
            Some(Ok(artists)) => artists,
            Some(Err(error)) => {
                ui.label(RichText::new(error).color(theme::ERROR));
                return;
            }
            None => {
                if self.model.connected {
                    ui.label(RichText::new("Loading artists…").color(theme::SECONDARY));
                }
                return;
            }
        };
        let filtered = filter_artists(&artists, &self.artists.filter);
        if filtered.is_empty() {
            let message = if artists.is_empty() {
                "No artists in the library"
            } else {
                "No matching artists"
            };
            ui.label(RichText::new(message).color(theme::SECONDARY));
            return;
        }
        let mut scroll = egui::ScrollArea::vertical().id_salt("artists-grid");
        if changed {
            scroll = scroll.vertical_scroll_offset(0.0);
        }
        card_grid(ui, scroll, filtered.len(), |ui, row, width| {
            card_row(
                ui,
                filtered[row].iter().copied(),
                width,
                |ui, artist, rect| {
                    self.artist_card(ui, artist, rect);
                },
            );
        });
    }

    fn artist_card(&mut self, ui: &mut Ui, artist: &Artist, rect: Rect) {
        let id = ui.make_persistent_id(&artist.name);
        let (response, _) = card_response(ui, rect, id, &artist.name);
        let inner = rect.shrink(theme::ALBUM_CARD_PADDING);
        let art = Rect::from_min_size(inner.min, Vec2::splat(inner.width()));
        let mut contents = ui.new_child(
            UiBuilder::new()
                .id_salt(id)
                .max_rect(inner)
                .layout(Layout::top_down(Align::Center)),
        );
        contents.shrink_clip_rect(rect);
        self.artist_image(
            &mut contents,
            art,
            inner.width(),
            &artist.name,
            artist.cover.as_ref(),
        );
        contents.add(
            egui::Label::new(theme::semibold(&artist.name))
                .truncate()
                .selectable(false),
        );
        if response.on_hover_text(&artist.name).clicked() {
            self.navigate(View::Artist(artist.name.clone()));
        }
    }

    pub(super) fn artist_page(&mut self, ui: &mut Ui, name: &str) {
        if self.model.connected && !self.artists.requested {
            self.artists.requested = true;
            self.dispatch(Action::LoadArtist {
                revision: self.artists.revision,
                name: name.to_owned(),
            });
        }
        let details = match self.artists.details.clone() {
            Some(Ok(details)) => details,
            result => {
                page_title(ui, name);
                if let Some(Err(error)) = result {
                    ui.label(RichText::new(error).color(theme::ERROR));
                } else if self.model.connected {
                    ui.label(RichText::new("Loading artist…").color(theme::SECONDARY));
                }
                return;
            }
        };
        let cover = details.cover.as_ref();
        let top = cover
            .and_then(|key| self.covers.get(key))
            .map_or(theme::SURFACE, |cover| cover.gradient_top);
        let album_count = details.albums.len();
        let albums = if album_count == 1 { "album" } else { "albums" };
        let song_count = details.songs;
        let songs = if song_count == 1 { "song" } else { "songs" };
        let header = Header {
            top,
            eyebrow: "ARTIST",
            title: name,
            details: format!("{album_count} {albums} · {song_count} {songs}"),
            chip: None,
        };
        page_header(ui, header, |ui, size, rect| {
            self.artist_image(ui, rect, size, name, cover);
        });
        ui.add_space(theme::PLAYER_GAP);
        ui.horizontal(|ui| {
            let enabled = self.model.connected && song_count > 0;
            let play = ui.add_enabled(
                enabled,
                PlayButton {
                    playing: false,
                    size: theme::ALBUM_PLAY_SIZE,
                },
            );
            let shuffle = ui.add_enabled(enabled, IconButton(icon::SHUFFLE, "Shuffle play", false));
            if play.clicked() || shuffle.clicked() {
                self.dispatch(Action::PlayArtist {
                    name: name.to_owned(),
                    shuffle: shuffle.clicked(),
                    keep: self.keep_files(),
                });
            }
        });
        if let Some(library) = self.model.albums.clone()
            && !details.albums.is_empty()
        {
            ui.add_space(theme::PLAYER_GAP);
            let keys: HashSet<_> = details.albums.iter().collect();
            let albums: Vec<_> = library
                .iter()
                .filter(|album| keys.contains(&album.key))
                .collect();
            card_grid(
                ui,
                egui::ScrollArea::vertical().id_salt(("artist-albums", name)),
                albums.len(),
                |ui, row, width| self.album_cards(ui, albums[row].iter().copied(), width, false),
            );
        }
    }

    fn artist_image(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        size: f32,
        name: &str,
        key: Option<&CoverKey>,
    ) {
        let cover = key.and_then(|key| {
            self.request_cover(ui, rect, key);
            self.covers.get(key)
        });
        let initial = name
            .trim()
            .chars()
            .next()
            .and_then(|c| c.to_uppercase().next());
        ui.add(CoverImage {
            size,
            cover,
            initial: Some(initial.unwrap_or('?')),
        });
    }
}

fn filter_artists<'a>(artists: &'a [Artist], filter: &str) -> Vec<&'a Artist> {
    let filter = filter.trim().to_lowercase();
    artists
        .iter()
        .filter(|artist| filter.is_empty() || artist.name.to_lowercase().contains(&filter))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artist_filter_matches_substrings_ignoring_case() {
        let artists = ["Björk", "The Björk Trio", "Other"].map(|name| Artist {
            name: name.to_owned(),
            cover: None,
        });
        let names: Vec<_> = filter_artists(&artists, "  BJÖRK ")
            .into_iter()
            .map(|artist| artist.name.as_str())
            .collect();
        assert_eq!(names, ["Björk", "The Björk Trio"]);
        assert_eq!(filter_artists(&artists, " ").len(), 3);
        assert!(filter_artists(&artists, "missing").is_empty());
    }

    #[test]
    fn artist_details_drop_stale_responses() {
        let mut state = State::default();
        let stale = state.revision;
        state.invalidate();
        state.receive(stale, Err("stale".into()));
        assert!(!state.loaded());
        state.receive(
            state.revision,
            Ok(Arc::new(ArtistDetails {
                albums: vec![],
                songs: 2,
                cover: None,
            })),
        );
        assert!(state.loaded());
    }
}
