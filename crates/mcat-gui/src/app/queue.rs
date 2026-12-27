use std::{fs, path::PathBuf, time::Instant};

use eframe::egui::{
    self, Align, Align2, CursorIcon, Layout, Rect, RichText, Sense, Ui, UiBuilder, Vec2, pos2, vec2,
};
use serde::{Deserialize, Serialize};

use super::{
    App, IconButton, NowPlayingBars, TOAST_DURATION, View, format_time,
    playlists::{Drag, move_destination, slot_at},
};
use crate::{
    mpd::{Action, QueueSong, Source},
    theme::{self, icons as icon},
};

/// What the queue was loaded from. MPD only has one queue, so "playing from" is remembered by the
/// ids of the songs the context put there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Context {
    pub source: Source,
    pub ids: Vec<u32>,
}

/// GUI state that survives restarts (`gui-state.json`).
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct State {
    pub queue_open: bool,
    pub context: Option<Context>,
    /// Songs added with "Add to queue", so they are not mistaken for part of the context.
    pub manual: Vec<u32>,
}

impl State {
    pub fn load() -> Self {
        // Unit tests must not depend on the developer's own GUI state.
        if cfg!(test) {
            return Self::default();
        }
        path()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = path() else {
            return;
        };
        // Losing the remembered context is harmless, so write errors are ignored.
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string(self) {
            let _ = fs::write(path, json);
        }
    }

    /// Queue positions of the manually queued songs that still wait after the current one.
    pub fn pending(&self, queue: &[QueueSong], current: Option<usize>) -> Vec<usize> {
        let first = current.map_or(0, |current| current + 1);
        (first..queue.len())
            .filter(|&index| self.manual.contains(&queue[index].id))
            .collect()
    }

    /// Whether the queue is still exactly the context, ignoring manually queued songs.
    pub fn matches(&self, queue: &[QueueSong]) -> bool {
        self.context.as_ref().is_some_and(|context| {
            queue
                .iter()
                .filter(|song| !self.manual.contains(&song.id))
                .map(|song| song.id)
                .eq(context.ids.iter().copied())
        })
    }

    /// Forgets what the queue no longer reflects; returns whether anything changed.
    pub fn reconcile(&mut self, queue: &[QueueSong]) -> bool {
        let manual = self.manual.len();
        self.manual
            .retain(|id| queue.iter().any(|song| song.id == *id));
        let mut changed = manual != self.manual.len();
        if self.context.is_some() && !self.matches(queue) {
            self.context = None;
            changed = true;
        }
        changed
    }
}

fn path() -> Option<PathBuf> {
    let dir = match std::env::var_os("MCAT_GUI_STATE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => {
            let dirs = directories::BaseDirs::new()?;
            // Only Linux has a state directory.
            dirs.state_dir()
                .unwrap_or_else(|| dirs.data_local_dir())
                .join("music-cat")
        }
    };
    Some(dir.join("gui-state.json"))
}

enum Item {
    Header { title: String, clear: bool },
    Song(usize),
}

impl Item {
    fn song(&self) -> Option<usize> {
        match self {
            Self::Song(index) => Some(*index),
            Self::Header { .. } => None,
        }
    }
}

struct RowState {
    current: bool,
    playing: bool,
    dragging: bool,
    drag_active: bool,
    connected: bool,
}

enum RowAction {
    Play,
    Remove,
}

impl App {
    pub(super) fn current_index(&self) -> Option<usize> {
        let id = self.model.song.id?;
        self.model.queue.iter().position(|song| song.id == id)
    }

    /// Files of the manual songs still pending, to put back when a context replaces the queue.
    pub(super) fn keep_files(&self) -> Vec<String> {
        self.state
            .pending(&self.model.queue, self.current_index())
            .into_iter()
            .map(|index| self.model.queue[index].file.clone())
            .collect()
    }

    pub(super) fn play_next(&mut self, files: Vec<String>) {
        if files.is_empty() || !self.model.connected {
            return;
        }
        let pending = self
            .state
            .pending(&self.model.queue, self.current_index())
            .len();
        self.dispatch(Action::PlayNext { files, pending });
        self.toast = Some(("Added to queue".into(), Instant::now() + TOAST_DURATION / 2));
    }

