//! "Continue with…": a thread goes on with another agent or model, in
//! place, such as when its agent reaches its usage limit. The thread's
//! runner changes hands ([`ThreadRunner::continue_with`]); here are what
//! goes with it (the thread's task follows to the new agent), who may ask
//! for it, and the picker: the agents with how much each can still take,
//! their models and the effort.

use std::cell::RefCell;
use std::rc::Rc;

use gpui::{
    App, Context, InteractiveElement as _, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::dialog::{Confirm, DialogFooter};
use gpui_component::{ActiveTheme as _, Selectable as _, Sizable as _, WindowExt as _, h_flex, v_flex};

use super::workspace::WorkspaceView;
use crate::agents;
use crate::clock::now;
use crate::runner::ContinueWith;
use crate::ui::assets::agent_icon;
use crate::ui::chat::effort_label;
use crate::ui::icons::{IconName, icon};
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use crate::usage::{UsageBook, clock_time};
use ar_agents::transcript::Continued;
use ar_agents::usage::UsageStatus;
use ar_agents::{AgentKind, ModelOption};
use ar_tasks::{AgentSpec, Op, Role, ThreadRef, participants, sync};

/// How much an agent can still take, in a few words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Headroom {
    pub text: String,
    /// Whether the agent refuses work now.
    pub limited: bool,
}

/// What `status` says the agent can still take at `now`: until when it's
/// out, or how much of its tightest limit is left. Nothing when it doesn't say.
pub(crate) fn headroom(status: Option<&UsageStatus>, now: i64) -> Option<Headroom> {
    let status = status?;
    if status.is_limited(now) {
        let text = match status.limited_until(now) {
            Some(until) => format!("out until {}", clock_time(until, now)),
            None => "out of usage".to_owned(),
        };
        return Some(Headroom { text, limited: true });
    }
    let used = status.used_percent(now)?;
    Some(Headroom { text: format!("{:.0}% left", (100. - used).clamp(0., 100.)), limited: false })
}

/// The agent a thread of `current` is offered to go on with: another of
/// `agents` that takes work at `now`, the one with the most left (the first,
/// between equals or when none says).
pub(crate) fn suggest(
    agents: &[AgentKind],
    current: Option<AgentKind>,
    usage: impl Fn(AgentKind) -> Option<UsageStatus>,
    now: i64,
) -> Option<AgentKind> {
    let mut best: Option<(AgentKind, f64)> = None;
    for kind in agents.iter().copied().filter(|kind| Some(*kind) != current) {
        let status = usage(kind);
        if status.as_ref().is_some_and(|status| status.is_limited(now)) {
            continue;
        }
        let used = status.and_then(|status| status.used_percent(now)).unwrap_or(0.);
        if best.is_none_or(|(_, least)| used < least) {
            best = Some((kind, used));
        }
    }
    best.map(|(kind, _)| kind)
}

/// The agent a thread of `current` is offered to go on with, among the
/// agents the user has on, as the app's usage book has them.
pub(crate) fn suggested(current: Option<AgentKind>, cx: &App) -> Option<AgentKind> {
    let enabled: Vec<AgentKind> = crate::data::settings().read(|settings| {
        AgentKind::ALL
            .into_iter()
            .filter(|kind| settings.agent_enabled(*kind) && agents::adapter(*kind).is_some())
            .collect()
    });
    let book = UsageBook::global(cx)?;
    let book = book.read(cx);
    let known: Vec<AgentKind> = book.agents().filter(|kind| enabled.contains(kind)).collect();
    suggest(&known, current, |kind| book.status(kind).cloned(), now())
}

/// What the picker has chosen so far.
#[derive(Debug, Clone)]
struct Choice {
    agent: AgentKind,
    /// A model's id; the agent's own choice without one.
    model: Option<String>,
    effort: Option<String>,
    error: Option<SharedString>,
}

impl WorkspaceView {
    /// Carries `thread` on with the agent, model and effort of `to`, for
    /// `role`: its conversation stays, the new agent starts a session in
    /// the same folder with what the thread is about, and the task the
    /// thread works on becomes the new agent's, with an entry in its history.
    pub(crate) fn continue_thread(
        &mut self,
        thread: &ThreadRef,
        to: &ContinueWith,
        role: &Role,
        cx: &mut Context<Self>,
    ) -> Result<Continued, String> {
        self.continue_thread_as(thread, to, role, false, cx)
    }

