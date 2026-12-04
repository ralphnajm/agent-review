//! Running syntect over a text, and naming what it found.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use syntect::parsing::{ParseState, Scope, ScopeStack};
use syntect::util::LinesWithEndings;

use crate::Language;
use crate::cache::{self, Checkpoint};
use crate::language::SYNTAXES;

/// Texts larger than this (in bytes) show plain: parsing them would take
/// too long for what it's worth.
pub const MAX_BYTES: usize = 1 << 20;
/// A line longer than this (in bytes), such as minified code, ends the
/// highlighting: it and the lines after it show plain.
pub const MAX_LINE: usize = 4096;

/// What a run of code is, by the highlight name the theme colors it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(missing_docs)]
pub enum Tag {
    Attribute,
    Boolean,
    Comment,
    CommentDoc,
    Constant,
    Emphasis,
    EmphasisStrong,
    Function,
    Keyword,
    Label,
    LinkUri,
    Number,
    Operator,
    Preproc,
    Property,
    Punctuation,
    PunctuationBracket,
    PunctuationDelimiter,
    PunctuationListMarker,
    String,
    StringEscape,
    StringRegex,
    Tag,
    TextLiteral,
    Title,
    Type,
    Variable,
    VariableSpecial,
    /// Lines a diff adds, removes, and its hunk and file headers.
    Inserted,
    Deleted,
    Changed,
}

impl Tag {
    /// The theme's highlight name for it (gpui-component's names, which a
    /// theme's `highlight.syntax` colors).
    pub fn name(self) -> &'static str {
        match self {
            Self::Attribute => "attribute",
            Self::Boolean => "boolean",
            Self::Comment => "comment",
            Self::CommentDoc => "comment.doc",
            Self::Constant => "constant",
            Self::Emphasis => "emphasis",
            Self::EmphasisStrong => "emphasis.strong",
            Self::Function => "function",
            Self::Keyword => "keyword",
            Self::Label => "label",
            Self::LinkUri => "link_uri",
            Self::Number => "number",
            Self::Operator => "operator",
            Self::Preproc => "preproc",
            Self::Property | Self::Deleted => "property",
            Self::Punctuation => "punctuation",
            Self::PunctuationBracket => "punctuation.bracket",
            Self::PunctuationDelimiter => "punctuation.delimiter",
            Self::PunctuationListMarker => "punctuation.list_marker",
            Self::String | Self::Inserted => "string",
            Self::StringEscape => "string.escape",
            Self::StringRegex => "string.regex",
            Self::Tag => "tag",
            Self::TextLiteral => "text.literal",
            Self::Title => "title",
            Self::Type | Self::Changed => "type",
            Self::Variable => "variable",
            Self::VariableSpecial => "variable.special",
        }
    }

    /// The tag for a `TextMate` scope, or `None` to let an enclosing scope
    /// decide. Follows gpui-component's own mapping, so its views and the
    /// app's name the same things alike.
    fn of(scope: Scope) -> Option<Self> {
        let scope = scope.build_string();
        let is = |prefix: &str| scope == prefix || scope.strip_prefix(prefix).is_some_and(|rest| rest.starts_with('.'));
        let tag = if is("punctuation.definition.string")
            || is("punctuation.definition.comment")
            || is("invalid")
            || is("source")
            || is("text")
        {
            // Delimiters belong to what they delimit; the rest are containers.
            return None;
        } else if is("meta.preprocessor") {
            Self::Preproc
        } else if is("meta.diff.range") || is("meta.diff.header") || is("markup.changed") {
            Self::Changed
        } else if is("meta") {
            return None;
        } else if is("comment.block.documentation") || is("comment.line.documentation") {
            Self::CommentDoc
        } else if is("comment") {
            Self::Comment
        } else if is("constant.character.escape") {
            Self::StringEscape
        } else if is("string.regexp") {
            Self::StringRegex
        } else if is("string") {
            Self::String
        } else if is("constant.numeric") {
            Self::Number
        } else if is("constant.language.boolean") {
            Self::Boolean
        } else if is("constant") || is("support.constant") || is("entity.name.constant") {
            Self::Constant
        } else if is("keyword.operator") {
            Self::Operator
        } else if is("keyword.control.import") {
            Self::Preproc
        } else if is("keyword") || is("storage.modifier") {
            Self::Keyword
        } else if is("storage.type") {
            // `fn`, `class` and `let` declare; `int` and `bool` are types.
            const DECLARING: [&str; 13] = [
                "class",
                "enum",
                "function",
                "impl",
                "interface",
                "module",
                "namespace",
                "struct",
                "trait",
                "type",
                "let",
                "var",
                "const",
            ];
            if DECLARING.iter().any(|word| scope.contains(word)) { Self::Keyword } else { Self::Type }
        } else if is("entity.name.function") || is("support.function") || is("variable.function") {
            Self::Function
        } else if is("entity.name.type")
            || is("entity.name.class")
            || is("entity.name.struct")
            || is("entity.name.enum")
            || is("entity.name.trait")
            || is("entity.name.interface")
            || is("entity.name.impl")
            || is("entity.other.inherited-class")
            || is("support.type")
            || is("support.class")
        {
            Self::Type
        } else if is("entity.name.tag") {
            Self::Tag
        } else if is("entity.other.attribute-name") {
            Self::Attribute
        } else if is("entity.name.label") {
            Self::Label
        } else if is("entity.name.section") || is("markup.heading") {
            Self::Title
        } else if is("markup.inserted") {
            Self::Inserted
        } else if is("markup.deleted") {
            Self::Deleted
        } else if is("variable.language") || is("variable.parameter.special") {
            Self::VariableSpecial
        } else if is("variable.other.member")
            || is("variable.other.property")
            || is("support.variable.property")
            || is("meta.mapping.key")
        {
            Self::Property
        } else if is("variable") {
            Self::Variable
        } else if is("markup.bold") {
            Self::EmphasisStrong
        } else if is("markup.italic") {
            Self::Emphasis
        } else if is("markup.underline.link") {
            Self::LinkUri
        } else if is("markup.raw") {
            Self::TextLiteral
        } else if is("markup.list") {
            Self::PunctuationListMarker
        } else if is("punctuation.section") || is("punctuation.definition.block") {
            Self::PunctuationBracket
        } else if is("punctuation.separator") || is("punctuation.terminator") {
            Self::PunctuationDelimiter
        } else if is("punctuation") {
            Self::Punctuation
        } else {
            return None;
        };
        Some(tag)
    }
}

