//! The message box's keys beyond typing: Up and Down step through the
//! thread's earlier messages, Escape stops the agent, and the box takes the
//! focus when asked.

use super::ChatView;

use gpui::{Context, Window};
use gpui_component::input::{Escape, MoveDown, MoveUp};

use ar_agents::transcript::Item;

impl ChatView {
    /// The user's messages in the thread, oldest first.
    fn sent(&self, cx: &gpui::App) -> Vec<String> {
        self.transcript(cx)
            .items
            .iter()
            .filter_map(|item| match item {
                Item::User { text, origin, .. } if origin.is_user() && !text.trim().is_empty() => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    /// Up in an empty box takes back the user's message waiting for the
    /// agent, to edit; without one, or on a message it recalled, it recalls
    /// the one before.
    pub(super) fn history_up(&mut self, _: &MoveUp, window: &mut Window, cx: &mut Context<Self>) {
        if self.mention.is_some() {
            return;
        }
        if self.edit_waiting(window, cx) {
            self.history_at = None;
            cx.stop_propagation();
            return;
        }
        let sent = self.sent(cx);
        let current = self.input.read(cx).value().to_string();
        let recalled = self.history_at.filter(|at| sent.get(*at) == Some(&current));
        if !current.is_empty() && recalled.is_none() {
            return;
        }
        let Some(at) = recalled.map_or(sent.len().checked_sub(1), |at| Some(at.saturating_sub(1))) else { return };
        cx.stop_propagation();
        self.recall(at, &sent[at], window, cx);
    }

    /// Down on a recalled message goes to the next one, and past the last to
    /// an empty box.
    pub(super) fn history_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        if self.mention.is_some() {
            return;
        }
        let sent = self.sent(cx);
        let current = self.input.read(cx).value().to_string();
        let Some(at) = self.history_at.filter(|at| sent.get(*at) == Some(&current)) else { return };
        cx.stop_propagation();
        if let Some(next) = sent.get(at + 1) {
            self.recall(at + 1, &next.clone(), window, cx);
        } else {
            self.history_at = None;
            self.input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    fn recall(&mut self, at: usize, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.history_at = Some(at);
        let text = text.to_owned();
        self.input.update(cx, |input, cx| input.set_value(text, window, cx));
        cx.notify();
    }

    /// Escape in the message box stops the agent's turn, once no picker is open.
    pub(super) fn escape_stops(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.close_find(window, cx) || (self.mention.is_none() && self.stop_turn(cx)) {
            cx.stop_propagation();
        }
    }

    /// Stops the agent's turn, if one runs; returns whether it did.
    pub fn stop_turn(&mut self, cx: &mut Context<Self>) -> bool {
        let runner = self.runner.read(cx);
        if !(runner.transcript.busy && runner.has_session()) {
            return false;
        }
        self.stop(cx);
        true
    }

    /// Puts the cursor in the message box.
    pub fn focus_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // While the agent's questions wait, they're in its place.
        if self.focus_questionnaire(window, cx) {
            return;
        }
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }
}
