//! What the operator does with reviews, in the data layer: the versions of
//! files they marked reviewed (one entity per mark, by project, kept for
//! good) and the comments written on an open review and not sent yet (one
//! entity per review). Answering a review is a task change that also
//! forgets its draft, in one [`ReviewAction`].

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ar_data::import::{ImportFailed, ImportProblem};
use ar_data::usage::Imported;
use ar_data::{Action, Actor, Entity, Error, Hub, Reader, Refused, Tx};
use ar_store::reviewed::{Mark, Marks, ReviewedStore, project_key};

use crate::data::invalid;
use crate::model::ReviewAnswer;
use crate::permissions::Role;
use crate::review::ReviewId;
use crate::tasks::{Applied, Op, Tasks};

/// What marks the reviews imported.
pub const DOMAIN: &str = "reviews";

/// One mark on a version of a project's file, numbered in the project's order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedMark {
    /// The repo folder, as [`project_key`] keys it.
    pub repo_key: String,
    pub n: u64,
    #[serde(flatten)]
    pub mark: Mark,
}

impl Entity for ReviewedMark {
    const KIND: &'static str = "reviewed_mark";
    fn id(&self) -> String {
        format!("{}.{:08}", self.repo_key, self.n)
    }
}

/// What the operator wrote on an open review and hasn't sent, as the app keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewDraft {
    pub review: ReviewId,
    pub draft: Value,
}

/// A draft as the reviewed folder kept it, by the id its review had as a
/// task; the migration that makes reviews entities files it under the review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ImportedDraft {
    review: String,
    draft: Value,
}

impl Entity for ImportedDraft {
    const KIND: &'static str = ReviewDraft::KIND;
    fn id(&self) -> String {
        self.review.clone()
    }
}

impl Entity for ReviewDraft {
    const KIND: &'static str = "review_draft";
    fn id(&self) -> String {
        self.review.key()
    }
}

/// The kinds the review views follow.
pub const KINDS: &[&str] = &[ReviewedMark::KIND, ReviewDraft::KIND];

/// `project`'s marks, oldest first.
pub fn marks(read: &Reader<'_>, project: &Path) -> Result<Marks, Error> {
    let key = project_key(project);
    let marks = read.filter::<ReviewedMark>("json_extract(body, '$.repo_key') = ?2", &[&key])?;
    Ok(marks.into_iter().map(|mark| mark.mark).collect())
}

/// Every review's draft.
pub fn drafts(read: &Reader<'_>) -> Result<Vec<ReviewDraft>, Error> {
    read.all::<ReviewDraft>()
}

/// The operator's changes to reviews.
// Actions live only while they are applied, so a large variant costs nothing worth boxing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum ReviewAction {
    /// Marks a version of a file of `project` reviewed, or takes the mark back.
    Mark { project: PathBuf, mark: Mark },
    /// Forgets every mark of `project`.
    ClearMarks { project: PathBuf },
    /// Keeps what was written on `review`; none forgets it.
    Draft { review: ReviewId, draft: Option<Value> },
    /// Answers `review` (a task change, by the operator's rules) and forgets its draft.
    Answer { review: ReviewId, answer: ReviewAnswer, done: Mutex<Option<(Applied, Tasks)>> },
}

impl ReviewAction {
    pub fn answer(review: ReviewId, answer: ReviewAnswer) -> Self {
        Self::Answer { review, answer, done: Mutex::new(None) }
    }

    /// What an answer did and the tasks after it, once applied.
    pub fn take(&self) -> Option<(Applied, Tasks)> {
        match self {
            Self::Answer { done, .. } => done.lock().unwrap_or_else(PoisonError::into_inner).take(),
            _ => None,
        }
    }
}

