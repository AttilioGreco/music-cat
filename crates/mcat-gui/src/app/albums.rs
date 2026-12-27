use std::ops::Range;

use crate::theme::icons as icon;
use chrono::Timelike;
use eframe::egui::{
    self, Align, Align2, Color32, Layout, Rect, RichText, Sense, Ui, UiBuilder, Vec2, Widget, pos2,
    vec2,
};

use super::{App, IconButton, NowPlayingBars, PlayButton, View, covers::CoverImage, format_time};
use crate::{
    mpd::{Action, Album, AlbumKey, AlbumQueue, CoverKey, Playback, Track},
    theme,
};

const REDO_FIXED: &str = "Also redo albums already fixed";

pub(super) fn greeting() -> &'static str {
    match chrono::Local::now().hour() {
        5..12 => "Good morning",
        12..18 => "Good afternoon",
        _ => "Good evening",
    }
}

impl App {
    pub(super) fn home(&mut self, ui: &mut Ui) {
        page_title(ui, greeting());
        ui.add_space(theme::SECTION_GAP);
        let show_all = ui
            .horizontal(|ui| {
                ui.label(theme::bold("Albums").size(theme::QUEUE_TITLE_SIZE));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.link("Show all").clicked()
                })
                .inner
            })
            .inner;
        if show_all {
            self.navigate(View::Albums);
        }

        let Some(albums) = self.library(ui) else {
            return;
        };
        let albums = &albums[..albums.len().min(12)];
        let width = theme::ALBUM_CARD_MIN;
        egui::ScrollArea::horizontal()
            .id_salt("home-albums")
            .show(ui, |ui| self.album_cards(ui, albums.iter(), width, true));
    }

    pub(super) fn albums(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            page_title(ui, "Albums");
            if self.model.can_queue_tags {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let queue = ui.add_enabled(
                        self.model.connected,
                        egui::Button::new("Fix tags of all albums"),
                    );
                    if queue.clicked() {
                        self.tag_all_dialog = true;
                    }
                });
            }
        });
        ui.add_space(theme::SECTION_GAP);
        let Some(albums) = self.library(ui) else {
            return;
        };

        card_grid(
            ui,
            Some(egui::ScrollArea::vertical().id_salt("album-grid")),
            albums.len(),
            |ui, row, width| self.album_cards(ui, albums[row].iter(), width, true),
        );
    }

    pub(super) fn tag_all_dialog(&mut self, ctx: &egui::Context) {
        if !self.tag_all_dialog {
            return;
        }
        let response = egui::Modal::new(egui::Id::unique("tag-all-dialog"))
            .frame(theme::dialog_frame(&ctx.global_style()))
            .show(ctx, |ui| {
                ui.set_width(theme::DIALOG_WIDTH);
                ui.label(theme::bold("Fix tags of all albums?").size(theme::DIALOG_TITLE_SIZE));
                ui.add_space(theme::PLAYER_GAP);
                ui.label("Every album is added to the tag queue and fixed in the background.");
                ui.checkbox(&mut self.tag_force, REDO_FIXED);
                ui.add_space(theme::PLAYER_GAP);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let accepted = ui
                        .add_enabled(self.model.connected, egui::Button::new("Add to queue"))
                        .clicked();
                    (accepted, ui.button("Cancel").clicked())
                })
                .inner
            });
        let (accepted, cancelled) = response.inner;
        if accepted {
            self.dispatch(Action::QueueTags {
                albums: Vec::new(),
                force: self.tag_force,
            });
        }
        if accepted || cancelled || response.should_close() {
            self.tag_all_dialog = false;
        }
    }

    fn library(&self, ui: &mut Ui) -> Option<std::sync::Arc<Vec<Album>>> {
        match &self.model.albums {
            Some(albums) if !albums.is_empty() => return Some(albums.clone()),
            Some(_) if self.model.connected && self.model.status.updating_db.is_none() => {
                ui.label(RichText::new("No music found yet.").color(theme::secondary()));
                if let Some(directory) = &self.model.music_directory {
                    ui.label(
                        RichText::new(format!("music-cat looks in {directory}"))
                            .color(theme::secondary()),
                    );
                    if let Some(config) = self.model.daemon.as_ref().and_then(|d| d.config.as_ref())
                    {
                        ui.label(
                            RichText::new(format!(
                                "To use another folder, set music_dir in {config}"
                            ))
                            .color(theme::secondary()),
                        );
                    }
                }
            }
            None if self.model.connected => {
                ui.label(RichText::new("Loading library…").color(theme::secondary()));
            }
            _ => {}
        }
        None
    }

    pub(super) fn album_cards<'a>(
        &mut self,
        ui: &mut Ui,
        albums: impl ExactSizeIterator<Item = &'a Album>,
        width: f32,
        show_play: bool,
    ) {
        card_row(ui, albums, width, |ui, album, rect| {
            self.album_card(ui, album, rect, show_play);
        });
    }

    fn album_card(&mut self, ui: &mut Ui, album: &Album, rect: Rect, show_play: bool) {
        let id = ui.make_persistent_id(&album.key);
        let (response, fade) = card_response(ui, rect, id, &album.key.title);
        let active = response.container_contains_pointer() || response.has_focus();

        let inner = rect.shrink(theme::ALBUM_CARD_PADDING);
        let cover_rect = Rect::from_min_size(inner.min, Vec2::splat(inner.width()));
        let key = CoverKey::Album(album.key.clone());
        self.request_cover(ui, cover_rect, &key);
        let cover = self.covers.get(&key);
        let mut contents = ui.new_child(UiBuilder::new().id_salt(&album.key).max_rect(inner));
        contents.shrink_clip_rect(rect);
        contents.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
        contents.add(CoverImage {
            size: inner.width(),
            cover,
            initial: None,
        });
        contents.add_space(theme::ALBUM_CARD_PADDING - theme::TABLE_ROW_GAP);
        contents.add(
            egui::Label::new(theme::semibold(&album.key.title))
                .truncate()
                .selectable(false),
        );
        contents.add(
            egui::Label::new(
                RichText::new(album_credit(album, " · "))
                    .size(theme::SMALL_FONT_SIZE)
                    .color(theme::secondary()),
            )
            .truncate()
            .selectable(false),
        );

        if !album.hint.is_empty() {
            let mut chip = ui.new_child(
                UiBuilder::new()
                    .id_salt(id.with("hint"))
                    .max_rect(cover_rect.shrink(theme::CHIP_INSET)),
            );
            chip.shrink_clip_rect(cover_rect);
            chip.add(Chip(&album.hint));
        }

        let mut played = false;
        if show_play && self.model.connected && (active || fade > 0.0) {
            let button = Rect::from_min_size(
                cover_rect.max - Vec2::splat(theme::ALBUM_CARD_PADDING + theme::PLAY_SIZE),
                Vec2::splat(theme::PLAY_SIZE),
            );
            let mut overlay =
                ui.new_child(UiBuilder::new().id_salt(id.with("play")).max_rect(button));
            overlay.set_opacity(fade);
            played = overlay
                .add(PlayButton {
                    playing: false,
                    size: theme::PLAY_SIZE,
                })
                .clicked();
        }
        if played {
            self.queue_album(album, AlbumQueue::Play);
        } else if response.clicked() {
            self.navigate(View::Album(album.key.clone()));
        }
    }

    pub(super) fn album_page(&mut self, ui: &mut Ui, key: &AlbumKey) {
        let Some(albums) = self.library(ui) else {
            return;
        };
        let Some(album) = albums.iter().find(|album| &album.key == key) else {
            ui.label("This album is no longer in the library");
            return;
        };

        self.album_header(ui, album);
        ui.add_space(theme::PLAYER_GAP);
        let files = album
            .tracks
            .iter()
            .map(|track| track.file.clone())
            .collect::<Vec<_>>();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.model.connected,
                    PlayButton {
                        playing: false,
                        size: theme::ALBUM_PLAY_SIZE,
                    },
                )
                .clicked()
            {
                self.queue_album(album, AlbumQueue::Play);
            }
            if ui
                .add_enabled(
                    self.model.connected,
                    IconButton(icon::LIST_PLUS, "Add to queue", false),
                )
                .clicked()
            {
                self.play_next(files.clone());
            }
            self.add_to_playlist_button(ui, files);
            if self.model.can_fix_tags
                && !key.directory.is_empty()
                && ui.button("Fix tags").clicked()
            {
                self.navigate(View::FixTags(key.clone()));
            }
            if self.model.can_queue_tags && !key.directory.is_empty() {
                let queue =
                    ui.add_enabled(self.model.connected, egui::Button::new("Add to tag queue"));
                if queue.clicked() {
                    self.dispatch(Action::QueueTags {
                        albums: vec![key.clone()],
                        force: self.tag_force,
                    });
                }
                ui.checkbox(&mut self.tag_force, REDO_FIXED);
            }
        });
        ui.add_space(theme::PLAYER_GAP);
        self.track_table(ui, album);
    }

    fn album_header(&mut self, ui: &mut Ui, album: &Album) {
        let key = CoverKey::Album(album.key.clone());
        let top = self
            .covers
            .get(&key)
            .map_or(theme::surface(), |cover| cover.gradient_top);
        let count = count_text(album.tracks.len(), album.duration);
        let credit = album_credit(album, " • ");
        let details = if credit.is_empty() {
            count
        } else {
            format!("{credit} • {count}")
        };
        let header = Header {
            top,
            eyebrow: "ALBUM",
            title: &album.key.title,
            details,
            chip: Some(album.hint.as_str()).filter(|hint| !hint.is_empty()),
        };
        page_header(ui, header, |art, size, rect| {
            self.request_cover(art, rect, &key);
            let cover = self.covers.get(&key);
            art.add(CoverImage {
                size,
                cover,
                initial: None,
            });
        });
    }

    fn track_table(&mut self, ui: &mut Ui, album: &Album) {
        let (_, header) = ui.allocate_space(vec2(ui.available_width(), theme::TABLE_HEADER_HEIGHT));
        let columns = track_columns(header);
        let painter = ui.painter();
        let font = egui::FontId::proportional(theme::SMALL_FONT_SIZE);
        for (position, align, label) in [
            (columns[0].center(), Align2::CENTER_CENTER, "#"),
            (columns[1].left_center(), Align2::LEFT_CENTER, "Title"),
            (columns[2].right_center(), Align2::RIGHT_CENTER, "Duration"),
        ] {
            painter.text(position, align, label, font.clone(), theme::secondary());
        }
        painter.hline(header.x_range(), header.bottom(), theme::divider());

        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
            egui::ScrollArea::vertical().id_salt(&album.key).show_rows(
                ui,
                theme::TRACK_ROW_HEIGHT,
                album.tracks.len(),
                |ui, rows| {
                    for index in rows {
                        let track = &album.tracks[index];
                        let current = self.model.connected && self.model.song.file == track.file;
                        let row = ui.add(TrackRow {
                            album,
                            track,
                            index,
                            current,
                            playing: self.model.status.state == Playback::Playing,
                        });
                        if self.model.connected
                            && (row.double_clicked() || row.clicked_by(egui::PointerButton::Middle))
                        {
                            self.queue_album(album, AlbumQueue::PlayFrom(track.file.clone()));
                        }
                        self.track_context_menu(&row, &track.file);
                    }
                },
            );
        });
    }

    fn queue_album(&mut self, album: &Album, mode: AlbumQueue) {
        self.dispatch(Action::QueueAlbum {
            key: album.key.clone(),
            mode,
            keep: self.keep_files(),
        });
    }

    pub(super) fn request_cover(&mut self, ui: &Ui, rect: Rect, key: &CoverKey) {
        if self.model.connected && ui.is_rect_visible(rect) && self.covers.request(key) {
            self.dispatch(Action::FetchCover(key.clone()));
        }
    }
}

