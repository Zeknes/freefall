//! Direct Skydive through the existing ordered text channel, using frames already shared.
use std::{sync::Mutex, time::Duration};

use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::{
    sync::{Notify, oneshot},
    time::{Instant, sleep_until, timeout},
};

use super::{
    Packet, PlannerStatus, Session, SessionEvent,
    ledger::{LedgerPatch, TaskLedger, WatchdogSnapshot},
    marker_text,
};
use crate::{
    config::{
        PLANNER_INTERVAL, PlannerConfig, PlannerMode, PlannerProvider, PlannerTools, ReviewChange,
    },
    options::{Options, executable},
    protocol,
};

mod codex;
mod openai_compat;
mod task;
pub use codex::agent::prepare_planner;
use codex::{
    Call, Codex, Tool,
    agent::{Agent, MAX_THREAD_IMAGE_BYTES},
};
use openai_compat::{OpenAiCompat, resize_planner_jpeg};
use task::{Dispatch, Task};

const HOLD: &str = "[Planner] Hold. Stop work, release held inputs and wait for a new directive.";
const MAX_CONTINUOUS_REVIEW_FAILURES: u32 = 6;
const FULL_CODEX_DEFAULT_TIMEOUT_SECONDS: u64 = 180;
const QUIET_GRACE: Duration = Duration::from_secs(2);
const QUIET_TICK: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResolvedProvider {
    CodexResponses,
    CodexCli,
    OpenAiCompat,
}

impl ResolvedProvider {
    fn label(self) -> &'static str {
        match self {
            Self::CodexResponses => "codex_responses",
            Self::CodexCli => "codex_cli",
            Self::OpenAiCompat => "openai_compat",
        }
    }
}

pub(super) fn resolve_provider_with(
    config: &PlannerConfig,
    has_codex_bin: bool,
) -> (ResolvedProvider, Option<&'static str>) {
    match config.provider {
        PlannerProvider::OpenAiCompat => (ResolvedProvider::OpenAiCompat, None),
        PlannerProvider::CodexResponses => (ResolvedProvider::CodexResponses, None),
        PlannerProvider::CodexCli => {
            if has_codex_bin {
                (ResolvedProvider::CodexCli, None)
            } else {
                (
                    ResolvedProvider::CodexResponses,
                    Some(
                        "Local `codex` binary not found; falling back to stateless Codex Responses API.",
                    ),
                )
            }
        }
        PlannerProvider::Auto => {
            let has_openai_compat = config
                .api_base
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || config
                    .models_yaml_provider
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
            if has_openai_compat {
                (ResolvedProvider::OpenAiCompat, None)
            } else if config.tools == PlannerTools::Full {
                if has_codex_bin {
                    (ResolvedProvider::CodexCli, None)
                } else {
                    (
                        ResolvedProvider::CodexResponses,
                        Some(
                            "Local `codex` binary not found; falling back from Full Codex CLI to stateless Codex Responses API.",
                        ),
                    )
                }
            } else {
                (ResolvedProvider::CodexResponses, None)
            }
        }
    }
}

fn maybe_rotate_agent(agent: &mut Option<Agent>, max_turns: u32) -> bool {
    if agent
        .as_ref()
        .is_some_and(|a| a.should_rotate(max_turns, MAX_THREAD_IMAGE_BYTES))
    {
        *agent = None;
        true
    } else {
        false
    }
}

fn resolve_provider(config: &PlannerConfig) -> (ResolvedProvider, Option<&'static str>) {
    resolve_provider_with(config, executable("codex").is_some())
}

pub fn planner_system_prompt(opts: &Options) -> Result<String> {
    let config = opts.planner_config();
    let (provider, _) = resolve_provider(&config);
    match provider {
        ResolvedProvider::OpenAiCompat => openai_compat::system_prompt(&config),
        ResolvedProvider::CodexCli => codex::resolve_instructions(&config, true),
        ResolvedProvider::CodexResponses => codex::resolve_instructions(&config, false),
    }
}

#[derive(Default)]
struct State {
    config: PlannerConfig,
    task: Option<Task>,
    session_notes: String,
    paused: bool,
    checking_safety: bool,
    confirming: bool,
    urgent: bool,
    /// Incremented only on true goal/session/config resets (not safety or confirmation pauses).
    goal_generation: u64,
    prev_review_jpeg: Option<Vec<u8>>,
    fallback_logged: bool,
    requested: Option<oneshot::Sender<(u64, Vec<u8>)>>,
}