    /// The "Playing from" line under the artist, with the page it links to.
    pub(super) fn playing_from(&self) -> Option<(String, Option<View>)> {
        if self.model.song.title.is_empty() {
            return None;
        }
        Some(
            match self.state.context.as_ref().map(|context| &context.source) {
                Some(Source::Album(key)) => (
                    format!("Playing from Album · {}", key.title),
                    Some(View::Album(key.clone())),
                ),
                Some(Source::Artist(name)) => (
                    format!("Playing from Artist · {name}"),
                    Some(View::Artist(name.clone())),
                ),
                Some(Source::Playlist(name)) => (
                    format!("Playing from Playlist · {name}"),
                    Some(View::Playlist(name.clone())),
                ),
                None => ("Playing from Queue".into(), None),
            },
        )
    }

    fn queue_items(&self) -> Vec<Item> {
        let queue = &self.model.queue;
        let current = self.current_index();
        let pending = self.state.pending(queue, current);
        let header = |title: &str, clear| Item::Header {
            title: title.to_owned(),
            clear,
        };
        let mut items = Vec::new();
        if let Some(current) = current {
            items.push(header("Now playing", false));
            items.push(Item::Song(current));
        }
        if !pending.is_empty() {
            items.push(header("Next in queue", true));
            items.extend(pending.iter().copied().map(Item::Song));
        }
        let rest = (current.map_or(0, |current| current + 1)..queue.len())
            .filter(|index| pending.binary_search(index).is_err())
            .collect::<Vec<_>>();
        if !rest.is_empty() {
            items.push(match self.state.context.as_ref().map(|c| &c.source) {
                Some(Source::Album(key)) => header(&format!("Next from {}", key.title), false),
                Some(Source::Artist(name) | Source::Playlist(name)) => {
                    header(&format!("Next from {name}"), false)
                }
                None => header("Next up", false),
            });
            items.extend(rest.into_iter().map(Item::Song));
        }
        items
    }

