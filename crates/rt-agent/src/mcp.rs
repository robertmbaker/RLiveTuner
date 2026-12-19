//! MCP server (SPEC.md §7.2): JSON-RPC 2.0, line-delimited, hosted on
//! 127.0.0.1 (default port 7381, `RLIVETUNER_MCP_PORT` to override,
//! 0 = ephemeral for tests). Implements `initialize`, `ping`,
//! `tools/list`, `tools/call`; tool schemas come from the registry.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};

use serde_json::{Value, json};

use crate::hub::Session;
use crate::registry;

/// The server holds only a Weak handle: Session::drop still runs while
/// agents are connected (the accept loop is released via self-connect).
pub fn spawn(session: Arc<Session>, alive_ext: Arc<AtomicBool>) -> (u16, JoinHandle<()>) {
    let session = Arc::downgrade(&session);
    let want: u16 = std::env::var("RLIVETUNER_MCP_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(7381);
    let listener = TcpListener::bind(("127.0.0.1", want))
        .or_else(|_| TcpListener::bind(("127.0.0.1", 0)))
        .expect("bind MCP port");
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);

    let alive = alive_ext; // owned by Session; Drop clears it, then self-connects
    let alive_t = alive.clone();
    th("rt-mcp", move || {
        let conns: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let last = std::time::Instant::now();
        loop {
            if !alive_t.load(Ordering::Relaxed) {
                break;
            }
            let (sock, _peer) = match listener.accept() {
                Ok(v) => v,
                Err(_) if !alive_t.load(Ordering::Relaxed) => break,
                Err(_) => {
                    thread::sleep(std::time::Duration::from_millis(50));
                    continue;
                }
            };
            // the Drop path connects once to unblock accept()
            if !alive_t.load(Ordering::Relaxed) {
                break;
            }
            let s = session.clone();
            let a = alive_t.clone();
            let h = th("rt-mcp-conn", move || handle_conn(sock, &s, &a));
            let mut c = conns.lock().unwrap();
            c.retain(|j| !j.is_finished());
            if let Some(h) = h {
                c.push(h);
            }
            let _ = last;
        }
    })
    .map(|h| (port, h))
    .unwrap()
}

fn th(name: &str, f: impl FnOnce() + Send + 'static) -> Option<JoinHandle<()>> {
    thread::Builder::new().name(name.into()).spawn(f).ok()
}

fn handle_conn(mut sock: TcpStream, s: &Weak<Session>, alive: &AtomicBool) {
    let _ = sock.set_read_timeout(Some(std::time::Duration::from_millis(250)));
    let mut reader = BufReader::new(sock.try_clone().expect("clone sock"));
    let mut line = String::new();
    loop {
        if !alive.load(Ordering::Relaxed) {
            break;
        }
        // NOTE: do NOT clear `line` here. On a read timeout, read_line has
        // already pushed any partial line into it; clearing would drop that
        // fragment and desync the stream (spurious parse errors shift
        // request/response alignment). Clear only after a full line.
        match reader.read_line(&mut line) {
            Ok(0) => break, // peer closed
            Ok(_) => {}
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(_) => break,
        }
        let payload = std::mem::take(&mut line);
        let line = payload.trim();
        if line.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                // Not an MCP client. A web page can make a browser post to this
                // port: its headers end up here, and its body must not run.
                let _ = writeln!(sock, "{}", err(Value::Null, -32700, "parse error"));
                break;
            }
        };
        // Held for this request only: an idle client must not keep the
        // session, and the recording it is writing, alive.
        let Some(session) = s.upgrade() else { break };
        let resp = dispatch(&req, &session);
        drop(session);
        if let Some(r) = resp {
            if writeln!(sock, "{r}").is_err() {
                break;
            }
        }
    }
}

/// Pure JSON-RPC dispatch (unit-tested without sockets).
pub fn dispatch(req: &Value, s: &Session) -> Option<Value> {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let is_request = req.get("id").is_some();
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {"listChanged": false}},
            "serverInfo": {"name": "rlivetuner", "version": env!("CARGO_PKG_VERSION")},
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": registry::tools().iter().map(|t| json!({
            "name": t.name, "description": t.desc, "inputSchema": t.schema,
        })).collect::<Vec<_>>()})),
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match registry::call(s, name, &args, "agent") {
                Ok(v) => Ok(json!({
                    "content": [{"type": "text", "text": v.to_string()}],
                    "isError": false,
                })),
                Err(e) => Ok(json!({
                    "content": [{"type": "text", "text": e}],
                    "isError": true,
                })),
            }
        }
        "notifications/initialized" => Ok(serde_json::Value::Null), // notification, no reply
        other => Err(format!("method not found: {other}")),
    };
    if !is_request && result.is_ok() {
        return None;
    }
    Some(match result {
        Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
        Err(e) => err(id, -32601, &e),
    })
}

fn err(id: Value, code: i32, msg: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}
