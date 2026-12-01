//! Themes. Every color, the font sizes and the corner radius come from the
//! active theme, so a theme file restyles the whole app.
//!
//! Themes use gpui-component's theme format. The app ships its own, and
//! loads any more from the themes folder in its config folder, reloading
//! them when they change. The `theme` setting picks one by name.

use std::path::PathBuf;
use std::rc::Rc;

use gpui::App;
use gpui_component::{Theme, ThemeConfig, ThemeRegistry};

use crate::ui::sizes;

/// The themes that ship with the app.
const BUILT_IN: &str = include_str!("../../themes/agent-review.json");

/// The theme used unless the settings pick another.
pub const DEFAULT: &str = "Agent Review Dark";

/// Installs the theme named `name`, or the default one, and keeps it up to
/// date with the files in `dir`.
pub fn init(name: Option<String>, dir: PathBuf, cx: &mut App) {
    load_built_in(cx);
    apply(name.as_deref(), cx);
    let watched = ThemeRegistry::watch_dir(dir, cx, move |cx| {
        // Reloading the folder drops the themes that didn't come from it.
        load_built_in(cx);
        apply(name.as_deref(), cx);
    });
    if let Err(err) = watched {
        eprintln!("agent-review: could not load the themes: {err:#}");
    }
}

fn load_built_in(cx: &mut App) {
    // Themes already loaded from the folder keep their place, so a theme file
    // there overrides the built-in theme of the same name.
    ThemeRegistry::global_mut(cx).load_themes_from_str(BUILT_IN).expect("the built-in themes are valid");
}

fn apply(name: Option<&str>, cx: &mut App) {
    let themes = ThemeRegistry::global(cx).themes();
    let chosen = name.and_then(|name| themes.get(name));
    if let Some(name) = name
        && chosen.is_none()
    {
        eprintln!("agent-review: no theme named {name}, using {DEFAULT}");
    }
    let theme = chosen.or_else(|| themes.get(DEFAULT)).map(Rc::clone);
    if let Some(theme) = theme {
        install(&theme, cx);
    }
}

fn install(theme: &Rc<ThemeConfig>, cx: &mut App) {
    Theme::update(cx, |current| {
        current.apply_config(theme);
        // gpui-component sizes its widgets' text and icons from the base size.
        current.font_size = current.font_size.max(gpui::px(sizes::MIN_BASE));
    });
    cx.refresh_windows();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_themes_parse_and_include_the_default() {
        let set: serde_json::Value = serde_json::from_str(BUILT_IN).unwrap();
        let names: Vec<_> = set["themes"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&DEFAULT));
    }
}
