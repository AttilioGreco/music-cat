use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use crate::theme::icons as icon;
use eframe::egui::{
    self, Align, Align2, Button, Color32, Frame, Layout, Rect, RichText, Sense, Ui, UiBuilder,
    Vec2, Widget, pos2, vec2,
};

use crate::{
    mpd::{
        Action, Album, AlbumKey, Artist, Client, DaemonInfo, Event, Output, Playback,
        PlaylistTrack, QueueSong, Song, Status, TagBatchActions,
    },
    screenshot::Screenshot,
    service, theme,
};

mod about;
mod albums;
mod artists;
mod covers;
mod duplicates;
mod editions;
mod jobs;
mod playlists;
mod queue;
mod search;
mod tags;

const TOAST_DURATION: Duration = Duration::from_secs(5);
const VOLUME_DEBOUNCE: Duration = Duration::from_millis(160);

#[derive(Clone, PartialEq, Eq)]
enum View {
    Home,
    Albums,
    Album(AlbumKey),
    FixTags(AlbumKey),
    Artists,
    Artist(String),
    Search,
    Duplicates,
    TagQueue,
    Playlist(String),
}

impl View {
    fn title(&self) -> &str {
        match self {
            Self::Home => "Home",
            Self::Albums => "Albums",
            Self::Album(key) | Self::FixTags(key) => &key.title,
            Self::Artists => "Artists",
            Self::Search => "Search",
            Self::Duplicates => "Duplicates",
            Self::TagQueue => "Tag queue",
            Self::Artist(name) | Self::Playlist(name) => name,
        }
    }
}

#[derive(Default)]
struct Model {
    connected: bool,
    daemon: Option<DaemonInfo>,
    music_directory: Option<String>,
    status: Status,
    song: Song,
    received: Option<Instant>,
    playlists: Vec<String>,
    outputs: Option<Vec<Output>>,
    can_discover: bool,
    can_list_duplicates: bool,
    can_trash_duplicates: bool,
    duplicates: Option<crate::mpd::Duplicates>,
    can_list_editions: bool,
    can_trash_editions: bool,
    editions: Option<crate::mpd::Editions>,
    can_fix_tags: bool,
    can_queue_tags: bool,
    can_list_tag_queue: bool,
    tag_batch_actions: TagBatchActions,
    can_write_tags: bool,
    tag_queue: Option<crate::mpd::TagQueue>,
    tag_search: Option<crate::mpd::TagSearch>,
    tag_changes: Option<Vec<crate::mpd::TagChange>>,
    tag_change: Option<crate::mpd::TagChange>,
    albums: Option<Arc<Vec<Album>>>,
    artists: Option<Result<Arc<Vec<Artist>>, String>>,
    playlist: Option<PlaylistData>,
    queue: Vec<QueueSong>,
}

/// Contents of the playlist page; `tracks` is `None` once the playlist is gone.
struct PlaylistData {
    name: String,
    tracks: Option<Vec<PlaylistTrack>>,
}

#[derive(Default)]
enum ServiceStartup {
    #[default]
    Idle,
    Starting(mpsc::Receiver<Result<(), String>>),
    Failed(String),
}

pub struct App {
    mpd: Client,
    view: View,
    history: Vec<View>,
    startup_album: Option<(usize, bool)>,
    search: search::State,
    artists: artists::State,
    duplicates: duplicates::State,
    editions: editions::State,
    tags: tags::State,
    tag_batch_undo: Option<jobs::UndoConfirmation>,
    show_editions: bool,
    covers: covers::Covers,
    model: Model,
    discovering: bool,
    seek: Option<f64>,
    volume: u8,
    volume_due: Option<Instant>,
    state: queue::State,
    state_dirty: bool,
    queue_drag: Option<playlists::Drag>,
    dialog: Option<playlists::Dialog>,
    about: Option<about::About>,
    service_startup: ServiceStartup,
    new_playlist: Option<String>,
    watching: Option<String>,
    renamed: Option<(String, String)>,
    drag: Option<playlists::Drag>,
    toast: Option<(String, Instant)>,
    tag_force: bool,
    tag_all_dialog: bool,
    screenshot: Option<Screenshot>,
}

impl App {
    pub fn new(ctx: &egui::Context) -> std::io::Result<Self> {
        let repaint = ctx.clone();
        let startup = std::env::var("MCAT_GUI_VIEW").unwrap_or_default();
        let startup_album = startup.split_once(':').and_then(|(page, index)| {
            if matches!(page, "album" | "tags") {
                Some((index.parse().ok()?, page == "tags"))
            } else {
                None
            }
        });
        let startup_search = startup.strip_prefix("search:");
        let mut state = queue::State::load();
        state.queue_open |= std::env::var_os("MCAT_GUI_QUEUE").is_some();
        let view = if let Some(name) = startup.strip_prefix("playlist:") {
            View::Playlist(name.to_owned())
        } else if let Some(name) = startup.strip_prefix("artist:") {
            View::Artist(name.to_owned())
        } else if startup_search.is_some() {
            View::Search
        } else if startup == "albums" || startup_album.is_some() {
            View::Albums
        } else if startup == "artists" {
            View::Artists
        } else if matches!(startup.as_str(), "duplicates" | "editions") {
            View::Duplicates
        } else if startup == "tag-queue" {
            View::TagQueue
        } else {
            View::Home
        };
        let history = match &view {
            View::Home => Vec::new(),
            View::Artist(_) => vec![View::Home, View::Artists],
            _ => vec![View::Home],
        };
        let mut app = Self {
            mpd: Client::spawn(move || repaint.request_repaint())?,
            view,
            history,
            startup_album,
            search: search::State::new(startup_search),
            artists: artists::State::default(),
            duplicates: duplicates::State::default(),
            editions: editions::State::default(),
            tags: tags::State::default(),
            tag_batch_undo: None,
            show_editions: startup == "editions",
            covers: covers::Covers::default(),
            model: Model::default(),
            discovering: false,
            seek: None,
            volume: 0,
            volume_due: None,
            state,
            state_dirty: false,
            queue_drag: None,
            dialog: None,
            about: None,
            service_startup: ServiceStartup::default(),
            new_playlist: None,
            watching: None,
            renamed: None,
            drag: None,
            toast: None,
            tag_force: false,
            tag_all_dialog: false,
            screenshot: Screenshot::from_env(),
        };
        app.start_service(ctx);
        if startup == "about" {
            app.open_about(ctx);
        }
        Ok(app)
    }

