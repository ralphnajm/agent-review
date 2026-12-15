//! Another thread, as a markdown file the agent can read when the user
//! mentions it: its messages, the agent's replies and what its tools did,
//! without their output.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::runner::AppPrompt;
use ar_agents::transcript::Item;
use ar_store::threads::ThreadMeta;

/// `items` of the thread `meta` as markdown.
pub(super) fn thread_markdown(meta: &ThreadMeta, items: &[Item]) -> String {
    let mut out = format!("# {}\n\nA conversation with {}.\n", meta.title, meta.agent.name());
    if let Some(branch) = &meta.branch {
        let _ = writeln!(out, "Branch: {branch}");
    }
    // What the conversation doesn't show (a bot's fresh session) stays out of it.
    for item in items.iter().filter(|item| !super::items::hidden(item)) {
        match item {
            Item::User { text, origin, .. } if AppPrompt::of(text, *origin).is_some() => {
                let prompt = AppPrompt::of(text, *origin).expect("matched above");
                let _ = writeln!(out, "\n_{}; the agent went on._", prompt.label());
            }
            Item::User { text, attachments, images, .. } => {
                out.push_str("\n## The user\n\n");
                out.push_str(text.trim());
                out.push('\n');
                if !images.is_empty() {
                    let _ = writeln!(out, "\nImages: {}", images.len());
                }
                if !attachments.is_empty() {
                    let _ = writeln!(out, "\nAttached: {}", attachments.join(", "));
                }
            }
            Item::Agent { text, .. } => {
                out.push_str("\n## The agent\n\n");
                // Its cards, as the text they stand for.
                out.push_str(ar_tasks::widgets::replace_blocks(text, None).trim());
                out.push('\n');
            }
            Item::Tool(tool) => {
                let name = if tool.label.is_empty() { &tool.name } else { &tool.label };
                let _ = writeln!(out, "\n- Used {name}: {}", tool.summary);
            }
            Item::Notice { text } => {
                let _ = writeln!(out, "\n_{text}_");
            }
            // Where the thread went on with another agent; what that agent was told isn't the conversation's.
            Item::FreshSession { continued: Some(continued), .. } => {
                let _ = writeln!(out, "\n_{}_", continued.label());
            }
            Item::Error { text, .. } => {
                let _ = writeln!(out, "\nError: {text}");
            }
            // Its thinking was the agent's own working out.
            Item::Thinking { .. } | Item::FreshSession { .. } => {}
            Item::Compacted { .. } => out.push_str("\n_The conversation was summarized here._\n"),
        }
    }
    out
}

/// Writes the thread `meta` to the `scratch` folder of the thread that
/// mentions it, and returns the file's path.
pub(super) fn export_thread(scratch: &Path, meta: &ThreadMeta, items: &[Item]) -> std::io::Result<PathBuf> {
    let dir = scratch.join("threads");
    std::fs::create_dir_all(&dir)?;
    let safe: String = meta.id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    let path = dir.join(format!("{safe}.md"));
    std::fs::write(&path, thread_markdown(meta, items))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ar_agents::AgentKind;
    use ar_store::threads::ThreadState;

    #[test]
    fn writes_cards_as_their_text() {
        let mut meta = meta();
        meta.branch = None;
        let block = r#"{"kind": "work-items", "items": [{"ticket": "t1", "note": "not deployed"}]}"#;
        let items = vec![Item::Agent { text: format!("Status:\n\n```agent-hub-cards\n{block}\n```\n"), at: None }];
        assert_eq!(
            thread_markdown(&meta, &items),
            "# Fix the login\n\nA conversation with Claude Code.\n\n## The agent\n\nStatus:\n\n- AH-1 · not deployed\n"
        );
    }

    fn meta() -> ThreadMeta {
        ThreadMeta {
            id: "t1".into(),
            agent: AgentKind::Claude,
            title: "Fix the login".into(),
            title_source: ar_store::threads::TitleSource::FirstLine,
            created: 0,
            updated: 0,
            finished_at: None,
            session_id: None,
            model: None,
            effort: None,
            workspace: None,
            session_folder: None,
            branch: Some("fix-login".into()),
            state: ThreadState::Idle,
            plan: Vec::new(),
            checkpoint: None,
            resume_on_start: false,
            paused: None,
            participants: ar_store::threads::Participants::default(),
            first_start: None,
        }
    }

    #[test]
    fn writes_a_thread_as_markdown() {
        let meta = meta();
        let items = vec![
            Item::User {
                text: "Fix the login ".into(),
                attachments: vec!["shot.png".into()],
                images: vec![],
                rewind: None,
                origin: ar_agents::delivery::Origin::User,
                cards: Vec::new(),
                at: None,
            },
            // Where a bot's session gave way to a fresh one doesn't show, nor in the export.
            Item::FreshSession { bot: "Keeper".into(), handoff: Some("Carry on.".into()), at: None, continued: None },
            Item::Notice { text: "New session, from memory".into() },
            Item::Agent { text: "Done.".into(), at: None },
            Item::Notice { text: "Stopped".into() },
            // Where it went on with another agent shows, without what that agent was told.
            Item::FreshSession {
                bot: String::new(),
                handoff: Some("Agent Hub: you're continuing work.".into()),
                at: None,
                continued: Some(ar_agents::transcript::Continued {
                    with: "Codex".into(),
                    from: "Claude Code".into(),
                    reason: Some("Claude Code reached its usage limit".into()),
                }),
            },
        ];
        assert_eq!(
            thread_markdown(&meta, &items),
            "# Fix the login\n\nA conversation with Claude Code.\nBranch: fix-login\n\n## The user\n\nFix the login\n\n\
             Attached: shot.png\n\n## The agent\n\nDone.\n\n_Stopped_\n\n\
             _Continued with Codex · Claude Code reached its usage limit_\n"
        );
    }
}
