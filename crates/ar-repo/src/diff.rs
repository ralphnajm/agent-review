//! Parsing of unified diffs as produced by `git diff`.

use crate::hash::Fnv64;

/// Files larger than this are not read for their unchanged lines.
pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Hunk {
    /// The complete `@@ … @@ section` line.
    pub header: String,
    pub lines: Vec<DiffLine>,
}

impl Hunk {
    /// The `(start, count)` ranges of the old and new sides from the header.
    fn ranges(&self) -> ((u32, u32), (u32, u32)) {
        parse_hunk_header(self.header.strip_prefix("@@ ").unwrap_or(&self.header))
    }
}

/// Unchanged lines a diff leaves out: before a hunk, or after the last one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Gap {
    /// The hunk the gap comes before, or the number of hunks for the end of the file.
    pub before: usize,
    pub old_start: u32,
    pub new_start: u32,
    pub len: u32,
}

impl Gap {
    /// The last line of the gap on the new side.
    pub fn new_end(&self) -> u32 {
        self.new_start + self.len.saturating_sub(1)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileDiff {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub is_new: bool,
    pub is_deleted: bool,
    pub is_binary: bool,
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    pub hunks: Vec<Hunk>,
    pub additions: u32,
    pub deletions: u32,
}

impl FileDiff {
    /// The path the change is listed under (`git status` uses the new path).
    pub fn path(&self) -> &str {
        self.new_path.as_deref().or(self.old_path.as_deref()).unwrap_or_default()
    }

    /// The previous path when the file was renamed or copied.
    pub fn renamed_from(&self) -> Option<&str> {
        match (&self.old_path, &self.new_path) {
            (Some(old), Some(new)) if old != new => Some(old),
            _ => None,
        }
    }

    pub fn line_count(&self) -> usize {
        self.hunks.iter().map(|h| h.lines.len() + 1).sum()
    }

    /// Stable hash of the change, used to detect edits after approval.
    pub fn fingerprint(&self) -> String {
        let mut hasher = Fnv64::new();
        for part in
            [self.old_path.as_deref(), self.new_path.as_deref(), self.old_mode.as_deref(), self.new_mode.as_deref()]
        {
            hasher.write(part.unwrap_or("-").as_bytes());
            hasher.write(b"\0");
        }
        // The second byte stood for a flag since removed: kept so earlier approvals still match.
        hasher.write(&[u8::from(self.is_binary), 0]);
        for hunk in &self.hunks {
            for line in &hunk.lines {
                hasher.write(match line.kind {
                    LineKind::Context => b" ",
                    LineKind::Added => b"+",
                    LineKind::Removed => b"-",
                });
                hasher.write(line.text.as_bytes());
                hasher.write(b"\n");
            }
        }
        hasher.hex()
    }

    /// Whether the diff leaves out unchanged lines that could be shown: the
    /// file has content on both sides.
    pub fn has_gaps(&self) -> bool {
        !self.is_new && !self.is_deleted && !self.is_binary && !self.hunks.is_empty()
    }

    /// The unchanged lines left out before each hunk and, given the number of
    /// lines of the new side, after the last one. Empty gaps are skipped.
    pub fn gaps(&self, new_len: Option<u32>) -> Vec<Gap> {
        if !self.has_gaps() {
            return Vec::new();
        }
        // The first line after the previous hunk, on each side. An empty range
        // starts at the line before it.
        let after = |(start, count): (u32, u32)| if count == 0 { start + 1 } else { start + count };
        let first = |(start, count): (u32, u32)| if count == 0 { start + 1 } else { start };
        let (mut old_next, mut new_next) = (1, 1);
        let mut gaps = Vec::new();
        for (before, hunk) in self.hunks.iter().enumerate() {
            let (old, new) = hunk.ranges();
            let len = first(new).saturating_sub(new_next);
            if len > 0 {
                gaps.push(Gap { before, old_start: old_next, new_start: new_next, len });
            }
            (old_next, new_next) = (after(old), after(new));
        }
        if let Some(total) = new_len {
            let len = (total + 1).saturating_sub(new_next);
            if len > 0 {
                gaps.push(Gap { before: self.hunks.len(), old_start: old_next, new_start: new_next, len });
            }
        }
        gaps
    }

    /// Whether `lines`, the new side of the file, is the one this diff was
    /// made from: its unchanged and added lines are where the diff has them.
    pub fn matches_new_side<S: AsRef<str>>(&self, lines: &[S]) -> bool {
        self.lines().filter(|l| l.kind != LineKind::Removed).all(|line| {
            line.new_no
                .and_then(|n| lines.get(usize::try_from(n).ok()?.checked_sub(1)?))
                .is_some_and(|text| text.as_ref() == line.text)
        })
    }

    /// All lines of all hunks, in order.
    pub fn lines(&self) -> impl Iterator<Item = &DiffLine> {
        self.hunks.iter().flat_map(|h| &h.lines)
    }

    /// The numbered lines of each side of the file, old then new: all of them
    /// given `new_side`, the new side's lines (see [`Self::matches_new_side`]),
    /// else only those in the diff.
    pub fn sides<'a, S: AsRef<str>>(&'a self, new_side: Option<&'a [S]>) -> [Vec<(u32, &'a str)>; 2] {
        let (mut old, mut new) = (Vec::new(), Vec::new());
        let gaps = new_side.map_or_default(|lines| self.gaps(u32::try_from(lines.len()).ok()));
        // The unchanged lines left out before hunk `before`, read from the new side.
        let unchanged = |old: &mut Vec<(u32, &'a str)>, before: usize| {
            let (Some(gap), Some(lines)) = (gaps.iter().find(|g| g.before == before), new_side) else { return };
            for offset in 0..gap.len {
                let line = usize::try_from(gap.new_start + offset - 1).ok().and_then(|i| lines.get(i));
                old.push((gap.old_start + offset, line.map_or("", AsRef::as_ref)));
            }
        };
        for (before, hunk) in self.hunks.iter().enumerate() {
            unchanged(&mut old, before);
            for line in &hunk.lines {
                if let (LineKind::Context | LineKind::Removed, Some(n)) = (line.kind, line.old_no) {
                    old.push((n, line.text.as_str()));
                }
                if let (LineKind::Context | LineKind::Added, Some(n)) = (line.kind, line.new_no) {
                    new.push((n, line.text.as_str()));
                }
            }
        }
        unchanged(&mut old, self.hunks.len());
        if let Some(lines) = new_side {
            new = (1..).zip(lines.iter().map(AsRef::as_ref)).collect();
        }
        [old, new]
    }

