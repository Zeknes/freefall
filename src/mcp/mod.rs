//! Native Linux Model Context Protocol (MCP) stdio JSON-RPC 2.0 server.
//!
//! Exposes high-level desktop inspection, click-through screen annotation,
//! gated desktop operation, and Android (native App HTTP/adb-forward + pure ADB)
//! control tools over standard newline-delimited JSON-RPC 2.0 stdio framing
//! while isolating all diagnostic logs away from stdout.

pub mod android_app;
pub mod linux_env;
pub mod manager;

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::options::Options;
use manager::{
    ConfirmArgs, DEFAULT_ANNOTATE_KEEP_INK_SECS, DEFAULT_TIMEOUT_SECS, MAX_KEEP_INK_SECS,
    MAX_TIMEOUT_SECS, MIN_TIMEOUT_SECS, McpManager, RunRequest, StatusArgs, StopArgs,
};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";

const ERR_PARSE: i64 = -32700;
const ERR_INVALID_REQUEST: i64 = -32600;
const ERR_METHOD_NOT_FOUND: i64 = -32601;
const ERR_INVALID_PARAMS: i64 = -32602;
const ERR_INTERNAL: i64 = -32603;

/// Exclusive handle to the original process stdout file descriptor.
///
/// Created with `O_CLOEXEC` while fd 1 is redirected to stderr so no internal
/// `println!`, third-party library, or child process can ever pollute the MCP
/// JSON-RPC stdout stream.
pub struct McpStdout {
    #[cfg(target_os = "linux")]
    file: std::fs::File,
}

#[cfg(target_os = "linux")]
pub fn claim_mcp_stdout() -> Result<McpStdout> {
    let dup_fd = rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdout(), 3)
        .context("Duplicating stdout file descriptor for MCP stdio transport")?;
    rustix::stdio::dup2_stdout(rustix::stdio::stderr())
        .context("Redirecting diagnostic stdout to stderr for MCP mode")?;
    Ok(McpStdout {
        file: std::fs::File::from(dup_fd),
    })
}

#[cfg(not(target_os = "linux"))]
pub fn claim_mcp_stdout() -> Result<McpStdout> {
    anyhow::bail!("freefall mcp is only supported on Linux")
}

#[cfg(target_os = "linux")]
pub async fn run_stdio(opts: Options, stdout: McpStdout) -> Result<()> {
    use std::io::BufRead;

    let (lines_tx, lines_rx) = mpsc::channel::<String>(64);
    // Dedicated OS thread so blocking stdin reads never block Tokio shutdown on SIGINT/SIGTERM.
    std::thread::Builder::new()
        .name("mcp-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut reader = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_owned();
                        if lines_tx.blocking_send(trimmed).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        eprintln!("[MCP] stdin read error: {err}");
                        break;
                    }
                }
            }
        })
        .context("Spawning MCP stdin reader thread")?;

    let shutdown = CancellationToken::new();
    let signal_cancel = shutdown.clone();
    tokio::spawn(async move {
        if crate::interrupt().await.is_ok() {
            signal_cancel.cancel();
        }
    });

    let writer = tokio::fs::File::from_std(stdout.file);
    let manager = McpManager::new(opts);
    serve_channel(lines_rx, writer, shutdown, manager).await
}

#[cfg(not(target_os = "linux"))]
pub async fn run_stdio(_opts: Options, _stdout: McpStdout) -> Result<()> {
    anyhow::bail!("freefall mcp is only supported on Linux")
}

/// Serve MCP JSON-RPC 2.0 over arbitrary async reader/writer streams (used by tests).
pub async fn serve_io<R, W>(
    mut reader: R,
    writer: W,
    shutdown: CancellationToken,
    manager: Arc<McpManager>,
) -> Result<()>
where
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (lines_tx, lines_rx) = mpsc::channel::<String>(64);
    let read_task = tokio::spawn(async move {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_owned();
                    if lines_tx.send(trimmed).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let res = serve_channel(lines_rx, writer, shutdown, manager).await;
    read_task.abort();
    res
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn tool_call_result(payload: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_owned());
    json!({
        "content": [
            {
                "type": "text",
                "text": text,
            }
        ],
        "structuredContent": payload,
        "isError": is_error,
    })
}

fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    if let Some(req) = requested
        && let Some(&matched) = SUPPORTED_PROTOCOL_VERSIONS.iter().find(|&&v| v == req)
    {
        return matched;
    }
    DEFAULT_PROTOCOL_VERSION
}