/// A run of a text, by byte offsets into it, and what it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
    pub tag: Tag,
}

impl Span {
    pub fn range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }
}

/// A text's highlights: its runs, in order and apart, and where its lines
/// start, to look a line's runs up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Highlights {
    spans: Vec<Span>,
    /// The byte offset each line starts at.
    lines: Vec<u32>,
    len: u32,
    /// Whether the text ends with a line break.
    trailing_break: bool,
}

impl Highlights {
    /// Every run, by offsets into the whole text.
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// How many lines the text has.
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// The runs of line `index` (from 0), by offsets into the line, without
    /// its line break. Nothing for a line past the end.
    pub fn line(&self, index: usize) -> impl Iterator<Item = (Range<usize>, Tag)> + '_ {
        let start = self.lines.get(index).copied().unwrap_or(self.len);
        let end = match self.lines.get(index + 1) {
            Some(next) => next - 1,
            None if self.trailing_break => self.len.saturating_sub(1).max(start),
            None => self.len,
        };
        let first = self.spans.partition_point(|span| span.end <= start);
        self.spans[first..].iter().take_while(move |span| span.start < end).filter_map(move |span| {
            let (from, to) = (span.start.max(start), span.end.min(end));
            (from < to).then(|| ((from - start) as usize..(to - start) as usize, span.tag))
        })
    }

    fn push(&mut self, range: Range<usize>, tag: Tag) {
        if range.is_empty() {
            return;
        }
        let (start, end) = (offset(range.start), offset(range.end));
        match self.spans.last_mut() {
            Some(last) if last.end == start && last.tag == tag => last.end = end,
            _ => self.spans.push(Span { start, end, tag }),
        }
    }
}

fn offset(at: usize) -> u32 {
    // Texts past `MAX_BYTES` aren't parsed, so offsets fit.
    u32::try_from(at).unwrap_or(u32::MAX)
}

