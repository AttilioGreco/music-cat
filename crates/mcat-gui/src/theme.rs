use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, RichText, Stroke,
};

pub const BACKGROUND: Color32 = Color32::from_rgb(0x14, 0x16, 0x1B);
pub const SURFACE: Color32 = Color32::from_rgb(0x1C, 0x1F, 0x26);
pub const ELEVATED: Color32 = Color32::from_rgb(0x25, 0x29, 0x33);
pub const TEXT: Color32 = Color32::from_rgb(0xF2, 0xF3, 0xF5);
pub const SECONDARY: Color32 = Color32::from_rgb(0x9A, 0xA0, 0xAA);
pub const ERROR: Color32 = Color32::from_rgb(0xFF, 0x6B, 0x6B);
pub const ERROR_FILL: Color32 = Color32::from_rgb(0xC9, 0x3C, 0x3C);
pub const ACCENT: Color32 = Color32::from_rgb(0xFF, 0x8A, 0x3D);
pub const CARD: CornerRadius = CornerRadius::same(8);
// egui stores radii as u8 and clamps them to fit the shape.
pub const PILL: CornerRadius = CornerRadius::same(u8::MAX);

pub const WINDOW_SIZE: [f32; 2] = [1280.0, 800.0];
pub const MIN_WINDOW_SIZE: [f32; 2] = [900.0, 600.0];
pub const PLAYER_HEIGHT: f32 = 88.0;
pub const PLAYER_MARGIN: Margin = Margin::symmetric(20, 8);
pub const TRACK_MIN_WIDTH: f32 = 280.0;
pub const TRANSPORT_MAX_WIDTH: f32 = 720.0;
pub const PLAYER_GAP: f32 = 12.0;
pub const PLAYER_ROW_GAP: f32 = 2.0;
pub const COVER_SIZE: f32 = 56.0;
pub const COVER_ICON_SIZE: f32 = 24.0;
pub const CONTROL_SIZE: f32 = 32.0;
pub const CONTROL_ICON_SIZE: f32 = 19.0;
pub const CONTROL_PADDING: f32 = 6.0;
pub const PLAY_SIZE: f32 = 44.0;
pub const PLAY_ICON_SIZE: f32 = 23.0;
pub const TIME_SIZE: [f32; 2] = [46.0, 16.0];
pub const TIME_FONT_SIZE: f32 = 11.0;
pub const OPTIONS_GAP: f32 = 5.0;
pub const VOLUME_WIDTH: f32 = 88.0;
pub const OUTPUT_MENU_WIDTH: f32 = 180.0;
pub const OUTPUT_ICON_SIZE: f32 = 18.0;
pub const SIDEBAR_WIDTH: f32 = 240.0;
pub const SIDEBAR_MARGIN: Margin = Margin::symmetric(16, 22);
pub const BRAND_SIZE: f32 = 26.0;
pub const BRAND_GAP: f32 = 28.0;
pub const NAV_FONT_SIZE: f32 = 15.0;
pub const NAV_HEIGHT: f32 = 38.0;
pub const NAV_ICON_SIZE: f32 = 18.0;
pub const NAV_ICON_GAP: f32 = 12.0;
pub const SECTION_GAP: f32 = 24.0;
pub const SECTION_FONT_SIZE: f32 = 14.0;
pub const QUEUE_MARGIN: i8 = 20;
pub const QUEUE_WIDTH: f32 = 360.0;
pub const QUEUE_ROW_HEIGHT: f32 = 56.0;
pub const QUEUE_COVER_SIZE: f32 = 40.0;
pub const QUEUE_COVER_RADIUS: CornerRadius = CornerRadius::same(4);
pub const QUEUE_TEXT_GAP: f32 = 10.0;
pub const QUEUE_TITLE_SIZE: f32 = 22.0;
pub const PAGE_MARGIN: i8 = 32;
pub const PAGE_TITLE_SIZE: f32 = 36.0;
pub const NOTICE_MARGIN: Margin = Margin::symmetric(12, 8);
pub const TOAST_TEXT_WIDTH: f32 = 240.0;
pub const DIALOG_MARGIN: Margin = Margin::same(20);
pub const DIALOG_WIDTH: f32 = 300.0;
pub const ABOUT_WIDTH: f32 = 480.0;
pub const ABOUT_LABEL_WIDTH: f32 = 96.0;
pub const ABOUT_CONTENT_HEIGHT: f32 = 350.0;
pub const DIALOG_TITLE_SIZE: f32 = 19.0;
pub const SMALL_FONT_SIZE: f32 = 12.0;
pub const ALBUM_CARD_MIN: f32 = 180.0;
pub const SEARCH_ALBUM_CARD_WIDTH: f32 = 132.0;
pub const SEARCH_ARTIST_CHIP_WIDTH: f32 = 200.0;
pub const SEARCH_FIELD_MARGIN: Margin = Margin::symmetric(12, 4);
pub const ALBUM_GAP: f32 = 24.0;
pub const ALBUM_CARD_PADDING: f32 = 8.0;
pub const ALBUM_CARD_LABELS: f32 = 44.0;
pub const ALBUM_CARD_SHADOW: egui::Shadow = egui::Shadow {
    offset: [0, 3],
    blur: 12,
    spread: 0,
    color: Color32::from_black_alpha(70),
};
pub const ALBUM_COVER_SIZE: f32 = 232.0;
pub const ALBUM_COVER_ICON_SCALE: f32 = 0.22;
pub const ALBUM_TITLE_SIZE: f32 = 50.0;
pub const ALBUM_EYEBROW_SIZE: f32 = 12.0;
pub const ALBUM_META_SIZE: f32 = 14.0;
pub const ALBUM_PLAY_SIZE: f32 = 56.0;
pub const TRACK_ROW_HEIGHT: f32 = 48.0;
pub const TABLE_HEADER_HEIGHT: f32 = 26.0;
pub const TRACK_NUMBER_WIDTH: f32 = 40.0;
pub const TRACK_DURATION_WIDTH: f32 = 70.0;
pub const TABLE_ROW_GAP: f32 = 2.0;
pub const TAG_PREVIEW_ROW_HEIGHT: f32 = 44.0;
pub const TAG_UNDO_DETAILS_HEIGHT: f32 = 220.0;
pub const TAG_PREVIEW_NOW_SHARE: f32 = 0.4;
pub const DIVIDER: Stroke = Stroke {
    width: 1.0,
    color: ELEVATED,
};
pub const CHIP_FONT_SIZE: f32 = 11.0;
pub const CHIP_PADDING: [f32; 2] = [8.0, 3.0];
pub const CHIP_INSET: f32 = 6.0;
pub const ROW_ACTION_WIDTH: f32 = 44.0;
pub const ALBUM_COLUMN_SHARE: f32 = 0.35;
pub const ALBUM_COLUMN_MIN_TABLE: f32 = 640.0;
pub const DRAG_EDGE: f32 = 48.0;
pub const DRAG_SCROLL_SPEED: f32 = 14.0;
pub const DROP_LINE_WIDTH: f32 = 2.0;
pub const MENU_MAX_HEIGHT: f32 = 260.0;
pub const MENU_WIDTH: f32 = 200.0;
pub const BARS_SIZE: f32 = 16.0;
pub const BARS_CYCLE_SECONDS: f64 = 1.2;
pub const UPDATE_CYCLE_SECONDS: f64 = 1.0;
pub const MOTION_SECONDS: f32 = 0.15;
const ICON_FAMILY: &str = "Lucide";