impl State {
    fn review_at(&self, last: Instant) -> Instant {
        if self.urgent {
            return last;
        }
        let mut seconds = self.config.interval_seconds;
        if self
            .task
            .as_ref()
            .is_some_and(|t| t.progress.watchdog.stall_detected)
        {
            seconds = seconds.min(*PLANNER_INTERVAL.start());
        }
        if self.config.review_on_report
            && self
                .task
                .as_ref()
                .is_some_and(|t| t.progress.new_reports != 0)
        {
            seconds = seconds.min(*PLANNER_INTERVAL.start());
        }
        let next = last + Duration::from_secs(seconds);
        // Work that dries up after the last look needs new orders before the next scheduled review.
        match self.quiet_from() {
            Some(quiet) if quiet > last => {
                let earliest = last + Duration::from_secs(*PLANNER_INTERVAL.start());
                next.min((quiet + QUIET_GRACE).max(earliest))
            }
            _ => next,
        }
    }

    fn quiet_from(&self) -> Option<Instant> {
        if self.config.mode == PlannerMode::Step || !self.config.review_on_report {
            return None;
        }
        self.task.as_ref()?.progress.quiet_from()
    }

    fn review_summary(&self) -> String {
        let seconds = self.config.interval_seconds;
        if self.config.review_on_report && seconds > *PLANNER_INTERVAL.start() {
            format!("Reviews every {seconds}s, as early as 5s on reports or stalls.")
        } else {
            format!("Reviews every {seconds}s. Reports wait for the next review.")
        }
    }

    fn active(&self) -> bool {
        !self.paused
            && !self.checking_safety
            && !self.confirming
            && self
                .task
                .as_ref()
                .is_some_and(|task| task.waiting_for_user.is_none())
    }

    fn active_directive(&self) -> Option<&str> {
        if !self.active() {
            return None;
        }
        let directive = self.task.as_ref()?.directive.as_ref()?;
        directive.accepted.then_some(&directive.event_id)
    }

    fn voice_standby(&self) -> bool {
        self.config.use_audio_settings
            && !self.paused
            && !self.checking_safety
            && !self.confirming
            && self.task.is_none()
    }
}

pub(super) struct Planner {
    model: Codex,
    openai_compat: OpenAiCompat,
    state: Mutex<State>,
    changed: Notify,
    reschedule: Notify,
    pub(super) release: Notify,
}

pub(super) struct Sample {
    requested: oneshot::Sender<(u64, Vec<u8>)>,
    jpeg: Vec<u8>,
}

impl Sample {
    pub(super) fn deliver(self, epoch: u64) {
        let _ = self.requested.send((epoch, self.jpeg));
    }
}

impl Planner {
    pub(super) fn new(opts: &Options) -> Option<Self> {
        if !opts.planner_enabled() {
            return None;
        }
        let mut state = State {
            config: opts.planner_config(),
            session_notes: opts.session_context().unwrap_or_default().to_owned(),
            ..Default::default()
        };
        if !opts.rollover_resuming() && !opts.prompt().trim().is_empty() {
            state.task = Some(Task::new(opts.prompt()));
        }
        Some(Self {
            model: Codex::default(),
            openai_compat: OpenAiCompat::new(),
            state: Mutex::new(state),
            changed: Notify::new(),
            reschedule: Notify::new(),
            release: Notify::new(),
        })
    }

    pub(super) fn sample(&self, frame: &crate::frame::VideoFrame) -> Option<Sample> {
        let requested = self.state.lock().unwrap().requested.take()?;
        if requested.is_closed() {
            return None;
        }
        let jpeg = frame.clone().into_jpeg_bytes().ok()?.to_vec();
        Some(Sample { requested, jpeg })
    }

    // A correction immediately retires the old directive, including commands queued under it.
    fn revise(&self, update: impl FnOnce(&mut State)) -> bool {
        let mut state = self.state.lock().unwrap();
        update(&mut state);
        let held = state.task.as_mut().is_some_and(Task::hold);
        if held {
            self.release.notify_one();
        }
        state.goal_generation = state.goal_generation.wrapping_add(1);
        state.prev_review_jpeg = None;
        state.urgent = true;
        self.changed.notify_one();
        held
    }

    fn status_text(state: &State) -> String {
        if state.paused {
            if state.task.is_some() {
                return "Paused. Goal and updates queued. Type /planner resume to continue.".into();
            }
            return "Paused. Type /planner resume to continue.".into();
        }
        let Some(task) = &state.task else {
            if state.config.use_audio_settings {
                return "Ready for voice or a typed goal.".into();
            }
            return "Waiting for a typed goal.".into();
        };
        if let Some(question) = &task.waiting_for_user {
            return question.clone();
        }
        let mut base = match &task.directive {
            Some(d) if let Some(queue) = &task.queue => {
                let receipt = if queue.accepted {
                    "received"
                } else {
                    "awaiting receipt"
                };
                format!(
                    "Standing orders — {} · Queue ({receipt}) — {}",
                    d.text, queue.text
                )
            }
            Some(d) if d.accepted => format!("Active directive — {}", d.text),
            Some(d) => format!("Waiting for Skydive to accept — {}", d.text),
            None => "Planning. Skydive is on hold.".into(),
        };
        if !task.ledger.phase.trim().is_empty() {
            base.push_str(&format!(" · Phase: {}", task.ledger.phase.trim()));
        }
        if task.progress.watchdog.stall_detected {
            base.push_str(" · Stall detected");
        }
        base
    }

