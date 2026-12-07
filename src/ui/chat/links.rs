//! File, ticket and review links inside conversation text.

mod references;

use std::fmt::Write as _;
use std::ops::Range;
use std::path::{Path, PathBuf};

use gpui::{App, ElementId, HighlightStyle, Hsla, InteractiveText, Rgba, StyledText, UnderlineStyle, Window, px};
use gpui_component::ActiveTheme as _;
use gpui_component::text::TextView;

use self::references::Reference;
use super::ChatView;
use crate::ui::hover_card::{self, Place, Target};
use crate::ui::workspace::WorkspaceView;
use ar_repo::links;

/// The scheme of the links the app makes to files: `ar-file:src/main.rs#L12`.
const SCHEME: &str = "ar-file:";
/// The scheme of links to files outside the workspace, which open with the system's app.
const FILE_SCHEME: &str = "file://";

/// A link found in conversation text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Link {
    /// Where it is in the text, in bytes.
    pub range: Range<usize>,
    url: String,
}

/// The references in `text` to files of the workspace at `folder`, which
/// `is_file` tells apart; absolute paths inside the folder count too.
pub(super) fn find(text: &str, folder: &Path, is_file: impl Fn(&str) -> bool) -> Vec<Link> {
    let prefix = format!("{}/", folder.to_string_lossy().trim_end_matches('/'));
    links::find(text)
        .into_iter()
        .filter_map(|found| {
            let path = found.path.strip_prefix(&prefix).unwrap_or(&found.path);
            is_file(path).then(|| {
                let url = match found.line {
                    Some(line) => format!("{SCHEME}{path}#L{line}"),
                    None => format!("{SCHEME}{path}"),
                };
                Link { range: found.range, url }
            })
        })
        .collect()
}

pub(super) fn find_message_links(text: &str, folder: &Path, is_file: impl Fn(&str) -> bool) -> Vec<Link> {
    let mut links = find(text, folder, is_file);
    let references: Vec<_> = references::find(text)
        .filter(|reference| !links.iter().any(|file| overlaps(&reference.range, &file.range)))
        .collect();
    links.extend(references);
    links.sort_by_key(|link| link.range.start);
    links
}

