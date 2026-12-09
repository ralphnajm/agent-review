//! A review's comment threads through its updates: they stay where they
//! were, move with their lines, or are outdated.

use std::collections::BTreeMap;

use crate::model::{CommentThread, ReviewFile};

/// Files as they are at a review's head, by path.
pub type Texts = BTreeMap<String, String>;

/// The paths that differ between what a review showed (`before`) and what it shows `now`.
pub fn changed_paths(before: &[ReviewFile], now: &[ReviewFile]) -> Vec<String> {
    let blob = |files: &[ReviewFile], path: &str| files.iter().find(|file| file.path == path).map(|f| f.blob.clone());
    let mut changed: Vec<String> = now
        .iter()
        .filter(|file| blob(before, &file.path).as_ref() != Some(&file.blob))
        .map(|f| f.path.clone())
        .collect();
    changed.extend(before.iter().filter(|file| blob(now, &file.path).is_none()).map(|file| file.path.clone()));
    changed
}

/// The least a thread's lines must say to be found again elsewhere in their
/// file: a lone brace is on many lines.
const FINDABLE: usize = 8;

/// Follows `thread` through an update of its review, which now shows
/// `files` (`texts` has them as they are, `changed` those that differ from
/// before): a thread whose lines are as they were stays (moved along, when
/// they're elsewhere in the file now), one whose lines changed is outdated.
/// Threads on a whole file or on the review never are. A range across both
/// sides goes by the lines of its new side, while its removed lines stay
/// removed as long as its file is part of the work.
pub fn follow(thread: &mut CommentThread, files: &[ReviewFile], texts: &Texts, changed: &[String]) {
    let (Some(path), Some(mut lines)) = (thread.path.as_deref(), thread.lines()) else { return };
    if thread.outdated {
        return;
    }
    let in_work = files.iter().any(|file| file.path == path);
    if !lines.has_new_side() {
        // A removed line stays removed while its file is part of the work.
        thread.outdated = !in_work;
        return;
    }
    let touched = changed.iter().any(|changed| changed == path);
    let (Some(text), Some(code)) = (texts.get(path), thread.code.as_deref()) else {
        // Without the lines it was written on, any change to the file may be to them.
        thread.outdated = touched;
        return;
    };
    if lines.crosses_sides() && !in_work {
        thread.outdated = true;
        return;
    }
    // Across both sides, the code is the diff's lines: the new side's are those not removed.
    let code: Vec<&str> = if lines.crosses_sides() {
        code.lines().filter_map(|line| line.strip_prefix(['+', ' '])).map(str::trim_end).collect()
    } else {
        code.lines().map(str::trim_end).collect()
    };
    // The number the first of them had.
    let first = if lines.start_old_side {
        lines.line.saturating_sub(u32::try_from(code.len().saturating_sub(1)).unwrap_or(u32::MAX))
    } else {
        lines.start_line
    };
    let now: Vec<&str> = text.lines().map(str::trim_end).collect();
    let Some(start) = relocate(&now, &code, first.saturating_sub(1) as usize) else {
        thread.outdated = true;
        return;
    };
    let Ok(start) = u32::try_from(start + 1) else { return };
    let moved = |line: u32| (line + start).saturating_sub(first);
    if !lines.start_old_side {
        lines.start_line = moved(lines.start_line);
    }
    if !lines.old_side {
        lines.line = moved(lines.line);
    }
    thread.set_lines(Some(lines));
}

/// Where in `lines` (from 0) `code` is now: at `first`, where it was, or
/// else at the nearest place it's found, when it says enough to be found.
fn relocate(lines: &[&str], code: &[&str], first: usize) -> Option<usize> {
    let at = |start: usize| start + code.len() <= lines.len() && lines[start..start + code.len()] == code[..];
    if !code.is_empty() && at(first) {
        return Some(first);
    }
    let findable =
        code.iter().map(|line| line.chars().filter(|c| !c.is_whitespace()).count()).sum::<usize>() >= FINDABLE;
    findable.then(|| (0..lines.len()).filter(|start| at(*start)).min_by_key(|start| start.abs_diff(first))).flatten()
}