    pub(super) fn status(&self) -> String {
        Self::status_text(&self.state.lock().unwrap())
    }

    fn status_from_state(state: &State, message: &str) -> PlannerStatus {
        let phase = state.task.as_ref().and_then(|t| {
            let p = t.ledger.phase.trim();
            (!p.is_empty()).then(|| p.to_owned())
        });
        let stall_detected = state
            .task
            .as_ref()
            .is_some_and(|t| t.progress.watchdog.stall_detected);
        PlannerStatus {
            model: state.config.model.clone(),
            activity: state.task.as_ref().map(Task::activity),
            text: marker_text(message),
            paused: state.paused,
            interval_seconds: state.config.interval_seconds,
            review_on_report: state.config.review_on_report,
            awaiting_reply: !state.paused
                && state
                    .task
                    .as_ref()
                    .is_some_and(|t| t.waiting_for_user.is_some()),
            phase,
            stall_detected,
        }
    }

    pub(super) fn current_status(&self) -> PlannerStatus {
        let state = self.state.lock().unwrap();
        let message = Self::status_text(&state);
        Self::status_from_state(&state, &message)
    }

    pub(crate) fn is_paused_or_waiting(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.paused
            || state
                .task
                .as_ref()
                .is_some_and(|t| t.waiting_for_user.is_some())
    }

    pub(crate) fn reset_task(&self, new_goal: Option<&str>) -> bool {
        let mut state = self.state.lock().unwrap();
        let held = state.task.as_mut().is_some_and(Task::hold);
        state.task = new_goal
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(Task::new);
        if held {
            self.release.notify_one();
        }
        state.goal_generation = state.goal_generation.wrapping_add(1);
        state.prev_review_jpeg = None;
        state.urgent = state.task.is_some();
        self.changed.notify_one();
        held
    }

    pub(super) fn accepted(&self, event_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .task
            .as_mut()
            .is_some_and(|task| task.accept(event_id))
    }

    pub(super) fn directive_id(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .active_directive()
            .map(str::to_owned)
    }

    pub(super) fn permits(&self, id: Option<&str>) -> bool {
        let state = self.state.lock().unwrap();
        match id {
            Some(id) => state.active_directive() == Some(id),
            None => state.voice_standby(),
        }
    }

    pub(super) fn in_voice_standby(&self) -> bool {
        self.state.lock().unwrap().voice_standby()
    }

    pub(super) fn has_active_task(&self) -> bool {
        self.state.lock().unwrap().task.is_some()
    }

    pub(super) fn is_paused(&self) -> bool {
        self.state.lock().unwrap().paused
    }

    pub(super) fn safety_started(&self) {
        self.state.lock().unwrap().checking_safety = true;
        self.changed.notify_one();
    }

    pub(super) fn clear_safety_check(&self) {
        let mut state = self.state.lock().unwrap();
        if state.checking_safety {
            state.checking_safety = false;
            self.changed.notify_one();
        }
    }

    pub(crate) fn safety_finished_with_detail(&self, blocked: bool, explanation: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        state.checking_safety = false;
        if blocked {
            let detail = explanation
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Safety check blocked the last action; choose an alternative approach.");
            if let Some(task) = &mut state.task {
                let note = format!("[To Planner] Safety check blocked last action: {detail}");
                task.progress.observe(&note, false);
                task.apply_ledger_patch(LedgerPatch {
                    failed_add: vec![format!("Safety block: {detail}")],
                    ..Default::default()
                });
                task.flush_progress_milestones();
            }
            state.urgent = true;
            self.reschedule.notify_one();
        }
        self.changed.notify_one();
    }

    #[allow(dead_code)]
    pub(super) fn safety_finished(&self, blocked: bool) {
        self.safety_finished_with_detail(blocked, None);
    }

    pub(super) fn confirmation_started(&self) {
        self.state.lock().unwrap().confirming = true;
        self.changed.notify_one();
    }

    pub(super) fn confirmation_finished(&self, _approved: bool) {
        let mut state = self.state.lock().unwrap();
        state.confirming = false;
        self.changed.notify_one();
    }

