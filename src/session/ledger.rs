//! Structured long-context task ledger and activity/stall watchdog.
//!
//! Keeps the original goal pinned, folds older milestones/constraints into a
//! bounded archived summary, detects visual/command stalls, and builds compact
//! anchor or lossless rollover handoff messages.
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::{
    config::LongContextConfig,
    frame::{RawPixelFormat, VideoFrame},
};

const MAX_CONSTRAINTS: usize = 8;
const MAX_COMPLETED: usize = 12;
const MAX_FACTS: usize = 10;
const MAX_FAILED: usize = 8;
const MAX_ARCHIVED_SUMMARY_CHARS: usize = 600;
const MAX_ANCHOR_CHARS: usize = 500;
const MAX_HANDOFF_CHARS: usize = 1600;
const MAX_ITEM_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubgoalStatus {
    #[default]
    Pending,
    Active,
    Done,
    Blocked,
}

impl SubgoalStatus {
    fn short_tag(self) -> &'static str {
        match self {
            Self::Pending => "todo",
            Self::Active => "active",
            Self::Done => "done",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subgoal {
    pub id: u32,
    pub title: String,
    #[serde(default)]
    pub status: SubgoalStatus,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LedgerPatch {
    pub phase: Option<String>,
    pub plan: Option<Vec<Subgoal>>,
    pub completed_add: Vec<String>,
    pub facts_add: Vec<String>,
    pub failed_add: Vec<String>,
    pub next_check: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskLedger {
    pub goal: String,
    pub constraints: Vec<String>,
    pub phase: String,
    pub plan: Vec<Subgoal>,
    pub completed: Vec<String>,
    pub archived_summary: String,
    pub key_facts: Vec<String>,
    pub failed_approaches: Vec<String>,
    pub next_check: String,
}

fn clean_text(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut out: String = text.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn push_unique_capped(
    list: &mut Vec<String>,
    item: String,
    max_len: usize,
) -> Vec<String> {
    if item.is_empty()
        || list
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&item))
    {
        return Vec::new();
    }
    list.push(item);
    let mut evicted = Vec::new();
    while list.len() > max_len {
        evicted.push(list.remove(0));
    }
    evicted
}

impl TaskLedger {
    pub fn new(goal: impl Into<String>) -> Self {
        Self {
            goal: clean_text(&goal.into(), 400),
            ..Self::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.goal.trim().is_empty()
    }

    fn append_archive(&mut self, prefix: &str, item: &str) {
        let entry = format!("{prefix}{item}");
        if !self.archived_summary.is_empty() {
            self.archived_summary.push_str("; ");
        }
        self.archived_summary.push_str(&entry);
        let len = self.archived_summary.chars().count();
        if len > MAX_ARCHIVED_SUMMARY_CHARS {
            // Keep the newest archived entries within the cap.
            let drop_chars = len - (MAX_ARCHIVED_SUMMARY_CHARS - 3);
            let tail: String = self.archived_summary.chars().skip(drop_chars).collect();
            let trimmed = tail
                .find("; ")
                .map(|idx| &tail[idx + 2..])
                .unwrap_or(tail.trim_start());
            self.archived_summary = format!("...{trimmed}");
            if self.archived_summary.chars().count() > MAX_ARCHIVED_SUMMARY_CHARS {
                self.archived_summary =
                    truncate_chars(&self.archived_summary, MAX_ARCHIVED_SUMMARY_CHARS);
            }
        }
    }

    pub fn add_constraint(&mut self, text: impl Into<String>) {
        let clean = clean_text(&text.into(), MAX_ITEM_CHARS);
        if clean.is_empty() || clean.eq_ignore_ascii_case(&self.goal) {
            return;
        }
        for oldest in push_unique_capped(&mut self.constraints, clean, MAX_CONSTRAINTS) {
            self.append_archive("Constraint: ", &oldest);
        }
    }

    pub fn record_milestone(&mut self, text: impl Into<String>) {
        let clean = clean_text(&text.into(), MAX_ITEM_CHARS);
        for oldest in push_unique_capped(&mut self.completed, clean, MAX_COMPLETED) {
            self.append_archive("Done: ", &oldest);
        }
    }

    fn add_fact(&mut self, text: &str) {
        let clean = clean_text(text, MAX_ITEM_CHARS);
        for oldest in push_unique_capped(&mut self.key_facts, clean, MAX_FACTS) {
            self.append_archive("Fact: ", &oldest);
        }
    }

    fn add_failed(&mut self, text: &str) {
        let clean = clean_text(text, MAX_ITEM_CHARS);
        for oldest in push_unique_capped(&mut self.failed_approaches, clean, MAX_FAILED) {
            self.append_archive("Avoid: ", &oldest);
        }
    }

    pub fn apply_patch(&mut self, patch: LedgerPatch) {
        if let Some(phase) = patch.phase {
            let clean = clean_text(&phase, 120);
            if !clean.is_empty() {
                self.phase = clean;
            }
        }
        if let Some(plan) = patch.plan {
            let cleaned: Vec<Subgoal> = plan
                .into_iter()
                .filter_map(|mut item| {
                    item.title = clean_text(&item.title, 120);
                    (!item.title.is_empty()).then_some(item)
                })
                .take(16)
                .collect();
            if !cleaned.is_empty() {
                self.plan = cleaned;
            }
        }
        for item in patch.completed_add {
            self.record_milestone(item);
        }
        for item in patch.facts_add {
            self.add_fact(&item);
        }
        for item in patch.failed_add {
            self.add_failed(&item);
        }
        if let Some(next_check) = patch.next_check {
            let clean = clean_text(&next_check, 160);
            if !clean.is_empty() {
                self.next_check = clean;
            }
        }
    }

    fn active_phase(&self) -> Option<&str> {
        if !self.phase.trim().is_empty() {
            return Some(self.phase.trim());
        }
        self.plan
            .iter()
            .find(|s| s.status == SubgoalStatus::Active)
            .or_else(|| self.plan.iter().find(|s| s.status == SubgoalStatus::Pending))
            .map(|s| s.title.as_str())
    }

    pub fn render_anchor(&self, stall_notice: bool) -> String {
        const STALL_SUFFIX: &str =
            " | Stall detected: screen looks unchanged or actions are repeating. Re-read the live screen and try a different approach.";
        let reserve = if stall_notice {
            STALL_SUFFIX.chars().count()
        } else {
            0
        };
        let body_budget = MAX_ANCHOR_CHARS.saturating_sub(reserve);

        let goal_cap = body_budget.min(180).max(40);
        let mut out = format!("[Task Anchor] Goal: {}", truncate_chars(&self.goal, goal_cap));

        let mut try_append = |segment: &str| {
            let current = out.chars().count();
            let needed = segment.chars().count();
            if current + needed <= body_budget {
                out.push_str(segment);
            } else if body_budget > current + 16 {
                let remaining = body_budget - current;
                out.push_str(&truncate_chars(segment, remaining));
            }
        };

        if let Some(phase) = self.active_phase() {
            try_append(&format!(" | Phase: {}", truncate_chars(phase, 64)));
        }
        if !self.constraints.is_empty() {
            let recent: Vec<&str> = self
                .constraints
                .iter()
                .rev()
                .take(2)
                .rev()
                .map(String::as_str)
                .collect();
            try_append(&format!(
                " | Constraints: {}",
                truncate_chars(&recent.join("; "), 90)
            ));
        }
        if !self.completed.is_empty() {
            let recent: Vec<&str> = self
                .completed
                .iter()
                .rev()
                .take(3)
                .rev()
                .map(String::as_str)
                .collect();
            try_append(&format!(
                " | Done: {}",
                truncate_chars(&recent.join("; "), 110)
            ));
        }
        if !self.next_check.is_empty() {
            try_append(&format!(
                " | Next: {}",
                truncate_chars(&self.next_check, 80)
            ));
        }
        if !self.failed_approaches.is_empty() {
            let recent: Vec<&str> = self
                .failed_approaches
                .iter()
                .rev()
                .take(2)
                .rev()
                .map(String::as_str)
                .collect();
            try_append(&format!(
                " | Avoid: {}",
                truncate_chars(&recent.join("; "), 80)
            ));
        }

        if stall_notice {
            out.push_str(STALL_SUFFIX);
        }
        truncate_chars(&out, MAX_ANCHOR_CHARS)
    }

    pub fn render_rollover_handoff(&self) -> String {
        const TAIL: &str = " Resume from current screen.";
        let body_budget = MAX_HANDOFF_CHARS - TAIL.chars().count();

        let mut parts = vec![format!(
            "[Session Refreshed] Continue task. Goal: {}.",
            truncate_chars(&self.goal, 240)
        )];
        if !self.constraints.is_empty() {
            parts.push(format!(
                "Constraints: {}.",
                truncate_chars(&self.constraints.join("; "), 200)
            ));
        }
        if let Some(phase) = self.active_phase() {
            parts.push(format!("Phase: {}.", truncate_chars(phase, 80)));
        }
        if !self.plan.is_empty() {
            let plan_items: Vec<String> = self
                .plan
                .iter()
                .map(|s| format!("{}.[{}] {}", s.id, s.status.short_tag(), s.title))
                .collect();
            parts.push(format!(
                "Plan: {}.",
                truncate_chars(&plan_items.join("; "), 220)
            ));
        }
        if !self.archived_summary.is_empty() || !self.completed.is_empty() {
            let mut done = Vec::new();
            if !self.archived_summary.is_empty() {
                done.push(self.archived_summary.as_str());
            }
            for item in &self.completed {
                done.push(item.as_str());
            }
            parts.push(format!(
                "Completed: {}.",
                truncate_chars(&done.join("; "), 240)
            ));
        }
        if !self.key_facts.is_empty() {
            parts.push(format!(
                "Key facts: {}.",
                truncate_chars(&self.key_facts.join("; "), 180)
            ));
        }
        if !self.failed_approaches.is_empty() {
            parts.push(format!(
                "Avoid: {}.",
                truncate_chars(&self.failed_approaches.join("; "), 160)
            ));
        }
        if !self.next_check.is_empty() {
            parts.push(format!("Next: {}.", truncate_chars(&self.next_check, 120)));
        }

        let body = truncate_chars(&parts.join(" "), body_budget);
        format!("{body}{TAIL}")
    }

    pub fn compact_goal_prefix(&self) -> String {
        let short_goal = truncate_chars(&self.goal, 120);
        match self.active_phase() {
            Some(phase) => format!("Goal: {short_goal} | Phase: {}", truncate_chars(phase, 64)),
            None => format!("Goal: {short_goal}"),
        }
    }

    pub fn format_summary(&self) -> String {
        if self.is_empty() {
            return "No active goal recorded yet.".to_owned();
        }
        let mut lines = vec![format!("Goal: {}", self.goal)];
        if let Some(phase) = self.active_phase() {
            lines.push(format!("Phase: {phase}"));
        }
        if !self.constraints.is_empty() {
            lines.push(format!("Constraints: {}", self.constraints.join("; ")));
        }
        if !self.completed.is_empty() {
            let recent: Vec<&str> = self
                .completed
                .iter()
                .rev()
                .take(5)
                .rev()
                .map(String::as_str)
                .collect();
            lines.push(format!(
                "Completed ({}): {}",
                self.completed.len(),
                recent.join("; ")
            ));
        }
        if !self.key_facts.is_empty() {
            lines.push(format!("Key facts: {}", self.key_facts.join("; ")));
        }
        if !self.failed_approaches.is_empty() {
            lines.push(format!("Avoid: {}", self.failed_approaches.join("; ")));
        }
        if !self.next_check.is_empty() {
            lines.push(format!("Next: {}", self.next_check));
        }
        lines.join(" | ")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchdogSnapshot {
    pub elapsed_seconds: u64,
    pub total_actions: u64,
    pub screen_unchanged_seconds: u64,
    pub actions_since_visual_change: u64,
    pub consecutive_failures: u32,
    pub repeated_kind_streak: u32,
    pub stall_detected: bool,
}

#[derive(Clone, Debug)]
pub struct ActivityWatchdog {
    cfg: LongContextConfig,
    active: bool,
    activated_at: Option<Instant>,
    last_action_at: Option<Instant>,
    last_visual_change: Option<Instant>,
    last_anchor_at: Option<Instant>,
    total_actions: u64,
    actions_since_anchor: u64,
    actions_since_visual_change: u64,
    consecutive_failures: u32,
    last_command_kind: Option<String>,
    repeated_kind_streak: u32,
    stall_anchors_without_visual_change: u32,
}

impl ActivityWatchdog {
    pub fn new(cfg: LongContextConfig) -> Self {
        Self {
            cfg,
            active: false,
            activated_at: None,
            last_action_at: None,
            last_visual_change: None,
            last_anchor_at: None,
            total_actions: 0,
            actions_since_anchor: 0,
            actions_since_visual_change: 0,
            consecutive_failures: 0,
            last_command_kind: None,
            repeated_kind_streak: 0,
            stall_anchors_without_visual_change: 0,
        }
    }

    pub fn activate(&mut self, now: Instant) {
        self.active = true;
        self.activated_at = Some(now);
        self.last_action_at = None;
        self.last_visual_change = Some(now);
        self.last_anchor_at = None;
        self.total_actions = 0;
        self.actions_since_anchor = 0;
        self.actions_since_visual_change = 0;
        self.consecutive_failures = 0;
        self.last_command_kind = None;
        self.repeated_kind_streak = 0;
        self.stall_anchors_without_visual_change = 0;
    }

    pub fn deactivate(&mut self) {
        self.active = false;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn on_visual_change(&mut self, now: Instant) {
        self.last_visual_change = Some(now);
        self.actions_since_visual_change = 0;
        self.stall_anchors_without_visual_change = 0;
    }

    pub fn on_command(&mut self, kind: &str, succeeded: bool, now: Instant) {
        if !self.active
            || matches!(
                kind,
                "computer.wait" | "computer.sleep" | "computer.stop" | "computer.hangup"
            )
        {
            return;
        }
        self.activated_at.get_or_insert(now);
        self.last_action_at = Some(now);
        self.last_visual_change.get_or_insert(now);
        self.total_actions = self.total_actions.saturating_add(1);
        self.actions_since_anchor = self.actions_since_anchor.saturating_add(1);
        self.actions_since_visual_change = self.actions_since_visual_change.saturating_add(1);
        if succeeded {
            self.consecutive_failures = 0;
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        }
        if self.last_command_kind.as_deref() == Some(kind) {
            self.repeated_kind_streak = self.repeated_kind_streak.saturating_add(1);
        } else {
            self.last_command_kind = Some(kind.to_owned());
            self.repeated_kind_streak = 1;
        }
    }

    pub fn on_anchor_sent(&mut self, stall_triggered: bool, now: Instant) {
        self.last_anchor_at = Some(now);
        self.actions_since_anchor = 0;
        if stall_triggered {
            self.stall_anchors_without_visual_change =
                self.stall_anchors_without_visual_change.saturating_add(1);
        }
    }

    pub fn on_planner_intervention(&mut self, now: Instant) {
        self.last_anchor_at = Some(now);
        self.actions_since_anchor = 0;
        self.consecutive_failures = 0;
        self.repeated_kind_streak = 0;
    }

    fn is_stalled(&self, now: Instant) -> bool {
        if !self.active {
            return false;
        }
        let unchanged_secs = self
            .last_visual_change
            .map_or(0, |t| now.saturating_duration_since(t).as_secs());
        let failure_stall = self.cfg.stall_consecutive_failures > 0
            && self.consecutive_failures >= self.cfg.stall_consecutive_failures;
        let action_visual_stall = self.cfg.stall_actions_without_change > 0
            && self.actions_since_visual_change >= self.cfg.stall_actions_without_change;
        let time_visual_stall = self.cfg.stall_visual_seconds > 0
            && self.actions_since_visual_change >= 2
            && unchanged_secs >= self.cfg.stall_visual_seconds;
        let repeat_stall = self.cfg.stall_repeated_kind_streak > 0
            && self.repeated_kind_streak >= self.cfg.stall_repeated_kind_streak
            && self.actions_since_visual_change >= 3;
        failure_stall || action_visual_stall || time_visual_stall || repeat_stall
    }

    pub fn snapshot(&self, now: Instant) -> WatchdogSnapshot {
        let elapsed_seconds = self
            .activated_at
            .map_or(0, |t| now.saturating_duration_since(t).as_secs());
        let screen_unchanged_seconds = self
            .last_visual_change
            .map_or(0, |t| now.saturating_duration_since(t).as_secs());
        WatchdogSnapshot {
            elapsed_seconds,
            total_actions: self.total_actions,
            screen_unchanged_seconds,
            actions_since_visual_change: self.actions_since_visual_change,
            consecutive_failures: self.consecutive_failures,
            repeated_kind_streak: self.repeated_kind_streak,
            stall_detected: self.is_stalled(now),
        }
    }

    /// Returns `Some(true)` if stalled, `Some(false)` for periodic anchor, or `None`.
    pub fn should_anchor(&self, now: Instant) -> Option<bool> {
        if !self.cfg.enabled || !self.active {
            return None;
        }
        if let Some(last) = self.last_anchor_at
            && now.saturating_duration_since(last).as_secs() < self.cfg.min_anchor_gap_seconds
        {
            return None;
        }
        if self.is_stalled(now) {
            return Some(true);
        }
        if self.cfg.anchor_every_actions > 0
            && self.actions_since_anchor >= self.cfg.anchor_every_actions
        {
            return Some(false);
        }
        let since_anchor = self
            .last_anchor_at
            .or(self.activated_at)
            .map_or(0, |t| now.saturating_duration_since(t).as_secs());
        if self.cfg.anchor_interval_seconds > 0
            && self.total_actions >= 5
            && self.actions_since_anchor >= 1
            && since_anchor >= self.cfg.anchor_interval_seconds
        {
            return Some(false);
        }
        None
    }

    pub fn should_rollover(&self, now: Instant) -> bool {
        if !self.cfg.enabled || !self.cfg.rollover_enabled || !self.active {
            return false;
        }
        let elapsed = self
            .activated_at
            .map_or(0, |t| now.saturating_duration_since(t).as_secs());
        let recent_window = self.cfg.rollover_after_seconds.min(180);
        let recently_active = self.total_actions >= 5
            && self
                .last_action_at
                .is_some_and(|t| now.saturating_duration_since(t).as_secs() < recent_window);
        let time_due = self.cfg.rollover_after_seconds > 0
            && elapsed >= self.cfg.rollover_after_seconds
            && recently_active;
        let actions_due = self.cfg.rollover_after_actions > 0
            && self.total_actions >= self.cfg.rollover_after_actions;
        let stall_due = self.cfg.rollover_after_stall_anchors > 0
            && self.stall_anchors_without_visual_change >= self.cfg.rollover_after_stall_anchors;
        time_due || actions_due || stall_due
    }

    /// Compute an 8x8 downsampled grayscale mean fingerprint from tightly packed RGBA8 pixels.
    #[cfg(test)]
    pub(crate) fn frame_fingerprint(rgba: &[u8], width: u32, height: u32) -> [u8; 64] {
        downsample_luma_8x8(rgba, width, height, 4)
    }

    /// Returns true when two 8x8 fingerprints represent a meaningful UI change
    /// (ignoring single-cell cursor movement or minor compression noise).
    pub(crate) fn frames_meaningfully_differ(a: &[u8; 64], b: &[u8; 64]) -> bool {
        let mut changed_cells = 0usize;
        let mut total_diff = 0u32;
        for i in 0..64 {
            let diff = a[i].abs_diff(b[i]);
            total_diff += u32::from(diff);
            if diff >= 12 {
                changed_cells += 1;
            }
        }
        changed_cells >= 3 || (changed_cells >= 2 && total_diff >= 96)
    }
}

fn downsample_luma_8x8(pixels: &[u8], width: u32, height: u32, stride_bytes: usize) -> [u8; 64] {
    let mut fp = [0u8; 64];
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || stride_bytes < 3 {
        return fp;
    }
    let Some(expected) = w.checked_mul(h).and_then(|p| p.checked_mul(stride_bytes)) else {
        return fp;
    };
    if pixels.len() < expected {
        return fp;
    }

    for gy in 0..8 {
        let y0 = gy * h / 8;
        let y1 = ((gy + 1) * h / 8).max(y0 + 1).min(h);
        let y_step = ((y1 - y0) / 8).max(1);
        for gx in 0..8 {
            let x0 = gx * w / 8;
            let x1 = ((gx + 1) * w / 8).max(x0 + 1).min(w);
            let x_step = ((x1 - x0) / 8).max(1);
            let mut sum = 0u64;
            let mut count = 0u64;
            let mut y = y0;
            while y < y1 {
                let row = y * w * stride_bytes;
                let mut x = x0;
                while x < x1 {
                    let idx = row + x * stride_bytes;
                    let r = u64::from(pixels[idx]);
                    let g = u64::from(pixels[idx + 1]);
                    let b = u64::from(pixels[idx + 2]);
                    sum += (77 * r + 150 * g + 29 * b) >> 8;
                    count += 1;
                    x += x_step;
                }
                y += y_step;
            }
            fp[gy * 8 + gx] = if count > 0 { (sum / count) as u8 } else { 0 };
        }
    }
    fp
}

fn downsample_y_plane_8x8(y_plane: &[u8], width: u32, height: u32) -> [u8; 64] {
    let mut fp = [0u8; 64];
    let (w, h) = (width as usize, height as usize);
    if w == 0 || h == 0 || y_plane.len() < w.saturating_mul(h) {
        return fp;
    }
    for gy in 0..8 {
        let y0 = gy * h / 8;
        let y1 = ((gy + 1) * h / 8).max(y0 + 1).min(h);
        let y_step = ((y1 - y0) / 8).max(1);
        for gx in 0..8 {
            let x0 = gx * w / 8;
            let x1 = ((gx + 1) * w / 8).max(x0 + 1).min(w);
            let x_step = ((x1 - x0) / 8).max(1);
            let mut sum = 0u64;
            let mut count = 0u64;
            let mut y = y0;
            while y < y1 {
                let row = y * w;
                let mut x = x0;
                while x < x1 {
                    sum += u64::from(y_plane[row + x]);
                    count += 1;
                    x += x_step;
                }
                y += y_step;
            }
            fp[gy * 8 + gx] = if count > 0 { (sum / count) as u8 } else { 0 };
        }
    }
    fp
}

/// Extract an 8x8 visual fingerprint from any `VideoFrame` variant.
pub(crate) fn video_frame_fingerprint(frame: &VideoFrame) -> Option<[u8; 64]> {
    match frame {
        VideoFrame::Raw {
            format: RawPixelFormat::Rgb24,
            width,
            height,
            data,
        } => Some(downsample_luma_8x8(data, *width, *height, 3)),
        VideoFrame::Raw {
            format: RawPixelFormat::I420,
            width,
            height,
            data,
        } => Some(downsample_y_plane_8x8(data, *width, *height)),
        VideoFrame::Jpeg(bytes) => {
            let rgb = image::load_from_memory(bytes).ok()?.into_rgb8();
            let (w, h) = rgb.dimensions();
            Some(downsample_luma_8x8(rgb.as_raw(), w, h, 3))
        }
    }
}

pub(crate) const BLACK_FRAME_LUMA_MAX: u8 = 2;
pub(crate) const BLACK_FRAME_ALERT_THRESHOLD: u32 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlackFrameTransition {
    None,
    Alert { consecutive: u32 },
    Recovered,
}

/// Detects streaks of completely black captured frames (e.g. Niri `block-out-from "screen-capture"`
/// on a fullscreen overlay) using the 8x8 luma fingerprint.
#[derive(Clone, Debug, Default)]
pub(crate) struct BlackFrameDetector {
    consecutive_black: u32,
    alerted: bool,
}

impl BlackFrameDetector {
    pub(crate) fn is_black(fp: &[u8; 64]) -> bool {
        fp.iter().all(|&luma| luma <= BLACK_FRAME_LUMA_MAX)
    }

    pub(crate) fn observe(&mut self, fp: &[u8; 64]) -> BlackFrameTransition {
        if Self::is_black(fp) {
            self.consecutive_black = self.consecutive_black.saturating_add(1);
            if !self.alerted && self.consecutive_black >= BLACK_FRAME_ALERT_THRESHOLD {
                self.alerted = true;
                return BlackFrameTransition::Alert {
                    consecutive: self.consecutive_black,
                };
            }
            BlackFrameTransition::None
        } else {
            self.consecutive_black = 0;
            if self.alerted {
                self.alerted = false;
                BlackFrameTransition::Recovered
            } else {
                BlackFrameTransition::None
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RolloverCarryover {
    pub ledger: TaskLedger,
    pub reason: String,
    pub mic_muted: Option<bool>,
    pub session_context: Option<String>,
    pub planner_interval: Option<u64>,
    pub planner_review_on_report: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn black_frame_detector_alerts_at_five_consecutive_frames_and_recovers() {
        let mut detector = BlackFrameDetector::default();
        let black = [0u8; 64];
        let near_black = [2u8; 64];
        let mut bright = [0u8; 64];
        bright[17] = 3;

        for _ in 0..4 {
            assert_eq!(detector.observe(&black), BlackFrameTransition::None);
        }
        assert_eq!(
            detector.observe(&near_black),
            BlackFrameTransition::Alert { consecutive: 5 }
        );
        // Repeated black frames after alerting do not spam duplicate alerts.
        assert_eq!(detector.observe(&black), BlackFrameTransition::None);
        // A single non-black cell clears the streak and emits recovery once.
        assert_eq!(detector.observe(&bright), BlackFrameTransition::Recovered);
        assert_eq!(detector.observe(&bright), BlackFrameTransition::None);
        // A subsequent black streak alerts again after 5 consecutive frames.
        for _ in 0..4 {
            assert_eq!(detector.observe(&black), BlackFrameTransition::None);
        }
        assert_eq!(
            detector.observe(&black),
            BlackFrameTransition::Alert { consecutive: 5 }
        );
    }

    #[test]
    fn goal_is_never_evicted_and_constraints_fold_into_archive() {
        let mut ledger = TaskLedger::new("Export monthly metrics report from browser");
        for i in 1..=12 {
            ledger.add_constraint(format!("Constraint rule #{i}"));
        }
        assert_eq!(ledger.goal, "Export monthly metrics report from browser");
        assert_eq!(ledger.constraints.len(), MAX_CONSTRAINTS);
        assert_eq!(ledger.constraints[0], "Constraint rule #5");
        assert!(ledger.archived_summary.contains("Constraint rule #1"));
        assert!(ledger.archived_summary.contains("Constraint rule #4"));
    }

    #[test]
    fn milestones_deduplicate_archive_and_cap_summary_at_600_chars() {
        let mut ledger = TaskLedger::new("Build and verify project");
        ledger.record_milestone("Opened terminal");
        ledger.record_milestone("opened terminal"); // duplicate ignored
        assert_eq!(ledger.completed.len(), 1);

        for i in 1..=40 {
            ledger.record_milestone(format!(
                "Completed long milestone step number {i} with detailed verification output"
            ));
        }
        assert_eq!(ledger.completed.len(), MAX_COMPLETED);
        assert!(!ledger.archived_summary.is_empty());
        assert!(
            ledger.archived_summary.chars().count() <= MAX_ARCHIVED_SUMMARY_CHARS,
            "archived_summary exceeded 600 chars: {}",
            ledger.archived_summary.chars().count()
        );
    }

    #[test]
    fn apply_patch_merges_incrementally_without_clearing_unspecified_fields() {
        let mut ledger = TaskLedger::new("Deploy service");
        ledger.apply_patch(LedgerPatch {
            phase: Some("build".into()),
            plan: Some(vec![
                Subgoal {
                    id: 1,
                    title: "Compile binary".into(),
                    status: SubgoalStatus::Done,
                },
                Subgoal {
                    id: 2,
                    title: "Restart daemon".into(),
                    status: SubgoalStatus::Active,
                },
            ]),
            completed_add: vec!["Compiled release".into()],
            facts_add: vec!["Port 8080".into()],
            failed_add: vec!["Old CLI flag".into()],
            next_check: Some("Verify HTTP 200".into()),
        });

        // Empty patch fields must preserve existing values.
        ledger.apply_patch(LedgerPatch {
            phase: Some("   ".into()),
            plan: None,
            completed_add: vec!["Compiled release".into(), "Uploaded binary".into()],
            facts_add: vec!["Port 8080".into(), "PID 4242".into()],
            failed_add: vec![],
            next_check: None,
        });

        assert_eq!(ledger.phase, "build");
        assert_eq!(ledger.plan.len(), 2);
        assert_eq!(ledger.completed, vec!["Compiled release", "Uploaded binary"]);
        assert_eq!(ledger.key_facts, vec!["Port 8080", "PID 4242"]);
        assert_eq!(ledger.failed_approaches, vec!["Old CLI flag"]);
        assert_eq!(ledger.next_check, "Verify HTTP 200");
        assert_eq!(ledger.compact_goal_prefix(), "Goal: Deploy service | Phase: build");
    }

    #[test]
    fn render_anchor_stays_within_500_chars_and_preserves_goal_and_stall_notice() {
        let mut ledger = TaskLedger::new("A".repeat(350));
        ledger.phase = "B".repeat(120);
        for i in 0..6 {
            ledger.add_constraint(format!("Constraint {i} {}", "C".repeat(80)));
            ledger.record_milestone(format!("Done {i} {}", "D".repeat(80)));
        }
        ledger.next_check = "E".repeat(120);
        ledger.add_failed(&"F".repeat(120));

        let regular = ledger.render_anchor(false);
        assert!(regular.starts_with("[Task Anchor] Goal: "));
        assert!(regular.chars().count() <= MAX_ANCHOR_CHARS);

        let stalled = ledger.render_anchor(true);
        assert!(stalled.starts_with("[Task Anchor] Goal: "));
        assert!(stalled.contains("Stall detected"));
        assert!(stalled.chars().count() <= MAX_ANCHOR_CHARS);

        let handoff = ledger.render_rollover_handoff();
        assert!(handoff.starts_with("[Session Refreshed] Continue task. Goal: "));
        assert!(handoff.contains("Completed:"));
        assert!(handoff.contains("Avoid:"));
        assert!(handoff.ends_with("Resume from current screen."));
    }

    #[test]
    fn watchdog_zero_triggers_on_short_tasks_and_ignores_wait_sleep() {
        let mut wd = ActivityWatchdog::new(LongContextConfig::default());
        let t0 = Instant::now();
        wd.activate(t0);

        for i in 1..=3 {
            let now = t0 + Duration::from_secs(i * 3);
            wd.on_command("computer.wait", true, now);
            wd.on_command("computer.sleep", true, now);
            wd.on_command("computer.click", true, now);
            wd.on_visual_change(now);
            assert_eq!(wd.should_anchor(now), None);
            assert!(!wd.should_rollover(now));
        }
        let snap = wd.snapshot(t0 + Duration::from_secs(12));
        assert_eq!(snap.total_actions, 3);
        assert!(!snap.stall_detected);
    }

    #[test]
    fn watchdog_detects_visual_stall_failure_streak_and_resets_on_visual_change() {
        let cfg = LongContextConfig {
            min_anchor_gap_seconds: 10,
            stall_consecutive_failures: 3,
            stall_actions_without_change: 6,
            stall_visual_seconds: 30,
            ..Default::default()
        };
        let mut wd = ActivityWatchdog::new(cfg);
        let t0 = Instant::now();
        wd.activate(t0);

        // 3 consecutive failures trigger stall anchor.
        for i in 1..=3 {
            wd.on_command("computer.click", false, t0 + Duration::from_secs(i));
        }
        assert_eq!(wd.should_anchor(t0 + Duration::from_secs(4)), Some(true));
        wd.on_anchor_sent(true, t0 + Duration::from_secs(4));

        // Respects min_anchor_gap_seconds.
        assert_eq!(wd.should_anchor(t0 + Duration::from_secs(10)), None);

        // Succeeded command resets consecutive failures; visual change resets visual stall counters.
        wd.on_command("computer.click", true, t0 + Duration::from_secs(15));
        wd.on_visual_change(t0 + Duration::from_secs(16));
        assert!(!wd.snapshot(t0 + Duration::from_secs(16)).stall_detected);
        assert_eq!(wd.should_anchor(t0 + Duration::from_secs(16)), None);

        // 6 actions without visual change trigger visual stall.
        for i in 1..=6 {
            wd.on_command("computer.click", true, t0 + Duration::from_secs(20 + i));
        }
        assert_eq!(wd.should_anchor(t0 + Duration::from_secs(30)), Some(true));
    }

    #[test]
    fn watchdog_triggers_rollover_on_time_actions_or_two_stall_anchors() {
        let cfg = LongContextConfig {
            rollover_enabled: true,
            rollover_after_seconds: 300,
            rollover_after_actions: 50,
            rollover_after_stall_anchors: 2,
            ..Default::default()
        };
        let t0 = Instant::now();

        // 1. Time threshold (requires >= 5 actions and recent activity)
        let mut wd = ActivityWatchdog::new(cfg.clone());
        wd.activate(t0);
        for i in 0..5 {
            let at = t0 + Duration::from_secs(200 + i);
            wd.on_command("computer.click", true, at);
            wd.on_visual_change(at);
        }
        assert!(!wd.should_rollover(t0 + Duration::from_secs(299)));
        assert!(wd.should_rollover(t0 + Duration::from_secs(300)));

        // 2. Action threshold
        let mut wd = ActivityWatchdog::new(cfg.clone());
        wd.activate(t0);
        for i in 0..50 {
            wd.on_command("computer.click", true, t0 + Duration::from_secs(i));
            wd.on_visual_change(t0 + Duration::from_secs(i));
        }
        assert!(wd.should_rollover(t0 + Duration::from_secs(60)));

        // 3. Two consecutive stall anchors without visual change
        let mut wd = ActivityWatchdog::new(cfg);
        wd.activate(t0);
        wd.on_anchor_sent(true, t0 + Duration::from_secs(10));
        assert!(!wd.should_rollover(t0 + Duration::from_secs(11)));
        wd.on_anchor_sent(true, t0 + Duration::from_secs(40));
        assert!(wd.should_rollover(t0 + Duration::from_secs(41)));
        // Visual change clears the stall rollover condition.
        wd.on_visual_change(t0 + Duration::from_secs(42));
        assert!(!wd.should_rollover(t0 + Duration::from_secs(42)));
    }

    #[test]
    fn frame_fingerprint_ignores_single_cell_cursor_and_detects_real_ui_change() {
        let (w, h) = (64u32, 64u32);
        let mut a = vec![40u8; (w * h * 4) as usize];
        let mut cursor_only = a.clone();
        // Change a single 8x8 cell (cursor movement)
        for y in 0..8 {
            for x in 0..8 {
                let idx = ((y * w + x) * 4) as usize;
                cursor_only[idx] = 240;
                cursor_only[idx + 1] = 240;
                cursor_only[idx + 2] = 240;
            }
        }
        let fp_a = ActivityWatchdog::frame_fingerprint(&a, w, h);
        let fp_cursor = ActivityWatchdog::frame_fingerprint(&cursor_only, w, h);
        assert!(
            !ActivityWatchdog::frames_meaningfully_differ(&fp_a, &fp_cursor),
            "single-cell cursor jitter should not count as a meaningful screen change"
        );

        // Change a 32x16 UI panel (4x2 = 8 cells)
        for y in 16..32 {
            for x in 16..48 {
                let idx = ((y * w + x) * 4) as usize;
                a[idx] = 210;
                a[idx + 1] = 210;
                a[idx + 2] = 210;
            }
        }
        let fp_panel = ActivityWatchdog::frame_fingerprint(&a, w, h);
        assert!(ActivityWatchdog::frames_meaningfully_differ(
            &fp_cursor, &fp_panel
        ));
    }

    #[test]
    fn idle_session_does_not_trigger_time_rollover() {
        let cfg = LongContextConfig {
            rollover_enabled: true,
            rollover_after_seconds: 600,
            rollover_after_actions: 80,
            rollover_after_stall_anchors: 2,
            ..Default::default()
        };
        let t0 = Instant::now();

        // Zero actions: never rolls over purely on elapsed wall-clock time.
        let mut idle_wd = ActivityWatchdog::new(cfg.clone());
        idle_wd.activate(t0);
        assert!(!idle_wd.should_rollover(t0 + Duration::from_secs(600)));
        assert!(!idle_wd.should_rollover(t0 + Duration::from_secs(3600)));

        // Fewer than 5 actions: still does not trigger time-based rollover.
        for i in 1..=4 {
            let at = t0 + Duration::from_secs(590 + i);
            idle_wd.on_command("computer.click", true, at);
            idle_wd.on_visual_change(at);
        }
        assert!(!idle_wd.should_rollover(t0 + Duration::from_secs(600)));

        // >= 5 actions early in the session, then completely idle for > 180s: must not roll over.
        let mut finished_wd = ActivityWatchdog::new(cfg);
        finished_wd.activate(t0);
        for i in 1..=6 {
            let at = t0 + Duration::from_secs(i * 5);
            finished_wd.on_command("computer.click", true, at);
            finished_wd.on_visual_change(at);
        }
        assert!(!finished_wd.should_rollover(t0 + Duration::from_secs(600)));
        assert!(!finished_wd.should_rollover(t0 + Duration::from_secs(1200)));
    }
}
