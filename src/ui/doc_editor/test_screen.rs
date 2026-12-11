//! A test hook for the UI checks (debug builds): `AR_TEST_DOC_EDITOR=1` opens the window on a
//! document editor and nothing else, which writes its Markdown to `doc-editor-test.md` in the
//! app's state folder whenever it changes, for a steps file to read. `AR_TEST_DOC_EDITOR_SEED` is
//! a file of Markdown to start from, and `AR_TEST_DOC_EDITOR=readonly` opens it read-only.

use gpui::{
    Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, prelude::*,
};
use gpui_component::ActiveTheme as _;

use super::{DocEditor, DocEditorEvent};

pub(in crate::ui) struct TestScreen {
    editor: Entity<DocEditor>,
    scroll: ScrollHandle,
    _changes: Subscription,
}

impl TestScreen {
    /// The screen, when the hook asks for it.
    pub(in crate::ui) fn requested(window: &mut Window, cx: &mut Context<crate::ui::MainView>) -> Option<Entity<Self>> {
        let mode = std::env::var("AR_TEST_DOC_EDITOR").ok()?;
        let seed = std::env::var("AR_TEST_DOC_EDITOR_SEED")
            .ok()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default();
        let read_only = mode == "readonly";
        Some(cx.new(|cx| {
            let scroll = ScrollHandle::new();
            let editor = cx.new(|cx| DocEditor::new(&seed, cx).read_only(read_only).scroll_with(scroll.clone()));
            let path = ar_store::settings::state_dir().join("doc-editor-test.md");
            let changes = cx.subscribe(&editor, move |_, editor, _: &DocEditorEvent, cx| {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(&path, editor.read(cx).markdown());
            });
            let focus = editor.read(cx).focus.clone();
            window.focus(&focus, cx);
            Self { editor, scroll, _changes: changes }
        }))
    }
}

impl Render for TestScreen {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("doc-editor-test")
            .size_full()
            .bg(cx.theme().background)
            .flex()
            .justify_center()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(div().w_full().max_w(gpui::px(720.)).p_8().child(self.editor.clone()))
    }
}
