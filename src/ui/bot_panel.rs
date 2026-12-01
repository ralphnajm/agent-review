//! A bot's panel, beside its thread: its workers (the tasks it made or
//! owns, and the threads working on them), its automations and its memory.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, h_flex, v_flex};

use super::board::{assignee_mark, status_icon};
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::automations::{Action, Automation, describe_trigger, parse_trigger, store_of};
use ar_store::bots::{Bot, MEMORY_CAP};
use ar_store::threads::relative_time;
use ar_tasks::{Actor, Assignee, Task};
use gpui::{AppContext as _, Entity, Window};
use gpui_component::input::{Input, InputState};
use gpui_component::switch::Switch;
use jiff::tz::TimeZone;

/// An automation being added, or changed (`editing`), in the panel.
pub struct AutomationForm {
    editing: Option<String>,
    name: Entity<InputState>,
    trigger: Entity<InputState>,
    message: Entity<InputState>,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BotTab {
    #[default]
    Workers,
    Automations,
    Memory,
    Settings,
}

impl WorkspaceView {
    fn open_automation_form(&mut self, editing: Option<&Automation>, window: &mut Window, cx: &mut Context<Self>) {
        let zone = TimeZone::system();
        let field = |placeholder: &'static str, value: String, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder(placeholder);
                input.set_value(value, window, cx);
                input
            })
        };
        let message = editing.map_or_else(String::new, |automation| match &automation.action {
            Action::Message { text } => text.clone(),
            Action::CreateTask { title, .. } => title.clone(),
        });
        let name = field("Name", editing.map_or_else(String::new, |automation| automation.name.clone()), window, cx);
        let trigger = field(
            "every 30m · cron 0 9 * * 1-5 · at 2026-12-02 09:00 · on task done",
            editing.map_or_else(String::new, |automation| describe_trigger(&automation.trigger, &zone)),
            window,
            cx,
        );
        let message = field("What the bot is told then", message, window, cx);
        name.update(cx, |name, cx| name.focus(window, cx));
        self.automation_form = Some(AutomationForm {
            editing: editing.map(|automation| automation.id.clone()),
            name,
            trigger,
            message,
            error: None,
        });
        cx.notify();
    }

    fn save_automation(&mut self, bot: &Bot, cx: &mut Context<Self>) {
        let Some(form) = &mut self.automation_form else { return };
        let zone = TimeZone::system();
        let name = form.name.read(cx).value().trim().to_owned();
        let message = form.message.read(cx).value().trim().to_owned();
        let trigger = match parse_trigger(&form.trigger.read(cx).value(), &zone) {
            Ok(trigger) => trigger,
            Err(err) => {
                form.error = Some(err);
                cx.notify();
                return;
            }
        };
        if name.is_empty() || message.is_empty() {
            form.error = Some("An automation needs a name and a message".into());
            cx.notify();
            return;
        }
        let store = store_of(&self.bot_store.home(&bot.id));
        let saved = match form.editing.clone() {
            Some(id) => store
                .update(&id, |automation| {
                    automation.name = name;
                    automation.trigger = trigger;
                    if let Action::Message { text } = &mut automation.action {
                        *text = message;
                    } else if let Action::CreateTask { title, .. } = &mut automation.action {
                        *title = message;
                    }
                })
                .map(|_| ()),
            None => store.add(&name, trigger, Action::Message { text: message }, None, now()).map(|_| ()),
        };
        match saved {
            Ok(()) => self.automation_form = None,
            Err(err) => form.error = Some(format!("Couldn't save it: {err}")),
        }
        cx.notify();
    }

    fn render_bot_automations(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let zone = TimeZone::system();
        let store = store_of(&self.bot_store.home(&bot.id));
        let automations = store.list();
        let names: std::collections::HashMap<String, String> =
            automations.iter().map(|automation| (automation.id.clone(), automation.name.clone())).collect();
        let runs = store.runs(8);
        let form = self.automation_form.as_ref().map(|form| {
            let saved = bot.clone();
            v_flex()
                .px_3()
                .py_2()
                .gap_2()
                .child(Input::new(&form.name))
                .child(Input::new(&form.trigger))
                .child(Input::new(&form.message))
                .when_some(form.error.clone(), |this, error| {
                    this.child(div().text_color(theme.danger).child(SharedString::from(error)))
                })
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("save-automation")
                                .label("Save")
                                .primary()
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| this.save_automation(&saved, cx))),
                        )
                        .child(Button::new("cancel-automation").label("Cancel").ghost().small().on_click(cx.listener(
                            |this, _, _, cx| {
                                this.automation_form = None;
                                cx.notify();
                            },
                        ))),
                )
        });
        let rows: Vec<AnyElement> = automations
            .iter()
            .enumerate()
            .map(|(index, automation)| {
                let next =
                    automation.next_run(now(), &zone).and_then(|at| jiff::Timestamp::from_second(at).ok()).map_or_else(
                        || {
                            if matches!(automation.trigger, ar_store::automations::Trigger::On { .. })
                                && automation.enabled
                            {
                                "on its event".to_owned()
                            } else {
                                "not again".to_owned()
                            }
                        },
                        |at| format!("next {}", at.to_zoned_datetime(zone.clone()).strftime("%a %d %b %H:%M")),
                    );
                let (toggled, run, edited, deleted) =
                    (automation.clone(), automation.clone(), automation.clone(), automation.id.clone());
                let (bot_run, bot_toggle, bot_delete) = (bot.clone(), bot.clone(), bot.clone());
                v_flex()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .rounded_md()
                    .hover(|style| style.bg(theme.sidebar_accent))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(SharedString::from(automation.name.clone())),
                            )
                            .child(
                                Button::new(("run-automation", index))
                                    .icon(icon(IconName::Play, IconSize::Sm))
                                    .ghost()
                                    .small()
                                    .tooltip("Run now")
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.run_automation(&bot_run, &run, cx)),
                                    ),
                            )
                            .child(
                                Button::new(("edit-automation", index))
                                    .icon(icon(IconName::SquarePen, IconSize::Sm))
                                    .ghost()
                                    .small()
                                    .tooltip("Edit")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_automation_form(Some(&edited), window, cx);
                                    })),
                            )
                            .child(
                                Button::new(("delete-automation", index))
                                    .icon(icon(IconName::Trash, IconSize::Sm))
                                    .ghost()
                                    .small()
                                    .tooltip("Delete")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Err(err) =
                                            store_of(&this.bot_store.home(&bot_delete.id)).remove(&deleted)
                                        {
                                            tracing::error!("Could not delete the automation: {err}");
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(Switch::new(("automation-on", index)).checked(automation.enabled).on_click(
                                cx.listener(move |this, on: &bool, _, cx| {
                                    let on = *on;
                                    if let Err(err) = store_of(&this.bot_store.home(&bot_toggle.id))
                                        .update(&toggled.id, |automation| automation.enabled = on)
                                    {
                                        tracing::error!("Could not change the automation: {err}");
                                    }
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(describe_trigger(&automation.trigger, &zone))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(next))
                            .child(SharedString::from(match automation.max_runs {
                                Some(max) => format!("ran {} of {max}", automation.runs),
                                None => format!("ran {}", automation.runs),
                            })),
                    )
                    .into_any_element()
            })
            .collect();
        let history: Vec<AnyElement> = runs
            .iter()
            .map(|run| {
                h_flex()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(div().w(px(36.)).flex_none().child(SharedString::from(relative_time(now(), run.at))))
                    .child(div().flex_1().min_w_0().truncate().text_color(theme.foreground).child(SharedString::from(
                        names.get(&run.automation).cloned().unwrap_or_else(|| run.automation.clone()),
                    )))
                    .child(SharedString::from(run.outcome.clone()))
                    .into_any_element()
            })
            .collect();
        v_flex()
            .p_2()
            .gap_1()
            .text(Text::Sm, cx)
            .child(
                h_flex()
                    .px_3()
                    .justify_between()
                    .child(div().text(Text::Xs, cx).text_color(theme.muted_foreground).child("While Agent Hub is open"))
                    .when(self.automation_form.is_none(), |this| {
                        this.child(
                            Button::new("add-automation")
                                .icon(icon(IconName::Plus, IconSize::Sm))
                                .label("Add")
                                .ghost()
                                .small()
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.open_automation_form(None, window, cx)),
                                ),
                        )
                    }),
            )
            .children(form)
            .when(rows.is_empty() && self.automation_form.is_none(), |this| {
                this.child(div().px_3().py_2().text_color(theme.muted_foreground).child("No automations"))
            })
            .children(rows)
            .when(!history.is_empty(), |this| {
                this.child(div().px_3().pt_3().pb_1().font_weight(FontWeight::SEMIBOLD).child("Recent runs"))
                    .children(history)
            })
            .into_any_element()
    }

    /// The tasks the bot made or owns, open ones first.
    pub(super) fn bot_tasks(&self, bot: &Bot) -> Vec<Task> {
        let actor = Actor::Bot { id: bot.id.clone() };
        let assignee = Assignee::Bot { id: bot.id.clone() };
        let mut tasks: Vec<Task> = self
            .tasks
            .tasks()
            .all()
            .filter(|task| task.created_by == actor || task.assignee == assignee)
            .cloned()
            .collect();
        tasks.sort_by_key(|task| (!task.is_open(), std::cmp::Reverse(task.updated)));
        tasks
    }

    pub(super) fn render_bot_panel(&self, bot: &Bot, width: Pixels, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let tab = |id: &'static str, label: &'static str, which: BotTab, cx: &mut Context<Self>| {
            Button::new(id).label(label).ghost().small().selected(self.bot_tab == which).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.bot_tab = which;
                    cx.notify();
                },
            ))
        };
        let body = match self.bot_tab {
            BotTab::Workers => self.render_bot_workers(bot, cx),
            BotTab::Automations => self.render_bot_automations(bot, cx),
            BotTab::Memory => self.render_bot_memory(bot, cx),
            BotTab::Settings => self.render_bot_settings(bot, cx),
        };
        v_flex()
            .w(width)
            .flex_none()
            .h_full()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .child(tab("bot-workers", "Workers", BotTab::Workers, cx))
                    .child(tab("bot-automations", "Automations", BotTab::Automations, cx))
                    .child(tab("bot-memory", "Memory", BotTab::Memory, cx))
                    .child(tab("bot-settings", "Settings", BotTab::Settings, cx)),
            )
            .child(div().id("bot-panel").flex_1().min_h_0().overflow_y_scrollbar().child(body))
            .into_any_element()
    }

    /// The bot's settings: the projects it may work in.
    fn render_bot_settings(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = bot.id.clone();
        let access = self.render_access(
            "bot-access",
            &bot.access,
            move |this, access| {
                let Some(mut bot) = this.bots.iter().find(|bot| bot.id == id).cloned() else { return };
                bot.access = access;
                if let Err(err) = this.bot_store.save(&bot) {
                    tracing::error!("Could not save {}: {err}", bot.name);
                }
                this.bots = this.bot_store.list();
            },
            cx,
        );
        v_flex()
            .p_3()
            .gap_2()
            .text(Text::Sm, cx)
            .child(div().font_weight(FontWeight::MEDIUM).child("Works in"))
            .child(
                div().text(Text::Xs, cx).text_color(theme.muted_foreground).child(
                    "The projects it may start or attach work in. It works from its own home, not from a project.",
                ),
            )
            .child(access)
            .into_any_element()
    }

    fn render_bot_workers(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let tasks = self.bot_tasks(bot);
        let running = self.bot_workers(bot);
        let rows: Vec<AnyElement> = tasks
            .iter()
            .map(|task| {
                let (glyph, color) = status_icon(task.status, cx);
                let id = task.id;
                let working = task
                    .threads
                    .executing
                    .as_ref()
                    .and_then(|thread| self.runners.get(&thread.id))
                    .is_some_and(|runner| runner.read(cx).is_busy());
                h_flex()
                    .id(SharedString::from(format!("bot-task-{id}")))
                    .px_3()
                    .py_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.sidebar_accent))
                    .on_click(cx.listener(move |this, _, window, cx| this.select_task(id, window, cx)))
                    .child(icon(glyph, IconSize::Sm).text_color(color))
                    .child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(id.to_string())),
                    )
                    .child(div().flex_1().min_w_0().truncate().child(SharedString::from(task.title.clone())))
                    .when(working, |this| this.child(icon(IconName::Loader, IconSize::Sm).text_color(theme.primary)))
                    .children(
                        assignee_mark(&task.assignee, task.project.as_deref(), cx)
                            .map(|mark| div().text_color(theme.muted_foreground).child(mark)),
                    )
                    .into_any_element()
            })
            .collect();
        v_flex()
            .p_2()
            .gap_0p5()
            .text(Text::Sm, cx)
            .child(
                div()
                    .px_3()
                    .pb_1()
                    .text(Text::Xs, cx)
                    .text_color(theme.muted_foreground)
                    .child(SharedString::from(format!("{running} of {} running", bot.max_workers))),
            )
            .when(rows.is_empty(), |this| {
                this.child(div().px_3().py_2().text_color(theme.muted_foreground).child("No tasks yet"))
            })
            .children(rows)
            .into_any_element()
    }

    fn render_bot_memory(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let files = self.bot_store.memory_files(&bot.id);
        let (_, cut) = self.bot_store.memory_index(&bot.id);
        let folder = self.bot_store.memory_dir(&bot.id);
        v_flex()
            .p_2()
            .gap_0p5()
            .text(Text::Sm, cx)
            .when(cut, |this| {
                this.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .text_color(theme.warning)
                        .child(icon(IconName::TriangleAlert, IconSize::Sm))
                        .child(SharedString::from(format!(
                            "MEMORY.md is over {} KB; sessions see its start",
                            MEMORY_CAP / 1024
                        ))),
                )
            })
            .children(files.into_iter().enumerate().map(|(index, (name, size))| {
                let path = folder.join(&name);
                h_flex()
                    .id(("memory-file", index))
                    .px_3()
                    .py_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.sidebar_accent))
                    .on_click(move |_, _, cx| cx.open_with_system(&path))
                    .child(icon(IconName::File, IconSize::Sm).text_color(theme.muted_foreground))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(name == "MEMORY.md", |this| this.font_weight(FontWeight::SEMIBOLD))
                            .child(SharedString::from(name)),
                    )
                    .child(
                        div()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(size_label(size))),
                    )
            }))
            .into_any_element()
    }
}

/// A file size the short way: 812 B, 4.2 KB.
fn size_label(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        _ => format!("{:.1} KB", f64::from(u32::try_from(bytes).unwrap_or(u32::MAX)) / 1024.),
    }
}