/// Codepoints from lucide-static's `font/info.json`.
pub mod icons {
    pub const CHECK: &str = "\u{e06c}";
    pub const COPY: &str = "\u{e09e}";
    pub const ELLIPSIS: &str = "\u{e0b6}";
    pub const PENCIL: &str = "\u{e1f9}";
    pub const TRASH: &str = "\u{e18e}";
    pub const ARROW_LEFT: &str = "\u{e048}";
    pub const HOUSE: &str = "\u{e0f5}";
    pub const INFO: &str = "\u{e0f9}";
    pub const LIST_PLUS: &str = "\u{e23f}";
    pub const SEARCH: &str = "\u{e151}";
    pub const MICROPHONE: &str = "\u{e349}";
    pub const MUSIC_NOTE: &str = "\u{e122}";
    pub const PLAYLIST: &str = "\u{e2e0}";
    pub const PAUSE: &str = "\u{e12e}";
    pub const PLAY: &str = "\u{e13c}";
    pub const PLUG: &str = "\u{e37f}";
    pub const PLUS: &str = "\u{e13d}";
    pub const QUEUE: &str = "\u{e106}";
    pub const REFRESH_CW: &str = "\u{e145}";
    pub const REPEAT: &str = "\u{e146}";
    pub const SHUFFLE: &str = "\u{e15e}";
    pub const SKIP_BACK: &str = "\u{e15f}";
    pub const SKIP_FORWARD: &str = "\u{e160}";
    pub const SPEAKER: &str = "\u{e166}";
    pub const VOLUME: &str = "\u{e1ab}";
    pub const VOLUME_OFF: &str = "\u{e1ac}";
    pub const VINYL: &str = "\u{e494}";
    pub const X: &str = "\u{e1b2}";
}

