//! The reviews agents ask the operator for, as the app keeps them at hand:
//! the review tasks (kept in step with the tasks by the workspace), the
//! versions of their files and which of those the operator marked reviewed,
//! and the comments being written on each before it's answered. The marks
//! and drafts live in the data layer (`ar_tasks::reviews`), followed here
//! through [`Live`] queries and changed through review actions.
//!
//! The chats show a review as a card and its ticket lists it; it's read and
//! answered on its own screen (`ui::review`). Answering one goes back to the
//! workspace as a [`ReviewEvent`], which applies it to the tasks, from where
//! the answer reaches the agent.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gpui::{Context, Entity, EventEmitter};

use crate::clock::now;
use crate::data::{self, Live};
use ar_data::{Actor, Entity as _};
use ar_repo::files;
use ar_repo::hash;
use ar_store::reviewed::{Mark, Marks, ReviewedStore, project_key};
use ar_store::settings;
use ar_tasks::model::{LineComment, ReviewAnswer, ReviewRequest, Verdict};
use ar_tasks::reviews::{ReviewAction, ReviewDraft, ReviewedMark};
use ar_tasks::{Task, TaskId, TaskKind, Tasks};

/// The operator answered a review.
#[derive(Debug, Clone)]
pub struct ReviewEvent {
    pub id: TaskId,
    pub answer: ReviewAnswer,
}

impl EventEmitter<ReviewEvent> for Reviews {}

/// What the operator wrote on a review so far, kept until it's answered.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Draft {
    pub comments: Vec<LineComment>,
    /// The carried-over comments the operator resolved, by index.
    pub resolved: Vec<usize>,
    /// The comment on the review as a whole.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub overall: String,
}

impl Draft {
    /// How many comments the operator wrote on it: on lines, on files, and on the whole.
    pub fn written(&self) -> usize {
        self.comments.len() + usize::from(!self.overall.trim().is_empty())
    }
}

/// The one answer a review offers, as its button says it: approve while the
/// operator wrote nothing on it, else request changes with what they wrote.
/// Comments still open from earlier rounds don't count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Approve,
    /// With this many comments.
    RequestChanges(usize),
}

impl Answer {
    pub fn for_written(written: usize) -> Self {
        if written == 0 { Self::Approve } else { Self::RequestChanges(written) }
    }

    pub fn label(self) -> String {
        match self {
            Self::Approve => "Approve".to_owned(),
            Self::RequestChanges(count) => format!("Request changes · {count}"),
        }
    }
}

/// The current file compared with the last Viewed mark on this ticket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewStatus {
    Unviewed,
    Viewed,
    Changed,
}

/// A deleted file has no blob in the worktree.
pub const DELETED_VERSION: &str = "deleted";

fn viewed_status<'a>(
    mut marks: impl DoubleEndedIterator<Item = &'a Mark>,
    blob: &str,
    ticket: TaskId,
    ticket_of: impl Fn(TaskId) -> Option<TaskId>,
) -> ViewStatus {
    let latest =
        marks.rfind(|mark| mark.review.as_deref().and_then(|id| id.parse().ok()).and_then(&ticket_of) == Some(ticket));
    match latest {
        Some(mark) if mark.reviewed && mark.blob == blob => ViewStatus::Viewed,
        Some(mark) if mark.reviewed => ViewStatus::Changed,
        _ => ViewStatus::Unviewed,
    }
}

/// A file's blob id as last read, with when it was changed and its size then.
type Version = (SystemTime, u64, Option<String>);

