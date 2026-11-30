//! The chat with a coding agent: the conversation, and a message box below it.
//! Before the first message only the message box shows, in the middle.

use std::path::{Path, PathBuf};

use gpui::{
    App, AppContext as _, Context, Entity, FontWeight, IntoElement, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Task, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{InputEvent, Textarea, TextareaState};
use gpui_component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_component::text::TextView;
use gpui_component::{ActiveTheme as _, Sizable as _, TitleBar, h_flex, v_flex};

use crate::core::agent::{DetectedAgent, Session};
use crate::core::chat::{Item, Tool, ToolStatus, Transcript, relative_paths};

pub struct ChatView {
    agents: Vec<DetectedAgent>,
    cwd: PathBuf,
    session: Option<Session>,
    transcript: Transcript,
    input: Entity<TextareaState>,
    scroller: Entity<MessageScrollerState>,
    events_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ChatView {
    pub fn new(agents: Vec<DetectedAgent>, cwd: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = match agents.first() {
            Some(agent) => format!("Message {}", agent.kind.name()),
            None => String::new(),
        };
        let input =
            cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 12).submit_on_enter(true).placeholder(placeholder));
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let subscriptions = vec![cx.subscribe_in(&input, window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { shift: false, .. } = event {
                this.submit(window, cx);
            }
        })];
        input.update(cx, |input, cx| input.focus(window, cx));
        Self {
            agents,
            cwd,
            session: None,
            transcript: Transcript::default(),
            input,
            scroller,
            events_task: None,
            _subscriptions: subscriptions,
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().trim().to_owned();
        if text.is_empty() || self.transcript.busy || self.transcript.ended {
            return;
        }
        if self.session.is_none() && !self.start_session(cx) {
            return;
        }
        let Some(session) = &self.session else { return };
        let sent = session.send(&text);
        self.transcript.push_user(text);
        let mut changed = self.transcript.items.len() - 1;
        if let Err(err) = sent {
            self.transcript.busy = false;
            changed = changed.min(self.push_error(format!("{err:#}")));
        }
        self.input.update(cx, |input, cx| input.clean(window, cx));
        self.changed(changed, cx);
    }

    /// Starts the session with the first agent; reports why it couldn't.
    fn start_session(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(agent) = self.agents.first() else { return false };
        match Session::start(agent, &self.cwd) {
            Ok(session) => {
                let events = session.events();
                self.session = Some(session);
                self.events_task = Some(cx.spawn(async move |this, cx| {
                    while let Ok(event) = events.recv().await {
                        let updated = this.update(cx, |this, cx| {
                            if let Some(changed) = this.transcript.apply(event) {
                                this.changed(changed, cx);
                            } else {
                                cx.notify();
                            }
                        });
                        if updated.is_err() {
                            break;
                        }
                    }
                }));
                true
            }
            Err(err) => {
                let changed = self.push_error(format!("{err:#}"));
                self.changed(changed, cx);
                false
            }
        }
    }

    fn push_error(&mut self, error: String) -> usize {
        self.transcript.items.push(Item::Error(error));
        self.transcript.items.len() - 1
    }

    fn answer(&mut self, index: usize, allow: bool, cx: &mut Context<Self>) {
        let Some(request) = self.transcript.answer(index, allow) else { return };
        if let Some(session) = &self.session
            && let Err(err) = session.answer(&request, allow)
        {
            let changed = self.push_error(format!("{err:#}"));
            self.changed(changed, cx);
        }
        self.changed(index, cx);
    }

    /// Shows the items from `first` on, which were added or changed.
    fn changed(&mut self, first: usize, cx: &mut Context<Self>) {
        let count = self.transcript.items.len();
        self.scroller.update(cx, |scroller, cx| {
            let known = scroller.item_count();
            if known < count {
                scroller.append(count - known, cx);
            }
            scroller.remeasure_items(first.min(known)..known.min(count), cx);
        });
        cx.notify();
    }
}

