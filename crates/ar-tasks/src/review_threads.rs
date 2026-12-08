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
/// Threads on a whole file or on the review never are.
pub fn follow(thread: &mut CommentThread, files: &[ReviewFile], texts: &Texts, changed: &[String]) {
    let (Some(path), Some(line)) = (thread.path.as_deref(), thread.line) else { return };
    if thread.outdated {
        return;
    }
    if thread.old_side {
        // A removed line stays removed while its file is part of the work.
        thread.outdated = !files.iter().any(|file| file.path == path);
        return;
    }
    let touched = changed.iter().any(|changed| changed == path);
    let (Some(text), Some(code)) = (texts.get(path), thread.code.as_deref()) else {
        // Without the lines it was written on, any change to the file may be to them.
        thread.outdated = touched;
        return;
    };
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let code: Vec<&str> = code.lines().map(str::trim_end).collect();
    let at = |start: usize| start + code.len() <= lines.len() && lines[start..start + code.len()] == code[..];
    let first = line.saturating_sub(1) as usize;
    if !code.is_empty() && at(first) {
        return;
    }
    let findable =
        code.iter().map(|line| line.chars().filter(|c| !c.is_whitespace()).count()).sum::<usize>() >= FINDABLE;
    let moved = findable
        .then(|| (0..lines.len()).filter(|start| at(*start)).min_by_key(|start| start.abs_diff(first)))
        .flatten();
    match moved.and_then(|start| u32::try_from(start + 1).ok()) {
        Some(start) => {
            thread.end_line = thread.end_line.map(|end| start + end.saturating_sub(line));
            thread.line = Some(start);
        }
        None => thread.outdated = true,
    }
}
