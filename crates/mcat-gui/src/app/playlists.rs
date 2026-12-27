use std::ops::Range;

use eframe::egui::{
    self, Align, Align2, CornerRadius, Layout, Rect, RichText, Sense, Ui, UiBuilder, Vec2, pos2,
    vec2,
};

use super::{
    App, IconButton, NowPlayingBars, PlayButton, PlaylistData, View,
    albums::{Header, count_text, page_header},
    covers::CoverImage,
    format_time, menu_item, queue,
};
use crate::{
    mpd::{Action, CoverKey, Playback, PlaylistPlay, PlaylistTrack, Source},
    theme::{self, icons as icon},
};

pub(super) enum Dialog {
    Rename {
        from: String,
        to: String,
    },
    Delete(String),
    /// Adds `files` to a playlist that does not exist yet (MPD's `playlistadd` creates it).
    AddNew {
        name: String,
        files: Vec<String>,
    },
}

pub(super) struct Drag {
    pub from: usize,
    /// Insertion point in the list as it was before the move: 0 is above the first row.
    pub slot: usize,
}

enum Pick {
    Existing(String),
    New,
}

enum MoreMenu {
    Rename,
    Delete,
}

pub(super) struct Row {
    pub current: bool,
    pub playing: bool,
    pub show_album: bool,
    pub editable: bool,
    pub show_remove: bool,
    pub dragging: bool,
    pub drag_active: bool,
}

/// The index the row must have afterwards for `playlistmove`, or `None` when it stays put.
pub(super) fn move_destination(from: usize, slot: usize) -> Option<usize> {
    let to = if slot > from { slot - 1 } else { slot };
    (to != from).then_some(to)
}

/// The insertion point nearest to the pointer, given where the first drawn row starts.
pub(super) fn slot_at(
    pointer_y: f32,
    first_top: f32,
    first_row: usize,
    pitch: f32,
    len: usize,
) -> usize {
    let slot = first_row as f32 + (pointer_y - first_top) / pitch;
    slot.round().clamp(0.0, len as f32) as usize
}

fn name_error(name: &str, existing: &[String]) -> Option<&'static str> {
    let name = name.trim();
    if name.starts_with('.') || name.contains(['/', '\\']) {
        return Some("Names can't contain / or \\ or start with a dot");
    }
    existing
        .iter()
        .any(|existing| existing == name)
        .then_some("A playlist with this name already exists")
}

fn valid_name(name: &str, existing: &[String]) -> bool {
    !name.trim().is_empty() && name_error(name, existing).is_none()
}

impl App {
    pub(super) fn open_new_playlist(&mut self, ui: &Ui) {
        self.new_playlist.get_or_insert_default();
        ui.memory_mut(|memory| memory.request_focus(new_playlist_id()));
    }

