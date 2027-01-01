use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use clap::Parser;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex},
    sync::{mpsc, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use super::{
    ERR_INVALID_PARAMS, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND, ERR_PARSE,
    android_app::{AndroidAppEndpoint, DEFAULT_ANDROID_APP_PORT, parse_adb_devices},
    linux_env::discover_linux_session_env_in,
    manager::{McpManager, SessionStarter, StartedSession},
    serve_io,
};
use crate::{
    backend::Backend,
    options::{CliCommand, McpRunMode, Mode, Options},
    protocol::{Screen, Trace},
    session::{self, ControlCommand, Packet, Peer, SessionEvent},
};

type ScriptFn = Arc<
    dyn Fn(Options, Peer, CancellationToken) -> tokio::task::JoinHandle<Result<()>> + Send + Sync,
>;

struct ScriptedSessionStarter {
    script: ScriptFn,
}

impl ScriptedSessionStarter {
    fn new<F, Fut>(f: F) -> Arc<Self>
    where
        F: Fn(Options, Peer, CancellationToken) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        Arc::new(Self {
            script: Arc::new(move |opts, peer, cancel| tokio::spawn(f(opts, peer, cancel))),
        })
    }
}

#[async_trait]
impl SessionStarter for ScriptedSessionStarter {
    async fn start(
        &self,
        mut opts: Options,
        preserve_overlay_on_reset: bool,
    ) -> Result<StartedSession> {
        let requested_opts = opts.clone();
        // Use the deterministic sandbox backend in unit/integration tests while preserving
        // the exact MCP mode, overlay flag, and ask_approval policy configured by McpManager.
        opts.mode = Mode::Sandbox;
        let overlay_enabled = opts.overlay();
        let mut backend = Backend::open(&opts).await?;
        if !overlay_enabled {
            backend.renderer = None;
            backend.screen.ink = false;
        }
        let retained_renderer = if preserve_overlay_on_reset {
            backend.set_preserve_overlay_on_reset(true);
            backend.renderer.clone()
        } else {
            None
        };

        let (control_tx, control_rx) = mpsc::channel::<ControlCommand>(32);
        let (observer_tx, events_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let cancel = CancellationToken::new();
        let cancel_for_session = cancel.clone();
        let cancel_for_script = cancel.clone();
        let script = Arc::clone(&self.script);

        let task = tokio::spawn(async move {
            let trace = Trace::default();
            let (session, incoming, peer) = session::pair(&opts, &trace, &backend.capture);
            let session = session.with_observer(observer_tx.clone());
            let script_handle = script(requested_opts, peer, cancel_for_script);

            let res = tokio::select! {
                biased;
                _ = cancel_for_session.cancelled() => Ok(()),
                res = session.run_with_control(&mut backend, incoming, Some(control_rx)) => res,
            };
            script_handle.abort();
            let _ = backend.reset().await;
            let _ = observer_tx.send(SessionEvent::State(session::ConnectionState::Disconnected));
            res
        });

        Ok(StartedSession {
            control_tx,
            events_rx,
            cancel,
            task,
            retained_renderer,
        })
    }
}

async fn send_dc(peer: &Peer, event: Value) -> Result<()> {
    peer.incoming
        .send(json!({"kind": "dc_recv", "raw": event.to_string()}))
        .await
}

async fn wait_first_frame(peer: &mut Peer) -> Result<()> {
    while let Some(pkt) = peer.outgoing.recv().await {
        if let Packet::Frame(_, delivery) = pkt {
            delivery
                .transmit(async { Ok::<(), anyhow::Error>(()) })
                .await?;
            return Ok(());
        }
    }
    bail!("peer outgoing closed before first frame")
}

async fn next_ack_results(peer: &mut Peer) -> Result<Vec<Value>> {
    while let Some(pkt) = peer.outgoing.recv().await {
        match pkt {
            Packet::Frame(_, delivery) => {
                delivery
                    .transmit(async { Ok::<(), anyhow::Error>(()) })
                    .await?;
            }
            Packet::Json(val) => {
                if val["kind"] == "dc_send" && val["event"]["type"] == "computer.command.results" {
                    return Ok(val["event"]["results"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default());
                }
            }
        }
    }
    bail!("peer outgoing closed before command results")
}

struct TestClient {
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    reader: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    _shutdown: CancellationToken,
    server_task: tokio::task::JoinHandle<Result<()>>,
}

impl TestClient {
    fn spawn(manager: Arc<McpManager>) -> Self {
        let (client_in, server_in) = duplex(64 * 1024);
        let (server_out, client_out) = duplex(64 * 1024);
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            serve_io(
                BufReader::new(server_in),
                server_out,
                server_shutdown,
                manager,
            )
            .await
        });
        let (_cr, cw) = tokio::io::split(client_in);
        let (or, _ow) = tokio::io::split(client_out);
        Self {
            writer: cw,
            reader: BufReader::new(or).lines(),
            _shutdown: shutdown,
            server_task,
        }
    }

    async fn send_raw(&mut self, line: &str) -> Result<()> {
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;
        Ok(())
    }