pub fn tool_definitions() -> Value {
    json!({
        "tools": [
            {
                "name": "freefall_run",
                "description": "Start a Freefall Skydive session on demand (Linux desktop, zero-network Android ADB, or native Android Freefall App over LAN/adb-forward), execute a goal under the chosen safety mode, and automatically disconnect WebRTC on completion, timeout, or error. Only pauses when mode='operate' and auto_confirm=false triggers a confirmation prompt (resume via freefall_confirm).",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["goal"],
                    "properties": {
                        "goal": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Instruction or question for Freefall to execute on the target screen."
                        },
                        "target": {
                            "type": "string",
                            "enum": ["linux", "android-adb", "android-app"],
                            "default": "linux",
                            "description": "Target device: 'linux' (default, local Linux desktop), 'android-adb' (pure USB/wireless ADB fallback, no phone network or app required), or 'android-app' (native Android Freefall App control HTTP API over LAN or adb-forward USB tunnel)."
                        },
                        "serial": {
                            "type": "string",
                            "description": "Optional ADB device serial when target='android-adb' (also accepted as 'adb_serial')."
                        },
                        "adb_serial": {
                            "type": "string",
                            "description": "Alias for 'serial' when target='android-adb'."
                        },
                        "endpoint": {
                            "type": "string",
                            "description": "Android App control endpoint when target='android-app': 'http://host:port' or 'adb-forward:<serial>[:18765]' (falls back to FREEFALL_ANDROID_APP_ENDPOINT)."
                        },
                        "token": {
                            "type": "string",
                            "description": "Optional Bearer token for target='android-app' (falls back to FREEFALL_ANDROID_APP_TOKEN)."
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["inspect", "annotate", "operate"],
                            "default": "inspect",
                            "description": "Safety mode: 'inspect' (default, read-only screen Q&A with input & overlay drawing blocked), 'annotate' (draw click-through transparent annotations on screen with mouse/keyboard input blocked), or 'operate' (full control with confirmation gating when auto_confirm=false)."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "minimum": MIN_TIMEOUT_SECS,
                            "maximum": MAX_TIMEOUT_SECS,
                            "default": DEFAULT_TIMEOUT_SECS,
                            "description": "Maximum seconds to wait before forcibly disconnecting the session."
                        },
                        "auto_confirm": {
                            "type": "boolean",
                            "default": false,
                            "description": "Only applies to mode='operate'. When false (default), high-risk confirmation prompts pause and return status='needs_confirmation' for freefall_confirm. When true, confirmations are automatically approved."
                        },
                        "keep_ink_secs": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": MAX_KEEP_INK_SECS,
                            "default": DEFAULT_ANNOTATE_KEEP_INK_SECS,
                            "description": "Only applies to mode='annotate'. Seconds to keep drawn transparent overlay annotations visible after the WebRTC session disconnects (0 clears immediately)."
                        }
                    }
                }
            },
            {
                "name": "freefall_confirm",
                "description": "Approve or deny a pending confirmation prompt from a paused freefall_run session (Linux, android-adb, or android-app), sending Skydive's confirm_result and continuing until completion, another confirmation, or timeout.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["session_id", "allow"],
                    "properties": {
                        "session_id": {
                            "type": "string",
                            "minLength": 1,
                            "description": "Session ID returned by freefall_run with status='needs_confirmation'."
                        },
                        "allow": {
                            "type": "boolean",
                            "description": "true to allow the requested action and continue, false to deny and cancel it."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "minimum": MIN_TIMEOUT_SECS,
                            "maximum": MAX_TIMEOUT_SECS,
                            "default": DEFAULT_TIMEOUT_SECS,
                            "description": "Maximum seconds to wait after delivering the confirmation decision."
                        }
                    }
                }
            },
            {
                "name": "freefall_status",
                "description": "Inspect Freefall version, ChatGPT/Codex credential readiness, Linux Wayland/X11 display environment, connected ADB Android devices, optional Android Freefall App endpoint reachability, and active MCP session state without starting a WebRTC session.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "endpoint": {
                            "type": "string",
                            "description": "Optional Android App endpoint ('http://host:port' or 'adb-forward:<serial>[:18765]') to probe /status."
                        },
                        "token": {
                            "type": "string",
                            "description": "Optional Bearer token for probing the Android App endpoint."
                        }
                    }
                }
            },
            {
                "name": "freefall_stop",
                "description": "Emergency kill switch: immediately disconnect any active or pending-confirmation Freefall session, release held inputs, clear transparent overlay annotations, and optionally stop a remote Android App endpoint.",
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "endpoint": {
                            "type": "string",
                            "description": "Optional Android App endpoint to send POST /stop to in addition to stopping local/active sessions."
                        },
                        "token": {
                            "type": "string",
                            "description": "Optional Bearer token for the remote Android App endpoint."
                        }
                    }
                }
            }
        ]
    })
}

