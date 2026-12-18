use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::Hash,
};

use crate::theme::icons as icon;
use eframe::egui::{self, Align2, Color32, Ui, Vec2, Widget};

use crate::{
    mpd::{AlbumKey, COVER_PIXELS, Cover},
    theme,
};

const CACHE_CAPACITY: usize = 256;
const IN_FLIGHT_LIMIT: usize = 8;

pub(super) struct Covers {
    textures: Lru<AlbumKey, CoverTexture>,
    pub pending: HashSet<AlbumKey>,
    pub missing: HashSet<AlbumKey>,
}

impl Default for Covers {
    fn default() -> Self {
        Self {
            textures: Lru::new(CACHE_CAPACITY),
            pending: HashSet::new(),
            missing: HashSet::new(),
        }
    }
}

impl Covers {
    pub fn request(&mut self, key: &AlbumKey) -> bool {
        self.pending.len() < IN_FLIGHT_LIMIT
            && !self.textures.entries.contains_key(key)
            && !self.missing.contains(key)
            && self.pending.insert(key.clone())
    }

    pub fn get(&mut self, key: &AlbumKey) -> Option<&CoverTexture> {
        self.textures.get(key)
    }

    /// Draws the cover if its texture is loaded; `radius` lets a mosaic round only its outer corners.
    pub fn paint(
        &mut self,
        ui: &Ui,
        key: &AlbumKey,
        rect: egui::Rect,
        radius: egui::CornerRadius,
    ) -> bool {
        let Some(cover) = self.textures.get(key) else {
            return false;
        };
        egui::Image::new(&cover.texture)
            .corner_radius(radius)
            .paint_at(ui, rect);
        true
    }

    pub fn has_art(&self, key: &AlbumKey) -> bool {
        !self.missing.contains(key)
    }

    pub fn receive(&mut self, ctx: &egui::Context, key: AlbumKey, cover: Option<Cover>) {
        self.pending.remove(&key);
        if let Some(cover) = cover {
            let image = egui::ColorImage::from_rgba_unmultiplied([COVER_PIXELS; 2], &cover.rgba);
            let texture = ctx.load_texture("Album cover", image, egui::TextureOptions::LINEAR);
            self.textures.insert(
                key,
                CoverTexture {
                    texture,
                    gradient_top: theme::album_gradient_top(cover.average),
                },
            );
        } else {
            self.missing.insert(key);
        }
    }
}

pub(super) struct CoverTexture {
    texture: egui::TextureHandle,
    pub gradient_top: Color32,
}

pub(super) struct CoverImage<'a> {
    pub size: f32,
    pub cover: Option<&'a CoverTexture>,
}

impl Widget for CoverImage<'_> {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(self.size), egui::Sense::hover());
        if !ui.is_rect_visible(rect) {
            return response;
        }
        let opacity = ui.ctx().animate_bool_with_time(
            response.id.with("art"),
            self.cover.is_some(),
            ui.style().animation_time,
        );
        let painter = ui.painter();
        painter.add(theme::ALBUM_CARD_SHADOW.as_shape(rect, theme::CARD));
        painter.rect_filled(rect, theme::CARD, theme::SURFACE);
        if opacity < 1.0 {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                icon::MUSIC_NOTE,
                theme::icon_font(self.size * theme::ALBUM_COVER_ICON_SCALE),
                theme::SECONDARY.gamma_multiply(1.0 - opacity),
            );
        }
        if let Some(cover) = self.cover {
            egui::Image::new(&cover.texture)
                .corner_radius(theme::CARD)
                .tint(Color32::WHITE.gamma_multiply(opacity))
                .paint_at(ui, rect);
        }
        response
    }
}

struct Lru<K, V> {
    capacity: usize,
    entries: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Clone + Eq + Hash, V> Lru<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        let entry = self.entries.get(key)?;
        Self::touch(&mut self.order, key);
        Some(entry)
    }

    fn insert(&mut self, key: K, value: V) {
        Self::touch(&mut self.order, &key);
        self.entries.insert(key, value);
        if self.entries.len() > self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.entries.remove(&oldest);
        }
    }

    fn touch(order: &mut VecDeque<K>, key: &K) {
        if let Some(index) = order.iter().position(|entry| entry == key) {
            order.remove(index);
        }
        order.push_back(key.clone());
    }
}

#[cfg(test)]
#[test]
fn evicts_least_recently_used_cover() {
    let mut cache = Lru::new(2);
    cache.insert("first", 1);
    cache.insert("second", 2);
    assert_eq!(cache.get(&"first"), Some(&1));
    cache.insert("third", 3);
    assert_eq!(cache.get(&"second"), None);
    cache.insert("first", 4);
    cache.insert("fourth", 5);
    assert_eq!(cache.get(&"first"), Some(&4));
    assert_eq!(cache.get(&"third"), None);
    assert_eq!(cache.get(&"fourth"), Some(&5));
}
