//! Code reviews and their local state:
//! the reviews (kept in step with the tasks by the workspace), the
//! versions of their files and which of those the operator marked reviewed,
//! and the comments being written on each before they're sent. The marks
//! and drafts live in the data layer (`ar_tasks::reviews`) and change
//! through review actions.
//!
//! The chats show a review as a card and its ticket shows it; it's read and
//! answered on its own screen (`ui::review`). An answer, a comment on its
//! conversation, a reply in one of its threads or resolving one goes back to
//! the workspace as a [`ReviewEvent`], which applies it to the tasks, from
//! where it reaches the agent. What the git connector read of each review's
//! work (`ar_tasks::review_git`) is here too, for the views.

use std::collections::{BTreeMap, HashMap};

use gpui::{Context, Entity, EventEmitter};

use crate::clock::now;
use crate::data::{self, Live};
use ar_data::{Actor, Entity as _};
use ar_store::reviewed::{Mark, Marks, project_key};
use ar_tasks::model::{LineComment, ReviewAnswer, ReviewFile, ReviewReply, ReviewRequest, Verdict};
use ar_tasks::review_git::{self, ReviewGit};
use ar_tasks::reviews::{ReviewAction, ReviewDraft, ReviewedMark};
use ar_tasks::{CodeReview, Party, ReviewId, ReviewOn, ReviewRef, TaskId, Tasks};

/// What the operator did on a review.
#[derive(Debug, Clone)]
pub enum ReviewEvent {
    /// Sent their comments, with a verdict or without.
    Answer { id: ReviewId, answer: ReviewAnswer },
    /// Said something in a thread, resolved it or opened it again.
    Comment { id: ReviewId, thread: u64, text: Option<String>, resolve: Option<bool> },
    /// Posted a single comment on a line, file or the conversation.
    Single { id: ReviewId, comment: LineComment },
    /// Asked someone else to review it too.
    AddReviewer { id: ReviewId, party: Party },
}

impl EventEmitter<ReviewEvent> for Reviews {}

/// What the operator wrote on a review and hasn't sent yet.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Draft {
    pub comments: Vec<LineComment>,
    /// The comment being edited at the end of the Overview.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub overall: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub replies: Vec<ReviewReply>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub summary: String,
}

impl Draft {
    pub fn written(&self) -> usize {
        self.comments.len() + self.replies.len()
    }
}

/// The current file compared with the last Viewed mark on this ticket (or
/// thread, for a review on none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewStatus {
    Unviewed,
    Viewed,
    Changed,
}

fn viewed_status<'a>(
    mut marks: impl DoubleEndedIterator<Item = &'a Mark>,
    blob: &str,
    on: &ReviewOn,
    on_of: impl Fn(ReviewRef) -> Option<ReviewOn>,
) -> ViewStatus {
    // A mark names its review as it was named then: by its id, or the task id it had.
    let latest =
        marks.rfind(|mark| mark.review.as_deref().and_then(|id| id.parse().ok()).and_then(&on_of).as_ref() == Some(on));
    match latest {
        Some(mark) if mark.reviewed && mark.blob == blob => ViewStatus::Viewed,
        Some(mark) if mark.reviewed => ViewStatus::Changed,
        _ => ViewStatus::Unviewed,
    }
}

/// Every review, and what the operator did with them.
pub struct Reviews {
    reviews: BTreeMap<ReviewId, CodeReview>,
    /// The reviews by the task ids they had when reviews were tasks.
    aliases: HashMap<TaskId, ReviewId>,
    /// Each project's marks, by its key ([`project_key`]), as the data layer has them.
    marks: HashMap<String, Marks>,
    /// Operator drafts, loaded from the data layer and saved by review actions.
    drafts: HashMap<ReviewId, Draft>,
    _marks: Entity<Live<Vec<ReviewedMark>>>,
    /// What the git connector read of each review's work, and which it's reading now.
    git: review_git::Book,
    _git: Entity<Live<review_git::Book>>,
}