    async fn send(&mut self, msg: Value) -> Result<()> {
        self.send_raw(&serde_json::to_string(&msg)?).await
    }

    async fn recv(&mut self) -> Result<Value> {
        let line = timeout(Duration::from_secs(10), self.reader.next_line())
            .await
            .context("timed out reading MCP response")??
            .context("MCP server closed stdout unexpectedly")?;
        Ok(serde_json::from_str(&line)?)
    }

    async fn close(self) -> Result<()> {
        drop(self.writer);
        timeout(Duration::from_secs(5), self.server_task)
            .await
            .context("MCP server did not exit cleanly after EOF")??
    }
}

fn base_mcp_opts() -> Options {
    let mut opts = Options::parse_from(["freefall", "mcp"]);
    opts.apply_mcp_args();
    opts
}

#[test]
fn cli_parses_mcp_subcommand_and_disables_audio_and_wake() -> Result<()> {
    let mut opts = Options::parse_from([
        "freefall",
        "mcp",
        "--account",
        "work",
        "--fps",
        "5",
        "--reasoning-effort",
        "medium",
    ]);
    assert!(matches!(opts.command, Some(CliCommand::Mcp(_))));
    assert!(opts.is_mcp());
    opts.apply_mcp_args();
    opts.validate()?;
    assert_eq!(opts.mode, Mode::Linux);
    assert_eq!(opts.account.as_deref(), Some("work"));
    assert_eq!(opts.fps(), 5.0);
    assert_eq!(opts.reasoning_effort(), "medium");
    assert!(!opts.mic());
    assert!(!opts.system_audio());
    assert!(!opts.play_audio());
    assert!(!opts.speak_labels());
    assert!(!opts.planner_enabled());
    assert!(!opts.wake_word_enabled());
    assert!(!opts.accepts_follow_ups());
    Ok(())
}

#[test]
fn protocol_session_context_reflects_mcp_modes() {
    let mut inspect_opts = base_mcp_opts();
    inspect_opts.set_mcp_mode(Some(McpRunMode::Inspect));
    inspect_opts.set_prompt(Some("What window is open?".into()));
    let screen_no_ink = Screen {
        width: 1920,
        height: 1080,
        ink: false,
    };
    let offer = screen_no_ink.session(&inspect_opts);
    assert_eq!(offer["computer"]["drawing"]["supported"], json!(["ink"]));
    assert!(
        offer["context"]
            .as_str()
            .unwrap()
            .contains("MCP mode: INSPECT")
    );
    assert_eq!(
        offer["input"][0]["content"][0]["text"],
        "What window is open?"
    );

    let mut annotate_opts = base_mcp_opts();
    annotate_opts.set_mcp_mode(Some(McpRunMode::Annotate));
    let screen_ink = Screen {
        width: 1920,
        height: 1080,
        ink: true,
    };
    let ann_offer = screen_ink.session(&annotate_opts);
    assert_eq!(
        ann_offer["computer"]["drawing"]["supported"],
        json!(["ink", "annotations.clear"])
    );
    assert!(
        ann_offer["context"]
            .as_str()
            .unwrap()
            .contains("MCP mode: ANNOTATE")
    );
}

#[tokio::test]
async fn jsonrpc_protocol_framing_handshake_tools_and_errors() -> Result<()> {
    let starter = ScriptedSessionStarter::new(|_, _, _| async { Ok(()) });
    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
    let mut client = TestClient::spawn(mgr);

    // 1. Parse error (-32700)
    client.send_raw("{not valid json").await?;
    let resp = client.recv().await?;
    assert_eq!(resp["error"]["code"], ERR_PARSE);

    // 2. Invalid request (-32600)
    client
        .send(json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}))
        .await?;
    let resp = client.recv().await?;
    assert_eq!(resp["id"], 1);
    assert_eq!(resp["error"]["code"], ERR_INVALID_REQUEST);

    // 3. Initialize + protocol negotiation
    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "test-client", "version": "1.0"}
            }
        }))
        .await?;
    let init = client.recv().await?;
    assert_eq!(init["id"], 2);
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "freefall");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    // 4. Notification produces ZERO response (verify next response is for id=3)
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await?;
    client
        .send(json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}))
        .await?;
    let ping = client.recv().await?;
    assert_eq!(ping["id"], 3);
    assert_eq!(ping["result"], json!({}));

    // 5. tools/list
    client
        .send(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}))
        .await?;
    let list = client.recv().await?;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "freefall_run",
            "freefall_confirm",
            "freefall_status",
            "freefall_stop"
        ]
    );

    // 6. Unknown method (-32601)
    client
        .send(json!({"jsonrpc": "2.0", "id": 5, "method": "resources/list"}))
        .await?;
    assert_eq!(client.recv().await?["error"]["code"], ERR_METHOD_NOT_FOUND);

    // 7. Unknown tool & invalid arguments (-32602)
    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {"name": "nonexistent_tool", "arguments": {}}
        }))
        .await?;
    assert_eq!(client.recv().await?["error"]["code"], ERR_INVALID_PARAMS);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "freefall_run", "arguments": {"goal": "x", "mode": "invalid"}}
        }))
        .await?;
    assert_eq!(client.recv().await?["error"]["code"], ERR_INVALID_PARAMS);

    // 8. freefall_status & freefall_stop (idle)
    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {"name": "freefall_status", "arguments": {}}
        }))
        .await?;
    let status = client.recv().await?;
    assert_eq!(status["result"]["isError"], false);
    assert_eq!(status["result"]["structuredContent"]["state"], "idle");
    assert_eq!(
        status["result"]["structuredContent"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(status["result"]["structuredContent"]["android_adb"].is_object());

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {"name": "freefall_stop", "arguments": {}}
        }))
        .await?;
    let stop = client.recv().await?;
    assert_eq!(stop["result"]["structuredContent"]["status"], "stopped");
    assert_eq!(
        stop["result"]["structuredContent"]["stopped_session_id"],
        Value::Null
    );
    assert_eq!(stop["result"]["structuredContent"]["cleared_overlay"], false);

    client.close().await
}