pub fn dialog_frame(style: &egui::Style) -> egui::Frame {
    Frame::popup(style)
        .inner_margin(DIALOG_MARGIN)
        .corner_radius(CARD)
}

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |style| {
        style.animation_time = if std::env::var_os("MCAT_GUI_REDUCE_MOTION").is_some() {
            0.0
        } else {
            MOTION_SECONDS
        };
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(8.0, 4.0);
        let visuals = &mut style.visuals;
        visuals.override_text_color = Some(TEXT);
        visuals.weak_text_color = Some(SECONDARY);
        visuals.panel_fill = BACKGROUND;
        visuals.window_fill = SURFACE;
        visuals.window_stroke = Stroke::new(1.0, ELEVATED);
        visuals.window_corner_radius = CARD;
        visuals.menu_corner_radius = CARD;
        visuals.extreme_bg_color = BACKGROUND;
        visuals.faint_bg_color = ELEVATED;
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke = Stroke::new(1.0, BACKGROUND);
        visuals.hyperlink_color = ACCENT;
        visuals.text_cursor.stroke = Stroke::new(2.0, ACCENT);
        visuals.slider_trailing_fill = true;
        visuals.handle_shape = egui::style::HandleShape::Circle;
        for widget in [
            &mut visuals.widgets.noninteractive,
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
        ] {
            widget.corner_radius = CARD;
            widget.bg_fill = ELEVATED;
            widget.weak_bg_fill = ELEVATED;
            widget.bg_stroke = Stroke::NONE;
            widget.fg_stroke = Stroke::new(1.0, TEXT);
            widget.expansion = 0.0;
        }
    });

    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "lucide".into(),
        egui::FontData::from_static(include_bytes!("../assets/fonts/lucide.ttf")).into(),
    );
    // A dedicated family: Inter also maps private-use code points.
    fonts
        .families
        .insert(FontFamily::Name(ICON_FAMILY.into()), vec!["lucide".into()]);
    #[cfg(inter_fonts)]
    install_inter(&mut fonts);
    ctx.set_fonts(fonts);
}

pub fn icon_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(ICON_FAMILY.into()))
}

pub fn icon(glyph: &str, size: f32) -> RichText {
    RichText::new(glyph).font(icon_font(size))
}

pub fn album_gradient_top(average: [u8; 3]) -> Color32 {
    let [r, g, b] = average;
    let color = Color32::from_rgb(r, g, b);
    let max_luminance = (luminance(SECONDARY) + 0.05) / 4.5 - 0.05;
    if luminance(color) <= max_luminance {
        return color;
    }

    let mut dark = 0.0;
    let mut light = 1.0;
    for _ in 0..10 {
        let fraction = (dark + light) / 2.0;
        if luminance(BACKGROUND.lerp_to_gamma(color, fraction)) <= max_luminance {
            dark = fraction;
        } else {
            light = fraction;
        }
    }
    BACKGROUND.lerp_to_gamma(color, dark)
}

fn luminance(color: Color32) -> f32 {
    let linear = |channel: u8| {
        let srgb = f32::from(channel) / 255.0;
        if srgb <= 0.04045 {
            srgb / 12.92
        } else {
            ((srgb + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
}

#[cfg(test)]
#[test]
fn album_gradient_preserves_text_contrast() {
    assert_eq!(
        album_gradient_top([10, 12, 14]),
        Color32::from_rgb(10, 12, 14)
    );
    for average in [
        [255, 255, 255],
        [250, 70, 24],
        [0, 255, 200],
        [40, 100, 255],
    ] {
        let top = album_gradient_top(average);
        for color in [TEXT, SECONDARY] {
            assert!((luminance(color) + 0.05) / (luminance(top) + 0.05) >= 4.5);
        }
    }
}

#[cfg(inter_fonts)]
fn install_inter(fonts: &mut egui::FontDefinitions) {
    for (name, data) in [
        (
            "Inter",
            include_bytes!("../assets/fonts/Inter-Regular.ttf").as_slice(),
        ),
        (
            "Inter SemiBold",
            include_bytes!("../assets/fonts/Inter-SemiBold.ttf").as_slice(),
        ),
        (
            "Inter Bold",
            include_bytes!("../assets/fonts/Inter-Bold.ttf").as_slice(),
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), egui::FontData::from_static(data).into());
        if name == "Inter" {
            fonts
                .families
                .entry(FontFamily::Proportional)
                .or_default()
                .insert(0, name.into());
        } else {
            let mut family = vec![name.into()];
            family.extend(
                fonts
                    .families
                    .get(&FontFamily::Proportional)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
            fonts.families.insert(FontFamily::Name(name.into()), family);
        }
    }
}

pub fn semibold(text: impl Into<String>) -> RichText {
    weighted(text, "Inter SemiBold")
}

pub fn accent_hover() -> Color32 {
    ACCENT.lerp_to_gamma(Color32::WHITE, 0.18)
}

pub fn bold(text: impl Into<String>) -> RichText {
    weighted(text, "Inter Bold")
}

fn weighted(text: impl Into<String>, family: &'static str) -> RichText {
    let font = if cfg!(inter_fonts) {
        FontFamily::Name(family.into())
    } else {
        FontFamily::Proportional
    };
    RichText::new(text).family(font).strong()
}
