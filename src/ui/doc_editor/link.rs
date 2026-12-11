//! Ctrl+K: a box under the caret for the URL a selection links to.

use gpui::{
    AnyElement, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, Styled as _, Subscription, Window, div, point,
};
use gpui_component::ActiveTheme as _;
use gpui_component::input::{Input, InputEvent, InputState};

use super::DocEditor;
use crate::ui::sizes::Text;

pub(super) struct LinkPrompt {
    input: Entity<InputState>,
    _events: Subscription,
}

impl DocEditor {
    /// Opens the box, with the link the caret is in (or a URL on the clipboard) filled in.
    pub(super) fn open_link_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let clipboard = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
        let clipboard = clipboard.trim();
        let from_clipboard = ["http://", "https://", "mailto:"].iter().any(|scheme| clipboard.starts_with(scheme));
        let current = self.editor.link_at_caret().or_else(|| from_clipboard.then(|| clipboard.to_string()));
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Link").default_value(current.unwrap_or_default()));
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.apply_link(window, cx),
            InputEvent::Blur => this.close_link_prompt(false, window, cx),
            _ => {}
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        self.link = Some(LinkPrompt { input, _events: events });
        cx.notify();
    }

    fn apply_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(prompt) = self.link.take() else { return };
        let typed = prompt.input.read(cx).value().trim().to_string();
        window.focus(&self.focus, cx);
        let url = (!typed.is_empty()).then(|| if typed.contains(':') { typed } else { format!("https://{typed}") });
        self.edit(window, cx, |editor| editor.set_link(url.as_deref()));
    }

    fn close_link_prompt(&mut self, refocus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.link.take().is_none() {
            return;
        }
        if refocus {
            window.focus(&self.focus, cx);
        }
        cx.notify();
    }

    /// The box, below the caret.
    pub(super) fn render_link_prompt(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let prompt = self.link.as_ref()?;
        let caret = self.caret();
        let theme = cx.theme().clone();
        let line = caret.map_or_else(|| Text::Base.px(cx) * 1.5, |caret| caret.size.height * 1.4);
        let at = caret.map_or_else(|| point(gpui::Pixels::ZERO, line), |caret| caret.origin - self.bounds.origin);
        Some(
            div()
                .absolute()
                .left(at.x)
                .top(at.y + line)
                .w(Text::Base.px(cx) * 20.)
                .p_2()
                .bg(theme.popover)
                .border_1()
                .border_color(theme.border)
                .rounded(theme.radius)
                .shadow_md()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_link_prompt(true, window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(Input::new(&prompt.input))
                .into_any_element(),
        )
    }
}