#[tokio::test]
async fn inspect_mode_blocks_input_and_drawing_but_captures_text1_reply() -> Result<()> {
    let acks_tx_holder = Arc::new(std::sync::Mutex::new(None::<oneshot::Sender<Vec<Value>>>));
    let (acks_tx, acks_rx) = oneshot::channel();
    *acks_tx_holder.lock().unwrap() = Some(acks_tx);

    let starter = ScriptedSessionStarter::new(move |opts, mut peer, _| {
        let holder = Arc::clone(&acks_tx_holder);
        async move {
            assert_eq!(opts.mcp_mode(), Some(McpRunMode::Inspect));
            assert!(!opts.overlay());
            send_dc(&peer, json!({"type": "session.created"})).await?;
            wait_first_frame(&mut peer).await?;

            send_dc(
                &peer,
                json!({
                    "type": "computer.commands",
                    "updates": [
                        {"op": "ready", "command_id": "c_click", "command": {"type": "computer.click", "x": 310, "y": 360}},
                        {"op": "ready", "command_id": "c_pen", "command": {"type": "computer.ink", "tool": "pen", "points": [[10, 10], [50, 50]]}},
                        {"op": "ready", "command_id": "c_reply", "command": {"type": "computer.ink", "tool": "text1", "text": "Terminal window is open.", "points": [[100, 100]]}},
                        {"op": "ready", "command_id": "c_stop", "command": {"type": "computer.stop"}}
                    ]
                }),
            )
            .await?;

            let results = next_ack_results(&mut peer).await?;
            if let Some(tx) = holder.lock().unwrap().take() {
                let _ = tx.send(results);
            }
            Ok(())
        }
    });

    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
    let mut client = TestClient::spawn(mgr);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {"goal": "What is on my screen?"}
            }
        }))
        .await?;
    let resp = client.recv().await?;
    let body = &resp["result"]["structuredContent"];
    assert_eq!(resp["result"]["isError"], false);
    assert_eq!(body["status"], "completed");
    assert_eq!(body["target"], "linux");
    assert_eq!(body["mode"], "inspect");
    assert_eq!(body["reply"], "Terminal window is open.");
    assert_eq!(body["pending_confirmation"], Value::Null);

    let acks = acks_rx.await?;
    assert_eq!(acks.len(), 4);
    assert_eq!(acks[0]["command_id"], "c_click");
    assert_eq!(acks[0]["status"], "failed");
    assert_eq!(acks[1]["command_id"], "c_pen");
    assert_eq!(acks[1]["status"], "failed");
    assert_eq!(acks[2]["command_id"], "c_reply");
    assert_eq!(acks[2]["status"], "succeeded");
    assert_eq!(acks[3]["command_id"], "c_stop");
    assert_eq!(acks[3]["status"], "succeeded");

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {"name": "freefall_status", "arguments": {}}
        }))
        .await?;
    assert_eq!(
        client.recv().await?["result"]["structuredContent"]["state"],
        "idle"
    );

    client.close().await
}

