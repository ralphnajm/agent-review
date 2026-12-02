//! What the app shows instead of starting when its data can't be opened,
//! such as `hub.db` written by a newer build: why, what to do, and Quit.
//! It never starts over with empty data, which would look like a first run.

use gpui::{
    App, AppContext as _, Context, IntoElement, ParentElement as _, Render, SharedString, Styled as _, Window,
    WindowBounds, WindowOptions, div, px, size,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{ActiveTheme as _, Root, h_flex, v_flex};

use crate::config;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::ui::{assets, theme};
use ar_data::Error;
use ar_store::settings as store;

/// The screen's title and what it says, for `err`.
fn explain(err: &Error) -> (&'static str, String) {
    match err {
        Error::Newer { found, .. } => (
            "This data is from a newer Agent Hub",
            format!(
                "This data was written by a newer Agent Hub build (version {found}). Open the newer build, \
                 or roll back with ~/Applications/AgentHub.previous.AppImage only if you know it's older."
            ),
        ),
        Error::NewerFile { path, found, .. } => (
            "Some data is from a newer Agent Hub",
            format!(
                "{} was written by a newer Agent Hub build (version {found}), so what it keeps wasn't brought \
                 into this one. Open the newer build; this one leaves the file as it is.",
                path.display()
            ),
        ),
        err => (
            "Agent Hub can't open its data",
            format!("{err}. Your data is left as it is; quit, and look at the logs folder for more."),
        ),
    }
}

struct DataErrorView {
    title: SharedString,
    message: SharedString,
    path: SharedString,
}

impl Render for DataErrorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex().size_full().bg(theme.background).items_center().justify_center().p_6().child(
            v_flex()
                .max_w(px(560.))
                .gap_4()
                .p_6()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .child(
                    h_flex()
                        .gap_2()
                        .child(icon(IconName::TriangleAlert, IconSize::Lg).text_color(theme.warning))
                        .child(div().text(Text::Xl, cx).text_color(theme.foreground).child(self.title.clone())),
                )
                .child(div().text(Text::Sm, cx).text_color(theme.foreground).child(self.message.clone()))
                .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(self.path.clone()))
                .child(
                    h_flex()
                        .justify_end()
                        .child(Button::new("quit").primary().label("Quit").on_click(|_, _, cx: &mut App| cx.quit())),
                ),
        )
    }
}

/// Shows why the data can't be opened until the user quits.
pub fn run_data_error(err: &Error) {
    let (title, message) = explain(err);
    let path = store::hub_file().display().to_string();
    gpui_platform::application().with_assets(assets::Assets).run(move |cx: &mut App| {
        gpui_component::init(cx);
        theme::init_default(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(720.), px(420.)), cx)),
            app_id: Some(config::APP_ID.to_owned()),
            ..WindowOptions::default()
        };
        let opened = cx.open_window(options, |window, cx| {
            window.set_window_title(config::APP_NAME);
            let view = cx.new(|_| DataErrorView { title: title.into(), message: message.into(), path: path.into() });
            cx.new(|cx| Root::new(view, window, cx))
        });
        if let Err(err) = opened {
            tracing::error!("Could not open a window: {err:#}");
            cx.quit();
        }
        // Closing the window quits too.
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_file_says_which_version_and_how_to_go_back() {
        let (title, message) = explain(&Error::Newer { found: 3, supported: 2 });
        assert!(title.contains("newer"));
        assert!(message.contains("version 3"), "{message}");
        assert!(message.contains("AgentHub.previous.AppImage"), "{message}");
    }

    #[test]
    fn a_newer_threads_file_says_which_one() {
        let path = std::path::PathBuf::from("/data/threads/abc/index.json");
        let (title, message) = explain(&Error::NewerFile { path, found: 2, supported: 1 });
        assert!(title.contains("newer"));
        assert!(message.contains("/data/threads/abc/index.json") && message.contains("version 2"), "{message}");
    }
}
