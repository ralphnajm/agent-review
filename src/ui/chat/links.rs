//! Links to the workspace's files in the conversation: the paths the agent
//! and the user write, and those of tool calls, open the file viewer at the
//! line they name.

use std::fmt::Write as _;
use std::ops::Range;
use std::path::Path;

use gpui::{App, ElementId, HighlightStyle, Hsla, InteractiveText, Rgba, StyledText, UnderlineStyle, px};
use gpui_component::ActiveTheme as _;
use gpui_component::text::TextView;

use super::ChatView;
use ar_repo::links;

/// The scheme of the links the app makes to files: `ar-file:src/main.rs#L12`.
const SCHEME: &str = "ar-file:";

/// A reference to one of the workspace's files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Link {
    /// Where it is in the text, in bytes.
    pub range: Range<usize>,
    /// Relative to the workspace folder.
    pub path: String,
    pub line: Option<u32>,
}

/// The references in `text` to files of the workspace at `folder`, which
/// `is_file` tells apart; absolute paths inside the folder count too.
pub(super) fn find(text: &str, folder: &Path, is_file: impl Fn(&str) -> bool) -> Vec<Link> {
    let prefix = format!("{}/", folder.to_string_lossy().trim_end_matches('/'));
    links::find(text)
        .into_iter()
        .filter_map(|found| {
            let path = found.path.strip_prefix(&prefix).unwrap_or(&found.path);
            is_file(path).then(|| Link { range: found.range, path: path.to_owned(), line: found.line })
        })
        .collect()
}

fn target(link: &Link) -> String {
    match link.line {
        Some(number) => format!("{SCHEME}{}#L{number}", link.path),
        None => format!("{SCHEME}{}", link.path),
    }
}

/// Keeps the user's own formatting and makes file references clickable inside selectable text.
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
        escape_html(&mut html, &target(link));
        html.push_str("\">");
        marked_html(&mut html, text, link.range.clone(), marks);
        html.push_str("</a>");
        start = link.range.end;
    }
    marked_html(&mut html, text, start..text.len(), marks);
    html.push_str("</p>");
    let view = view.clone();
    TextView::html(id, html).selectable(true).on_link_click(move |url, _, _, cx| {
        if let Some((path, line)) = parse_url(url) {
            view.update(cx, |this, cx| this.reveal(path, line, cx));
        }
    })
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

/// `markdown` with its references to the workspace's files made links. Code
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
    let free = |range: Range<usize>| !kept.iter().any(|kept| range.start < kept.end && kept.start < range.end);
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
            let found = find(part, folder, is_file);
            match found.as_slice() {
                [link] if link.range == (0..part.len()) && free(at - 1..offset) => {
                    let _ = write!(out, "[`{part}`]({})", target(link));
                }
                _ => {
                    let _ = write!(out, "`{part}`");
                }
            }
            continue;
        }
        let mut last = 0;
        for link in find(part, folder, is_file) {
            if !free(at + link.range.start..at + link.range.end) {
                continue;
            }
            out.push_str(&part[last..link.range.start]);
            let _ = write!(out, "[{}]({})", &part[link.range.clone()], target(&link));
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
    let view = view.clone();
    InteractiveText::new(id, styled).on_click(ranges, move |index, _, cx| {
        let link = links[index].clone();
        view.update(cx, |this, cx| this.reveal(link.path, link.line, cx));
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
        let found: Vec<_> = found.into_iter().map(|link| (link.path, link.line)).collect();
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
}