    pub(crate) fn update_watchdog(&self, snapshot: WatchdogSnapshot) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(task) = &mut state.task {
            let stall_changed = task.progress.watchdog.stall_detected != snapshot.stall_detected;
            task.progress.watchdog = snapshot;
            if snapshot.stall_detected {
                self.reschedule.notify_one();
            }
            return stall_changed;
        }
        false
    }

    pub(crate) fn export_ledger(&self) -> Option<TaskLedger> {
        let state = self.state.lock().unwrap();
        let task = state.task.as_ref()?;
        if !task.ledger.is_empty() {
            Some(task.ledger.clone())
        } else if !task.goal.trim().is_empty() {
            Some(TaskLedger::new(task.goal.trim()))
        } else {
            None
        }
    }

    pub(crate) fn restore_ledger(&self, ledger: TaskLedger) {
        if ledger.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let task = state.task.get_or_insert_default();
        if !ledger.goal.trim().is_empty() {
            task.goal = ledger.goal.clone();
        }
        task.ledger = ledger;
        state.goal_generation = state.goal_generation.wrapping_add(1);
        state.prev_review_jpeg = None;
        state.urgent = true;
        self.changed.notify_one();
    }

    pub(super) fn label(&self, text: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(task) = &mut state.task
            && task.directive.as_ref().is_some_and(|d| d.accepted)
            && task.progress.observe(text, false)
        {
            task.flush_progress_milestones();
            self.reschedule.notify_one();
            return true;
        }
        false
    }

    pub(super) fn command(
        &self,
        directive: Option<&str>,
        kind: &str,
        succeeded: bool,
        reply: Option<&str>,
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        if kind == "computer.hangup"
            || (kind == "computer.stop"
                && !(state.config.use_audio_settings && state.task.is_none()))
        {
            state.paused = true;
            state.goal_generation = state.goal_generation.wrapping_add(1);
            self.changed.notify_one();
        } else if let Some(task) = &mut state.task
            && task
                .directive
                .as_ref()
                .is_some_and(|d| Some(d.event_id.as_str()) == directive)
            && task.progress.command(kind, succeeded, reply)
        {
            task.flush_progress_milestones();
            self.reschedule.notify_one();
            return true;
        }
        false
    }

    async fn next_frame(&self) -> (u64, Vec<u8>) {
        loop {
            let (tx, rx) = oneshot::channel();
            self.state.lock().unwrap().requested = Some(tx);
            if let Ok(frame) = rx.await {
                return frame;
            }
            // The queued frame was dropped or superseded before transmission.
        }
    }

    pub(super) async fn run(&self, session: &Session<'_>) -> Result<()> {
        session.ready.subscribe().wait_for(|ready| *ready).await?;
        {
            let mut state = self.state.lock().unwrap();
            let (resolved, fallback_notice) = resolve_provider(&state.config);
            session.planner_log(&format!(
                "{} ({}) · {} Use /planner interval 30, /planner reports on|off, /planner status, pause or resume.",
                state.config.model,
                resolved.label(),
                state.review_summary()
            ));
            if let Some(notice) = fallback_notice {
                state.fallback_logged = true;
                session.planner_log(notice);
            } else if resolved == ResolvedProvider::CodexCli
                && state.config.tools == PlannerTools::Full
            {
                session.planner_log("Full access · Local Codex can search the web and run unrestricted commands without approval.");
            }
        }
        session.planner_notice(&self.status()).await?;
        let mut last_review = None;
        let mut agent: Option<Agent> = None;
        let mut agent_generation = self.state.lock().unwrap().goal_generation;
        let mut consecutive_failures: u32 = 0;
        loop {
            let (active, drop_agent, current_gen) = {
                let state = self.state.lock().unwrap();
                let active = state.active();
                let should_drop = state.paused
                    || state.task.is_none()
                    || state.goal_generation != agent_generation;
                (active, should_drop, state.goal_generation)
            };
            if drop_agent {
                agent = None;
                agent_generation = current_gen;
                consecutive_failures = 0;
            } else if !active {
                consecutive_failures = 0;
            }
            tokio::select! {
                biased;
                _ = self.changed.notified() => {
                    let next_gen = self.state.lock().unwrap().goal_generation;
                    // Only reset the local Codex thread on genuine goal/config changes or if a stdio turn was interrupted mid-flight.
                    if next_gen != agent_generation || agent.as_ref().is_some_and(Agent::is_busy) {
                        agent = None;
                        agent_generation = next_gen;
                    }
                    consecutive_failures = 0;
                }
                result = self.review(session, &mut last_review, &mut agent), if active => {
                    match result {
                        Ok(()) => consecutive_failures = 0,
                        Err(error) => {
                            let keep_going = {
                                let state = self.state.lock().unwrap();
                                state.config.mode == PlannerMode::Continuous
                                    && state.active_directive().is_some()
                            };
                            if keep_going && consecutive_failures + 1 < MAX_CONTINUOUS_REVIEW_FAILURES {
                                consecutive_failures += 1;
                                agent = None;
                                session.planner_log(&format!(
                                    "Review failed ({error}). Keeping current plan and retrying ({consecutive_failures}/{MAX_CONTINUOUS_REVIEW_FAILURES})."
                                ));
                            } else {
                                consecutive_failures = 0;
                                let held = self.revise(|s| s.paused = true);
                                session.hold_if_needed(held).await?;
                                session.planner_notice(&format!("Review failed ({error}). Paused. Type /planner resume to retry.")).await?;
                            }
                        }
                    }
                }
            }
        }
    }

    // Reports, stalls and timing changes can move the deadline without canceling an in-flight turn.
    async fn wait_for_review(&self, last: Instant) {
        loop {
            let deadline = self.state.lock().unwrap().review_at(last);
            if deadline <= Instant::now() {
                return;
            }
            // Going quiet moves the deadline without a notification.
            let wake = if self.state.lock().unwrap().quiet_from().is_some() {
                deadline.min(Instant::now() + QUIET_TICK)
            } else {
                deadline
            };
            tokio::select! {
                _ = sleep_until(wake) => {}
                _ = self.reschedule.notified() => {}
            }
        }
    }

    async fn review(
        &self,
        session: &Session<'_>,
        last_review: &mut Option<Instant>,
        agent: &mut Option<Agent>,
    ) -> Result<()> {
        if let Some(last) = *last_review {
            self.wait_for_review(last).await;
        }
        let (epoch, jpeg) = self.next_frame().await;
        if session.freshness.fresh_epoch() != Some(epoch) {
            return Ok(());
        }
        let mut rotated_notice = false;
        let mut fallback_log: Option<&'static str> = None;
        let (context, exchange, reports, blocking_reports, config, resolved, prev_jpeg, trigger_reason) = {
            let mut state_guard = self.state.lock().unwrap();
            let state = &mut *state_guard;
            // The interval may have been lengthened while waiting for this frame.
            if last_review.is_some_and(|last| state.review_at(last) > Instant::now()) {
                return Ok(());
            }
            let trigger_reason = if last_review.is_none() {
                "initial"
            } else if state.urgent {
                "urgent"
            } else if state.task.as_ref().is_some_and(|t| t.progress.blocking_reports > 0) {
                "blocking_report"
            } else if state.task.as_ref().is_some_and(|t| t.progress.new_reports > 0) {
                "report"
            } else if state.quiet_from().is_some() {
                "quiet"
            } else {
                "interval"
            };
            let (resolved, fallback) = resolve_provider(&state.config);
            if let Some(msg) = fallback
                && !state.fallback_logged
            {
                state.fallback_logged = true;
                fallback_log = Some(msg);
            }
            if resolved == ResolvedProvider::CodexCli
                && maybe_rotate_agent(agent, state.config.thread_rotate_turns)
            {
                rotated_notice = true;
            }
            state.urgent = false;
            let Some(task) = &mut state.task else {
                return Ok(());
            };
            task.flush_progress_milestones();
            let mut context = json!({
                "platform":session.opts.mode,
                "session_context":session.opts.context(),
                "session_notes":state.session_notes,
                "elapsed_seconds":session.start.elapsed().as_secs(),
                "task":&*task
            });
            // Stateless providers and fresh/rotated Codex CLI threads receive the brief and full ledger handoff.
            let brief = state.config.brief.trim();
            if !brief.is_empty() && (resolved != ResolvedProvider::CodexCli || agent.is_none()) {
                context["planner_brief"] = json!(brief);
            }
            if (rotated_notice || (resolved == ResolvedProvider::CodexCli && agent.is_none()))
                && !task.ledger.is_empty()
            {
                context["rollover_handoff"] = json!(task.ledger.render_rollover_handoff());
            }
            if state.config.mode == PlannerMode::Continuous {
                context["input_idle_seconds"] = json!(task.progress.input_idle_seconds());
            }
            if session.opts.has_local_actions() {
                let local_actions: Vec<String> = session
                    .opts
                    .actions
                    .entries()
                    .iter()
                    .map(|(name, action)| format!("@ff {name} = {}", action.description))
                    .collect();
                context["local_actions"] = json!(local_actions);
            }
            (
                context,
                task.exchange.clone(),
                task.progress.new_reports,
                task.progress.blocking_reports,
                state.config.clone(),
                resolved,
                state.prev_review_jpeg.clone(),
                trigger_reason,
            )
        };
        if let Some(msg) = fallback_log {
            session.planner_log(msg);
        }
        if rotated_notice {
            session.planner_log("Rotated local Codex thread with full task ledger handoff.");
        }
        crate::log_file::record(
            "PLANNER",
            &format!(
                "Review started trigger={trigger_reason} provider={} model={} mode={:?} reports={reports} blocking={blocking_reports}",
                resolved.label(),
                config.model,
                config.mode
            ),
        );
        let started = Instant::now();
        *last_review = Some(started);
        let stateless_timeout = Duration::from_secs(config.timeout_seconds);
        let full_timeout = Duration::from_secs(
            if config.timeout_seconds == PlannerConfig::default().timeout_seconds {
                FULL_CODEX_DEFAULT_TIMEOUT_SECONDS
            } else {
                config.timeout_seconds
            },
        );
        let call_res = match resolved {
            ResolvedProvider::OpenAiCompat => {
                timeout(
                    stateless_timeout,
                    self.openai_compat
                        .review(&config, &context, &jpeg, prev_jpeg.as_deref()),
                )
                .await
            }
            ResolvedProvider::CodexResponses => {
                timeout(
                    stateless_timeout,
                    self.model
                        .review(&config, &context, exchange, &jpeg, prev_jpeg.as_deref()),
                )
                .await
            }
            ResolvedProvider::CodexCli => {
                timeout(
                    full_timeout,
                    Agent::review(agent, &config, &context, &jpeg, session.trace),
                )
                .await
            }
        }
        .context("Planner timed out");
        let call = match call_res.and_then(|inner| inner) {
            Ok(call) => call,
            Err(err) => {
                crate::log_file::record(
                    "PLANNER",
                    &format!(
                        "Review failed trigger={trigger_reason} provider={} elapsed_ms={} err={err:#}",
                        resolved.label(),
                        started.elapsed().as_millis()
                    ),
                );
                return Err(err);
            }
        };
        let permit = session.outgoing.reserve().await.context("Peer closed")?;
        if session.freshness.fresh_epoch() != Some(epoch) {
            return Ok(());
        }
        if !jpeg.is_empty() {
            let cached = resize_planner_jpeg(&jpeg, config.max_image_width.max(320).min(768), 65);
            self.state.lock().unwrap().prev_review_jpeg = Some(cached);
        }
        let mut review = json!({
            "type":"planner.review", "mode":config.mode, "tools":config.tools,
            "provider":resolved.label(), "tool":call.tool,
            "model":config.model,
            "reasoning_effort":config.reasoning_effort,
            "service_tier":config.request_service_tier(),
            "elapsed_ms":started.elapsed().as_millis(), "memory":call.memory,
            "text":call.text, "queue":call.queue,
            "ledger_patch":call.ledger_patch,
            "directive_number":context["task"]["progress"]["directive_number"],
            "input_idle_seconds":context["input_idle_seconds"],
        });
        let tool_name = call.tool;
        let call_text_preview: String = call.text.chars().take(160).collect();
        let queue_len = call.queue.len();
        let has_ledger_patch = call.ledger_patch.is_some();
        let waiting = call.tool == Tool::WaitForUpdate;
        let finished = call.tool == Tool::FinishTask;
        let outcome = self.apply(call, reports, blocking_reports)?;
        let applied = outcome.discarded_reason.is_none();
        review["sent_event_id"] = json!(outcome.event.as_ref().map(|e| &e["event_id"]));
        review["applied"] = json!(outcome.notice.is_some() || waiting);
        if let Some(reason) = outcome.discarded_reason {
            review["discarded_reason"] = json!(reason);
        }
        crate::log_file::record(
            "PLANNER",
            &format!(
                "Review completed trigger={trigger_reason} provider={} elapsed_ms={} tool={tool_name:?} applied={applied} queue_len={queue_len} ledger_patch={has_ledger_patch} discarded={:?} text=\"{call_text_preview}\"",
                resolved.label(),
                started.elapsed().as_millis(),
                outcome.discarded_reason,
            ),
        );
        session.trace.record("planner", &review);
        if outcome.release {
            self.release.notify_one();
        }
        let had_event = outcome.event.is_some();
        if let Some(event) = outcome.event {
            session.send_event(permit, event);
        } else {
            drop(permit);
        }
        if applied {
            if finished {
                *session.ledger.lock().unwrap() = TaskLedger::default();
                session.watchdog.lock().unwrap().deactivate();
            } else if had_event {
                session
                    .watchdog
                    .lock()
                    .unwrap()
                    .on_planner_intervention(std::time::Instant::now());
            }
        }
        if let Some(message) = outcome.notice {
            session.planner_notice(&message).await?;
        }
        Ok(())
    }

    fn apply(&self, mut call: Call, reports: u64, blocking_reports: u64) -> Result<Outcome> {
        let mut state = self.state.lock().unwrap();
        let mode = state.config.mode;
        let task = state.task.as_mut().context("No current goal")?;
        let mut out = Outcome::default();
        if call.tool == Tool::FinishTask && task.progress.new_reports > reports {
            // Never declare a task finished if any late report arrived during inference.
            out.discarded_reason = Some("late_report");
            return Ok(out);
        }
        if call.tool == Tool::UpdateQueue && task.progress.blocking_reports > blocking_reports {
            // These orders may repeat the blocked work or miss the question. Look again at once.
            out.discarded_reason = Some("late_blocking_report");
            state.urgent = true;
            return Ok(out);
        }
        // Apply incremental ledger patch before dispatch so outgoing directives carry the latest phase anchor.
        let pending_patch = call.ledger_patch.take();
        let result = match call.tool {
            Tool::SetDirective | Tool::SetPlan | Tool::UpdateQueue | Tool::MessageSkydive => {
                if let Some(patch) = pending_patch {
                    task.apply_ledger_patch(patch);
                }
                out.dispatch(mode, task, &call)?
            }
            Tool::WaitForUpdate => {
                ensure!(task.directive.is_some(), "Cannot wait without a directive");
                if let Some(patch) = pending_patch {
                    task.apply_ledger_patch(patch);
                }
                "Kept the current directive."
            }
            Tool::AskUser | Tool::FinishTask => {
                if let Some(patch) = pending_patch {
                    task.apply_ledger_patch(patch);
                }
                out.release = task.hold();
                if out.release {
                    out.event = Some(protocol::text_event(HOLD));
                }
                if call.tool == Tool::FinishTask {
                    out.notice = Some(format!("Finished — {}", call.text));
                    state.task = None;
                    state.prev_review_jpeg = None;
                    return Ok(out);
                }
                task.waiting_for_user = Some(call.text.clone());
                out.notice = Some(format!("Question for you — {}", call.text));
                "Asked the user and suspended work. Check the latest typed update."
            }
        };
        task.progress.new_reports = task.progress.new_reports.saturating_sub(reports);
        task.progress.blocking_reports = task
            .progress
            .blocking_reports
            .saturating_sub(blocking_reports);
        if !call.memory.trim().is_empty() {
            task.memory = std::mem::take(&mut call.memory);
        }
        task.exchange = call.into_exchange(result);
        Ok(out)
    }
}

