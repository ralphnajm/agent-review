//! Confirms before initializing a Git repo in a folder the user opens.

use std::path::PathBuf;

use ar_repo::git::Repo;
use gpui::{AppContext as _, AsyncWindowContext, SharedString};
use gpui_component::{WindowExt as _, notification::Notification};

use super::icons::{IconName, icon};
use super::sizes::IconSize;

pub(super) enum Ready {
    Existing,
    Initialized,
}

/// Checks the folder and offers to initialize it if needed.
pub(super) async fn ensure_repo(path: PathBuf, cx: &mut AsyncWindowContext) -> Option<Ready> {
    let check = path.clone();
    if cx.background_spawn(async move { Repo::discover(&check).is_ok() }).await {
        return Some(Ready::Existing);
    }

    let (answer, received) = async_channel::bounded(1);
    let detail = SharedString::from(format!("Run git init in {}?", path.display()));
    if cx
        .update(|window, cx| {
            window.open_alert_dialog(cx, move |dialog, _, _| {
                let yes = answer.clone();
                let closed = answer.clone();
                dialog
                    .confirm()
                    .title("Initialize Git repo?")
                    .icon(icon(IconName::GitBranch, IconSize::Md))
                    .description(detail.clone())
                    .ok_text("Initialize")
                    .on_ok(move |_, _, _| {
                        let _ = yes.try_send(true);
                        true
                    })
                    .on_close(move |_, _, _| {
                        let _ = closed.try_send(false);
                    })
            });
        })
        .is_err()
        || received.recv().await != Ok(true)
    {
        return None;
    }

    match cx.background_spawn(async move { Repo::init(&path) }).await {
        Ok(_) => Some(Ready::Initialized),
        Err(err) => {
            tracing::warn!("Could not initialize Git repo: {err:#}");
            let _ = cx.update(|window, cx| {
                window.push_notification(Notification::error(format!("Could not initialize Git repo. {err:#}")), cx);
            });
            None
        }
    }
}
