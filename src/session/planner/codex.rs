//! One bounded function call per parent turn. Only the last exchange is replayed.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use reqwest::header;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use super::openai_compat::resize_planner_jpeg;
use crate::{
    config::{PlannerConfig, PlannerMode, PlannerTools},
    protocol::PlannerClient,
    session::ledger::{LedgerPatch, Subgoal, SubgoalStatus},
};

pub(super) mod agent;

const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/responses";
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_MEMORY: usize = 6000;
pub(super) const MAX_TEXT: usize = 1024;
pub(super) const MAX_QUEUE: usize = 12;
pub(super) const MAX_ITEM: usize = 480;

const INSTRUCTIONS: &str = "\
You are the parent directing Skydive, a real-time screen operator. The user talks to YOU by text. \
You own the plan, constraints, verification and final answer. Skydive sees the screen and your \
directives and messages, but does not receive the user's typed goal or updates directly. You cannot \
hear audio. Follow the user's goal, session context, notes and latest corrections. \
The optional planner_brief supplies background context and strategy notes for choosing orders.
Choose exactly one planner decision per review. Let Skydive choose individual actions and timing. \
The screen may change. An accepted input acknowledges receipt only. \
Check the current image (and the previous reference frame when supplied), progress, watchdog stall \
signals and task.ledger, and answer Skydive's questions. \
The last new_reports entries in progress.reports are fresh. A report whose directive_number or \
queue_number is lower than the current one predates your latest orders. Skydive sends [To Planner] \
reports via status labels or text1 ink replies. \
When progress.watchdog.stall_detected is true or consecutive failures rise, immediately diagnose the \
blocker, record failed approaches via ledger_patch.failed_add, and issue a concrete alternative plan. \
Wait while on track. When there is no directive, Skydive cannot act. Ask the user if blocked \
on their input, and finish only after checking the outcome. Keep a compact factual memory for \
the next turn including constraints, progress, failed approaches and next checks. Pass an empty \
string \"\" for memory when your prior memory is still accurate to stay fast; any non-empty memory \
replaces your prior memory. Use optional ledger_patch to incrementally update phase, subgoals, \
completed milestones, verified facts, failed approaches and next_check without overwriting prior \
history. Never include private reasoning or copy your meta prompt into messages.";

const STEP: &str = "\
Start by setting a concrete, self-contained directive with the relevant constraints, a stopping \
point and what to report. Replace the directive when needed.";

const CONTINUOUS: &str = "\
Start with set_plan. Its text is repeated with every queue. Keep it to the scenario, operator role, \
essential limits and when to stop. Skydive already sees session_context. Keep strategy, milestones \
and fallback decisions in your own memory and ledger. You judge setbacks and decide when to change plans. \
Give concrete short-term orders in the queue. Name the target, action and visible end point \
or trigger. Include useful independent work during waits. Leave exact interactions and timing to \
Skydive. Never ask it to choose a strategy or interpret a vague condition like 'if this fails'. \
Review the screen and reports. When circumstances change or the queue runs out, use update_queue \
to replace remaining work without interrupting a gesture. If an item is blocked, decide the next \
move yourself. Otherwise wait while progressing. If input_idle_seconds reaches 5 and work is \
actionable, refresh the queue, starting with the next action. Skip work that may already be done. \
Skydive stops acting whenever it runs out of work. \
Messages clarify only. Use set_plan again only to interrupt and replace the standing orders.";

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct WireSubgoal {
    pub id: u32,
    pub title: String,
    pub status: String,
}