#[derive(Default)]
struct Outcome {
    event: Option<serde_json::Value>,
    notice: Option<String>,
    release: bool,
    discarded_reason: Option<&'static str>,
}

impl Outcome {
    fn dispatch(
        &mut self,
        mode: PlannerMode,
        task: &mut Task,
        call: &Call,
    ) -> Result<&'static str> {
        let accepted = |previous: &Option<Dispatch>, text: &str| {
            previous
                .as_ref()
                .is_some_and(|d| d.accepted && d.text == text)
        };
        let queue = call
            .queue
            .iter()
            .enumerate()
            .map(|(i, item)| format!("{}. {item}", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let duplicate = "Already accepted. No duplicate sent.";
        let message = match call.tool {
            Tool::SetDirective | Tool::SetPlan => {
                let plan = call.tool == Tool::SetPlan;
                ensure!(
                    plan == (mode == PlannerMode::Continuous),
                    "Wrong directive for planner mode"
                );
                if accepted(&task.directive, &call.text) && (!plan || accepted(&task.queue, &queue))
                {
                    self.discarded_reason = Some("duplicate");
                    return Ok(duplicate);
                }
                let mut message = format!("Directive: {}", call.text);
                if plan {
                    message.push_str(&format!(" Queue: {queue}"));
                }
                message
            }
            Tool::UpdateQueue => {
                ensure!(
                    mode == PlannerMode::Continuous
                        && task.directive.as_ref().is_some_and(|d| d.accepted),
                    "Cannot update the queue without accepted standing orders"
                );
                if accepted(&task.queue, &queue) {
                    self.discarded_reason = Some("duplicate");
                    return Ok(duplicate);
                }
                format!("Queue: {queue}")
            }
            Tool::MessageSkydive => {
                ensure!(
                    task.directive.is_some(),
                    "Cannot message without a directive"
                );
                if accepted(&task.last_message, &call.text) {
                    self.discarded_reason = Some("duplicate");
                    return Ok(duplicate);
                }
                format!("Message: {}", call.text)
            }
            _ => unreachable!(),
        };
        // The operator can resume from this event even if it stopped after a long wait.
        let message = marker_text(&message);
        let anchor = if call.tool != Tool::MessageSkydive && !task.ledger.is_empty() {
            let prefix = marker_text(&task.ledger.compact_goal_prefix());
            (!prefix.is_empty()).then_some(prefix)
        } else {
            None
        };
        let base_event_text = if call.tool == Tool::UpdateQueue {
            let orders = &task.directive.as_ref().unwrap().text;
            format!("[Planner] Directive: {orders} {message}")
        } else {
            format!("[Planner] {message}")
        };
        let full_event_text = match anchor {
            Some(prefix) => format!("{base_event_text} [{prefix}]"),
            None => base_event_text,
        };
        let event = protocol::text_event(&full_event_text);
        if matches!(call.tool, Tool::SetDirective | Tool::SetPlan) {
            self.release = task.hold();
            task.progress.directive_number += 1;
            task.directive = Some(Dispatch::new(&event, call.text.clone()));
        }
        // Only the directive owns the input gate. A new queue keeps its ID stable.
        if !queue.is_empty() {
            task.queue = Some(Dispatch::new(&event, queue));
            task.progress.queue_number += 1;
            task.last_message = None;
        }
        if call.tool == Tool::MessageSkydive {
            task.last_message = Some(Dispatch::new(&event, call.text.clone()));
        }
        self.event = Some(event);
        self.notice = Some(message);
        Ok("Sent. Check the accepted flag and observations in the next snapshot.")
    }
}

impl Session<'_> {
    pub(crate) fn planner_client(&self) -> Option<protocol::PlannerClient> {
        self.planner.as_ref().map(|p| p.model.client.clone())
    }

