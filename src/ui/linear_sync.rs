//! Writable Linear tickets and notifications from their local outbox.

use std::collections::BTreeSet;

use ar_data::sync::{OverrideNote, Unsent};
use ar_data::{Actor, Effect, Entity as _, Reader};
use ar_tasks::connection::Connection;
use ar_tasks::hosted::linear_edits::{IssueEdit, LinearEditAction};
use ar_tasks::{Host, Task, TaskId};
use gpui::{AnyElement, IntoElement as _, ParentElement as _, Styled as _, div, prelude::FluentBuilder as _};
use gpui::{App, AppContext as _, Context, SharedString};
use gpui_component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::notification::Notification;
use gpui_component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex};

use super::notifications::toast;
use super::task_picker::mark_slot;
use super::workspace::WorkspaceView;
use crate::ui::assets::host_icon;
use crate::ui::sizes::IconSize;

const LINEAR: &str = "linear";

struct FailedNotice;

pub(super) fn edit_reason(task: &Task, connection: Option<&Connection>) -> Option<SharedString> {
    let remote = task.remote.as_ref()?;
    if remote.host != Host::Linear || remote.id.is_none() {
        return Some(format!("Edit this ticket on {}", remote.host.label()).into());
    }
    let enabled = connection.is_some_and(|conn| {
        conn.on
            && conn.id == remote.connection
            && remote.scope.as_ref().is_some_and(|team| conn.scope.teams.contains(team))
    });
    (!enabled).then(|| "Enable this ticket’s Linear team in Settings → Integrations".into())
}

pub(super) fn apply(action: LinearEditAction, cx: &mut App) {
    let hub = crate::data::hub(cx);
    let work = cx.background_spawn(async move { hub.apply(&Actor::Operator, &action) });
    cx.spawn(async move |cx| {
        if let Err(error) = work.await {
            cx.update(|cx| toast(Notification::error(error.to_string()), cx));
        }
    })
    .detach();
}

/// Applies `action` as the operator; `done` is the toast when it went through.
pub(super) fn apply_told(action: LinearEditAction, done: String, cx: &mut App) {
    let hub = crate::data::hub(cx);
    let work = cx.background_spawn(async move { hub.apply(&Actor::Operator, &action) });
    cx.spawn(async move |cx| {
        let note = match work.await {
            Ok(_) => Notification::success(done),
            Err(error) => Notification::error(error.to_string()),
        };
        cx.update(|cx| toast(note, cx));
    })
    .detach();
}

impl WorkspaceView {
    /// Why a ticket can't be moved to Linear, if it can't be.
    pub(super) fn move_to_linear_reason(&self, task: &Task, cx: &App) -> Option<SharedString> {
        if task.remote.is_some() {
            return Some("Already on Linear".into());
        }
        if self.linear_teams(cx).is_empty() {
            return Some("Connect Linear in Settings → Integrations".into());
        }
        task.deleted.then(|| "Restore it first".into())
    }

    /// Moves `id` to Linear's team `team`, with a toast naming the result.
    pub(super) fn move_to_linear(&self, id: TaskId, team: &str, cx: &mut App) {
        let key = self.tasks.tasks().get(id).map_or_else(|| id.to_string(), Task::key);
        let action = LinearEditAction::MoveToLinear { task: id, team: team.to_owned() };
        apply_told(action, format!("Moved {key} to Linear"), cx);
    }

    /// "Move to Linear…" in a ticket's page, a menu of the teams that are on.
    pub(super) fn move_to_linear_button(&self, task: &Task, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = task.id;
        let reason = self.move_to_linear_reason(task, cx);
        let teams = self.linear_teams(cx);
        let view = cx.weak_entity();
        Button::new("move-to-linear")
            .small()
            .w_full()
            .h_8()
            .px_2()
            .accessibility_label("Move to Linear…")
            .disabled(reason.is_some())
            .when_some(reason, Button::tooltip)
            .custom(
                ButtonCustomVariant::new(cx)
                    .foreground(theme.muted_foreground)
                    .hover_foreground(theme.foreground)
                    .hover(theme.secondary)
                    .active(theme.secondary),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(mark_slot(host_icon(Host::Linear).size(IconSize::Md.px())))
                    .child(div().font_weight(gpui::FontWeight::NORMAL).child("Move to Linear…")),
            )
            .dropdown_menu_with_anchor(gpui::Anchor::BottomLeft, move |menu, _, _| {
                teams.iter().fold(menu, |menu, team| {
                    let (view, team_id) = (view.clone(), team.id.clone());
                    menu.item(PopupMenuItem::new(format!("{} · {}", team.key, team.name)).on_click(move |_, _, cx| {
                        let _ = view.update(cx, |this, cx| this.move_to_linear(id, &team_id, cx));
                    }))
                })
            })
            .into_any_element()
    }
}

pub(super) fn ticket_key(read: &Reader<'_>, id: TaskId) -> Result<String, ar_data::Error> {
    Ok(read.get::<Task>(&id.key())?.map_or_else(|| "Linear ticket".into(), |task| task.key().clone()))
}

pub(super) fn change_label(read: &Reader<'_>, effect: &Effect) -> Result<String, ar_data::Error> {
    if let Some(label) = ar_tasks::hosted::linear_projects::change_label(read, effect)? {
        return Ok(label);
    }
    let label = match effect.kind.as_str() {
        "issue.update" => {
            serde_json::from_value::<IssueEdit>(effect.payload.clone()).ok().map_or("Edit", |edit| edit.field.label())
        }
        "issue.create" => "New issue",
        "comment.create" => "New comment",
        "comment.update" => "Comment edit",
        _ => "Edit",
    };
    let key = serde_json::from_value(effect.payload["task"].clone())
        .ok()
        .map_or_else(|| Ok("Linear ticket".into()), |id| ticket_key(read, id))?;
    Ok(format!("{key} · {label}"))
}