#[tokio::test]
async fn annotate_mode_blocks_mouse_keyboard_allows_ink_and_retains_overlay() -> Result<()> {
    let acks_tx_holder = Arc::new(std::sync::Mutex::new(None::<oneshot::Sender<Vec<Value>>>));
    let (acks_tx, acks_rx) = oneshot::channel();
    *acks_tx_holder.lock().unwrap() = Some(acks_tx);

    let starter = ScriptedSessionStarter::new(move |opts, mut peer, _| {
        let holder = Arc::clone(&acks_tx_holder);
        async move {
            assert_eq!(opts.mcp_mode(), Some(McpRunMode::Annotate));
            assert!(opts.overlay());
            send_dc(&peer, json!({"type": "session.created"})).await?;
            wait_first_frame(&mut peer).await?;

            send_dc(
                &peer,
                json!({
                    "type": "computer.commands",
                    "updates": [
                        {"op": "ready", "command_id": "a_click", "command": {"type": "computer.click", "x": 310, "y": 360}},
                        {"op": "ready", "command_id": "a_text", "command": {"type": "computer.text", "text": "nope"}},
                        {"op": "ready", "command_id": "a_pen", "command": {"type": "computer.ink", "tool": "pen", "points": [[20, 20], [180, 120]]}},
                        {"op": "ready", "command_id": "a_reply", "command": {"type": "computer.ink", "tool": "text1", "text": "Highlighted button", "points": [[100, 100]]}},
                        {"op": "ready", "command_id": "a_stop", "command": {"type": "computer.stop"}}
                    ]
                }),
            )
            .await?;

            let results = next_ack_results(&mut peer).await?;
            if let Some(tx) = holder.lock().unwrap().take() {
                let _ = tx.send(results);
            }
            Ok(())
        }
    });

    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
    let mut client = TestClient::spawn(mgr);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {
                    "goal": "Circle the submit button",
                    "mode": "annotate",
                    "keep_ink_secs": 30
                }
            }
        }))
        .await?;
    let resp = client.recv().await?;
    let body = &resp["result"]["structuredContent"];
    assert_eq!(body["status"], "completed");
    assert_eq!(body["mode"], "annotate");
    assert_eq!(body["reply"], "Highlighted button");
    assert_eq!(body["ink_kept_secs"], 30);

    let acks = acks_rx.await?;
    assert_eq!(acks[0]["status"], "failed");
    assert_eq!(acks[1]["status"], "failed");
    assert_eq!(acks[2]["status"], "succeeded");
    assert_eq!(acks[3]["status"], "succeeded");
    assert_eq!(acks[4]["status"], "succeeded");

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {"name": "freefall_status", "arguments": {}}
        }))
        .await?;
    let st = client.recv().await?;
    assert_eq!(st["result"]["structuredContent"]["state"], "retaining_ink");
    assert_eq!(
        st["result"]["structuredContent"]["active_session"],
        Value::Null
    );

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {"name": "freefall_stop", "arguments": {}}
        }))
        .await?;
    let stop = client.recv().await?;
    assert_eq!(stop["result"]["structuredContent"]["cleared_overlay"], true);

    client.close().await
}

#[tokio::test]
async fn operate_mode_pauses_on_confirm_and_resumes_on_allow_and_deny() -> Result<()> {
    for allow in [true, false] {
        let confirm_ack_holder = Arc::new(std::sync::Mutex::new(None::<oneshot::Sender<Value>>));
        let (ack_tx, ack_rx) = oneshot::channel();
        *confirm_ack_holder.lock().unwrap() = Some(ack_tx);

        let starter = ScriptedSessionStarter::new(move |opts, mut peer, _| {
            let holder = Arc::clone(&confirm_ack_holder);
            async move {
                assert_eq!(opts.mcp_mode(), Some(McpRunMode::Operate));
                assert!(opts.ask_approval());
                send_dc(&peer, json!({"type": "session.created"})).await?;
                wait_first_frame(&mut peer).await?;

                send_dc(
                    &peer,
                    json!({
                        "type": "computer.commands",
                        "updates": [{
                            "op": "ready",
                            "command_id": "cfm_42",
                            "command": {
                                "type": "computer.confirm",
                                "title": "Delete selected item?",
                                "description": "This action cannot be undone."
                            }
                        }]
                    }),
                )
                .await?;

                let acks = next_ack_results(&mut peer).await?;
                if let Some(tx) = holder.lock().unwrap().take() {
                    let _ = tx.send(acks[0].clone());
                }

                let reply_text = if acks[0]["status"] == "succeeded" {
                    "Deleted item."
                } else {
                    "Cancelled deletion."
                };
                send_dc(
                    &peer,
                    json!({
                        "type": "computer.commands",
                        "updates": [
                            {"op": "ready", "command_id": "after_reply", "command": {"type": "computer.ink", "tool": "text1", "text": reply_text, "points": [[50, 50]]}},
                            {"op": "ready", "command_id": "after_stop", "command": {"type": "computer.stop"}}
                        ]
                    }),
                )
                .await?;
                let _ = next_ack_results(&mut peer).await?;
                Ok(())
            }
        });

        let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
        let mut client = TestClient::spawn(mgr);

        client
            .send(json!({
                "jsonrpc": "2.0",
                "id": 30,
                "method": "tools/call",
                "params": {
                    "name": "freefall_run",
                    "arguments": {
                        "goal": "Delete the item",
                        "mode": "operate",
                        "auto_confirm": false
                    }
                }
            }))
            .await?;
        let paused = client.recv().await?;
        let paused_body = &paused["result"]["structuredContent"];
        assert_eq!(paused_body["status"], "needs_confirmation");
        assert_eq!(paused_body["pending_confirmation"]["command_id"], "cfm_42");
        assert_eq!(
            paused_body["pending_confirmation"]["title"],
            "Delete selected item?"
        );
        let session_id = paused_body["session_id"].as_str().unwrap().to_owned();

        client
            .send(json!({
                "jsonrpc": "2.0",
                "id": 31,
                "method": "tools/call",
                "params": {"name": "freefall_status", "arguments": {}}
            }))
            .await?;
        assert_eq!(
            client.recv().await?["result"]["structuredContent"]["state"],
            "needs_confirmation"
        );

        client
            .send(json!({
                "jsonrpc": "2.0",
                "id": 32,
                "method": "tools/call",
                "params": {
                    "name": "freefall_confirm",
                    "arguments": {"session_id": session_id, "allow": allow}
                }
            }))
            .await?;
        let resumed = client.recv().await?;
        let resumed_body = &resumed["result"]["structuredContent"];
        assert_eq!(resumed_body["status"], "completed");
        assert_eq!(resumed_body["pending_confirmation"], Value::Null);

        let wire_ack = ack_rx.await?;
        assert_eq!(wire_ack["command_id"], "cfm_42");
        if allow {
            assert_eq!(wire_ack["status"], "succeeded");
            assert_eq!(wire_ack["output"], json!({"review": "continued"}));
            assert_eq!(resumed_body["reply"], "Deleted item.");
        } else {
            assert_eq!(wire_ack["status"], "interrupted");
            assert_eq!(wire_ack["code"], "review_cancelled");
            assert_eq!(resumed_body["reply"], "Cancelled deletion.");
        }

        client.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn operate_mode_auto_confirm_true_approves_without_pausing() -> Result<()> {
    let starter = ScriptedSessionStarter::new(|opts, mut peer, _| async move {
        assert!(!opts.ask_approval());
        send_dc(&peer, json!({"type": "session.created"})).await?;
        wait_first_frame(&mut peer).await?;

        send_dc(
            &peer,
            json!({
                "type": "computer.commands",
                "updates": [
                    {"op": "ready", "command_id": "auto_c1", "command": {"type": "computer.confirm", "title": "Proceed?"}},
                    {"op": "ready", "command_id": "auto_r1", "command": {"type": "computer.ink", "tool": "text1", "text": "Done automatically.", "points": [[50, 50]]}},
                    {"op": "ready", "command_id": "auto_s1", "command": {"type": "computer.stop"}}
                ]
            }),
        )
        .await?;
        let acks = next_ack_results(&mut peer).await?;
        assert_eq!(acks[0]["status"], "succeeded");
        assert_eq!(acks[0]["output"], json!({"review": "continued"}));
        Ok(())
    });

    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
    let mut client = TestClient::spawn(mgr);
    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 40,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {"goal": "Do it", "mode": "operate", "auto_confirm": true}
            }
        }))
        .await?;
    let resp = client.recv().await?;
    assert_eq!(resp["result"]["structuredContent"]["status"], "completed");
    assert_eq!(
        resp["result"]["structuredContent"]["reply"],
        "Done automatically."
    );
    client.close().await
}