impl Reviews {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let marks = Live::new(&[ReviewedMark::KIND], data::all::<ReviewedMark>, cx);
        let drafts = data::hub(cx).read(ar_tasks::reviews::drafts).unwrap_or_else(|err| {
            tracing::error!("Couldn't read review drafts: {err}");
            Vec::new()
        });
        cx.observe(&marks, |this: &mut Self, marks, cx| {
            this.marks = by_project(marks.read(cx).get());
            cx.notify();
        })
        .detach();
        let git = Live::new(review_git::KINDS, review_git::book, cx);
        cx.observe(&git, |this: &mut Self, git, cx| {
            this.git = git.read(cx).get().clone();
            cx.notify();
        })
        .detach();
        Self {
            reviews: BTreeMap::new(),
            aliases: HashMap::new(),
            marks: by_project(marks.read(cx).get()),
            drafts: by_review(&drafts),
            _marks: marks,
            git: git.read(cx).get().clone(),
            _git: git,
        }
    }

    /// What the git connector last read of review `id`'s work.
    pub fn git(&self, id: ReviewId) -> Option<&ReviewGit> {
        self.git.get(id)
    }

    /// Whether the git connector is reading (or pinning) review `id` now.
    pub fn is_updating(&self, id: ReviewId) -> bool {
        self.git.is_updating(id)
    }

    /// Takes the reviews from `tasks` again, after they changed.
    pub fn sync(&mut self, tasks: &Tasks, cx: &mut Context<Self>) {
        self.reviews = tasks.reviews().map(|review| (review.id, review.clone())).collect();
        self.aliases = self
            .reviews
            .values()
            .flat_map(|review| review.request.aliases.iter().map(move |alias| (*alias, review.id)))
            .collect();
        let closed: Vec<_> =
            self.drafts.keys().filter(|id| !self.reviews.get(id).is_some_and(CodeReview::is_open)).copied().collect();
        for id in closed {
            self.drafts.remove(&id);
            self.keep_draft(id, cx);
        }
        cx.notify();
    }

    pub fn get(&self, id: ReviewId) -> Option<&CodeReview> {
        self.reviews.get(&id)
    }

    /// The review `name` names: by its id, or a task id it had when reviews were tasks.
    pub fn named(&self, name: ReviewRef) -> Option<&CodeReview> {
        match name {
            ReviewRef::Id(id) => self.get(id),
            ReviewRef::Task(id) => self.get(*self.aliases.get(&id)?),
        }
    }

    pub fn request(&self, id: ReviewId) -> Option<&ReviewRequest> {
        Some(&self.get(id)?.request)
    }

    /// Whether review `id` still takes comments and an answer.
    pub fn is_open(&self, id: ReviewId) -> bool {
        self.get(id).is_some_and(|review| review.state().is_open())
    }

    /// Viewed status on this ticket: a mark made on a version of the file
    /// stands for that version through the review's updates.
    pub fn viewed_status(&self, id: ReviewId, path: &str, blob: Option<&str>) -> ViewStatus {
        let Some((review, blob)) = self.get(id).zip(blob) else { return ViewStatus::Unviewed };
        let Some(marks) = review.project.as_ref().and_then(|project| self.marks.get(&project_key(project))) else {
            return ViewStatus::Unviewed;
        };
        viewed_status(marks.history(path), blob, &review.on, |marked| {
            self.named(marked).map(|marked| marked.on.clone())
        })
    }

    /// The file versions recorded when this review was last requested.
    pub fn versions(&self, id: ReviewId) -> &[ReviewFile] {
        self.request(id).map_or(&[], ReviewRequest::changed_files)
    }

    /// The Viewed marks for the versions recorded in the request.
    pub fn progress(&self, id: ReviewId) -> (usize, usize) {
        let files = self.versions(id);
        let viewed = files
            .iter()
            .filter(|file| self.viewed_status(id, &file.path, Some(&file.blob)) == ViewStatus::Viewed)
            .count();
        (viewed, files.len())
    }

    /// Marks the given version of `path` viewed in review `id`, or takes the mark back.
    pub fn set_reviewed(&mut self, id: ReviewId, path: &str, blob: String, reviewed: bool, cx: &mut Context<Self>) {
        let Some(project) = self.get(id).and_then(|review| review.project.clone()) else { return };
        // Who: the operator as their project's git config names them (the profile connector read it).
        let by =
            crate::ui::avatar::operator(Some(&project), cx).map(|profile| profile.name).filter(|name| !name.is_empty());
        let mark = Mark { path: path.to_owned(), blob, reviewed, by, at: now(), review: Some(id.to_string()) };
        // Shown at once; the live query brings the same mark back once it's committed.
        self.marks.entry(project_key(&project)).or_default().push(mark.clone());
        data::apply(Actor::Operator, ReviewAction::Mark { project, mark }, cx);
        cx.notify();
    }

    /// The comments the operator wrote on open review `id` and hasn't sent,
    /// in the order written; a comment's index among them names it.
    pub fn written(&self, id: ReviewId) -> &[LineComment] {
        self.drafts.get(&id).map_or(&[], |draft| draft.comments.as_slice())
    }

    /// The comment written on open review `id` as a whole, not sent yet.
    pub fn overall(&self, id: ReviewId) -> &str {
        self.drafts.get(&id).map_or("", |draft| draft.overall.as_str())
    }

    /// How many comments and replies wait to be sent on review `id`.
    pub fn pending(&self, id: ReviewId) -> usize {
        self.drafts.get(&id).map_or(0, Draft::written)
    }

    pub fn reviewing(&self, id: ReviewId) -> bool {
        self.pending(id) > 0 || !self.summary(id).trim().is_empty()
    }

    pub fn add_comment(&mut self, id: ReviewId, comment: LineComment, cx: &mut Context<Self>) {
        if comment.text.trim().is_empty() {
            return;
        }
        self.drafts.entry(id).or_default().comments.push(comment);
        self.keep_draft(id, cx);
        cx.notify();
    }

    /// Changes the text of the comment written `index`th; an empty text removes it.
    pub fn edit_comment(&mut self, id: ReviewId, index: usize, text: &str, cx: &mut Context<Self>) {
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
    pub fn remove_comment(&mut self, id: ReviewId, index: usize, cx: &mut Context<Self>) {
        self.edit_comment(id, index, "", cx);
    }

    /// Keeps `text` as the comment on review `id` as a whole.
    pub fn set_overall(&mut self, id: ReviewId, text: &str, cx: &mut Context<Self>) {
        let draft = self.drafts.entry(id).or_default();
        if draft.overall == text {
            return;
        }
        text.clone_into(&mut draft.overall);
        self.keep_draft(id, cx);
        cx.notify();
    }

    pub fn summary(&self, id: ReviewId) -> &str {
        self.drafts.get(&id).map_or("", |draft| draft.summary.as_str())
    }

    pub fn set_summary(&mut self, id: ReviewId, text: &str, cx: &mut Context<Self>) {
        let draft = self.drafts.entry(id).or_default();
        if draft.summary != text {
            text.clone_into(&mut draft.summary);
            self.keep_draft(id, cx);
            cx.notify();
        }
    }

    pub fn replies(&self, id: ReviewId) -> &[ReviewReply] {
        self.drafts.get(&id).map_or(&[], |draft| draft.replies.as_slice())
    }

    pub fn remove_reply(&mut self, id: ReviewId, index: usize, cx: &mut Context<Self>) {
        if let Some(draft) = self.drafts.get_mut(&id)
            && index < draft.replies.len()
        {
            draft.replies.remove(index);
            self.keep_draft(id, cx);
            cx.notify();
        }
    }

    /// Saves drafts in the same order the operator edits and submits them.
    fn keep_draft(&self, id: ReviewId, cx: &mut Context<Self>) {
        let draft = self.drafts.get(&id).filter(|draft| **draft != Draft::default());
        let draft = draft.and_then(|draft| serde_json::to_value(draft).ok());
        if let Err(err) = data::hub(cx).apply(&Actor::Operator, &ReviewAction::Draft { review: id, draft }) {
            tracing::error!("Couldn't save the draft of review {id}: {err}");
        }
    }

    /// Submits the round. The workspace forgets the draft after it commits.
    pub fn answer(&self, id: ReviewId, verdict: Verdict, cx: &mut Context<Self>) {
        let mut draft = self.drafts.get(&id).cloned().unwrap_or_default();
        if !draft.overall.trim().is_empty() {
            draft.comments.push(LineComment::on(String::new(), None, draft.overall.trim().into(), None));
        }
        let comment = Some(draft.summary.trim().to_owned()).filter(|c| !c.is_empty());
        let answer = ReviewAnswer { verdict, comment, line_comments: draft.comments, replies: draft.replies };
        cx.emit(ReviewEvent::Answer { id, answer });
    }

    pub fn submitted(&mut self, id: ReviewId, cx: &mut Context<Self>) {
        self.drafts.remove(&id);
        cx.notify();
    }

    pub fn post_single(id: ReviewId, comment: LineComment, cx: &mut Context<Self>) {
        if !comment.text.trim().is_empty() {
            cx.emit(ReviewEvent::Single { id, comment });
        }
    }

    pub fn stage_overall(&mut self, id: ReviewId, cx: &mut Context<Self>) {
        let Some(draft) = self.drafts.get_mut(&id) else { return };
        let text = draft.overall.trim();
        if !text.is_empty() {
            draft.comments.push(LineComment::on(String::new(), None, text.to_owned(), None));
            draft.overall.clear();
            self.keep_draft(id, cx);
            cx.notify();
        }
    }

    /// Asks `party` to review `id` too.
    pub fn add_reviewer(id: ReviewId, party: Party, cx: &mut Context<Self>) {
        cx.emit(ReviewEvent::AddReviewer { id, party });
    }

    /// Says `text` in thread `thread` of review `id`, and resolves it or opens it again.
    pub fn reply(
        &mut self,
        id: ReviewId,
        thread: u64,
        text: Option<String>,
        resolve: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        let text = text.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty());
        if self.reviewing(id)
            && let Some(text) = text
        {
            self.drafts.entry(id).or_default().replies.push(ReviewReply {
                thread,
                text,
                resolve: resolve == Some(true),
            });
            self.keep_draft(id, cx);
            cx.notify();
        } else if text.is_some() || resolve.is_some() {
            cx.emit(ReviewEvent::Comment { id, thread, text, resolve });
        }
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
fn by_review(drafts: &[ReviewDraft]) -> HashMap<ReviewId, Draft> {
    drafts.iter().filter_map(|draft| Some((draft.review, serde_json::from_value(draft.draft.clone()).ok()?))).collect()
}

/// The id of the review a `request_review` call opened, from what it answered.
pub fn review_id(output: &str) -> Option<ReviewRef> {
    let rest = output.strip_prefix("Review ")?;
    rest.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewed_carries_over_by_blob_on_the_same_ticket_until_unmarked() {
        let path = "src/file.rs";
        let ticket = ReviewOn::Ticket { ticket: TaskId(1) };
        let status = |marks: &Marks, blob| {
            viewed_status(marks.history(path), blob, &ticket, |review| match review {
                // A mark from when reviews were tasks names the review by the task id it had.
                ReviewRef::Id(ReviewId(2)) | ReviewRef::Task(TaskId(3)) => Some(ticket.clone()),
                ReviewRef::Id(ReviewId(5)) => Some(ReviewOn::Ticket { ticket: TaskId(4) }),
                _ => None,
            })
        };
        let mark = |review: &str, blob: &str, reviewed| Mark {
            path: path.into(),
            blob: blob.into(),
            reviewed,
            by: None,
            at: 0,
            review: Some(review.to_owned()),
        };

        let mut marks = Marks::default();
        assert_eq!(status(&marks, "first"), ViewStatus::Unviewed);
        marks.push(mark("r2", "first", true));
        marks.push(mark("r5", "second", true));
        assert_eq!(status(&marks, "first"), ViewStatus::Viewed);
        assert_eq!(status(&marks, "second"), ViewStatus::Changed);
        marks.push(mark("t3", "second", true));
        assert_eq!(status(&marks, "second"), ViewStatus::Viewed);
        assert_eq!(status(&marks, "first"), ViewStatus::Changed);
        marks.push(mark("t3", "second", false));
        assert_eq!(status(&marks, "second"), ViewStatus::Unviewed);
        assert_eq!(status(&marks, "first"), ViewStatus::Unviewed);
    }

    fn comment(text: &str) -> LineComment {
        LineComment {
            path: "a.rs".into(),
            line: Some(3),
            end_line: Some(5),
            old_side: false,
            start_old_side: None,
            text: text.into(),
            code: None,
            from: None,
        }
    }

    #[test]
    fn pending_feedback_and_summary_are_kept_together() {
        use gpui::{AppContext as _, TestAppContext};
        use std::sync::Arc;

        let cx = TestAppContext::single();
        let hub = Arc::new(ar_data::Hub::in_memory().unwrap());
        let reviews = cx.update(|cx| {
            data::use_hub(hub.clone(), cx);
            cx.new(Reviews::new)
        });
        let id = ReviewId(1);
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let heard = sent.clone();
        cx.update(|cx| {
            cx.subscribe(&reviews, move |_, event: &ReviewEvent, _| {
                if let ReviewEvent::Answer { answer, .. } = event {
                    heard.lock().unwrap().push(answer.clone());
                }
            })
            .detach();
        });

        reviews.update(&mut cx.clone(), |reviews, cx| {
            reviews.add_comment(id, comment("Handle the empty list"), cx);
            reviews.set_overall(id, "Add a test.", cx);
            reviews.stage_overall(id, cx);
            reviews.reply(id, 3, Some("One more case.".into()), None, cx);
            reviews.set_summary(id, "Nearly there.", cx);
        });
        let stored = hub.read(ar_tasks::reviews::drafts).unwrap();
        let draft: Draft = serde_json::from_value(stored[0].draft.clone()).unwrap();
        assert_eq!(draft.written(), 3);
        assert_eq!(draft.overall, "");
        assert_eq!(draft.summary, "Nearly there.");

        reviews.update(&mut cx.clone(), |reviews, cx| reviews.answer(id, Verdict::Commented, cx));
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].verdict, Verdict::Commented);
        assert_eq!(sent[0].comment.as_deref(), Some("Nearly there."));
        assert_eq!(sent[0].line_comments.len(), 2);
        assert_eq!(sent[0].replies[0].thread, 3);
        // Draft deletion belongs to the commit that records the answer.
        assert_eq!(hub.read(ar_tasks::reviews::drafts).unwrap().len(), 1);
    }

    #[test]
    fn the_views_read_what_the_git_connector_stored() {
        use ar_repo::changes::ChangeKind;
        use ar_repo::files::FileChange;
        use ar_tasks::review_git::{ChangedPath, ReviewGitAction};
        use gpui::{AppContext as _, TestAppContext};
        use std::sync::Arc;

        let cx = TestAppContext::single();
        let hub = Arc::new(ar_data::Hub::in_memory().unwrap());
        let reviews = cx.update(|cx| {
            data::use_hub(hub.clone(), cx);
            cx.new(Reviews::new)
        });
        let id = ReviewId(2);
        let started = ar_repo::git::started_here();
        // Opening a review asks for a read: it shows as updating, and nothing waits on git.
        hub.apply(&Actor::App, &ReviewGitAction::Ask { review: id }).unwrap();
        cx.run_until_parked();
        reviews.read_with(&cx, |reviews, _| {
            assert!(reviews.is_updating(id));
            assert!(reviews.git(id).is_none());
        });
        // The connector stores what it read; the views take it from there.
        let mut git = ReviewGit::new(id, 1);
        let change = FileChange { path: "a.rs".into(), kind: ChangeKind::Modified, additions: 2, deletions: 1 };
        git.files = vec![ChangedPath { change, blob: "b".repeat(40) }];
        let connector = Actor::Connector { name: ar_store::git_data::CONNECTOR.into() };
        hub.apply(&connector, &ReviewGitAction::Read { git: Box::new(git), asked_at: i64::MAX }).unwrap();
        cx.run_until_parked();
        reviews.read_with(&cx, |reviews, _| {
            assert!(!reviews.is_updating(id));
            let read = reviews.git(id).unwrap();
            assert_eq!(read.changes()[0].additions, 2);
            assert_eq!(read.versions()["a.rs"], "b".repeat(40));
        });
        assert_eq!(ar_repo::git::started_here(), started, "the views start no git");
    }

    #[test]
    fn drafts_from_before_threads_still_read() {
        // What was resolved of carried-over comments is the threads' to say now.
        let draft: Draft = serde_json::from_str(r#"{"comments":[],"resolved":[1]}"#).unwrap();
        assert_eq!(draft, Draft::default());
        assert!(!serde_json::to_string(&Draft::default()).unwrap().contains("overall"));
    }

    #[test]
    fn reads_the_review_a_call_opened() {
        assert_eq!(review_id("Review r13 is open for the operator."), Some(ReviewRef::Id(ReviewId(13))));
        assert_eq!(review_id("Review r13 is updated on t4."), Some(ReviewRef::Id(ReviewId(13))));
        // As reviews that were tasks said it: their task id still names them.
        assert_eq!(review_id("Review t13 is updated on t4."), Some(ReviewRef::Task(TaskId(13))));
        assert_eq!(review_id("Something else"), None);
    }
}
