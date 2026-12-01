//! Deleting a bot, always after asking: it stops, its automations go with
//! its home to the trash, and its running workers stop unless they may
//! finish. Its threads and tasks stay; restoring it (Settings > Storage)
//! brings back its home with its automations paused.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui::{
    AppContext as _, Context, FontWeight, ParentElement as _, SharedString, Styled as _, Window, div,
    prelude::FluentBuilder as _,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::{ActiveTheme as _, WindowExt as _, v_flex};

use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::sizes::{SizeExt as _, Text};
use ar_store::bots::{Bot, TRASH_DAYS};
use ar_tasks::{Actor, Assignee, Role, Status, ThreadRef};

impl WorkspaceView {
    /// The bot the Bots side shows, unless one of its workers' chats is open.
    pub(super) fn selected_bot(&self) -> Option<String> {
        if self.bot_form.is_some() || self.open_worker.is_some() {
            return None;
        }
        self.open_bot_id.clone().filter(|id| self.bots.iter().any(|bot| bot.id == *id))
    }

    /// The threads at work on the bot's tasks now: those it made or was given.
    pub(super) fn running_workers(&self, bot: &Bot) -> Vec<ThreadRef> {
        let (actor, assignee) = (Actor::Bot { id: bot.id.clone() }, Assignee::Bot { id: bot.id.clone() });
        let mut threads: Vec<ThreadRef> = Vec::new();
        for task in self.tasks.tasks().all() {
            if (task.created_by == actor || task.assignee == assignee)
                && task.status == Status::InProgress
                && let Some(thread) = &task.threads.executing
                && !threads.contains(thread)
            {
                threads.push(thread.clone());
            }
        }
        threads
    }

    /// The deleted bot that started the thread `thread` of `project`, if a deleted one did.
    pub(super) fn deleted_bot_starting(&self, project: &std::path::Path, thread: &str) -> Option<&Bot> {
        let task = self.tasks.tasks().all().find(|task| {
            task.threads
                .executing
                .as_ref()
                .is_some_and(|executing| executing.id == thread && executing.project == project)
        })?;
        let Actor::Bot { id } = &task.created_by else { return None };
        self.deleted_bots.iter().find(|bot| bot.id == *id)
    }

