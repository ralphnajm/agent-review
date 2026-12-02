//! What the app keeps on disk, under the XDG base directories and never in
//! the user's repositories: settings, each project's threads, the tool
//! calls it always allows, the file versions the operator reviewed and the
//! agents' plan usage.

pub mod agent_cache;
pub mod automations;
pub mod bots;
pub mod durable;
pub mod instance;
pub mod policy;
pub mod reviewed;
pub mod settings;
pub mod threads;
pub mod ui_state;
pub mod usage;
