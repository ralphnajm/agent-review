//! A lock per repo for landing work on its main branch, which a bot's side
//! threads take one at a time so two of them never merge into the same main at
//! once. A file made exclusively (`create_new`) holds who has it and since
//! when; one older than [`STALE_SECS`] is taken as left behind by a thread
//! that ended without releasing it. Nothing in git enforces it: the bot's
//! instructions say to take it before landing and release it after.

use std::io::Write as _;
use std::path::{Path, PathBuf};

/// How long a lock holds before it's taken as abandoned.
pub const STALE_SECS: i64 = 30 * 60;

/// What taking the lock came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Taken {
    /// It's the caller's now (or already was; the time is renewed).
    Yes,
    /// Another thread holds it: its id, and since when (Unix seconds).
    HeldBy { holder: String, since: i64 },
}

fn file(dir: &Path, repo: &Path) -> PathBuf {
    let key: String = repo
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
        .collect();
    dir.join(format!("{}.lock", key.trim_matches('_')))
}

fn read(path: &Path) -> Option<(String, i64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let (holder, since) = text.trim().split_once(' ')?;
    Some((holder.to_owned(), since.parse().ok()?))
}

/// Takes the lock on `repo` in `dir` for `holder`, at `now`.
pub fn acquire(dir: &Path, repo: &Path, holder: &str, now: i64) -> std::io::Result<Taken> {
    std::fs::create_dir_all(dir)?;
    let path = file(dir, repo);
    for _ in 0..3 {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut lock) => {
                write!(lock, "{holder} {now}")?;
                return Ok(Taken::Yes);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => match read(&path) {
                Some((current, _)) if current == holder => {
                    std::fs::write(&path, format!("{holder} {now}"))?;
                    return Ok(Taken::Yes);
                }
                Some((current, since)) if now - since < STALE_SECS => {
                    return Ok(Taken::HeldBy { holder: current, since });
                }
                // Left behind, or half written: clear it and try again.
                _ => match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                },
            },
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other("Couldn't take the repo lock"))
}

/// Lets go of the lock `holder` has on `repo`; whether it had one.
pub fn release(dir: &Path, repo: &Path, holder: &str) -> std::io::Result<bool> {
    let path = file(dir, repo);
    if read(&path).is_some_and(|(current, _)| current == holder) {
        std::fs::remove_file(&path)?;
        return Ok(true);
    }
    Ok(false)
}

/// Lets go of every lock `holder` has, such as when its thread ends.
pub fn release_all(dir: &Path, holder: &str) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if read(&entry.path()).is_some_and(|(current, _)| current == holder) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_holder_at_a_time_and_a_stale_lock_is_taken() {
        let dir = tempfile::tempdir().unwrap();
        let repo = Path::new("/work/repo");
        assert_eq!(acquire(dir.path(), repo, "a", 100).unwrap(), Taken::Yes);
        assert_eq!(acquire(dir.path(), repo, "b", 200).unwrap(), Taken::HeldBy { holder: "a".into(), since: 100 });
        // The holder asking again renews it.
        assert_eq!(acquire(dir.path(), repo, "a", 300).unwrap(), Taken::Yes);
        assert_eq!(acquire(dir.path(), repo, "b", 300 + STALE_SECS).unwrap(), Taken::Yes);
        assert!(!release(dir.path(), repo, "a").unwrap());
        assert!(release(dir.path(), repo, "b").unwrap());
        assert_eq!(acquire(dir.path(), repo, "a", 400).unwrap(), Taken::Yes);
    }

    #[test]
    fn repos_lock_apart_and_a_holder_lets_go_of_all() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(acquire(dir.path(), Path::new("/a"), "x", 1).unwrap(), Taken::Yes);
        assert_eq!(acquire(dir.path(), Path::new("/b"), "x", 1).unwrap(), Taken::Yes);
        release_all(dir.path(), "x");
        assert_eq!(acquire(dir.path(), Path::new("/a"), "y", 2).unwrap(), Taken::Yes);
    }
}
