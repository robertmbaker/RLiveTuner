//! AI-first layer per SPEC.md §7: tool registry (single source of truth),
//! MCP server (JSON-RPC 2.0 over TCP), OpenAI-compatible agent client,
//! and the shared `Session` hub that both the UI and the agents drive.

mod args;
mod diagnostics;
mod flash_backup;
mod flash_write;
pub mod history;
pub mod hub;
mod log_tools;
mod map_edit;
pub mod mcp;
pub mod policy;
pub mod provider;
pub mod registry;
mod rom_compare;
pub mod tune_assist;
