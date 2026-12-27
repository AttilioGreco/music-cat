//! Colours, read once at start from `~/.config/music-cat/theme.json`, or from
//! the file shared by the desktop apps, `~/.config/desktop-theme.json`.
//! Missing keys keep the built-in colours, unknown keys are ignored.
use std::path::PathBuf;
use std::sync::OnceLock;

use eframe::egui::Color32;

use super::luminance;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Palette {
    background: Color32,
    surface: Color32,
    elevated: Color32,
    text: Color32,
    muted: Color32,
    accent: Color32,
    /// Text and icons on top of the accent.
    on_accent: Color32,
    error: Color32,
    /// Fill of destructive buttons, under white text.
    error_fill: Color32,
}

const BUILT_IN: Palette = Palette {
    background: Color32::from_rgb(0x14, 0x16, 0x1B),
    surface: Color32::from_rgb(0x1C, 0x1F, 0x26),
    elevated: Color32::from_rgb(0x25, 0x29, 0x33),
    text: Color32::from_rgb(0xF2, 0xF3, 0xF5),
    muted: Color32::from_rgb(0x9A, 0xA0, 0xAA),
    accent: Color32::from_rgb(0xFF, 0x8A, 0x3D),
    on_accent: Color32::from_rgb(0x14, 0x16, 0x1B),
    error: Color32::from_rgb(0xFF, 0x6B, 0x6B),
    error_fill: Color32::from_rgb(0xC9, 0x3C, 0x3C),
};

fn palette() -> &'static Palette {
    static PALETTE: OnceLock<Palette> = OnceLock::new();
    // Tests check the built-in colours, whatever the desktop uses.
    PALETTE.get_or_init(|| if cfg!(test) { BUILT_IN } else { load() })
}

pub fn background() -> Color32 {
    palette().background
}

pub fn surface() -> Color32 {
    palette().surface
}

pub fn elevated() -> Color32 {
    palette().elevated
}

pub fn text() -> Color32 {
    palette().text
}

pub fn secondary() -> Color32 {
    palette().muted
}

pub fn accent() -> Color32 {
    palette().accent
}

pub fn on_accent() -> Color32 {
    palette().on_accent
}

pub fn error() -> Color32 {
    palette().error
}

pub fn error_fill() -> Color32 {
    palette().error_fill
}

fn load() -> Palette {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")));
    let Some(config) = config else {
        return BUILT_IN;
    };
    for path in [
        config.join("music-cat/theme.json"),
        config.join("desktop-theme.json"),
    ] {
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let (palette, problems) = parse(&text);
                for problem in problems {
                    eprintln!("theme {}: {problem}", path.display());
                }
                return palette;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => eprintln!("theme {}: {e}", path.display()),
        }
    }
    BUILT_IN
}

/// A wrong value only loses its own colour.
fn parse(text: &str) -> (Palette, Vec<String>) {
    let mut palette = BUILT_IN;
    let mut problems = Vec::new();
    let file: serde_json::Value = match serde_json::from_str(text) {
        Ok(file) => file,
        Err(e) => return (palette, vec![e.to_string()]),
    };
    let mut read = |key: &str, slot: &mut Color32| {
        let Some(value) = file["colors"].get(key) else {
            return false;
        };
        let color = value.as_str().and_then(|hex| Color32::from_hex(hex).ok());
        match color {
            Some(color) => *slot = color,
            None => problems.push(format!("{key} is not a colour: {value}")),
        }
        color.is_some()
    };
    read("background", &mut palette.background);
    read("surface", &mut palette.surface);
    read("elevated", &mut palette.elevated);
    read("text", &mut palette.text);
    read("muted", &mut palette.muted);
    let themed_accent = read("accent", &mut palette.accent);
    let themed_on_accent = read("on_accent", &mut palette.on_accent);
    let themed_error = read("error", &mut palette.error);
    if !read("error_fill", &mut palette.error_fill) && themed_error {
        palette.error_fill = under_white(palette.error);
    }
    if !themed_on_accent && themed_accent {
        palette.on_accent = readable_on(palette.accent);
    }
    if contrast(palette.text, palette.background) < MIN_CONTRAST {
        problems.push("text is unreadable on background, keeping the built-in pair".into());
        palette.text = BUILT_IN.text;
        palette.background = BUILT_IN.background;
    }
    (palette, problems)
}