pub(super) fn card_grid(
    ui: &mut Ui,
    scroll: Option<egui::ScrollArea>,
    len: usize,
    mut draw_row: impl FnMut(&mut Ui, Range<usize>, f32),
) {
    let available = ui.available_width();
    let gap = theme::ALBUM_GAP;
    let columns = (((available + gap) / (theme::ALBUM_CARD_MIN + gap)) as usize).max(1);
    let width = ((available + gap) / columns as f32 - gap).max(0.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = gap;
        let height = width + theme::ALBUM_CARD_LABELS;
        let count = len.div_ceil(columns);
        let draw = |ui: &mut Ui, rows: Range<usize>| {
            for row in rows {
                let start = row * columns;
                draw_row(ui, start..(start + columns).min(len), width);
            }
        };
        if let Some(scroll) = scroll {
            scroll.show_rows(ui, height, count, draw);
        } else {
            visible_rows(ui, height, count, draw);
        }
    });
}

// Reserve the full section height so multiple virtualized sections share one scroll offset.
pub(super) fn visible_rows(
    ui: &mut Ui,
    height: f32,
    count: usize,
    draw: impl FnOnce(&mut Ui, Range<usize>),
) {
    let gap = ui.spacing().item_spacing.y;
    let pitch = height + gap;
    let (_, rect) = ui.allocate_space(vec2(
        ui.available_width(),
        (pitch * count as f32 - gap).max(0.0),
    ));
    let clip = ui.clip_rect();
    let first = ((clip.top() - rect.top() + gap) / pitch).floor() as usize;
    let end = (((clip.bottom() - rect.top()) / pitch).ceil() as usize).min(count);
    if first < end {
        let rows_rect = Rect::from_min_max(rect.min + vec2(0.0, first as f32 * pitch), rect.max);
        let mut rows = ui.new_child(UiBuilder::new().id_salt("visible-rows").max_rect(rows_rect));
        draw(&mut rows, first..end);
    }
}

