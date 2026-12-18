use eframe::egui::{self, Color32, CornerRadius, FontFamily, Margin, RichText, Stroke};

pub const BACKGROUND: Color32 = Color32::from_rgb(0x14, 0x16, 0x1B);
pub const SURFACE: Color32 = Color32::from_rgb(0x1C, 0x1F, 0x26);
pub const ELEVATED: Color32 = Color32::from_rgb(0x25, 0x29, 0x33);
pub const TEXT: Color32 = Color32::from_rgb(0xF2, 0xF3, 0xF5);
pub const SECONDARY: Color32 = Color32::from_rgb(0x9A, 0xA0, 0xAA);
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
pub const OUTPUT_WIDTH: f32 = 48.0;
pub const OUTPUT_MENU_WIDTH: f32 = 180.0;
pub const OUTPUT_ICON_SIZE: f32 = 18.0;
pub const SIDEBAR_WIDTH: f32 = 240.0;
pub const SIDEBAR_MARGIN: Margin = Margin::symmetric(16, 22);
pub const BRAND_SIZE: f32 = 26.0;
pub const BRAND_GAP: f32 = 28.0;
pub const NAV_FONT_SIZE: f32 = 15.0;
pub const NAV_HEIGHT: f32 = 38.0;
pub const SECTION_GAP: f32 = 24.0;
pub const SECTION_FONT_SIZE: f32 = 14.0;
pub const QUEUE_MARGIN: i8 = 20;
pub const QUEUE_TITLE_SIZE: f32 = 22.0;
pub const PAGE_MARGIN: i8 = 32;
pub const PAGE_TITLE_SIZE: f32 = 36.0;
pub const NOTICE_MARGIN: Margin = Margin::symmetric(12, 8);
pub const TOAST_TEXT_WIDTH: f32 = 240.0;
pub const DIALOG_WIDTH: f32 = 300.0;
pub const DIALOG_TITLE_SIZE: f32 = 19.0;
pub const SMALL_FONT_SIZE: f32 = 12.0;

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |style| {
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
        visuals.slider_trailing_fill = true;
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
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    #[cfg(inter_fonts)]
    install_inter(&mut fonts);
    ctx.set_fonts(fonts);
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