    pub(super) fn planner_log(&self, message: &str) {
        let message = format!("[PLANNER] {}", marker_text(message));
        self.notify(SessionEvent::Log(message.clone()));
        if self.opts.ui {
            let _ = self
                .outgoing
                .try_send(Packet::Json(json!({"kind":"log","message":message})));
        } else {
            super::log(self.trace, &message);
        }
    }

    pub(super) async fn refresh_planner_activity(&self, planner: &Planner) -> Result<()> {
        if self.observer.is_none() && !self.opts.ui {
            return Ok(());
        }
        let activity = planner
            .state
            .lock()
            .unwrap()
            .task
            .as_ref()
            .map(Task::activity);
        if let Some(activity) = activity {
            if self.opts.ui {
                self.send(json!({"kind":"planner_activity","activity":activity}))
                    .await?;
            }
            self.notify(SessionEvent::PlannerActivity(activity));
        }
        Ok(())
    }

    pub(super) async fn planner_notice(&self, message: &str) -> Result<()> {
        let Some(planner) = &self.planner else {
            return Ok(());
        };
        let status = Planner::status_from_state(&planner.state.lock().unwrap(), message);
        self.notify(SessionEvent::Planner(status.clone()));
        if self.opts.ui {
            self.send(json!({"kind":"planner","status":status})).await?;
        } else {
            super::log(self.trace, &format!("[PLANNER] {}", status.text));
        }
        Ok(())
    }