/// Every review, and what the operator did with them.
pub struct Reviews {
    tasks: BTreeMap<TaskId, Task>,
    /// Where the versions' contents are kept.
    store: ReviewedStore,
    /// Each project's marks, by its key ([`project_key`]), as the data layer has them.
    marks: HashMap<String, Marks>,
    /// The drafts as the data layer has them.
    stored_drafts: HashMap<TaskId, Draft>,
    /// The blob id of each file as last read, with the time it was changed
    /// and its size then, so it's read again only when it changed.
    versions: RefCell<HashMap<PathBuf, Version>>,
    drafts: HashMap<TaskId, Draft>,
    /// The live queries the marks and drafts come from, kept running.
    _marks: Entity<Live<Vec<ReviewedMark>>>,
    _drafts: Entity<Live<Vec<ReviewDraft>>>,
}

impl Reviews {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let marks = Live::new(&[ReviewedMark::KIND], data::all::<ReviewedMark>, cx);
        let drafts = Live::new(&[ReviewDraft::KIND], data::all::<ReviewDraft>, cx);
        cx.observe(&marks, |this: &mut Self, marks, cx| {
            this.marks = by_project(marks.read(cx).get());
            cx.notify();
        })
        .detach();
        cx.observe(&drafts, |this: &mut Self, drafts, cx| {
            this.stored_drafts = by_review(drafts.read(cx).get());
        })
        .detach();
        Self {
            tasks: BTreeMap::new(),
            store: ReviewedStore::new(settings::reviewed_dir()),
            marks: by_project(marks.read(cx).get()),
            stored_drafts: by_review(drafts.read(cx).get()),
            versions: RefCell::new(HashMap::new()),
            drafts: HashMap::new(),
            _marks: marks,
            _drafts: drafts,
        }
    }

    /// Takes the reviews from `tasks` again, after they changed.
    pub fn sync(&mut self, tasks: &Tasks, cx: &mut Context<Self>) {
        self.tasks =
            tasks.all().filter(|task| matches!(task.kind, TaskKind::Review(_))).map(|t| (t.id, t.clone())).collect();
        // What was written on open reviews before, and nothing of closed ones.
        let closed: Vec<TaskId> = self
            .drafts
            .keys()
            .chain(self.stored_drafts.keys())
            .filter(|id| !self.tasks.get(id).is_some_and(Task::is_open))
            .copied()
            .collect();
        for id in closed {
            self.drafts.remove(&id);
            if self.stored_drafts.remove(&id).is_some() {
                self.keep_draft(id, cx);
            }
        }
        let open: Vec<TaskId> = self.tasks.values().filter(|task| task.is_open()).map(|task| task.id).collect();
        for id in open {
            if !self.drafts.contains_key(&id)
                && let Some(draft) = self.stored_drafts.get(&id)
            {
                self.drafts.insert(id, draft.clone());
            }
        }
        cx.notify();
    }

    pub fn get(&self, id: TaskId) -> Option<&Task> {
        self.tasks.get(&id)
    }

    pub fn request(&self, id: TaskId) -> Option<&ReviewRequest> {
        match &self.tasks.get(&id)?.kind {
            TaskKind::Review(request) => Some(request),
            TaskKind::Work => None,
        }
    }

    /// The git blob id of `path` in `folder` as it is now; `None` when it
    /// isn't there or can't be read.
    pub fn version(&self, folder: &Path, path: &str) -> Option<String> {
        let full = files::resolve(folder, path).ok()?;
        let meta = std::fs::metadata(&full).ok().filter(std::fs::Metadata::is_file)?;
        let stamp = (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len());
        if let Some((modified, len, blob)) = self.versions.borrow().get(&full)
            && (*modified, *len) == stamp
        {
            return blob.clone();
        }
        let blob = std::fs::read(&full).ok().map(|bytes| hash::git_blob(&bytes));
        self.versions.borrow_mut().insert(full, (stamp.0, stamp.1, blob.clone()));
        blob
    }

    /// Keeps the contents of `path` in `folder` as they are now, to compare
    /// later versions with; its blob id.
    pub fn keep_version(&self, folder: &Path, path: &str) -> Option<String> {
        let bytes = std::fs::read(files::resolve(folder, path).ok()?).ok()?;
        match self.store.keep(&bytes) {
            Ok(blob) => Some(blob),
            Err(err) => {
                tracing::warn!("Couldn't keep the version of {path} under review: {err}");
                None
            }
        }
    }

    /// Viewed status on this ticket, which can span several review rounds.
    pub fn viewed_status(&self, id: TaskId, path: &str, blob: Option<&str>) -> ViewStatus {
        let Some((review, blob)) = self.get(id).zip(blob) else { return ViewStatus::Unviewed };
        let Some(marks) = review.project.as_ref().and_then(|project| self.marks.get(&project_key(project))) else {
            return ViewStatus::Unviewed;
        };
        viewed_status(marks.history(path), blob, review.parent.unwrap_or(id), |round| {
            self.get(round).map(|round| round.parent.unwrap_or(round.id))
        })
    }

    /// How many of review `id`'s own files the operator reviewed as they
    /// are now in `folder`, and how many it has.
    pub fn progress(&self, id: TaskId, folder: &Path) -> (usize, usize) {
        let files = self.request(id).map_or_default(ReviewRequest::files);
        let viewed = files
            .iter()
            .filter(|path| {
                let blob = self.version(folder, path);
                self.viewed_status(id, path, blob.as_deref()) == ViewStatus::Viewed
            })
            .count();
        (viewed, files.len())
    }

    /// Marks the given version of `path` viewed in review `id`, or takes the mark back.
    pub fn set_reviewed(&mut self, id: TaskId, path: &str, blob: String, reviewed: bool, cx: &mut Context<Self>) {
        let Some(project) = self.get(id).and_then(|task| task.project.clone()) else { return };
        // Who: the operator as their project's git config names them (the profile connector read it).
        let by =
            crate::ui::avatar::operator(Some(&project), cx).map(|profile| profile.name).filter(|name| !name.is_empty());
        let mark = Mark { path: path.to_owned(), blob, reviewed, by, at: now(), review: Some(id.to_string()) };
        // Shown at once; the live query brings the same mark back once it's committed.
        self.marks.entry(project_key(&project)).or_default().push(mark.clone());
        data::apply(Actor::Operator, ReviewAction::Mark { project, mark }, cx);
        cx.notify();
    }

    /// The review `id` follows up on, if it does.
    pub fn previous(&self, id: TaskId) -> Option<&Task> {
        self.request(id)?.previous.and_then(|previous| self.get(previous))
    }

    /// The comments the operator wrote on open review `id` so far, in the
    /// order written; a comment's index among them names it.
    pub fn written(&self, id: TaskId) -> &[LineComment] {
        self.drafts.get(&id).map_or(&[], |draft| draft.comments.as_slice())
    }

    /// The comments carried over from the reviews before `id`, by index, with
    /// whether the operator resolved each.
    pub fn carried(&self, id: TaskId) -> Vec<(usize, &LineComment, bool)> {
        let Some(request) = self.request(id) else { return Vec::new() };
        let draft = self.drafts.get(&id);
        let resolved = |index: usize| draft.is_some_and(|draft| draft.resolved.contains(&index));
        request.carried.iter().enumerate().map(|(index, comment)| (index, comment, resolved(index))).collect()
    }

    /// The comment written on open review `id` as a whole, so far.
    pub fn overall(&self, id: TaskId) -> &str {
        self.drafts.get(&id).map_or("", |draft| draft.overall.as_str())
    }

    /// What answering open review `id` now would do: approve it, or request
    /// changes with the comments written on it.
    pub fn answer_for(&self, id: TaskId) -> Answer {
        Answer::for_written(self.drafts.get(&id).map_or(0, Draft::written))
    }

    /// Every comment the answer would carry: the carried-over ones not
    /// resolved, then the new ones.
    pub fn open_comments(&self, id: TaskId) -> Vec<LineComment> {
        let Some(request) = self.request(id) else { return Vec::new() };
        let draft = self.drafts.get(&id);
        let resolved = |index: usize| draft.is_some_and(|draft| draft.resolved.contains(&index));
        let mut comments: Vec<LineComment> = match &request.answer {
            Some(answer) => return answer.line_comments.clone(),
            None => request.carried.iter().enumerate().filter(|(i, _)| !resolved(*i)).map(|(_, c)| c.clone()).collect(),
        };
        comments.extend(draft.map_or_default(|draft| draft.comments.clone()));
        comments
    }

    pub fn add_comment(&mut self, id: TaskId, comment: LineComment, cx: &mut Context<Self>) {
        if comment.text.trim().is_empty() {
            return;
        }
        self.drafts.entry(id).or_default().comments.push(comment);
        self.keep_draft(id, cx);
        cx.notify();
    }

    /// Changes the text of the comment written `index`th; an empty text removes it.
    pub fn edit_comment(&mut self, id: TaskId, index: usize, text: &str, cx: &mut Context<Self>) {
        let Some(draft) = self.drafts.get_mut(&id) else { return };
        if text.trim().is_empty() {
            if index < draft.comments.len() {
                draft.comments.remove(index);
            }
        } else if let Some(comment) = draft.comments.get_mut(index) {
            text.trim().clone_into(&mut comment.text);
        }
        self.keep_draft(id, cx);
        cx.notify();
    }

    /// Removes the comment written `index`th.
    pub fn remove_comment(&mut self, id: TaskId, index: usize, cx: &mut Context<Self>) {
        self.edit_comment(id, index, "", cx);
    }

    /// Resolves the carried-over comment `index`, or opens it again.
    pub fn set_resolved(&mut self, id: TaskId, index: usize, resolved: bool, cx: &mut Context<Self>) {
        let draft = self.drafts.entry(id).or_default();
        draft.resolved.retain(|at| *at != index);
        if resolved {
            draft.resolved.push(index);
        }
        self.keep_draft(id, cx);
        cx.notify();
    }

    /// Keeps `text` as the comment on review `id` as a whole.
    pub fn set_overall(&mut self, id: TaskId, text: &str, cx: &mut Context<Self>) {
        let draft = self.drafts.entry(id).or_default();
        if draft.overall == text {
            return;
        }
        text.clone_into(&mut draft.overall);
        self.keep_draft(id, cx);
        cx.notify();
    }

    /// Saves what was written on review `id`, or forgets it when there's nothing.
    fn keep_draft(&self, id: TaskId, cx: &mut Context<Self>) {
        let draft = self.drafts.get(&id).filter(|draft| **draft != Draft::default());
        let draft = draft.and_then(|draft| serde_json::to_value(draft).ok());
        data::apply(Actor::Operator, ReviewAction::Draft { review: id, draft }, cx);
    }

    /// Answers open review `id` as [`Self::answer_for`] says: approved, or
    /// changes requested with the open comments and the one on the whole.
    pub fn answer(&mut self, id: TaskId, cx: &mut Context<Self>) {
        let approve = self.answer_for(id) == Answer::Approve;
        let line_comments = if approve { Vec::new() } else { self.open_comments(id) };
        let verdict = if approve { Verdict::Approved } else { Verdict::ChangesRequested };
        let comment = Some(self.overall(id).trim().to_owned()).filter(|c| !c.is_empty());
        // Answering forgets the draft with it.
        self.drafts.remove(&id);
        self.stored_drafts.remove(&id);
        cx.emit(ReviewEvent { id, answer: ReviewAnswer { verdict, comment, line_comments } });
    }
}

