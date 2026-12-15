//! A bot's settings, in the main area: its name, its automations, its
//! memory, and deleting it. Its workers are its threads in the
//! sidebar.

use super::notifications::toast;
use gpui::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, prelude::FluentBuilder as _,
    px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::notification::Notification;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::switch::Switch;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, h_flex, v_flex};
use jiff::tz::TimeZone;

use super::board::Rail;
use super::workspace::WorkspaceView;
use crate::clock::now;
use crate::ui::assets::agent_icon;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_store::automations::{Action, Automation, describe_trigger, parse_trigger};
use ar_store::bots::{Bot, MEMORY_CAP};
use ar_store::threads::relative_time;
use ar_tasks::{Actor, Assignee, Task};

/// The memory file that sessions read first.
const MEMORY_INDEX: &str = "MEMORY.md";

/// An automation being added, or changed (`editing`), in the bot's settings.
pub struct AutomationForm {
    editing: Option<String>,
    name: Entity<InputState>,
    trigger: Entity<InputState>,
    message: Entity<InputState>,
    error: Option<String>,
}

/// The bot settings open in the main area.
pub struct BotSettings {
    bot: String,
    name: Entity<InputState>,
    memory: Option<MemoryEditor>,
    /// The model of the bot's side threads; empty for its agent's default for a ticket.
    side_model: Entity<InputState>,
    _name_events: Subscription,
    _side_model_events: Subscription,
}

/// A memory file open in the editor, with the text it had when opened.
struct MemoryEditor {
    file: String,
    original: String,
    text: Entity<TextareaState>,
}

impl BotSettings {
    pub fn bot(&self) -> &str {
        &self.bot
    }
}