    /// The whole file with this diff's changes in place: every line of the
    /// new side (`new_side`, see [`Self::matches_new_side`]), unchanged ones
    /// as context, with the removed lines where they were. A deleted file
    /// is its removed lines.
    pub fn whole_file<S: AsRef<str>>(&self, new_side: &[S]) -> Vec<DiffLine> {
        if self.is_binary {
            return Vec::new();
        }
        if self.hunks.is_empty() || !self.matches_new_side(new_side) {
            // No changes to the contents, or the file changed since: as it is.
            return context_lines(new_side);
        }
        let gaps = self.gaps(u32::try_from(new_side.len()).ok());
        let mut lines = Vec::new();
        let unchanged = |lines: &mut Vec<DiffLine>, before: usize| {
            let Some(gap) = gaps.iter().find(|g| g.before == before) else { return };
            for offset in 0..gap.len {
                let text = usize::try_from(gap.new_start + offset - 1).ok().and_then(|i| new_side.get(i));
                lines.push(DiffLine {
                    kind: LineKind::Context,
                    old_no: Some(gap.old_start + offset),
                    new_no: Some(gap.new_start + offset),
                    text: text.map_or_default(|t| t.as_ref().to_owned()),
                });
            }
        };
        for (before, hunk) in self.hunks.iter().enumerate() {
            unchanged(&mut lines, before);
            lines.extend(hunk.lines.iter().cloned());
        }
        unchanged(&mut lines, self.hunks.len());
        lines
    }

    /// Index (into [`Self::lines`]) of a line by its number on one side.
    /// The old side only matches removed lines, the new side the others.
    pub fn locate(&self, old_side: bool, number: u32) -> Option<usize> {
        self.lines().position(|line| {
            if old_side {
                line.kind == LineKind::Removed && line.old_no == Some(number)
            } else {
                line.kind != LineKind::Removed && line.new_no == Some(number)
            }
        })
    }

