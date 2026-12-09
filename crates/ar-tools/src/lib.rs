//! The tools the app gives each agent session: an MCP server
//! (`agent-hub --mcp-tools`), and how it reaches the running app.

pub mod conversation;
pub mod ipc;
pub mod mcp;
pub mod processes;
pub mod tasks;
pub mod threads;
pub mod usage;