    pub(super) async fn hold_if_needed(&self, held: bool) -> Result<()> {
        if held {
            self.confirm.resolve(None, false);
            self.event(protocol::text_event(HOLD)).await?;
        }
        Ok(())
    }

    pub(super) async fn update_session_context(&self, notes: &str) -> Result<()> {
        *self.runtime_session_context.lock().unwrap() = Some(notes.to_owned());
        if let Some(planner) = &self.planner {
            let held = planner.revise(|s| s.session_notes = notes.to_owned());
            self.hold_if_needed(held).await?;
            self.planner_notice(&planner.status()).await
        } else {
            self.event(protocol::session_context_update_event(notes))
                .await
        }
    }

    pub(super) async fn update_planner_review(&self, change: ReviewChange) -> Result<()> {
        let Some(planner) = &self.planner else {
            return Ok(());
        };
        let summary = {
            let mut state = planner.state.lock().unwrap();
            if let Err(error) = state.config.apply_review_change(change) {
                self.planner_log(&error.to_string());
                return Ok(());
            }
            match change {
                ReviewChange::IntervalSeconds(seconds) => {
                    *self.runtime_planner_interval.lock().unwrap() = Some(seconds);
                }
                ReviewChange::ReviewOnReport(enabled) => {
                    *self.runtime_planner_review_on_report.lock().unwrap() = Some(enabled);
                }
            }
            planner.reschedule.notify_one();
            state.review_summary()
        };
        self.planner_log(&summary);
        self.notify(SessionEvent::PlannerReview(change));
        if self.opts.ui {
            self.send(json!({"kind":"planner_setting","change":change}))
                .await?;
        }
        Ok(())
    }

