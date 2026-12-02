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
            let date = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system()).date();
            let dir = data_dir.join(format!("backup-{date}"));
            std::fs::create_dir_all(&dir)?;
            let mut backup = tempfile::NamedTempFile::new_in(&dir)?;
            backup.write_all(&bytes)?;
            backup.as_file().sync_all()?;
            backup.persist(dir.join(file.file_name().unwrap_or_default()))?;
            Some(decode(serde_json::from_slice(&bytes)?)?)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    hub.apply(&Actor::App, &Import { name, snapshot }).map_err(io::Error::other)?;
    Ok(())
}