/// The references in a message's `text` to the `images` sent with it, `[Image 2]`
/// for the second, as links that open them.
pub(super) fn image_links(text: &str, images: &[PathBuf]) -> Vec<Link> {
    super::attached::references(text)
        .into_iter()
        .filter_map(|(range, number)| {
            let path = images.get(number - 1)?;
            Some(Link { range, url: format!("{FILE_SCHEME}{}", path.display()) })
        })
        .collect()
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Shared by Markdown replies, plain user messages and thread update cards.
/// Check links as they're drawn, even when a Markdown document was cached by
/// chat search. An explicit Markdown link must pass the same check as an ID.
pub(super) fn chat_links(text: TextView, view: &gpui::Entity<ChatView>) -> TextView {
    let workspace = view.downgrade();
    let hovered = view.downgrade();
    let view = view.clone();
    text.link_tooltip(move |url, _, cx| {
        let target = hovered.upgrade().and_then(|view| hover_target(url, view.read(cx).folder.read(cx).path()));
        hover_card::text_link_probe(target, cx)
    })
    .link(move |link, cx| {
        let url = &link.url;
        if Reference::is_internal(url) {
            let workspace = workspace.upgrade()?.read(cx).workspace.as_ref()?.upgrade()?;
            return is_live(url, workspace.read(cx)).then(|| link.clone());
        }
        Some(link.clone())
    })
    .on_link_click(move |url, _, window, cx| {
        if Reference::is_internal(url) {
            if let Some(reference) = Reference::from_url(url) {
                open_reference(reference, &view, window, cx);
            }
        } else if let Some((path, line)) = parse_url(url) {
            view.update(cx, |this, cx| this.reveal(path, line, cx));
        } else if let Some(path) = url.strip_prefix(FILE_SCHEME) {
            cx.open_with_system(Path::new(path));
        } else {
            cx.open_url(url);
        }
    })
}

/// What the link to `url` in a chat of the folder `folder` shows a card of.
fn hover_target(url: &str, folder: &Path) -> Option<Target> {
    if Reference::is_internal(url) {
        return Some(match Reference::from_url(url)? {
            Reference::Ticket(id) => Target::Ticket(id),
            Reference::Review(id) => Target::Review(id),
        });
    }
    let (path, line) = parse_url(url)?;
    Some(Target::File { folder: folder.to_path_buf(), path, line })
}

/// Whether the internal link to `url` points at a ticket or review there is.
fn is_live(url: &str, workspace: &WorkspaceView) -> bool {
    Reference::from_url(url).is_some_and(|reference| {
        workspace.tasks.tasks().named(reference.id()).is_some_and(|task| reference.matches(task))
    })
}

/// `markdown` (a ticket's text, say) with its ticket and review references made links.
pub(crate) fn link_references(markdown: &str) -> String {
    link_markdown(markdown, Path::new("/"), |_| false)
}

/// Ticket text's references, as [`link_references`] made them: links while
/// what they point at is there (plain text otherwise), with its hover card.
/// They open with [`open_internal`].
pub(crate) fn task_text_links(text: TextView) -> TextView {
    text.link_tooltip(|url, _, cx| {
        let target = Reference::from_url(url).map(|reference| match reference {
            Reference::Ticket(id) => Target::Ticket(id),
            Reference::Review(id) => Target::Review(id),
        });
        hover_card::text_link_probe(target, cx)
    })
    .link(|link, cx| {
        if !Reference::is_internal(&link.url) {
            return Some(link.clone());
        }
        let workspace = hover_card::workspace(cx)?;
        is_live(&link.url, workspace.read(cx)).then(|| link.clone())
    })
}

/// Opens the ticket or review an internal link points at; whether `url` is one.
pub(crate) fn open_internal(url: &str, window: &mut Window, cx: &mut App) -> bool {
    if !Reference::is_internal(url) {
        return false;
    }
    if let (Some(reference), Some(workspace)) = (Reference::from_url(url), hover_card::workspace(cx)) {
        workspace.update(cx, |workspace, cx| {
            if is_live(url, workspace) {
                match reference {
                    Reference::Ticket(id) => workspace.select_task(id, window, cx),
                    Reference::Review(id) => workspace.open_review(id, window, cx),
                }
            }
        });
    }
    true
}

fn open_reference(reference: Reference, view: &gpui::Entity<ChatView>, window: &mut Window, cx: &mut App) {
    if let Some(workspace) = view.read(cx).workspace.as_ref().and_then(gpui::WeakEntity::upgrade) {
        workspace.update(cx, |workspace, cx| {
            if workspace.tasks.tasks().named(reference.id()).is_some_and(|task| reference.matches(task)) {
                match reference {
                    Reference::Ticket(id) => workspace.select_task(id, window, cx),
                    Reference::Review(id) => workspace.open_review(id, window, cx),
                }
            }
        });
    }
}

/// Keeps the user's own formatting and makes references clickable inside selectable text.
pub(super) fn selectable_links(
    id: impl Into<ElementId>,
    text: &str,
    links: &[Link],
    marks: &[(Range<usize>, Hsla)],
    view: &gpui::Entity<ChatView>,
) -> TextView {
    let mut html = "<p>".to_owned();
    let mut start = 0;
    for link in links {
        marked_html(&mut html, text, start..link.range.start, marks);
        html.push_str("<a href=\"");
        escape_html(&mut html, &link.url);
        html.push_str("\">");
        marked_html(&mut html, text, link.range.clone(), marks);
        html.push_str("</a>");
        start = link.range.end;
    }
    marked_html(&mut html, text, start..text.len(), marks);
    html.push_str("</p>");
    chat_links(TextView::html(id, html).selectable(true), view)
}

fn marked_html(output: &mut String, text: &str, visible: Range<usize>, marks: &[(Range<usize>, Hsla)]) {
    let mut start = visible.start;
    for (range, color) in marks {
        let left = visible.start.max(range.start);
        let right = visible.end.min(range.end);
        if left < right {
            escape_html(output, &text[start..left]);
            let color = u32::from(Rgba::from(*color));
            let _ = write!(output, "<mark color=\"#{color:08x}\">");
            escape_html(output, &text[left..right]);
            output.push_str("</mark>");
            start = right;
        }
    }
    escape_html(output, &text[start..visible.end]);
}

fn escape_html(output: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\n' => output.push_str("<br>"),
            _ => output.push(character),
        }
    }
}

