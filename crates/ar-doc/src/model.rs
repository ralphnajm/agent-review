//! The document: a flat list of blocks, each with its text and the inline marks over it.

use std::ops::Range;

/// An inline style over a range of a block's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    Bold,
    Italic,
    Strike,
    Code,
    Link {
        url: String,
        title: Option<String>,
    },
    /// One inline thing the editor doesn't edit (an image, inline HTML, a reference), kept as its
    /// Markdown source. It covers exactly one `U+FFFC` in the text.
    Atom(String),
}

impl Mark {
    /// Where the mark opens among the ones it nests with: links outside, code inside.
    pub(crate) fn rank(&self) -> u8 {
        match self {
            Mark::Link { .. } => 0,
            Mark::Strike => 1,
            Mark::Bold => 2,
            Mark::Italic => 3,
            Mark::Code => 4,
            Mark::Atom(_) => 5,
        }
    }

    /// Whether text typed right after the mark joins it.
    pub(crate) fn grows(&self) -> bool {
        !matches!(self, Mark::Link { .. } | Mark::Atom(_))
    }
}

/// A mark over a byte range of a block's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub mark: Mark,
}

/// The `U+FFFC` standing in the text for an [`Mark::Atom`].
pub const ATOM: char = '\u{fffc}';

/// What a block is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Paragraph,
    /// Levels 1 to 3.
    Heading(u8),
    Bullet,
    /// Carries the number the run starts at; only its first item's counts.
    Numbered(u32),
    Task(bool),
    Quote,
    /// The info string after the fence (the language, and anything else on that line).
    Code(String),
    Rule,
    /// What the editor doesn't edit (a table, a heading below level 3, HTML, a complex list…):
    /// its Markdown source, written back unchanged.
    Raw(String),
}

impl Kind {
    pub fn is_list(&self) -> bool {
        matches!(self, Kind::Bullet | Kind::Numbered(_) | Kind::Task(_))
    }

    /// A block with no text to put a caret in: it's selected whole.
    pub fn is_void(&self) -> bool {
        matches!(self, Kind::Rule | Kind::Raw(_))
    }

    pub fn is_code(&self) -> bool {
        matches!(self, Kind::Code(_))
    }
}

#[derive(Debug, Clone)]
pub struct Block {
    /// Stable for the life of the document, however blocks move.
    pub id: u64,
    pub kind: Kind,
    /// Nesting of a list item: 0 for the top level.
    pub indent: u8,
    pub text: String,
    pub marks: Vec<Span>,
}

impl Block {
    /// Equal but for the id.
    pub fn same_as(&self, other: &Block) -> bool {
        self.kind == other.kind && self.indent == other.indent && self.text == other.text && self.marks == other.marks
    }
}

#[derive(Debug, Clone)]
pub struct Doc {
    pub blocks: Vec<Block>,
    next_id: u64,
}

impl PartialEq for Doc {
    fn eq(&self, other: &Doc) -> bool {
        self.blocks.len() == other.blocks.len() && self.blocks.iter().zip(&other.blocks).all(|(a, b)| a.same_as(b))
    }
}

impl Default for Doc {
    fn default() -> Self {
        let mut doc = Doc { blocks: Vec::new(), next_id: 1 };
        doc.push(Kind::Paragraph, 0, String::new(), Vec::new());
        doc
    }
}

impl Doc {
    pub(crate) fn empty() -> Doc {
        Doc { blocks: Vec::new(), next_id: 1 }
    }

    pub(crate) fn make(&mut self, kind: Kind, indent: u8, text: String, marks: Vec<Span>) -> Block {
        let id = self.next_id;
        self.next_id += 1;
        Block { id, kind, indent, text, marks }
    }

    pub(crate) fn push(&mut self, kind: Kind, indent: u8, text: String, marks: Vec<Span>) {
        let block = self.make(kind, indent, text, marks);
        self.blocks.push(block);
    }

    /// Gives fresh ids to blocks taken from another document, so they can join this one.
    pub(crate) fn adopt(&mut self, mut blocks: Vec<Block>) -> Vec<Block> {
        for block in &mut blocks {
            block.id = self.next_id;
            self.next_id += 1;
        }
        blocks
    }

    pub fn is_blank(&self) -> bool {
        self.blocks.iter().all(|block| matches!(block.kind, Kind::Paragraph) && block.text.is_empty())
    }

    /// For each block, the indent it renders at and, for a numbered item, its number.
    ///
    /// An item nests at most one level under the one before it, and a numbered run restarts when
    /// the list at its level changes kind.
    pub fn list_layout(&self) -> Vec<(u8, u32)> {
        struct Level {
            numbered: bool,
            next: u32,
        }
        let mut active: Vec<Level> = Vec::new();
        let mut out = Vec::with_capacity(self.blocks.len());
        for block in &self.blocks {
            if !block.kind.is_list() {
                active.clear();
                out.push((0, 0));
                continue;
            }
            let depth = usize::from(block.indent).min(active.len());
            active.truncate(depth + 1);
            let numbered = matches!(block.kind, Kind::Numbered(_));
            let fresh = || Level { numbered, next: if let Kind::Numbered(start) = block.kind { start } else { 1 } };
            if active.len() == depth + 1 {
                if active[depth].numbered != numbered {
                    active[depth] = fresh();
                }
            } else {
                active.push(fresh());
            }
            let number = active[depth].next;
            if numbered {
                active[depth].next += 1;
            }
            out.push((u8::try_from(depth).unwrap_or(u8::MAX), if numbered { number } else { 0 }));
        }
        out
    }
}
