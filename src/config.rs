//! Build-time constants.

pub const APP_ID: &str = "io.github.ralphnajm.AgentHub";
pub const APP_NAME: &str = "Agent Hub";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const BUILD: &str = concat!(env!("CARGO_PKG_VERSION"), env!("AGENT_HUB_REVISION"));
pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