    /// The diff lines from `first` to `last` (numbered on one side), each
    /// prefixed with `+`, `-` or a space and joined with newlines.
    pub fn snippet(&self, old_side: bool, first: u32, last: u32) -> Option<String> {
        self.excerpt((old_side, first), (old_side, last))
    }

    /// The diff lines from `start` to `end`, each a side (old or not) and a
    /// line numbered on it, in either order and on either side, as a
    /// unified diff shows them: prefixed and joined as in [`Self::snippet`].
    pub fn excerpt(&self, start: (bool, u32), end: (bool, u32)) -> Option<String> {
        let lines: Vec<String> = self.between(start, end)?.map(DiffLine::prefixed).collect();
        Some(lines.join("\n"))
    }

    /// The lines from `start` to `end` (as in [`Self::excerpt`]) cover on
    /// each side: the first and last line numbered in the old file, and in
    /// the new, if any.
    pub fn covered(&self, start: (bool, u32), end: (bool, u32)) -> Option<[Option<(u32, u32)>; 2]> {
        let lines: Vec<&DiffLine> = self.between(start, end)?.collect();
        let span = |numbers: Vec<u32>| Some((*numbers.iter().min()?, *numbers.iter().max()?));
        Some([
            span(lines.iter().filter_map(|line| line.old_no).collect()),
            span(lines.iter().filter_map(|line| line.new_no).collect()),
        ])
    }

    fn between(&self, start: (bool, u32), end: (bool, u32)) -> Option<impl Iterator<Item = &DiffLine>> {
        let start = self.locate(start.0, start.1)?;
        let end = self.locate(end.0, end.1)?;
        let (start, end) = (start.min(end), start.max(end));
        Some(self.lines().skip(start).take(end - start + 1))
    }

    /// The diff as `git diff` writes it, for one that didn't come from git,
    /// such as an untracked file's.
    pub fn to_patch(&self) -> String {
        use std::fmt::Write as _;
        let path = self.path();
        let old = self.old_path.as_deref().unwrap_or(path);
        let mut text = format!("diff --git a/{old} b/{path}\n");
        let mode = self.new_mode.as_deref().or(self.old_mode.as_deref()).unwrap_or("100644");
        if self.is_new {
            let _ = writeln!(text, "new file mode {mode}");
        } else if self.is_deleted {
            let _ = writeln!(text, "deleted file mode {mode}");
        }
        let from = if self.is_new { "/dev/null".to_owned() } else { format!("a/{old}") };
        let to = if self.is_deleted { "/dev/null".to_owned() } else { format!("b/{path}") };
        if self.is_binary {
            let _ = writeln!(text, "Binary files {from} and {to} differ");
            return text;
        }
        if self.hunks.is_empty() {
            return text;
        }
        let _ = writeln!(text, "--- {from}\n+++ {to}");
        for hunk in &self.hunks {
            let _ = writeln!(text, "{}", hunk.header);
            for line in &hunk.lines {
                let _ = writeln!(text, "{}", line.prefixed());
            }
        }
        text
    }
}

impl DiffLine {
    /// The line as it appears in a unified diff.
    pub fn prefixed(&self) -> String {
        let prefix = match self.kind {
            LineKind::Context => ' ',
            LineKind::Added => '+',
            LineKind::Removed => '-',
        };
        format!("{prefix}{}", self.text)
    }
}

/// Parses the output of `git diff` (with `a/` and `b/` prefixes).
pub fn parse(text: &str) -> Vec<FileDiff> {
    let mut files = Vec::new();
    let mut current: Option<FileDiff> = None;
    let (mut old_no, mut new_no) = (0_u32, 0_u32);

    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);

        if let Some(rest) = line.strip_prefix("diff --git ") {
            files.extend(current.take().map(finish));
            current = Some(header_paths(rest));
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };

        if let Some(rest) = line.strip_prefix("@@ ") {
            let (old_start, new_start) = parse_hunk_ranges(rest);
            old_no = old_start;
            new_no = new_start;
            file.hunks.push(Hunk { header: line.to_owned(), lines: Vec::new() });
            continue;
        }

        if let Some(hunk) = file.hunks.last_mut() {
            let (kind, body) = match line.as_bytes().first() {
                Some(b'+') => (LineKind::Added, &line[1..]),
                Some(b'-') => (LineKind::Removed, &line[1..]),
                Some(b' ') => (LineKind::Context, &line[1..]),
                // `\ No newline at end of file`, or the trailing empty line.
                _ => continue,
            };
            let (old, new) = match kind {
                LineKind::Added => (None, Some(next(&mut new_no))),
                LineKind::Removed => (Some(next(&mut old_no)), None),
                LineKind::Context => (Some(next(&mut old_no)), Some(next(&mut new_no))),
            };
            hunk.lines.push(DiffLine { kind, old_no: old, new_no: new, text: body.to_owned() });
            continue;
        }

        parse_extended_header(line, file);
    }

    files.extend(current.map(finish));
    files
}

