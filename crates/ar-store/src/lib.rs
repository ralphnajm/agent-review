//! What the app keeps on disk, under the XDG base directories and never in
//! the user's repositories: settings, each project's threads and the tool
//! calls it always allows.

pub mod durable;
pub mod policy;
pub mod settings;
pub mod threads;
