//! GitTerm's managed browser: the CDP controller, the agent-browser engine
//! and the loopback browser MCP server, shared by the desktop hosts.

pub mod agent_browser;
pub mod browser_control;
pub mod browser_engine;
pub mod browser_mcp;

mod browser_recording;
