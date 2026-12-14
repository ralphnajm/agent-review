//! What one commit changed in one file, in Repos: the diff of a "repos.rs @
//! 1a2b3c4" tab, against the commit's first parent. It reads the commit's
//! diff from the content cache (`ar_store::git_content`) and, when it isn't
//! there, asks the git connector for it, as the review screen does: nothing
//! here runs git. The tab's header is the caller's; this is its body.

use std::path::PathBuf;

use gpui::{
    AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Styled as _, Subscription, Task, Window, div,
};
use gpui_component::diff::{DiffFile, DiffMode, DiffState};
use gpui_component::{ActiveTheme as _, WindowExt as _};

use crate::data::Live;
use crate::ui::{diff_view, places};
use ar_data::Entity as _;
use ar_store::git_content::{Content, ContentRequest, GitContentAction};
use ar_store::ui_state::ReviewLayout;

/// How far reading the diff got.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// Being read; the body stays empty until it is.
    Loading,
    Ready,
    /// The commit left this file's lines as they were (a mode change, say).
    Unchanged,
    Failed(String),
}

fn file_at_path<'a>(files: &'a [DiffFile], path: &str) -> Option<&'a DiffFile> {
    let find = |path: &str| files.iter().find(|file| file.path().as_str() == path);
    // Older history entries and saved commit tabs may still have Git's quotes.
    find(path).or_else(|| {
        if path.starts_with('"') && path.ends_with('"') { find(&ar_repo::diff::unquote_git_path(path)) } else { None }
    })
}

/// The diff open in a repo's diff tab.
pub struct RepoDiff {
    root: PathBuf,
    diff: Entity<DiffState>,
    content: Entity<Live<Vec<ContentRequest>>>,
    /// The commit and file shown, or being read.
    shown: Option<(String, String)>,
    status: Status,
    /// Whether the connector was asked for the commit's diff, and it hasn't come yet.
    waiting: bool,
    /// Takes the keys (Escape, to go back) as a diff opens.
    focus: FocusHandle,
    want_focus: bool,
    loading: Task<()>,
    _content: Subscription,
}

impl RepoDiff {
    pub fn new(root: PathBuf, cx: &mut Context<Self>) -> Self {
        let mode = match places::store().read(|state| state.review_layout) {
            ReviewLayout::Unified => DiffMode::Unified,
            ReviewLayout::Split => DiffMode::Split,
        };
        let diff = diff_view::state(mode, cx);
        let content = Live::new(&[ContentRequest::KIND], ar_store::git_content::all_requests, cx);
        // The diff it waits for came, or couldn't.
        let subscription = cx.observe(&content, |this, _, cx| {
            if this.waiting {
                this.load(cx);
            }
        });
        Self {
            root,
            diff,
            content,
            shown: None,
            status: Status::Loading,
            waiting: false,
            focus: cx.focus_handle(),
            want_focus: false,
            loading: Task::ready(()),
            _content: subscription,
        }
    }

    /// Shows what `commit` changed in `path`.
    pub fn show(&mut self, commit: &str, path: &str, cx: &mut Context<Self>) {
        let wanted = (commit.to_owned(), path.to_owned());
        if self.shown.as_ref() == Some(&wanted) {
            return;
        }
        self.shown = Some(wanted);
        self.want_focus = true;
        self.status = Status::Loading;
        self.waiting = false;
        self.diff.update(cx, |diff, cx| diff.set_files(Vec::new(), cx));
        self.load(cx);
        cx.notify();
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some((commit, path)) = self.shown.clone() else { return };
        let content = Content::Commit { commit };
        let cache = ar_store::git_content::cache_dir();
        let (wanted, name) = (content.clone(), path.clone());
        // Read and parsed off the UI thread.
        let read = cx.background_spawn(async move {
            let diff = ar_store::git_content::diff(&cache, &wanted)?;
            let files = DiffFile::parse(&diff.patch).unwrap_or_else(|err| {
                tracing::warn!("Couldn't read a commit's diff: {err}");
                Vec::new()
            });
            Some(file_at_path(&files, &name).cloned().into_iter().collect::<Vec<_>>())
        });
        let asked = self.content.read(cx).get().iter().find(|request| request.content == content).cloned();
        let root = self.root.clone();
        let at = (content.clone(), path);
        self.loading = cx.spawn(async move |this, cx| {
            let read = read.await;
            let _ = this.update(cx, |this, cx| {
                // Another commit or file was opened meanwhile.
                let current = this
                    .shown
                    .as_ref()
                    .is_some_and(|(commit, path)| Content::Commit { commit: commit.clone() } == at.0 && *path == at.1);
                if !current {
                    return;
                }
                let Some(files) = read else {
                    // Not in the cache: the git connector reads it, and it's shown then.
                    if !this.waiting {
                        this.waiting = true;
                        crate::data::apply(ar_data::Actor::App, GitContentAction::Ask { root, content }, cx);
                    } else if let Some(failed) = asked.and_then(|asked| asked.failed) {
                        this.waiting = false;
                        this.status = Status::Failed(failed);
                    }
                    cx.notify();
                    return;
                };
                this.waiting = false;
                this.status = if files.is_empty() { Status::Unchanged } else { Status::Ready };
                let files: Vec<DiffFile> = files.into_iter().map(diff_view::with_language).collect();
                this.diff.update(cx, |diff, cx| diff.set_files(files, cx));
                cx.notify();
            });
        });
    }
}

impl Render for RepoDiff {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.want_focus) && !window.has_focused_input(cx) {
            self.focus.focus(window, cx);
        }
        let theme = cx.theme();
        let note = match &self.status {
            Status::Loading | Status::Ready => None,
            Status::Unchanged => Some("This commit left the file's lines as they were".to_owned()),
            Status::Failed(error) => Some(format!("Couldn't read this commit: {error}")),
        };
        let body = div().id("repo-diff").track_focus(&self.focus).size_full().min_h_0();
        match note {
            Some(note) => {
                body.flex().items_center().justify_center().px_4().text_color(theme.muted_foreground).child(note)
            }
            None if self.status == Status::Ready => body.child(diff_view::view(&self.diff).size_full()),
            None => body,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_same_diff_for_raw_and_saved_quoted_paths() {
        let patch = r#"diff --git "a/caf\303\251 \"notes\".txt" "b/caf\303\251 \"notes\".txt"
--- "a/caf\303\251 \"notes\".txt"
+++ "b/caf\303\251 \"notes\".txt"
@@ -1 +1 @@
-before
+after
"#;
        let files = DiffFile::parse(patch).unwrap();
        let raw = r#"café "notes".txt"#;
        let quoted = r#""caf\303\251 \"notes\".txt""#;
        assert_eq!(file_at_path(&files, raw).unwrap().path().as_str(), raw);
        assert_eq!(file_at_path(&files, quoted).unwrap().path().as_str(), raw);
    }
}
