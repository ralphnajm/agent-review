//! Operations on the marks of one block's text.

use std::ops::Range;

use crate::model::{Mark, Span};

/// Puts the marks in order and shape: inside the text, not empty, not around spaces at their
/// ends (Markdown can't write those), and equal neighbours joined.
pub fn normalise(text: &str, marks: &mut Vec<Span>) {
    let mut out: Vec<Span> = Vec::with_capacity(marks.len());
    for span in marks.drain(..) {
        let mut range = span.range;
        range.end = range.end.min(text.len());
        if range.start >= range.end {
            continue;
        }
        if !matches!(span.mark, Mark::Code | Mark::Atom(_)) {
            let slice = &text[range.clone()];
            let trimmed = slice.trim_start();
            range.start += slice.len() - trimmed.len();
            let trimmed = trimmed.trim_end();
            range.end = range.start + trimmed.len();
            if range.start >= range.end {
                continue;
            }
        }
        out.push(Span { range, mark: span.mark });
    }
    out.sort_by_key(|s| (s.mark.rank(), s.range.start, s.range.end));
    let mut merged: Vec<Span> = Vec::with_capacity(out.len());
    for span in out {
        if let Some(last) = merged.last_mut()
            && last.mark == span.mark
            && !matches!(span.mark, Mark::Atom(_))
            && span.range.start <= last.range.end
        {
            last.range.end = last.range.end.max(span.range.end);
            continue;
        }
        merged.push(span);
    }
    merged.sort_by_key(|s| (s.range.start, s.mark.rank(), s.range.end));
    *marks = merged;
}

/// Makes room for `len` bytes inserted at `at`. A mark ending at `at` takes the new text in when
/// `grow` and the mark allows it.
pub fn insert_shift(marks: &mut [Span], at: usize, len: usize, grow: bool) {
    for span in marks {
        if span.range.start >= at {
            span.range.start += len;
            span.range.end += len;
        } else if span.range.end > at || (span.range.end == at && grow && span.mark.grows()) {
            span.range.end += len;
        }
    }
}

/// Closes the gap left by deleting `range`.
pub fn delete_shift(marks: &mut Vec<Span>, range: &Range<usize>) {
    let len = range.end - range.start;
    let map = |x: usize| {
        if x <= range.start {
            x
        } else if x >= range.end {
            x - len
        } else {
            range.start
        }
    };
    for span in marks.iter_mut() {
        span.range = map(span.range.start)..map(span.range.end);
    }
    marks.retain(|span| span.range.start < span.range.end);
}

pub fn add(marks: &mut Vec<Span>, range: Range<usize>, mark: Mark) {
    if range.start < range.end {
        marks.push(Span { range, mark });
    }
}

/// Takes the marks `pred` picks off `range`, cutting spans that stick out.
pub fn remove(marks: &mut Vec<Span>, range: &Range<usize>, pred: impl Fn(&Mark) -> bool) {
    let mut out = Vec::with_capacity(marks.len() + 1);
    for span in marks.drain(..) {
        if !pred(&span.mark) || span.range.end <= range.start || span.range.start >= range.end {
            out.push(span);
            continue;
        }
        if span.range.start < range.start {
            out.push(Span { range: span.range.start..range.start, mark: span.mark.clone() });
        }
        if span.range.end > range.end {
            out.push(Span { range: range.end..span.range.end, mark: span.mark });
        }
    }
    *marks = out;
}

/// Whether every byte of `range` is under a mark `pred` picks.
pub fn covers(marks: &[Span], range: &Range<usize>, pred: impl Fn(&Mark) -> bool) -> bool {
    let mut spans: Vec<&Range<usize>> = marks.iter().filter(|s| pred(&s.mark)).map(|s| &s.range).collect();
    spans.sort_by_key(|r| r.start);
    let mut at = range.start;
    for span in spans {
        if span.start <= at {
            at = at.max(span.end);
        }
    }
    at >= range.end
}

/// The marks cut to `range`, moved to start at 0.
pub fn slice(marks: &[Span], range: &Range<usize>) -> Vec<Span> {
    marks
        .iter()
        .filter_map(|span| {
            let start = span.range.start.max(range.start);
            let end = span.range.end.min(range.end);
            (start < end).then(|| Span { range: start - range.start..end - range.start, mark: span.mark.clone() })
        })
        .collect()
}

/// The marks of `src`, moved `offset` bytes on, added to `dst`.
pub fn append(dst: &mut Vec<Span>, src: Vec<Span>, offset: usize) {
    dst.extend(
        src.into_iter().map(|span| Span { range: span.range.start + offset..span.range.end + offset, mark: span.mark }),
    );
}

/// The link over `at`, if any.
pub fn link_at(marks: &[Span], at: usize) -> Option<&Span> {
    marks.iter().find(|s| {
        matches!(s.mark, Mark::Link { .. }) && s.range.start <= at && at <= s.range.end && s.range.start < s.range.end
    })
}
