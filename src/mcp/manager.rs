use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::android_app::{self, ConnectedAndroidApp};
use crate::{
    auth::{self, AuthStatus},
    backend::Backend,
    options::{McpRunMode, Mode, Options},
    protocol::{self, Trace},
    renderer::Renderer,
    session::{ConfirmRequest, ControlCommand, SessionEvent},
};

pub const DEFAULT_TIMEOUT_SECS: u64 = 90;
pub const MIN_TIMEOUT_SECS: u64 = 5;
pub const MAX_TIMEOUT_SECS: u64 = 300;
pub const DEFAULT_ANNOTATE_KEEP_INK_SECS: u64 = 15;
pub const MAX_KEEP_INK_SECS: u64 = 300;
pub const DEFAULT_CONFIRM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_GOAL_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpTarget {
    Linux,
    AndroidAdb {
        serial: Option<String>,
    },
    AndroidApp {
        endpoint: String,
        token: Option<String>,
    },
}

impl McpTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::AndroidAdb { .. } => "android-adb",
            Self::AndroidApp { .. } => "android-app",
        }
    }

    fn parse_from_obj(obj: &serde_json::Map<String, Value>) -> Result<Self> {
        let raw_target = match obj.get("target") {
            None | Some(Value::Null) => "linux",
            Some(Value::String(s)) => s.trim(),
            Some(_) => bail!("Parameter 'target' must be a string"),
        };
        let serial = obj
            .get("serial")
            .or_else(|| obj.get("adb_serial"))
            .map(|v| {
                v.as_str()
                    .context("Parameter 'serial' must be a string")
                    .map(|s| s.trim().to_owned())
            })
            .transpose()?
            .filter(|s| !s.is_empty());
        let explicit_endpoint = obj
            .get("endpoint")
            .map(|v| {
                v.as_str()
                    .context("Parameter 'endpoint' must be a string")
                    .map(|s| s.trim().to_owned())
            })
            .transpose()?
            .filter(|s| !s.is_empty());
        let explicit_token = obj
            .get("token")
            .map(|v| {
                v.as_str()
                    .context("Parameter 'token' must be a string")
                    .map(|s| s.trim().to_owned())
            })
            .transpose()?
            .filter(|s| !s.is_empty());

        match raw_target.to_ascii_lowercase().as_str() {
            "linux" | "" => Ok(Self::Linux),
            "android-adb" | "adb" => Ok(Self::AndroidAdb { serial }),
            "android-app" => {
                let endpoint = android_app::resolve_endpoint(explicit_endpoint.as_deref())
                    .context(
                        "target='android-app' requires 'endpoint' (e.g. http://192.168.1.50:18765 or adb-forward:<serial>[:18765]) or FREEFALL_ANDROID_APP_ENDPOINT",
                    )?;
                android_app::AndroidAppEndpoint::parse(&endpoint)?;
                let token = android_app::resolve_token(explicit_token.as_deref());
                Ok(Self::AndroidApp { endpoint, token })
            }
            other => bail!(
                "Invalid target '{other}': expected one of 'linux', 'android-adb', 'android-app'"
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRequest {
    pub goal: String,
    pub target: McpTarget,
    pub mode: McpRunMode,
    pub timeout_secs: u64,
    pub auto_confirm: bool,
    pub keep_ink_secs: u64,
}

impl RunRequest {
    pub fn from_args(args: &Value) -> Result<Self> {
        let obj = args
            .as_object()
            .context("arguments must be a JSON object")?;
        let goal = obj
            .get("goal")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Missing required non-empty string parameter 'goal'")?
            .to_owned();
        if goal.len() > MAX_GOAL_BYTES {
            bail!("Parameter 'goal' exceeds maximum size of {MAX_GOAL_BYTES} bytes");
        }
        let target = McpTarget::parse_from_obj(obj)?;
        let mode = match obj.get("mode") {
            None | Some(Value::Null) => McpRunMode::Inspect,
            Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
                "inspect" => McpRunMode::Inspect,
                "annotate" => McpRunMode::Annotate,
                "operate" => McpRunMode::Operate,
                other => {
                    bail!("Invalid mode '{other}': expected one of 'inspect', 'annotate', 'operate'")
                }
            },
            Some(_) => bail!("Parameter 'mode' must be a string"),
        };
        if matches!(target, McpTarget::AndroidAdb { .. }) && mode == McpRunMode::Annotate {
            bail!(
                "mode='annotate' requires a screen overlay and is not supported for target='android-adb'; use mode='inspect' or mode='operate', or use target='android-app'"
            );
        }
        let timeout_secs = match obj.get("timeout_secs") {
            None | Some(Value::Null) => DEFAULT_TIMEOUT_SECS,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .context("Parameter 'timeout_secs' must be a positive integer")?;
                if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&raw) {
                    bail!(
                        "Parameter 'timeout_secs' must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"
                    );
                }
                raw
            }
        };
        let auto_confirm = match obj.get("auto_confirm") {
            None | Some(Value::Null) => false,
            Some(v) => v
                .as_bool()
                .context("Parameter 'auto_confirm' must be a boolean")?,
        };
        let default_keep_ink = if mode == McpRunMode::Annotate {
            DEFAULT_ANNOTATE_KEEP_INK_SECS
        } else {
            0
        };
        let keep_ink_secs = match obj.get("keep_ink_secs") {
            None | Some(Value::Null) => default_keep_ink,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .context("Parameter 'keep_ink_secs' must be a non-negative integer")?;
                if raw > MAX_KEEP_INK_SECS {
                    bail!("Parameter 'keep_ink_secs' must be at most {MAX_KEEP_INK_SECS}");
                }
                raw
            }
        };
        Ok(Self {
            goal,
            target,
            mode,
            timeout_secs,
            auto_confirm,
            keep_ink_secs,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmArgs {
    pub session_id: String,
    pub allow: bool,
    pub timeout_secs: u64,
}

impl ConfirmArgs {
    pub fn from_args(args: &Value) -> Result<Self> {
        let obj = args
            .as_object()
            .context("arguments must be a JSON object")?;
        let session_id = obj
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("Missing required non-empty string parameter 'session_id'")?
            .to_owned();
        let allow = obj
            .get("allow")
            .and_then(Value::as_bool)
            .context("Missing required boolean parameter 'allow'")?;
        let timeout_secs = match obj.get("timeout_secs") {
            None | Some(Value::Null) => DEFAULT_TIMEOUT_SECS,
            Some(v) => {
                let raw = v
                    .as_u64()
                    .context("Parameter 'timeout_secs' must be a positive integer")?;
                if !(MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&raw) {
                    bail!(
                        "Parameter 'timeout_secs' must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"
                    );
                }
                raw
            }
        };
        Ok(Self {
            session_id,
            allow,
            timeout_secs,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusArgs {
    pub endpoint: Option<String>,
    pub token: Option<String>,
}

impl StatusArgs {
    pub fn from_args(args: &Value) -> Result<Self> {
        let obj = args
            .as_object()
            .context("arguments must be a JSON object")?;
        let endpoint = obj
            .get("endpoint")
            .map(|v| {
                v.as_str()
                    .context("Parameter 'endpoint' must be a string")
                    .map(|s| s.trim().to_owned())
            })
            .transpose()?
            .filter(|s| !s.is_empty());
        if let Some(ref ep) = endpoint {
            android_app::AndroidAppEndpoint::parse(ep)?;
        }
        let token = obj
            .get("token")
            .map(|v| {
                v.as_str()
                    .context("Parameter 'token' must be a string")
                    .map(|s| s.trim().to_owned())
            })
            .transpose()?
            .filter(|s| !s.is_empty());
        Ok(Self { endpoint, token })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StopArgs {
    pub endpoint: Option<String>,
    pub token: Option<String>,
}

impl StopArgs {
    pub fn from_args(args: &Value) -> Result<Self> {
        let parsed = StatusArgs::from_args(args)?;
        Ok(Self {
            endpoint: parsed.endpoint,
            token: parsed.token,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ActionRecord {
    pub command_type: String,
    pub summary: String,
    pub succeeded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PendingConfirmationInfo {
    pub command_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl From<&ConfirmRequest> for PendingConfirmationInfo {
    fn from(req: &ConfirmRequest) -> Self {
        Self {
            command_id: req.command_id.clone(),
            title: req.title.clone(),
            detail: req.detail.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RunResult {
    pub status: &'static str,
    pub session_id: String,
    pub target: &'static str,
    pub mode: &'static str,
    pub reply: String,
    pub actions: Vec<ActionRecord>,
    pub pending_confirmation: Option<PendingConfirmationInfo>,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ink_kept_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RunResult {
    pub fn is_error(&self) -> bool {
        self.status == "error"
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct StopResult {
    pub status: &'static str,
    pub stopped_session_id: Option<String>,
    pub cleared_overlay: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_stop: Option<Value>,
}

pub struct StartedSession {
    pub control_tx: mpsc::Sender<ControlCommand>,
    pub events_rx: mpsc::UnboundedReceiver<SessionEvent>,
    pub cancel: CancellationToken,
    pub task: JoinHandle<Result<()>>,
    pub retained_renderer: Option<Renderer>,
}

#[async_trait]
pub trait SessionStarter: Send + Sync {
    async fn start(
        &self,
        opts: Options,
        preserve_overlay_on_reset: bool,
    ) -> Result<StartedSession>;
}

pub struct LiveSessionStarter;

#[async_trait]
impl SessionStarter for LiveSessionStarter {
    async fn start(
        &self,
        opts: Options,
        preserve_overlay_on_reset: bool,
    ) -> Result<StartedSession> {
        auth::resolve_for(&opts.accounts)
            .await
            .context("Freefall credentials unavailable; run `freefall --login` or sign in to Codex")?;
        let trace = Trace::open(opts.trace.as_deref())?;
        let mut backend = Backend::open(&opts).await?;
        let retained_renderer = if preserve_overlay_on_reset {
            backend.set_preserve_overlay_on_reset(true);
            backend.renderer.clone()
        } else {
            None
        };
        let (control_tx, control_rx) = mpsc::channel(32);
        let (observer_tx, events_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let cancel_clone = cancel.clone();
        let task = tokio::spawn(async move {
            crate::native::run_controlled(
                &opts,
                backend,
                trace,
                control_rx,
                observer_tx,
                cancel_clone,
            )
            .await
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

struct RunningSessionSlot {
    session_id: String,
    target: &'static str,
    mode: McpRunMode,
    started_at: Instant,
    cancel: CancellationToken,
    stopped_by_kill_switch: Arc<AtomicBool>,
    finished_notify: Arc<Notify>,
    remote_endpoint: Option<(String, Option<String>)>,
}

struct PendingSessionSlot {
    session_id: String,
    target: &'static str,
    mode: McpRunMode,
    started_at: Instant,
    keep_ink_secs: u64,
    pending_confirmation: ConfirmRequest,
    control_tx: mpsc::Sender<ControlCommand>,
    events_rx: mpsc::UnboundedReceiver<SessionEvent>,
    cancel: CancellationToken,
    task: JoinHandle<Result<()>>,
    retained_renderer: Option<Renderer>,
    replies: Vec<String>,
    actions: Vec<ActionRecord>,
    last_status: Option<String>,
    has_ink: bool,
    idle_watchdog_cancel: CancellationToken,
}

struct RemotePendingSlot {
    session_id: String,
    mode: McpRunMode,
    started_at: Instant,
    pending_confirmation: PendingConfirmationInfo,
    app: ConnectedAndroidApp,
    idle_watchdog_cancel: CancellationToken,
}

enum SessionSlot {
    Idle,
    Running(RunningSessionSlot),
    PendingConfirmation(Box<PendingSessionSlot>),
    RemotePendingConfirmation(Box<RemotePendingSlot>),
}

struct RetainedInkSlot {
    generation: u64,
    renderer: Renderer,
    expires_at: Instant,
    cancel: CancellationToken,
}

#[derive(Default)]
struct RunAccumulator {
    replies: Vec<String>,
    actions: Vec<ActionRecord>,
    last_status: Option<String>,
    has_ink: bool,
}

impl RunAccumulator {
    fn observe(&mut self, event: SessionEvent) -> Option<ConfirmRequest> {
        match event {
            SessionEvent::Reply(text) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() && self.replies.last().is_none_or(|prev| prev != trimmed) {
                    self.replies.push(trimmed.to_owned());
                }
                None
            }
            SessionEvent::CommandExecuted {
                command_type,
                summary,
                succeeded,
                error,
                duration_ms,
            } => {
                self.actions.push(ActionRecord {
                    command_type,
                    summary,
                    succeeded,
                    error,
                    duration_ms,
                });
                None
            }
            SessionEvent::OverlayHasInk(has_ink) => {
                self.has_ink = has_ink;
                None
            }
            SessionEvent::Cleared => {
                self.has_ink = false;
                None
            }
            SessionEvent::Status { text, .. } => {
                let trimmed = text.trim();
                if !trimmed.is_empty()
                    && !trimmed.starts_with("Safety check")
                    && !trimmed.starts_with("Allowed:")
                    && !trimmed.starts_with("Confirm:")
                {
                    self.last_status = Some(trimmed.to_owned());
                }
                None
            }
            SessionEvent::ConfirmPrompt(Some(req)) => Some(req),
            _ => None,
        }
    }

    fn reply_text(&self) -> String {
        if !self.replies.is_empty() {
            self.replies.join("\n")
        } else {
            self.last_status.clone().unwrap_or_default()
        }
    }
}

pub struct McpManager {
    base_opts: Options,
    starter: Arc<dyn SessionStarter>,
    slot: Mutex<SessionSlot>,
    retained_ink: Mutex<Option<RetainedInkSlot>>,
    ink_generation: AtomicU64,
    confirm_idle_timeout: Duration,
}

impl McpManager {
    pub fn new(base_opts: Options) -> Arc<Self> {
        Self::with_starter(
            base_opts,
            Arc::new(LiveSessionStarter),
            DEFAULT_CONFIRM_IDLE_TIMEOUT,
        )
    }

    pub fn with_starter(
        base_opts: Options,
        starter: Arc<dyn SessionStarter>,
        confirm_idle_timeout: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            base_opts,
            starter,
            slot: Mutex::new(SessionSlot::Idle),
            retained_ink: Mutex::new(None),
            ink_generation: AtomicU64::new(0),
            confirm_idle_timeout,
        })
    }

    pub async fn status(self: &Arc<Self>, args: StatusArgs) -> Value {
        let (auth_status, adb_inventory) = tokio::join!(
            auth::inspect_status_for(&self.base_opts.accounts),
            android_app::probe_adb_inventory()
        );
        let auth_json = match auth_status {
            AuthStatus::SignedIn(summary) => json!({
                "signed_in": true,
                "source": summary.source_label(),
                "account": summary.display_label(),
                "expired": summary.expired,
                "needs_refresh": summary.needs_refresh,
            }),
            AuthStatus::SignedOut { reason } => json!({
                "signed_in": false,
                "source": Value::Null,
                "account": Value::Null,
                "expired": false,
                "needs_refresh": false,
                "reason": reason.map(|r| auth::redact_known_secrets(&r)),
            }),
            AuthStatus::Unknown => json!({
                "signed_in": false,
                "source": Value::Null,
                "account": Value::Null,
                "expired": false,
                "needs_refresh": false,
                "reason": "Authentication state unknown",
            }),
        };

        let display_mode = protocol::current_display_mode();
        let compositor = format!("{:?}", crate::backend::capture::current_compositor());
        let wayland_display = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let x11_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        let xdg_session_type = std::env::var("XDG_SESSION_TYPE")
            .ok()
            .filter(|v| !v.is_empty());
        let freefall_rtc_available = crate::process::sibling("freefall-rtc").is_ok();

        let retained_ink_remaining_secs = {
            let guard = self.retained_ink.lock().unwrap();
            guard.as_ref().map(|ink| {
                ink.expires_at
                    .saturating_duration_since(Instant::now())
                    .as_secs()
            })
        };

        let (state, active_session) = {
            let guard = self.slot.lock().unwrap();
            match &*guard {
                SessionSlot::Idle => {
                    let s = if retained_ink_remaining_secs.is_some() {
                        "retaining_ink"
                    } else {
                        "idle"
                    };
                    (s, Value::Null)
                }
                SessionSlot::Running(running) => (
                    "running",
                    json!({
                        "session_id": running.session_id,
                        "target": running.target,
                        "mode": running.mode.as_str(),
                        "state": "running",
                        "elapsed_ms": running.started_at.elapsed().as_millis() as u64,
                        "pending_confirmation": Value::Null,
                    }),
                ),
                SessionSlot::PendingConfirmation(pending) => (
                    "needs_confirmation",
                    json!({
                        "session_id": pending.session_id,
                        "target": pending.target,
                        "mode": pending.mode.as_str(),
                        "state": "needs_confirmation",
                        "elapsed_ms": pending.started_at.elapsed().as_millis() as u64,
                        "pending_confirmation": PendingConfirmationInfo::from(&pending.pending_confirmation),
                    }),
                ),
                SessionSlot::RemotePendingConfirmation(pending) => (
                    "needs_confirmation",
                    json!({
                        "session_id": pending.session_id,
                        "target": "android-app",
                        "mode": pending.mode.as_str(),
                        "state": "needs_confirmation",
                        "elapsed_ms": pending.started_at.elapsed().as_millis() as u64,
                        "pending_confirmation": pending.pending_confirmation,
                    }),
                ),
            }
        };

        let android_app_status = match android_app::resolve_endpoint(args.endpoint.as_deref()) {
            Some(ep) => {
                let token = android_app::resolve_token(args.token.as_deref());
                match ConnectedAndroidApp::connect(&ep, token).await {
                    Ok(conn) => {
                        let probed = conn.get_status().await;
                        conn.close().await;
                        match probed {
                            Ok(val) => json!({
                                "configured": true,
                                "reachable": true,
                                "endpoint": ep,
                                "status": val,
                            }),
                            Err(err) => json!({
                                "configured": true,
                                "reachable": false,
                                "endpoint": ep,
                                "error": auth::redact_known_secrets(&format!("{err:#}")),
                            }),
                        }
                    }
                    Err(err) => json!({
                        "configured": true,
                        "reachable": false,
                        "endpoint": ep,
                        "error": auth::redact_known_secrets(&format!("{err:#}")),
                    }),
                }
            }
            None => Value::Null,
        };

        let log_path =
            crate::log_file::active_log_path().map(|p| crate::config::display_path(&p));

        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "state": state,
            "auth": auth_json,
            "environment": {
                "display_mode": display_mode,
                "compositor": compositor,
                "wayland": wayland_display,
                "x11": x11_display,
                "xdg_session_type": xdg_session_type,
                "freefall_rtc_available": freefall_rtc_available,
            },
            "android_adb": adb_inventory,
            "android_app": android_app_status,
            "active_session": active_session,
            "retained_ink_remaining_secs": retained_ink_remaining_secs,
            "log_path": log_path,
        })
    }

    pub async fn run(
        self: &Arc<Self>,
        req: RunRequest,
        request_cancel: CancellationToken,
    ) -> Result<RunResult> {
        if let McpTarget::AndroidApp { endpoint, token } = req.target.clone() {
            return self
                .run_android_app(req, endpoint, token, request_cancel)
                .await;
        }

        // Clear any leftover retained annotation overlay before opening a fresh session.
        self.clear_retained_ink().await;

        let target_label = req.target.as_str();
        let session_id = format!("ff_{}", Uuid::new_v4().simple());
        let started_at = Instant::now();
        let cancel = CancellationToken::new();
        let stopped_by_kill_switch = Arc::new(AtomicBool::new(false));
        let finished_notify = Arc::new(Notify::new());

        // Reserve the single active session slot atomically.
        self.reserve_running_slot(RunningSessionSlot {
            session_id: session_id.clone(),
            target: target_label,
            mode: req.mode,
            started_at,
            cancel: cancel.clone(),
            stopped_by_kill_switch: Arc::clone(&stopped_by_kill_switch),
            finished_notify: Arc::clone(&finished_notify),
            remote_endpoint: None,
        })?;

        let mut run_opts = self.base_opts.clone();
        match &req.target {
            McpTarget::Linux => {
                run_opts.mode = Mode::Linux;
                run_opts.adb_serial = None;
            }
            McpTarget::AndroidAdb { serial } => {
                run_opts.mode = Mode::Android;
                run_opts.adb_serial = serial.clone();
            }
            McpTarget::AndroidApp { .. } => unreachable!(),
        }
        run_opts.set_mcp_mode(Some(req.mode));
        run_opts.set_prompt(Some(req.goal.clone()));
        run_opts.set_mic(false);
        run_opts.set_system_audio(false);
        run_opts.set_overlay(req.mode != McpRunMode::Inspect && run_opts.mode == Mode::Linux);
        run_opts.set_ask_approval(req.mode == McpRunMode::Operate && !req.auto_confirm);

        let preserve_overlay =
            run_opts.mode == Mode::Linux && req.mode == McpRunMode::Annotate && req.keep_ink_secs > 0;
        let started = match self.starter.start(run_opts, preserve_overlay).await {
            Ok(started) => started,
            Err(err) => {
                self.release_running_slot(&session_id);
                let msg = auth::redact_known_secrets(&format!("{err:#}"));
                return Ok(RunResult {
                    status: "error",
                    session_id,
                    target: target_label,
                    mode: req.mode.as_str(),
                    reply: String::new(),
                    actions: Vec::new(),
                    pending_confirmation: None,
                    duration_ms: started_at.elapsed().as_millis() as u64,
                    ink_kept_secs: None,
                    error: Some(msg),
                });
            }
        };

        let bridge_cancel = cancel.clone();
        let session_cancel = started.cancel.clone();
        let req_cancel = request_cancel.clone();
        let bridge_task = tokio::spawn(async move {
            tokio::select! {
                _ = bridge_cancel.cancelled() => session_cancel.cancel(),
                _ = req_cancel.cancelled() => session_cancel.cancel(),
                _ = session_cancel.cancelled() => {}
            }
        });

        let result = self
            .drive_session(
                session_id,
                target_label,
                req.mode,
                started_at,
                req.timeout_secs,
                req.keep_ink_secs,
                started.control_tx,
                started.events_rx,
                started.cancel,
                started.task,
                started.retained_renderer,
                RunAccumulator::default(),
                stopped_by_kill_switch,
                request_cancel,
            )
            .await;

        bridge_task.abort();
        Ok(result)
    }

    async fn run_android_app(
        self: &Arc<Self>,
        req: RunRequest,
        endpoint: String,
        token: Option<String>,
        request_cancel: CancellationToken,
    ) -> Result<RunResult> {
        let local_id = format!("ff_app_{}", Uuid::new_v4().simple());
        let started_at = Instant::now();
        let cancel = CancellationToken::new();
        let stopped_by_kill_switch = Arc::new(AtomicBool::new(false));
        let finished_notify = Arc::new(Notify::new());

        self.reserve_running_slot(RunningSessionSlot {
            session_id: local_id.clone(),
            target: "android-app",
            mode: req.mode,
            started_at,
            cancel: cancel.clone(),
            stopped_by_kill_switch: Arc::clone(&stopped_by_kill_switch),
            finished_notify: Arc::clone(&finished_notify),
            remote_endpoint: Some((endpoint.clone(), token.clone())),
        })?;

        let app = match ConnectedAndroidApp::connect(&endpoint, token).await {
            Ok(app) => app,
            Err(err) => {
                self.release_running_slot(&local_id);
                return Ok(RunResult {
                    status: "error",
                    session_id: local_id,
                    target: "android-app",
                    mode: req.mode.as_str(),
                    reply: String::new(),
                    actions: Vec::new(),
                    pending_confirmation: None,
                    duration_ms: started_at.elapsed().as_millis() as u64,
                    ink_kept_secs: None,
                    error: Some(auth::redact_known_secrets(&format!("{err:#}"))),
                });
            }
        };

        let body = json!({
            "goal": req.goal,
            "mode": req.mode.as_str(),
            "timeout_secs": req.timeout_secs,
            "auto_confirm": req.auto_confirm,
            "keep_ink_secs": req.keep_ink_secs,
        });

        let wait = Duration::from_secs(req.timeout_secs);
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = app.post_stop().await;
                app.close().await;
                self.release_running_slot(&local_id);
                return Ok(RunResult {
                    status: "stopped",
                    session_id: local_id,
                    target: "android-app",
                    mode: req.mode.as_str(),
                    reply: String::new(),
                    actions: Vec::new(),
                    pending_confirmation: None,
                    duration_ms: started_at.elapsed().as_millis() as u64,
                    ink_kept_secs: None,
                    error: None,
                });
            }
            _ = request_cancel.cancelled() => {
                let _ = app.post_stop().await;
                app.close().await;
                self.release_running_slot(&local_id);
                return Ok(RunResult {
                    status: "stopped",
                    session_id: local_id,
                    target: "android-app",
                    mode: req.mode.as_str(),
                    reply: String::new(),
                    actions: Vec::new(),
                    pending_confirmation: None,
                    duration_ms: started_at.elapsed().as_millis() as u64,
                    ink_kept_secs: None,
                    error: None,
                });
            }
            res = app.post_run(&body, wait) => res,
        };

        self.finalize_remote_app_response(local_id, req.mode, started_at, app, response)
            .await
    }

    async fn finalize_remote_app_response(
        self: &Arc<Self>,
        slot_id: String,
        mode: McpRunMode,
        started_at: Instant,
        app: ConnectedAndroidApp,
        response: Result<Value>,
    ) -> Result<RunResult> {
        match response {
            Ok(val) => {
                let status_str = val["status"].as_str().unwrap_or("completed");
                let remote_session_id = val["session_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&slot_id)
                    .to_owned();
                let reply = val["reply"].as_str().unwrap_or_default().to_owned();
                let actions: Vec<ActionRecord> = val
                    .get("actions")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .map(|item| ActionRecord {
                                command_type: item["command_type"]
                                    .as_str()
                                    .unwrap_or("unknown")
                                    .to_owned(),
                                summary: item["summary"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned(),
                                succeeded: item["succeeded"].as_bool().unwrap_or(true),
                                error: item["error"].as_str().map(ToOwned::to_owned),
                                duration_ms: item["duration_ms"].as_u64().unwrap_or(0),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let pending_confirmation = val
                    .get("pending_confirmation")
                    .and_then(Value::as_object)
                    .map(|obj| PendingConfirmationInfo {
                        command_id: obj
                            .get("command_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        title: obj
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("Confirmation requested")
                            .to_owned(),
                        detail: obj
                            .get("detail")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                    });
                let duration_ms = val["duration_ms"]
                    .as_u64()
                    .unwrap_or_else(|| started_at.elapsed().as_millis() as u64);
                let ink_kept_secs = val["ink_kept_secs"].as_u64();
                let error = val["error"]
                    .as_str()
                    .map(|e| auth::redact_known_secrets(e));

                if status_str == "needs_confirmation" {
                    let info = pending_confirmation.clone().unwrap_or(PendingConfirmationInfo {
                        command_id: String::new(),
                        title: "Action confirmation requested".to_owned(),
                        detail: None,
                    });
                    self.park_remote_pending(RemotePendingSlot {
                        session_id: remote_session_id.clone(),
                        mode,
                        started_at,
                        pending_confirmation: info,
                        app,
                        idle_watchdog_cancel: CancellationToken::new(),
                    });
                    return Ok(RunResult {
                        status: "needs_confirmation",
                        session_id: remote_session_id,
                        target: "android-app",
                        mode: mode.as_str(),
                        reply,
                        actions,
                        pending_confirmation,
                        duration_ms,
                        ink_kept_secs,
                        error,
                    });
                }

                app.close().await;
                self.release_running_slot(&slot_id);
                let canonical_status = match status_str {
                    "completed" => "completed",
                    "timeout" => "timeout",
                    "stopped" => "stopped",
                    _ => "error",
                };
                Ok(RunResult {
                    status: canonical_status,
                    session_id: remote_session_id,
                    target: "android-app",
                    mode: mode.as_str(),
                    reply,
                    actions,
                    pending_confirmation: None,
                    duration_ms,
                    ink_kept_secs,
                    error,
                })
            }
            Err(err) => {
                app.close().await;
                self.release_running_slot(&slot_id);
                Ok(RunResult {
                    status: "error",
                    session_id: slot_id,
                    target: "android-app",
                    mode: mode.as_str(),
                    reply: String::new(),
                    actions: Vec::new(),
                    pending_confirmation: None,
                    duration_ms: started_at.elapsed().as_millis() as u64,
                    ink_kept_secs: None,
                    error: Some(auth::redact_known_secrets(&format!("{err:#}"))),
                })
            }
        }
    }

    fn reserve_running_slot(&self, running: RunningSessionSlot) -> Result<()> {
        let mut slot = self.slot.lock().unwrap();
        match &*slot {
            SessionSlot::Idle => {
                *slot = SessionSlot::Running(running);
                Ok(())
            }
            SessionSlot::Running(active) => {
                bail!(
                    "Another Freefall session ({}) is currently running on '{}' in '{}' mode. Wait for it to finish or call freefall_stop.",
                    active.session_id,
                    active.target,
                    active.mode.as_str()
                );
            }
            SessionSlot::PendingConfirmation(pending) => {
                bail!(
                    "Freefall session ({}) is waiting for confirmation ('{}'). Call freefall_confirm or freefall_stop first.",
                    pending.session_id,
                    pending.pending_confirmation.title
                );
            }
            SessionSlot::RemotePendingConfirmation(pending) => {
                bail!(
                    "Android app session ({}) is waiting for confirmation ('{}'). Call freefall_confirm or freefall_stop first.",
                    pending.session_id,
                    pending.pending_confirmation.title
                );
            }
        }
    }

    pub async fn confirm(
        self: &Arc<Self>,
        args: ConfirmArgs,
        request_cancel: CancellationToken,
    ) -> Result<RunResult> {
        enum ClaimedPending {
            Local(Box<PendingSessionSlot>),
            Remote(Box<RemotePendingSlot>),
        }

        let cancel = CancellationToken::new();
        let stopped_by_kill_switch = Arc::new(AtomicBool::new(false));
        let finished_notify = Arc::new(Notify::new());

        let claimed = {
            let mut slot = self.slot.lock().unwrap();
            match std::mem::replace(&mut *slot, SessionSlot::Idle) {
                SessionSlot::PendingConfirmation(p) if p.session_id == args.session_id => {
                    p.idle_watchdog_cancel.cancel();
                    *slot = SessionSlot::Running(RunningSessionSlot {
                        session_id: p.session_id.clone(),
                        target: p.target,
                        mode: p.mode,
                        started_at: p.started_at,
                        cancel: cancel.clone(),
                        stopped_by_kill_switch: Arc::clone(&stopped_by_kill_switch),
                        finished_notify: Arc::clone(&finished_notify),
                        remote_endpoint: None,
                    });
                    ClaimedPending::Local(p)
                }
                SessionSlot::RemotePendingConfirmation(p) if p.session_id == args.session_id => {
                    p.idle_watchdog_cancel.cancel();
                    *slot = SessionSlot::Running(RunningSessionSlot {
                        session_id: p.session_id.clone(),
                        target: "android-app",
                        mode: p.mode,
                        started_at: p.started_at,
                        cancel: cancel.clone(),
                        stopped_by_kill_switch: Arc::clone(&stopped_by_kill_switch),
                        finished_notify: Arc::clone(&finished_notify),
                        remote_endpoint: Some((p.app.base_url.clone(), p.app.token.clone())),
                    });
                    ClaimedPending::Remote(p)
                }
                SessionSlot::PendingConfirmation(p) => {
                    let existing = p.session_id.clone();
                    *slot = SessionSlot::PendingConfirmation(p);
                    bail!(
                        "Session ID '{}' does not match pending confirmation session '{}'",
                        args.session_id,
                        existing
                    );
                }
                SessionSlot::RemotePendingConfirmation(p) => {
                    let existing = p.session_id.clone();
                    *slot = SessionSlot::RemotePendingConfirmation(p);
                    bail!(
                        "Session ID '{}' does not match pending Android app confirmation session '{}'",
                        args.session_id,
                        existing
                    );
                }
                SessionSlot::Running(r) => {
                    let existing = r.session_id.clone();
                    *slot = SessionSlot::Running(r);
                    bail!(
                        "Session '{}' is currently running and not waiting for confirmation",
                        existing
                    );
                }
                SessionSlot::Idle => {
                    bail!(
                        "No pending confirmation session found for '{}' (it may have timed out or already finished)",
                        args.session_id
                    );
                }
            }
        };

        match claimed {
            ClaimedPending::Remote(p) => {
                let body = json!({
                    "session_id": p.session_id,
                    "allow": args.allow,
                    "timeout_secs": args.timeout_secs,
                });
                let wait = Duration::from_secs(args.timeout_secs);
                let resp = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = p.app.post_stop().await;
                        p.app.close().await;
                        self.release_running_slot(&p.session_id);
                        return Ok(RunResult {
                            status: "stopped",
                            session_id: p.session_id,
                            target: "android-app",
                            mode: p.mode.as_str(),
                            reply: String::new(),
                            actions: Vec::new(),
                            pending_confirmation: None,
                            duration_ms: p.started_at.elapsed().as_millis() as u64,
                            ink_kept_secs: None,
                            error: None,
                        });
                    }
                    _ = request_cancel.cancelled() => {
                        let _ = p.app.post_stop().await;
                        p.app.close().await;
                        self.release_running_slot(&p.session_id);
                        return Ok(RunResult {
                            status: "stopped",
                            session_id: p.session_id,
                            target: "android-app",
                            mode: p.mode.as_str(),
                            reply: String::new(),
                            actions: Vec::new(),
                            pending_confirmation: None,
                            duration_ms: p.started_at.elapsed().as_millis() as u64,
                            ink_kept_secs: None,
                            error: None,
                        });
                    }
                    res = p.app.post_confirm(&body, wait) => res,
                };
                self.finalize_remote_app_response(
                    p.session_id,
                    p.mode,
                    p.started_at,
                    p.app,
                    resp,
                )
                .await
            }
            ClaimedPending::Local(pending) => {
                let PendingSessionSlot {
                    session_id,
                    target,
                    mode,
                    started_at,
                    keep_ink_secs,
                    pending_confirmation,
                    control_tx,
                    events_rx,
                    cancel: session_cancel,
                    task,
                    retained_renderer,
                    replies,
                    actions,
                    last_status,
                    has_ink,
                    ..
                } = *pending;

                if control_tx
                    .send(ControlCommand::ConfirmResponse {
                        command_id: pending_confirmation.command_id.clone(),
                        approved: args.allow,
                    })
                    .await
                    .is_err()
                {
                    let _ = self
                        .teardown_session(
                            &session_id,
                            &session_cancel,
                            Some(&control_tx),
                            task,
                            retained_renderer,
                        )
                        .await;
                    return Ok(RunResult {
                        status: "error",
                        session_id,
                        target,
                        mode: mode.as_str(),
                        reply: String::new(),
                        actions,
                        pending_confirmation: None,
                        duration_ms: started_at.elapsed().as_millis() as u64,
                        ink_kept_secs: None,
                        error: Some(
                            "Session closed before confirmation could be delivered".to_owned(),
                        ),
                    });
                }

                let bridge_cancel = cancel.clone();
                let sc = session_cancel.clone();
                let rc = request_cancel.clone();
                let bridge_task = tokio::spawn(async move {
                    tokio::select! {
                        _ = bridge_cancel.cancelled() => sc.cancel(),
                        _ = rc.cancelled() => sc.cancel(),
                        _ = sc.cancelled() => {}
                    }
                });

                let acc = RunAccumulator {
                    replies,
                    actions,
                    last_status,
                    has_ink,
                };

                let result = self
                    .drive_session(
                        session_id,
                        target,
                        mode,
                        started_at,
                        args.timeout_secs,
                        keep_ink_secs,
                        control_tx,
                        events_rx,
                        session_cancel,
                        task,
                        retained_renderer,
                        acc,
                        stopped_by_kill_switch,
                        request_cancel,
                    )
                    .await;

                bridge_task.abort();
                Ok(result)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_session(
        self: &Arc<Self>,
        session_id: String,
        target: &'static str,
        mode: McpRunMode,
        started_at: Instant,
        timeout_secs: u64,
        keep_ink_secs: u64,
        control_tx: mpsc::Sender<ControlCommand>,
        mut events_rx: mpsc::UnboundedReceiver<SessionEvent>,
        session_cancel: CancellationToken,
        mut task: JoinHandle<Result<()>>,
        retained_renderer: Option<Renderer>,
        mut acc: RunAccumulator,
        stopped_by_kill_switch: Arc<AtomicBool>,
        request_cancel: CancellationToken,
    ) -> RunResult {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

        loop {
            tokio::select! {
                biased;
                _ = session_cancel.cancelled() => {
                    let was_kill_switch = stopped_by_kill_switch.load(Ordering::Acquire)
                        || request_cancel.is_cancelled();
                    let _ = self
                        .teardown_session(
                            &session_id,
                            &session_cancel,
                            Some(&control_tx),
                            task,
                            retained_renderer,
                        )
                        .await;
                    drain_remaining_events(&mut events_rx, &mut acc);
                    return RunResult {
                        status: if was_kill_switch { "stopped" } else { "error" },
                        session_id,
                        target,
                        mode: mode.as_str(),
                        reply: acc.reply_text(),
                        actions: acc.actions,
                        pending_confirmation: None,
                        duration_ms: started_at.elapsed().as_millis() as u64,
                        ink_kept_secs: None,
                        error: (!was_kill_switch).then(|| "Session cancelled unexpectedly".to_owned()),
                    };
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = self
                        .teardown_session(
                            &session_id,
                            &session_cancel,
                            Some(&control_tx),
                            task,
                            retained_renderer,
                        )
                        .await;
                    drain_remaining_events(&mut events_rx, &mut acc);
                    return RunResult {
                        status: "timeout",
                        session_id,
                        target,
                        mode: mode.as_str(),
                        reply: acc.reply_text(),
                        actions: acc.actions,
                        pending_confirmation: None,
                        duration_ms: started_at.elapsed().as_millis() as u64,
                        ink_kept_secs: None,
                        error: Some(format!("Timed out after {timeout_secs}s")),
                    };
                }
                maybe_event = events_rx.recv() => {
                    let Some(event) = maybe_event else {
                        let outcome = await_task(&mut task).await;
                        return self
                            .finalize_completed(
                                session_id,
                                target,
                                mode,
                                started_at,
                                keep_ink_secs,
                                outcome,
                                acc,
                                retained_renderer,
                                stopped_by_kill_switch.load(Ordering::Acquire),
                            )
                            .await;
                    };
                    if let Some(confirm_req) = acc.observe(event) {
                        let info = PendingConfirmationInfo::from(&confirm_req);
                        let reply = acc.reply_text();
                        let actions = acc.actions.clone();
                        let duration_ms = started_at.elapsed().as_millis() as u64;
                        self.park_pending_confirmation(PendingSessionSlot {
                            session_id: session_id.clone(),
                            target,
                            mode,
                            started_at,
                            keep_ink_secs,
                            pending_confirmation: confirm_req,
                            control_tx,
                            events_rx,
                            cancel: session_cancel,
                            task,
                            retained_renderer,
                            replies: acc.replies,
                            actions: acc.actions,
                            last_status: acc.last_status,
                            has_ink: acc.has_ink,
                            idle_watchdog_cancel: CancellationToken::new(),
                        });
                        return RunResult {
                            status: "needs_confirmation",
                            session_id,
                            target,
                            mode: mode.as_str(),
                            reply,
                            actions,
                            pending_confirmation: Some(info),
                            duration_ms,
                            ink_kept_secs: None,
                            error: None,
                        };
                    }
                }
                join_res = &mut task => {
                    drain_remaining_events(&mut events_rx, &mut acc);
                    let outcome = flatten_join(join_res);
                    return self
                        .finalize_completed(
                            session_id,
                            target,
                            mode,
                            started_at,
                            keep_ink_secs,
                            outcome,
                            acc,
                            retained_renderer,
                            stopped_by_kill_switch.load(Ordering::Acquire),
                        )
                        .await;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_completed(
        self: &Arc<Self>,
        session_id: String,
        target: &'static str,
        mode: McpRunMode,
        started_at: Instant,
        keep_ink_secs: u64,
        outcome: Result<()>,
        acc: RunAccumulator,
        retained_renderer: Option<Renderer>,
        was_kill_switch: bool,
    ) -> RunResult {
        self.release_running_slot(&session_id);
        let duration_ms = started_at.elapsed().as_millis() as u64;

        if was_kill_switch {
            if let Some(renderer) = retained_renderer {
                let _ = renderer.reset().await;
            }
            return RunResult {
                status: "stopped",
                session_id,
                target,
                mode: mode.as_str(),
                reply: acc.reply_text(),
                actions: acc.actions,
                pending_confirmation: None,
                duration_ms,
                ink_kept_secs: None,
                error: None,
            };
        }

        match outcome {
            Ok(()) => {
                let ink_kept_secs =
                    if mode == McpRunMode::Annotate && acc.has_ink && keep_ink_secs > 0 {
                        if let Some(renderer) = retained_renderer {
                            self.install_retained_ink(renderer, Duration::from_secs(keep_ink_secs));
                            Some(keep_ink_secs)
                        } else {
                            None
                        }
                    } else {
                        if let Some(renderer) = retained_renderer {
                            let _ = renderer.reset().await;
                        }
                        None
                    };
                RunResult {
                    status: "completed",
                    session_id,
                    target,
                    mode: mode.as_str(),
                    reply: acc.reply_text(),
                    actions: acc.actions,
                    pending_confirmation: None,
                    duration_ms,
                    ink_kept_secs,
                    error: None,
                }
            }
            Err(err) => {
                if let Some(renderer) = retained_renderer {
                    let _ = renderer.reset().await;
                }
                RunResult {
                    status: "error",
                    session_id,
                    target,
                    mode: mode.as_str(),
                    reply: acc.reply_text(),
                    actions: acc.actions,
                    pending_confirmation: None,
                    duration_ms,
                    ink_kept_secs: None,
                    error: Some(auth::redact_known_secrets(&format!("{err:#}"))),
                }
            }
        }
    }

    fn park_pending_confirmation(self: &Arc<Self>, pending: PendingSessionSlot) {
        let sid = pending.session_id.clone();
        let watchdog_cancel = pending.idle_watchdog_cancel.clone();
        {
            let mut slot = self.slot.lock().unwrap();
            if let SessionSlot::Running(running) = &*slot {
                running.finished_notify.notify_waiters();
            }
            *slot = SessionSlot::PendingConfirmation(Box::new(pending));
        }

        let mgr = Arc::clone(self);
        let limit = self.confirm_idle_timeout;
        tokio::spawn(async move {
            tokio::select! {
                _ = watchdog_cancel.cancelled() => {}
                _ = tokio::time::sleep(limit) => {
                    mgr.expire_pending_confirmation(&sid).await;
                }
            }
        });
    }

    fn park_remote_pending(self: &Arc<Self>, pending: RemotePendingSlot) {
        let sid = pending.session_id.clone();
        let watchdog_cancel = pending.idle_watchdog_cancel.clone();
        {
            let mut slot = self.slot.lock().unwrap();
            if let SessionSlot::Running(running) = &*slot {
                running.finished_notify.notify_waiters();
            }
            *slot = SessionSlot::RemotePendingConfirmation(Box::new(pending));
        }

        let mgr = Arc::clone(self);
        let limit = self.confirm_idle_timeout;
        tokio::spawn(async move {
            tokio::select! {
                _ = watchdog_cancel.cancelled() => {}
                _ = tokio::time::sleep(limit) => {
                    mgr.expire_pending_confirmation(&sid).await;
                }
            }
        });
    }

    async fn expire_pending_confirmation(self: &Arc<Self>, expected_session_id: &str) {
        enum Expired {
            None,
            Local(Box<PendingSessionSlot>),
            Remote(Box<RemotePendingSlot>),
        }

        let expired = {
            let mut slot = self.slot.lock().unwrap();
            match &*slot {
                SessionSlot::PendingConfirmation(p) if p.session_id == expected_session_id => {
                    match std::mem::replace(&mut *slot, SessionSlot::Idle) {
                        SessionSlot::PendingConfirmation(p) => Expired::Local(p),
                        _ => Expired::None,
                    }
                }
                SessionSlot::RemotePendingConfirmation(p)
                    if p.session_id == expected_session_id =>
                {
                    match std::mem::replace(&mut *slot, SessionSlot::Idle) {
                        SessionSlot::RemotePendingConfirmation(p) => Expired::Remote(p),
                        _ => Expired::None,
                    }
                }
                _ => Expired::None,
            }
        };

        match expired {
            Expired::None => {}
            Expired::Local(p) => {
                crate::log_file::record(
                    "MCP",
                    &format!(
                        "Pending confirmation idle timeout reached; disconnecting session {}",
                        p.session_id
                    ),
                );
                p.cancel.cancel();
                let _ = p.control_tx.try_send(ControlCommand::Disconnect);
                let _ = timeout(TEARDOWN_TIMEOUT, p.task).await;
                if let Some(renderer) = p.retained_renderer {
                    let _ = renderer.reset().await;
                }
            }
            Expired::Remote(p) => {
                crate::log_file::record(
                    "MCP",
                    &format!(
                        "Remote Android app pending confirmation idle timeout reached; stopping session {}",
                        p.session_id
                    ),
                );
                let _ = p.app.post_stop().await;
                p.app.close().await;
            }
        }
    }

    fn release_running_slot(&self, session_id: &str) {
        let mut slot = self.slot.lock().unwrap();
        if let SessionSlot::Running(running) = &*slot
            && running.session_id == session_id
        {
            running.finished_notify.notify_waiters();
            *slot = SessionSlot::Idle;
        }
    }

    async fn teardown_session(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
        control_tx: Option<&mpsc::Sender<ControlCommand>>,
        mut task: JoinHandle<Result<()>>,
        retained_renderer: Option<Renderer>,
    ) {
        cancel.cancel();
        if let Some(tx) = control_tx {
            let _ = tx.try_send(ControlCommand::Disconnect);
        }
        if timeout(TEARDOWN_TIMEOUT, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
        }
        if let Some(renderer) = retained_renderer {
            let _ = renderer.reset().await;
        }
        self.release_running_slot(session_id);
    }

    fn install_retained_ink(self: &Arc<Self>, renderer: Renderer, ttl: Duration) {
        let generation = self.ink_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let cancel = CancellationToken::new();
        let expires_at = Instant::now() + ttl;
        let previous = {
            let mut guard = self.retained_ink.lock().unwrap();
            guard.replace(RetainedInkSlot {
                generation,
                renderer: renderer.clone(),
                expires_at,
                cancel: cancel.clone(),
            })
        };
        if let Some(prev) = previous {
            prev.cancel.cancel();
            tokio::spawn(async move {
                let _ = prev.renderer.reset().await;
            });
        }
        let mgr = Arc::clone(self);
        let timer_cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = timer_cancel.cancelled() => {}
                _ = renderer.ink_cleared() => {
                    mgr.drop_retained_ink_if_generation(generation).await;
                }
                _ = tokio::time::sleep(ttl) => {
                    mgr.drop_retained_ink_if_generation(generation).await;
                }
            }
        });
    }

    async fn drop_retained_ink_if_generation(&self, generation: u64) {
        let taken = {
            let mut guard = self.retained_ink.lock().unwrap();
            if guard
                .as_ref()
                .is_some_and(|slot| slot.generation == generation)
            {
                guard.take()
            } else {
                None
            }
        };
        if let Some(slot) = taken {
            slot.cancel.cancel();
            let _ = slot.renderer.reset().await;
        }
    }

    async fn clear_retained_ink(&self) -> bool {
        let taken = self.retained_ink.lock().unwrap().take();
        if let Some(slot) = taken {
            slot.cancel.cancel();
            let _ = slot.renderer.reset().await;
            true
        } else {
            false
        }
    }

    pub async fn stop_all(self: &Arc<Self>, args: StopArgs) -> StopResult {
        enum StopAction {
            None,
            CancelRunning {
                session_id: String,
                notify: Arc<Notify>,
                remote_endpoint: Option<(String, Option<String>)>,
            },
            TeardownPending(Box<PendingSessionSlot>),
            TeardownRemotePending(Box<RemotePendingSlot>),
        }

        let action = {
            let mut slot = self.slot.lock().unwrap();
            match &*slot {
                SessionSlot::Idle => StopAction::None,
                SessionSlot::Running(running) => {
                    running
                        .stopped_by_kill_switch
                        .store(true, Ordering::Release);
                    running.cancel.cancel();
                    StopAction::CancelRunning {
                        session_id: running.session_id.clone(),
                        notify: Arc::clone(&running.finished_notify),
                        remote_endpoint: running.remote_endpoint.clone(),
                    }
                }
                SessionSlot::PendingConfirmation(_) => {
                    match std::mem::replace(&mut *slot, SessionSlot::Idle) {
                        SessionSlot::PendingConfirmation(p) => StopAction::TeardownPending(p),
                        _ => StopAction::None,
                    }
                }
                SessionSlot::RemotePendingConfirmation(_) => {
                    match std::mem::replace(&mut *slot, SessionSlot::Idle) {
                        SessionSlot::RemotePendingConfirmation(p) => {
                            StopAction::TeardownRemotePending(p)
                        }
                        _ => StopAction::None,
                    }
                }
            }
        };

        let mut stopped_session_id = None;
        let mut cleared_overlay = false;
        let mut remote_stop = None;

        match action {
            StopAction::None => {}
            StopAction::CancelRunning {
                session_id,
                notify,
                remote_endpoint,
            } => {
                stopped_session_id = Some(session_id);
                let _ = timeout(TEARDOWN_TIMEOUT, notify.notified()).await;
                if remote_endpoint.is_none() {
                    cleared_overlay = true;
                }
            }
            StopAction::TeardownPending(p) => {
                stopped_session_id = Some(p.session_id.clone());
                p.idle_watchdog_cancel.cancel();
                p.cancel.cancel();
                let _ = p.control_tx.try_send(ControlCommand::Disconnect);
                let _ = timeout(TEARDOWN_TIMEOUT, p.task).await;
                if let Some(renderer) = p.retained_renderer {
                    let _ = renderer.reset().await;
                    cleared_overlay = true;
                }
            }
            StopAction::TeardownRemotePending(p) => {
                stopped_session_id = Some(p.session_id.clone());
                p.idle_watchdog_cancel.cancel();
                remote_stop = match p.app.post_stop().await {
                    Ok(v) => Some(v),
                    Err(e) => Some(json!({"error": auth::redact_known_secrets(&format!("{e:#}"))})),
                };
                p.app.close().await;
            }
        }

        if let Some(ep) = args.endpoint {
            let token = android_app::resolve_token(args.token.as_deref());
            match ConnectedAndroidApp::connect(&ep, token).await {
                Ok(conn) => {
                    remote_stop = match conn.post_stop().await {
                        Ok(v) => Some(v),
                        Err(e) => {
                            Some(json!({"error": auth::redact_known_secrets(&format!("{e:#}"))}))
                        }
                    };
                    conn.close().await;
                }
                Err(e) => {
                    remote_stop =
                        Some(json!({"error": auth::redact_known_secrets(&format!("{e:#}"))}));
                }
            }
        }

        if self.clear_retained_ink().await {
            cleared_overlay = true;
        }

        StopResult {
            status: "stopped",
            stopped_session_id,
            cleared_overlay,
            remote_stop,
        }
    }
}

fn drain_remaining_events(
    events_rx: &mut mpsc::UnboundedReceiver<SessionEvent>,
    acc: &mut RunAccumulator,
) {
    while let Ok(ev) = events_rx.try_recv() {
        let _ = acc.observe(ev);
    }
}

async fn await_task(task: &mut JoinHandle<Result<()>>) -> Result<()> {
    flatten_join(task.await)
}

fn flatten_join(res: std::result::Result<Result<()>, tokio::task::JoinError>) -> Result<()> {
    match res {
        Ok(inner) => inner,
        Err(join_err) if join_err.is_cancelled() => Err(anyhow!("Session task aborted")),
        Err(join_err) => Err(anyhow!("Session task panicked: {join_err}")),
    }
}
