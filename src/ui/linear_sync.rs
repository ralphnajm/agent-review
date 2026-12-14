//! Writable Linear tickets and notifications from their local outbox.

use std::collections::BTreeSet;

use ar_data::sync::{OverrideNote, Unsent};
use ar_data::{Actor, Effect, Entity as _, Reader};
use ar_tasks::connection::Connection;
use ar_tasks::hosted::linear_edits::{IssueEdit, LinearEditAction};
use ar_tasks::{Host, Task, TaskId};
use gpui::{App, AppContext as _, Context, SharedString};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::notification::Notification;
use gpui_component::{Sizable as _, WindowExt as _};

use super::notifications::toast;
use super::workspace::WorkspaceView;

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

pub(super) fn ticket_key(read: &Reader<'_>, id: TaskId) -> Result<String, ar_data::Error> {
    Ok(read.get::<Task>(&id.key())?.map_or_else(|| "Linear ticket".into(), |task| task.key().clone()))
}

pub(super) fn change_label(read: &Reader<'_>, effect: &Effect) -> Result<String, ar_data::Error> {
    let label = match effect.kind.as_str() {
        "issue.update" => {
            serde_json::from_value::<IssueEdit>(effect.payload.clone()).ok().map_or("Edit", |edit| edit.field.label())
        }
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
    Failed { id: String, description: String },
    Overridden(String),
    ClearFailure(String),
}

fn override_message(read: &Reader<'_>, note: &OverrideNote) -> Result<String, ar_data::Error> {
    let target = &note.target;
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
                            Notice::Failed { id, description } if told.insert(id.clone()) => {
                                let toast_id: SharedString = id.clone().into();
                                let retry_id: SharedString = format!("retry-linear-toast-{id}").into();
                                let note = Notification::error(description)
                                    .id1::<FailedNotice>(toast_id)
                                    .action(move |_, _, _| retry_button(retry_id.clone(), id.clone()));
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

pub(super) fn retry_button(id: impl Into<gpui::ElementId>, effect: String) -> Button {
    Button::new(id)
        .label("Retry")
        .small()
        .ghost()
        .on_click(move |_, _, cx| apply(LinearEditAction::Retry { id: effect.clone() }, cx))
}
