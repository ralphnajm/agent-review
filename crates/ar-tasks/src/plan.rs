//! A ticket's Plan: one Markdown document on the ticket, kept in versions,
//! as a document on an issue is. A worker's plan from plan mode lands here,
//! and so does one written up front (by a bot, the operator, or anyone
//! working on it). A version written by the ticket's assignee or the
//! operator is approved as it's written; any other is proposed, and waits
//! for the assignee (or the operator) to approve it or send it back.
//!
//! An approved version supersedes every one before it. A proposal
//! supersedes the proposals before it, and leaves the approved version the
//! plan until it's approved itself. A version sent back stays, rejected,
//! with what was said of it.
//!
//! This is the plan approved before work starts, not the step list an agent
//! keeps inside its thread (`set_plan`).
//!
//! Stored, a plan is a document ([`crate::documents`]) in the Plans folder,
//! linked to its ticket as its "Implementation plan": the document's versions
//! are the plan's versions, and hold their text, author and time. The ticket
//! keeps what the document doesn't know, in a [`PlanRecord`]: where each
//! version stands and how it was decided, keyed by the version's number.

use serde::{Deserialize, Serialize};

use crate::documents::{DocId, DocVersion};
use crate::model::{Actor, TaskId};

/// The label of the link from a ticket to its plan's document.
pub const LINK_LABEL: &str = "Implementation plan";

/// The folder, at the library's root, that plans' documents are kept in.
pub const FOLDER: &str = "Plans";

/// The title of the document of `task`'s plan.
pub fn document_title(task: TaskId, ticket_title: &str) -> String {
    format!("{task} plan: {}", ticket_title.trim())
}

/// A ticket's Plan, every version of it, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub task: TaskId,
    /// The document its versions are kept in, once written.
    pub document: Option<DocId>,
    pub versions: Vec<PlanVersion>,
}

/// What a ticket keeps of its Plan: its document, and where each of the
/// document's versions stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRecord {
    pub task: TaskId,
    pub document: DocId,
    pub versions: Vec<PlanStatus>,
}

/// Where version `n` of a plan's document stands, and how it was decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStatus {
    pub n: u32,
    pub state: PlanState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided: Option<PlanDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
}

/// One version of a Plan: its text, who wrote it and when, and where it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanVersion {
    /// Numbered from 1, in the order they were written.
    pub n: u32,
    /// Markdown.
    pub text: String,
    pub author: Actor,
    /// Unix seconds.
    pub written: i64,
    /// What its author said of the change, when they did.
    pub note: Option<String>,
    pub state: PlanState,
    /// Who approved it or sent it back, when, and what they said; kept once it's superseded.
    pub decided: Option<PlanDecision>,
    /// The request its author's agent waits on for it (plan mode's), when it came as one:
    /// deciding the version answers it.
    pub request: Option<String>,
}

/// Where a version of a Plan stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanState {
    /// Waiting for the assignee's approval.
    Proposed,
    /// The plan to work to.
    Approved,
    /// Sent back, with feedback.
    Rejected,
    /// A later version took its place.
    Superseded,
}

impl PlanState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Proposed => "Proposed",
            Self::Approved => "Approved",
            Self::Rejected => "Sent back",
            Self::Superseded => "Superseded",
        }
    }
}

/// Who approved a version or sent it back, when, and what they said.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDecision {
    pub by: Actor,
    pub at: i64,
    pub approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl PlanVersion {
    /// Whether it still waits on its approval.
    pub fn is_proposed(&self) -> bool {
        self.state == PlanState::Proposed
    }
}

impl Plan {
    pub fn new(task: TaskId) -> Self {
        Self { task, document: None, versions: Vec::new() }
    }