    /// Carries `thread` on with `to` as the app, as its agent's usage limit
    /// paused it: its task's agent stays the app's to pick, and the thread
    /// doesn't move back by itself (`ar_tasks::routing::handover`).
    pub(crate) fn continue_thread_at_limit(
        &mut self,
        thread: &ThreadRef,
        to: &ContinueWith,
        cx: &mut Context<Self>,
    ) -> Result<Continued, String> {
        self.continue_thread_as(thread, to, &Role::App, true, cx)
    }

    fn continue_thread_as(
        &mut self,
        thread: &ThreadRef,
        to: &ContinueWith,
        role: &Role,
        handover: bool,
        cx: &mut Context<Self>,
    ) -> Result<Continued, String> {
        let runner = self
            .load_runner(&thread.project, &thread.id, cx)
            .ok_or_else(|| format!("Thread {} isn't there", thread.id))?;
        let ticket = self.tasks.tasks().executed_by(thread);
        let task = ticket.map(|task| task.id);
        // A ticket goes on with the agent's setup for its work, unless a model is named.
        let ticket_model = ticket.and_then(|ticket| {
            let named = AgentSpec { kind: to.agent, model: to.model.clone(), effort: None };
            agents::ticket_model(&named, ticket.strongest)
        });
        let asks = task.and_then(|id| sync::task_message(self.tasks.tasks(), id, &ar_tasks::FileStore::app()));
        let agents = self.agents.clone();
        let mark = runner.update(cx, |runner, cx| {
            // An agent turned on since the thread started is one it can go on with.
            runner.know_agents(&agents);
            runner.continue_with(to, asks.as_deref(), ticket_model, cx)
        })?;
        if let Some(id) = task {
            let agent = AgentSpec { kind: to.agent, model: to.model.clone(), effort: to.effort.clone() };
            let thread_agent = runner.read(cx).routing_agent(cx);
            let follow = |role: &Role, this: &mut Self| {
                let op = Op::Continue {
                    id,
                    agent: agent.clone(),
                    with: mark.with.clone(),
                    reason: mark.reason.clone(),
                    handover,
                };
                this.tasks.apply_with_thread_agent(role, op, thread_agent.clone())
            };
            // The thread went on; its task follows whoever asked, as the app if they can't change it.
            match follow(role, self).or_else(|err| follow(&Role::App, self).map_err(|again| format!("{err}; {again}")))
            {
                Ok(applied) => {
                    // The handoff is already sent, but its routing pick is only committed now.
                    runner.update(cx, |runner, cx| runner.begin_routing_turn(true, cx));
                    self.applied_task(&applied, cx);
                }
                Err(err) => {
                    tracing::warn!("Couldn't move task {id} to the agent thread {} goes on with: {err}", thread.id);
                }
            }
        }
        Ok(mark)
    }

    /// Carries thread `id` on with `to` for the agent of `caller`: refused
    /// unless `caller` may reach the thread and it works for them (they're
    /// its participant, or they run its task).
    pub(super) fn continue_thread_for(
        &mut self,
        caller: &ThreadRef,
        id: &str,
        to: &ContinueWith,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let target = self.reachable_thread(caller, id)?;
        let runner = self.load_runner(&target.project, &target.id, cx).ok_or(format!("Thread {id} isn't there"))?;
        let role = self.caller_role(caller);
        let history = self.tasks.tasks().executed_by(&target).map_or_default(|task| self.tasks.history(task.id));
        if !participants::may_continue(&role, runner.read(cx).participants(), &history) {
            return Err(format!(
                "Thread {id} doesn't work for you: only its participant (the user, or the bot whose task it is) or whoever runs its task continues it with another agent"
            ));
        }
        let mark = self.continue_thread(&target, to, &role, cx)?;
        tracing::info!(thread = %target.id, with = %mark.with, by = %caller.id, "Continued the thread with another agent");
        let task =
            self.tasks.tasks().executed_by(&target).map_or_default(|task| format!(" Task {} is its now.", task.id));
        Ok(format!(
            "Thread {id} goes on with {} in place of {}, in the same folder, starting from a summary of the work so far.{task} thread_watch tells you when it ends its turn.",
            mark.with, mark.from
        ))
    }

    /// Carries `thread` on with `to` for the user; the picker opens with why not when it can't.
    pub(crate) fn continue_now(
        &mut self,
        thread: &ThreadRef,
        to: &ContinueWith,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = self.continue_thread(thread, to, &Role::Operator, cx) {
            self.pick_continuation(thread, Some((to, err)), window, cx);
        }
    }

