//! The `agent-hub` a bot's scripts and sessions find first on their `PATH`: a small program that
//! runs the app's binary. The binary's path changes (an `AppImage` mounts somewhere new at every
//! start), so the app rewrites the shim at every start with the path it runs from now.

use std::path::{Path, PathBuf};

use crate::durable;
use crate::settings;

/// Where the shim lives: a folder of the app's data that goes first on a bot's `PATH`.
pub fn bin_dir() -> PathBuf {
    settings::data_dir().join("bin")
}

/// The shim's file name on this system.
pub const NAME: &str = if cfg!(windows) { "agent-hub.cmd" } else { "agent-hub" };

/// Writes the shim in `dir`, running `program`; the shim's path.
///
/// # Errors
/// When the folder or the file can't be written.
pub fn write(dir: &Path, program: &Path) -> std::io::Result<PathBuf> {
    let path = dir.join(NAME);
    durable::write_atomic(&path, script(program).as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(path)
}

/// What the shim says.
fn script(program: &Path) -> String {
    let program = program.display().to_string();
    if cfg!(windows) {
        format!("@\"{program}\" %*\r\n")
    } else {
        format!("#!/bin/sh\nexec '{}' \"$@\"\n", program.replace('\'', r"'\''"))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn the_shim_runs_the_binary_with_its_arguments_and_is_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        // A path with a quote and a space still runs.
        let first = dir.path().join("it's here");
        std::fs::create_dir_all(&first).unwrap();
        let program = first.join("app");
        std::fs::write(&program, "#!/bin/sh\necho first \"$@\"\n").unwrap();
        std::fs::set_permissions(&program, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let shim = write(&dir.path().join("bin"), &program).unwrap();
        let run =
            |shim: &Path| String::from_utf8(Command::new(shim).args(["call", "a b"]).output().unwrap().stdout).unwrap();
        assert_eq!(run(&shim), "first call a b\n");
        // The next start runs from somewhere else.
        let second = dir.path().join("second");
        std::fs::write(&second, "#!/bin/sh\necho second\n").unwrap();
        std::fs::set_permissions(&second, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert_eq!(run(&write(&dir.path().join("bin"), &second).unwrap()), "second\n");
    }
}
