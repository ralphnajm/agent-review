//! The tools the app gives each agent session: an MCP server
//! (`agent-hub --mcp-tools`), and how it reaches the running app; and the
//! gateway to the user's own MCP servers (`agent-hub --mcp-gateway`).

pub mod cli;
pub mod conversation;
mod documents;
pub mod gateway;
pub mod integrations;
pub mod ipc;
pub mod keys;
pub mod mcp;
pub mod processes;
mod projects;
pub mod settings;
pub mod tasks;
pub mod threads;
pub mod usage;
