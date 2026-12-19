//! Action-tool policy + audit trail (SPEC.md §7.1).

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use serde_json::Value;

/// How agent-initiated action tools are treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// agent may only call read tools
    ReadOnly,
    /// every agent action tool becomes a UI confirmation card first
    Confirm,
    /// agent actions execute immediately (explicit per-session opt-in)
    Unattended,
}

impl Policy {
    pub fn from_u8(v: u8) -> Policy {
        match v {
            0 => Policy::ReadOnly,
            2 => Policy::Unattended,
            _ => Policy::Confirm,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Policy::ReadOnly => "read-only",
            Policy::Confirm => "confirm",
            Policy::Unattended => "unattended",
        }
    }
}

/// A queued agent action awaiting a human decision.
#[derive(Debug, Clone)]
pub struct Confirmation {
    pub id: u64,
    pub tool: String,
    pub args: Value,
    pub caller: String,
}

/// Append one audit record (jsonl) — every action-tool execution, from
/// any caller, lands here (SPEC.md §7.1).
pub fn audit(path: &Path, caller: &str, tool: &str, args: &Value, outcome: &str) {
    let rec = serde_json::json!({
        "ts": chrono::Local::now().to_rfc3339(),
        "caller": caller,
        "tool": tool,
        "args": args,
        "outcome": outcome,
    });
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        // One write, so that records of concurrent callers cannot mix.
        let _ = f.write_all(format!("{rec}\n").as_bytes());
    }
}
