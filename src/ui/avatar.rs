//! People's faces: the operator's and commit authors' GitHub pictures, or
//! their initials on a color of the theme's while they load or offline, and
//! the marks of who did something (the operator, an agent, a bot, the app).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, FontWeight, Global, IntoElement, ParentElement as _, SharedString, Styled as _, div, img,
    prelude::FluentBuilder as _,
};
use gpui_component::ActiveTheme as _;

use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_profiles::{Avatar, Profile};
use ar_tasks::Actor;

/// Who the operator is in each repo and who made each commit, as the
/// profile connector resolved them (`ar_profiles::data`); kept by the
/// workspace from its live queries.
#[derive(Default)]
pub struct People {
    pub operators: HashMap<PathBuf, Profile>,
    /// By commit.
    pub authors: HashMap<String, Profile>,
}

impl Global for People {}

/// The operator in `repo`, or in any repo when it isn't known there yet.
pub fn operator(repo: Option<&Path>, cx: &App) -> Option<Profile> {
    let people = cx.try_global::<People>()?;
    repo.and_then(|repo| people.operators.get(repo)).or_else(|| people.operators.values().next()).cloned()
}

/// Who made commit `sha`, once resolved.
pub fn author(sha: &str, cx: &App) -> Option<Profile> {
    cx.try_global::<People>()?.authors.get(sha).cloned()
}

/// Asks the profile connector who the operator is in `repo` (again now, when `refresh`).
pub fn ask_operator(repo: &Path, refresh: bool, cx: &mut App) {
    let ask = ar_profiles::data::Ask::Operator { refresh };
    crate::data::apply(
        ar_data::Actor::App,
        ar_profiles::data::ProfileAction::Ask { repo: repo.to_path_buf(), ask },
        cx,
    );
}

/// A person's face at `size`: their picture, or their initials on a color of
/// the theme's (a person icon when there's no profile).
pub fn avatar(profile: Option<&Profile>, size: IconSize, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let diameter = size.px();
    let (text, color_index) = match profile.map(|profile| &profile.avatar) {
        Some(Avatar::Image(path)) => {
            return img(path.clone()).size(diameter).rounded_full().flex_none().into_any_element();
        }
        Some(Avatar::Initials { text, color_index }) => (text.clone(), usize::from(*color_index)),
        None => (String::new(), 0),
    };
    let palette = [
        theme.chart_1,
        theme.chart_2,
        theme.chart_3,
        theme.chart_4,
        theme.chart_5,
        theme.blue,
        theme.cyan,
        theme.green,
        theme.magenta,
        theme.red,
        theme.yellow,
        theme.primary,
    ];
    let (background, foreground) = if text.is_empty() {
        (theme.sidebar_accent, theme.sidebar_accent_foreground)
    } else {
        (palette[color_index % palette.len()], theme.background)
    };
    // Two letters fit a face of 20px and up; a smaller one shows the first.
    let text = if matches!(size, IconSize::Sm | IconSize::Md) { text.chars().take(1).collect() } else { text };
    div()
        .size(diameter)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(background)
        .text_color(foreground)
        .text(Text::Xs, cx)
        .font_weight(FontWeight::SEMIBOLD)
        .map(|avatar| {
            if text.is_empty() {
                avatar.child(icon(IconName::CircleUser, size))
            } else {
                avatar.child(SharedString::from(text))
            }
        })
        .into_any_element()
}

/// Who did something, as a mark at `size`: the operator's face, or the
/// icon of an agent, a bot or the app.
pub fn actor_mark(actor: &Actor, repo: Option<&Path>, size: IconSize, cx: &App) -> AnyElement {
    let theme = cx.theme();
    match actor {
        Actor::Operator => avatar(operator(repo, cx).as_ref(), size, cx),
        Actor::Agent { .. } => icon(IconName::Sparkles, size).text_color(theme.muted_foreground).into_any_element(),
        Actor::Bot { .. } => icon(IconName::Bot, size).text_color(theme.muted_foreground).into_any_element(),
        Actor::App => icon(IconName::CircleDot, size).text_color(theme.muted_foreground).into_any_element(),
        Actor::Person { .. } => icon(IconName::CircleUser, size).text_color(theme.muted_foreground).into_any_element(),
        Actor::Host { host } => {
            super::assets::host_icon(*host).size(size.px()).text_color(theme.muted_foreground).into_any_element()
        }
    }
}
