//! JSON-RPC 2.0 over newline-delimited stdio, and the MCP methods on top of it.
//!
//! `tools/call` runs on its own thread so a call that blocks (a confirm card waiting
//! for the human) never stops `session_status` or `session_stop` from being answered.
//! Every response is written as one line under a lock, so concurrent replies never
//! interleave.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use serde_json::{Value, json};

use crate::tools::Tools;

/// MCP protocol revisions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;

const INSTRUCTIONS: &str = "vardoger controls this computer's real mouse and keyboard through a \
local safety daemon. Workflow: desktop_observe (screenshot) -> decide -> desktop_act (one action) \
-> desktop_observe again to check the result. Coordinates are screenshot pixels of the latest \
observation unless you pass coords=\"logical\". Mark anything that sends, submits, deletes, buys, \
or is hard to undo as risk=\"confirm_required\": the human must then click Confirm on the screen; \
you cannot approve it. If a result says the user took over (paused_by_human) or stopped the \
session, stop acting and wait for the user; call session_resume only when they ask you to continue.";

/// One parsed message from the client.
enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
    },
    /// A response to something we sent (we never send requests) or junk with an id.
    Ignored,
}

fn classify(msg: Value) -> Result<Incoming, Value> {
    let Value::Object(mut obj) = msg else {
        return Err(error_response(
            &Value::Null,
            INVALID_REQUEST,
            "message must be a JSON object",
        ));
    };
    let id = obj.remove("id");
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(error_response(
            id.as_ref().unwrap_or(&Value::Null),
            INVALID_REQUEST,
            "jsonrpc must be \"2.0\"",
        ));
    }
    let Some(method) = obj.get("method").and_then(Value::as_str).map(str::to_owned) else {
        return Ok(Incoming::Ignored);
    };
    let params = obj.remove("params").unwrap_or(Value::Null);
    Ok(match id {
        Some(id @ (Value::String(_) | Value::Number(_))) => {
            Incoming::Request { id, method, params }
        }
        Some(_) => {
            return Err(error_response(
                &Value::Null,
                INVALID_REQUEST,
                "id must be a string or number",
            ));
        }
        None => Incoming::Notification { method },
    })
}

pub fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn result_response(id: &Value, result: Value) -> Value {
    let mut msg = serde_json::Map::new();
    msg.insert("jsonrpc".into(), json!("2.0"));
    msg.insert("id".into(), id.clone());
    msg.insert("result".into(), result);
    Value::Object(msg)
}

/// Serializes writes so each message is exactly one line.
struct Out<W> {
    w: Mutex<W>,
}

impl<W: Write> Out<W> {
    fn send(&self, msg: &Value) {
        let mut w = self.w.lock().unwrap_or_else(PoisonError::into_inner);
        // serde_json escapes newlines inside strings, so this is one line.
        let line = msg.to_string();
        if writeln!(w, "{line}").and_then(|()| w.flush()).is_err() {
            tracing::warn!("client stdout closed; dropping a reply");
        }
    }
}

fn initialize(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = requested
        .and_then(|v| PROTOCOL_VERSIONS.iter().find(|s| **s == v))
        .copied()
        .unwrap_or(PROTOCOL_VERSIONS[0]);
    tracing::info!(requested, version, "initialize");
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "vardoger", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS,
    })
}

/// Handle one request synchronously. `tools/call` is dispatched by the caller.
fn handle_request(tools: &Tools, id: &Value, method: &str, params: &Value) -> Value {
    match method {
        "initialize" => result_response(id, initialize(params)),
        "ping" => result_response(id, json!({})),
        "tools/list" => result_response(id, json!({ "tools": crate::schema::tool_list() })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return error_response(id, INVALID_PARAMS, "tools/call needs a tool name");
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tools.call(name, &args) {
                Some(result) => result_response(id, result),
                None => error_response(id, INVALID_PARAMS, &format!("unknown tool: {name}")),
            }
        }
        _ => error_response(id, METHOD_NOT_FOUND, &format!("method not found: {method}")),
    }
}

/// Process one decoded message. Returns its response, if it gets one.
fn handle_message<W: Write + Send + 'static>(
    tools: &Arc<Tools>,
    out: &Arc<Out<W>>,
    msg: Value,
    threads: &mut Vec<JoinHandle<()>>,
    allow_async: bool,
) -> Option<Value> {
    match classify(msg) {
        Err(response) => Some(response),
        Ok(Incoming::Ignored) => None,
        Ok(Incoming::Notification { method }) => {
            tracing::debug!(%method, "notification");
            None
        }
        Ok(Incoming::Request { id, method, params }) if method == "tools/call" && allow_async => {
            let tools = Arc::clone(tools);
            let out = Arc::clone(out);
            let spawned = std::thread::Builder::new()
                .name("vardoger-mcp-call".into())
                .spawn(move || out.send(&handle_request(&tools, &id, &method, &params)));
            match spawned {
                Ok(handle) => {
                    threads.retain(|t| !t.is_finished());
                    threads.push(handle);
                    None
                }
                Err(e) => {
                    tracing::error!(error = %e, "could not spawn a tool thread");
                    Some(error_response(&Value::Null, INVALID_REQUEST, "server busy"))
                }
            }
        }
        Ok(Incoming::Request { id, method, params }) => {
            Some(handle_request(tools, &id, &method, &params))
        }
    }
}

/// Serve MCP over `input`/`output` until `input` reaches EOF (the client went away).
///
/// On EOF the session is stopped (releasing any held input and abandoning an open
/// confirm card), and in-flight tool calls are allowed to finish before returning.
pub fn serve<R: BufRead, W: Write + Send + 'static>(tools: &Arc<Tools>, input: R, output: W) {
    let out = Arc::new(Out {
        w: Mutex::new(output),
    });
    let mut threads = Vec::new();
    for line in input.lines() {
        let line = match line {
            Ok(l) => l,
            Err(e) => {
                tracing::error!(error = %e, "reading stdin failed");
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Err(e) => Some(error_response(
                &Value::Null,
                PARSE_ERROR,
                &format!("parse error: {e}"),
            )),
            Ok(Value::Array(batch)) if batch.is_empty() => {
                Some(error_response(&Value::Null, INVALID_REQUEST, "empty batch"))
            }
            Ok(Value::Array(batch)) => {
                // Batches (2025-03-26) are answered as a batch, so run them inline.
                let replies: Vec<Value> = batch
                    .into_iter()
                    .filter_map(|m| handle_message(tools, &out, m, &mut threads, false))
                    .collect();
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            Ok(msg) => handle_message(tools, &out, msg, &mut threads, true),
        };
        if let Some(reply) = reply {
            out.send(&reply);
        }
    }
    tracing::info!("client disconnected; stopping the session");
    tools.shutdown();
    for t in threads {
        let _ = t.join();
    }
}