/// Every line of `new_side` as unchanged.
fn context_lines<S: AsRef<str>>(new_side: &[S]) -> Vec<DiffLine> {
    (1..)
        .zip(new_side)
        .map(|(no, text)| DiffLine {
            kind: LineKind::Context,
            old_no: Some(no),
            new_no: Some(no),
            text: text.as_ref().to_owned(),
        })
        .collect()
}

/// The whole of `new` with what changed from `old` in place, as
/// [`FileDiff::whole_file`] shows it: for comparing two versions of a file
/// git doesn't have, such as the one last reviewed.
pub fn between(old: &str, new: &str) -> Vec<DiffLine> {
    let split = |text: &str| -> Vec<String> {
        text.lines().map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned()).collect()
    };
    let (old, new) = (split(old), split(new));
    let (mut o, mut n) = (0_usize, 0_usize);
    let number = |i: usize| u32::try_from(i + 1).ok();
    let mut lines = Vec::new();
    for run in crate::align::runs(&old, &new) {
        match run {
            crate::align::Run::Keep(count) => {
                for _ in 0..count {
                    lines.push(DiffLine {
                        kind: LineKind::Context,
                        old_no: number(o),
                        new_no: number(n),
                        text: new[n].clone(),
                    });
                    (o, n) = (o + 1, n + 1);
                }
            }
            crate::align::Run::Change { delete, insert } => {
                for _ in 0..delete {
                    lines.push(DiffLine {
                        kind: LineKind::Removed,
                        old_no: number(o),
                        new_no: None,
                        text: old[o].clone(),
                    });
                    o += 1;
                }
                for _ in 0..insert {
                    lines.push(DiffLine {
                        kind: LineKind::Added,
                        old_no: None,
                        new_no: number(n),
                        text: new[n].clone(),
                    });
                    n += 1;
                }
            }
        }
    }
    lines
}

/// Builds a diff showing the whole of a new, untracked file as added.
pub fn untracked(path: &str, content: &[u8]) -> FileDiff {
    let mut diff = FileDiff { new_path: Some(path.to_owned()), is_new: true, ..FileDiff::default() };
    let sample = &content[..content.len().min(8000)];
    if sample.contains(&0) {
        diff.is_binary = true;
        return diff;
    }
    let text = String::from_utf8_lossy(content);
    let body = text.strip_suffix('\n').unwrap_or(&text);
    if content.is_empty() {
        return diff;
    }
    let lines: Vec<DiffLine> = body
        .split('\n')
        .zip(1..)
        .map(|(line, no)| DiffLine {
            kind: LineKind::Added,
            old_no: None,
            new_no: Some(no),
            text: line.strip_suffix('\r').unwrap_or(line).to_owned(),
        })
        .collect();
    diff.hunks.push(Hunk { header: format!("@@ -0,0 +1,{} @@", lines.len()), lines });
    finish(diff)
}

fn next(counter: &mut u32) -> u32 {
    let value = *counter;
    *counter += 1;
    value
}

fn finish(mut file: FileDiff) -> FileDiff {
    let lines = file.hunks.iter().flat_map(|h| &h.lines);
    let (mut additions, mut deletions) = (0, 0);
    for line in lines {
        match line.kind {
            LineKind::Added => additions += 1,
            LineKind::Removed => deletions += 1,
            LineKind::Context => {}
        }
    }
    file.additions = additions;
    file.deletions = deletions;
    if file.is_new {
        file.old_path = None;
    }
    if file.is_deleted {
        file.new_path = None;
    }
    file
}

