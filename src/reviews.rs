//! The reviews agents ask the operator for, as the app keeps them at hand:
//! the review tasks (kept in step with the tasks by the workspace), the
//! versions of their files and which of those the operator marked reviewed,
//! and the comments being written on each before it's answered. The marks
//! and drafts live in the data layer (`ar_tasks::reviews`), followed here
//! through [`Live`] queries and changed through review actions.
//!
//! The chats show a review as a card and in the file viewer; answering one
//! goes back to the workspace as a [`ReviewEvent`], which applies it to the
//! tasks, from where the answer reaches the agent.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gpui::{Context, Entity, EventEmitter};

use crate::clock::now;
use crate::data::{self, Live};
use ar_data::{Actor, Entity as _};
use ar_repo::files::{self, Contents};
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
}

/// A version of a file the review can be compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Baseline {
    /// "Since t12", "Since reviewed".
    pub label: String,
    pub blob: String,
}

/// How a file of a review compares with the review it follows up on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SincePrevious {
    New,
    Changed,
    Unchanged,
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

    /// The text of version `blob`, if it was kept.
    pub fn contents(&self, blob: &str) -> Option<String> {
        self.store.contents(blob).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The operator's mark on the version of `path` now in `folder`, if
    /// they reviewed that version, in any review of `project`.
    pub fn reviewed(&self, project: &Path, folder: &Path, path: &str) -> Option<&Mark> {
        let blob = self.version(folder, path)?;
        self.marks.get(&project_key(project))?.reviewed(path, &blob)
    }

    /// How many of review `id`'s files the operator reviewed as they are
    /// now in `folder`, and how many it has.
    pub fn progress(&self, id: TaskId, folder: &Path) -> (usize, usize) {
        let (Some(task), Some(request)) = (self.get(id), self.request(id)) else { return (0, 0) };
        let Some(project) = &task.project else { return (0, 0) };
        let files = request.files();
        let reviewed = files.iter().filter(|path| self.reviewed(project, folder, path).is_some()).count();
        (reviewed, files.len())
    }

    /// Marks the version of `path` now in `folder` reviewed in review `id`, or takes the mark back.
    pub fn set_reviewed(&mut self, id: TaskId, folder: &Path, path: &str, reviewed: bool, cx: &mut Context<Self>) {
        let Some(project) = self.get(id).and_then(|task| task.project.clone()) else { return };
        let Some(blob) = self.keep_version(folder, path) else { return };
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

    /// How `path` in review `id` compares with the review it follows up on.
    pub fn since_previous(&self, id: TaskId, path: &str) -> Option<SincePrevious> {
        let before = self.request(self.previous(id)?.id)?;
        let now = self.request(id)?.version(path);
        if !before.files().contains(&path) {
            return Some(SincePrevious::New);
        }
        Some(if before.version(path) == now { SincePrevious::Unchanged } else { SincePrevious::Changed })
    }

    /// The versions of `path` that review `id`'s file, as it is now in
    /// `folder`, can be compared with: the one in the review it follows up
    /// on, and the one the operator last reviewed, when they differ from it
    /// and were kept.
    pub fn baselines(&self, id: TaskId, folder: &Path, path: &str) -> Vec<Baseline> {
        let Some(task) = self.get(id) else { return Vec::new() };
        let current = self.version(folder, path);
        let mut baselines: Vec<Baseline> = Vec::new();
        if let Some(previous) = self.previous(id)
            && let Some(blob) = self.request(previous.id).and_then(|request| request.version(path))
        {
            baselines.push(Baseline { label: format!("Since {}", previous.id), blob: blob.to_owned() });
        }
        if let Some(mark) =
            task.project.as_ref().and_then(|p| self.marks.get(&project_key(p))).and_then(|m| m.last_reviewed(path))
        {
            baselines.push(Baseline { label: "Since reviewed".to_owned(), blob: mark.blob.clone() });
        }
        let mut seen = Vec::new();
        baselines.retain(|baseline| {
            let keep = Some(&baseline.blob) != current.as_ref()
                && !seen.contains(&baseline.blob)
                && self.store.contents(&baseline.blob).is_some();
            seen.push(baseline.blob.clone());
            keep
        });
        baselines
    }

    /// The comments on `path` so far: carried over and not resolved, then new.
    pub fn comments_on(&self, id: TaskId, path: &str) -> Vec<LineComment> {
        self.open_comments(id).into_iter().filter(|comment| comment.path == path).collect()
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

    /// Removes `comment`: a new one is dropped, a carried-over one resolved.
    pub fn remove_comment(&mut self, id: TaskId, comment: &LineComment, cx: &mut Context<Self>) {
        let carried = self.request(id).map_or_default(|request| request.carried.clone());
        let draft = self.drafts.entry(id).or_default();
        if let Some(index) = draft.comments.iter().position(|c| c == comment) {
            draft.comments.remove(index);
        } else if let Some(index) =
            carried.iter().enumerate().position(|(i, c)| c == comment && !draft.resolved.contains(&i))
        {
            draft.resolved.push(index);
        }
        self.keep_draft(id, cx);
        cx.notify();
    }

    /// Saves what was written on review `id`, or forgets it when there's nothing.
    fn keep_draft(&self, id: TaskId, cx: &mut Context<Self>) {
        let draft = self.drafts.get(&id).filter(|draft| **draft != Draft::default());
        let draft = draft.and_then(|draft| serde_json::to_value(draft).ok());
        data::apply(Actor::Operator, ReviewAction::Draft { review: id, draft }, cx);
    }

    /// Answers review `id`: approved, or changes requested with the open
    /// comments and `comment` on the whole.
    pub fn answer(&mut self, id: TaskId, approve: bool, comment: Option<String>, cx: &mut Context<Self>) {
        let line_comments = if approve { Vec::new() } else { self.open_comments(id) };
        let verdict = if approve { Verdict::Approved } else { Verdict::ChangesRequested };
        let comment = comment.map(|c| c.trim().to_owned()).filter(|c| !c.is_empty());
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

/// The text of `path` in `folder`, when it's text.
pub fn text_of(folder: &Path, path: &str) -> Option<String> {
    match files::read(folder, path) {
        Ok(Contents::Text(text)) => Some(text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_review_a_call_opened() {
        assert_eq!(review_id("Review t13 is open for the operator."), Some(TaskId(13)));
        assert_eq!(review_id("Something else"), None);
    }
}