/// The highlights of `text` in `language`, parsed now unless the same text
/// was highlighted before. Blocking: off the UI thread for large texts.
pub fn highlight(language: Language, text: &str) -> Arc<Highlights> {
    if let Some(found) = cached(language, text) {
        return found;
    }
    let highlights = Arc::new(parse(language, text, None));
    cache::store(language, text, highlights.clone());
    highlights
}

/// The highlights of `text` if it was highlighted before, without parsing.
pub fn cached(language: Language, text: &str) -> Option<Arc<Highlights>> {
    cache::find(language, text)
}

/// Like [`highlight`], for a text that grows at its end, such as a code
/// block streaming in: what was parsed of an earlier version is kept, and
/// parsing carries on from its last whole line rather than starting over.
pub fn highlight_growing(language: Language, text: &str) -> Arc<Highlights> {
    if let Some(found) = cached(language, text) {
        return found;
    }
    let checkpoint = cache::take_checkpoint(language, text);
    let mut checkpoint = checkpoint.unwrap_or_else(|| Checkpoint::new(language));
    let highlights = Arc::new(parse(language, text, Some(&mut checkpoint)));
    let key = cache::store(language, text, highlights.clone());
    if let Some(earlier) = checkpoint.latest.replace(key).filter(|earlier| *earlier != key) {
        cache::forget(earlier);
    }
    cache::put_checkpoint(checkpoint);
    highlights
}

/// Where parsing got to: the parser's state after the text's last whole
/// line, so that more lines can follow.
#[derive(Clone)]
pub(crate) struct State {
    parser: ParseState,
    scopes: ScopeStack,
    highlights: Highlights,
    /// Whether a line was too long, so nothing after it is highlighted.
    stopped: bool,
}

impl State {
    pub(crate) fn new(language: Language) -> Self {
        Self {
            parser: ParseState::new(language.syntax()),
            scopes: ScopeStack::new(),
            highlights: Highlights::default(),
            stopped: false,
        }
    }
}

/// Parses `text`, carrying on from `checkpoint` (whose text `text` starts
/// with) and leaving it after `text`'s last whole line.
fn parse(language: Language, text: &str, checkpoint: Option<&mut Checkpoint>) -> Highlights {
    if text.len() > MAX_BYTES {
        return plain(text);
    }
    let mut names = HashMap::<Scope, Option<Tag>>::new();
    let Some(checkpoint) = checkpoint else {
        let mut state = State::new(language);
        parse_lines(&mut state, text, 0, &mut names);
        return finish(state.highlights, text);
    };
    let done = checkpoint.text.len();
    // Whole lines move the checkpoint on; a last line without its break
    // may still grow, so it's parsed from a copy.
    let whole = text.rfind('\n').map_or(0, |at| at + 1).max(done);
    parse_lines(&mut checkpoint.state, &text[done..whole], done, &mut names);
    checkpoint.text.push_str(&text[done..whole]);
    let mut state = checkpoint.state.clone();
    parse_lines(&mut state, &text[whole..], whole, &mut names);
    finish(state.highlights, text)
}

/// Parses whole lines (and maybe a last partial one) of `text`, which starts
/// at `base` in the whole text.
fn parse_lines(state: &mut State, text: &str, base: usize, names: &mut HashMap<Scope, Option<Tag>>) {
    let mut at = base;
    for line in LinesWithEndings::from(text) {
        state.highlights.lines.push(offset(at));
        if state.stopped || line.len() > MAX_LINE {
            state.stopped = true;
            at += line.len();
            continue;
        }
        // A line syntect can't parse keeps the scopes it started with.
        if let Ok(operations) = state.parser.parse_line(line, &SYNTAXES) {
            let mut cursor = 0;
            for (index, operation) in operations {
                push(state, at + cursor..at + index, names);
                let _ = state.scopes.apply(&operation);
                cursor = index;
            }
            push(state, at + cursor..at + line.len(), names);
        }
        at += line.len();
    }
}