#[tokio::test]
async fn pending_confirmation_idle_timeout_auto_disconnects() -> Result<()> {
    let starter = ScriptedSessionStarter::new(|_, mut peer, cancel| async move {
        send_dc(&peer, json!({"type": "session.created"})).await?;
        wait_first_frame(&mut peer).await?;
        send_dc(
            &peer,
            json!({
                "type": "computer.commands",
                "updates": [{
                    "op": "ready",
                    "command_id": "cfm_idle",
                    "command": {"type": "computer.confirm", "title": "Approve?"}
                }]
            }),
        )
        .await?;
        cancel.cancelled().await;
        Ok(())
    });

    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_millis(120));
    let mut client = TestClient::spawn(mgr);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 50,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {"goal": "Needs approval", "mode": "operate"}
            }
        }))
        .await?;
    let paused = client.recv().await?;
    let sid = paused["result"]["structuredContent"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        paused["result"]["structuredContent"]["status"],
        "needs_confirmation"
    );

    tokio::time::sleep(Duration::from_millis(300)).await;

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 51,
            "method": "tools/call",
            "params": {"name": "freefall_status", "arguments": {}}
        }))
        .await?;
    assert_eq!(
        client.recv().await?["result"]["structuredContent"]["state"],
        "idle"
    );

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 52,
            "method": "tools/call",
            "params": {
                "name": "freefall_confirm",
                "arguments": {"session_id": sid, "allow": true}
            }
        }))
        .await?;
    let expired = client.recv().await?;
    assert_eq!(expired["result"]["isError"], true);

    client.close().await
}

