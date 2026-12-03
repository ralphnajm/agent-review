//! Unseen thread activity and the desktop notifications that open it.

use std::{collections::HashMap, path::Path};

use gpui::{App, AppContext as _, Context, IntoElement, Styled as _, Window, div, px};
use gpui_component::ActiveTheme as _;

use ar_agents::Prompt;
use ar_agents::transcript::{Item, ToolStatus};
use ar_tasks::{ThreadRef, sync::ThreadEvent};

use super::board::Rail;
use super::workspace::WorkspaceView;
use crate::runner::ThreadRunner;

pub(super) fn unread_dot(cx: &App) -> impl IntoElement {
    div().size(px(6.)).flex_none().rounded_full().bg(cx.theme().primary)
}

pub(super) fn thread_unread(project: &Path, id: &str) -> bool {
    super::places::store().read(|state| state.unread_threads.get(project).is_some_and(|ids| ids.contains(id)))
}

impl WorkspaceView {
    pub(super) fn unread_project_count(&self) -> usize {
        super::places::store().read(|state| {
            self.workspace
                .projects()
                .iter()
                .filter_map(|project| state.unread_threads.get(project))
                .map(std::collections::BTreeSet::len)
                .sum()
        })
    }

    pub(super) fn bot_rail_count(&self, cx: &App) -> usize {
        let unread = super::places::store().read(|state| {
            let homes = self
                .bots
                .iter()
                .filter(|bot| {
                    state.unread_threads.get(&self.bot_store.home(&bot.id)).is_some_and(|ids| ids.contains(&bot.thread))
                })
                .count();
            let workers = state
                .unread_threads
                .iter()
                .flat_map(|(project, ids)| ids.iter().map(move |id| (project, id)))
                .filter(|(project, id)| self.bot_starting(project, id).is_some())
                .count();
            homes + workers
        });
        if unread > 0 { unread } else { self.bots_needing_operator(cx) }
    }

    pub(super) fn visible_chat(&self) -> Option<&gpui::Entity<super::chat::ChatView>> {
        match self.rail() {
            Rail::Threads if self.project_settings.is_none() => self.active_chat(),
            Rail::Bots if self.bot_form.is_none() && self.bot_settings.is_none() => {
                let bot = self.open_bot_id.as_ref().and_then(|id| self.bots.iter().find(|bot| &bot.id == id))?;
                self.chats.get(self.open_worker.as_ref().map_or(&bot.thread, |thread| &thread.id))
            }
            _ => None,
        }
    }

    fn visible_thread<'a>(&'a self, cx: &'a App) -> Option<&'a ThreadRunner> {
        Some(self.visible_chat()?.read(cx).runner().read(cx))
    }

    pub(super) fn clear_visible_unread(&self, cx: &App) {
        let Some(thread) = self.visible_thread(cx) else { return };
        if thread_unread(thread.cwd(), thread.id()) {
            super::places::store().update(|state| {
                if let Some(ids) = state.unread_threads.get_mut(thread.cwd()) {
                    ids.remove(thread.id());
                    if ids.is_empty() {
                        state.unread_threads.remove(thread.cwd());
                    }
                }
            });
        }
    }

    pub(super) fn thread_prompt(
        &mut self,
        runner: &gpui::Entity<ThreadRunner>,
        index: usize,
        requests: &mut HashMap<usize, String>,
        cx: &mut Context<Self>,
    ) {
        let runner = runner.read(cx);
        let Some(Item::Tool(tool)) = runner.transcript.items.get(index) else {
            requests.retain(|at, _| *at < runner.transcript.items.len());
            return;
        };
        let ToolStatus::Asking(request) = &tool.status else {
            requests.remove(&index);
            return;
        };
        if requests.get(&index) == Some(&request.id) {
            return;
        }
        requests.insert(index, request.id.clone());
        let reason = match &request.prompt {
            Some(Prompt::Questions { .. }) => "The agent has a question",
            Some(Prompt::Plan { .. }) => "The agent is waiting for plan approval",
            None => "The agent is waiting for permission",
        };
        let thread = ThreadRef { project: runner.cwd().into(), id: runner.id().into() };
        self.notify_unread(thread.clone(), reason, cx);
        self.thread_asking(&thread, cx);
    }