    fn start_service(&mut self, ctx: &egui::Context) {
        if service::management_enabled() {
            self.service_startup = match service::spawn(ctx, service::ensure) {
                Ok(result) => ServiceStartup::Starting(result),
                Err(error) => ServiceStartup::Failed(error.to_string()),
            };
        }
    }

    fn navigate(&mut self, view: View) {
        self.startup_album = None;
        if self.view != view {
            self.tag_navigation(&view);
            self.artists.invalidate();
            self.duplicates.job.dialog = None;
            self.editions.job.dialog = None;
            self.tag_batch_undo = None;
            self.search.focus = view == View::Search;
            self.history.push(std::mem::replace(&mut self.view, view));
        }
    }

    fn back(&mut self) {
        self.startup_album = None;
        if let Some(view) = self.history.pop() {
            self.tag_navigation(&view);
            self.artists.invalidate();
            self.duplicates.job.dialog = None;
            self.editions.job.dialog = None;
            self.tag_batch_undo = None;
            self.search.focus = view == View::Search;
            self.view = view;
        }
    }

    fn dispatch(&mut self, action: Action) {
        if matches!(&action, Action::Discover) {
            self.discovering = true;
        }
        self.mpd.send(action);
    }

    fn elapsed(&self) -> f64 {
        let mut elapsed = self.model.status.elapsed;
        if self.model.status.state == Playback::Playing
            && let Some(received) = self.model.received
        {
            elapsed += received.elapsed().as_secs_f64();
        }
        if self.model.status.duration > 0.0 {
            elapsed = elapsed.min(self.model.status.duration);
        }
        elapsed
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.label(theme::bold("music-").size(theme::BRAND_SIZE));
            ui.label(
                theme::bold("cat")
                    .size(theme::BRAND_SIZE)
                    .color(theme::accent()),
            );
        });
        ui.add_space(theme::BRAND_GAP);

        for (view, glyph) in [
            (View::Home, icon::HOUSE),
            (View::Albums, icon::VINYL),
            (View::Artists, icon::MICROPHONE),
            (View::Search, icon::SEARCH),
        ] {
            let active = self.view == view
                || matches!(
                    (&self.view, &view),
                    (View::Album(_) | View::FixTags(_), View::Albums)
                        | (View::Artist(_), View::Artists)
                );
            if nav_item(ui, glyph, view.title(), active) {
                self.navigate(view);
            }
        }
        if (self.model.can_list_duplicates || self.model.can_list_editions)
            && nav_item(ui, icon::COPY, "Duplicates", self.view == View::Duplicates)
        {
            self.navigate(View::Duplicates);
        }
        if self.model.can_list_tag_queue
            && nav_item(
                ui,
                icon::QUEUE,
                View::TagQueue.title(),
                self.view == View::TagQueue,
            )
            && self.view != View::TagQueue
        {
            self.dispatch(Action::LoadTagQueue);
            self.navigate(View::TagQueue);
        }

        ui.add_space(theme::SECTION_GAP);
        ui.horizontal(|ui| {
            ui.label(theme::semibold("Playlists").size(theme::SECTION_FONT_SIZE));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_enabled_ui(self.model.connected, |ui| {
                    if ui
                        .add(IconButton(icon::PLUS, "New playlist", false))
                        .clicked()
                    {
                        self.open_new_playlist(ui);
                    }
                });
            });
        });
        self.new_playlist_field(ui);

        egui::Panel::bottom("library_update")
            .exact_size(theme::CONTROL_SIZE + ui.spacing().item_spacing.y)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::NONE)
            .show(ui, |ui| {
                ui.add_space(ui.spacing().item_spacing.y);
                let updating = self.model.connected && self.model.status.updating_db.is_some();
                let (tooltip, angle) = if updating {
                    let angle = if ui.style().animation_time > 0.0 {
                        ui.ctx().request_repaint();
                        let time = ui.input(|input| input.time);
                        ((time / theme::UPDATE_CYCLE_SECONDS).fract() * std::f64::consts::TAU)
                            as f32
                    } else {
                        0.0
                    };
                    ("Updating library…", angle)
                } else {
                    ("Update library", 0.0)
                };
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            self.model.connected && !updating,
                            IconButton(icon::REFRESH_CW, tooltip, false).with_angle(angle),
                        )
                        .on_disabled_hover_text(tooltip)
                        .clicked()
                    {
                        self.dispatch(Action::UpdateLibrary);
                    }
                    if ui.add(IconButton(icon::INFO, "About", false)).clicked() {
                        self.open_about(ui.ctx());
                    }
                });
            });

        let opened = egui::ScrollArea::vertical()
            .show_rows(
                ui,
                theme::NAV_HEIGHT,
                self.model.playlists.len(),
                |ui, rows| {
                    for name in self.model.playlists.iter().take(rows.end).skip(rows.start) {
                        let active =
                            matches!(&self.view, View::Playlist(current) if current == name);
                        if nav_item(ui, icon::PLAYLIST, name, active) {
                            return Some(View::Playlist(name.clone()));
                        }
                    }
                    None
                },
            )
            .inner;
        if let Some(view) = opened {
            self.navigate(view);
        }
    }

    fn player_bar(&mut self, ui: &mut Ui) {
        let bar = ui.max_rect();
        let gap = theme::PLAYER_GAP;
        let half_width = bar.width() / 2.0;
        let side_min = theme::TRACK_MIN_WIDTH.min(half_width);
        let center_width =
            (bar.width() - 2.0 * (side_min + gap)).clamp(0.0, theme::TRANSPORT_MAX_WIDTH);
        let center = Rect::from_center_size(bar.center(), vec2(center_width, bar.height()));
        let mut left = bar;
        left.max.x = (center.left() - gap).max(bar.left());
        let mut right = bar;
        right.min.x = (center.right() + gap).min(bar.right());

        // Give each group its own bounds so a child's used width cannot move its neighbor.
        let mut track_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("track")
                .max_rect(left)
                .layout(Layout::left_to_right(Align::Center)),
        );
        track_ui.shrink_clip_rect(left);
        self.track(&mut track_ui);

        let row_height = ui.spacing().interact_size.y.max(theme::TIME_SIZE[1]);
        let controls = Rect::from_center_size(
            center.center(),
            vec2(
                center.width(),
                theme::PLAY_SIZE + theme::PLAYER_ROW_GAP + row_height,
            ),
        );
        let mut controls_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("controls")
                .max_rect(controls)
                .layout(Layout::top_down(Align::Center)),
        );
        controls_ui.shrink_clip_rect(center);
        controls_ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = theme::PLAYER_ROW_GAP;
            self.transport(ui);
            self.progress(ui);
        });

        let mut options_ui = ui.new_child(
            UiBuilder::new()
                .id_salt("options")
                .max_rect(right)
                .layout(Layout::right_to_left(Align::Center)),
        );
        options_ui.shrink_clip_rect(right);
        options_ui.scope(|ui| {
            ui.spacing_mut().item_spacing.x = theme::OPTIONS_GAP;
            self.player_options(ui);
        });
    }

    fn track(&mut self, ui: &mut Ui) {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(theme::COVER_SIZE), Sense::hover());
        ui.painter()
            .rect_filled(rect, theme::CARD, theme::elevated());
        let key = self
            .current_index()
            .map(|index| self.model.queue[index].cover.clone());
        let painted = key.is_some_and(|key| {
            self.request_cover(ui, rect, &key);
            self.covers.paint(ui, &key, rect, theme::CARD)
        });
        if !painted {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                icon::MUSIC_NOTE,
                theme::icon_font(theme::COVER_ICON_SIZE),
                theme::secondary(),
            );
        }
        ui.add_space(theme::PLAYER_GAP);
        let title = if self.model.song.title.is_empty() {
            "Nothing playing"
        } else {
            &self.model.song.title
        };
        let small = ui.fonts_mut(|fonts| {
            fonts.row_height(&egui::FontId::proportional(theme::SMALL_FONT_SIZE))
        });
        let from = self.playing_from();
        let mut height = ui
            .text_style_height(&egui::TextStyle::Body)
            .max(ui.spacing().interact_size.y);
        for shown in [!self.model.song.artist.is_empty(), from.is_some()] {
            if shown {
                height += theme::TABLE_ROW_GAP + small;
            }
        }
        let mut open = None;
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), height),
            Layout::top_down(Align::Min),
            |ui| {
                ui.spacing_mut().item_spacing.y = theme::TABLE_ROW_GAP;
                ui.horizontal(|ui| {
                    if self.model.status.state != Playback::Stopped {
                        ui.add(NowPlayingBars {
                            playing: self.model.status.state == Playback::Playing,
                        });
                    }
                    ui.add(egui::Label::new(theme::semibold(title)).truncate());
                });
                if !self.model.song.artist.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&self.model.song.artist)
                                .color(theme::secondary())
                                .size(theme::SMALL_FONT_SIZE),
                        )
                        .truncate(),
                    );
                }
                if let Some((text, view)) = from {
                    let label = egui::Label::new(
                        RichText::new(text)
                            .color(theme::secondary())
                            .size(theme::SMALL_FONT_SIZE),
                    )
                    .truncate();
                    match view {
                        Some(view) => {
                            let response = ui
                                .add(label.sense(Sense::click()))
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            if response.clicked() {
                                open = Some(view);
                            }
                        }
                        None => {
                            ui.add(label);
                        }
                    }
                }
            },
        );
        if let Some(view) = open {
            self.navigate(view);
        }
    }

    fn transport(&mut self, ui: &mut Ui) {
        let playing = self.model.status.state == Playback::Playing;
        let width = 4.0 * (theme::CONTROL_SIZE + ui.spacing().item_spacing.x) + theme::PLAY_SIZE;
        ui.allocate_ui_with_layout(
            vec2(width, theme::PLAY_SIZE),
            Layout::left_to_right(Align::Center),
            |ui| {
                if !self.model.connected {
                    ui.disable();
                }
                if ui
                    .add(IconButton(
                        icon::SHUFFLE,
                        "Shuffle",
                        self.model.status.shuffle,
                    ))
                    .clicked()
                {
                    self.dispatch(Action::Shuffle(!self.model.status.shuffle));
                }
                if ui
                    .add(IconButton(icon::SKIP_BACK, "Previous", false))
                    .clicked()
                {
                    self.dispatch(Action::Previous);
                }
                if ui
                    .add(PlayButton {
                        playing,
                        size: theme::PLAY_SIZE,
                    })
                    .clicked()
                {
                    self.dispatch(Action::PlayPause(self.model.status.state));
                }
                if ui
                    .add(IconButton(icon::SKIP_FORWARD, "Next", false))
                    .clicked()
                {
                    self.dispatch(Action::Next);
                }
                if ui
                    .add(IconButton(icon::REPEAT, "Repeat", self.model.status.repeat))
                    .clicked()
                {
                    self.dispatch(Action::Repeat(!self.model.status.repeat));
                }
            },
        );
    }

    fn progress(&mut self, ui: &mut Ui) {
        let duration = self.model.status.duration;
        let mut elapsed = self.seek.unwrap_or_else(|| self.elapsed()).min(duration);
        let row_width = ui.max_rect().width();
        let labels_and_spacing = 2.0 * (theme::TIME_SIZE[0] + ui.spacing().item_spacing.x);
        let slider_width = (row_width - labels_and_spacing).max(0.0);
        let row_height = ui.spacing().interact_size.y.max(theme::TIME_SIZE[1]);
        ui.allocate_ui_with_layout(
            vec2(row_width, row_height),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.add(TimeLabel(if duration > 0.0 {
                    elapsed
                } else {
                    self.elapsed()
                }));
                if duration <= 0.0 {
                    self.seek = None;
                    empty_track(ui, slider_width);
                    ui.add(TimeLabel(duration));
                    return;
                }
                let response = ui.add_enabled(
                    self.model.connected,
                    PlayerSlider {
                        slider: egui::Slider::new(&mut elapsed, 0.0..=duration),
                        width: slider_width,
                    },
                );

                if response.dragged() || response.is_pointer_button_down_on() {
                    self.seek = Some(elapsed);
                } else if response.drag_stopped() || response.changed() {
                    self.seek = None;
                    self.model.status.elapsed = elapsed;
                    self.model.received = Some(Instant::now());
                    self.dispatch(Action::Seek(elapsed));
                } else {
                    self.seek = None;
                }
                ui.add(TimeLabel(duration));
            },
        );
    }

    fn player_options(&mut self, ui: &mut Ui) {
        if ui
            .add(IconButton(icon::QUEUE, "Queue", self.state.queue_open))
            .clicked()
        {
            self.state.queue_open = !self.state.queue_open;
            self.state_dirty = true;
        }
        let volume = ui.add_enabled(
            self.model.connected && self.model.status.volume.is_some(),
            PlayerSlider {
                slider: egui::Slider::new(&mut self.volume, 0..=100),
                width: theme::VOLUME_WIDTH,
            },
        );
        if volume.on_hover_text("Volume").changed() {
            self.volume_due = Some(Instant::now() + VOLUME_DEBOUNCE);
            ui.ctx().request_repaint_after(VOLUME_DEBOUNCE);
        }
        let speaker = if self.volume == 0 {
            icon::VOLUME_OFF
        } else {
            icon::VOLUME
        };
        ui.label(theme::icon(speaker, theme::OUTPUT_ICON_SIZE).color(theme::secondary()));
        ui.add_space(theme::CONTROL_PADDING);

        let outputs = self.model.outputs.as_deref().unwrap_or_default();
        let active = outputs
            .iter()
            .filter(|output| output.enabled)
            .map(|output| output.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let tooltip = if active.is_empty() {
            "Audio outputs".into()
        } else {
            active
        };
        let button = ui.add_enabled(
            self.model.connected && (self.model.can_discover || !outputs.is_empty()),
            IconButton(icon::SPEAKER, &tooltip, false),
        );
        let action = egui::Popup::menu(&button)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .width(theme::OUTPUT_MENU_WIDTH)
            .show(|ui| {
                for output in outputs {
                    let glyph = output.enabled.then_some(icon::CHECK);
                    if menu_item(ui, glyph, &output.name, true).clicked() {
                        ui.close();
                        return Some(Action::Output(output.id));
                    }
                }
                if !self.model.can_discover {
                    return None;
                }
                ui.separator();
                let icon = if self.discovering {
                    egui::Atom::paint(Vec2::splat(theme::OUTPUT_ICON_SIZE), |ui, args| {
                        egui::Spinner::new().paint_at(ui, args.rect);
                    })
                } else {
                    theme::icon(icon::SEARCH, theme::OUTPUT_ICON_SIZE).into()
                };
                menu_atom_item(ui, icon, "Search devices", !self.discovering)
                    .clicked()
                    .then_some(Action::Discover)
            })
            .and_then(|popup| popup.inner);
        if let Some(action) = action {
            self.dispatch(action);
        }
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some((error, expires)) = &self.toast else {
            return;
        };
        let remaining = expires.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            self.toast = None;
            return;
        }
        ctx.request_repaint_after(remaining);
        let dismiss = egui::Area::new(egui::Id::unique("error-toast"))
            .order(egui::Order::Foreground)
            .anchor(
                egui::Align2::RIGHT_TOP,
                vec2(-theme::PLAYER_GAP, theme::PLAYER_GAP),
            )
            .show(ctx, |ui| {
                Frame::popup(ui.style())
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add_sized(
                                [theme::TOAST_TEXT_WIDTH, 0.0],
                                egui::Label::new(error).truncate(),
                            )
                            .on_hover_text(error);
                            ui.add(IconButton(icon::X, "Dismiss", false)).clicked()
                        })
                        .inner
                    })
                    .inner
            })
            .inner;
        if dismiss {
            self.toast = None;
        }
    }

    fn draw(&mut self, ui: &mut Ui) {
        let trash_dialog = self.duplicates.job.dialog.is_some()
            || self.editions.job.dialog.is_some()
            || self.tag_batch_undo.is_some()
            || self.tag_all_dialog;
        if self.dialog.is_none()
            && !trash_dialog
            && !self.history.is_empty()
            && ui.input_mut(|input| {
                input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowLeft)
                    || input.pointer.button_clicked(egui::PointerButton::Extra1)
            })
        {
            self.back();
        }
        if !trash_dialog
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::F))
        {
            self.navigate(View::Search);
            self.search.focus = true;
        }
        egui::Panel::bottom("player")
            .exact_size(theme::PLAYER_HEIGHT)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(theme::surface())
                    .inner_margin(theme::PLAYER_MARGIN),
            )
            .show(ui, |ui| self.player_bar(ui));
        egui::Panel::left("sidebar")
            .exact_size(theme::SIDEBAR_WIDTH)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(theme::surface())
                    .inner_margin(theme::SIDEBAR_MARGIN),
            )
            .show(ui, |ui| self.sidebar(ui));
        let mut open = self.state.queue_open;
        egui::Panel::right("queue")
            .exact_size(theme::QUEUE_WIDTH)
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(theme::surface())
                    .inner_margin(theme::QUEUE_MARGIN),
            )
            .show_collapsible(ui, &mut open, |ui| self.queue_panel(ui));
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(theme::background())
                    .inner_margin(theme::PAGE_MARGIN),
            )
            .show(ui, |ui| {
                if !self.history.is_empty()
                    && ui
                        .add(IconButton(icon::ARROW_LEFT, "Back", false))
                        .clicked()
                {
                    self.back();
                }
                if !self.model.connected {
                    Frame::new()
                        .fill(theme::elevated())
                        .corner_radius(theme::CARD)
                        .inner_margin(theme::NOTICE_MARGIN)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    theme::icon(icon::PLUG, theme::CONTROL_ICON_SIZE)
                                        .color(theme::secondary()),
                                );
                                let notice = match self.service_startup {
                                    ServiceStartup::Starting(_) => "Starting the music service…",
                                    _ => "Disconnected — retrying",
                                };
                                ui.label(RichText::new(notice).color(theme::secondary()));
                            });
                            if let ServiceStartup::Failed(error) = &self.service_startup {
                                ui.label(RichText::new(error).color(theme::error()));
                                if ui.button("Try again").clicked() {
                                    self.start_service(ui.ctx());
                                }
                            }
                        });
                }
                match self.view.clone() {
                    View::Home => self.home(ui),
                    View::Albums => self.albums(ui),
                    View::Album(key) => self.album_page(ui, &key),
                    View::FixTags(key) => self.tags_page(ui, &key),
                    View::Artists => self.artists_page(ui),
                    View::Artist(name) => self.artist_page(ui, &name),
                    View::Playlist(name) => self.playlist_page(ui, &name),
                    View::Search => self.search_page(ui),
                    View::Duplicates => self.duplicates_page(ui),
                    View::TagQueue => self.tag_queue_page(ui),
                }
            });
        self.dialog(ui.ctx());
        self.about_dialog(ui.ctx());
        self.duplicates_dialog(ui.ctx());
        self.editions_dialog(ui.ctx());
        self.tag_batch_undo_dialog(ui.ctx());
        self.tag_all_dialog(ui.ctx());
        self.tag_dialog(ui.ctx());
        self.show_toast(ui.ctx());
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let ServiceStartup::Starting(result) = &self.service_startup {
            match result.try_recv() {
                Ok(Ok(())) => self.service_startup = ServiceStartup::Idle,
                Ok(Err(error)) => self.service_startup = ServiceStartup::Failed(error),
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.service_startup =
                        ServiceStartup::Failed("Service task ended early.".into());
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        while let Ok(event) = self.mpd.events.try_recv() {
            match event {
                Event::Connected {
                    can_discover,
                    can_list_duplicates,
                    can_trash_duplicates,
                    can_list_editions,
                    can_trash_editions,
                    can_fix_tags,
                    can_list_tag_queue,
                    tag_batch_actions,
                    can_write_tags,
                    can_queue_tags,
                    daemon,
                    music_directory,
                } => {
                    self.model.can_discover = can_discover;
                    self.model.can_list_duplicates = can_list_duplicates;
                    self.model.can_trash_duplicates = can_trash_duplicates;
                    self.model.can_list_editions = can_list_editions;
                    self.model.can_trash_editions = can_trash_editions;
                    self.model.can_fix_tags = can_fix_tags;
                    self.model.can_list_tag_queue = can_list_tag_queue;
                    self.model.tag_batch_actions = tag_batch_actions;
                    self.model.can_write_tags = can_write_tags;
                    self.model.can_queue_tags = can_queue_tags;
                    self.model.tag_changes = None;
                    self.model.connected = true;
                    self.model.daemon = daemon;
                    self.model.music_directory = music_directory;
                    self.toast = None;
                }
                Event::Disconnected => {
                    self.model.status.elapsed = self.elapsed();
                    self.model.connected = false;
                    self.model.daemon = None;
                    self.model.music_directory = None;
                    if self
                        .model
                        .albums
                        .as_ref()
                        .is_some_and(|albums| albums.is_empty())
                    {
                        self.model.albums = None;
                    }
                    self.model.received = None;
                    self.model.outputs = None;
                    self.model.can_discover = false;
                    self.model.can_list_duplicates = false;
                    self.model.can_trash_duplicates = false;
                    self.model.duplicates = None;
                    self.duplicates = duplicates::State::default();
                    self.model.can_list_editions = false;
                    self.model.can_trash_editions = false;
                    self.model.editions = None;
                    self.model.can_fix_tags = false;
                    self.model.can_list_tag_queue = false;
                    self.model.tag_batch_actions = TagBatchActions::default();
                    self.model.can_queue_tags = false;
                    self.tag_all_dialog = false;
                    self.model.tag_queue = None;
                    self.tag_batch_undo = None;
                    if !self.model.can_write_tags {
                        self.model.tag_search = None;
                    }
                    self.tags.disconnect(self.model.can_write_tags);
                    self.editions.disconnect();
                    self.discovering = false;
                    self.seek = None;
                    self.volume_due = None;
                    self.covers.pending.clear();
                    self.watching = None;
                    self.drag = None;
                    self.queue_drag = None;
                    self.search.restart(Instant::now());
                    self.artists.invalidate();
                }
                Event::Playback(status, song, received) => {
                    if self.volume_due.is_none() {
                        self.volume = status.volume.unwrap_or(0);
                    }
                    self.model.status = status;
                    self.model.song = song;
                    self.model.received = Some(received);
                }
                Event::Playlists(playlists) => self.playlists_changed(playlists),
                Event::Queue(queue) => {
                    self.state_dirty |= self.state.reconcile(&queue);
                    self.model.queue = queue;
                }
                Event::Started {
                    source,
                    ids,
                    manual,
                } => {
                    self.state.context = Some(queue::Context { source, ids });
                    self.state.manual = manual;
                    self.state_dirty = true;
                }
                Event::Queued(ids) => {
                    self.state.manual.extend(ids);
                    self.state_dirty = true;
                }
                Event::Playlist(name, tracks) => {
                    self.model.playlist = Some(PlaylistData { name, tracks });
                }
                Event::Outputs(outputs) => self.model.outputs = Some(outputs),
                Event::Albums(albums) => {
                    if let Some((index, fix_tags)) = self.startup_album.take()
                        && let Some(album) = albums.get(index)
                    {
                        let key = album.key.clone();
                        self.navigate(if fix_tags {
                            View::FixTags(key)
                        } else {
                            View::Album(key)
                        });
                    }
                    self.covers.missing.clear();
                    self.model.albums = Some(albums);
                }
                Event::Cover(key, cover) => self.covers.receive(ctx, key, cover),
                Event::Artists(artists) => {
                    self.model.artists = Some(artists);
                    self.artists.invalidate();
                    self.search.restart(Instant::now());
                }
                Event::Artist(revision, details) => self.artists.receive(revision, details),
                Event::Search(revision, results) => self.search.receive(revision, results),
                Event::DiscoveryFinished => self.discovering = false,
                Event::DuplicateJobs(duplicates, editions) => {
                    if let Some(status) = &duplicates {
                        self.duplicates
                            .receive(self.model.duplicates.as_ref(), status);
                    }
                    if let Some(status) = &editions {
                        self.editions.receive(self.model.editions.as_ref(), status);
                    }
                    self.model.duplicates = duplicates;
                    self.model.editions = editions;
                }
                Event::DuplicateSongs(scan, group, songs) => {
                    self.duplicates.receive_songs(scan, group, songs);
                }
                Event::EditionSongs(group, keep, revision, songs) => {
                    self.editions.receive_songs(group, keep, revision, songs);
                }
                Event::TagQueue(queue) => self.model.tag_queue = Some(queue),
                Event::TagSearch(search) => {
                    self.tags.receive_status(search.as_ref());
                    self.model.tag_search = search;
                }
                Event::TagSearchStarted(result) => {
                    if let Some(action) = self.tags.started(result) {
                        self.dispatch(action);
                    }
                }
                Event::TagTracks(search, proposal, result) => {
                    self.tags.receive_tracks(search, proposal, result);
                }
                Event::TagChanges(changes, detail) => {
                    if let Some(change) = &detail {
                        self.tags.receive_change(change);
                    }
                    self.model.tag_changes = Some(changes);
                    self.model.tag_change = detail;
                }
                Event::TagChangeDetail(id, result) => {
                    self.tags.receive_undo_detail(id, result);
                }
                Event::TagChangeStarted(request, result) => {
                    if result.is_ok() {
                        self.model.tag_changes = None;
                    }
                    self.tags.change_started(request, result);
                }
                Event::TagsQueued { queued, done } => {
                    let skipped = if done > 0 {
                        format!(", {done} already fixed skipped")
                    } else {
                        String::new()
                    };
                    let noun = if queued == 1 { "album" } else { "albums" };
                    let text = format!("{queued} {noun} queued{skipped}");
                    self.toast = Some((text, Instant::now() + TOAST_DURATION));
                }
                Event::Error(error) => self.toast = Some((error, Instant::now() + TOAST_DURATION)),
            }
        }
        self.update_tags();
        let poll_duplicates = self.duplicates.job.poll(ctx);
        let poll_editions = self.editions.job.poll(ctx);
        if poll_duplicates || poll_editions {
            self.dispatch(Action::LoadDuplicates);
        }
        if std::mem::take(&mut self.state_dirty) {
            self.state.save();
        }
        if let Some(due) = self.volume_due {
            let remaining = due.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.volume_due = None;
                self.dispatch(Action::Volume(self.volume));
            } else {
                ctx.request_repaint_after(remaining);
            }
        }
        if self.model.connected && self.model.status.state == Playback::Playing {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
        self.update_tags();

        let loaded = self.model.connected
            && self.model.received.is_some()
            && self.model.outputs.is_some()
            && self.model.albums.is_some()
            && (self.view != View::Search || self.search.loaded())
            && (self.view != View::Artists || self.model.artists.is_some())
            && (self.view != View::Duplicates
                || ((!self.model.can_list_duplicates || self.model.duplicates.is_some())
                    && (!self.model.can_list_editions || self.model.editions.is_some())))
            && (!matches!(self.view, View::Artist(_)) || self.artists.loaded())
            && (!matches!(self.view, View::FixTags(_)) || self.tags.loaded(&self.model))
            && self.about.as_ref().is_none_or(about::About::loaded)
            && self.covers.pending.is_empty();
        if self
            .screenshot
            .as_mut()
            .is_some_and(|shot| shot.ready(ui.ctx(), loaded))
            && let Some(shot) = self.screenshot.take()
        {
            shot.capture(ui.ctx());
        }
    }
}

