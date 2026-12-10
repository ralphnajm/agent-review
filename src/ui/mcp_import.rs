//! Importing MCP servers from the agents' own files (`crate::mcp::candidates`):
//! the list of what was found, each with its agent, the file it's in and
//! whether Agent Hub's list has it already, to choose from. Settings and
//! setup both show it.

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div, prelude::FluentBuilder as _,
};
use gpui_component::checkbox::Checkbox;
use gpui_component::{ActiveTheme as _, Disableable as _, h_flex, v_flex};

use crate::mcp::Candidate;
use crate::ui::assets::agent_icon;
use crate::ui::sizes::{IconSize, SizeExt as _, Text};
use ar_agents::config::Scope as FileScope;
use ar_store::mcp::Own;

/// What's said wherever servers are imported: the account's connectors don't come along.
pub const CONNECTORS: &str = "Claude account connectors (claude.ai) aren't used in Agent Hub sessions. \
     To use one, add an equivalent MCP server to Agent Hub's list.";

/// A found server, and whether it's chosen to come in.
#[derive(Debug, Clone)]
pub struct Choice {
    pub candidate: Candidate,
    pub chosen: bool,
}

/// `candidates` to choose from: those not in the list yet, chosen.
pub fn choices(candidates: Vec<Candidate>) -> Vec<Choice> {
    candidates.into_iter().map(|candidate| Choice { chosen: !candidate.listed, candidate }).collect()
}

/// Whether any of `choices` isn't in Agent Hub's list yet.
pub fn any_new(choices: &[Choice]) -> bool {
    choices.iter().any(|choice| !choice.candidate.listed)
}

/// The chosen ones, and every one shown (which isn't offered again).
pub fn chosen(choices: &[Choice]) -> (Vec<Own>, Vec<Own>) {
    let shown: Vec<Own> = choices.iter().map(|choice| choice.candidate.own.clone()).collect();
    let chosen = choices.iter().filter(|choice| choice.chosen).map(|choice| choice.candidate.own.clone()).collect();
    (chosen, shown)
}

/// Where `own` was found: its agent, and the user's file or a project's.
pub fn source(own: &Own) -> String {
    let agent = own.agent.name();
    let project = own.project.as_ref().and_then(|path| path.file_name()).map(|name| name.to_string_lossy());
    match (own.found.scope, project) {
        (FileScope::User, _) | (_, None) => format!("{agent}, user"),
        (FileScope::Project, Some(project)) => format!("{agent}, repo {project}"),
        (FileScope::Local, Some(project)) => format!("{agent}, local to {project}"),
    }
}

/// A row for each of `choices`; a click on a row (or its checkbox) calls `toggle` with its index.
pub fn rows<V: 'static>(
    choices: &[Choice],
    toggle: fn(&mut V, usize, &mut Context<V>),
    cx: &mut Context<V>,
) -> Vec<AnyElement> {
    let theme = cx.theme().clone();
    choices
        .iter()
        .enumerate()
        .map(|(index, choice)| {
            let own = &choice.candidate.own;
            let listed = choice.candidate.listed;
            let mut label = format!("{} · {}", own.found.name, source(own));
            if listed {
                label.push_str(" · In Agent Hub");
            }
            h_flex()
                .id(("mcp-choice", index))
                .role(gpui::Role::ListItem)
                .aria_label(SharedString::from(label))
                .min_w_0()
                .px_3()
                .py_2()
                .gap_2p5()
                .when(!listed, |this| {
                    this.cursor_pointer()
                        .hover(|style| style.bg(theme.muted))
                        .on_click(cx.listener(move |this, _, _, cx| toggle(this, index, cx)))
                })
                .child(
                    Checkbox::new(("mcp-choice-checkbox", index))
                        .checked(choice.chosen && !listed)
                        .disabled(listed)
                        .on_click(cx.listener(move |this, _: &bool, _, cx| {
                            // Otherwise the row toggles it back.
                            cx.stop_propagation();
                            toggle(this, index, cx);
                        })),
                )
                .child(agent_icon(own.agent).size(IconSize::Md.px()))
                .child(
                    div().flex_none().font_weight(FontWeight::MEDIUM).child(SharedString::from(own.found.name.clone())),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(SharedString::from(source(own))),
                )
                .when(listed, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .px_1p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(theme.border)
                            .text(Text::Xs, cx)
                            .text_color(theme.muted_foreground)
                            .child("In Agent Hub"),
                    )
                })
                .into_any_element()
        })
        .collect()
}

/// The note about the account's connectors.
pub fn connectors_note<V>(cx: &Context<V>) -> impl IntoElement {
    v_flex().text(Text::Xs, cx).text_color(cx.theme().muted_foreground).child(CONNECTORS)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ar_agents::AgentKind;
    use ar_agents::mcp::{Found, Transport};

    use super::*;

    fn own(agent: AgentKind, scope: FileScope, project: Option<&str>) -> Own {
        Own {
            agent,
            project: project.map(PathBuf::from),
            found: Found {
                name: "docs".into(),
                scope,
                transport: Transport::Stdio { command: "docs".into(), args: Vec::new(), env: Vec::new(), cwd: None },
                enabled: true,
            },
        }
    }

    #[test]
    fn says_where_each_server_was_found_and_chooses_the_new_ones() {
        assert_eq!(source(&own(AgentKind::Claude, FileScope::User, Some("/w/demo"))), "Claude Code, user");
        assert_eq!(source(&own(AgentKind::Codex, FileScope::Project, Some("/w/demo"))), "Codex, repo demo");
        assert_eq!(source(&own(AgentKind::Claude, FileScope::Local, Some("/w/demo"))), "Claude Code, local to demo");
        let choices = choices(vec![
            Candidate { own: own(AgentKind::Claude, FileScope::User, None), listed: false },
            Candidate { own: own(AgentKind::Codex, FileScope::User, None), listed: true },
        ]);
        assert!(any_new(&choices));
        assert!(!any_new(&choices[1..]));
        assert!(!choices[1].chosen);
        let (chosen, shown) = chosen(&choices);
        assert_eq!((chosen.len(), shown.len()), (1, 2));
        assert_eq!(chosen[0].agent, AgentKind::Claude);
    }
}
