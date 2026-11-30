//! The app's window, built with GPUI and gpui-component.

mod chat;

use std::path::PathBuf;

use gpui::{App, AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_component::{Root, Theme, TitleBar};

use crate::config;
use crate::core::agent::DetectedAgent;

pub fn run(agents: Vec<DetectedAgent>, cwd: PathBuf) {
    gpui_platform::application().run(move |cx: &mut App| {
        gpui_component::init(cx);
        Theme::sync_system_appearance(None, cx);
        let bounds = Bounds::centered(None, size(px(1100.), px(800.)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            app_id: Some(config::APP_ID.to_owned()),
            ..TitleBar::window_options()
        };
        let opened = cx.open_window(options, |window, cx| {
            window.set_window_title(config::APP_NAME);
            let chat = cx.new(|cx| chat::ChatView::new(agents, cwd, window, cx));
            cx.new(|cx| Root::new(chat, window, cx))
        });
        if let Err(err) = opened {
            eprintln!("agent-review: could not open a window: {err:#}");
            cx.quit();
        }
        cx.activate(true);
    });
}
