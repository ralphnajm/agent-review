//! One app at a time: the running app holds a lock on `app.lock` in its state
//! folder, with its process id in it, so a second launch finds it, asks it to
//! come to the front, and leaves its files alone.

use std::fs::{File, TryLockError};
use std::io::{Read as _, Seek as _, Write as _};
use std::path::Path;

/// Whether this process is the app's one instance.
#[derive(Debug)]
pub enum Instance {
    /// It is; the lock holds as long as this lives.
    First(InstanceLock),
    /// Another instance runs: its process id, when it could be read.
    Running { pid: Option<u32> },
}

/// The lock of the running instance; dropped when the process ends.
#[derive(Debug)]
pub struct InstanceLock {
    _file: File,
}

/// Takes the instance lock in `dir`, or finds who holds it. Errors only when
/// the lock can't be made at all (no folder, no space), when the caller goes on alone.
pub fn claim(dir: &Path) -> std::io::Result<Instance> {
    std::fs::create_dir_all(dir)?;
    let mut file =
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(dir.join("app.lock"))?;
    match file.try_lock() {
        Ok(()) => {
            file.set_len(0)?;
            file.rewind()?;
            write!(file, "{}", std::process::id())?;
            file.sync_data()?;
            Ok(Instance::First(InstanceLock { _file: file }))
        }
        Err(TryLockError::WouldBlock) => {
            let mut text = String::new();
            let pid = file.read_to_string(&mut text).ok().and_then(|_| text.trim().parse().ok());
            Ok(Instance::Running { pid })
        }
        Err(TryLockError::Error(err)) => Err(err),
    }
}