impl WireSubgoal {
    fn into_subgoal(self) -> Option<Subgoal> {
        let title = self.title.trim().to_owned();
        if title.is_empty() {
            return None;
        }
        let status = match self.status.trim().to_ascii_lowercase().as_str() {
            "active" | "in_progress" => SubgoalStatus::Active,
            "done" | "completed" => SubgoalStatus::Done,
            "blocked" => SubgoalStatus::Blocked,
            _ => SubgoalStatus::Pending,
        };
        Some(Subgoal {
            id: self.id,
            title,
            status,
        })
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct WireLedgerPatch {
    pub phase: Option<String>,
    pub plan: Option<Vec<WireSubgoal>>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub completed_add: Vec<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub facts_add: Vec<String>,
    #[serde(deserialize_with = "deserialize_null_default")]
    pub failed_add: Vec<String>,
    pub next_check: Option<String>,
}

fn clean_opt_line(value: Option<String>) -> Option<String> {
    value
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn clean_vec_lines(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

pub(super) fn ledger_patch_schema(strict: bool) -> Value {
    let subgoal_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "title", "status"],
        "properties": {
            "id": {"type": "integer"},
            "title": {"type": "string"},
            "status": {"type": "string", "enum": ["pending", "active", "done", "blocked"]}
        }
    });
    if strict {
        json!({
            "type": ["object", "null"],
            "additionalProperties": false,
            "required": ["phase", "plan", "completed_add", "facts_add", "failed_add", "next_check"],
            "description": "Optional incremental task ledger update, or null to leave unchanged.",
            "properties": {
                "phase": {"type": ["string", "null"], "description": "Current phase label, or null to keep unchanged."},
                "plan": {"type": ["array", "null"], "items": subgoal_schema, "description": "Updated subgoals, or null to keep unchanged."},
                "completed_add": {"type": "array", "items": {"type": "string"}, "description": "Newly completed milestones to append."},
                "facts_add": {"type": "array", "items": {"type": "string"}, "description": "New verified facts or constraints to append."},
                "failed_add": {"type": "array", "items": {"type": "string"}, "description": "Failed attempts to avoid repeating."},
                "next_check": {"type": ["string", "null"], "description": "Next visible verification checkpoint, or null to keep unchanged."}
            }
        })
    } else {
        json!({
            "type": "object",
            "additionalProperties": false,
            "description": "Optional incremental task ledger update.",
            "properties": {
                "phase": {"type": "string", "description": "Current phase label."},
                "plan": {"type": "array", "items": subgoal_schema, "description": "Updated subgoals."},
                "completed_add": {"type": "array", "items": {"type": "string"}, "description": "Newly completed milestones to append."},
                "facts_add": {"type": "array", "items": {"type": "string"}, "description": "New verified facts or constraints to append."},
                "failed_add": {"type": "array", "items": {"type": "string"}, "description": "Failed attempts to avoid repeating."},
                "next_check": {"type": "string", "description": "Next visible verification checkpoint."}
            }
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Tool {
    SetDirective,
    SetPlan,
    UpdateQueue,
    MessageSkydive,
    WaitForUpdate,
    AskUser,
    FinishTask,
}

impl Tool {
    pub(super) fn has_queue(self) -> bool {
        matches!(self, Self::SetPlan | Self::UpdateQueue)
    }

    fn has_text(self) -> bool {
        !matches!(self, Self::WaitForUpdate | Self::UpdateQueue)
    }

    pub(super) fn schema(self) -> Value {
        let description = match self {
            Self::SetDirective => {
                "Set or replace Skydive's active objective. Include constraints and when to stop and report."
            }
            Self::SetPlan => {
                "Start or interrupt work. Give only the scenario, role and boundaries in text. Put immediate orders in queue. Keep strategy and contingencies in memory."
            }
            Self::UpdateQueue => {
                "Replace remaining orders with concrete next actions under the same scope and constraints. Keep work in flight."
            }
            Self::MessageSkydive => {
                "Send Skydive an answer, clarification or request for a progress report without replacing its directive."
            }
            Self::WaitForUpdate => {
                "Keep the current directive and review the next update without interrupting Skydive."
            }
            Self::AskUser => {
                "Suspend Skydive and show the user a question. Their next typed answer resumes this goal."
            }
            Self::FinishTask => {
                "Stop the task and show the user a concise summary of the verified outcome."
            }
        };
        let mut parameters = json!({
            "type":"object", "additionalProperties":false,
            "properties":{
                "memory":{"type":"string","description":format!("Updated task brief, at most {MAX_MEMORY} characters. Pass empty string \"\" to keep existing memory unchanged.")},
                "ledger_patch": ledger_patch_schema(true)
            },
            "required":["memory"]
        });
        if self.has_text() {
            parameters["properties"]["text"] = json!({
                "type":"string","description":format!("One line for the recipient, at most {MAX_TEXT} characters.")
            });
            parameters["required"]
                .as_array_mut()
                .unwrap()
                .push(json!("text"));
        }
        if self.has_queue() {
            parameters["properties"]["queue"] = json!({
                "type":"array", "items":{"type":"string"},
                "description":format!("1 to {MAX_QUEUE} short-term orders in priority order. Give the action, target and observable checkpoint in at most {MAX_ITEM} characters each.")
            });
            parameters["required"]
                .as_array_mut()
                .unwrap()
                .push(json!("queue"));
        }
        parameters["required"]
            .as_array_mut()
            .unwrap()
            .push(json!("ledger_patch"));
        json!({"type":"function","name":self,"description":description,"strict":true,"parameters":parameters})
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Arguments {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub memory: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub text: String,
    #[serde(default)]
    pub queue: Option<Vec<String>>,
    #[serde(default)]
    pub ledger_patch: Option<WireLedgerPatch>,
    #[serde(default)]
    pub phase: Option<String>,
    #[serde(default)]
    pub plan: Option<Vec<WireSubgoal>>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub completed_add: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub facts_add: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub failed_add: Vec<String>,
    #[serde(default)]
    pub next_check: Option<String>,
}

impl Arguments {
    fn take_ledger_patch(&mut self) -> Option<LedgerPatch> {
        let nested = self.ledger_patch.take().unwrap_or_default();
        let phase = clean_opt_line(self.phase.take().or(nested.phase));
        let plan_raw = self.plan.take().or(nested.plan);
        let plan = plan_raw.map(|items| {
            items
                .into_iter()
                .filter_map(WireSubgoal::into_subgoal)
                .collect::<Vec<_>>()
        });
        let mut completed_add = clean_vec_lines(nested.completed_add);
        completed_add.extend(clean_vec_lines(std::mem::take(&mut self.completed_add)));
        let mut facts_add = clean_vec_lines(nested.facts_add);
        facts_add.extend(clean_vec_lines(std::mem::take(&mut self.facts_add)));
        let mut failed_add = clean_vec_lines(nested.failed_add);
        failed_add.extend(clean_vec_lines(std::mem::take(&mut self.failed_add)));
        let next_check = clean_opt_line(self.next_check.take().or(nested.next_check));

        if phase.is_none()
            && plan.is_none()
            && completed_add.is_empty()
            && facts_add.is_empty()
            && failed_add.is_empty()
            && next_check.is_none()
        {
            None
        } else {
            Some(LedgerPatch {
                phase,
                plan,
                completed_add,
                facts_add,
                failed_add,
                next_check,
            })
        }
    }
}

pub(super) struct Call {
    pub tool: Tool,
    pub memory: String,
    pub text: String,
    pub queue: Vec<String>,
    pub ledger_patch: Option<LedgerPatch>,
    items: Vec<Value>,
}

fn valid_line(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.chars().count() <= max
        && !text.contains(char::is_control)
        && !text.contains(['\u{2028}', '\u{2029}'])
}

impl Call {
    fn parse(item: &Value, mut items: Vec<Value>) -> Result<Self> {
        let tool: Tool =
            serde_json::from_value(item["name"].clone()).context("Unknown planner tool")?;
        let id = item["call_id"]
            .as_str()
            .context("Missing planner call ID")?;
        ensure!(
            !id.is_empty()
                && id.len() <= 256
                && !id.contains(char::is_whitespace)
                && !id.contains(char::is_control),
            "Invalid planner call ID"
        );
        let raw = item["arguments"]
            .as_str()
            .context("Missing planner arguments")?;
        let args: Arguments = serde_json::from_str(raw).context("Invalid planner arguments")?;
        items.push(json!({"type":"function_call","name":tool,"call_id":id,"arguments":raw}));
        Self::validated(tool, args, items)
    }

    pub(super) fn validated(tool: Tool, mut args: Arguments, items: Vec<Value>) -> Result<Self> {
        ensure!(
            args.memory.chars().count() <= MAX_MEMORY,
            "Planner memory too long"
        );
        let text = args.text.trim().to_owned();
        if tool.has_text() {
            ensure!(valid_line(&text, MAX_TEXT), "Invalid planner text");
        } else {
            ensure!(args.text.is_empty(), "Unexpected planner text");
        }
        if !tool.has_queue() && args.queue.as_ref().is_some_and(Vec::is_empty) {
            args.queue = None;
        }
        ensure!(
            tool.has_queue() == args.queue.is_some(),
            "Invalid planner queue"
        );
        let mut queue = args.queue.take().unwrap_or_default();
        if tool.has_queue() {
            ensure!(
                (1..=MAX_QUEUE).contains(&queue.len()),
                "Invalid planner queue length"
            );
            for item in &mut queue {
                *item = item.trim().to_owned();
                ensure!(
                    valid_line(item, MAX_ITEM),
                    "Invalid planner queue item (len={}, max={MAX_ITEM})",
                    item.chars().count()
                );
            }
        }
        let ledger_patch = args.take_ledger_patch();
        Ok(Self {
            tool,
            memory: args.memory,
            text,
            queue,
            ledger_patch,
            items,
        })
    }

    pub(super) fn into_exchange(mut self, result: &str) -> Vec<Value> {
        let Some(last) = self.items.last() else {
            return self.items;
        };
        let id = &last["call_id"];
        self.items
            .push(json!({"type":"function_call_output","call_id":id,"output":result}));
        self.items
    }
}

pub(super) fn resolve_instructions(
    config: &PlannerConfig,
    is_codex_cli: bool,
) -> Result<String> {
    let mut instructions = if let Some(custom) = config.resolve_system_prompt()? {
        custom
    } else {
        let mut builtin = INSTRUCTIONS.to_owned();
        builtin.push('\n');
        builtin.push_str(match config.mode {
            PlannerMode::Step => STEP,
            PlannerMode::Continuous => CONTINUOUS,
        });
        if is_codex_cli && config.tools == PlannerTools::Full {
            builtin.push_str("\nThis is a live session. Prioritize the latest shared screen, reports and any \
                preparation already supplied. Give opening guidance immediately. You have live web search, \
                shell and configured tools. Use them when useful, especially to resolve a blocker. \
                Avoid repeating prior research. Leave screen input to Skydive. \
                Return one structured decision. Use empty text for wait_for_update and update_queue, \
                and an empty queue except for set_plan and update_queue.");
        }
        builtin
    };
    if !config.instructions.trim().is_empty() {
        instructions.push_str("\n\nUser's standing planner instructions:\n");
        instructions.push_str(config.instructions.trim());
    }
    Ok(instructions)
}

#[cfg(test)]
pub(super) fn instructions(config: &PlannerConfig, is_codex_cli: bool) -> String {
    resolve_instructions(config, is_codex_cli).expect("valid test planner instructions")
}

pub(super) fn available_tools(config: &PlannerConfig, context: &Value) -> Vec<Tool> {
    let start = match config.mode {
        PlannerMode::Step => Tool::SetDirective,
        PlannerMode::Continuous => Tool::SetPlan,
    };
    let mut tools = vec![start, Tool::AskUser, Tool::FinishTask];
    if !context["task"]["directive"].is_null() {
        if config.mode == PlannerMode::Continuous
            && context["task"]["directive"]["accepted"] == true
        {
            tools.push(Tool::UpdateQueue);
        }
        tools.extend([Tool::MessageSkydive, Tool::WaitForUpdate]);
    }
    tools
}

fn request(
    config: &PlannerConfig,
    context: &Value,
    mut input: Vec<Value>,
    jpeg: &[u8],
    prev_jpeg: Option<&[u8]>,
) -> Result<Value> {
    let resized = resize_planner_jpeg(jpeg, config.max_image_width.max(320), 75);
    let image = format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(&resized));
    let mut content = vec![
        json!({"type":"input_text","text":context.to_string()}),
        json!({"type":"input_image","image_url":image}),
    ];
    if let Some(prev) = prev_jpeg
        && !prev.is_empty()
    {
        let prev_resized = resize_planner_jpeg(prev, config.max_image_width.max(320).min(768), 65);
        let prev_image = format!(
            "data:image/jpeg;base64,{}",
            BASE64_STANDARD.encode(&prev_resized)
        );
        content.push(json!({
            "type":"input_text",
            "text":"Previous review frame (reference for visual progress):"
        }));
        content.push(json!({"type":"input_image","image_url":prev_image}));
    }
    input.push(json!({"role":"user","content":content}));
    let mut request = json!({
        "model": config.model,
        "instructions": resolve_instructions(config, false)?,
        "store": false,
        "stream": true,
        "tools": available_tools(config, context).into_iter().map(Tool::schema).collect::<Vec<_>>(),
        "tool_choice": "required",
        "parallel_tool_calls": false,
        "reasoning": {"effort":config.reasoning_effort},
        "include": ["reasoning.encrypted_content"],
        "input": input
    });
    if let Some(tier) = config.request_service_tier() {
        request["service_tier"] = json!(tier);
    }
    Ok(request)
}

#[derive(Default)]
pub(super) struct Codex {
    pub client: PlannerClient,
    #[cfg(test)]
    pub(super) endpoint: Option<String>,
}

impl Codex {
    pub(super) async fn review(
        &self,
        config: &PlannerConfig,
        context: &Value,
        exchange: Vec<Value>,
        jpeg: &[u8],
        prev_jpeg: Option<&[u8]>,
    ) -> Result<Call> {
        let client = self
            .client
            .get()
            .context("No authenticated Skydive connection")?;
        let endpoint = ENDPOINT;
        #[cfg(test)]
        let endpoint = self.endpoint.as_deref().unwrap_or(endpoint);
        let body_json = request(config, context, exchange, jpeg, prev_jpeg)?;
        let mut response = client
            .post(endpoint)
            .header(header::ACCEPT, "text/event-stream")
            .json(&body_json)
            .send()
            .await
            .context("Planner request failed")?;
        ensure!(
            response.status().is_success(),
            "Planner returned HTTP {}",
            response.status()
        );
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.context("Reading planner response")? {
            ensure!(
                body.len() + chunk.len() <= MAX_RESPONSE_BYTES,
                "Planner response too large"
            );
            body.extend_from_slice(&chunk);
        }
        decode(&body)
    }
}

// Codex can omit output from response.completed. Never execute deltas or partial calls.
pub(super) fn decode(body: &[u8]) -> Result<Call> {
    let mut call = None;
    let mut items = Vec::new();
    for line in std::str::from_utf8(body)?.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let event: Value = serde_json::from_str(data).context("Invalid planner stream")?;
        match event["type"].as_str() {
            Some("response.output_item.done") => {
                let item = &event["item"];
                ensure!(
                    item["status"].is_null() || item["status"] == "completed",
                    "Incomplete planner item"
                );
                match item["type"].as_str() {
                    // A model may emit a public preamble before its tool call.
                    Some("message")
                        if call.is_none()
                            && item["role"] == "assistant"
                            && item["phase"] == "commentary"
                            && item["content"].as_array().is_some_and(|parts| {
                                parts.iter().all(|part| part["type"] == "output_text")
                            }) => {}
                    Some("reasoning") => {
                        if let Some(content) = item["encrypted_content"].as_str() {
                            items.push(json!({"type":"reasoning","summary":[],"encrypted_content":content}));
                        }
                    }
                    Some("function_call") => {
                        ensure!(call.is_none(), "Expected a single planner tool call");
                        call = Some(Call::parse(item, std::mem::take(&mut items))?);
                    }
                    _ => bail!("Unexpected planner output"),
                }
            }
            Some("response.completed") => {
                let status = &event["response"]["status"];
                ensure!(
                    status.is_null() || status == "completed",
                    "Planner review failed"
                );
                return call.context("Missing planner tool call");
            }
            Some("error" | "response.failed" | "response.incomplete") => {
                bail!("Planner review failed")
            }
            _ => {}
        }
    }
    bail!("Incomplete planner response")
}