fn parse_extended_header(line: &str, file: &mut FileDiff) {
    if let Some(mode) = line.strip_prefix("new file mode ") {
        file.is_new = true;
        file.new_mode = Some(mode.to_owned());
    } else if let Some(mode) = line.strip_prefix("deleted file mode ") {
        file.is_deleted = true;
        file.old_mode = Some(mode.to_owned());
    } else if let Some(mode) = line.strip_prefix("old mode ") {
        file.old_mode = Some(mode.to_owned());
    } else if let Some(mode) = line.strip_prefix("new mode ") {
        file.new_mode = Some(mode.to_owned());
    } else if let Some(path) = line.strip_prefix("rename from ").or_else(|| line.strip_prefix("copy from ")) {
        file.old_path = Some(unquote_git_path(path));
    } else if let Some(path) = line.strip_prefix("rename to ").or_else(|| line.strip_prefix("copy to ")) {
        file.new_path = Some(unquote_git_path(path));
    } else if let Some(path) = line.strip_prefix("--- ") {
        if let Some(path) = marker_path(path, "a/") {
            file.old_path = Some(path);
        }
    } else if let Some(path) = line.strip_prefix("+++ ") {
        if let Some(path) = marker_path(path, "b/") {
            file.new_path = Some(path);
        }
    } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
        file.is_binary = true;
    }
}

/// Paths from the `diff --git a/… b/…` line. Only reliable when the path is
/// quoted or unchanged, which is when the later header lines are missing.
fn header_paths(rest: &str) -> FileDiff {
    let (old, new) = if rest.starts_with('"') {
        let (old, remainder) = take_quoted(rest);
        let remainder = remainder.trim_start();
        let new = if remainder.starts_with('"') { take_quoted(remainder).0 } else { remainder.to_owned() };
        (old, new)
    } else {
        // Unquoted and identical: "a/<p> b/<p>".
        let half = rest.len().saturating_sub(1) / 2;
        if rest.is_char_boundary(half) && rest.len() > half {
            (rest[..half].to_owned(), rest[half + 1..].to_owned())
        } else {
            (rest.to_owned(), rest.to_owned())
        }
    };
    FileDiff {
        old_path: Some(old.strip_prefix("a/").unwrap_or(&old).to_owned()),
        new_path: Some(new.strip_prefix("b/").unwrap_or(&new).to_owned()),
        ..FileDiff::default()
    }
}

fn marker_path(raw: &str, prefix: &str) -> Option<String> {
    let raw = raw.trim_end_matches('\t');
    if raw == "/dev/null" {
        return None;
    }
    let path = unquote_git_path(raw);
    Some(path.strip_prefix(prefix).unwrap_or(&path).to_owned())
}

fn parse_hunk_ranges(rest: &str) -> (u32, u32) {
    let ((old, _), (new, _)) = parse_hunk_header(rest);
    (old, new)
}

/// The `(start, count)` of each side from a hunk header without its leading `@@ `.
fn parse_hunk_header(rest: &str) -> ((u32, u32), (u32, u32)) {
    let mut parts = rest.split(' ');
    let range = |part: Option<&str>, sign: char| {
        let mut numbers = part.and_then(|p| p.strip_prefix(sign)).unwrap_or("1").split(',');
        let start = numbers.next().and_then(|n| n.parse().ok()).unwrap_or(1);
        let count = numbers.next().map_or(Some(1), |n| n.parse().ok()).unwrap_or(1);
        (start, count)
    };
    let old = range(parts.next(), '-');
    let new = range(parts.next(), '+');
    (old, new)
}

/// Removes C-style quoting that git applies to unusual paths.
pub fn unquote_git_path(raw: &str) -> String {
    if raw.starts_with('"') { take_quoted(raw).0 } else { raw.to_owned() }
}