pub(super) fn card_row<T>(
    ui: &mut Ui,
    items: impl ExactSizeIterator<Item = T>,
    width: f32,
    mut draw_card: impl FnMut(&mut Ui, T, Rect),
) {
    if items.len() == 0 {
        return;
    }
    let height = width + theme::ALBUM_CARD_LABELS;
    let stride = width + theme::ALBUM_GAP;
    let row_width = items.len() as f32 * stride - theme::ALBUM_GAP;
    let (_, row) = ui.allocate_space(vec2(row_width, height));
    for (index, item) in items.enumerate() {
        let rect = Rect::from_min_size(
            row.min + vec2(stride * index as f32, 0.0),
            vec2(width, height),
        );
        if ui.is_rect_visible(rect) {
            draw_card(ui, item, rect);
        }
    }
}

pub(super) fn card_response(
    ui: &Ui,
    rect: Rect,
    id: egui::Id,
    title: &str,
) -> (egui::Response, f32) {
    let response = ui.interact(rect, id, Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, title));
    let active = response.container_contains_pointer() || response.has_focus();
    let fade = ui
        .ctx()
        .animate_bool_with_time(id.with("hover"), active, ui.style().animation_time);
    ui.painter()
        .rect_filled(rect, theme::CARD, theme::elevated().gamma_multiply(fade));
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            theme::CARD,
            egui::Stroke::new(1.0, theme::secondary()),
            egui::StrokeKind::Inside,
        );
    }
    (response, fade)
}

