//! The app's icons: Lucide, one set, drawn alike (a 24px view box and a
//! 2px stroke) and sized only from [`IconSize`]. The app's mark and the
//! agents' logos are the only other images (see [`crate::ui::assets`]).

use gpui::Styled as _;
use gpui_component::Icon;
pub use gpui_kit_assets::IconName;

use crate::ui::sizes::IconSize;

/// The icon `name` at a step of the icon scale.
pub fn icon(name: IconName, size: IconSize) -> Icon {
    Icon::new(name).size(size.px())
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource as _;

    use crate::ui::assets::Assets;

    /// `CircleX` as its file name, `circle-x`.
    fn file_name(name: &str) -> String {
        let mut file = String::new();
        for (index, c) in name.chars().enumerate() {
            if c.is_ascii_uppercase() && index > 0 {
                file.push('-');
            }
            file.push(c.to_ascii_lowercase());
        }
        file
    }

    /// Every icon the UI names is in the set the app ships, drawn like the
    /// rest; and nothing draws an image outside it but the app's mark and the
    /// agents' logos.
    #[test]
    fn the_ui_uses_one_icon_set() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui");
        let mut names = std::collections::BTreeSet::new();
        let mut problems = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "rs") || path.ends_with("icons.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            for (number, line) in source.lines().enumerate() {
                let at = || format!("{}:{}", path.display(), number + 1);
                if line.contains("Icon::empty()") && !path.ends_with("assets.rs") {
                    problems.push(format!("{}: an image outside the icon set", at()));
                }
                if line.contains("gpui_component::IconName") || line.contains("IconName as ") {
                    problems.push(format!("{}: use crate::ui::icons::IconName", at()));
                }
                let mut rest = line;
                while let Some(start) = rest.find("IconName::") {
                    rest = &rest[start + "IconName::".len()..];
                    let name: String = rest.chars().take_while(char::is_ascii_alphanumeric).collect();
                    names.insert(name);
                }
            }
        }
        for name in &names {
            let file = format!("icons/{}.svg", file_name(name));
            match Assets.load(&file) {
                Ok(Some(svg)) => {
                    let svg = String::from_utf8_lossy(&svg);
                    if !svg.contains(r#"viewBox="0 0 24 24""#) || !svg.contains(r#"stroke-width="2""#) {
                        problems.push(format!("{file} isn't drawn like the Lucide set"));
                    }
                }
                _ => problems.push(format!("{file} isn't in the app's assets; add {name} to assets.rs")),
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
        assert!(names.len() > 10, "{names:?}");
    }
}