/// Parses a leading quoted string, returning it and the remaining input.
fn take_quoted(raw: &str) -> (String, &str) {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return (String::from_utf8_lossy(&out).into_owned(), &raw[i + 1..]),
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                match bytes[i] {
                    b'n' => out.push(b'\n'),
                    b't' => out.push(b'\t'),
                    b'r' => out.push(b'\r'),
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'v' => out.push(0x0b),
                    digit @ b'0'..=b'7' => {
                        let mut value = u32::from(digit - b'0');
                        for _ in 0..2 {
                            match bytes.get(i + 1) {
                                Some(d @ b'0'..=b'7') => {
                                    value = value * 8 + u32::from(d - b'0');
                                    i += 1;
                                }
                                _ => break,
                            }
                        }
                        out.push(u8::try_from(value).unwrap_or(b'?'));
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
        i += 1;
    }
    (String::from_utf8_lossy(&out).into_owned(), "")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "diff --git a/src/main.rs b/src/main.rs
index 1111111..2222222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,4 +1,5 @@ fn main() {
 use std::io;
-fn old() {}
+fn new() {}
+fn newer() {}
\x20
 fn main() {}
@@ -10,2 +11,2 @@
-a
+b
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 3333333..0000000
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
\\ No newline at end of file
diff --git a/old name.rs b/new name.rs
similarity index 90%
rename from old name.rs
rename to new name.rs
diff --git a/logo.png b/logo.png
new file mode 100644
index 0000000..4444444
Binary files /dev/null and b/logo.png differ
diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"
old mode 100644
new mode 100755
";

    #[test]
    fn finds_the_unchanged_lines_between_hunks() {
        let diff = &parse(SAMPLE)[0];
        assert_eq!(diff.gaps(None), [Gap { before: 1, old_start: 5, new_start: 6, len: 5 }]);
        assert_eq!(
            diff.gaps(Some(20)),
            [
                Gap { before: 1, old_start: 5, new_start: 6, len: 5 },
                Gap { before: 2, old_start: 12, new_start: 13, len: 8 },
            ]
        );
        // Nothing to add to new, deleted or binary files.
        assert!(parse(SAMPLE)[1..].iter().all(|d| d.gaps(Some(10)).is_empty()));
    }

    #[test]
    fn gaps_around_a_change_in_the_middle() {
        let diff = &parse("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -2,7 +2,7 @@\n b\n c\n d\n-e\n+E\n f\n g\n h\n")[0];
        assert_eq!(
            diff.gaps(Some(10)),
            [
                Gap { before: 0, old_start: 1, new_start: 1, len: 1 },
                Gap { before: 1, old_start: 9, new_start: 9, len: 2 },
            ]
        );
        let new: Vec<&str> = "a b c d E f g h i j".split(' ').collect();
        assert!(diff.matches_new_side(&new));
        let edited: Vec<&str> = "a b c d e f g h i j".split(' ').collect();
        assert!(!diff.matches_new_side(&edited));
        assert!(!diff.matches_new_side(&new[..5]));
    }

    #[test]
    fn rebuilds_each_side_of_the_file() {
        let diff = &parse("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -2,3 +2,3 @@\n b\n-c\n+C\n d\n")[0];
        let new: Vec<&str> = "a b C d e".split(' ').collect();
        let [old_side, new_side] = diff.sides(Some(&new));
        assert_eq!(old_side, [(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e")]);
        assert_eq!(new_side, [(1, "a"), (2, "b"), (3, "C"), (4, "d"), (5, "e")]);
        // Without the file, only the lines in the diff.
        let [old_side, new_side] = diff.sides::<&str>(None);
        assert_eq!(old_side, [(2, "b"), (3, "c"), (4, "d")]);
        assert_eq!(new_side, [(2, "b"), (3, "C"), (4, "d")]);
    }

    #[test]
    fn gaps_around_a_deletion() {
        // Line 3 of four removed: the new side's range is empty and starts at the line before.
        let diff = &parse("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -3 +2,0 @@\n-c\n")[0];
        assert_eq!(
            diff.gaps(Some(3)),
            [
                Gap { before: 0, old_start: 1, new_start: 1, len: 2 },
                Gap { before: 1, old_start: 4, new_start: 3, len: 1 },
            ]
        );
    }

    #[test]
    fn parses_hunks_and_line_numbers() {
        let files = parse(SAMPLE);
        assert_eq!(files.len(), 5);
        let main = &files[0];
        assert_eq!(main.path(), "src/main.rs");
        assert_eq!((main.additions, main.deletions), (3, 2));
        assert_eq!(main.hunks.len(), 2);
        let lines = &main.hunks[0].lines;
        assert_eq!(
            lines[1],
            DiffLine { kind: LineKind::Removed, old_no: Some(2), new_no: None, text: "fn old() {}".into() }
        );
        assert_eq!(lines[3].new_no, Some(3));
        assert_eq!(
            lines[4],
            DiffLine { kind: LineKind::Context, old_no: Some(3), new_no: Some(4), text: String::new() }
        );
        assert_eq!(main.hunks[1].lines[1].new_no, Some(11));
        assert_eq!(main.locate(false, 3), Some(3));
        assert_eq!(main.locate(true, 2), Some(1));
        assert_eq!(main.snippet(false, 1, 3).unwrap(), " use std::io;\n-fn old() {}\n+fn new() {}\n+fn newer() {}");
    }

    #[test]
    fn an_excerpt_runs_from_a_removed_line_to_an_added_one() {
        let main = &parse(SAMPLE)[0];
        // From the removed L2 to the added R3, both ways round.
        assert_eq!(main.excerpt((true, 2), (false, 3)).unwrap(), "-fn old() {}\n+fn new() {}\n+fn newer() {}");
        assert_eq!(main.excerpt((false, 3), (true, 2)), main.excerpt((true, 2), (false, 3)));
        // It covers the old file's L2 and the new file's R2 and R3.
        assert_eq!(main.covered((true, 2), (false, 3)), Some([Some((2, 2)), Some((2, 3))]));
        // From an unchanged line, both sides.
        assert_eq!(main.covered((false, 1), (true, 2)), Some([Some((1, 2)), Some((1, 1))]));
        // A removed line isn't on the new side.
        assert_eq!(main.excerpt((false, 2), (false, 3)).unwrap(), "+fn new() {}\n+fn newer() {}");
        assert_eq!(main.excerpt((true, 9), (false, 3)), None);
    }

    #[test]
    fn handles_deletions_renames_binaries_and_modes() {
        let files = parse(SAMPLE);
        assert!(files[1].is_deleted);
        assert_eq!(files[1].path(), "gone.txt");
        assert_eq!(files[1].hunks[0].lines.len(), 1);

        assert_eq!(files[2].path(), "new name.rs");
        assert_eq!(files[2].renamed_from(), Some("old name.rs"));

        assert!(files[3].is_binary && files[3].is_new);
        assert_eq!(files[3].path(), "logo.png");

        assert_eq!(files[4].path(), "café.txt");
        assert_eq!(files[4].new_mode.as_deref(), Some("100755"));
    }

    #[test]
    fn fingerprint_tracks_content() {
        let a = parse(SAMPLE);
        let b = parse(&SAMPLE.replace("fn newer() {}", "fn newest() {}"));
        assert_eq!(a[0].fingerprint(), parse(SAMPLE)[0].fingerprint());
        assert_ne!(a[0].fingerprint(), b[0].fingerprint());
        assert_eq!(a[1].fingerprint(), b[1].fingerprint());
    }

    #[test]
    fn synthesizes_untracked_files() {
        let diff = untracked("notes.md", b"one\ntwo\n");
        assert_eq!(diff.additions, 2);
        assert_eq!(diff.hunks[0].header, "@@ -0,0 +1,2 @@");
        assert!(untracked("blob", b"\x00\x01").is_binary);
        assert_eq!(untracked("empty", b"").hunks, Vec::new());
    }

    #[test]
    fn shows_the_whole_file_with_its_changes_in_place() {
        let text = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -2,2 +2,2 @@\n b\n-c\n+C\n";
        let diff = &parse(text)[0];
        let new = ["a", "b", "C", "d"];
        let lines = diff.whole_file(&new);
        let shown: Vec<String> = lines.iter().map(DiffLine::prefixed).collect();
        assert_eq!(shown, [" a", " b", "-c", "+C", " d"]);
        assert_eq!(lines[4].new_no, Some(4));
        assert_eq!(lines[4].old_no, Some(4));
        // A file that changed since the diff shows as it is.
        let shown: Vec<String> = diff.whole_file(&["x"]).iter().map(DiffLine::prefixed).collect();
        assert_eq!(shown, [" x"]);
    }

    #[test]
    fn compares_two_versions() {
        let lines = between("a\nb\nc\n", "a\nB\nc\nd\n");
        let shown: Vec<String> = lines.iter().map(DiffLine::prefixed).collect();
        assert_eq!(shown, [" a", "-b", "+B", " c", "+d"]);
        assert_eq!(lines[2].new_no, Some(2));
        assert_eq!(lines[1].old_no, Some(2));
    }
}
