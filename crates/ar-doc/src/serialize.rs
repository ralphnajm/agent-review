//! A [`Doc`] to Markdown.

use std::fmt::Write as _;

use crate::marks;
use crate::model::{ATOM, Block, Doc, Kind, Mark, Span};

/// Writes the document as Markdown: one blank line between blocks, tight lists, `*` and `**` for
/// emphasis. Empty paragraphs aren't written.
pub fn serialize(doc: &Doc) -> String {
    let layout = doc.list_layout();
    let mut out = String::new();
    // Where each list level's text starts, so nested items and continuation lines line up.
    let mut widths: Vec<usize> = Vec::new();
    let mut i = 0;
    let mut prev_list = false;
    let mut last_top_numbered = false;
    while i < doc.blocks.len() {
        let block = &doc.blocks[i];
        if matches!(block.kind, Kind::Paragraph) && block.text.is_empty() {
            i += 1;
            continue;
        }
        let is_list = block.kind.is_list();
        // A list changing between numbered and not, at the top level, is another list: say so.
        let top_numbered = matches!(block.kind, Kind::Numbered(_));
        let same_list = is_list && prev_list && (layout[i].0 > 0 || top_numbered == last_top_numbered);
        if !out.is_empty() {
            out.push('\n');
            if !same_list {
                out.push('\n');
            }
        }
        prev_list = is_list;
        if is_list && layout[i].0 == 0 {
            last_top_numbered = top_numbered;
        }
        match &block.kind {
            Kind::Quote => {
                // Consecutive quote blocks are one quote of several paragraphs.
                let mut first = true;
                while i < doc.blocks.len() && doc.blocks[i].kind == Kind::Quote {
                    if !first {
                        out.push_str(">\n");
                    }
                    first = false;
                    let text = inline(&doc.blocks[i]);
                    out.push_str(&prefix_lines(&text, "> ", ">"));
                    out.push('\n');
                    i += 1;
                }
                out.pop();
                continue;
            }
            Kind::Bullet | Kind::Numbered(_) | Kind::Task(_) => {
                let (depth, number) = layout[i];
                let depth = usize::from(depth);
                let parent = if depth == 0 { 0 } else { widths.get(depth - 1).copied().unwrap_or(0) };
                let marker = match block.kind {
                    Kind::Numbered(_) => format!("{number}. "),
                    _ => "- ".to_string(),
                };
                widths.truncate(depth);
                widths.push(parent + marker.len());
                let pad = " ".repeat(parent);
                let text = inline(block);
                let task = match block.kind {
                    Kind::Task(true) => "[x] ",
                    Kind::Task(false) => "[ ] ",
                    _ => "",
                };
                let mut lines = text.split('\n');
                let head = lines.next().unwrap_or_default();
                let line = format!("{pad}{marker}{task}{head}");
                out.push_str(line.trim_end());
                let rest = " ".repeat(parent + marker.len());
                for line in lines {
                    out.push('\n');
                    out.push_str(format!("{rest}{line}").trim_end());
                }
            }
            Kind::Heading(level) => {
                let text = inline(block).replace('\n', " ");
                out.push_str(format!("{} {text}", "#".repeat(usize::from((*level).clamp(1, 6)))).trim_end());
            }
            Kind::Code(info) => {
                let longest = block.text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
                let fence = "`".repeat((longest + 1).max(3));
                let _ = writeln!(out, "{fence}{info}");
                out.push_str(&block.text);
                if !block.text.is_empty() {
                    out.push('\n');
                }
                out.push_str(&fence);
            }
            Kind::Rule => out.push_str("---"),
            Kind::Raw(source) => out.push_str(source),
            Kind::Paragraph => out.push_str(&inline(block)),
        }
        i += 1;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn prefix_lines(text: &str, prefix: &str, empty: &str) -> String {
    text.split('\n')
        .map(|line| if line.is_empty() { empty.to_string() } else { format!("{prefix}{line}") })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The inline Markdown of a block's text: marks as delimiters, other characters escaped, line
/// breaks as a backslash before the newline.
pub fn inline(block: &Block) -> String {
    let text = &block.text;
    let mut marks = block.marks.clone();
    marks::normalise(text, &mut marks);

    let mut cuts: Vec<usize> = vec![0, text.len()];
    for span in &marks {
        cuts.push(span.range.start);
        cuts.push(span.range.end);
    }
    cuts.sort_unstable();
    cuts.dedup();

    let mut out = String::new();
    let mut open: Vec<&Mark> = Vec::new();
    for window in cuts.windows(2) {
        let (start, end) = (window[0], window[1]);
        if start == end {
            continue;
        }
        let mut covering: Vec<&Span> = marks.iter().filter(|s| s.range.start <= start && end <= s.range.end).collect();
        covering.sort_by_key(|s| s.mark.rank());
        let covering: Vec<&Mark> = covering.into_iter().map(|s| &s.mark).collect();
        // Code and atoms are written whole, inside whatever else is open.
        let wanted: Vec<&Mark> =
            covering.iter().copied().filter(|m| !matches!(m, Mark::Code | Mark::Atom(_))).collect();

        let keep = open.iter().zip(&wanted).take_while(|(a, b)| a == b).count();
        for mark in open.drain(keep..).rev() {
            out.push_str(&closer(mark));
        }
        for mark in &wanted[keep..] {
            out.push_str(&opener(mark));
            open.push(mark);
        }

        let piece = &text[start..end];
        if let Some(Mark::Atom(source)) = covering.iter().find(|m| matches!(m, Mark::Atom(_))) {
            out.push_str(source);
        } else if covering.contains(&&Mark::Code) {
            out.push_str(&code_span(piece));
        } else {
            out.push_str(&escape(piece, text, start));
        }
    }
    for mark in open.drain(..).rev() {
        out.push_str(&closer(mark));
    }
    out
}

/// Inline code: a backtick fence longer than any run inside, with a space inside it where the
/// text starts or ends with a backtick.
fn code_span(text: &str) -> String {
    let text = text.replace('\n', " ");
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    let pad = if text.starts_with('`') || text.ends_with('`') { " " } else { "" };
    format!("{fence}{pad}{text}{pad}{fence}")
}

fn opener(mark: &Mark) -> String {
    match mark {
        Mark::Bold => "**".into(),
        Mark::Italic => "*".into(),
        Mark::Strike => "~~".into(),
        Mark::Code | Mark::Atom(_) => String::new(),
        Mark::Link { .. } => "[".into(),
    }
}

fn closer(mark: &Mark) -> String {
    match mark {
        Mark::Bold => "**".into(),
        Mark::Italic => "*".into(),
        Mark::Strike => "~~".into(),
        Mark::Code | Mark::Atom(_) => String::new(),
        Mark::Link { url, title } => {
            let url = if url.is_empty() || url.contains([' ', '(', ')', '<', '>']) {
                format!("<{}>", url.replace('<', "\\<").replace('>', "\\>"))
            } else {
                url.clone()
            };
            match title {
                Some(title) => format!("]({url} \"{}\")", title.replace('\\', "\\\\").replace('"', "\\\"")),
                None => format!("]({url})"),
            }
        }
    }
}

/// Escapes what Markdown would read as syntax in `piece`, which sits at `at` in `text`.
fn escape(piece: &str, text: &str, at: usize) -> String {
    let before = text[..at].chars().next_back();
    let mut out = String::with_capacity(piece.len() + 4);
    let mut prev = before;
    for (i, c) in piece.char_indices() {
        let next = piece[i + c.len_utf8()..].chars().next().or_else(|| text[at + piece.len()..].chars().next());
        let line_start = prev.is_none_or(|p| p == '\n');
        let escape = match c {
            '\\' | '*' | '`' | '[' | ']' => true,
            '_' => !(prev.is_some_and(char::is_alphanumeric) && next.is_some_and(char::is_alphanumeric)),
            '~' => prev == Some('~') || next == Some('~'),
            '<' => next.is_some_and(|n| n.is_ascii_alphabetic() || matches!(n, '/' | '!' | '?')),
            '&' => next.is_some_and(|n| n.is_ascii_alphabetic() || n == '#'),
            '#' => line_start && (next.is_none_or(|n| n == ' ' || n == '#' || n == '\n')),
            '>' => line_start,
            '-' | '+' => line_start && next.is_none_or(|n| n == ' ' || n == '-' || n == '\n'),
            '=' => line_start && next.is_none_or(|n| n == '=' || n == '\n'),
            '.' | ')' => {
                // `1.` and `1)` at a line's start would be a list.
                let digits_back = text[..at + i].chars().rev().take_while(char::is_ascii_digit).count();
                let line_before = text[..at + i - digits_back].chars().next_back();
                digits_back > 0 && line_before.is_none_or(|p| p == '\n') && next.is_none_or(|n| n == ' ' || n == '\n')
            }
            _ => false,
        };
        match c {
            '\n' => out.push_str("\\\n"),
            ATOM => out.push(c),
            _ => {
                if escape {
                    out.push('\\');
                }
                out.push(c);
            }
        }
        prev = Some(c);
    }
    out
}
