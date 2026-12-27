//! GitTerm's managed browser: the CDP controller, the agent-browser engine
//! and the loopback browser MCP server, shared by the desktop hosts.

#[cfg(feature = "agent-host")]
pub mod agent_browser;
pub mod browser_control;
#[cfg(feature = "agent-host")]
pub mod browser_engine;
pub mod browser_mcp;

#[cfg(feature = "agent-host")]
mod browser_recording;