#[tokio::test]
async fn concurrent_freefall_stop_aborts_running_session_immediately() -> Result<()> {
    let connected = Arc::new(AtomicBool::new(false));
    let connected_clone = Arc::clone(&connected);
    let (ready_tx, ready_rx) = oneshot::channel();
    let ready_holder = Arc::new(std::sync::Mutex::new(Some(ready_tx)));

    let starter = ScriptedSessionStarter::new(move |_, mut peer, cancel| {
        let connected = Arc::clone(&connected_clone);
        let ready_holder = Arc::clone(&ready_holder);
        async move {
            send_dc(&peer, json!({"type": "session.created"})).await?;
            wait_first_frame(&mut peer).await?;
            connected.store(true, Ordering::Release);
            if let Some(tx) = ready_holder.lock().unwrap().take() {
                let _ = tx.send(());
            }
            cancel.cancelled().await;
            Ok(())
        }
    });

    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
    let mut client = TestClient::spawn(mgr);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 60,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {"goal": "Wait forever", "mode": "inspect", "timeout_secs": 60}
            }
        }))
        .await?;
    timeout(Duration::from_secs(3), ready_rx).await??;
    assert!(connected.load(Ordering::Acquire));

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 61,
            "method": "tools/call",
            "params": {"name": "freefall_status", "arguments": {}}
        }))
        .await?;
    let st = client.recv().await?;
    assert_eq!(st["id"], 61);
    assert_eq!(st["result"]["structuredContent"]["state"], "running");

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 62,
            "method": "tools/call",
            "params": {"name": "freefall_stop", "arguments": {}}
        }))
        .await?;

    let r1 = client.recv().await?;
    let r2 = client.recv().await?;
    let (run_resp, stop_resp) = if r1["id"] == 60 { (r1, r2) } else { (r2, r1) };
    assert_eq!(run_resp["id"], 60);
    assert_eq!(run_resp["result"]["structuredContent"]["status"], "stopped");
    assert_eq!(stop_resp["id"], 62);
    assert_eq!(stop_resp["result"]["structuredContent"]["status"], "stopped");
    assert!(
        stop_resp["result"]["structuredContent"]["stopped_session_id"]
            .as_str()
            .is_some()
    );

    client.close().await
}

#[tokio::test]
async fn run_timeout_disconnects_session_and_returns_timeout_status() -> Result<()> {
    let starter = ScriptedSessionStarter::new(|_, mut peer, cancel| async move {
        send_dc(&peer, json!({"type": "session.created"})).await?;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                pkt = peer.outgoing.recv() => {
                    let Some(pkt) = pkt else { break };
                    if let Packet::Frame(_, delivery) = pkt {
                        let _ = delivery.transmit(async { Ok::<(), anyhow::Error>(()) }).await;
                    }
                }
            }
        }
        Ok(())
    });

    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
    let mut client = TestClient::spawn(mgr);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 70,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {"goal": "Slow task", "mode": "inspect", "timeout_secs": 5}
            }
        }))
        .await?;

    let resp = client.recv().await?;
    assert_eq!(resp["id"], 70);
    assert_eq!(resp["result"]["structuredContent"]["status"], "timeout");
    assert_eq!(
        resp["result"]["structuredContent"]["pending_confirmation"],
        Value::Null
    );

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 71,
            "method": "tools/call",
            "params": {"name": "freefall_status", "arguments": {}}
        }))
        .await?;
    assert_eq!(
        client.recv().await?["result"]["structuredContent"]["state"],
        "idle"
    );

    client.close().await
}

#[cfg(unix)]
#[test]
fn ssh_env_discovery_probes_wayland_dbus_niri_and_x11_without_overwriting() -> Result<()> {
    use std::os::unix::net::UnixListener;

    let dir = tempfile::tempdir()?;
    let rt = dir.path().join("run_user");
    let x11 = dir.path().join("x11_unix");
    std::fs::create_dir_all(&rt)?;
    std::fs::create_dir_all(&x11)?;

    let _bus = UnixListener::bind(rt.join("bus"))?;
    let _wl = UnixListener::bind(rt.join("wayland-1"))?;
    let _niri = UnixListener::bind(rt.join("niri.wayland-1.1234.sock"))?;
    std::fs::write(rt.join("wayland-1.lock"), b"")?;

    let discovered = discover_linux_session_env_in(Some(&rt), &x11, |_| None);
    assert_eq!(
        discovered.updates.get("XDG_RUNTIME_DIR").map(String::as_str),
        Some(rt.to_str().unwrap())
    );
    assert_eq!(
        discovered
            .updates
            .get("DBUS_SESSION_BUS_ADDRESS")
            .map(String::as_str),
        Some(format!("unix:path={}", rt.join("bus").display()).as_str())
    );
    assert_eq!(
        discovered.updates.get("WAYLAND_DISPLAY").map(String::as_str),
        Some("wayland-1")
    );
    assert_eq!(
        discovered.updates.get("NIRI_SOCKET").map(String::as_str),
        Some(rt.join("niri.wayland-1.1234.sock").to_str().unwrap())
    );
    assert_eq!(
        discovered
            .updates
            .get("XDG_SESSION_TYPE")
            .map(String::as_str),
        Some("wayland")
    );

    let preserved = discover_linux_session_env_in(Some(&rt), &x11, |key| match key {
        "WAYLAND_DISPLAY" => Some("wayland-custom".into()),
        _ => None,
    });
    assert!(!preserved.updates.contains_key("WAYLAND_DISPLAY"));

    let rt_x11 = dir.path().join("run_x11");
    std::fs::create_dir_all(&rt_x11)?;
    let _x0 = UnixListener::bind(x11.join("X0"))?;
    let x11_disc = discover_linux_session_env_in(Some(&rt_x11), &x11, |_| None);
    assert_eq!(
        x11_disc.updates.get("DISPLAY").map(String::as_str),
        Some(":0")
    );
    assert_eq!(
        x11_disc.updates.get("XDG_SESSION_TYPE").map(String::as_str),
        Some("x11")
    );
    Ok(())
}

