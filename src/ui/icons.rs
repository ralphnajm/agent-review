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
        // Words and numbers apart, as Lucide names its files: `Columns2` is `columns-2`.
        let mut file = String::new();
        let mut previous: Option<char> = None;
        for c in name.chars() {
            let starts_word =
                c.is_ascii_uppercase() || (c.is_ascii_digit() && !previous.is_some_and(|p| p.is_ascii_digit()));
            if starts_word && previous.is_some() {
                file.push('-');
            }
            file.push(c.to_ascii_lowercase());
            previous = Some(c);
        }
        file
    }

    /// Every icon the UI names is in the set the app ships, drawn like the
    /// rest; and nothing draws an image outside it but the app's mark and the
    /// agents' logos.
    #[test]
    fn the_ui_uses_one_icon_set() {
        let mut names = std::collections::BTreeSet::new();
        let mut problems = Vec::new();
        for path in crate::ui::sources() {
            if path.ends_with("icons.rs") {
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