impl Action for ReviewAction {
    fn name(&self) -> &'static str {
        match self {
            Self::Mark { .. } => "review.mark",
            Self::ClearMarks { .. } => "review.clear_marks",
            Self::Draft { .. } => "review.draft",
            Self::Answer { .. } => "review.answer",
        }
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if !matches!(tx.actor(), Actor::Operator | Actor::App) {
            return Err(Refused::NotAllowed("Only the operator reviews".into()));
        }
        ar_data::import::refuse_while_unimported(tx, DOMAIN)?;
        match self {
            Self::Mark { project, mark } => {
                let key = project_key(project);
                let n = tx
                    .read()
                    .count_where::<ReviewedMark>("json_extract(body, '$.repo_key') = ?2", &[&key])
                    .map_err(invalid)? as u64;
                tx.put(&ReviewedMark { repo_key: key, n: n + 1, mark: mark.clone() });
            }
            Self::ClearMarks { project } => {
                let key = project_key(project);
                let marks = tx
                    .read()
                    .filter::<ReviewedMark>("json_extract(body, '$.repo_key') = ?2", &[&key])
                    .map_err(invalid)?;
                for mark in marks {
                    tx.delete::<ReviewedMark>(&mark.id());
                }
            }
            Self::Draft { review, draft: Some(draft) } => {
                tx.put(&ReviewDraft { review: *review, draft: draft.clone() });
            }
            Self::Draft { review, draft: None } => tx.delete::<ReviewDraft>(&review.key()),
            Self::Answer { review, answer, done } => {
                let op = Op::Answer { id: *review, answer: answer.clone() };
                let result = crate::data::run(tx, &Role::Operator, &op, None)?;
                tx.delete::<ReviewDraft>(&review.key());
                *done.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
            }
        }
        Ok(())
    }
}

/// The marks and drafts of the reviewed folder, put in the data once.
#[derive(Debug)]
struct Import {
    marks: Vec<(String, Vec<Mark>)>,
    drafts: Vec<(u64, Value)>,
}

impl Action for Import {
    fn name(&self) -> &'static str {
        "review.import"
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor() != Actor::App {
            return Err(Refused::NotAllowed("only the app can import legacy data".into()));
        }
        if tx.read().get::<Imported>(DOMAIN).map_err(invalid)?.is_some() {
            return Ok(());
        }
        tx.delete::<ImportProblem>(DOMAIN);
        for (key, marks) in &self.marks {
            for (n, mark) in (1..).zip(marks) {
                tx.put(&ReviewedMark { repo_key: key.clone(), n, mark: mark.clone() });
            }
        }
        for (review, draft) in &self.drafts {
            tx.put(&ImportedDraft { review: crate::model::TaskId(*review).key(), draft: draft.clone() });
        }
        tx.put(&Imported { domain: DOMAIN.into(), at: tx.now() });
        Ok(())
    }
}

/// Imports the marks and drafts kept in `store`'s folder into `hub` once,
/// after copying the files to `backup-<date>/reviewed` in `data_dir` (the
/// versions' contents stay in the folder, where they're still kept). The
/// files are left as they were.
pub fn import(hub: &Hub, store: &ReviewedStore, data_dir: &Path) -> io::Result<()> {
    if hub.read(|read| read.get::<Imported>(DOMAIN)).map_err(io::Error::other)?.is_some() {
        return Ok(());
    }
    let read = || -> io::Result<Import> {
        let (marks, drafts) = (store.legacy_marks()?, store.legacy_drafts()?);
        if !marks.is_empty() || !drafts.is_empty() {
            backup(store.dir(), data_dir)?;
        }
        Ok(Import { marks, drafts })
    };
    match read() {
        Ok(import) => {
            hub.apply(&Actor::App, &import).map_err(io::Error::other)?;
            Ok(())
        }
        Err(err) => {
            // Until it works, no marks are added (they'd take the numbers of those not in).
            let failed = ImportFailed { domain: DOMAIN.into(), reason: err.to_string() };
            if let Err(noted) = hub.apply(&Actor::App, &failed) {
                tracing::error!("Could not note that the reviewed marks weren't imported: {noted}");
            }
            Err(err)
        }
    }
}

/// Copies the marks' and drafts' files (not the versions' contents) to the backup.
fn backup(dir: &Path, data_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let scratch = tempfile::tempdir_in(data_dir)?;
    let copy = scratch.path().join(dir.file_name().unwrap_or_default());
    std::fs::create_dir_all(copy.join("drafts"))?;
    for entry in std::fs::read_dir(dir)?.flatten() {
        if entry.path().extension().is_some_and(|ext| ext == "jsonl") {
            std::fs::copy(entry.path(), copy.join(entry.file_name()))?;
        }
    }
    for entry in std::fs::read_dir(dir.join("drafts")).into_iter().flatten().flatten() {
        std::fs::copy(entry.path(), copy.join("drafts").join(entry.file_name()))?;
    }
    if let Some(backup) = ar_data::backup_folder(&copy, data_dir)? {
        tracing::info!("Backed up the reviewed marks and drafts as {}", backup.display());
    }
    Ok(())
}
