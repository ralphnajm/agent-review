//! Git repositories, diffs and workspaces, through the `git` command-line
//! tool, with `--no-optional-locks` so reading never touches the index.

pub mod align;
pub mod changes;
pub mod diff;
pub mod files;
pub mod fuzzy;
pub mod git;
pub mod hash;
pub mod links;
pub mod pinned;
pub mod review;
pub mod split;
pub mod watcher;
pub mod worktree;
