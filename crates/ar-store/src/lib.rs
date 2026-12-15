//! What the app keeps on disk, under the XDG base directories and never in
//! the user's repositories: settings, each repo's threads, the tool
//! calls it always allows, the file versions the operator reviewed and the
//! agents' plan usage.

pub mod automations;
pub mod bot_side;
pub mod bots;
pub mod durable;
pub mod git_content;
pub mod git_data;
pub mod git_history;
pub mod instance;
pub mod links;
pub mod mcp;
pub mod policy;
pub mod processes;
pub mod repo_lock;
pub mod reviewed;
pub mod settings;
pub mod shim;
pub mod thread_data;
pub mod threads;
pub use ar_data::ui_state;
pub mod usage;
pub mod worktree_sweep;