    pub(super) fn queue_panel(&mut self, ui: &mut Ui) {
        ui.label(theme::bold("Queue").size(theme::QUEUE_TITLE_SIZE));
        let items = self.queue_items();
        if items.is_empty() {
            ui.add_space(theme::PLAYER_GAP);
            ui.label(RichText::new("The queue is empty").color(theme::secondary()));
            return;
        }
        ui.add_space(theme::PLAYER_GAP);
        let pitch = theme::QUEUE_ROW_HEIGHT;
        let dragging = self.queue_drag.as_ref().map(|drag| drag.from);
        let (mut play, mut remove, mut clear) = (None, None, false);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::vertical()
                .id_salt("queue-list")
                .show_rows(ui, pitch, items.len(), |ui, rows| {
                    let first_top = ui.cursor().top();
                    for index in rows.clone() {
                        match &items[index] {
                            Item::Header {
                                title,
                                clear: clearable,
                            } => {
                                clear |= header_row(ui, title, *clearable && self.model.connected);
                            }
                            Item::Song(queue_index) => {
                                let Some(id) = self.model.queue.get(*queue_index).map(|s| s.id)
                                else {
                                    continue;
                                };
                                let state = RowState {
                                    current: self.model.song.id == Some(id),
                                    playing: self.model.status.state
                                        == crate::mpd::Playback::Playing,
                                    dragging: dragging == Some(*queue_index),
                                    drag_active: dragging.is_some(),
                                    connected: self.model.connected,
                                };
                                let (row, action) = self.queue_row(ui, *queue_index, &state);
                                if row.drag_started() && self.model.connected {
                                    self.queue_drag = Some(Drag {
                                        from: *queue_index,
                                        slot: index,
                                    });
                                }
                                match action {
                                    Some(RowAction::Remove) => remove = Some(id),
                                    Some(RowAction::Play) => play = Some(id),
                                    None => {}
                                }
                            }
                        }
                    }
                    self.queue_drag_line(ui, first_top, rows.start, items.len());
                });
        });

        if let Some(id) = play {
            self.dispatch(Action::PlayId(id));
        }
        if let Some(id) = remove {
            self.model.queue.retain(|song| song.id != id);
            self.dispatch(Action::DeleteIds(vec![id]));
        }
        if clear {
            let ids = self
                .state
                .pending(&self.model.queue, self.current_index())
                .into_iter()
                .map(|index| self.model.queue[index].id)
                .collect::<Vec<_>>();
            self.model.queue.retain(|song| !ids.contains(&song.id));
            self.dispatch(Action::DeleteIds(ids));
        }
        self.finish_queue_drag(ui, &items);
    }

    /// Follows the pointer during a drag: autoscroll near the edges and the insertion line.
    fn queue_drag_line(&mut self, ui: &mut Ui, first_top: f32, first_row: usize, len: usize) {
        let Some(drag) = &mut self.queue_drag else {
            return;
        };
        let Some(pointer) = ui.input(|input| input.pointer.latest_pos()) else {
            return;
        };
        let pitch = theme::QUEUE_ROW_HEIGHT;
        drag.slot = slot_at(pointer.y, first_top, first_row, pitch, len);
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
        let y = first_top + (drag.slot as f32 - first_row as f32) * pitch;
        ui.painter().hline(
            ui.max_rect().x_range(),
            y,
            egui::Stroke::new(theme::DROP_LINE_WIDTH, theme::accent()),
        );
    }

    fn finish_queue_drag(&mut self, ui: &Ui, items: &[Item]) {
        let Some(drag) = &self.queue_drag else {
            return;
        };
        let cancelled = ui.input(|input| input.key_pressed(egui::Key::Escape));
        if ui.input(|input| input.pointer.any_down()) && !cancelled {
            return;
        }
        let (from, slot) = (drag.from, drag.slot);
        self.queue_drag = None;
        let queue = &mut self.model.queue;
        // Dropping on a header means "before the next song".
        let target = items
            .get(slot..)
            .and_then(|items| items.iter().find_map(Item::song))
            .unwrap_or(queue.len());
        let Some(to) = move_destination(from, target).filter(|_| !cancelled) else {
            return;
        };
        if from >= queue.len() {
            return;
        }
        let song = queue.remove(from);
        let id = song.id;
        queue.insert(to, song);
        self.dispatch(Action::MoveId { id, to });
    }

    fn queue_row(
        &mut self,
        ui: &mut Ui,
        queue_index: usize,
        state: &RowState,
    ) -> (egui::Response, Option<RowAction>) {
        let (_, rect) = ui.allocate_space(vec2(ui.available_width(), theme::QUEUE_ROW_HEIGHT));
        let song = &self.model.queue[queue_index];
        let id = ui.make_persistent_id(("queue-row", song.id));
        let response = ui.interact(rect, id, Sense::click_and_drag());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, song.title.clone())
        });
        let hot = ui.rect_contains_pointer(rect) && !state.drag_active;
        if hot || state.dragging || response.has_focus() {
            ui.painter()
                .rect_filled(rect, theme::CARD, theme::elevated());
        }

        let cover = Rect::from_center_size(
            pos2(
                rect.left() + theme::QUEUE_COVER_SIZE / 2.0 + theme::CONTROL_PADDING,
                rect.center().y,
            ),
            Vec2::splat(theme::QUEUE_COVER_SIZE),
        );
        let key = song.cover.clone();
        let (title, artist, duration) = (song.title.clone(), song.artist.clone(), song.duration);
        self.request_cover(ui, cover, &key);
        let painter = ui.painter();
        painter.rect_filled(cover, theme::QUEUE_COVER_RADIUS, theme::background());
        if !self
            .covers
            .paint(ui, &key, cover, theme::QUEUE_COVER_RADIUS)
        {
            painter.text(
                cover.center(),
                Align2::CENTER_CENTER,
                icon::MUSIC_NOTE,
                theme::icon_font(theme::CONTROL_ICON_SIZE),
                theme::secondary(),
            );
        }

        let action = rect.right_center();
        let trailing = Rect::from_center_size(
            action - vec2(theme::CONTROL_SIZE / 2.0 + theme::CONTROL_PADDING, 0.0),
            Vec2::splat(theme::CONTROL_SIZE),
        );
        let text_left = cover.right() + theme::QUEUE_TEXT_GAP;
        let text_right = trailing.left() - theme::CONTROL_PADDING;
        let font = egui::FontId::proportional(theme::SMALL_FONT_SIZE);
        let mut removed = false;
        if state.connected && hot {
            let mut overlay = ui.new_child(
                UiBuilder::new()
                    .id_salt(("queue-remove", id))
                    .max_rect(trailing),
            );
            removed = overlay
                .add(IconButton(icon::X, "Remove from queue", false))
                .clicked();
        } else {
            ui.painter().text(
                trailing.right_center(),
                Align2::RIGHT_CENTER,
                format_time(duration),
                font,
                theme::secondary(),
            );
        }

        let has_artist = !artist.is_empty();
        let mut text_height = ui
            .text_style_height(&egui::TextStyle::Body)
            .max(ui.spacing().interact_size.y);
        if has_artist {
            text_height += theme::TABLE_ROW_GAP
                + ui.fonts_mut(|fonts| {
                    fonts.row_height(&egui::FontId::proportional(theme::SMALL_FONT_SIZE))
                });
        }
        let text_rect = Rect::from_min_max(
            pos2(text_left, rect.center().y - text_height / 2.0),
            pos2(
                text_right.max(text_left),
                rect.center().y + text_height / 2.0,
            ),
        );
        let mut text = ui.new_child(
            UiBuilder::new()
                .id_salt(("queue-text", id))
                .max_rect(text_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        text.shrink_clip_rect(Rect::from_x_y_ranges(text_rect.x_range(), rect.y_range()));
        text.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
        text.style_mut().interaction.selectable_labels = false;
        let color = if state.current {
            theme::accent()
        } else {
            theme::text()
        };
        text.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = theme::CONTROL_PADDING;
            if state.current {
                ui.add(NowPlayingBars {
                    playing: state.playing,
                });
            }
            ui.add(egui::Label::new(RichText::new(&title).color(color)).truncate());
        });
        if has_artist {
            text.add(
                egui::Label::new(
                    RichText::new(&artist)
                        .size(theme::SMALL_FONT_SIZE)
                        .color(theme::secondary()),
                )
                .truncate(),
            );
        }

        let action = if removed {
            Some(RowAction::Remove)
        } else if state.connected && response.double_clicked() {
            Some(RowAction::Play)
        } else {
            None
        };
        (response, action)
    }
}

