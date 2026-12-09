//! Code reviews and their local state:
//! the reviews (kept in step with the tasks by the workspace), the
//! versions of their files and which of those the operator marked reviewed,
//! and the comments being written on each before they're sent. The marks
//! and drafts live in the data layer (`ar_tasks::reviews`), followed here
//! through [`Live`] queries and changed through review actions.
//!
//! The chats show a review as a card and its ticket shows it; it's read and
//! answered on its own screen (`ui::review`). An answer, a comment on its
//! conversation, a reply in one of its threads or resolving one goes back to
//! the workspace as a [`ReviewEvent`], which applies it to the tasks, from
//! where it reaches the agent.

use std::collections::{BTreeMap, HashMap};

use gpui::{Context, Entity, EventEmitter};

use crate::clock::now;
use crate::data::{self, Live};
use ar_data::{Actor, Entity as _};
use ar_repo::pinned::Pinned;
use ar_store::reviewed::{Mark, Marks, project_key};
use ar_tasks::model::{LineComment, ReviewAnswer, ReviewCommit, ReviewFile, ReviewRequest, ReviewSnapshot, Verdict};
use ar_tasks::reviews::{ReviewAction, ReviewDraft, ReviewedMark};
use ar_tasks::{CodeReview, Party, ReviewId, ReviewOn, ReviewRef, TaskId, Tasks};

/// What a pinned branch shows, as a review keeps it.
pub(crate) fn snapshot(pinned: Pinned) -> ReviewSnapshot {
    ReviewSnapshot {
        base: pinned.base,
        head: pinned.head,
        branch: pinned.branch,
        base_branch: pinned.base_branch,
        files: pinned.files.into_iter().map(|(path, blob)| ReviewFile { path, blob }).collect(),
        commits: pinned
            .commits
            .into_iter()
            .map(|commit| ReviewCommit {
                id: commit.id,
                subject: commit.subject,
                time: commit.time,
                author: commit.author,
                email: commit.email,
            })
            .collect(),
        at: now(),
    }
}

/// What the operator did on a review.
#[derive(Debug, Clone)]
pub enum ReviewEvent {
    /// Sent their comments, with a verdict or without.
    Answer { id: ReviewId, answer: ReviewAnswer },
    /// Said something in a thread, resolved it or opened it again.
    Comment { id: ReviewId, thread: u64, text: Option<String>, resolve: Option<bool> },
    /// Commented on its conversation, at once.
    Say { id: ReviewId, text: String },
    /// Asked someone else to review it too.
    AddReviewer { id: ReviewId, party: Party },
}

impl EventEmitter<ReviewEvent> for Reviews {}

/// What the operator wrote on a review and hasn't sent yet.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Draft {
    pub comments: Vec<LineComment>,
    /// The comment on the review as a whole, written at the end of its
    /// Overview: the message any answer goes with.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub overall: String,
}

impl Draft {
    /// How many comments the operator wrote on its lines and files. What's
    /// said on the whole doesn't count: it goes with an approval as well.
    pub fn written(&self) -> usize {
        self.comments.len()
    }
}