    /// Opens the picker of who `thread` goes on with: the agents, with what
    /// each can still take, the models of the one picked and its effort.
    /// It starts on the agent the thread would best go on with, or on
    /// `tried` with why that didn't work.
    pub(crate) fn pick_continuation(
        &mut self,
        thread: &ThreadRef,
        tried: Option<(&ContinueWith, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(runner) = self.load_runner(&thread.project, &thread.id, cx) else { return };
        let kinds: Vec<AgentKind> =
            self.agents.iter().map(|agent| agent.kind).filter(|kind| agents::adapter(*kind).is_some()).collect();
        let current = runner.read(cx).agent_kind();
        let Some(first) = suggested(current, cx).or(current).or_else(|| kinds.first().copied()) else { return };
        let choice = Rc::new(RefCell::new(match tried {
            Some((to, error)) => Choice {
                agent: to.agent,
                model: to.model.clone(),
                effort: to.effort.clone(),
                error: Some(error.into()),
            },
            None => Choice { agent: first, model: None, effort: None, error: None },
        }));
        let (view, thread, catalog) = (cx.weak_entity(), thread.clone(), self.catalog.clone());
        window.open_dialog(cx, move |dialog, _, cx| {
            let chosen = choice.borrow().clone();
            let theme = cx.theme();
            let at = now();
            let book = UsageBook::global(cx);
            let heading = |text: &'static str| div().text(Text::Sm, cx).text_color(theme.muted_foreground).child(text);
            // The agents, each with how much it can still take.
            let tabs = h_flex().gap_1().flex_wrap().children(kinds.iter().enumerate().map(|(index, kind)| {
                let (kind, choice) = (*kind, choice.clone());
                let room = book.as_ref().and_then(|book| headroom(book.read(cx).status(kind), at));
                Button::new(("continue-agent", index))
                    .ghost()
                    .small()
                    .rounded_full()
                    .selected(kind == chosen.agent)
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(agent_icon(kind).size(IconSize::Sm.px()))
                            .child(kind.name())
                            .when_some(room, |this, room| {
                                let color = if room.limited { theme.warning } else { theme.muted_foreground };
                                this.child(
                                    div().text(Text::Xs, cx).text_color(color).child(SharedString::from(room.text)),
                                )
                            }),
                    )
                    .on_click(move |_, window, _| {
                        let mut choice = choice.borrow_mut();
                        if choice.agent != kind {
                            *choice = Choice { agent: kind, model: None, effort: None, error: None };
                        }
                        window.refresh();
                    })
            }));
            let models = catalog.read(cx).models.get(&chosen.agent).cloned().unwrap_or_default();
            // The model picked, or the one the agent starts with.
            let starts_with = view
                .upgrade()
                .and_then(|view| view.read(cx).runners.get(&thread.id).cloned())
                .and_then(|runner| runner.read(cx).model_of(chosen.agent, chosen.model.as_deref(), cx).ok().flatten());
            let picked: Option<ModelOption> = starts_with.or_else(|| models.first().cloned());
            let model_rows = v_flex().id("continue-models").max_h(px(240.)).overflow_y_scroll().gap_0p5().children(
                models.iter().enumerate().map(|(index, option)| {
                    let (choice, id) = (choice.clone(), option.id.clone());
                    let selected = picked.as_ref().is_some_and(|picked| picked.id == option.id);
                    Button::new(("continue-model", index))
                        .ghost()
                        .w_full()
                        .selected(selected)
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                .child(SharedString::from(option.name.clone()))
                                .when(selected, |this| this.child(icon(IconName::Check, IconSize::Md))),
                        )
                        .on_click(move |_, window, _| {
                            let mut choice = choice.borrow_mut();
                            choice.model = Some(id.clone());
                            choice.effort = None;
                            choice.error = None;
                            window.refresh();
                        })
                }),
            );
            let efforts = picked.as_ref().map_or_default(|model| model.efforts.clone());
            let default_effort = catalog.read(cx).effort.get(&chosen.agent).cloned();
            let effort = chosen.effort.clone().or(default_effort).filter(|effort| efforts.contains(effort));
            let effort_pills = (!efforts.is_empty()).then(|| {
                h_flex().gap_1().children(efforts.iter().enumerate().map(|(index, level)| {
                    let (choice, level) = (choice.clone(), level.clone());
                    Button::new(("continue-effort", index))
                        .outline()
                        .small()
                        .rounded_full()
                        .selected(effort.as_deref() == Some(level.as_str()))
                        .label(effort_label(&level))
                        .on_click(move |_, window, _| {
                            let mut choice = choice.borrow_mut();
                            choice.effort = Some(level.clone());
                            choice.error = None;
                            window.refresh();
                        })
                }))
            });
            let label = SharedString::from(format!("Continue with {}", agents::label(chosen.agent, picked.as_ref())));
            let (view, thread, confirmed) = (view.clone(), thread.clone(), choice.clone());
            dialog
                .title("Continue with…")
                .width(px(440.))
                .overlay_closable(true)
                .on_ok(move |_, window, cx| {
                    let to = {
                        let choice = confirmed.borrow();
                        ContinueWith {
                            agent: choice.agent,
                            model: choice.model.clone(),
                            effort: choice.effort.clone(),
                            reason: None,
                        }
                    };
                    let result =
                        view.update(cx, |this, cx| this.continue_thread(&thread, &to, &Role::Operator, cx).map(|_| ()));
                    match result {
                        Ok(Err(err)) => {
                            confirmed.borrow_mut().error = Some(err.into());
                            window.refresh();
                            false
                        }
                        _ => true,
                    }
                })
                .child(
                    v_flex()
                        .pt_2()
                        .gap_3()
                        .text(Text::Sm, cx)
                        .child(tabs)
                        .when(!models.is_empty(), |this| {
                            this.child(v_flex().gap_1().child(heading("Model")).child(model_rows))
                        })
                        .when_some(effort_pills, |this, pills| {
                            this.child(v_flex().gap_1p5().child(heading("Effort")).child(pills))
                        })
                        .child(div().text_color(theme.muted_foreground).child(
                            "It carries on in this thread and folder, starting from a summary of the work so far.",
                        ))
                        .when_some(chosen.error, |this, error| this.child(div().text_color(theme.danger).child(error))),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("cancel-continue")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(Button::new("confirm-continue").label(label).primary().on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(Confirm { secondary: false }), cx);
                        })),
                )
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::usage::{UsageUpdate, UsageWindow};

    fn used(agent: AgentKind, percent: f64) -> UsageStatus {
        let window =
            UsageWindow { id: "session".into(), label: "Session".into(), used_percent: percent, resets_at: None };
        UsageStatus::from_update(agent, UsageUpdate { windows: vec![window], complete: true, ..Default::default() }, 0)
    }

    fn limited(agent: AgentKind, until: Option<i64>) -> UsageStatus {
        let update = UsageUpdate { limited: Some(true), limited_until: until, ..UsageUpdate::default() };
        UsageStatus::from_update(agent, update, 0)
    }

    #[test]
    fn headroom_says_what_is_left_or_until_when_the_agent_is_out() {
        assert_eq!(headroom(None, 10), None);
        assert_eq!(headroom(Some(&UsageStatus::new(AgentKind::Claude)), 10), None);
        let room = headroom(Some(&used(AgentKind::Claude, 28.)), 10).unwrap();
        assert_eq!((room.text.as_str(), room.limited), ("72% left", false));
        let out = headroom(Some(&limited(AgentKind::Codex, Some(4000))), 10).unwrap();
        assert!(out.limited && out.text.starts_with("out until "), "{out:?}");
        assert_eq!(headroom(Some(&limited(AgentKind::Codex, None)), 10).unwrap().text, "out of usage");
        // The limit's time came: it takes work again.
        assert_ne!(headroom(Some(&limited(AgentKind::Codex, Some(4000))), 5000).map(|room| room.limited), Some(true));
    }

    #[test]
    fn a_thread_is_offered_another_agent_with_room() {
        let both = [AgentKind::Claude, AgentKind::Codex];
        let nothing = |_| None;
        assert_eq!(suggest(&both, Some(AgentKind::Codex), nothing, 10), Some(AgentKind::Claude));
        assert_eq!(suggest(&both, Some(AgentKind::Claude), nothing, 10), Some(AgentKind::Codex));
        // Not the thread's own agent, and not one that's out too.
        assert_eq!(suggest(&[AgentKind::Codex], Some(AgentKind::Codex), nothing, 10), None);
        let out = |kind| Some(limited(kind, Some(4000)));
        assert_eq!(suggest(&both, Some(AgentKind::Codex), out, 10), None);
        assert_eq!(suggest(&both, Some(AgentKind::Codex), out, 5000), Some(AgentKind::Claude));
        // The one with the most left, of several.
        let usage = |kind| Some(used(kind, if kind == AgentKind::Claude { 90. } else { 20. }));
        assert_eq!(suggest(&both, None, usage, 10), Some(AgentKind::Codex));
    }
}