    pub(super) fn new_playlist_field(&mut self, ui: &mut Ui) {
        let Some(name) = &mut self.new_playlist else {
            return;
        };
        let response = ui.add(
            egui::TextEdit::singleline(name)
                .id(new_playlist_id())
                .hint_text("Playlist name")
                .desired_width(f32::INFINITY),
        );
        let error = name_error(name, &self.model.playlists);
        if let Some(error) = error.filter(|_| !name.trim().is_empty()) {
            ui.label(
                RichText::new(error)
                    .size(theme::SMALL_FONT_SIZE)
                    .color(theme::error()),
            );
        }
        if !response.lost_focus() {
            return;
        }
        // Escape or a click elsewhere cancels; Enter on an invalid name keeps the field.
        if !ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            self.new_playlist = None;
        } else if !valid_name(name, &self.model.playlists) {
            response.request_focus();
        } else {
            let name = name.trim().to_owned();
            // Any library song works as the seed `CreatePlaylist` needs.
            let seed = self
                .model
                .albums
                .as_ref()
                .and_then(|albums| albums.first())
                .map(|album| album.cover_uri().to_owned());
            self.new_playlist = None;
            self.dispatch(Action::CreatePlaylist { name, seed });
        }
    }

    pub(super) fn playlists_changed(&mut self, playlists: Vec<String>) {
        self.model.playlists = playlists;
        let Some((from, to)) = &self.renamed else {
            return;
        };
        if !self.model.playlists.contains(to) {
            return;
        }
        if let Some(queue::Context {
            source: Source::Playlist(name),
            ..
        }) = &mut self.state.context
            && name == from
        {
            name.clone_from(to);
            self.state_dirty = true;
        }
        for view in self.history.iter_mut().chain([&mut self.view]) {
            if matches!(view, View::Playlist(name) if name == from) {
                *view = View::Playlist(to.clone());
            }
        }
        self.renamed = None;
        self.watching = None;
    }

    pub(super) fn playlist_page(&mut self, ui: &mut Ui, name: &str) {
        if self.model.connected && self.watching.as_deref() != Some(name) {
            self.watching = Some(name.to_owned());
            self.dispatch(Action::WatchPlaylist(name.to_owned()));
        }
        let Some(mut data) = self.model.playlist.take() else {
            loading(ui, "Loading playlist…");
            return;
        };
        if data.name == name {
            self.playlist_content(ui, &mut data);
        } else {
            loading(ui, "Loading playlist…");
        }
        self.model.playlist = Some(data);
    }

    fn playlist_content(&mut self, ui: &mut Ui, data: &mut PlaylistData) {
        let Some(tracks) = &mut data.tracks else {
            ui.label("This playlist no longer exists");
            return;
        };
        let name = data.name.as_str();
        let mut keys = Vec::new();
        for key in tracks.iter().map(|track| &track.cover) {
            if keys.len() == 4 {
                break;
            }
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        let top = keys
            .iter()
            .find_map(|key| self.covers.get(key).map(|cover| cover.gradient_top))
            .unwrap_or(theme::surface());
        let header = Header {
            top,
            eyebrow: "PLAYLIST",
            title: name,
            details: count_text(
                tracks.len(),
                tracks.iter().map(|track| track.duration).sum(),
            ),
            chip: None,
        };
        page_header(ui, header, |art, size, rect| {
            self.playlist_cover(art, size, rect, &keys);
        });

        ui.add_space(theme::PLAYER_GAP);
        self.playlist_actions(ui, name, tracks);
        ui.add_space(theme::PLAYER_GAP);
        self.playlist_table(ui, name, tracks);
    }

    /// 2x2 mosaic of the first distinct covers, one cover alone, or the placeholder.
    fn playlist_cover(&mut self, art: &mut Ui, size: f32, rect: Rect, keys: &[CoverKey]) {
        for key in keys {
            self.request_cover(art, rect, key);
        }
        let usable = keys
            .iter()
            .filter(|key| self.covers.has_art(key))
            .collect::<Vec<_>>();
        if usable.len() < 2 {
            let cover = usable.first().and_then(|key| self.covers.get(key));
            art.add(CoverImage {
                size,
                cover,
                initial: None,
            });
            return;
        }
        let (rect, _) = art.allocate_exact_size(Vec2::splat(size), Sense::hover());
        let painter = art.painter();
        painter.add(theme::ALBUM_CARD_SHADOW.as_shape(rect, theme::CARD));
        painter.rect_filled(rect, theme::CARD, theme::surface());
        let half = size / 2.0;
        let outer = theme::CARD;
        for index in 0..4 {
            let quadrant = Rect::from_min_size(
                rect.min + vec2((index % 2) as f32 * half, (index / 2) as f32 * half),
                Vec2::splat(half),
            );
            // Only the corners on the mosaic's outline are rounded.
            let radius = CornerRadius {
                nw: if index == 0 { outer.nw } else { 0 },
                ne: if index == 1 { outer.ne } else { 0 },
                sw: if index == 2 { outer.sw } else { 0 },
                se: if index == 3 { outer.se } else { 0 },
            };
            self.covers
                .paint(art, usable[index % usable.len()], quadrant, radius);
        }
    }

    fn playlist_actions(&mut self, ui: &mut Ui, name: &str, tracks: &[PlaylistTrack]) {
        let keep = self.keep_files();
        ui.horizontal(|ui| {
            let enabled = self.model.connected && !tracks.is_empty();
            let play = |mode| Action::PlayPlaylist {
                name: name.to_owned(),
                mode,
                keep: keep.clone(),
            };
            if ui
                .add_enabled(
                    enabled,
                    PlayButton {
                        playing: false,
                        size: theme::ALBUM_PLAY_SIZE,
                    },
                )
                .clicked()
            {
                self.dispatch(play(PlaylistPlay::All));
            }
            if ui
                .add_enabled(enabled, IconButton(icon::SHUFFLE, "Shuffle play", false))
                .clicked()
            {
                self.dispatch(play(PlaylistPlay::Shuffled));
            }
            if ui
                .add_enabled(enabled, IconButton(icon::LIST_PLUS, "Add to queue", false))
                .clicked()
            {
                self.play_next(tracks.iter().map(|track| track.file.clone()).collect());
            }
            let more = ui.add_enabled(
                self.model.connected,
                IconButton(icon::ELLIPSIS, "More", false),
            );
            let choice = egui::Popup::menu(&more)
                .width(theme::MENU_WIDTH)
                .show(|ui| {
                    if menu_item(ui, Some(icon::PENCIL), "Rename", true).clicked() {
                        return Some(MoreMenu::Rename);
                    }
                    menu_item(ui, Some(icon::TRASH), "Delete", true)
                        .clicked()
                        .then_some(MoreMenu::Delete)
                })
                .and_then(|popup| popup.inner);
            self.dialog = match choice {
                Some(MoreMenu::Rename) => Some(Dialog::Rename {
                    from: name.to_owned(),
                    to: name.to_owned(),
                }),
                Some(MoreMenu::Delete) => Some(Dialog::Delete(name.to_owned())),
                None => self.dialog.take(),
            };
        });
    }

    fn playlist_table(&mut self, ui: &mut Ui, name: &str, tracks: &mut Vec<PlaylistTrack>) {
        let show_album = ui.available_width() >= theme::ALBUM_COLUMN_MIN_TABLE;
        track_table_header(ui, show_album, true);

        let pitch = theme::TRACK_ROW_HEIGHT + theme::TABLE_ROW_GAP;
        let dragging = self.drag.as_ref().map(|drag| drag.from);
        let (mut remove, mut play) = (None, None);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
            egui::ScrollArea::vertical()
                .id_salt(("playlist", name))
                .show_rows(ui, theme::TRACK_ROW_HEIGHT, tracks.len(), |ui, rows| {
                    let first_top = ui.cursor().top();
                    for index in rows.clone() {
                        let track = &tracks[index];
                        let state = Row {
                            current: self.model.connected && self.model.song.file == track.file,
                            playing: self.model.status.state == Playback::Playing,
                            show_album,
                            editable: self.model.connected,
                            show_remove: true,
                            dragging: dragging == Some(index),
                            drag_active: dragging.is_some(),
                        };
                        let (row, removed) = track_row(ui, track, index, &state);
                        if row.drag_started() && self.model.connected {
                            self.drag = Some(Drag {
                                from: index,
                                slot: index,
                            });
                        }
                        if removed {
                            remove = Some(index);
                        } else if self.model.connected && row.double_clicked() {
                            play = Some(index);
                        }
                        self.track_context_menu(&row, &track.file);
                    }
                    if let Some(drag) = &mut self.drag
                        && let Some(pointer) = ui.input(|input| input.pointer.latest_pos())
                    {
                        drag.slot = slot_at(pointer.y, first_top, rows.start, pitch, tracks.len());
                        let clip = ui.clip_rect();
                        let towards = if pointer.y < clip.top() + theme::DRAG_EDGE {
                            1.0
                        } else if pointer.y > clip.bottom() - theme::DRAG_EDGE {
                            -1.0
                        } else {
                            0.0
                        };
                        if towards != 0.0 {
                            ui.scroll_with_delta(vec2(0.0, towards * theme::DRAG_SCROLL_SPEED));
                            ui.ctx().request_repaint();
                        }
                        let y = first_top + (drag.slot as f32 - rows.start as f32) * pitch
                            - theme::TABLE_ROW_GAP / 2.0;
                        ui.painter().hline(
                            ui.max_rect().x_range(),
                            y,
                            egui::Stroke::new(theme::DROP_LINE_WIDTH, theme::accent()),
                        );
                    }
                });
        });

        if let Some(index) = remove {
            tracks.remove(index);
            self.dispatch(Action::RemoveFromPlaylist {
                name: name.to_owned(),
                index,
            });
        }
        if let Some(index) = play {
            self.dispatch(Action::PlayPlaylist {
                name: name.to_owned(),
                mode: PlaylistPlay::From(index),
                keep: self.keep_files(),
            });
        }
        self.finish_drag(ui, name, tracks);
    }

    fn finish_drag(&mut self, ui: &Ui, name: &str, tracks: &mut Vec<PlaylistTrack>) {
        let Some(drag) = &self.drag else {
            return;
        };
        let cancelled = ui.input(|input| input.key_pressed(egui::Key::Escape));
        if ui.input(|input| input.pointer.any_down()) && !cancelled {
            return;
        }
        let (from, slot) = (drag.from, drag.slot);
        self.drag = None;
        let Some(to) = move_destination(from, slot).filter(|_| !cancelled) else {
            return;
        };
        if from >= tracks.len() {
            return;
        }
        // Show the new order right away; the daemon's change event confirms it.
        let track = tracks.remove(from);
        tracks.insert(to, track);
        self.dispatch(Action::MoveInPlaylist {
            name: name.to_owned(),
            from,
            to,
        });
    }

    pub(super) fn add_to_playlist_button(&mut self, ui: &mut Ui, files: Vec<String>) {
        let button = ui.add_enabled(
            self.model.connected,
            IconButton(icon::PLAYLIST, "Add to playlist", false),
        );
        let pick = egui::Popup::menu(&button)
            .width(theme::MENU_WIDTH)
            .show(|ui| self.playlist_choices(ui))
            .and_then(|popup| popup.inner);
        self.apply_pick(pick, files);
    }

    pub(super) fn song_rows(
        &mut self,
        ui: &mut Ui,
        tracks: &[PlaylistTrack],
        rows: Range<usize>,
        show_album: bool,
    ) {
        for index in rows {
            let track = &tracks[index];
            let state = Row {
                current: self.model.connected && self.model.song.file == track.file,
                playing: self.model.status.state == Playback::Playing,
                show_album,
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
    }

    pub(super) fn track_context_menu(&mut self, row: &egui::Response, file: &str) {
        if !self.model.connected {
            return;
        }
        let (mut pick, mut queue) = (None, false);
        row.context_menu(|ui| {
            if menu_item(ui, Some(icon::LIST_PLUS), "Add to queue", true).clicked() {
                queue = true;
                ui.close();
            }
            let label = (
                theme::icon(icon::PLAYLIST, theme::OUTPUT_ICON_SIZE),
                "Add to playlist",
            );
            ui.menu_button(label, |ui| pick = self.playlist_choices(ui));
        });
        if queue {
            self.play_next(vec![file.to_owned()]);
        }
        self.apply_pick(pick, vec![file.to_owned()]);
    }

    fn playlist_choices(&self, ui: &mut Ui) -> Option<Pick> {
        ui.set_min_width(theme::MENU_WIDTH);
        let picked = egui::ScrollArea::vertical()
            .max_height(theme::MENU_MAX_HEIGHT)
            .show(ui, |ui| {
                self.model
                    .playlists
                    .iter()
                    .find(|name| menu_item(ui, Some(icon::PLAYLIST), name, true).clicked())
                    .cloned()
            })
            .inner;
        if let Some(name) = picked {
            return Some(Pick::Existing(name));
        }
        if !self.model.playlists.is_empty() {
            ui.separator();
        }
        menu_item(ui, Some(icon::PLUS), "New playlist…", true)
            .clicked()
            .then_some(Pick::New)
    }

    fn apply_pick(&mut self, pick: Option<Pick>, files: Vec<String>) {
        match pick {
            Some(Pick::Existing(name)) => self.dispatch(Action::AddToPlaylist { name, files }),
            Some(Pick::New) => {
                self.dialog = Some(Dialog::AddNew {
                    name: String::new(),
                    files,
                });
            }
            None => {}
        }
    }

    pub(super) fn dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        let existing = &self.model.playlists;
        let connected = self.model.connected;
        let modal = egui::Modal::new(egui::Id::unique("playlist-dialog"))
            .frame(theme::dialog_frame(&ctx.global_style()));
        let response = modal.show(ctx, |ui| {
            ui.set_width(theme::DIALOG_WIDTH);
            let (title, confirm) = match dialog {
                Dialog::Delete(name) => {
                    ui.label(theme::bold("Delete playlist?").size(theme::DIALOG_TITLE_SIZE));
                    ui.label(format!(
                        "“{name}” will be deleted. Its songs stay in the library."
                    ));
                    ("Delete", connected)
                }
                Dialog::Rename { from, to } => {
                    ui.label(theme::bold("Rename playlist").size(theme::DIALOG_TITLE_SIZE));
                    let valid = name_field(ui, to, existing) && to.trim() != from;
                    ("Rename", connected && valid)
                }
                Dialog::AddNew { name, .. } => {
                    ui.label(theme::bold("New playlist").size(theme::DIALOG_TITLE_SIZE));
                    ("Create", connected && name_field(ui, name, existing))
                }
            };
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let accepted = ui.add_enabled(confirm, egui::Button::new(title)).clicked()
                    || confirm && ui.input(|input| input.key_pressed(egui::Key::Enter));
                let cancelled = ui.button("Cancel").clicked();
                (accepted, cancelled)
            })
            .inner
        });
        let dismissed = response.should_close();
        let (accepted, cancelled) = response.inner;
        if accepted {
            let Some(dialog) = self.dialog.take() else {
                return;
            };
            self.confirm(dialog);
        } else if cancelled || dismissed {
            self.dialog = None;
        }
    }

    fn confirm(&mut self, dialog: Dialog) {
        match dialog {
            Dialog::Rename { from, to } => {
                let to = to.trim().to_owned();
                self.renamed = Some((from.clone(), to.clone()));
                self.dispatch(Action::RenamePlaylist { from, to });
            }
            Dialog::Delete(name) => {
                let page = View::Playlist(name.clone());
                self.history.retain(|view| *view != page);
                if self.view == page {
                    self.view = self.history.pop().unwrap_or(View::Home);
                }
                self.dispatch(Action::DeletePlaylist(name));
            }
            Dialog::AddNew { name, files } => {
                let name = name.trim().to_owned();
                self.dispatch(Action::AddToPlaylist { name, files });
            }
        }
    }
}