/// A popup row: optional Lucide glyph (blank space keeps labels aligned), then the label.
pub(super) fn menu_item(
    ui: &mut Ui,
    glyph: Option<&str>,
    label: &str,
    enabled: bool,
) -> egui::Response {
    let icon = match glyph {
        Some(glyph) => theme::icon(glyph, theme::OUTPUT_ICON_SIZE).into(),
        None => egui::Atom::paint(Vec2::splat(theme::OUTPUT_ICON_SIZE), |_, _| {}),
    };
    menu_atom_item(ui, icon, label, enabled)
}

fn menu_atom_item(ui: &mut Ui, icon: egui::Atom<'_>, label: &str, enabled: bool) -> egui::Response {
    ui.add_enabled(
        enabled,
        Button::new((icon, label)).frame_when_inactive(false),
    )
}

fn nav_item(ui: &mut Ui, glyph: &str, title: &str, active: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), theme::NAV_HEIGHT),
        Sense::click(),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, title));
    if !ui.is_rect_visible(rect) {
        return false;
    }
    let painter = ui.painter();
    if active || response.hovered() || response.has_focus() {
        let fill = if active {
            theme::elevated()
        } else {
            theme::elevated().gamma_multiply(0.6)
        };
        painter.rect_filled(rect, theme::CARD, fill);
    }
    if response.has_focus() {
        painter.rect_stroke(
            rect,
            theme::CARD,
            egui::Stroke::new(1.0, theme::secondary()),
            egui::StrokeKind::Inside,
        );
    }
    let color = if active {
        theme::accent()
    } else {
        theme::text()
    };
    let padding = theme::NAV_ICON_GAP;
    let icon_rect = Rect::from_center_size(
        pos2(
            rect.left() + padding + theme::NAV_ICON_SIZE / 2.0,
            rect.center().y,
        ),
        Vec2::splat(theme::NAV_ICON_SIZE),
    );
    painter.text(
        icon_rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        theme::icon_font(theme::NAV_ICON_SIZE),
        color,
    );
    let text_left = icon_rect.right() + theme::NAV_ICON_GAP;
    let mut job = egui::text::LayoutJob::simple_singleline(
        title.to_owned(),
        egui::FontId::proportional(theme::NAV_FONT_SIZE),
        color,
    );
    job.wrap.max_width = (rect.right() - padding - text_left).max(0.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    ui.painter().galley(
        pos2(text_left, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    response.clicked()
}

struct IconButton<'a>(&'a str, &'a str, bool);

impl<'a> IconButton<'a> {
    fn with_angle(self, angle: f32) -> impl Widget + 'a {
        let Self(glyph, label, active) = self;
        let color = if active {
            theme::accent()
        } else {
            theme::secondary()
        };
        move |ui: &mut Ui| {
            round_icon_button(
                ui,
                glyph,
                label,
                (theme::CONTROL_SIZE, theme::CONTROL_ICON_SIZE),
                color,
                None,
                angle,
            )
        }
    }
}

impl Widget for IconButton<'_> {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        self.with_angle(0.0).ui(ui)
    }
}