/// A section title on a full-height row, with an optional "Clear" link; true when it was clicked.
fn header_row(ui: &mut Ui, title: &str, clearable: bool) -> bool {
    let (_, rect) = ui.allocate_space(vec2(ui.available_width(), theme::QUEUE_ROW_HEIGHT));
    let baseline = rect.bottom() - theme::CONTROL_PADDING;
    ui.painter().text(
        pos2(rect.left() + theme::CONTROL_PADDING, baseline),
        Align2::LEFT_BOTTOM,
        title,
        egui::FontId::proportional(theme::SECTION_FONT_SIZE),
        theme::text(),
    );
    if !clearable {
        return false;
    }
    let galley = ui.painter().layout_no_wrap(
        "Clear".into(),
        egui::FontId::proportional(theme::SMALL_FONT_SIZE),
        theme::secondary(),
    );
    let area = Rect::from_min_max(
        pos2(
            rect.right() - galley.size().x - 2.0 * theme::CONTROL_PADDING,
            baseline - galley.size().y - theme::CONTROL_PADDING,
        ),
        pos2(rect.right(), rect.bottom()),
    );
    let response = ui
        .interact(
            area,
            ui.make_persistent_id(("queue-clear", title)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Clear queue"));
    let color = if response.hovered() {
        theme::text()
    } else {
        theme::secondary()
    };
    ui.painter().galley(
        pos2(
            rect.right() - galley.size().x - theme::CONTROL_PADDING,
            baseline - galley.size().y,
        ),
        galley,
        color,
    );
    response.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpd::CoverKey;

    fn song(id: u32) -> QueueSong {
        QueueSong {
            id,
            file: format!("{id}.mp3"),
            title: format!("Song {id}"),
            artist: "Artist".into(),
            duration: 200.0,
            cover: CoverKey::Song(format!("{id}.mp3")),
        }
    }

    fn queue(ids: &[u32]) -> Vec<QueueSong> {
        ids.iter().copied().map(song).collect()
    }

    fn state(ids: &[u32], manual: &[u32]) -> State {
        State {
            queue_open: false,
            context: Some(Context {
                source: Source::Playlist("Mix".into()),
                ids: ids.to_vec(),
            }),
            manual: manual.to_vec(),
        }
    }

    #[test]
    fn context_matches_the_queue_without_manual_songs() {
        let state = state(&[1, 2, 3], &[10]);
        assert!(state.matches(&queue(&[1, 2, 3])));
        assert!(state.matches(&queue(&[1, 10, 2, 3])));
    }

    #[test]
    fn context_stops_matching_when_the_queue_changes() {
        let state = state(&[1, 2, 3], &[10]);
        assert!(!state.matches(&queue(&[1, 3])));
        assert!(!state.matches(&queue(&[1, 3, 2])));
        assert!(!state.matches(&queue(&[1, 2, 3, 4])));
        assert!(!state.matches(&queue(&[])));
        assert!(!State::default().matches(&queue(&[1])));
    }

    #[test]
    fn reconcile_drops_a_stale_context_and_gone_manual_songs() {
        let mut valid = state(&[1, 2, 3], &[10, 11]);
        assert!(valid.reconcile(&queue(&[1, 10, 2, 3])));
        assert_eq!(valid.manual, [10]);
        assert!(valid.context.is_some());
        assert!(!valid.reconcile(&queue(&[1, 10, 2, 3])));

        let mut stale = state(&[1, 2, 3], &[]);
        assert!(stale.reconcile(&queue(&[1, 2])));
        assert!(stale.context.is_none());
    }

    #[test]
    fn pending_are_the_manual_songs_after_the_current_one() {
        let state = state(&[1, 2, 3], &[10, 11]);
        let queue = queue(&[10, 1, 11, 2, 3]);
        assert_eq!(state.pending(&queue, Some(1)), [2]);
        assert_eq!(state.pending(&queue, Some(0)), [2]);
        assert_eq!(state.pending(&queue, Some(2)), Vec::<usize>::new());
        assert_eq!(state.pending(&queue, None), [0, 2]);
    }

    #[test]
    fn state_round_trips_through_json() {
        let state = state(&[1, 2], &[7]);
        let json = serde_json::to_string(&state).unwrap();
        let loaded: State = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.context, state.context);
        assert_eq!(loaded.manual, [7]);
        assert!(
            serde_json::from_str::<State>("{}")
                .unwrap()
                .context
                .is_none()
        );
    }

    #[test]
    fn artist_context_survives_reload_and_is_validated_against_the_queue() {
        let mut original = state(&[1, 2], &[7]);
        original.context.as_mut().unwrap().source = Source::Artist("Björk".into());
        let mut loaded: State =
            serde_json::from_str(&serde_json::to_string(&original).unwrap()).unwrap();
        assert_eq!(loaded.context, original.context);
        assert!(!loaded.reconcile(&queue(&[1, 7, 2])));
        assert!(loaded.reconcile(&queue(&[2, 7, 1])));
        assert!(loaded.context.is_none());
    }

    #[test]
    fn long_queues_only_draw_visible_rows() -> std::io::Result<()> {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = App::new(&ctx)?;
        app.model.connected = true;
        app.state.queue_open = true;
        app.model.queue = queue(&(1..=600).collect::<Vec<_>>());
        app.model.song.id = Some(2);
        app.model.song.title = "Song 2".into();
        app.state.manual = vec![4];
        app.state.context = None;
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
        for expected in [
            "Now playing",
            "Next in queue",
            "Next up",
            "Song 4",
            "Song 5",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected}"
            );
        }
        assert!(!texts.iter().any(|text| text == "Song 600"));
        assert!(!texts.iter().any(|text| text == "Song 1"));
        Ok(())
    }
}
