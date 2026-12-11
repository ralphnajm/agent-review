//! Markdown to a [`Doc`].

use markdown::mdast::{self, Node};
use markdown::{ParseOptions, to_mdast};

use crate::marks;
use crate::model::{ATOM, Doc, Kind, Mark, Span};

/// How to read the Markdown.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Keep a line break inside a paragraph as a line break, as pasted plain text means it,
    /// instead of the space Markdown reads it as.
    pub keep_line_breaks: bool,
}

/// Reads a Markdown document. What the editor doesn't edit is kept as source, so nothing is lost.
pub fn parse(source: &str) -> Doc {
    parse_with(source, Options::default())
}

pub fn parse_with(source: &str, options: Options) -> Doc {
    let mut doc = Doc::empty();
    // Parsing GFM Markdown has no errors: anything is a document.
    if let Ok(Node::Root(root)) = to_mdast(source, &ParseOptions::gfm()) {
        let ctx = Ctx { source, options };
        for node in &root.children {
            block(&ctx, &mut doc, node);
        }
    }
    if doc.blocks.is_empty() {
        doc = Doc::default();
    }
    doc
}

struct Ctx<'a> {
    source: &'a str,
    options: Options,
}

impl Ctx<'_> {
    /// The source of a node, for what the editor keeps as it was.
    fn raw(&self, node: &Node) -> String {
        node.position()
            .and_then(|p| self.source.get(p.start.offset..p.end.offset))
            .unwrap_or_default()
            .trim_end_matches(['\n', '\r'])
            .to_string()
    }
}

fn block(ctx: &Ctx, doc: &mut Doc, node: &Node) {
    match node {
        Node::Paragraph(p) => {
            let (text, marks) = inline(ctx, &p.children);
            doc.push(Kind::Paragraph, 0, text, marks);
        }
        Node::Heading(h) if h.depth <= 3 => {
            let (text, marks) = inline(ctx, &h.children);
            doc.push(Kind::Heading(h.depth), 0, text.replace('\n', " "), marks);
        }
        Node::Code(c) if fenced(ctx, c) => {
            let mut info = c.lang.clone().unwrap_or_default();
            if let Some(meta) = &c.meta {
                info.push(' ');
                info.push_str(meta);
            }
            doc.push(Kind::Code(info), 0, c.value.clone(), Vec::new());
        }
        Node::ThematicBreak(_) => doc.push(Kind::Rule, 0, String::new(), Vec::new()),
        Node::Blockquote(q) => {
            let mut quoted = Vec::new();
            for child in &q.children {
                let Node::Paragraph(p) = child else {
                    doc.push(Kind::Raw(ctx.raw(node)), 0, String::new(), Vec::new());
                    return;
                };
                quoted.push(inline(ctx, &p.children));
            }
            if quoted.is_empty() {
                quoted.push((String::new(), Vec::new()));
            }
            for (text, marks) in quoted {
                doc.push(Kind::Quote, 0, text, marks);
            }
        }
        Node::List(_) => {
            let mut items = Vec::new();
            if list(ctx, node, 0, &mut items) {
                for (kind, indent, text, marks) in items {
                    doc.push(kind, indent, text, marks);
                }
            } else {
                doc.push(Kind::Raw(ctx.raw(node)), 0, String::new(), Vec::new());
            }
        }
        other => doc.push(Kind::Raw(ctx.raw(other)), 0, String::new(), Vec::new()),
    }
}

/// Whether a code block is fenced at the margin. An indented block, or one fenced under an
/// indent, is kept as source so it stays as it was.
fn fenced(ctx: &Ctx, code: &mdast::Code) -> bool {
    code.position
        .as_ref()
        .and_then(|p| ctx.source.get(p.start.offset..))
        .is_some_and(|rest| rest.starts_with("```") || rest.starts_with("~~~"))
}

type Item = (Kind, u8, String, Vec<Span>);

/// Flattens a list into items. False when something in it can't be edited.
fn list(ctx: &Ctx, node: &Node, indent: u8, out: &mut Vec<Item>) -> bool {
    let Node::List(l) = node else { return false };
    if indent > 6 {
        return false;
    }
    for item in &l.children {
        let Node::ListItem(item) = item else { return false };
        let kind = match (item.checked, l.ordered) {
            (Some(checked), _) => Kind::Task(checked),
            (None, true) => Kind::Numbered(l.start.unwrap_or(1)),
            (None, false) => Kind::Bullet,
        };
        let mut children = item.children.iter().peekable();
        let (text, marks) = if let Some(Node::Paragraph(p)) = children.peek() {
            let content = inline(ctx, &p.children);
            children.next();
            content
        } else {
            (String::new(), Vec::new())
        };
        out.push((kind, indent, text, marks));
        for child in children {
            if !list(ctx, child, indent + 1, out) {
                return false;
            }
        }
    }
    true
}

fn inline(ctx: &Ctx, nodes: &[Node]) -> (String, Vec<Span>) {
    let mut text = String::new();
    let mut spans = Vec::new();
    inline_into(ctx, nodes, &mut text, &mut spans);
    marks::normalise(&text, &mut spans);
    (text, spans)
}

fn inline_into(ctx: &Ctx, nodes: &[Node], text: &mut String, spans: &mut Vec<Span>) {
    for node in nodes {
        let start = text.len();
        match node {
            Node::Text(t) => {
                if ctx.options.keep_line_breaks {
                    text.push_str(&t.value);
                } else {
                    text.push_str(&t.value.replace('\n', " "));
                }
            }
            Node::Break(_) => text.push('\n'),
            Node::Strong(n) => wrap(ctx, Mark::Bold, &n.children, start, text, spans),
            Node::Emphasis(n) => wrap(ctx, Mark::Italic, &n.children, start, text, spans),
            Node::Delete(n) => wrap(ctx, Mark::Strike, &n.children, start, text, spans),
            Node::Link(n) => {
                let mark = Mark::Link { url: n.url.clone(), title: n.title.clone() };
                wrap(ctx, mark, &n.children, start, text, spans);
            }
            Node::InlineCode(n) => {
                text.push_str(&n.value.replace('\n', " "));
                spans.push(Span { range: start..text.len(), mark: Mark::Code });
            }
            other => {
                // An image, inline HTML or a reference: one atom holding its source.
                let raw = ctx.raw(other);
                text.push(ATOM);
                spans.push(Span { range: start..text.len(), mark: Mark::Atom(raw) });
            }
        }
    }
}

fn wrap(ctx: &Ctx, mark: Mark, children: &[Node], start: usize, text: &mut String, spans: &mut Vec<Span>) {
    inline_into(ctx, children, text, spans);
    spans.push(Span { range: start..text.len(), mark });
}
