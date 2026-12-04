//! Themes. Every color, the font sizes and the corner radius come from the
//! active theme, so a theme file restyles the whole app.
//!
//! Themes use gpui-component's theme format. The app ships its own, and
//! loads any more from the themes folder in its config folder, reloading
//! them when they change. The Theme setting picks light, dark or the
//! system's; the Theme file setting can name a theme file's theme to use
//! instead of the app's own of that mode.

use std::path::PathBuf;
use std::rc::Rc;

use gpui::{App, WindowAppearance};
use gpui_component::{Theme, ThemeConfig, ThemeRegistry};

use crate::ui::{settings, sizes};
use ar_store::settings::ThemeMode;

/// The themes that ship with the app.
const BUILT_IN: &str = include_str!("../../themes/agent-hub.json");

/// The theme used when dark, unless the settings pick another.
pub const DEFAULT: &str = "Agent Hub Dark";
/// The theme used when light.
pub const LIGHT: &str = "Agent Hub Light";

/// Installs the theme the settings pick, and keeps it up to date with the
/// files in `dir`.
pub fn init(dir: PathBuf, cx: &mut App) {
    load_built_in(cx);
    // A test hook (debug builds): `AR_TEST_THEME=light` starts in that theme mode.
    #[cfg(debug_assertions)]
    if let Ok(mode) = std::env::var("AR_TEST_THEME") {
        let _ = settings::store().set("appearance.theme", mode.into());
    }
    apply(cx);
    let watched = ThemeRegistry::watch_dir(dir, cx, move |cx| {
        // Reloading the folder drops the themes that didn't come from it.
        load_built_in(cx);
        apply(cx);
    });
    if let Err(err) = watched {
        tracing::error!("Could not load the themes: {err:#}");
    }
}

/// The app's own dark theme at its own size, for when the settings can't be read.
pub fn init_default(cx: &mut App) {
    load_built_in(cx);
    let theme = ThemeRegistry::global(cx).themes().get(DEFAULT).map(Rc::clone);
    if let Some(theme) = theme {
        install(&theme, 1., cx);
    }
}

fn load_built_in(cx: &mut App) {
    // Themes already loaded from the folder keep their place, so a theme file
    // there overrides the built-in theme of the same name.
    ThemeRegistry::global_mut(cx).load_themes_from_str(BUILT_IN).expect("the built-in themes are valid");
}

/// Installs the theme of the mode the settings pick (the system's, for
/// System) at the text size they pick: the theme file they name, if it's of
/// that mode, or else the app's own.
pub fn apply(cx: &mut App) {
    let (mode, name, scale) = settings::store().read(|settings| {
        (settings.appearance.theme, settings.theme.clone(), settings::Prefs::from(settings).text_scale)
    });
    let dark = match mode {
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
        ThemeMode::System => matches!(cx.window_appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark),
    };
    let themes = ThemeRegistry::global(cx).themes();
    let named = name.as_deref().and_then(|name| themes.get(name));
    if let Some(name) = &name
        && named.is_none()
    {
        tracing::warn!("No theme named {name}, using the app's own");
    }
    let chosen = named.filter(|theme| theme.mode.is_dark() == dark);
    let theme = chosen.or_else(|| themes.get(if dark { DEFAULT } else { LIGHT })).map(Rc::clone);
    if let Some(theme) = theme {
        install(&theme, scale, cx);
    }
}

fn install(theme: &Rc<ThemeConfig>, scale: f32, cx: &mut App) {
    Theme::update(cx, |current| {
        current.apply_config(theme);
        current.mode = theme.mode;
        // gpui-component sizes its widgets' text and icons from the base size.
        current.font_size = gpui::px(base_size(theme.font_size, scale));
        current.cursor_blink = current.cursor_blink.with_idle_timeout(std::time::Duration::from_secs(3));
    });
    cx.refresh_windows();
}

/// The base text size for a theme whose own is `theme_size` (the default
/// when it has none), at the Text size setting's `scale`. It starts from the
/// theme's size each time, so applying again never scales twice.
fn base_size(theme_size: Option<f32>, scale: f32) -> f32 {
    theme_size.unwrap_or(sizes::MIN_BASE).max(sizes::MIN_BASE) * scale.max(1.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_size_scales_the_themes_base_once() {
        assert!((base_size(Some(16.), 1.2) - 19.2).abs() < 1e-4);
        // Applying again starts from the theme's size, not the scaled one.
        assert!((base_size(Some(16.), 1.2) - base_size(Some(16.), 1.2)).abs() < 1e-6);
        // A theme without a size, or a smaller one, uses the default base.
        assert!((base_size(None, 1.5) - 24.).abs() < 1e-4);
        assert!((base_size(Some(10.), 1.) - sizes::MIN_BASE).abs() < 1e-6);
    }

    #[test]
    fn built_in_themes_color_what_the_highlighter_names() {
        use ar_syntax::Tag;
        let set: serde_json::Value = serde_json::from_str(BUILT_IN).unwrap();
        for theme in set["themes"].as_array().unwrap() {
            let syntax = &theme["highlight"]["syntax"];
            // Variables and punctuation keep the text's own color.
            for tag in [
                Tag::Attribute,
                Tag::Boolean,
                Tag::Comment,
                Tag::CommentDoc,
                Tag::Constant,
                Tag::Function,
                Tag::Keyword,
                Tag::Label,
                Tag::Number,
                Tag::Operator,
                Tag::Preproc,
                Tag::Property,
                Tag::PunctuationListMarker,
                Tag::String,
                Tag::StringEscape,
                Tag::StringRegex,
                Tag::Tag,
                Tag::Title,
                Tag::Type,
                Tag::VariableSpecial,
                Tag::Inserted,
                Tag::Deleted,
                Tag::Changed,
            ] {
                assert!(syntax[tag.name()]["color"].is_string(), "{} has no color for {}", theme["name"], tag.name());
            }
        }
    }

    #[test]
    fn built_in_themes_parse_and_include_the_default() {
        let set: serde_json::Value = serde_json::from_str(BUILT_IN).unwrap();
        let names: Vec<_> = set["themes"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&DEFAULT));
        assert!(names.contains(&LIGHT));
    }
}