    /// The plan `record` keeps, with the text of its document's `versions`. A
    /// version of the document that was never decided (written some other way)
    /// is superseded.
    pub fn from_record(record: &PlanRecord, versions: Vec<DocVersion>) -> Self {
        let versions = versions
            .into_iter()
            .map(|written| {
                let status = record.versions.iter().find(|status| status.n == written.n);
                PlanVersion {
                    n: written.n,
                    text: written.text,
                    author: written.author,
                    written: written.written,
                    note: written.note,
                    state: status.map_or(PlanState::Superseded, |status| status.state),
                    decided: status.and_then(|status| status.decided.clone()),
                    request: status.and_then(|status| status.request.clone()),
                }
            })
            .collect();
        Self { task: record.task, document: Some(record.document), versions }
    }

    /// What the ticket keeps of this plan, once it has its `document`.
    pub fn record(&self, document: DocId) -> PlanRecord {
        let versions = self
            .versions
            .iter()
            .map(|version| PlanStatus {
                n: version.n,
                state: version.state,
                decided: version.decided.clone(),
                request: version.request.clone(),
            })
            .collect();
        PlanRecord { task: self.task, document, versions }
    }

    /// Version `n`.
    pub fn version(&self, n: u32) -> Option<&PlanVersion> {
        self.versions.iter().find(|version| version.n == n)
    }

    /// The last version written.
    pub fn latest(&self) -> Option<&PlanVersion> {
        self.versions.last()
    }

    /// The version approved, which is the plan to work to.
    pub fn approved(&self) -> Option<&PlanVersion> {
        self.versions.iter().rfind(|version| version.state == PlanState::Approved)
    }

    /// The version that waits on its approval, if one does.
    pub fn proposed(&self) -> Option<&PlanVersion> {
        self.versions.iter().rfind(|version| version.is_proposed())
    }

    /// The version to show first: the one proposed, which needs deciding, or else the
    /// approved one, or else the last.
    pub fn current(&self) -> Option<&PlanVersion> {
        self.proposed().or_else(|| self.approved()).or_else(|| self.latest())
    }

    /// The version that came as request `id` of its author's agent.
    pub fn for_request(&self, id: &str) -> Option<&PlanVersion> {
        self.versions.iter().find(|version| version.request.as_deref() == Some(id))
    }

    /// Adds `text` as its next version, by `author` at `now`: approved as written
    /// when `approved`, else proposed. What it supersedes goes. Its number.
    pub(crate) fn write(
        &mut self,
        text: String,
        author: Actor,
        approved: bool,
        request: Option<String>,
        note: Option<String>,
        now: i64,
    ) -> u32 {
        let n = self.versions.last().map_or(1, |last| last.n + 1);
        for version in &mut self.versions {
            let goes = match version.state {
                PlanState::Proposed => true,
                PlanState::Approved => approved,
                PlanState::Rejected | PlanState::Superseded => false,
            };
            if goes {
                version.state = PlanState::Superseded;
            }
        }
        let (state, decided) = if approved {
            let decision = PlanDecision { by: author.clone(), at: now, approved: true, note: None };
            (PlanState::Approved, Some(decision))
        } else {
            (PlanState::Proposed, None)
        };
        self.versions.push(PlanVersion { n, text, author, written: now, note, state, decided, request });
        n
    }

    /// Approves version `n`, or sends it back, by `by` at `now` with `note`; why
    /// not, when it isn't proposed.
    pub(crate) fn decide(
        &mut self,
        n: u32,
        approve: bool,
        by: Actor,
        note: Option<String>,
        now: i64,
    ) -> Result<(), String> {
        let task = self.task;
        let version = self
            .versions
            .iter()
            .find(|version| version.n == n)
            .ok_or_else(|| format!("{task}'s plan has no version {n}: it has {}", self.versions.len()))?;
        match version.state {
            PlanState::Proposed => {}
            PlanState::Approved => return Err(format!("Version {n} of {task}'s plan is approved already")),
            PlanState::Rejected => return Err(format!("Version {n} of {task}'s plan was sent back already")),
            PlanState::Superseded => {
                return Err(format!("Version {n} of {task}'s plan was superseded: decide the latest one"));
            }
        }
        for version in &mut self.versions {
            if approve && version.n != n && version.state == PlanState::Approved {
                version.state = PlanState::Superseded;
            }
        }
        let version = self.versions.iter_mut().find(|version| version.n == n).expect("found above");
        version.state = if approve { PlanState::Approved } else { PlanState::Rejected };
        version.decided = Some(PlanDecision { by, at: now, approved: approve, note });
        Ok(())
    }
}

