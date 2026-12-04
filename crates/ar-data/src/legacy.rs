//! One-time imports of versioned JSON files that predate the hub.

use std::io::{self, Write as _};
use std::path::Path;

use serde_json::Value;

use crate::sections::{self, Snapshot};
use crate::usage::Imported;
use crate::{Action, Actor, Hub, Refused, Tx};

pub(crate) fn version(value: &Value, supported: u64) -> io::Result<u64> {
    if !value.is_object() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a JSON object"));
    }
    let found = value.get("version").and_then(Value::as_u64).unwrap_or(0);
    if found > supported {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("version {found} is newer than {supported}")));
    }
    Ok(found)
}

struct Import<S> {
    name: &'static str,
    snapshot: Option<S>,
}

impl<S: Snapshot> Action for Import<S> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn apply(&self, tx: &mut Tx<'_>) -> Result<(), Refused> {
        if *tx.actor != Actor::App {
            return Err(Refused::NotAllowed("only the app can import legacy data".into()));
        }
        if tx.read().get::<Imported>(S::KIND).map_err(sections::refuse)?.is_none() {
            if let Some(snapshot) = &self.snapshot {
                sections::import(tx, snapshot).map_err(sections::refuse)?;
            }
            tx.put(&Imported { domain: S::KIND.into(), at: tx.now() });
        }
        Ok(())
    }
}

/// Back up the exact bytes that are decoded, then commit the rows and marker together.
pub(crate) fn import<S: Snapshot>(
    hub: &Hub,
    name: &'static str,
    file: &Path,
    data_dir: &Path,
    decode: impl FnOnce(Value) -> io::Result<S>,
) -> io::Result<()> {
    if hub.read(|read| read.get::<Imported>(S::KIND)).map_err(io::Error::other)?.is_some() {
        return Ok(());
    }
    let snapshot = match std::fs::read(file) {
        Ok(bytes) => {
            write_backup(&backup_dir(data_dir).join(file.file_name().unwrap_or_default()), &bytes)?;
            Some(decode(serde_json::from_slice(&bytes)?)?)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    hub.apply(&Actor::App, &Import { name, snapshot }).map_err(io::Error::other)?;
    Ok(())
}

/// Today's backup folder in `data_dir`: `backup-<date>`.
fn backup_dir(data_dir: &Path) -> std::path::PathBuf {
    let date = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system()).date();
    data_dir.join(format!("backup-{date}"))
}

/// Writes `bytes` to `target` whole (a temporary file renamed into place).
fn write_backup(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = target.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut backup = tempfile::NamedTempFile::new_in(dir)?;
    backup.write_all(bytes)?;
    backup.as_file().sync_all()?;
    backup.persist(target)?;
    Ok(())
}

/// Copies the folder `folder` (its files and subfolders, as they are) into
/// today's backup folder in `data_dir` (`backup-<date>/<folder name>`), before
/// a domain kept there is imported. Where it went; nothing when there's no folder.
pub fn backup_folder(folder: &Path, data_dir: &Path) -> io::Result<Option<std::path::PathBuf>> {
    if !folder.is_dir() {
        return Ok(None);
    }
    let target = backup_dir(data_dir).join(folder.file_name().unwrap_or_default());
    copy_tree(folder, &target)?;
    Ok(Some(target))
}

/// Copies the file `file` into today's backup folder in `data_dir`, as
/// `backup-<date>/<under>`, readable only by the user. Where it went;
/// nothing when there's no file.
pub fn backup_file(file: &Path, under: &Path, data_dir: &Path) -> io::Result<Option<std::path::PathBuf>> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let target = backup_dir(data_dir).join(under);
    write_backup(&target, &bytes)?;
    Ok(Some(target))
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            write_backup(&target, &std::fs::read(entry.path())?)?;
        }
    }
    Ok(())
}
