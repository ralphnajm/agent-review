//! Ticket and review references in chat share the task IDs stored by Agent Hub.

use std::sync::LazyLock;

use regex::Regex;

use super::Link;
use ar_tasks::{Task, TaskId};

const SCHEME: &str = "agent-hub:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reference {
    Ticket(TaskId),
    Review(TaskId),
}

impl Reference {
    pub(super) fn from_url(url: &str) -> Option<Self> {
        let (kind, id) = url.strip_prefix("agent-hub://")?.split_once('/')?;
        if !id.strip_prefix('t')?.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let id = id.parse().ok()?;
        match kind {
            "ticket" => Some(Self::Ticket(id)),
            "review" => Some(Self::Review(id)),
            _ => None,
        }
    }

    pub(super) fn is_internal(url: &str) -> bool {
        url.get(..SCHEME.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(SCHEME))
    }

    fn url(self) -> String {
        match self {
            Self::Ticket(id) => format!("agent-hub://ticket/{id}"),
            Self::Review(id) => format!("agent-hub://review/{id}"),
        }
    }

    pub(super) fn id(self) -> TaskId {
        match self {
            Self::Ticket(id) | Self::Review(id) => id,
        }
    }

    pub(super) fn matches(self, task: &Task) -> bool {
        // A review also goes by the ids of the follow-ups that became part of it.
        let named =
            task.id == self.id() || task.review_request().is_some_and(|request| request.aliases.contains(&self.id()));
        named && task.is_review() == matches!(self, Self::Review(_))
    }
}

// Consume URLs and paths before looking for IDs, so a component of a URL
// or a filename does not become a reference of its own.
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)
        \b[\w+.-]+://[^\s<>]+
        | [\w.-]*(?:/[\w./-]+)+
        | \b(?i:review)(?:[\t\x20]+|:)(?<review>t[0-9]+)\b
        | \b(?<ticket>t[0-9]+)\b
    ",
    )
    .expect("chat reference regex")
});

pub(super) fn find(text: &str) -> impl Iterator<Item = Link> + '_ {
    REFERENCE.captures_iter(text).filter_map(|capture| {
        let whole = capture.get(0)?;
        let target = match (capture.name("review"), capture.name("ticket")) {
            (Some(id), _) => Reference::Review(id.as_str().parse().ok()?),
            (_, Some(id)) => {
                // A reference alone can end a sentence, but t12.rs is a filename.
                if text[whole.end()..].strip_prefix('.').is_some_and(|ext| ext.starts_with(char::is_alphanumeric)) {
                    return None;
                }
                Reference::Ticket(id.as_str().parse().ok()?)
            }
            _ => return None,
        };
        Some(Link { range: whole.range(), url: target.url() })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_review_and_ticket_references() {
        let text = "é: t59, Review t12, review:t13 and review T14. t0x t59_file t12.rs src/t59 https://host/t59.";
        let links: Vec<_> = find(text).map(|link| (&text[link.range], Reference::from_url(&link.url))).collect();
        assert_eq!(
            links,
            [
                ("t59", Some(Reference::Ticket(TaskId(59)))),
                ("Review t12", Some(Reference::Review(TaskId(12)))),
                ("review:t13", Some(Reference::Review(TaskId(13))))
            ]
        );
    }

    #[test]
    fn accepts_only_exact_internal_targets() {
        assert_eq!(Reference::from_url("agent-hub://review/t12"), Some(Reference::Review(TaskId(12))));
        for url in [
            "agent-hub://review/t12?query",
            "agent-hub://ticket/12",
            "agent-hub://review/t+12",
            "agent-hub://thread/t12",
            "https://review/t12",
        ] {
            assert_eq!(Reference::from_url(url), None, "{url}");
        }
    }
}
