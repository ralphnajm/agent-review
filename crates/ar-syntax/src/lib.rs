//! Syntax highlighting for the code the app shows: files, diffs, code blocks
//! and tool output, all through this one highlighter so they look alike.
//!
//! [`Language`] finds a file's language from its name, a code fence's info
//! string, a shebang or a command. [`highlight`] runs syntect (the syntaxes
//! gpui-component uses too, from `two-face`) over a text and names what it
//! found with a [`Tag`], a highlight name the app's theme colors: the colors
//! come from the theme when the text paints, never from here. Results are
//! cached by content, so the same version of a file is highlighted once, and
//! [`highlight_growing`] carries on from where it stopped when a text only
//! grew, as a code block does while it streams in. [`rows`] highlights the
//! lines of a diff, each side of each hunk on its own.
//!
//! Highlighting is blocking: run large texts off the UI thread.

mod cache;
mod highlight;
mod language;
pub mod rows;

pub use highlight::{Highlights, MAX_BYTES, MAX_LINE, Span, Tag, cached, highlight, highlight_growing};
pub use language::{Language, fenced_blocks, preload};
