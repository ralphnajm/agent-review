//! What the app keeps on disk, under the XDG base directories and never in
//! the user's repositories: settings, and each project's threads.

pub mod durable;
pub mod settings;
pub mod threads;
