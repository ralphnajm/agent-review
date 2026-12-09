//! Reading a process's log file (its raw PTY output, appended as it comes)
//! as plain text: the last lines, or what came since a cursor, which is a
//! byte offset in the file.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::Path;

use crate::screen;

/// How much of the end of a log is read for its last lines.
const TAIL_BYTES: u64 = 1024 * 1024;
/// The most a read since a cursor returns at once; the cursor it gives
/// goes on from there.
const SINCE_BYTES: u64 = 256 * 1024;

/// Some of a log, as plain lines, and the cursor to read on from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Read {
    pub lines: Vec<String>,
    /// Where the next read goes on from: the bytes read so far.
    pub cursor: u64,
    /// Whether there's more after `cursor` already.
    pub more: bool,
}

/// The last `count` lines of the log at `path` (none for a log not written yet).
pub fn tail(path: &Path, count: usize) -> std::io::Result<Read> {
    let Some((mut file, size)) = open(path)? else {
        return Ok(Read { lines: Vec::new(), cursor: 0, more: false });
    };
    let start = size.saturating_sub(TAIL_BYTES);
    let bytes = read_range(&mut file, start, size)?;
    let mut lines = screen::plain(&bytes);
    // Read from the middle of the file, the first line may be cut short.
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let skip = lines.len().saturating_sub(count);
    Ok(Read { lines: lines.split_off(skip), cursor: size, more: false })
}

/// What the log at `path` gained since `cursor`, up to a bound.
pub fn since(path: &Path, cursor: u64) -> std::io::Result<Read> {
    let Some((mut file, size)) = open(path)? else {
        return Ok(Read { lines: Vec::new(), cursor: 0, more: false });
    };
    // A cursor past the end is of an earlier file: read it all again.
    let start = if cursor > size { 0 } else { cursor };
    let end = size.min(start + SINCE_BYTES);
    let bytes = read_range(&mut file, start, end)?;
    Ok(Read { lines: screen::plain(&bytes), cursor: end, more: end < size })
}

/// The bytes of the log at `path` from `start`, up to `limit` of them, and
/// where they end; for a view following the log as it grows.
pub fn bytes_from(path: &Path, start: u64, limit: u64) -> std::io::Result<(Vec<u8>, u64)> {
    let Some((mut file, size)) = open(path)? else { return Ok((Vec::new(), 0)) };
    let start = if start > size { 0 } else { start };
    let end = size.min(start.saturating_add(limit));
    Ok((read_range(&mut file, start, end)?, end))
}

/// The size of the log at `path`, 0 before it's written.
pub fn size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |meta| meta.len())
}

fn open(path: &Path) -> std::io::Result<Option<(File, u64)>> {
    match File::open(path) {
        Ok(file) => {
            let size = file.metadata()?.len();
            Ok(Some((file, size)))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn read_range(file: &mut File, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity(usize::try_from(end - start).unwrap_or_default());
    file.take(end - start).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_last_lines_and_what_came_since() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p1.log");
        assert_eq!(tail(&path, 5).unwrap().lines, Vec::<String>::new());
        std::fs::write(&path, "one\r\n\x1b[32mtwo\x1b[0m\r\nthree\r\n").unwrap();
        let read = tail(&path, 2).unwrap();
        assert_eq!(read.lines, ["two", "three"]);
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, b"four\r\n").unwrap();
        let next = since(&path, read.cursor).unwrap();
        assert_eq!((next.lines, next.more), (vec!["four".to_owned()], false));
        assert_eq!(since(&path, next.cursor).unwrap().lines, Vec::<String>::new());
    }
}
