//! The user's projects, found from where they used their agents.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ar_agents::AgentKind;
use ar_repo::git;

/// The projects the user worked on with `agents`, most recently used first.
pub fn discover(agents: &[AgentKind]) -> Vec<PathBuf> {
    let Some(home) = std::env::home_dir() else { return Vec::new() };
    let used = agents
        .iter()
        .filter_map(|agent| crate::agents::adapter(*agent))
        .flat_map(|adapter| adapter.used_folders(&home))
        .collect();
    let temporary = [std::env::temp_dir(), PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    projects(used, &home, &temporary, git::main_checkout)
}

/// The projects among the `used` folders: each repository's main checkout,
/// once, for folders that still exist and aren't temporary or tool folders.
fn projects(
    used: Vec<(PathBuf, u64)>,
    home: &Path,
    temporary: &[PathBuf],
    main_checkout: impl Fn(&Path) -> Option<PathBuf>,
) -> Vec<PathBuf> {
    let mut last_used: HashMap<PathBuf, u64> = HashMap::new();
    for (folder, time) in used {
        let Ok(folder) = folder.canonicalize() else { continue };
        if !folder.is_dir() || is_ignored(&folder, home, temporary) {
            continue;
        }
        let project = match main_checkout(&folder) {
            Some(checkout) if !is_ignored(&checkout, home, temporary) => checkout,
            Some(_) => continue,
            // Folders right in the home folder, such as Documents, aren't projects.
            None if folder.parent() == Some(home) => continue,
            None => folder,
        };
        let last = last_used.entry(project).or_default();
        *last = (*last).max(time);
    }
    let mut projects: Vec<_> = last_used.into_iter().collect();
    projects.sort_by(|(a, a_time), (b, b_time)| b_time.cmp(a_time).then_with(|| a.cmp(b)));
    projects.into_iter().map(|(path, _)| path).collect()
}

/// The home folder itself, temporary folders, and hidden folders such as
/// tools' scratch space.
fn is_ignored(folder: &Path, home: &Path, temporary: &[PathBuf]) -> bool {
    if folder == home || temporary.iter().any(|temp| folder.starts_with(temp)) {
        return true;
    }
    let inside_home = folder.strip_prefix(home).unwrap_or(folder);
    inside_home.components().any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_each_repository_once_most_recent_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (home, temp) = (root.join("home"), root.join("temp"));
        let folders = [
            "home/code/app",
            "home/code/app/src",
            "home/worktrees/app-fix",
            "home/code/notes",
            "home/Documents",
            "home/.tool/scratch",
            "temp/scratch",
        ];
        for folder in folders {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let app = home.join("code/app");
        let main_checkout = |path: &Path| {
            let app = app.clone();
            (path.starts_with(&app) || path.ends_with("app-fix")).then_some(app)
        };
        let used = vec![
            (app.join("src"), 5),
            (home.join("worktrees/app-fix"), 30),
            (home.join("code/notes"), 20),
            (home.join("code/gone"), 40),
            (home.join("Documents"), 50),
            (home.join(".tool/scratch"), 60),
            (temp.join("scratch"), 70),
            (home.clone(), 80),
            (app.clone(), 0),
        ];
        assert_eq!(projects(used, &home, &[temp], main_checkout), [app, home.join("code/notes")]);
    }
}
