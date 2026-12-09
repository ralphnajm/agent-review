//! The message box's keys beyond typing: Up and Down step through the
//! thread's earlier messages, Escape stops the agent, and the box takes the
//! focus when asked.

use std::path::PathBuf;

use super::{ChatView, attached};

use gpui::{Context, Window};
use gpui_component::input::{Escape, MoveDown, MoveUp};

use ar_agents::transcript::Item;

impl ChatView {
    /// The user's messages in the thread, oldest first: each as it shows
    /// in the box, and its images.
    fn sent(&self, cx: &gpui::App) -> Vec<(String, Vec<PathBuf>)> {
        self.transcript(cx)
            .items
            .iter()
            .filter_map(|item| match item {
                Item::User { text, images, origin, .. }
                    if origin.is_user() && !(text.trim().is_empty() && images.is_empty()) =>
                {
                    Some((attached::with_images(text, images).text().to_string(), images.clone()))
                }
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
        let recalled = self.history_at.filter(|at| sent.get(*at).is_some_and(|(text, _)| *text == current));
        if !current.is_empty() && recalled.is_none() {
            return;
        }
        let Some(at) = recalled.map_or(sent.len().checked_sub(1), |at| Some(at.saturating_sub(1))) else { return };
        cx.stop_propagation();
        let (text, images) = sent[at].clone();
        self.recall(at, text, &images, window, cx);
    }

    /// Down on a recalled message goes to the next one, and past the last to
    /// an empty box.
    pub(super) fn history_down(&mut self, _: &MoveDown, window: &mut Window, cx: &mut Context<Self>) {
        if self.mention.is_some() {
            return;
        }
        let sent = self.sent(cx);
        let current = self.input.read(cx).value().to_string();
        let Some(at) = self.history_at.filter(|at| sent.get(*at).is_some_and(|(text, _)| *text == current)) else {
            return;
        };
        cx.stop_propagation();
        if let Some((text, images)) = sent.get(at + 1).cloned() {
            self.recall(at + 1, text, &images, window, cx);
        } else {
            self.history_at = None;
            self.input.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    fn recall(&mut self, at: usize, text: String, images: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        self.history_at = Some(at);
        self.set_message(text, &[], images, window, cx);
        cx.notify();
    }

    /// Escape in the message box stops a recording, or else the agent's turn once no picker is open.
    pub(super) fn escape_stops(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if self.voice_cancel(cx) || self.close_find(window, cx) || (self.mention.is_none() && self.stop_turn(cx)) {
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
        if self.thread(cx).is_done() {
            return;
        }
        // While the agent's questions wait, they're in its place.
        if self.focus_questionnaire(window, cx) {
            return;
        }
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }
}
