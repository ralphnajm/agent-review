//! Acting on a pull request on GitHub from its review, and what goes wrong sending it: a toast
//! for each change GitHub refused or that couldn't go out, with Retry.

use std::collections::BTreeSet;

use ar_data::sync::{OverrideNote, Unsent};
use ar_data::{Actor, Effect, Entity as _};
use ar_tasks::CodeReview;
use ar_tasks::ReviewId;
use ar_tasks::hosted::github_edits::{self, GITHUB, GithubEditAction};
use gpui::{App, AppContext as _, Context, SharedString};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::notification::Notification;
use gpui_component::{Sizable as _, WindowExt as _};

use super::notifications::toast;
use super::workspace::WorkspaceView;

struct FailedNotice;

/// What a change is, for a list or a toast: "#17 · merge".
pub(super) fn change_label(effect: &Effect) -> String {
    let number = effect.payload["target"]["number"].as_u64().map_or_else(String::new, |n| format!("#{n} · "));
    let kind = match effect.kind.as_str() {
        github_edits::MERGE => "Merge",
        github_edits::CLOSE => "Close",
        github_edits::COMMENT => "Comment",
        github_edits::REVIEW => "Review",
        github_edits::REPLY => "Reply",
        github_edits::RESOLVE => "Resolve",
        github_edits::UNRESOLVE => "Reopen",
        _ => "Change",
    };
    format!("{number}{kind}")
}

/// Applies `action` as the operator, with a toast for a refusal here.
pub(super) fn apply(action: GithubEditAction, cx: &mut App) {
    let hub = crate::data::hub(cx);
    let work = cx.background_spawn(async move { hub.apply(&Actor::Operator, &action) });
    cx.spawn(async move |cx| {
        if let Err(error) = work.await {
            cx.update(|cx| toast(Notification::error(error.to_string()), cx));
        }
    })
    .detach();
}

/// Merges (`merge`) or closes the pull request of `review` on GitHub: queued here, sent by the connector.
pub(super) fn land(review: ReviewId, merge: bool, cx: &mut App) {
    apply(if merge { GithubEditAction::Merge { review } } else { GithubEditAction::Close { review } }, cx);
}

/// Sends a refused change again.
pub(super) fn retry(effect: String, cx: &mut App) {
    apply(GithubEditAction::Retry { id: effect }, cx);
}

pub(super) fn retry_button(id: impl Into<gpui::ElementId>, effect: String) -> Button {
    Button::new(id).label("Retry").small().ghost().on_click(move |_, _, cx| retry(effect.clone(), cx))
}

/// What a change in the data was about.
enum Read {
    Row(String, Option<Unsent>),
    /// A pull request's key, whose thread GitHub changed under an unsent change.
    Override(String),
}

enum Notice {
    Failed { id: String, text: String },
    Done(String),
    ClearFailure(String),
    Overridden(String),
}

/// What shows when a change went through, of those that change the pull request itself.
fn done_text(kind: &str, number: Option<u64>) -> Option<String> {
    let number = number.map_or_else(String::new, |n| format!(" #{n}"));
    match kind {
        github_edits::MERGE => Some(format!("Merged{number} on GitHub")),
        github_edits::CLOSE => Some(format!("Closed{number} on GitHub")),
        _ => None,
    }
}

pub(super) fn watch(cx: &mut Context<WorkspaceView>) -> gpui::Task<()> {
    let hub = crate::data::hub(cx);
    let changes = hub.subscribe();
    let mut told: BTreeSet<String> = hub
        .read(|read| read.unsent(GITHUB))
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.failed)
        .map(|row| row.effect.id)
        .collect();
    // Merges and closes seen going out: one that's gone without a failure went through.
    let mut sending: std::collections::BTreeMap<String, (String, Option<u64>)> = std::collections::BTreeMap::new();
    cx.spawn(async move |_, cx| {
        while let Ok(commit) = changes.recv().await {
            if !commit.touches(Unsent::KIND) && !commit.touches(OverrideNote::KIND) {
                continue;
            }
            let hub = hub.clone();
            let found = cx
                .background_spawn(async move {
                    hub.read(|read| {
                        let mut notices = Vec::new();
                        for change in commit.changes {
                            match change.kind {
                                Unsent::KIND => {
                                    let row = read.unsent_effect(GITHUB, &change.id)?;
                                    notices.push(Read::Row(change.id, row));
                                }
                                OverrideNote::KIND => {
                                    if let Some(note) =
                                        read.get::<OverrideNote>(&change.id)?.filter(|note| note.connector == GITHUB)
                                    {
                                        let review = note
                                            .target
                                            .entity_id
                                            .parse::<ReviewId>()
                                            .ok()
                                            .and_then(|id| ar_tasks::data::review(read, id).ok().flatten());
                                        let key =
                                            review.as_ref().map_or_else(|| "a pull request".into(), CodeReview::key);
                                        notices.push(Read::Override(key));
                                    }
                                }
                                _ => {}
                            }
                        }
                        Ok(notices)
                    })
                })
                .await;
            let Ok(found) = found else { continue };
            let mut notices = Vec::new();
            for read in found {
                let (id, row) = match read {
                    Read::Override(key) => {
                        notices.push(Notice::Overridden(format!(
                            "A thread on {key} was changed on GitHub. Your change to it was overridden."
                        )));
                        continue;
                    }
                    Read::Row(id, row) => (id, row),
                };
                match row {
                    Some(row) if row.failed => {
                        let reason = row.error.as_deref().unwrap_or("it could not be sent");
                        let what = match row.effect.kind.as_str() {
                            github_edits::MERGE => "merge",
                            github_edits::CLOSE => "close",
                            github_edits::COMMENT => "post the comment on",
                            github_edits::REVIEW => "send the review of",
                            github_edits::REPLY => "post the reply on",
                            github_edits::RESOLVE => "resolve the thread on",
                            github_edits::UNRESOLVE => "reopen the thread on",
                            _ => "update",
                        };
                        let number = row.effect.payload["target"]["number"]
                            .as_u64()
                            .map_or_else(|| "a pull request".into(), |n| format!("#{n}"));
                        notices.push(Notice::Failed {
                            id: id.clone(),
                            text: format!("Couldn't {what} {number} on GitHub: {reason}"),
                        });
                    }
                    Some(row) => {
                        notices.push(Notice::ClearFailure(id.clone()));
                        if row.running {
                            sending
                                .insert(id, (row.effect.kind.clone(), row.effect.payload["target"]["number"].as_u64()));
                        }
                    }
                    None => {
                        notices.push(Notice::ClearFailure(id.clone()));
                        if let Some((kind, number)) = sending.remove(&id)
                            && let Some(text) = done_text(&kind, number)
                        {
                            notices.push(Notice::Done(text));
                        }
                    }
                }
            }
            cx.update(|cx| {
                for notice in notices {
                    match notice {
                        Notice::Failed { id, text } if told.insert(id.clone()) => {
                            let toast_id: SharedString = id.clone().into();
                            let retry_id: SharedString = format!("retry-github-toast-{id}").into();
                            let note = Notification::error(text)
                                .id1::<FailedNotice>(toast_id)
                                .action(move |_, _, _| retry_button(retry_id.clone(), id.clone()));
                            toast(note, cx);
                        }
                        Notice::Done(text) => toast(Notification::success(text), cx),
                        Notice::Overridden(text) => toast(Notification::warning(text), cx),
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
            });
        }
    })
}