fn new_playlist_id() -> egui::Id {
    egui::Id::unique("new-playlist-name")
}

fn loading(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).color(theme::secondary()));
}

/// A name box with its validation message; returns whether the name can be used.
fn name_field(ui: &mut Ui, name: &mut String, existing: &[String]) -> bool {
    let response = ui.add(
        egui::TextEdit::singleline(name)
            .hint_text("Playlist name")
            .desired_width(f32::INFINITY),
    );
    if !response.has_focus() && !response.lost_focus() {
        response.request_focus();
    }
    if let Some(error) = name_error(name, existing).filter(|_| !name.trim().is_empty()) {
        ui.label(
            RichText::new(error)
                .size(theme::SMALL_FONT_SIZE)
                .color(theme::error()),
        );
    }
    valid_name(name, existing)
}

/// Number, title, album, duration and the hover action.
pub(super) fn track_table_header(ui: &mut Ui, show_album: bool, show_remove: bool) {
    let (_, header) = ui.allocate_space(vec2(ui.available_width(), theme::TABLE_HEADER_HEIGHT));
    let columns = track_columns(header, show_album, show_remove);
    let font = egui::FontId::proportional(theme::SMALL_FONT_SIZE);
    let painter = ui.painter();
    for (position, align, label, shown) in [
        (columns[0].center(), Align2::CENTER_CENTER, "#", true),
        (columns[1].left_center(), Align2::LEFT_CENTER, "Title", true),
        (
            columns[2].left_center(),
            Align2::LEFT_CENTER,
            "Album",
            show_album,
        ),
        (
            columns[3].right_center(),
            Align2::RIGHT_CENTER,
            "Duration",
            true,
        ),
    ] {
        if shown {
            painter.text(position, align, label, font.clone(), theme::secondary());
        }
    }
    painter.hline(header.x_range(), header.bottom(), theme::divider());
}

