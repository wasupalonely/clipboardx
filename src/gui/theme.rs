//! Turns `[appearance]` into egui colors, text sizes and fonts.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Stroke, Style, TextStyle,
};

use crate::appearance::{Appearance, FontSource, Rgb, font_source, fontconfig_match};

/// The name the user's font is registered under in egui.
const USER_FONT: &str = "user-font";

pub(crate) fn color(Rgb(red, green, blue): Rgb) -> Color32 {
    Color32::from_rgb(red, green, blue)
}

/// Colors and text sizes for `appearance`, starting from egui's dark or light style.
pub(crate) fn style_for(appearance: &Appearance) -> Style {
    let palette = appearance.palette;
    let mut visuals = if appearance.theme.is_dark() {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.panel_fill = color(palette.background);
    visuals.window_fill = color(palette.background);
    visuals.extreme_bg_color = color(palette.background);
    visuals.faint_bg_color = color(palette.selection).gamma_multiply(0.4);
    visuals.override_text_color = Some(color(palette.text));
    visuals.weak_text_color = Some(color(palette.muted));
    visuals.selection.bg_fill = color(palette.selection);
    visuals.selection.stroke = Stroke::new(1.0, color(palette.accent));
    visuals.hyperlink_color = color(palette.accent);
    visuals.window_stroke = Stroke::new(1.0, color(palette.border));
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, color(palette.border));

    let size = appearance.font_size as f32;
    let text_styles = [
        (TextStyle::Small, FontId::proportional(size * 0.8)),
        (TextStyle::Body, FontId::proportional(size)),
        (TextStyle::Button, FontId::proportional(size)),
        (TextStyle::Heading, FontId::proportional(size * 1.2)),
        (TextStyle::Monospace, FontId::monospace(size)),
    ]
    .into();
    Style {
        visuals,
        text_styles,
        ..Style::default()
    }
}

/// `~/fonts/x.ttf` with `home` as the home directory; other paths are kept.
pub(crate) fn expand_home(path: &Path, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix("~"), home) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    }
}

/// Loads the font `appearance.font` names into `context`, in front of the built-in
/// fonts (which still supply characters it lacks), and makes every text monospaced
/// when asked. Returns why the font could not be used; the built-in fonts stay then.
pub(crate) fn install_fonts(context: &egui::Context, appearance: &Appearance) -> Option<String> {
    let mut fonts = FontDefinitions::default();
    let mut problem = None;
    if let Some(setting) = &appearance.font {
        match load_font(setting) {
            Ok(bytes) => {
                fonts
                    .font_data
                    .insert(USER_FONT.into(), Arc::new(FontData::from_owned(bytes)));
                for family in [FontFamily::Proportional, FontFamily::Monospace] {
                    fonts
                        .families
                        .entry(family)
                        .or_default()
                        .insert(0, USER_FONT.into());
                }
            }
            Err(font_error) => {
                problem = Some(format!(
                    "appearance.font: {font_error} (using the built-in font)"
                ));
            }
        }
    }
    if appearance.monospace {
        let monospace = fonts.families[&FontFamily::Monospace].clone();
        fonts.families.insert(FontFamily::Proportional, monospace);
    }
    context.set_fonts(fonts);
    problem
}

fn load_font(setting: &str) -> Result<Vec<u8>, String> {
    let path = match font_source(setting) {
        FontSource::File(path) => {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            expand_home(&path, home.as_deref())
        }
        FontSource::Family(family) => find_family(&family)?,
    };
    let bytes = std::fs::read(&path)
        .map_err(|read_error| format!("cannot read font file {}: {read_error}", path.display()))?;
    if !egui_accepts_font(bytes.clone()) {
        return Err(format!(
            "{} is not a TrueType or OpenType font",
            path.display()
        ));
    }
    Ok(bytes)
}

/// Asks fontconfig where the family's regular face is.
fn find_family(family: &str) -> Result<PathBuf, String> {
    let answer = Command::new("fc-match")
        .arg("--format=%{file}\n%{family}")
        .arg(family)
        .output()
        .map_err(|run_error| {
            format!("cannot look up font `{family}` (is fontconfig installed?): {run_error}")
        })?;
    fontconfig_match(family, &String::from_utf8_lossy(&answer.stdout))
}