/// Every project's marks, by its key, in the order they were made.
fn by_project(marks: &[ReviewedMark]) -> HashMap<String, Marks> {
    let mut projects: HashMap<String, Vec<&ReviewedMark>> = HashMap::new();
    for mark in marks {
        projects.entry(mark.project_key.clone()).or_default().push(mark);
    }
    projects
        .into_iter()
        .map(|(key, mut marks)| {
            marks.sort_by_key(|mark| mark.n);
            (key, marks.into_iter().map(|mark| mark.mark.clone()).collect())
        })
        .collect()
}

/// The drafts that read as drafts, by review.
fn by_review(drafts: &[ReviewDraft]) -> HashMap<TaskId, Draft> {
    drafts.iter().filter_map(|draft| Some((draft.review, serde_json::from_value(draft.draft.clone()).ok()?))).collect()
}

/// The id of the review a `request_review` call opened, from what it answered.
pub fn review_id(output: &str) -> Option<TaskId> {
    let rest = output.strip_prefix("Review ")?;
    rest.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewed_carries_over_by_blob_on_the_same_ticket_until_unmarked() {
        let path = "src/file.rs";
        let ticket = TaskId(1);
        let status = |marks: &Marks, blob| {
            viewed_status(marks.history(path), blob, ticket, |round| match round {
                TaskId(2 | 3) => Some(ticket),
                TaskId(5) => Some(TaskId(4)),
                _ => None,
            })
        };
        let mark = |review: TaskId, blob: &str, reviewed| Mark {
            path: path.into(),
            blob: blob.into(),
            reviewed,
            by: None,
            at: 0,
            review: Some(review.to_string()),
        };

        let mut marks = Marks::default();
        assert_eq!(status(&marks, "first"), ViewStatus::Unviewed);
        marks.push(mark(TaskId(2), "first", true));
        marks.push(mark(TaskId(5), "second", true));
        assert_eq!(status(&marks, "first"), ViewStatus::Viewed);
        assert_eq!(status(&marks, "second"), ViewStatus::Changed);
        marks.push(mark(TaskId(3), "second", true));
        assert_eq!(status(&marks, "second"), ViewStatus::Viewed);
        assert_eq!(status(&marks, "first"), ViewStatus::Changed);
        marks.push(mark(TaskId(3), "second", false));
        assert_eq!(status(&marks, "second"), ViewStatus::Unviewed);
        assert_eq!(status(&marks, "first"), ViewStatus::Unviewed);
    }

    fn comment(text: &str) -> LineComment {
        LineComment {
            path: "a.rs".into(),
            line: Some(3),
            end_line: Some(5),
            old_side: false,
            text: text.into(),
            from: None,
        }
    }

    #[test]
    fn the_answer_turns_into_a_request_for_changes_with_each_comment_written() {
        let mut draft = Draft::default();
        assert_eq!(Answer::for_written(draft.written()), Answer::Approve);
        assert_eq!(Answer::Approve.label(), "Approve");
        draft.comments.push(comment("Handle the empty list"));
        assert_eq!(Answer::for_written(draft.written()), Answer::RequestChanges(1));
        assert_eq!(Answer::RequestChanges(1).label(), "Request changes · 1");
        // The comment on the whole counts too, once it says something.
        draft.overall = "  ".into();
        assert_eq!(draft.written(), 1);
        draft.overall = "Close".into();
        assert_eq!(Answer::for_written(draft.written()), Answer::RequestChanges(2));
        // Comments from earlier rounds, resolved or not, don't count.
        draft.resolved.push(0);
        assert_eq!(draft.written(), 2);
        draft.comments.clear();
        draft.overall.clear();
        assert_eq!(Answer::for_written(draft.written()), Answer::Approve);
    }

    #[test]
    fn drafts_from_before_the_overall_comment_still_read() {
        let draft: Draft = serde_json::from_str(r#"{"comments":[],"resolved":[1]}"#).unwrap();
        assert_eq!((draft.overall.as_str(), draft.resolved.as_slice()), ("", &[1][..]));
        assert!(!serde_json::to_string(&Draft::default()).unwrap().contains("overall"));
    }

    #[test]
    fn reads_the_review_a_call_opened() {
        assert_eq!(review_id("Review t13 is open for the operator."), Some(TaskId(13)));
        assert_eq!(review_id("Something else"), None);
    }
}