    pub(super) async fn submit_text(&self, text: &str) -> Result<()> {
        let Some(planner) = &self.planner else {
            return self.event(protocol::text_event(text)).await;
        };
        let mut words = text.split_whitespace();
        let held = if words.next() == Some("/planner") {
            match (words.next(), words.next(), words.next()) {
                (Some("status"), None, None) => {
                    self.planner_log(&planner.state.lock().unwrap().review_summary());
                    return self.planner_notice(&planner.status()).await;
                }
                (Some("pause"), None, None) => planner.revise(|s| s.paused = true),
                (Some("resume"), None, None) => {
                    if !planner.state.lock().unwrap().paused {
                        return self.planner_notice(&planner.status()).await;
                    }
                    planner.revise(|s| s.paused = false)
                }
                (Some("interval"), Some(value), None) if let Ok(seconds) = value.parse() => {
                    return self
                        .update_planner_review(ReviewChange::IntervalSeconds(seconds))
                        .await;
                }
                (Some("reports"), Some(value @ ("on" | "off")), None) => {
                    return self
                        .update_planner_review(ReviewChange::ReviewOnReport(value == "on"))
                        .await;
                }
                _ => {
                    self.planner_log("Use /planner interval <5–3600>, /planner reports on|off, /planner status, /planner pause or /planner resume.");
                    return Ok(());
                }
            }
        } else {
            planner.revise(|s| s.task.get_or_insert_default().update(text))
        };
        self.hold_if_needed(held).await?;
        self.planner_notice(&planner.status()).await
    }
}

#[cfg(test)]
mod tests;