#[test]
fn adb_devices_parser_and_android_app_endpoint_parser() -> Result<()> {
    let raw = "\
List of devices attached
* daemon started successfully
RFCW1234567            device usb:1-2 product:wuji model:TB321FU device:wuji transport_id:4
192.168.1.88:5555      offline transport_id:9
";
    let devs = parse_adb_devices(raw);
    assert_eq!(devs.len(), 2);
    assert_eq!(devs[0].serial, "RFCW1234567");
    assert_eq!(devs[0].state, "device");
    assert_eq!(devs[0].model.as_deref(), Some("TB321FU"));
    assert_eq!(devs[0].transport_id.as_deref(), Some("4"));
    assert_eq!(devs[1].serial, "192.168.1.88:5555");
    assert_eq!(devs[1].state, "offline");

    assert_eq!(
        crate::backend::android::adb_args(Some("RFCW1234567"), &["shell", "input", "tap", "1", "2"]),
        vec!["-s", "RFCW1234567", "shell", "input", "tap", "1", "2"]
    );
    assert_eq!(
        crate::backend::android::adb_args(None, &["exec-out", "screencap", "-p"]),
        vec!["exec-out", "screencap", "-p"]
    );

    assert_eq!(
        AndroidAppEndpoint::parse("http://192.168.1.50:18765/")?,
        AndroidAppEndpoint::Http {
            base_url: "http://192.168.1.50:18765".into()
        }
    );
    assert_eq!(
        AndroidAppEndpoint::parse("adb-forward:RFCW1234567")?,
        AndroidAppEndpoint::AdbForward {
            serial: Some("RFCW1234567".into()),
            remote_port: DEFAULT_ANDROID_APP_PORT
        }
    );
    assert_eq!(
        AndroidAppEndpoint::parse("adb-forward:RFCW1234567:19999")?,
        AndroidAppEndpoint::AdbForward {
            serial: Some("RFCW1234567".into()),
            remote_port: 19999
        }
    );
    assert_eq!(
        AndroidAppEndpoint::parse("adb-forward::18766")?,
        AndroidAppEndpoint::AdbForward {
            serial: None,
            remote_port: 18766
        }
    );
    assert!(AndroidAppEndpoint::parse("ftp://invalid").is_err());
    Ok(())
}

#[tokio::test]
async fn android_adb_target_routes_serial_and_rejects_annotate() -> Result<()> {
    let starter = ScriptedSessionStarter::new(|opts, mut peer, _| async move {
        assert_eq!(opts.mode, Mode::Android);
        assert_eq!(opts.adb_serial.as_deref(), Some("RFCW999"));
        assert!(!opts.overlay());
        send_dc(&peer, json!({"type": "session.created"})).await?;
        wait_first_frame(&mut peer).await?;
        send_dc(
            &peer,
            json!({
                "type": "computer.commands",
                "updates": [
                    {"op": "ready", "command_id": "adb_r1", "command": {"type": "computer.ink", "tool": "text1", "text": "Android home screen visible.", "points": [[50, 50]]}},
                    {"op": "ready", "command_id": "adb_s1", "command": {"type": "computer.stop"}}
                ]
            }),
        )
        .await?;
        let acks = next_ack_results(&mut peer).await?;
        assert_eq!(acks[0]["status"], "succeeded");
        Ok(())
    });

    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
    let mut client = TestClient::spawn(mgr);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 80,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {
                    "goal": "Circle icon",
                    "target": "android-adb",
                    "serial": "RFCW999",
                    "mode": "annotate"
                }
            }
        }))
        .await?;
    assert_eq!(client.recv().await?["error"]["code"], ERR_INVALID_PARAMS);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 81,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {
                    "goal": "What is on the phone?",
                    "target": "android-adb",
                    "serial": "RFCW999",
                    "mode": "inspect"
                }
            }
        }))
        .await?;
    let resp = client.recv().await?;
    let body = &resp["result"]["structuredContent"];
    assert_eq!(body["status"], "completed");
    assert_eq!(body["target"], "android-adb");
    assert_eq!(body["reply"], "Android home screen visible.");

    client.close().await
}