    pub(super) fn notify_thread_event(&mut self, thread: &ThreadRef, event: &ThreadEvent, cx: &mut Context<Self>) {
        let reason = match event {
            ThreadEvent::TurnEnded { .. } => "The agent finished a turn",
            ThreadEvent::Failed { .. } => "The agent's turn failed",
            ThreadEvent::Interrupted
                if self.runners.get(&thread.id).is_some_and(|runner| {
                    matches!(runner.read(cx).transcript.items.last(), Some(Item::Error { .. }))
                }) =>
            {
                "The agent stopped unexpectedly"
            }
            _ => return,
        };
        self.notify_unread(thread.clone(), reason, cx);
    }

    fn notify_unread(&mut self, thread: ThreadRef, reason: &'static str, cx: &mut Context<Self>) {
        if self.visible_thread(cx).is_some_and(|runner| runner.cwd() == thread.project && runner.id() == thread.id) {
            return;
        }
        super::places::store().update(|state| {
            state.unread_threads.entry(thread.project.clone()).or_default().insert(thread.id.clone());
        });
        cx.notify();
        if !super::settings::store().read(|settings| settings.general.desktop_notifications) {
            return;
        }
        let title = self
            .workspace
            .thread(&thread.project, &thread.id)
            .map_or_else(|| "Agent Hub".to_owned(), |meta| meta.title.clone());
        let window = self.window;
        cx.spawn(async move |this, cx| {
            let opened = cx.background_spawn(desktop_notification(title, reason)).await;
            if opened {
                let _ = window.update(cx, |_, window, cx| {
                    let _ = this.update(cx, |this, cx| this.open_notification(thread, window, cx));
                });
            }
        })
        .detach();
    }

    fn open_notification(&mut self, thread: ThreadRef, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(bot) = self.bot_of_thread(&thread.id) {
            let id = bot.id.clone();
            self.open_bot(&id, window, cx);
        } else if self.workspace.projects().contains(&thread.project) {
            self.show_rail(Rail::Threads, cx);
            self.open_thread(&thread.project, &thread.id, window, cx);
        } else if let Some(bot) = self.bot_starting(&thread.project, &thread.id) {
            let id = bot.id.clone();
            self.show_rail(Rail::Bots, cx);
            self.open_bot_worker(&id, thread, window, cx);
        } else {
            return;
        }
        cx.activate(true);
        window.activate_window();
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn desktop_notification(title: String, reason: &str) -> bool {
    use notify_rust::{Hint, Notification, get_capabilities};

    let actions = get_capabilities().is_ok_and(|caps| caps.iter().any(|cap| cap == "actions"));
    let mut notification = Notification::new();
    notification
        .appname("Agent Hub")
        .summary(&title)
        .body(reason)
        .icon("io.github.ralphnajm.AgentHub")
        .hint(Hint::DesktopEntry("io.github.ralphnajm.AgentHub".into()));
    if actions {
        notification.action("default", "Open thread");
    }
    match notification.show_async().await {
        Ok(handle) if actions => {
            let opened = std::sync::atomic::AtomicBool::new(false);
            handle
                .wait_for_action_async(|action| {
                    opened.store(action.is_default_action(), std::sync::atomic::Ordering::Relaxed);
                })
                .await;
            opened.into_inner()
        }
        Ok(_) => false,
        Err(err) => {
            tracing::debug!("Couldn't show desktop notification: {err}");
            false
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
async fn desktop_notification(title: String, reason: &str) -> bool {
    // The native notification APIs wait for user input synchronously.
    let (send, receive) = async_channel::bounded(1);
    let reason = reason.to_owned();
    let started = std::thread::Builder::new().name("desktop-notification".into()).spawn(move || {
        let opened = match notify_rust::Notification::new().appname("Agent Hub").summary(&title).body(&reason).show() {
            Ok(handle) => {
                let mut opened = false;
                let result = handle.wait_for_response(|action: &notify_rust::NotificationResponse| {
                    opened = action.is_default_action();
                });
                if let Err(err) = result {
                    tracing::debug!("Couldn't receive desktop notification action: {err}");
                }
                opened
            }
            Err(err) => {
                tracing::debug!("Couldn't show desktop notification: {err}");
                false
            }
        };
        let _ = send.try_send(opened);
    });
    started.is_ok() && receive.recv().await.unwrap_or(false)
}