/// The file and line a link the app made points at; `None` for other links.
pub(super) fn parse_url(url: &str) -> Option<(String, Option<u32>)> {
    let target = url.strip_prefix(SCHEME)?;
    Some(match target.split_once("#L") {
        Some((path, line)) => (path.to_owned(), line.parse().ok()),
        None => (target.to_owned(), None),
    })
}

/// `markdown` with its file, ticket and review references made links. Code
/// blocks stay as they are; a code span that is only a reference becomes a
/// link around it; text that already has links is left alone.
pub(super) fn link_markdown(markdown: &str, folder: &Path, is_file: impl Fn(&str) -> bool) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<&str> = None;
    for line in markdown.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|marker| trimmed.starts_with(marker));
        match (fence, marker) {
            (None, Some(marker)) => fence = Some(marker),
            (Some(open), Some(marker)) if open == marker => fence = None,
            (None, None) => {
                out.push_str(&link_line(line, folder, &is_file));
                continue;
            }
            _ => {}
        }
        out.push_str(line);
    }
    out
}

/// One line of markdown outside code blocks, with its references made links.
fn link_line(text: &str, folder: &Path, is_file: &impl Fn(&str) -> bool) -> String {
    // Links already there, with their text and target, stay as written.
    let kept = existing_links(text);
    let free = |range: Range<usize>| !kept.iter().any(|kept| overlaps(kept, &range));
    let mut out = String::with_capacity(text.len());
    // Between backticks is code: the parts alternate, text first. With an
    // odd number of backticks the last one opens nothing, and stays.
    let parts: Vec<&str> = text.split('`').collect();
    let closed = parts.len() % 2 == 1;
    let mut offset = 0;
    for (index, part) in parts.iter().enumerate() {
        let at = offset;
        offset += part.len() + 1;
        let code = index % 2 == 1 && (closed || index + 1 < parts.len());
        if index % 2 == 1 && !code {
            out.push('`');
        }
        if code {
            let found = find_message_links(part, folder, is_file);
            match found.as_slice() {
                [link] if link.range == (0..part.len()) && free(at - 1..offset) => {
                    let _ = write!(out, "[`{part}`]({})", link.url);
                }
                _ => {
                    let _ = write!(out, "`{part}`");
                }
            }
            continue;
        }
        let mut last = 0;
        for link in find_message_links(part, folder, is_file) {
            if !free(at + link.range.start..at + link.range.end) {
                continue;
            }
            out.push_str(&part[last..link.range.start]);
            let _ = write!(out, "[{}]({})", &part[link.range.clone()], link.url);
            last = link.range.end;
        }
        out.push_str(&part[last..]);
    }
    out
}

/// Where `text` has links already: `[text](target)` and `<scheme://…>`.
fn existing_links(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(middle) = text[from..].find("](").map(|at| from + at) {
        let start = text[..middle].rfind('[').unwrap_or(middle);
        let end = text[middle..].find(')').map_or(text.len(), |at| middle + at + 1);
        found.push(start..end);
        from = end.max(middle + 2);
    }
    from = 0;
    while let Some(start) = text[from..].find('<').map(|at| from + at) {
        let Some(end) = text[start..].find('>').map(|at| start + at + 1) else { break };
        if text[start..end].contains("://") {
            found.push(start..end);
        }
        from = end;
    }
    found
}