#[tokio::test]
async fn android_app_route1_http_client_flow_with_axum_mock() -> Result<()> {
    use axum::{
        Json, Router,
        extract::State,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };

    #[derive(Clone)]
    struct MockState {
        expected_token: String,
        stopped: Arc<AtomicBool>,
    }

    fn check_auth(headers: &HeaderMap, expected: &str) -> Result<(), StatusCode> {
        let got = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        if got == Some(&format!("Bearer {expected}")) {
            Ok(())
        } else {
            Err(StatusCode::UNAUTHORIZED)
        }
    }

    let stopped = Arc::new(AtomicBool::new(false));
    let state = MockState {
        expected_token: "test-secret-token-xyz".to_owned(),
        stopped: Arc::clone(&stopped),
    };

    let app = Router::new()
        .route(
            "/status",
            get(|State(st): State<MockState>, headers: HeaderMap| async move {
                check_auth(&headers, &st.expected_token)?;
                Ok::<_, StatusCode>(Json(json!({
                    "version": "0.27.1-android",
                    "state": "idle",
                    "signed_in": true,
                    "device": "Y700 Gen6"
                })))
            }),
        )
        .route(
            "/run",
            post(
                |State(st): State<MockState>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    check_auth(&headers, &st.expected_token)?;
                    assert_eq!(body["goal"], "Send payment");
                    assert_eq!(body["mode"], "operate");
                    assert_eq!(body["auto_confirm"], false);
                    Ok::<_, StatusCode>(Json(json!({
                        "status": "needs_confirmation",
                        "session_id": "android_sess_1",
                        "mode": "operate",
                        "reply": "",
                        "actions": [],
                        "pending_confirmation": {
                            "command_id": "a_cfm_1",
                            "title": "Confirm transfer?",
                            "detail": "Tap Pay button"
                        },
                        "duration_ms": 120
                    })))
                },
            ),
        )
        .route(
            "/confirm",
            post(
                |State(st): State<MockState>, headers: HeaderMap, Json(body): Json<Value>| async move {
                    check_auth(&headers, &st.expected_token)?;
                    assert_eq!(body["session_id"], "android_sess_1");
                    assert_eq!(body["allow"], true);
                    Ok::<_, StatusCode>(Json(json!({
                        "status": "completed",
                        "session_id": "android_sess_1",
                        "mode": "operate",
                        "reply": "Transfer confirmed on phone.",
                        "actions": [{
                            "command_type": "computer.click",
                            "summary": "click at 270, 900",
                            "succeeded": true,
                            "duration_ms": 35
                        }],
                        "pending_confirmation": null,
                        "duration_ms": 480
                    })))
                },
            ),
        )
        .route(
            "/stop",
            post(|State(st): State<MockState>, headers: HeaderMap| async move {
                check_auth(&headers, &st.expected_token)?;
                st.stopped.store(true, Ordering::Release);
                Ok::<_, StatusCode>(Json(json!({
                    "status": "stopped",
                    "stopped_session_id": null,
                    "cleared_overlay": true
                })))
            }),
        )
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let endpoint = format!("http://{addr}");
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let starter = ScriptedSessionStarter::new(|_, _, _| async { Ok(()) });
    let mgr = McpManager::with_starter(base_mcp_opts(), starter, Duration::from_secs(10));
    let mut client = TestClient::spawn(mgr);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 90,
            "method": "tools/call",
            "params": {
                "name": "freefall_status",
                "arguments": {
                    "endpoint": endpoint,
                    "token": "test-secret-token-xyz"
                }
            }
        }))
        .await?;
    let st = client.recv().await?;
    assert_eq!(
        st["result"]["structuredContent"]["android_app"]["reachable"],
        true
    );
    assert_eq!(
        st["result"]["structuredContent"]["android_app"]["status"]["device"],
        "Y700 Gen6"
    );

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 91,
            "method": "tools/call",
            "params": {
                "name": "freefall_run",
                "arguments": {
                    "goal": "Send payment",
                    "target": "android-app",
                    "endpoint": endpoint,
                    "token": "test-secret-token-xyz",
                    "mode": "operate",
                    "auto_confirm": false
                }
            }
        }))
        .await?;
    let paused = client.recv().await?;
    let pbody = &paused["result"]["structuredContent"];
    assert_eq!(pbody["status"], "needs_confirmation");
    assert_eq!(pbody["target"], "android-app");
    assert_eq!(pbody["session_id"], "android_sess_1");

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 92,
            "method": "tools/call",
            "params": {
                "name": "freefall_confirm",
                "arguments": {
                    "session_id": "android_sess_1",
                    "allow": true
                }
            }
        }))
        .await?;
    let done = client.recv().await?;
    let dbody = &done["result"]["structuredContent"];
    assert_eq!(dbody["status"], "completed");
    assert_eq!(dbody["target"], "android-app");
    assert_eq!(dbody["reply"], "Transfer confirmed on phone.");
    assert_eq!(dbody["actions"].as_array().unwrap().len(), 1);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "id": 93,
            "method": "tools/call",
            "params": {
                "name": "freefall_stop",
                "arguments": {
                    "endpoint": endpoint,
                    "token": "test-secret-token-xyz"
                }
            }
        }))
        .await?;
    let stop_resp = client.recv().await?;
    assert_eq!(stop_resp["result"]["structuredContent"]["status"], "stopped");
    assert_eq!(
        stop_resp["result"]["structuredContent"]["remote_stop"]["cleared_overlay"],
        true
    );
    assert!(stopped.load(Ordering::Acquire));

    client.close().await?;
    server_task.abort();
    Ok(())
}