fn track_columns(rect: Rect, show_album: bool, show_remove: bool) -> [Rect; 5] {
    let inner = rect.shrink2(vec2(theme::ALBUM_CARD_PADDING, 0.0));
    let number = inner.left() + theme::TRACK_NUMBER_WIDTH;
    let action = if show_remove {
        inner.right() - theme::ROW_ACTION_WIDTH
    } else {
        inner.right()
    };
    let duration = action - theme::TRACK_DURATION_WIDTH;
    let album_width = if show_album {
        (duration - number) * theme::ALBUM_COLUMN_SHARE
    } else {
        0.0
    };
    let album = (duration - album_width).max(number);
    let band = |from: f32, to: f32| Rect::from_x_y_ranges(from..=to.max(from), inner.y_range());
    [
        band(inner.left(), number),
        band(number, album),
        band(album, duration.max(album)),
        band(duration, action),
        band(action, inner.right()),
    ]
}

pub(super) fn track_row(
    ui: &mut Ui,
    track: &PlaylistTrack,
    index: usize,
    state: &Row,
) -> (egui::Response, bool) {
    let (_, rect) = ui.allocate_space(vec2(ui.available_width(), theme::TRACK_ROW_HEIGHT));
    let id = ui.make_persistent_id(("track-row", index));
    let sense = if state.editable {
        Sense::click_and_drag()
    } else {
        Sense::click()
    };
    let response = ui.interact(rect, id, sense);
    response.widget_info(|| {
        let label = if state.current {
            format!("Current track, {}", track.title)
        } else {
            track.title.clone()
        };
        egui::WidgetInfo::labeled(egui::Role::Button, true, label)
    });
    let hot = ui.rect_contains_pointer(rect) && !state.drag_active;
    if hot || state.dragging || response.has_focus() {
        ui.painter()
            .rect_filled(rect, theme::CARD, theme::elevated());
    }
    let [number, title, album, duration, action] =
        track_columns(rect, state.show_album, state.show_remove);
    let font = egui::FontId::proportional(theme::SMALL_FONT_SIZE);
    if state.current {
        let mut bars = ui.new_child(UiBuilder::new().max_rect(Rect::from_center_size(
            number.center(),
            Vec2::splat(theme::BARS_SIZE),
        )));
        bars.add(NowPlayingBars {
            playing: state.playing,
        });
    } else {
        ui.painter().text(
            number.center(),
            Align2::CENTER_CENTER,
            index + 1,
            font.clone(),
            theme::secondary(),
        );
    }
    ui.painter().text(
        duration.right_center(),
        Align2::RIGHT_CENTER,
        format_time(track.duration),
        font,
        theme::secondary(),
    );

    let has_artist = !track.artist.is_empty();
    let mut text_height = ui.text_style_height(&egui::TextStyle::Body);
    if has_artist {
        text_height += theme::TABLE_ROW_GAP
            + ui.fonts_mut(|fonts| {
                fonts.row_height(&egui::FontId::proportional(theme::SMALL_FONT_SIZE))
            });
    }
    let text_rect = Rect::from_min_max(
        pos2(title.left(), title.center().y - text_height / 2.0),
        title.max,
    );
    let mut text = ui.new_child(
        UiBuilder::new()
            .id_salt(("title", index))
            .max_rect(text_rect)
            .layout(Layout::top_down(Align::Min)),
    );
    text.shrink_clip_rect(title);
    text.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
    text.style_mut().interaction.selectable_labels = false;
    let color = if state.current {
        theme::accent()
    } else {
        theme::text()
    };
    text.add(egui::Label::new(RichText::new(&track.title).color(color)).truncate());
    if has_artist {
        text.add(
            egui::Label::new(
                RichText::new(&track.artist)
                    .size(theme::SMALL_FONT_SIZE)
                    .color(theme::secondary()),
            )
            .truncate(),
        );
    }
    if state.show_album {
        let mut label = ui.new_child(
            UiBuilder::new()
                .id_salt(("album", index))
                .max_rect(album.shrink2(vec2(theme::PLAYER_GAP, 0.0)))
                .layout(Layout::left_to_right(Align::Center)),
        );
        label.shrink_clip_rect(album);
        label.style_mut().interaction.selectable_labels = false;
        label.add(
            egui::Label::new(RichText::new(&track.album).color(theme::secondary())).truncate(),
        );
    }

    let removed = state.show_remove && state.editable && hot && {
        let button = Rect::from_center_size(action.center(), Vec2::splat(theme::CONTROL_SIZE));
        let mut overlay =
            ui.new_child(UiBuilder::new().id_salt(("remove", index)).max_rect(button));
        overlay
            .add(IconButton(icon::X, "Remove from playlist", false))
            .clicked()
    };
    (response, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_destination_accounts_for_the_removed_row() {
        assert_eq!(move_destination(3, 3), None);
        assert_eq!(move_destination(3, 4), None);
        assert_eq!(move_destination(3, 0), Some(0));
        assert_eq!(move_destination(3, 2), Some(2));
        assert_eq!(move_destination(0, 5), Some(4));
        assert_eq!(move_destination(0, 1), None);
    }

    #[test]
    fn moving_matches_what_the_line_showed() {
        // Dragging "c" onto the line above "a", and "a" onto the line below "c".
        let apply = |mut list: Vec<char>, from, slot| {
            if let Some(to) = move_destination(from, slot) {
                let item = list.remove(from);
                list.insert(to, item);
            }
            list
        };
        assert_eq!(apply(vec!['a', 'b', 'c'], 2, 0), ['c', 'a', 'b']);
        assert_eq!(apply(vec!['a', 'b', 'c'], 0, 3), ['b', 'c', 'a']);
        assert_eq!(apply(vec!['a', 'b', 'c'], 1, 2), ['a', 'b', 'c']);
    }

    #[test]
    fn slot_is_the_nearest_row_boundary() {
        // Rows start at y=100 with a 50 px pitch; the first drawn row is #10.
        assert_eq!(slot_at(100.0, 100.0, 10, 50.0, 100), 10);
        assert_eq!(slot_at(120.0, 100.0, 10, 50.0, 100), 10);
        assert_eq!(slot_at(130.0, 100.0, 10, 50.0, 100), 11);
        assert_eq!(slot_at(0.0, 100.0, 1, 50.0, 100), 0);
        assert_eq!(slot_at(9000.0, 100.0, 10, 50.0, 12), 12);
    }

    #[test]
    fn names_are_validated_before_sending() {
        let existing = ["Mix".to_owned()];
        assert!(valid_name("Road trip", &existing));
        assert!(!valid_name("  ", &existing));
        assert!(!valid_name("Mix", &existing));
        assert!(!valid_name("a/b", &existing));
        assert!(!valid_name(".hidden", &existing));
    }

    #[test]
    fn long_playlists_only_draw_visible_rows() -> std::io::Result<()> {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = App::new(&ctx)?;
        app.model.connected = true;
        app.model.playlist = Some(PlaylistData {
            name: "Mix".into(),
            tracks: Some(
                (0..600)
                    .map(|index| PlaylistTrack {
                        file: format!("{index}.mp3"),
                        title: format!("Song {index:03}"),
                        artist: "Artist".into(),
                        album: "Album".into(),
                        duration: 200.0,
                        cover: CoverKey::Song(format!("{index}.mp3")),
                    })
                    .collect(),
            ),
        });
        app.view = View::Playlist("Mix".into());
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
                ..Default::default()
            },
            |ui| app.draw(ui),
        );
        output.textures_delta.clear();
        let texts = output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(texts.iter().any(|text| text == "Song 000"));
        assert!(!texts.iter().any(|text| text == "Song 599"));
        assert!(texts.iter().any(|text| text == "PLAYLIST"));
        Ok(())
    }
}
