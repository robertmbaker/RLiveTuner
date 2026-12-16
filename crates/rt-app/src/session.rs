//! Session hub lives in rt-agent (shared with the MCP server + AI tool
//! layer); the app consumes it through this re-export.

pub use rt_agent::hub::Session;