/// egui only parses font bytes on the first frame, and panics if it cannot; trying
/// them on a throwaway context first turns that into a notice. The check runs egui's
/// own parser, so whatever passes here also loads in the window.
pub(crate) fn egui_accepts_font(bytes: Vec<u8>) -> bool {
    let mut fonts = FontDefinitions::default();
    fonts
        .font_data
        .insert(USER_FONT.into(), Arc::new(FontData::from_owned(bytes)));
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, USER_FONT.into());
    let probe = egui::Context::default();
    probe.set_fonts(fonts);
    // Silences the panic message: a rejected font is reported as a notice instead.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let accepted = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let mut output = probe.run_ui(egui::RawInput::default(), |ui| {
            ui.label("Ab");
        });
        // Nothing renders this frame; egui insists unused texture updates are cleared.
        output.textures_delta.clear();
    }))
    .is_ok();
    std::panic::set_hook(previous_hook);
    accepted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::Theme;

    fn appearance(theme: Theme) -> Appearance {
        Appearance {
            theme,
            palette: theme.palette(),
            font: None,
            font_size: 14,
            monospace: false,
            width: 640,
            height: 420,
        }
    }

    #[test]
    fn palette_colors_reach_the_egui_style() {
        let mut terminal = appearance(Theme::Terminal);
        terminal.palette.accent = Rgb(1, 2, 3);
        let palette = terminal.palette;

        let visuals = style_for(&terminal).visuals;

        assert!(visuals.dark_mode);
        assert_eq!(visuals.panel_fill, color(palette.background));
        assert_eq!(visuals.window_fill, color(palette.background));
        assert_eq!(visuals.override_text_color, Some(color(palette.text)));
        assert_eq!(visuals.weak_text_color(), color(palette.muted));
        assert_eq!(visuals.selection.bg_fill, color(palette.selection));
        assert_eq!(visuals.window_stroke.color, color(palette.border));
        assert_eq!(visuals.hyperlink_color, Color32::from_rgb(1, 2, 3));
    }

    #[test]
    fn light_theme_starts_from_the_light_style() {
        assert!(!style_for(&appearance(Theme::Light)).visuals.dark_mode);
    }

    #[test]
    fn font_size_sets_every_text_style_in_proportion() {
        let mut large = appearance(Theme::Dark);
        large.font_size = 20;

        let styles = style_for(&large).text_styles;

        assert_eq!(styles[&TextStyle::Body].size, 20.0);
        assert_eq!(styles[&TextStyle::Button].size, 20.0);
        assert_eq!(styles[&TextStyle::Monospace].size, 20.0);
        assert_eq!(styles[&TextStyle::Small].size, 16.0);
        assert_eq!(styles[&TextStyle::Heading].size, 24.0);
    }

    #[test]
    fn bytes_that_are_not_a_font_are_refused_before_egui_sees_them() {
        assert!(!egui_accepts_font(b"not a font at all".to_vec()));
    }

    #[test]
    fn a_real_font_is_accepted() {
        let built_in = FontDefinitions::default();
        let (_, data) = built_in.font_data.iter().next().unwrap();

        assert!(egui_accepts_font(data.font.as_ref().as_ref().to_vec()));
    }

    #[test]
    fn tilde_paths_start_at_home() {
        let home = Path::new("/home/someone");

        assert_eq!(
            expand_home(Path::new("~/fonts/Iosevka.ttf"), Some(home)),
            PathBuf::from("/home/someone/fonts/Iosevka.ttf")
        );
        assert_eq!(
            expand_home(Path::new("/usr/share/fonts/a.ttf"), Some(home)),
            PathBuf::from("/usr/share/fonts/a.ttf")
        );
        assert_eq!(
            expand_home(Path::new("~/a.ttf"), None),
            PathBuf::from("~/a.ttf")
        );
    }
}