struct PlayButton {
    playing: bool,
    size: f32,
}

impl Widget for PlayButton {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let (glyph, label) = if self.playing {
            (icon::PAUSE, "Pause")
        } else {
            (icon::PLAY, "Play")
        };
        round_icon_button(
            ui,
            glyph,
            label,
            (self.size, theme::PLAY_ICON_SIZE),
            theme::on_accent(),
            Some(theme::accent()),
            0.0,
        )
    }
}

/// The one icon button. The glyph is centered by its laid-out box rather than its baseline;
/// Lucide's em box is symmetric, so this lands on the visual center.
fn round_icon_button(
    ui: &mut Ui,
    glyph: &str,
    label: &str,
    (size, icon_size): (f32, f32),
    color: Color32,
    fill: Option<Color32>,
    angle: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, ui.is_enabled(), label));
    if ui.is_rect_visible(rect) {
        let enabled = ui.is_enabled();
        let hot = enabled && (response.hovered() || response.is_pointer_button_down_on());
        let background = match (fill, hot) {
            (Some(_), true) => Some(theme::accent_hover()),
            (Some(fill), false) => Some(fill),
            (None, true) => Some(theme::elevated()),
            (None, false) => None,
        };
        let fade = if enabled { 1.0 } else { 0.4 };
        let painter = ui.painter();
        if let Some(background) = background {
            painter.rect_filled(rect, theme::PILL, background.gamma_multiply(fade));
        }
        if response.has_focus() {
            painter.circle_stroke(
                rect.center(),
                size / 2.0,
                egui::Stroke::new(1.0, theme::secondary()),
            );
        }
        let galley = painter.layout_no_wrap(
            glyph.to_owned(),
            theme::icon_font(icon_size),
            color.gamma_multiply(fade),
        );
        painter.add(
            egui::epaint::TextShape::new(rect.center() - galley.size() / 2.0, galley, color)
                .with_angle_and_anchor(angle, Align2::CENTER_CENTER),
        );
    }
    response.on_hover_text(label)
}