fn push(state: &mut State, range: Range<usize>, names: &mut HashMap<Scope, Option<Tag>>) {
    if range.is_empty() {
        return;
    }
    // The innermost scope that names something wins, so a string's quotes
    // color as the string.
    let tag =
        state.scopes.scopes.iter().rev().find_map(|scope| *names.entry(*scope).or_insert_with(|| Tag::of(*scope)));
    if let Some(tag) = tag {
        state.highlights.push(range, tag);
    }
}

fn finish(mut highlights: Highlights, text: &str) -> Highlights {
    highlights.len = offset(text.len());
    highlights.trailing_break = text.ends_with('\n');
    if highlights.lines.is_empty() {
        highlights.lines.push(0);
    }
    highlights
}

/// A text's lines, with nothing highlighted.
fn plain(text: &str) -> Highlights {
    let mut highlights = Highlights::default();
    let mut at = 0;
    for line in LinesWithEndings::from(text) {
        highlights.lines.push(offset(at));
        at += line.len();
    }
    finish(highlights, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(language: &str, code: &str) -> Vec<(Tag, String)> {
        let language = Language::for_fence(language).unwrap();
        let highlights = parse(language, code, None);
        highlights.spans().iter().map(|span| (span.tag, code[span.range()].to_owned())).collect()
    }

    #[test]
    fn scopes_take_the_themes_names() {
        let rust = named("rust", "fn main() { let x = \"hi\"; // done\n}\n");
        assert!(rust.contains(&(Tag::Keyword, "fn".into())), "{rust:?}");
        assert!(rust.contains(&(Tag::Function, "main".into())), "{rust:?}");
        assert!(rust.contains(&(Tag::String, "\"hi\"".into())), "{rust:?}");
        assert!(rust.iter().any(|(tag, text)| *tag == Tag::Comment && text.contains("done")), "{rust:?}");

        let toml = named("toml", "[package]\nversion = 1\n");
        assert!(toml.contains(&(Tag::Number, "1".into())), "{toml:?}");

        let diff = named("diff", "@@ -1 +1 @@\n-old\n+new\n");
        assert!(diff.iter().any(|(tag, text)| *tag == Tag::Inserted && text.contains("new")), "{diff:?}");
        assert!(diff.iter().any(|(tag, text)| *tag == Tag::Deleted && text.contains("old")), "{diff:?}");
    }

    #[test]
    fn lines_give_their_own_runs() {
        let language = Language::for_fence("rust").unwrap();
        let code = "let a = 1;\n\nlet b = \"x\";";
        let highlights = parse(language, code, None);
        assert_eq!(highlights.line_count(), 3);
        let third: Vec<_> = highlights.line(2).collect();
        assert!(third.contains(&(0..3, Tag::Keyword)), "{third:?}");
        assert!(third.contains(&(8..11, Tag::String)), "{third:?}");
        assert_eq!(highlights.line(1).count(), 0);
        assert_eq!(highlights.line(9).count(), 0);
    }

    #[test]
    fn large_texts_and_long_lines_show_plain() {
        let language = Language::for_fence("rust").unwrap();
        let huge = "let a = 1;\n".repeat(MAX_BYTES / 11 + 1);
        let highlights = parse(language, &huge, None);
        assert_eq!(highlights.spans(), []);
        assert_eq!(highlights.line_count(), huge.lines().count());

        let long = format!("let a = 1;\nlet b = \"{}\";\nlet c = 2;\n", "x".repeat(MAX_LINE));
        let highlights = parse(language, &long, None);
        assert!(highlights.line(0).count() > 0);
        assert_eq!(highlights.line(1).count(), 0);
        assert_eq!(highlights.line(2).count(), 0, "lines after a long one stay plain");
    }

    #[test]
    fn a_growing_text_parses_as_the_whole_would() {
        let language = Language::for_fence("rust").unwrap();
        let code = "/// Doc\nfn main() {\n    let s = \"a\nb\";\n    println!(\"{s}\");\n}\n";
        // Streamed a few bytes at a time, as a code block arrives.
        let mut last = None;
        for end in (1..=code.len()).filter(|end| code.is_char_boundary(*end)) {
            last = Some(highlight_growing(language, &code[..end]));
        }
        assert_eq!(*last.unwrap(), parse(language, code, None));
    }
}
