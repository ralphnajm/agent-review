//! Writing files so a crash never loses or garbles them, and reading them
//! back across versions of the app.
//!
//! Every file the app keeps carries a schema version. Reading one runs the
//! migrations from its version to the current one on the raw JSON, so old
//! files keep working; an unreadable file is set aside (never overwritten)
//! and reported.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde_json::Value;

/// What reading a versioned file found.
#[derive(Debug)]
pub enum Loaded<T> {
    Missing,
    Read(T),
    /// The file couldn't be read; it was moved to this path, out of the way.
    SetAside(PathBuf),
}

impl<T: Default> Loaded<T> {
    /// What was read, or the default; reports a file set aside.
    pub fn or_default(self) -> T {
        match self {
            Self::Read(value) => value,
            Self::Missing => T::default(),
            Self::SetAside(path) => {
                eprintln!("agent-review: couldn't read a file and kept it as {}", path.display());
                T::default()
            }
        }
    }
}

/// Migrates a file's JSON from `version` to the next version.
pub type Migration = fn(Value) -> Value;

/// Reads the versioned file `path`, migrating it with `migrations` (the one
/// at index `n` turns version `n` into `n + 1`). Files from before versions
/// are version 0.
pub fn read_versioned<T: DeserializeOwned>(path: &Path, migrations: &[Migration]) -> Loaded<T> {
    let Ok(bytes) = std::fs::read(path) else { return Loaded::Missing };
    let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else { return set_aside(path) };
    let found = version_of(&value);
    for migration in migrations.iter().skip(usize::try_from(found).unwrap_or(usize::MAX)) {
        value = migration(value);
    }
    match serde_json::from_value(value) {
        Ok(read) => Loaded::Read(read),
        Err(_) => set_aside(path),
    }
}

/// A file's schema version: its `version` field, or 0 before there was one.
pub fn version_of(value: &Value) -> u64 {
    value.get("version").and_then(Value::as_u64).unwrap_or(0)
}

/// Moves the unreadable `path` aside, keeping it for the user.
fn set_aside<T>(path: &Path) -> Loaded<T> {
    let seconds = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!(".unreadable-{seconds}"));
    let aside = PathBuf::from(aside);
    match std::fs::rename(path, &aside) {
        Ok(()) => Loaded::SetAside(aside),
        Err(_) => Loaded::SetAside(path.to_path_buf()),
    }
}

/// Writes `bytes` to `path` so it's either the old file or the whole new one,
/// even if the app or the machine stops halfway: a temporary file, flushed
/// to disk, renamed over the old one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let mut file = std::fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temporary, path)?;
    // The rename itself is only durable once the folder is.
    if let Ok(dir) = std::fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    Ok(())
}

/// Appends `lines` to `path` and flushes them to disk.
pub fn append_lines(path: &Path, lines: &[String]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let mut text = String::new();
    for line in lines {
        text.push_str(line);
        text.push('\n');
    }
    file.write_all(text.as_bytes())?;
    file.sync_data()
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Shape {
        version: u64,
        names: Vec<String>,
    }

    fn to_v1(value: Value) -> Value {
        // Version 0 was a bare list.
        let mut shape = serde_json::Map::new();
        shape.insert("version".into(), 1.into());
        shape.insert("names".into(), value);
        Value::Object(shape)
    }

    #[test]
    fn migrates_old_files_and_reads_current_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.json");
        assert!(matches!(read_versioned::<Shape>(&path, &[to_v1]), Loaded::Missing));
        write_atomic(&path, br#"["a", "b"]"#).unwrap();
        let Loaded::Read(old) = read_versioned::<Shape>(&path, &[to_v1]) else { panic!() };
        assert_eq!(old, Shape { version: 1, names: vec!["a".into(), "b".into()] });
        write_atomic(&path, br#"{"version": 1, "names": ["c"]}"#).unwrap();
        let Loaded::Read(current) = read_versioned::<Shape>(&path, &[to_v1]) else { panic!() };
        assert_eq!(current.names, ["c"]);
    }

    #[test]
    fn sets_unreadable_files_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let Loaded::SetAside(aside) = read_versioned::<Shape>(&path, &[to_v1]) else { panic!() };
        assert!(!path.exists());
        assert_eq!(std::fs::read(&aside).unwrap(), b"{ not json");
        assert!(aside.file_name().unwrap().to_string_lossy().starts_with("f.json.unreadable-"));
    }

    #[test]
    fn appends_and_replaces_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/log.jsonl");
        append_lines(&path, &["1".into()]).unwrap();
        append_lines(&path, &["2".into(), "3".into()]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n2\n3\n");
        write_atomic(&path, b"4\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "4\n");
        assert!(!dir.path().join("nested/log.jsonl.tmp").exists());
    }
}