fn render_item(item: &Item, index: usize, cwd: &Path, cx: &App, view: &Entity<ChatView>) -> gpui::AnyElement {
    let theme = cx.theme();
    let row = div().w_full().max_w(px(760.)).mx_auto().px_4().py_1p5();
    match item {
        Item::User(text) => row
            .child(
                h_flex().justify_end().child(
                    div()
                        .max_w(px(600.))
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(theme.secondary)
                        .text_color(theme.secondary_foreground)
                        .child(SharedString::from(text.clone())),
                ),
            )
            .into_any_element(),
        Item::Agent(text) => {
            row.child(TextView::markdown(("agent", index), SharedString::from(text.clone()))).into_any_element()
        }
        Item::Tool(tool) => row.child(render_tool(tool, index, cwd, cx, view)).into_any_element(),
        Item::Error(error) => row
            .child(div().text_sm().text_color(theme.danger).child(SharedString::from(error.clone())))
            .into_any_element(),
    }
}

fn render_tool(tool: &Tool, index: usize, cwd: &Path, cx: &App, view: &Entity<ChatView>) -> impl IntoElement {
    let theme = cx.theme();
    let (status, color) = match &tool.status {
        ToolStatus::Asking(_) => ("Asks to run", theme.warning),
        ToolStatus::Running => ("Running", theme.muted_foreground),
        ToolStatus::Done => ("Ran", theme.muted_foreground),
        ToolStatus::Failed => ("Failed", theme.danger),
        ToolStatus::Denied => ("Denied", theme.muted_foreground),
    };
    let asking = matches!(tool.status, ToolStatus::Asking(_));
    v_flex()
        .gap_1p5()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(if asking { theme.warning } else { theme.border })
        .text_sm()
        .child(
            h_flex()
                .gap_2()
                .min_w_0()
                .child(div().flex_none().text_color(color).child(status))
                .child(div().flex_none().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(tool.name.clone())))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family("monospace")
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(relative_paths(&tool.summary, cwd))),
                ),
        )
        .when(asking, |this| {
            let (allow_view, deny_view) = (view.clone(), view.clone());
            this.child(
                h_flex()
                    .gap_2()
                    .child(Button::new(("allow", index)).label("Allow").primary().small().on_click(move |_, _, cx| {
                        allow_view.update(cx, |this, cx| this.answer(index, true, cx));
                    }))
                    .child(Button::new(("deny", index)).label("Deny").ghost().small().on_click(move |_, _, cx| {
                        deny_view.update(cx, |this, cx| this.answer(index, false, cx));
                    })),
            )
        })
}

impl Render for ChatView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let folder =
            self.cwd.file_name().map_or_else(|| self.cwd.display().to_string(), |n| n.to_string_lossy().into_owned());
        let agent = self.agents.first().map(|agent| {
            let model = self.transcript.model.as_deref().map_or_default(|m| format!(" · {m}"));
            format!("{}{model}", agent.kind.name())
        });

        let title_bar = TitleBar::new().child(
            h_flex()
                .w_full()
                .pr_2()
                .justify_between()
                .text_sm()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(SharedString::from(folder)))
                .when_some(agent, |this, agent| {
                    this.child(div().text_color(theme.muted_foreground).child(SharedString::from(agent)))
                }),
        );

        let composer = div()
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .px_4()
            .pb_4()
            .child(Textarea::new(&self.input).disabled(self.transcript.ended));

        let body = if self.agents.is_empty() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("No coding agents found"))
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child("Install Claude Code, then open Agent Review again."),
                )
                .into_any_element()
        } else if self.transcript.items.is_empty() {
            v_flex()
                .flex_1()
                .justify_center()
                .gap_3()
                .child(div().text_center().text_xl().font_weight(FontWeight::SEMIBOLD).child("What should we work on?"))
                .child(composer)
                .into_any_element()
        } else {
            let view = cx.entity();
            let cwd = self.cwd.clone();
            let scroller = MessageScroller::new("transcript", self.scroller.clone(), move |index, _, cx| {
                let item = view.read(cx).transcript.items.get(index).cloned();
                item.map_or_else(|| div().into_any_element(), |item| render_item(&item, index, &cwd, cx, &view))
            });
            v_flex()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_h_0().child(scroller))
                .when(self.transcript.busy, |this| {
                    this.child(
                        div()
                            .w_full()
                            .max_w(px(760.))
                            .mx_auto()
                            .px_4()
                            .pb_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Working…"),
                    )
                })
                .child(composer)
                .into_any_element()
        };

        v_flex().size_full().bg(theme.background).text_color(theme.foreground).child(title_bar).child(body)
    }
}