/// The plan as a worker starting on its ticket reads it, under a heading
/// that says where it stands: the approved one to implement, or a proposal
/// (with nothing approved) to plan from.
pub fn brief(plan: &Plan) -> Option<String> {
    if let Some(approved) = plan.approved() {
        return Some(format!(
            "## Approved plan\n\n{}\n\nThis plan (version {} of the ticket's Plan) is approved: implement it, without \
             planning again. If the approach has to change, propose a new version with task_plan and end your turn: \
             the work waits until it's approved.",
            approved.text.trim(),
            approved.n
        ));
    }
    let proposed = plan.proposed()?;
    Some(format!(
        "## Proposed plan (not approved yet)\n\n{}\n\nStart from it as you plan: your plan goes to the assignee for \
         approval.",
        proposed.text.trim()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot() -> Actor {
        Actor::Bot { id: "hubie".into() }
    }

    #[test]
    fn an_approved_version_supersedes_the_old_and_a_proposal_waits_beside_it() {
        let mut plan = Plan::new(TaskId(4));
        assert_eq!(plan.write("1. Read".into(), Actor::Operator, true, None, None, 10), 1);
        assert_eq!(plan.approved().map(|version| version.n), Some(1));
        // Proposed, it leaves the approved one in force.
        assert_eq!(plan.write("1. Read\n2. Test".into(), bot(), false, None, None, 20), 2);
        assert_eq!(plan.approved().map(|version| version.n), Some(1));
        assert_eq!(plan.current().map(|version| version.n), Some(2));
        // A newer proposal takes the older's place.
        assert_eq!(plan.write("1. Test".into(), bot(), false, None, None, 30), 3);
        assert_eq!(plan.version(2).unwrap().state, PlanState::Superseded);
        // Approved, it supersedes the one approved before.
        plan.decide(3, true, Actor::Operator, None, 40).unwrap();
        let states: Vec<PlanState> = plan.versions.iter().map(|version| version.state).collect();
        assert_eq!(states, [PlanState::Superseded, PlanState::Superseded, PlanState::Approved]);
        assert_eq!(plan.version(1).unwrap().decided.as_ref().map(|decided| decided.at), Some(10));
        assert!(plan.decide(3, true, Actor::Operator, None, 50).unwrap_err().contains("approved already"));
        assert!(plan.decide(2, true, Actor::Operator, None, 50).unwrap_err().contains("superseded"));
        // Written approved, it supersedes it in turn.
        plan.write("1. Ship".into(), Actor::Operator, true, None, None, 60);
        assert_eq!(plan.version(3).unwrap().state, PlanState::Superseded);
        assert_eq!(plan.approved().map(|version| version.n), Some(4));
    }

    #[test]
    fn a_version_sent_back_keeps_its_feedback_and_the_plan_in_force() {
        let mut plan = Plan::new(TaskId(4));
        plan.write("1. Read".into(), Actor::Operator, true, None, None, 10);
        plan.write("1. Rewrite it all".into(), bot(), false, Some("r1".into()), None, 20);
        plan.decide(2, false, Actor::Operator, Some("Too much".into()), 30).unwrap();
        let sent_back = plan.for_request("r1").unwrap();
        assert_eq!(sent_back.state, PlanState::Rejected);
        assert_eq!(sent_back.decided.as_ref().and_then(|decided| decided.note.as_deref()), Some("Too much"));
        assert_eq!(plan.approved().map(|version| version.n), Some(1));
        assert!(brief(&plan).unwrap().starts_with("## Approved plan\n\n1. Read"));
    }
}