/// WCAG AA for normal text.
const MIN_CONTRAST: f32 = 4.5;

fn contrast(a: Color32, b: Color32) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Black or white, whichever reads better on `fill`.
fn readable_on(fill: Color32) -> Color32 {
    if contrast(Color32::BLACK, fill) > contrast(Color32::WHITE, fill) {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

/// Darkens `color` by 40% or more, until a white label reads on it.
fn under_white(color: Color32) -> Color32 {
    (8..=20)
        .map(|step| color.lerp_to_gamma(Color32::BLACK, step as f32 / 20.0))
        .find(|&fill| contrast(fill, Color32::WHITE) >= MIN_CONTRAST)
        .unwrap_or(Color32::BLACK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_keys_keep_the_built_in_colours() {
        let (palette, problems) = parse(r##"{"colors":{"accent":"#d8d8de","success":"#a6cfab"}}"##);
        assert!(problems.is_empty());
        assert_eq!(palette.accent, Color32::from_rgb(0xD8, 0xD8, 0xDE));
        assert_eq!(palette.error_fill, BUILT_IN.error_fill);
        assert_eq!(palette.text, BUILT_IN.text);
    }

    #[test]
    fn a_wrong_value_loses_only_itself() {
        let (palette, problems) =
            parse(r##"{"colors":{"accent":"orange","surface":3,"text":"#ffffff"}}"##);
        assert_eq!(problems.len(), 2);
        assert_eq!(palette.accent, BUILT_IN.accent);
        assert_eq!(palette.text, Color32::WHITE);
        assert_eq!(parse("not json").0, BUILT_IN);
    }

    #[test]
    fn the_destructive_fill_follows_the_error_colour() {
        let (palette, _) = parse(r##"{"colors":{"error":"#e79a9c"}}"##);
        assert_ne!(palette.error_fill, BUILT_IN.error_fill);
        assert_ne!(palette.error_fill, palette.error);
    }

    #[test]
    fn on_accent_comes_from_the_file_or_from_the_accent() {
        assert_eq!(parse("{}").0.on_accent, BUILT_IN.background);
        let (palette, _) = parse(r##"{"colors":{"accent":"#d8d8de","on_accent":"#102030"}}"##);
        assert_eq!(palette.on_accent, Color32::from_rgb(0x10, 0x20, 0x30));
        let (palette, _) = parse(r##"{"colors":{"accent":"#d8d8de"}}"##);
        assert_eq!(palette.on_accent, Color32::BLACK);
        let (palette, _) = parse(r##"{"colors":{"accent":"#203080"}}"##);
        assert_eq!(palette.on_accent, Color32::WHITE);
    }

    #[test]
    fn an_unreadable_text_pair_is_dropped() {
        for file in [
            r##"{"colors":{"background":"#ffffff"}}"##,
            r##"{"colors":{"text":"#18181a"}}"##,
        ] {
            let (palette, problems) = parse(file);
            assert_eq!(problems.len(), 1);
            assert_eq!(palette.text, BUILT_IN.text);
            assert_eq!(palette.background, BUILT_IN.background);
        }
        let (palette, problems) =
            parse(r##"{"colors":{"background":"#18181a","text":"#e6e6ea"}}"##);
        assert!(problems.is_empty());
        assert_eq!(palette.background, Color32::from_rgb(0x18, 0x18, 0x1A));
        assert_eq!(palette.text, Color32::from_rgb(0xE6, 0xE6, 0xEA));
    }

    #[test]
    fn white_reads_on_the_derived_destructive_fill() {
        for error in ["#ffd0d0", "#ffffff", "#e79a9c"] {
            let (palette, _) = parse(&format!(r##"{{"colors":{{"error":"{error}"}}}}"##));
            assert!(
                contrast(palette.error_fill, Color32::WHITE) >= 4.5,
                "{error}"
            );
        }
    }
}