/// As the button that requests changes with `written` comments says it.
pub fn request_changes_label(written: usize) -> String {
    if written == 0 { "Request changes".to_owned() } else { format!("Request changes · {written}") }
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
    /// The drafts as the data layer has them.
    stored_drafts: HashMap<ReviewId, Draft>,
    drafts: HashMap<ReviewId, Draft>,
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
            reviews: BTreeMap::new(),
            aliases: HashMap::new(),
            marks: by_project(marks.read(cx).get()),
            stored_drafts: by_review(drafts.read(cx).get()),
            drafts: HashMap::new(),
            _marks: marks,
            _drafts: drafts,
        }
    }

    /// Takes the reviews from `tasks` again, after they changed.
    pub fn sync(&mut self, tasks: &Tasks, cx: &mut Context<Self>) {
        self.reviews = tasks.reviews().map(|review| (review.id, review.clone())).collect();
        self.aliases = self
            .reviews
            .values()
            .flat_map(|review| review.request.aliases.iter().map(move |alias| (*alias, review.id)))
            .collect();
        // What was written on open reviews before, and nothing of closed ones.
        let closed: Vec<ReviewId> = self
            .drafts
            .keys()
            .chain(self.stored_drafts.keys())
            .filter(|id| !self.reviews.get(id).is_some_and(CodeReview::is_open))
            .copied()
            .collect();
        for id in closed {
            self.drafts.remove(&id);
            if self.stored_drafts.remove(&id).is_some() {
                self.keep_draft(id, cx);
            }
        }
        let open: Vec<ReviewId> =
            self.reviews.values().filter(|review| review.is_open()).map(|review| review.id).collect();
        for id in open {
            if !self.drafts.contains_key(&id)
                && let Some(draft) = self.stored_drafts.get(&id)
            {
                self.drafts.insert(id, draft.clone());
            }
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

    /// How many comments on lines and files wait to be sent on review `id`.
    pub fn pending(&self, id: ReviewId) -> usize {
        self.drafts.get(&id).map_or(0, Draft::written)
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

    /// Saves what was written on review `id`, or forgets it when there's nothing.
    fn keep_draft(&self, id: ReviewId, cx: &mut Context<Self>) {
        let draft = self.drafts.get(&id).filter(|draft| **draft != Draft::default());
        let draft = draft.and_then(|draft| serde_json::to_value(draft).ok());
        data::apply(Actor::Operator, ReviewAction::Draft { review: id, draft }, cx);
    }

    /// Sends what was written on open review `id` with `verdict`: its
    /// comments become threads, and what's said on the whole goes with them.
    pub fn answer(&mut self, id: ReviewId, verdict: Verdict, cx: &mut Context<Self>) {
        let draft = self.drafts.remove(&id).unwrap_or_default();
        // Sending forgets the draft with it.
        self.stored_drafts.remove(&id);
        let comment = Some(draft.overall.trim().to_owned()).filter(|c| !c.is_empty());
        let answer = ReviewAnswer { verdict, comment, line_comments: draft.comments };
        cx.emit(ReviewEvent::Answer { id, answer });
        cx.notify();
    }

    /// Posts what's written on the whole of review `id` as a comment on its
    /// conversation, at once and without an answer, as on a pull request's.
    pub fn post_overall(&mut self, id: ReviewId, cx: &mut Context<Self>) {
        let Some(draft) = self.drafts.get_mut(&id) else { return };
        let text = draft.overall.trim().to_owned();
        if text.is_empty() {
            return;
        }
        draft.overall.clear();
        self.keep_draft(id, cx);
        cx.emit(ReviewEvent::Say { id, text });
        cx.notify();
    }

    /// Asks `party` to review `id` too.
    pub fn add_reviewer(id: ReviewId, party: Party, cx: &mut Context<Self>) {
        cx.emit(ReviewEvent::AddReviewer { id, party });
    }

    /// Says `text` in thread `thread` of review `id`, and resolves it or opens it again.
    pub fn reply(id: ReviewId, thread: u64, text: Option<String>, resolve: Option<bool>, cx: &mut Context<Self>) {
        let text = text.map(|text| text.trim().to_owned()).filter(|text| !text.is_empty());
        if text.is_some() || resolve.is_some() {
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
    fn what_was_written_counts_towards_the_request_for_changes() {
        let mut draft = Draft::default();
        assert_eq!(draft.written(), 0);
        draft.comments.push(comment("Handle the empty list"));
        assert_eq!(request_changes_label(draft.written()), "Request changes · 1");
        // The comment on the whole doesn't: it goes with an approval too.
        draft.overall = "Close".into();
        assert_eq!(draft.written(), 1);
        assert_eq!(request_changes_label(0), "Request changes");
    }

    #[test]
    fn the_comment_on_the_whole_is_kept_and_posted_with_the_line_comments() {
        use std::sync::Arc;

        use gpui::{AppContext as _, TestAppContext};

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
        // Each change saves the whole draft, one after the other as they're typed.
        reviews.update(&mut cx.clone(), |reviews, cx| reviews.add_comment(id, comment("Handle the empty list"), cx));
        cx.run_until_parked();
        reviews.update(&mut cx.clone(), |reviews, cx| reviews.set_overall(id, "Nearly there.", cx));
        cx.run_until_parked();
        // The draft is kept in the data layer, for the next time the review opens.
        let stored = reviews.read_with(&cx, |reviews, _| reviews.stored_drafts.get(&id).cloned()).unwrap();
        assert_eq!((stored.overall.as_str(), stored.comments.len()), ("Nearly there.", 1));
        // Only the line comment waits for a request for changes.
        assert_eq!(reviews.read_with(&cx, |reviews, _| reviews.pending(id)), 1);

        reviews.update(&mut cx.clone(), |reviews, cx| reviews.answer(id, Verdict::Commented, cx));
        cx.run_until_parked();
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].verdict, Verdict::Commented);
        assert_eq!(sent[0].comment.as_deref(), Some("Nearly there."));
        assert_eq!(sent[0].line_comments.len(), 1);
        // Posted, nothing is left to send.
        assert_eq!(
            reviews.read_with(&cx, |reviews, _| (reviews.overall(id).to_owned(), reviews.pending(id))),
            (String::new(), 0)
        );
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