/// Three bars that bounce while music plays and rest while paused.
struct NowPlayingBars {
    playing: bool,
}

impl Widget for NowPlayingBars {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let (rect, response) =
            ui.allocate_exact_size(Vec2::splat(theme::BARS_SIZE), Sense::hover());
        let animated = self.playing && ui.style().animation_time > 0.0;
        let time = if animated {
            ui.ctx().request_repaint_after(Duration::from_millis(40));
            ui.input(|input| input.time)
        } else {
            0.0
        };
        let width = rect.width() / 5.0;
        for (index, (rest, phase)) in [(0.55, 0.0), (0.85, 1.7), (0.4, 3.4)]
            .into_iter()
            .enumerate()
        {
            let wave = (std::f64::consts::TAU * time / theme::BARS_CYCLE_SECONDS + phase).sin();
            let height = if animated {
                0.3f32.mul_add(wave as f32, 0.6)
            } else {
                rest
            } * rect.height();
            let left = rect.left() + width * (2 * index) as f32;
            let bar = Rect::from_min_max(
                pos2(left, rect.bottom() - height),
                pos2(left + width, rect.bottom()),
            );
            ui.painter().rect_filled(bar, theme::PILL, theme::accent());
        }
        response
    }
}

fn empty_track(ui: &mut Ui, width: f32) {
    let (rect, _) =
        ui.allocate_exact_size(vec2(width, ui.spacing().interact_size.y), Sense::hover());
    let rail = Rect::from_center_size(rect.center(), vec2(width, ui.spacing().slider_rail_height));
    ui.painter()
        .rect_filled(rail, theme::PILL, theme::elevated());
}