/// `text` with its references to files drawn as links that open them.
pub(super) fn linked_text(
    id: impl Into<ElementId>,
    text: &str,
    links: Vec<Link>,
    view: &gpui::Entity<ChatView>,
    cx: &App,
) -> InteractiveText {
    let theme = cx.theme();
    let style = HighlightStyle {
        color: Some(theme.link),
        underline: Some(UnderlineStyle { thickness: px(1.), color: Some(theme.link.opacity(0.5)), wavy: false }),
        ..Default::default()
    };
    let ranges: Vec<Range<usize>> = links.iter().map(|link| link.range.clone()).collect();
    let styled = StyledText::new(text.to_owned()).with_highlights(ranges.iter().map(|range| (range.clone(), style)));
    let folder = view.read(cx).folder.read(cx).path().to_path_buf();
    let targets: Vec<(Range<usize>, Target)> = links
        .iter()
        .filter_map(|link| {
            let (path, line) = parse_url(&link.url)?;
            Some((link.range.clone(), Target::File { folder: folder.clone(), path, line }))
        })
        .collect();
    let hovered: std::rc::Rc<std::cell::RefCell<Option<Target>>> = std::rc::Rc::default();
    let view = view.clone();
    InteractiveText::new(id, styled)
        .on_click(ranges, move |index, _, cx| {
            if let Some((path, line)) = parse_url(&links[index].url) {
                view.update(cx, |this, cx| this.reveal(path, line, cx));
            }
        })
        .on_hover(move |index, event, window, cx| {
            let target = index.and_then(|at| targets.iter().find(|(range, _)| range.contains(&at))).map(|(_, t)| t);
            let before = hovered.replace(target.cloned());
            if let Some(before) = before.filter(|before| Some(before) != target) {
                hover_card::leave(&before, window, cx);
            }
            if let Some(target) = target {
                hover_card::enter(target.clone(), Place::Pointer(event.position), window, cx);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_file(path: &str) -> bool {
        ["src/main.rs", "README.md", "src/ui/chat/mod.rs"].contains(&path)
    }

    #[test]
    fn finds_the_workspaces_files_only() {
        let folder = Path::new("/home/user/demo");
        let found = find("See /home/user/demo/src/main.rs:3, src/gone.rs and README.md", folder, is_file);
        let found: Vec<_> = found.into_iter().filter_map(|link| parse_url(&link.url)).collect();
        assert_eq!(found, [("src/main.rs".into(), Some(3)), ("README.md".into(), None)]);
    }

    #[test]
    fn makes_references_links_outside_code_blocks() {
        let folder = Path::new("/w");
        let markdown = "Changed src/main.rs:12 and `src/ui/chat/mod.rs`, not `cargo test`.\n\
                        ```\nsrc/main.rs\n```\nSee [README.md](README.md) and README.md.\n";
        assert_eq!(
            link_markdown(markdown, folder, is_file),
            "Changed [src/main.rs:12](ar-file:src/main.rs#L12) and \
             [`src/ui/chat/mod.rs`](ar-file:src/ui/chat/mod.rs), not `cargo test`.\n\
             ```\nsrc/main.rs\n```\nSee [README.md](README.md) and [README.md](ar-file:README.md).\n"
        );
        // A link's own text stays, code or not; the rest of its line doesn't.
        assert_eq!(
            link_markdown("[`src/main.rs`](x) (README.md:2)", folder, is_file),
            "[`src/main.rs`](x) ([README.md:2](ar-file:README.md#L2))"
        );
        // An unclosed backtick stays.
        assert_eq!(link_markdown("a ` README.md", folder, is_file), "a ` [README.md](ar-file:README.md)");
    }

    #[test]
    fn reads_the_links_back() {
        assert_eq!(parse_url("ar-file:src/main.rs#L12"), Some(("src/main.rs".into(), Some(12))));
        assert_eq!(parse_url("ar-file:README.md"), Some(("README.md".into(), None)));
        assert_eq!(parse_url("https://example.com"), None);
    }

    #[test]
    fn markdown_keeps_explicit_links_and_combines_ticket_review_and_file_references() {
        assert_eq!(
            link_markdown(
                "See `t59` and **Review t12**, README.md or [Review details](agent-hub://review/t12).",
                Path::new("/w"),
                is_file,
            ),
            "See [`t59`](agent-hub://ticket/t59) and **[Review t12](agent-hub://review/t12)**, \
             [README.md](ar-file:README.md) or [Review details](agent-hub://review/t12)."
        );
    }
}