enum Notice {
    Failed { id: String, description: String, create: bool },
    Overridden(String),
    ClearFailure(String),
}

fn override_message(read: &Reader<'_>, note: &OverrideNote) -> Result<String, ar_data::Error> {
    let target = &note.target;
    // A project's or its update's field: named by the project.
    if target.entity_kind == ar_tasks::Project::KIND {
        let name = serde_json::from_value::<ar_tasks::ProjectId>(target.entity_id.clone().into())
            .ok()
            .and_then(|id| read.get::<ar_tasks::Project>(&id.key()).ok().flatten())
            .map_or_else(|| "a project".to_owned(), |project| project.name);
        return Ok(format!("Linear changed the {} on {name}. Your edit was overridden.", target.field));
    }
    if target.entity_kind == ar_tasks::ProjectUpdate::KIND {
        return Ok(format!("Linear changed the {} of a project update. Your edit was overridden.", target.field));
    }
    let (ticket, field) = if target.entity_kind == Task::KIND {
        (target.entity_id.as_str(), target.field.as_str())
    } else {
        (target.entity_id.split_once('.').map_or("", |(task, _)| task), "comment")
    };
    let field = if field == "state" { "status" } else { field };
    let key = serde_json::from_value::<TaskId>(ticket.into())
        .ok()
        .map_or_else(|| Ok("a ticket".into()), |id| ticket_key(read, id))?;
    Ok(format!("Linear changed the {field} on {key}. Your edit was overridden."))
}

pub(super) fn watch(cx: &mut Context<WorkspaceView>) -> gpui::Task<()> {
    let hub = crate::data::hub(cx);
    let changes = hub.subscribe();
    let mut told = hub
        .read(|read| read.unsent(LINEAR))
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.failed)
        .map(|row| row.effect.id)
        .collect::<BTreeSet<_>>();
    cx.spawn(async move |_, cx| {
        while let Ok(commit) = changes.recv().await {
            if !commit.touches(Unsent::KIND) && !commit.touches(OverrideNote::KIND) {
                continue;
            }
            let hub = hub.clone();
            let notices = cx
                .background_spawn(async move {
                    hub.read(|read| {
                        let mut notices = Vec::new();
                        for change in commit.changes {
                            match change.kind {
                                Unsent::KIND => {
                                    if let Some(row) = read.unsent_effect(LINEAR, &change.id)?.filter(|row| row.failed)
                                    {
                                        let label = change_label(read, &row.effect)?;
                                        let reason = row.error.as_deref().unwrap_or("The change could not be sent");
                                        notices.push(Notice::Failed {
                                            create: matches!(
                                                row.effect.kind.as_str(),
                                                "issue.create" | "project.create"
                                            ),
                                            id: change.id,
                                            description: format!("{label} could not sync. {reason}"),
                                        });
                                    } else {
                                        notices.push(Notice::ClearFailure(change.id));
                                    }
                                }
                                OverrideNote::KIND => {
                                    if let Some(note) =
                                        read.get::<OverrideNote>(&change.id)?.filter(|note| note.connector == LINEAR)
                                    {
                                        notices.push(Notice::Overridden(override_message(read, &note)?));
                                    }
                                }
                                _ => {}
                            }
                        }
                        Ok(notices)
                    })
                })
                .await;
            match notices {
                Ok(notices) => cx.update(|cx| {
                    for notice in notices {
                        match notice {
                            Notice::Failed { id, description, create } if told.insert(id.clone()) => {
                                let toast_id: SharedString = id.clone().into();
                                let retry_id: SharedString = format!("retry-linear-toast-{id}").into();
                                let note = Notification::error(description)
                                    .id1::<FailedNotice>(toast_id)
                                    // A ticket Linear refused can stay here instead.
                                    .action(move |_, _, _| {
                                        if create {
                                            keep_local_button(retry_id.clone(), id.clone())
                                        } else {
                                            retry_button(retry_id.clone(), id.clone())
                                        }
                                    });
                                toast(note, cx);
                            }
                            Notice::Overridden(message) => {
                                tracing::info!("Linear edit overridden: {message}");
                                toast(Notification::warning(message), cx);
                            }
                            Notice::ClearFailure(id) if told.remove(&id) => {
                                for window in cx.windows() {
                                    let id: SharedString = id.clone().into();
                                    let _ = window.update(cx, |_, window, cx| {
                                        window.remove_notification1::<FailedNotice>(id, cx);
                                    });
                                }
                            }
                            Notice::ClearFailure(_) | Notice::Failed { .. } => {}
                        }
                    }
                }),
                Err(error) => tracing::warn!(%error, "Could not read Linear notifications"),
            }
        }
    })
}

pub(super) fn keep_local_button(id: impl Into<gpui::ElementId>, effect: String) -> Button {
    Button::new(id)
        .label("Keep as local")
        .small()
        .ghost()
        .on_click(move |_, _, cx| apply(LinearEditAction::KeepLocal { id: effect.clone() }, cx))
}

pub(super) fn retry_button(id: impl Into<gpui::ElementId>, effect: String) -> Button {
    Button::new(id)
        .label("Retry")
        .small()
        .ghost()
        .on_click(move |_, _, cx| apply(LinearEditAction::Retry { id: effect.clone() }, cx))
}