struct PlayerSlider<'a> {
    slider: egui::Slider<'a>,
    width: f32,
}

impl Widget for PlayerSlider<'_> {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        ui.scope(|ui| {
            ui.spacing_mut().slider_width = self.width;
            // A disabled knob is translucent, so a trailing fill would show through it as an oval.
            if !ui.is_enabled() {
                ui.visuals_mut().slider_trailing_fill = false;
            }
            ui.add(self.slider.show_value(false))
        })
        .inner
    }
}

struct TimeLabel(f64);

impl Widget for TimeLabel {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        ui.add_sized(
            theme::TIME_SIZE,
            egui::Label::new(
                RichText::new(format_time(self.0))
                    .size(theme::TIME_FONT_SIZE)
                    .color(theme::secondary()),
            )
            .truncate(),
        )
    }
}

fn format_time(duration: f64) -> String {
    let seconds = duration as u64;
    if seconds < 3600 {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    } else {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    }
}

#[cfg(test)]
#[test]
fn sidebar_and_player_layout_stay_visible() -> std::io::Result<()> {
    let ctx = egui::Context::default();
    theme::apply(&ctx);
    let mut app = App::new(&ctx)?;
    app.view = View::Home;
    app.history.clear();
    app.model.connected = true;
    app.model.playlists = (0..500).map(|id| format!("Playlist {id}")).collect();
    app.model.status.duration = 226.0;
    app.model.status.volume = Some(42);
    app.model.song.title = "Test track".into();
    app.model.song.artist = "Test artist".into();
    app.model.outputs = Some(vec![Output {
        id: 0,
        name: "Null".into(),
        enabled: true,
    }]);

    for (origin, size) in [
        (egui::Pos2::ZERO, vec2(1715.0, 1385.0)),
        (egui::pos2(37.0, 24.0), vec2(900.0, 600.0)),
    ] {
        let screen = Rect::from_min_size(origin, size);
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.draw(ui),
        );
        output.textures_delta.clear();
        let visible_text = |label| {
            output
                .shapes
                .iter()
                .find_map(|clipped| {
                    if let egui::Shape::Text(text) = &clipped.shape
                        && text.galley.text() == label
                    {
                        let rect = Rect::from_min_size(text.pos, text.galley.size());
                        assert!(clipped.clip_rect.contains_rect(rect), "{label} is clipped");
                        return Some(rect.center());
                    }
                    None
                })
                .unwrap_or_else(|| panic!("missing {label}"))
        };
        assert!(visible_text("music-").x < screen.left() + theme::SIDEBAR_WIDTH);
        let update = visible_text(icon::REFRESH_CW);
        let button_top = update.y - theme::CONTROL_SIZE / 2.0;
        let expected_bottom =
            screen.bottom() - theme::PLAYER_HEIGHT - f32::from(theme::SIDEBAR_MARGIN.bottom);
        assert!(update.x < screen.left() + theme::SIDEBAR_WIDTH);
        assert!((update.y + theme::CONTROL_SIZE / 2.0 - expected_bottom).abs() < 2.0);
        let playlist_rows = output.shapes.iter().filter(|clipped| {
            matches!(&clipped.shape, egui::Shape::Text(text) if text.galley.text() == icon::PLAYLIST)
        });
        assert!(playlist_rows.clone().count() > 0);
        for row in playlist_rows {
            assert!(row.clip_rect.bottom() <= button_top);
        }
        assert!(visible_text(albums::greeting()).x > screen.left() + theme::SIDEBAR_WIDTH);
        assert!(visible_text("Test track").x < screen.center().x);
        assert!(visible_text("Test artist").x < screen.center().x);
        assert!((visible_text(icon::PLAY).x - screen.center().x).abs() < 2.0);
        assert!(visible_text("3:46").x > screen.center().x);
        assert!(visible_text(icon::QUEUE).x > visible_text(icon::SPEAKER).x);
    }

    Ok(())
}