    /// Asks before deleting the bot `id`; Cancel has the focus, Escape cancels.
    pub(super) fn confirm_bot_delete(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bot) = self.bots.iter().find(|bot| bot.id == id).cloned() else { return };
        let name = SharedString::from(bot.name.clone());
        let workers = self.running_workers(&bot).len();
        let let_finish = Rc::new(Cell::new(false));
        let error = Rc::new(RefCell::new(None::<SharedString>));
        let view = cx.weak_entity();
        let cancel_focus = cx.focus_handle();
        let first_render = Cell::new(true);
        window.open_dialog(cx, move |dialog, window, cx| {
            if first_render.replace(false) {
                cancel_focus.focus(window, cx);
            }
            let (choice, confirmed) = (let_finish.clone(), let_finish.clone());
            let error = error.clone();
            let shown_error = error.borrow().clone();
            let (view, id) = (view.clone(), bot.id.clone());
            let theme = cx.theme();
            let muted = |text: SharedString| div().text_color(theme.muted_foreground).child(text);
            let workers_line: SharedString = match (workers, let_finish.get()) {
                (0, _) => "No workers running.".into(),
                (1, false) => "Its running worker is stopped.".into(),
                (count, false) => format!("Its {count} running workers are stopped.").into(),
                (1, true) => "Its running worker finishes its task.".into(),
                (count, true) => format!("Its {count} running workers finish their tasks.").into(),
            };
            dialog
                .title("Delete bot?")
                .centered()
                .close_button(false)
                .overlay_closable(false)
                .on_ok(move |_, window, cx| {
                    let result = view.update(cx, |this, cx| this.delete_bot(&id, confirmed.get(), cx));
                    if let Ok(Err(err)) = result {
                        *error.borrow_mut() = Some(err.into());
                        window.refresh();
                        return false;
                    }
                    true
                })
                .child(
                    v_flex()
                        .gap_3()
                        .text(Text::Sm, cx)
                        .child(div().text(Text::Base, cx).font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                        .child(
                            v_flex()
                                .gap_1()
                                .child(muted("The bot stops and its automations are removed.".into()))
                                .child(muted(
                                    "Its threads move to their projects' lists, marked bot deleted. \
                                     Its open tasks become unassigned."
                                        .into(),
                                )),
                        )
                        .child(
                            v_flex()
                                .gap_1()
                                .child(
                                    Checkbox::new("let-workers-finish")
                                        .label("Let running workers finish")
                                        .checked(choice.get())
                                        .on_change(move |checked, window, _| {
                                            choice.set(*checked);
                                            window.refresh();
                                        }),
                                )
                                .child(muted(workers_line)),
                        )
                        .child(muted(format!("Restore it from Settings › Storage within {TRASH_DAYS} days.").into()))
                        .when_some(shown_error, |this, message| {
                            this.child(div().text_color(theme.danger).child(message))
                        }),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("cancel-delete-bot")
                                .label("Cancel")
                                .track_focus(&cancel_focus)
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(Button::new("confirm-delete-bot").label("Delete").danger().on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                        })),
                )
        });
    }

    /// Deletes the bot `id`: its home goes to the trash, its sessions and
    /// (unless `let_workers_finish`) its running workers stop, and its open
    /// tasks become unassigned.
    pub(super) fn delete_bot(
        &mut self,
        id: &str,
        let_workers_finish: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(bot) = self.bots.iter().find(|bot| bot.id == id).cloned() else {
            return Err("The bot is already gone".into());
        };
        let workers = self.running_workers(&bot);
        self.bot_store.delete(&bot.id, now()).map_err(|err| format!("Couldn't delete the bot: {err}"))?;
        tracing::info!(bot = %bot.id, let_workers_finish, workers = workers.len(), "Deleted a bot");
        let mut stopping = vec![bot.thread.clone()];
        if !let_workers_finish {
            stopping.extend(workers.into_iter().map(|thread| thread.id));
        }
        for thread in stopping {
            if let Some(runner) = self.runners.get(&thread).cloned() {
                runner.update(cx, crate::runner::ThreadRunner::end_session);
            }
        }
        for op in self.tasks.tasks().unassigning_bot(&bot.id) {
            if let Err(err) = self.apply_task(&Role::Operator, op, cx) {
                tracing::error!("Could not unassign a task of {}: {err}", bot.id);
            }
        }
        self.bots = self.bot_store.list();
        self.deleted_bots = self.bot_store.deleted(now());
        if self.open_bot_id.as_deref() == Some(bot.id.as_str()) {
            self.open_bot_id = None;
            self.open_worker = None;
            self.bot_settings = None;
            self.automation_form = None;
        }
        self.save_settings();
        cx.notify();
        Ok(())
    }

    /// Brings the deleted bot `id` back, with its home and its automations paused.
    pub(super) fn restore_deleted_bot(&mut self, id: &str, cx: &mut Context<Self>) {
        match self.bot_store.restore(id) {
            Ok(bot) => tracing::info!(bot = %bot.id, "Restored a bot"),
            Err(err) => tracing::error!("Could not restore the bot {id}: {err}"),
        }
        self.bots = self.bot_store.list();
        self.deleted_bots = self.bot_store.deleted(now());
        self.load_bot_homes();
        if let Some(page) = self.app_settings.clone() {
            page.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    /// Removes the bots deleted more than [`TRASH_DAYS`] ago, in the background.
    pub(super) fn purge_deleted_bots(&mut self, cx: &mut Context<Self>) {
        let store = self.bot_store.clone();
        self.deleted_bots = store.deleted(now());
        cx.spawn(async move |this, cx| {
            let at = now();
            let (purged, left) = cx
                .background_spawn(async move {
                    let purged = store.purge_expired(at);
                    (purged, store.deleted(at))
                })
                .await;
            if !purged.is_empty() {
                tracing::info!(?purged, "Removed bots deleted over {TRASH_DAYS} days ago");
            }
            let _ = this.update(cx, |this, cx| {
                this.deleted_bots = left;
                cx.notify();
            });
        })
        .detach();
    }

    /// Fixtures for the headless screenshots (`AR_TEST_BOT_DELETE`): `dialog`
    /// selects a bot with a running worker and presses Delete; `restore`
    /// deletes one and opens Settings > Storage.
    #[cfg(debug_assertions)]
    pub(super) fn test_bot_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(scene) = std::env::var("AR_TEST_BOT_DELETE") else { return };
        let agent = self.agents.first().map_or(ar_agents::AgentKind::Claude, |agent| agent.kind);
        let new = ar_store::bots::NewBot {
            name: "Docs keeper".into(),
            purpose: "Keeps the docs right".into(),
            instructions: "Check the README weekly.".into(),
            ..Default::default()
        };
        // Made once: the fixture runs again on each start.
        let bot = match self.bots.iter().find(|bot| bot.name == new.name).cloned() {
            Some(bot) => bot,
            None => match self.bot_store.create(&new, agent, ar_store::threads::new_thread_id(0), now()) {
                Ok(bot) => bot,
                Err(err) => return tracing::error!("Could not make the fixture bot: {err}"),
            },
        };
        self.bots = self.bot_store.list();
        if scene == "restore" {
            if let Err(err) = self.delete_bot(&bot.id, false, cx) {
                tracing::error!("Could not delete the fixture bot: {err}");
            }
            self.open_app_settings(window, cx);
            if let Some(page) = self.app_settings.clone() {
                page.update(cx, |page, cx| page.test_hook("storage", window, cx));
            }
            return;
        }
        if self.running_workers(&bot).is_empty()
            && let Some(project) = self.workspace.active().map(std::path::Path::to_path_buf)
        {
            let role = Role::Bot { id: bot.id.clone(), projects: vec![project.clone()] };
            let task = ar_tasks::NewTask {
                title: "Refresh the install guide".into(),
                project: Some(project.clone()),
                ready: true,
                ..ar_tasks::NewTask::default()
            };
            if let Ok(applied) = self.apply_task(&role, ar_tasks::Op::Create(task), cx)
                && let Some(id) = applied.created
            {
                let thread = ThreadRef { project, id: "screenshot-bot-worker".into() };
                let _ = self.apply_task(&Role::Operator, ar_tasks::Op::Start { id, thread }, cx);
            }
        }
        self.open_bot_settings(&bot.id, window, cx);
        self.bot_focus.focus(window, cx);
        let timer = cx.background_executor().timer(std::time::Duration::from_millis(500));
        cx.spawn_in(window, async move |this, cx| {
            timer.await;
            let _ = this.update_in(cx, |_, window, cx| {
                window.defer(cx, |window, cx| {
                    window.dispatch_keystroke(gpui::Keystroke::parse("delete").expect("screenshot shortcut"), cx);
                });
            });
        })
        .detach();
    }
}
