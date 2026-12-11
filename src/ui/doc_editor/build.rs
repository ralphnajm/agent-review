//! A document as the block tree gpui-component renders, so the editor looks as the chat's
//! Markdown does.

use std::ops::Range;
use std::sync::Arc;

use ar_doc::{Block, Doc, Kind, Mark};
use gpui::SharedString;
use gpui_base::MarkdownExtensions;
use gpui_base::text::editor_host::{BlockNode, CodeBlock, InlineNode, LinkMark, Paragraph, TextMark, parse_markdown};

/// One block of the tree, and the document's block it stands for when that has no text of its own.
pub(super) struct Piece {
    pub node: BlockNode,
    /// The index of the rule or table this renders, so a click on it selects it.
    pub void: Option<usize>,
}

pub(super) fn build(doc: &Doc) -> Vec<Piece> {
    let layout = doc.list_layout();
    let mut pieces = Vec::new();
    let mut i = 0;
    while i < doc.blocks.len() {
        let block = &doc.blocks[i];
        match &block.kind {
            Kind::Paragraph => {
                pieces.push(Piece { node: BlockNode::Paragraph(paragraph(block)), void: None });
            }
            Kind::Heading(level) => {
                let node = BlockNode::Heading { level: *level, children: paragraph(block), span: None };
                pieces.push(Piece { node, void: None });
            }
            Kind::Quote => {
                let mut children = Vec::new();
                while i < doc.blocks.len() && doc.blocks[i].kind == Kind::Quote {
                    children.push(BlockNode::Paragraph(paragraph(&doc.blocks[i])));
                    i += 1;
                }
                pieces.push(Piece { node: BlockNode::Blockquote { children, span: None }, void: None });
                continue;
            }
            Kind::Bullet | Kind::Numbered(_) | Kind::Task(_) => {
                let first = i;
                let mut end = i;
                while end < doc.blocks.len() && doc.blocks[end].kind.is_list() {
                    end += 1;
                }
                for node in lists(doc, &layout, first..end, 0) {
                    pieces.push(Piece { node, void: None });
                }
                i = end;
                continue;
            }
            Kind::Code(info) => {
                let lang = info.split_whitespace().next().map(|lang| SharedString::from(lang.to_string()));
                let code = CodeBlock::from_code(block.text.clone(), lang).with_leaf_key(block.id);
                pieces.push(Piece { node: BlockNode::CodeBlock(code), void: None });
            }
            Kind::Rule => {
                pieces.push(Piece { node: BlockNode::HorizontalRule { span: None }, void: Some(i) });
            }
            Kind::Raw(source) => {
                let nodes = parse_markdown(source, Arc::new(MarkdownExtensions::default())).unwrap_or_default();
                for node in nodes {
                    pieces.push(Piece { node, void: Some(i) });
                }
            }
        }
        i += 1;
    }
    pieces
}

/// The lists the items in `range` make, which all nest at least `depth` deep: siblings at `depth`
/// that share a kind of marker are one list, and what nests under an item goes in it.
fn lists(doc: &Doc, layout: &[(u8, u32)], range: Range<usize>, depth: u8) -> Vec<BlockNode> {
    let numbered = |i: usize| matches!(doc.blocks[i].kind, Kind::Numbered(_));
    let mut out = Vec::new();
    let mut i = range.start;
    while i < range.end {
        let ordered = numbered(i);
        let start = layout[i].1;
        let mut items = Vec::new();
        while i < range.end && layout[i].0 <= depth && numbered(i) == ordered {
            let mut end = i + 1;
            while end < range.end && layout[end].0 > depth {
                end += 1;
            }
            let block = &doc.blocks[i];
            let mut children = vec![BlockNode::Paragraph(paragraph(block))];
            children.extend(lists(doc, layout, i + 1..end, depth + 1));
            let checked = match block.kind {
                Kind::Task(checked) => Some(checked),
                _ => None,
            };
            items.push(BlockNode::ListItem { children, spread: false, checked, task_marker: None, span: None });
            i = end;
        }
        if items.is_empty() {
            // Not at this depth: can't happen with a well-formed layout, but never loop on it.
            i += 1;
            continue;
        }
        out.push(BlockNode::List { children: items, ordered, start: ordered.then_some(start), span: None });
    }
    out
}

/// A block's text with its marks, as the leaf the editor reads positions from. Atoms the renderer
/// can show (images) stay one character each, as they are in the text.
fn paragraph(block: &Block) -> Paragraph {
    let mut paragraph = Paragraph::default().with_leaf_key(block.id);
    let mut atoms: Vec<&ar_doc::Span> = block.marks.iter().filter(|s| matches!(s.mark, Mark::Atom(_))).collect();
    atoms.sort_by_key(|s| s.range.start);
    let mut at = 0;
    for atom in atoms {
        if atom.range.start > at {
            paragraph.push(text_node(block, at..atom.range.start));
        }
        let image = match &atom.mark {
            Mark::Atom(source) => image(source),
            _ => None,
        };
        match image {
            Some(image) => paragraph.push(InlineNode::image(image)),
            None => paragraph.push(text_node(block, atom.range.clone())),
        }
        at = atom.range.end;
    }
    if at < block.text.len() || paragraph.children().is_empty() {
        paragraph.push(text_node(block, at..block.text.len()));
    }
    paragraph
}

fn text_node(block: &Block, range: Range<usize>) -> InlineNode {
    let marks = block
        .marks
        .iter()
        .filter(|span| !matches!(span.mark, Mark::Atom(_)))
        .filter_map(|span| {
            let start = span.range.start.max(range.start);
            let end = span.range.end.min(range.end);
            (start < end).then(|| (start - range.start..end - range.start, text_mark(&span.mark)))
        })
        .collect();
    InlineNode::new(block.text[range].to_string()).marks(marks)
}

fn text_mark(mark: &Mark) -> TextMark {
    match mark {
        Mark::Bold => TextMark::default().bold(),
        Mark::Italic => TextMark::default().italic(),
        Mark::Strike => TextMark::default().strikethrough(),
        Mark::Code => TextMark::default().code(),
        Mark::Link { url, title } => TextMark::default().link(LinkMark {
            url: url.clone().into(),
            identifier: None,
            title: title.clone().map(Into::into),
        }),
        Mark::Atom(_) => TextMark::default(),
    }
}

/// The image an atom's Markdown is, if it is one.
fn image(source: &str) -> Option<gpui_base::text::editor_host::ImageNode> {
    let blocks = parse_markdown(source, Arc::new(MarkdownExtensions::default())).ok()?;
    blocks.iter().find_map(|block| match block {
        BlockNode::Paragraph(paragraph) => paragraph.children().iter().find_map(|node| node.as_image().cloned()),
        _ => None,
    })
}
