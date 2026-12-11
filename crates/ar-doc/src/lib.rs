//! The document model behind the app's rich-text editor, GPUI-free.
//!
//! A [`Doc`] is a flat list of [`Block`]s (a paragraph, a heading, one list item, a code block…),
//! each with its text and the inline [`Mark`]s over it. [`parse`] reads Markdown into it and
//! [`serialize`] writes it back; what the editor doesn't edit (tables, HTML, headings below level
//! 3…) rides along as source. An [`Editor`] is a document with a selection and an undo history,
//! and the editing operations on them, which the UI calls and tests can too.

mod editor;
mod marks;
mod model;
mod parse;
mod serialize;
mod shortcuts;

pub use editor::{Editor, Pos, Selection, Unit};
pub use model::{ATOM, Block, Doc, Kind, Mark, Span};
pub use parse::{Options, parse, parse_with};
pub use serialize::{inline as inline_markdown, serialize};