pub(super) struct Header<'a> {
    pub top: Color32,
    pub eyebrow: &'a str,
    pub title: &'a str,
    pub details: String,
    pub chip: Option<&'a str>,
}

/// Cover on the left, details bottom-aligned on the right, over a gradient.
pub(super) fn page_header(
    ui: &mut Ui,
    header: Header,
    draw_cover: impl FnOnce(&mut Ui, f32, Rect),
) {
    let width = ui.available_width();
    let gap = theme::ALBUM_GAP;
    let size = theme::ALBUM_COVER_SIZE
        .min((width - 3.0 * gap) / 2.0)
        .max(0.0);
    let (_, area) = ui.allocate_space(vec2(width, size + 2.0 * gap));
    let inner = area.shrink(gap);
    let cover_rect = Rect::from_min_size(inner.min, Vec2::splat(size));

    gradient(ui, area, header.top);
    let mut art = ui.new_child(UiBuilder::new().id_salt("page-art").max_rect(cover_rect));
    draw_cover(&mut art, size, cover_rect);

    let details = Rect::from_min_max(pos2(cover_rect.right() + gap, inner.top()), inner.max);
    let mut info = ui.new_child(
        UiBuilder::new()
            .max_rect(details)
            .layout(Layout::bottom_up(Align::Min)),
    );
    info.shrink_clip_rect(details);
    info.label(
        RichText::new(header.details)
            .size(theme::ALBUM_META_SIZE)
            .color(theme::secondary()),
    );
    info.add(egui::Label::new(theme::bold(header.title).size(theme::ALBUM_TITLE_SIZE)).truncate());
    info.horizontal(|ui| {
        ui.label(theme::semibold(header.eyebrow).size(theme::ALBUM_EYEBROW_SIZE));
        if let Some(chip) = header.chip {
            ui.add(Chip(chip));
        }
    });
}

