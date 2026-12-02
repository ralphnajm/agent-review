//! Writing files so a crash never loses or garbles them, and reading them
//! back across versions of the app.
//!
//! Every file the app keeps carries a schema version. Reading one runs the
//! migrations from its version to the current one on the raw JSON, so old
//! files keep working; an unreadable file is set aside (never overwritten)
//! and reported. A file a newer version of the app wrote is read as far as
//! this version understands it and kept read-only: it's never written,
//! appended to or set aside, so going back to an older build loses nothing.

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
                tracing::warn!("Couldn't read a file and kept it as {}", path.display());
                T::default()
            }
        }
    }
}

/// Migrates a file's JSON from `version` to the next version.
pub type Migration = fn(Value) -> Value;

/// Reads the versioned file `path`, migrating it with `migrations` (the one
/// at index `n` turns version `n` into `n + 1`). Files from before versions
/// are version 0; the current version is `migrations.len()`, and at least 1.
/// A file from a newer version is kept read-only (see [`keep_if_newer`]),
/// read as far as its fields are understood, and never set aside.
pub fn read_versioned<T: DeserializeOwned>(path: &Path, migrations: &[Migration]) -> Loaded<T> {
    let Ok(bytes) = std::fs::read(path) else { return Loaded::Missing };
    let current = u64::try_from(migrations.len()).unwrap_or(u64::MAX).max(1);
    let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else { return set_aside(path) };
    let found = version_of(&value);
    if keep_if_newer(path, found, current) {
        return serde_json::from_value(value).map_or(Loaded::Missing, Loaded::Read);
    }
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

/// The files a newer version of the app wrote, kept read-only, with their versions.
static NEWER: std::sync::Mutex<std::collections::BTreeMap<PathBuf, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Keeps `path` read-only from now on if its version `found` is newer than
/// `current`, the version this app writes; returns whether it is.
pub fn keep_if_newer(path: &Path, found: u64, current: u64) -> bool {
    if found <= current {
        return false;
    }
    let first =
        NEWER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(path.to_path_buf(), found).is_none();
    if first {
        tracing::error!(
            "{} was written by a newer version of Agent Hub (format {found}, this version writes {current}); \
             it's kept read-only until that version runs again",
            path.display()
        );
    }
    true
}

/// The files kept read-only because a newer version of the app wrote them, with their versions.
pub fn newer_files() -> Vec<(PathBuf, u64)> {
    NEWER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().map(|(path, v)| (path.clone(), *v)).collect()
}

/// Refuses to change `path` when a newer version of the app wrote it.
fn writable(path: &Path) -> std::io::Result<()> {
    match NEWER.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(path) {
        Some(version) => Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "{} was written by a newer version of Agent Hub (format {version}); this version doesn't change it",
                path.display()
            ),
        )),
        None => Ok(()),
    }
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
    writable(path)?;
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
    writable(path)?;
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

/// Writes a file's latest contents in the background, once changes settle:
/// each [`Debounced::save`] replaces what's waiting, and the file is written
/// `debounce` after the last one. What's waiting is written before the
/// writer stops, and [`Debounced::flush`] writes it at once.
#[derive(Debug)]
pub struct Debounced {
    sender: std::sync::mpsc::Sender<Write>,
}

#[derive(Debug)]
enum Write {
    Save(Vec<u8>),
    Flush(std::sync::mpsc::Sender<std::io::Result<()>>),
}

impl Debounced {
    pub fn start(path: PathBuf, debounce: std::time::Duration) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel::<Write>();
        let name = path.file_name().map_or_else(|| "writer".to_owned(), |name| name.to_string_lossy().into_owned());
        let write = move |bytes: &[u8]| {
            let written = write_atomic(&path, bytes);
            if let Err(err) = &written {
                tracing::error!("Couldn't save {}: {err}", path.display());
            }
            written
        };
        let spawned = std::thread::Builder::new().name(name).spawn(move || {
            let mut waiting: Option<Vec<u8>> = None;
            loop {
                let next = if waiting.is_some() {
                    receiver.recv_timeout(debounce)
                } else {
                    receiver.recv().map_err(Into::into)
                };
                match next {
                    Ok(Write::Save(bytes)) => waiting = Some(bytes),
                    Ok(Write::Flush(done)) => {
                        let written = waiting.take().map_or(Ok(()), |bytes| write(&bytes));
                        let _ = done.send(written);
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(bytes) = waiting.take() {
                            let _ = write(&bytes);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        if let Some(bytes) = waiting.take() {
                            let _ = write(&bytes);
                        }
                        return;
                    }
                }
            }
        });
        if let Err(err) = spawned {
            tracing::error!("Couldn't start a writer: {err}");
        }
        Self { sender }
    }

    /// Saves `bytes` once changes settle.
    pub fn save(&self, bytes: Vec<u8>) {
        let _ = self.sender.send(Write::Save(bytes));
    }

    /// Writes what's waiting now.
    pub fn flush(&self) -> std::io::Result<()> {
        let (done, wait) = std::sync::mpsc::channel();
        self.sender.send(Write::Flush(done)).map_err(std::io::Error::other)?;
        wait.recv().map_err(std::io::Error::other)?
    }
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
    fn files_from_a_newer_version_are_read_but_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("newer.json");
        std::fs::write(&path, r#"{"version": 9, "names": ["a"], "added_later": true}"#).unwrap();
        let read = read_versioned::<Shape>(&path, &[to_v1]);
        assert!(matches!(read, Loaded::Read(Shape { version: 9, ref names }) if names == &["a"]));
        assert!(newer_files().contains(&(path.clone(), 9)));
        assert_eq!(write_atomic(&path, b"{}").unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
        assert!(append_lines(&path, &["x".into()]).is_err());
        assert!(std::fs::read_to_string(&path).unwrap().contains("added_later"), "the file is untouched");
        // One it can't read at all isn't set aside either.
        let other = dir.path().join("other.json");
        std::fs::write(&other, r#"{"version": 5, "names": 3}"#).unwrap();
        assert!(matches!(read_versioned::<Shape>(&other, &[to_v1]), Loaded::Missing));
        assert!(other.exists());
        // The current version is written as usual.
        let current = dir.path().join("current.json");
        std::fs::write(&current, r#"{"version": 1, "names": []}"#).unwrap();
        assert!(matches!(read_versioned::<Shape>(&current, &[to_v1]), Loaded::Read(_)));
        write_atomic(&current, b"{}").unwrap();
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

    #[test]
    fn debounced_writes_the_last_save_once_settled_and_on_flush() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let writer = Debounced::start(path.clone(), std::time::Duration::from_millis(30));
        writer.save(b"1".to_vec());
        writer.save(b"2".to_vec());
        assert!(!path.exists());
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(std::fs::read(&path).unwrap(), b"2");
        writer.save(b"3".to_vec());
        writer.flush().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"3");
    }
}