fn id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) => Some(format!("s:{s}")),
        Value::Number(n) => Some(format!("n:{n}")),
        _ => None,
    }
}

async fn serve_channel<W>(
    mut lines_rx: mpsc::Receiver<String>,
    mut writer: W,
    shutdown: CancellationToken,
    manager: Arc<McpManager>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            writer.write_all(frame.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
        Ok::<(), std::io::Error>(())
    });

    let send_json = |tx: &mpsc::UnboundedSender<String>, value: &Value| {
        if let Ok(encoded) = serde_json::to_string(value) {
            let _ = tx.send(encoded);
        }
    };

    let in_flight: Arc<Mutex<HashMap<String, CancellationToken>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let mut tasks = JoinSet::new();
    let mut aborted_by_signal = false;

    loop {
        let line = tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                aborted_by_signal = true;
                break;
            }
            maybe_line = lines_rx.recv() => {
                match maybe_line {
                    Some(line) => line,
                    None => break,
                }
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                send_json(
                    &out_tx,
                    &jsonrpc_error(Value::Null, ERR_PARSE, format!("Parse error: {err}")),
                );
                continue;
            }
        };

        let Some(obj) = parsed.as_object() else {
            send_json(
                &out_tx,
                &jsonrpc_error(
                    Value::Null,
                    ERR_INVALID_REQUEST,
                    "Invalid Request: expected a JSON object",
                ),
            );
            continue;
        };

        let has_id = obj.contains_key("id");
        let id = obj.get("id").cloned().unwrap_or(Value::Null);

        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            if has_id {
                send_json(
                    &out_tx,
                    &jsonrpc_error(
                        id,
                        ERR_INVALID_REQUEST,
                        "Invalid Request: 'jsonrpc' must be '2.0'",
                    ),
                );
            }
            continue;
        }

        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            if has_id {
                send_json(
                    &out_tx,
                    &jsonrpc_error(
                        id,
                        ERR_INVALID_REQUEST,
                        "Invalid Request: missing string 'method'",
                    ),
                );
            }
            continue;
        };

        let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications (no `id` field) must never elicit a response.
        if !has_id {
            if method == "notifications/cancelled"
                && let Some(req_id) = params.get("requestId").and_then(id_key)
                && let Some(token) = in_flight.lock().unwrap().get(&req_id).cloned()
            {
                token.cancel();
            }
            continue;
        }

        match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str);
                let negotiated = negotiate_protocol_version(requested);
                let result = json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        }
                    },
                    "serverInfo": {
                        "name": "freefall",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": "Freefall Linux & Android MCP server. Starts a Skydive WebRTC session on demand and disconnects immediately on completion. Supports target='linux' (default, with SSH Wayland/D-Bus auto-discovery), target='android-adb' (pure USB/wireless ADB without phone network), and target='android-app' (native Android Freefall App over LAN or adb-forward USB tunnel). Default mode='inspect' is read-only; mode='annotate' draws transparent screen annotations without input; mode='operate' controls the target and pauses for freefall_confirm when auto_confirm=false."
                });
                send_json(&out_tx, &jsonrpc_result(id, result));
            }
            "ping" => {
                send_json(&out_tx, &jsonrpc_result(id, json!({})));
            }
            "tools/list" => {
                send_json(&out_tx, &jsonrpc_result(id, tool_definitions()));
            }
            "tools/call" => {
                let Some(tool_name) = params.get("name").and_then(Value::as_str) else {
                    send_json(
                        &out_tx,
                        &jsonrpc_error(id, ERR_INVALID_PARAMS, "Missing string parameter 'name'"),
                    );
                    continue;
                };
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));

                enum ParsedTool {
                    Run(RunRequest),
                    Confirm(ConfirmArgs),
                    Status(StatusArgs),
                    Stop(StopArgs),
                }

                let parsed_tool = match tool_name {
                    "freefall_run" => match RunRequest::from_args(&arguments) {
                        Ok(req) => ParsedTool::Run(req),
                        Err(err) => {
                            send_json(
                                &out_tx,
                                &jsonrpc_error(id, ERR_INVALID_PARAMS, err.to_string()),
                            );
                            continue;
                        }
                    },
                    "freefall_confirm" => match ConfirmArgs::from_args(&arguments) {
                        Ok(args) => ParsedTool::Confirm(args),
                        Err(err) => {
                            send_json(
                                &out_tx,
                                &jsonrpc_error(id, ERR_INVALID_PARAMS, err.to_string()),
                            );
                            continue;
                        }
                    },
                    "freefall_status" => match StatusArgs::from_args(&arguments) {
                        Ok(args) => ParsedTool::Status(args),
                        Err(err) => {
                            send_json(
                                &out_tx,
                                &jsonrpc_error(id, ERR_INVALID_PARAMS, err.to_string()),
                            );
                            continue;
                        }
                    },
                    "freefall_stop" => match StopArgs::from_args(&arguments) {
                        Ok(args) => ParsedTool::Stop(args),
                        Err(err) => {
                            send_json(
                                &out_tx,
                                &jsonrpc_error(id, ERR_INVALID_PARAMS, err.to_string()),
                            );
                            continue;
                        }
                    },
                    unknown => {
                        send_json(
                            &out_tx,
                            &jsonrpc_error(
                                id,
                                ERR_INVALID_PARAMS,
                                format!("Unknown tool '{unknown}'"),
                            ),
                        );
                        continue;
                    }
                };

                let req_cancel = CancellationToken::new();
                let key = id_key(&id);
                if let Some(ref k) = key {
                    in_flight
                        .lock()
                        .unwrap()
                        .insert(k.clone(), req_cancel.clone());
                }

                let mgr = Arc::clone(&manager);
                let tx = out_tx.clone();
                let in_flight_clone = Arc::clone(&in_flight);
                tasks.spawn(async move {
                    let response = match parsed_tool {
                        ParsedTool::Run(req) => match mgr.run(req, req_cancel).await {
                            Ok(res) => {
                                let is_err = res.is_error();
                                match serde_json::to_value(&res) {
                                    Ok(val) => jsonrpc_result(id, tool_call_result(&val, is_err)),
                                    Err(e) => jsonrpc_error(id, ERR_INTERNAL, e.to_string()),
                                }
                            }
                            Err(err) => {
                                let payload = json!({
                                    "status": "error",
                                    "error": crate::auth::redact_known_secrets(&format!("{err:#}")),
                                });
                                jsonrpc_result(id, tool_call_result(&payload, true))
                            }
                        },
                        ParsedTool::Confirm(args) => match mgr.confirm(args, req_cancel).await {
                            Ok(res) => {
                                let is_err = res.is_error();
                                match serde_json::to_value(&res) {
                                    Ok(val) => jsonrpc_result(id, tool_call_result(&val, is_err)),
                                    Err(e) => jsonrpc_error(id, ERR_INTERNAL, e.to_string()),
                                }
                            }
                            Err(err) => {
                                let payload = json!({
                                    "status": "error",
                                    "error": crate::auth::redact_known_secrets(&format!("{err:#}")),
                                });
                                jsonrpc_result(id, tool_call_result(&payload, true))
                            }
                        },
                        ParsedTool::Status(args) => {
                            let payload = mgr.status(args).await;
                            jsonrpc_result(id, tool_call_result(&payload, false))
                        }
                        ParsedTool::Stop(args) => {
                            let res = mgr.stop_all(args).await;
                            match serde_json::to_value(&res) {
                                Ok(val) => jsonrpc_result(id, tool_call_result(&val, false)),
                                Err(e) => jsonrpc_error(id, ERR_INTERNAL, e.to_string()),
                            }
                        }
                    };
                    if let Some(ref k) = key {
                        in_flight_clone.lock().unwrap().remove(k);
                    }
                    if let Ok(encoded) = serde_json::to_string(&response) {
                        let _ = tx.send(encoded);
                    }
                });
            }
            other => {
                send_json(
                    &out_tx,
                    &jsonrpc_error(
                        id,
                        ERR_METHOD_NOT_FOUND,
                        format!("Method not found: '{other}'"),
                    ),
                );
            }
        }
    }

    if aborted_by_signal {
        for token in in_flight.lock().unwrap().values() {
            token.cancel();
        }
        let _ = manager.stop_all(StopArgs::default()).await;
        tasks.abort_all();
    }

    while tasks.join_next().await.is_some() {}

    // Always clean up any pending-confirmation session or retained overlay on exit.
    let _ = manager.stop_all(StopArgs::default()).await;

    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}