pub(super) fn count_text(songs: usize, seconds: f64) -> String {
    let minutes = seconds as u64 / 60;
    let duration = if minutes >= 60 {
        format!("{} h {} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    };
    let noun = if songs == 1 { "song" } else { "songs" };
    format!("{songs} {noun}, {duration}")
}

/// Small secondary label, e.g. the folder that tells two copies of an album apart.
struct Chip<'a>(&'a str);

impl Widget for Chip<'_> {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let [x, y] = theme::CHIP_PADDING;
        let mut job = egui::text::LayoutJob::simple_singleline(
            self.0.to_owned(),
            egui::FontId::proportional(theme::CHIP_FONT_SIZE),
            theme::secondary(),
        );
        job.wrap.max_width = (ui.available_width() - 2.0 * x).max(0.0);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
        let (rect, response) =
            ui.allocate_exact_size(galley.size() + vec2(2.0 * x, 2.0 * y), Sense::hover());
        ui.painter()
            .rect_filled(rect, theme::PILL, theme::elevated());
        ui.painter().galley(
            rect.center() - galley.size() / 2.0,
            galley,
            theme::secondary(),
        );
        response
    }
}

pub(super) fn page_title(ui: &mut Ui, title: &str) {
    ui.add(egui::Label::new(theme::bold(title).size(theme::PAGE_TITLE_SIZE)).truncate());
}

fn album_credit(album: &Album, separator: &str) -> String {
    [album.key.artist.as_str(), album.year.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(separator)
}

fn gradient(ui: &Ui, rect: Rect, top: Color32) {
    let mut mesh = egui::Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.right_bottom(), theme::background());
    mesh.colored_vertex(rect.left_bottom(), theme::background());
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(egui::Shape::mesh(mesh));
}

fn track_columns(rect: Rect) -> [Rect; 3] {
    let inner = rect.shrink2(vec2(theme::ALBUM_CARD_PADDING, 0.0));
    let title_left = inner.left() + theme::TRACK_NUMBER_WIDTH;
    let title_right = (inner.right() - theme::TRACK_DURATION_WIDTH).max(title_left);
    [
        Rect::from_x_y_ranges(inner.left()..=title_left, inner.y_range()),
        Rect::from_x_y_ranges(title_left..=title_right, inner.y_range()),
        Rect::from_x_y_ranges(title_right..=inner.right(), inner.y_range()),
    ]
}

struct TrackRow<'a> {
    album: &'a Album,
    track: &'a Track,
    index: usize,
    current: bool,
    playing: bool,
}

