//! The app's text and icon sizes. UI code takes every size from here, never
//! from GPUI's rem-based helpers or a hard-coded number, so nothing ends up
//! smaller than the minimums in DESIGN.md.

use gpui::{App, Pixels, Styled, px};
use gpui_component::ActiveTheme as _;

pub const NAV_RAIL_WIDTH: Pixels = px(52.);
pub const NAV_BUTTON_SIZE: Pixels = px(36.);
pub const SIDEBAR_MIN_WIDTH: i32 = 248;
pub const SIDEBAR_MAX_WIDTH: i32 = 560;
pub const SIDEBAR_MAIN_MIN_WIDTH: Pixels = px(300.);
pub const SIDEBAR_RESIZE_GRIP: Pixels = px(6.);
pub const TITLE_BAR_HEIGHT: Pixels = px(40.);
pub const TITLE_BAR_CONTROL_SIZE: Pixels = px(32.);

/// No text is smaller than this.
pub const MIN_TEXT: f32 = 12.;
/// No icon is smaller than this.
pub const MIN_ICON: f32 = 14.;
/// The theme's base font size never goes below this; gpui-component's widgets
/// size their text and icons from it.
pub const MIN_BASE: f32 = 16.;

/// A step of the type scale. The sizes come from the theme's typography tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Text {
    /// 12px: only for secondary labels such as badges, times and keyboard hints.
    Xs,
    /// 14px: most of the interface.
    Sm,
    /// 16px: the conversation and the message box.
    Base,
    /// 18px.
    Lg,
    /// 20px: screen titles.
    Xl,
}

impl Text {
    /// The size, scaled by the Text size setting; never below [`MIN_TEXT`].
    pub fn px(self, cx: &App) -> Pixels {
        let tokens = cx.theme().typography_tokens();
        let scale = crate::ui::settings::prefs(cx).text_scale;
        let size = match self {
            Self::Xs => tokens.xs.size * scale,
            Self::Sm => tokens.sm.size * scale,
            // The base size is the theme's, which the setting already scaled.
            Self::Base => tokens.md.size,
            Self::Lg => tokens.lg.size * scale,
            Self::Xl => tokens.xl.size * scale,
        };
        size.max(px(MIN_TEXT))
    }
}

/// A step of the icon scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconSize {
    /// 14px: icons beside small text and in compact buttons.
    Sm,
    /// 16px: icons beside body text.
    Md,
    /// 20px: icons that lead a row, such as a project's or an agent's.
    Lg,
    /// 24px: marks, such as an agent's on the start screen.
    Xl,
}

impl IconSize {
    pub fn px(self) -> Pixels {
        let size: f32 = match self {
            Self::Sm => 14.,
            Self::Md => 16.,
            Self::Lg => 20.,
            Self::Xl => 24.,
        };
        px(size.max(MIN_ICON))
    }
}

/// Sizes from the scales for any element.
pub trait SizeExt: Styled + Sized {
    /// Sets the text size to a step of the type scale.
    fn text(self, step: Text, cx: &App) -> Self {
        self.text_size(step.px(cx))
    }
}

impl<E: Styled> SizeExt for E {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_are_never_below_the_minimum() {
        for size in [IconSize::Sm, IconSize::Md, IconSize::Lg, IconSize::Xl] {
            assert!(size.px() >= px(MIN_ICON), "{size:?}");
        }
    }

    /// The UI's sources size text and icons only through this module, so the
    /// minimums hold: no rem-based text helpers, no extra-small sizes and no
    /// hard-coded font sizes.
    #[test]
    fn sources_use_the_size_scales() {
        let forbidden = [
            ".text_xs()",
            ".text_sm()",
            ".text_base()",
            ".text_lg()",
            ".text_xl()",
            ".text_2xl()",
            ".text_3xl()",
            ".xsmall()",
            ".text_size(",
            ".size_2()",
            ".size_2p5()",
            ".size_3()",
        ];
        let mut problems = Vec::new();
        for path in crate::ui::sources() {
            if path.ends_with("sizes.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            for (number, line) in source.lines().enumerate() {
                for pattern in forbidden.iter().filter(|pattern| line.contains(*pattern)) {
                    problems.push(format!("{}:{}: {pattern}", path.display(), number + 1));
                }
            }
        }
        assert!(problems.is_empty(), "sizes below the minimums or outside the scales:\n{}", problems.join("\n"));
    }

    #[test]
    fn the_built_in_theme_keeps_the_base_size() {
        let themes: serde_json::Value = serde_json::from_str(include_str!("../../themes/agent-hub.json")).unwrap();
        for theme in themes["themes"].as_array().unwrap() {
            let base = theme["font.size"].as_f64().unwrap();
            assert!(base >= f64::from(MIN_BASE), "{}", theme["name"]);
        }
    }
}