impl WorkspaceView {
    /// Opens the settings of the bot `id` in the main area.
    pub(super) fn open_bot_settings(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bot) = self.bots.iter().find(|bot| bot.id == id).cloned() else { return };
        self.bot_form = None;
        self.open_worker = None;
        self.open_bot_id = Some(bot.id.clone());
        self.automation_form = None;
        let name = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Name");
            input.set_value(bot.name.clone(), window, cx);
            input
        });
        let events = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.rename_bot(cx);
            }
        });
        let side_model = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder("Default model");
            input.set_value(bot.side_model.clone().unwrap_or_default(), window, cx);
            input
        });
        let side_events = cx.subscribe_in(&side_model, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.save_side_model(cx);
            }
        });
        self.bot_settings = Some(BotSettings {
            bot: bot.id.clone(),
            name,
            memory: None,
            side_model,
            _name_events: events,
            _side_model_events: side_events,
        });
        self.open_memory_file(MEMORY_INDEX, window, cx);
        self.repo_settings = None;
        self.show_rail(Rail::Conversations, cx);
    }

    pub(super) fn close_bot_settings(&mut self, cx: &mut Context<Self>) {
        if self.bot_settings.take().is_some() {
            self.automation_form = None;
            cx.notify();
        }
    }

    fn rename_bot(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = &self.bot_settings else { return };
        let name = settings.name.read(cx).value().trim().to_owned();
        let Some(mut bot) = self.bots.iter().find(|bot| bot.id == settings.bot).cloned() else { return };
        if name.is_empty() || name == bot.name {
            return;
        }
        bot.name = name;
        if let Err(err) = self.bot_store.save(&bot) {
            tracing::error!("Could not rename {}: {err}", bot.id);
        }
        self.bots = self.bot_store.list();
        cx.notify();
    }

    /// Saves the model typed for the side threads; none for its agent's default.
    fn save_side_model(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = &self.bot_settings else { return };
        let model = Some(settings.side_model.read(cx).value().trim().to_owned()).filter(|model| !model.is_empty());
        let Some(mut bot) = self.bots.iter().find(|bot| bot.id == settings.bot).cloned() else { return };
        if model == bot.side_model {
            return;
        }
        bot.side_model = model;
        self.save_bot_setting(&bot, cx);
    }

    fn save_bot_setting(&mut self, bot: &Bot, cx: &mut Context<Self>) {
        if let Err(err) = self.bot_store.save(bot) {
            tracing::error!("Could not save the settings of {}: {err}", bot.id);
        }
        self.bots = self.bot_store.list();
        cx.notify();
    }

    /// Opens the memory file `file` of the open bot in the editor.
    fn open_memory_file(&mut self, file: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(settings) = &self.bot_settings else { return };
        let original = match self.bot_store.memory_document(&settings.bot, file) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => {
                toast(Notification::error(format!("Couldn't read {file}: {err}")), cx);
                String::new()
            }
        };
        let text = cx.new(|cx| {
            let mut input = TextareaState::new(window, cx).auto_grow(8, 32);
            input.set_value(original.clone(), window, cx);
            input
        });
        if let Some(settings) = &mut self.bot_settings {
            settings.memory = Some(MemoryEditor { file: file.to_owned(), original, text });
        }
        cx.notify();
    }

    fn save_memory_file(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = &mut self.bot_settings else { return };
        let Some(memory) = &mut settings.memory else { return };
        let text = memory.text.read(cx).value().to_string();
        match self.bot_store.save_memory_document(&settings.bot, &memory.file, &memory.original, &text) {
            Ok(()) => {
                memory.original = text;
            }
            Err(err) => toast(Notification::error(format!("Couldn't save it: {err}")), cx),
        }
        cx.notify();
    }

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
            // A script is edited by its path, as the message is.
            Action::RunScript { script, .. } => script.clone(),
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
        let store = self.bot_store.automations(&bot.id);
        let saved = match form.editing.clone() {
            Some(id) => store
                .update(&id, |automation| {
                    automation.name = name;
                    automation.trigger = trigger;
                    if let Action::Message { text } = &mut automation.action {
                        *text = message;
                    } else if let Action::CreateTask { title, .. } = &mut automation.action {
                        *title = message;
                    } else if let Action::RunScript { script, .. } = &mut automation.action {
                        *script = message;
                    }
                })
                .map(|_| ()),
            None => store.add(&name, trigger, Action::Message { text: message }, None, now()).map(|_| ()),
        };
        match saved {
            Ok(()) => self.automation_form = None,
            Err(err) => toast(Notification::error(format!("Couldn't save it: {err}")), cx),
        }
        cx.notify();
    }

    fn render_bot_automations(&self, bot: &Bot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let zone = TimeZone::system();
        let store = self.bot_store.automations(&bot.id);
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
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.run_automation(&bot_run, &run, None, cx);
                                    })),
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
                                        if let Err(err) = this.bot_store.automations(&bot_delete.id).remove(&deleted) {
                                            tracing::error!("Could not delete the automation: {err}");
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(Switch::new(("automation-on", index)).checked(automation.enabled).on_click(
                                cx.listener(move |this, on: &bool, _, cx| {
                                    let on = *on;
                                    if let Err(err) = this
                                        .bot_store
                                        .automations(&bot_toggle.id)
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
            .filter(|task| task.created_by == actor || task.works_for() == assignee)
            .cloned()
            .collect();
        tasks.sort_by_key(|task| (!task.is_open(), std::cmp::Reverse(task.updated)));
        tasks
    }

    /// The open bot's settings, in the main area.
    pub(super) fn render_bot_settings(&self, settings: &BotSettings, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(bot) = self.bots.iter().find(|bot| bot.id == settings.bot).cloned() else {
            return div().into_any_element();
        };
        let delete_id = bot.id.clone();
        let section = |title: &'static str| {
            div().pt_4().font_weight(FontWeight::SEMIBOLD).text_color(theme.foreground).child(title)
        };
        let avatar = div()
            .flex_none()
            .size_10()
            .flex()
            .items_center()
            .justify_center()
            .rounded_md()
            .bg(theme.sidebar_accent)
            .text_color(theme.sidebar_accent_foreground)
            .child(icon(IconName::Bot, IconSize::Lg));
        div()
            .id("bot-settings")
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(720.))
                    .mx_auto()
                    .px_4()
                    .py_8()
                    .gap_2()
                    .text(Text::Sm, cx)
                    .child(
                        h_flex()
                            .gap_3()
                            .child(avatar)
                            .child(div().flex_1().min_w_0().child(Input::new(&settings.name)))
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap_1p5()
                                    .text_color(theme.muted_foreground)
                                    .child(agent_icon(bot.agent).size(IconSize::Md.px()))
                                    .child(bot.agent.name()),
                            ),
                    )
                    .child(section("Automations"))
                    .child(self.render_bot_automations(&bot, cx))
                    .child(section("Side threads"))
                    .child(Self::render_side_settings(&bot, settings, cx))
                    .child(section("Memory"))
                    .child(self.render_bot_memory(&bot, settings, cx))
                    .child(
                        h_flex().pt_8().child(
                            Button::new("delete-bot")
                                .icon(icon(IconName::Trash, IconSize::Sm))
                                .label("Delete bot")
                                .danger()
                                .outline()
                                .small()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_bot_delete(&delete_id, window, cx);
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }

    /// Whether the bot handles each ticket's exchanges in a side thread, and its model.
    fn render_side_settings(bot: &Bot, settings: &BotSettings, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = bot.id.clone();
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().min_w_0().text_color(theme.foreground).child("One thread per ticket"))
                    .child(Switch::new("side-threads-on").checked(bot.side_threads).on_click(cx.listener(
                        move |this, on: &bool, _, cx| {
                            let Some(mut bot) = this.bots.iter().find(|bot| bot.id == id).cloned() else { return };
                            bot.side_threads = *on;
                            this.save_bot_setting(&bot, cx);
                        },
                    ))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_none().text_color(theme.muted_foreground).child("Model"))
                    .child(div().flex_1().min_w_0().child(Input::new(&settings.side_model))),
            )
            .into_any_element()
    }

    /// The memory folder's files, and the open one in an editor.
    fn render_bot_memory(&self, bot: &Bot, settings: &BotSettings, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let files = self.bot_store.memory_files(&bot.id);
        let (_, cut) = self.bot_store.memory_index(&bot.id);
        let folder = self.bot_store.memory_dir(&bot.id);
        let open = settings.memory.as_ref().map(|memory| memory.file.clone());
        let rows = files.into_iter().enumerate().map(|(index, (name, size))| {
            let selected = open.as_deref() == Some(name.as_str());
            let file = name.clone();
            h_flex()
                .id(("memory-file", index))
                .px_3()
                .h_8()
                .gap_2()
                .rounded_md()
                .tab_index(0)
                .cursor_pointer()
                .when(selected, |row| row.bg(theme.sidebar_accent))
                .hover(|style| style.bg(theme.sidebar_accent))
                .focus_visible(|style| style.bg(theme.sidebar_accent))
                .on_click(cx.listener(move |this, _, window, cx| this.open_memory_file(&file, window, cx)))
                .child(icon(IconName::File, IconSize::Sm).text_color(theme.muted_foreground))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .when(name == MEMORY_INDEX, |this| this.font_weight(FontWeight::SEMIBOLD))
                        .child(SharedString::from(name)),
                )
                .child(
                    div()
                        .text(Text::Xs, cx)
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(size_label(size))),
                )
        });
        let editor =
            settings.memory.as_ref().map(|memory| {
                let changed = memory.text.read(cx).value().as_ref() != memory.original;
                let file = memory.file.clone();
                v_flex().gap_2().pt_2().child(Textarea::new(&memory.text)).child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("save-memory")
                                .label("Save")
                                .primary()
                                .small()
                                .disabled(!changed)
                                .on_click(cx.listener(|this, _, _, cx| this.save_memory_file(cx))),
                        )
                        .child(Button::new("reload-memory").label("Reload").ghost().small().on_click(
                            cx.listener(move |this, _, window, cx| this.open_memory_file(&file, window, cx)),
                        )),
                )
            });
        v_flex()
            .gap_0p5()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child(SharedString::from(folder.display().to_string())),
                    )
                    .child(
                        Button::new("open-memory-folder")
                            .icon(icon(IconName::FolderOpen, IconSize::Sm))
                            .label("Open folder")
                            .ghost()
                            .small()
                            .on_click(move |_, _, cx| cx.open_with_system(&folder)),
                    ),
            )
            .when(cut, |this| {
                this.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .text_color(theme.warning)
                        .child(icon(IconName::TriangleAlert, IconSize::Sm))
                        .child(SharedString::from(format!(
                            "{MEMORY_INDEX} is over {} KB; sessions see its start",
                            MEMORY_CAP / 1024
                        ))),
                )
            })
            .children(rows)
            .children(editor)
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