impl Widget for TrackRow<'_> {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let (_, rect) = ui.allocate_space(vec2(ui.available_width(), theme::TRACK_ROW_HEIGHT));
        let id = ui.make_persistent_id((self.index, &self.track.file));
        let response = ui.interact(rect, id, Sense::click());
        response.widget_info(|| {
            let label = if self.current {
                format!("Current track, {}", self.track.title)
            } else {
                self.track.title.clone()
            };
            egui::WidgetInfo::labeled(egui::Role::Button, true, label)
        });
        let painter = ui.painter().clone();
        if response.hovered() || response.has_focus() {
            painter.rect_filled(rect, theme::CARD, theme::elevated());
        }
        let [number, title, duration] = track_columns(rect);
        let font = egui::FontId::proportional(theme::SMALL_FONT_SIZE);
        if self.current {
            let mut bars = ui.new_child(UiBuilder::new().max_rect(Rect::from_center_size(
                number.center(),
                Vec2::splat(theme::BARS_SIZE),
            )));
            bars.add(NowPlayingBars {
                playing: self.playing,
            });
        } else {
            painter.text(
                number.center(),
                Align2::CENTER_CENTER,
                self.index + 1,
                font.clone(),
                theme::secondary(),
            );
        }
        painter.text(
            duration.right_center(),
            Align2::RIGHT_CENTER,
            format_time(self.track.duration),
            font,
            theme::secondary(),
        );
        let artist = &self.track.artist;
        let show_artist = !artist.is_empty() && *artist != self.album.key.artist;
        let mut text_height = ui.text_style_height(&egui::TextStyle::Body);
        if show_artist {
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
                .max_rect(text_rect)
                .layout(Layout::top_down(Align::Min)),
        );
        text.shrink_clip_rect(title);
        text.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
        text.style_mut().interaction.selectable_labels = false;
        let color = if self.current {
            theme::accent()
        } else {
            theme::text()
        };
        text.add(egui::Label::new(RichText::new(&self.track.title).color(color)).truncate());
        if show_artist {
            text.add(
                egui::Label::new(
                    RichText::new(artist)
                        .size(theme::SMALL_FONT_SIZE)
                        .color(theme::secondary()),
                )
                .truncate(),
            );
        }
        response
    }
}

#[cfg(test)]
#[test]
fn album_views_only_draw_visible_rows() -> std::io::Result<()> {
    use std::{fmt::Write as _, sync::Arc};

    let mut response = String::new();
    for index in 0..80 {
        let _ = write!(
            response,
            "file: {}{index}.m4a\nAlbum: Album {index:02}\nArtist: Artist\n",
            if index == 0 { "first/" } else { "" }
        );
    }
    for index in 1..100 {
        let _ = write!(
            response,
            "file: first/{index}.m4a\nAlbum: Album 00\nArtist: Guest\nAlbumArtist: Artist\nTitle: Song {index:02}\nTrack: {}\n",
            index + 1
        );
    }
    response.push_str("OK\n");
    let albums = crate::mpd::test_library(&response);
    let first = albums[0].key.clone();
    let ctx = egui::Context::default();
    theme::apply(&ctx);
    let mut app = App::new(&ctx)?;
    app.model.connected = true;
    app.model.albums = Some(Arc::new(albums));

    let mut draw = |view| {
        app.view = view;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 800.0))),
                ..Default::default()
            },
            |ui| app.draw(ui),
        );
        output.textures_delta.clear();
        output
            .shapes
            .into_iter()
            .filter_map(|clipped| {
                if let egui::Shape::Text(text) = clipped.shape
                    && clipped
                        .clip_rect
                        .intersects(Rect::from_min_size(text.pos, text.galley.size()))
                {
                    Some(text.galley.text().to_owned())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
    };

    let grid = draw(View::Albums);
    assert!(grid.iter().any(|label| label == "Album 00"));
    assert!(!grid.iter().any(|label| label == "Album 79"));
    let page = draw(View::Album(first));
    assert!(page.iter().any(|label| label == "Song 01"));
    assert!(!page.iter().any(|label| label == "Song 99"));
    Ok(())
}
