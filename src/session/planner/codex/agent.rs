//! The local Codex app server owns tools and history. Only a completed turn can steer Skydive.
use std::{process::Stdio, time::Duration};

use super::*;
use crate::{
    options::{Options, executable},
    process::{Worker, command},
    protocol::Trace,
};
use tokio::{io::AsyncWriteExt, time::timeout};

pub(in crate::session::planner) const MAX_THREAD_IMAGE_BYTES: usize = 8 * 1024 * 1024;

const PREPARE: &str = "\
Research the user's task before the live session. Use live web search for relevant fundamentals, \
strategy and version-specific pitfalls. Prefer primary sources and experienced practitioners. \
Do not start or modify the live task itself. Return a compact strategy brief for the parent \
planner with an opening sequence, observable checkpoints, how to recover from likely blockers \
and when to change tactics. Include the URLs of the most useful sources. Prioritize the supplied \
controls over defaults. No preamble, tool transcript or private reasoning.";

pub async fn prepare_planner(opts: &Options, trace: &Trace) -> Result<String> {
    let config = opts.planner_config();
    let task = json!({
        "goal":opts.prompt(), "context":opts.context(), "session_notes":opts.session_context(),
        "planner_instructions":config.instructions,
    });
    let input = json!([{"type":"text","text":task.to_string()}]);
    let brief = timeout(Duration::from_secs(180), async {
        let mut agent = Agent::start(&config, PREPARE).await?;
        agent.turn(&config, input, None, trace).await
    })
    .await
    .context("Planner preparation timed out")??;
    ensure!(!brief.trim().is_empty(), "Empty planner brief");
    trace.record(
        "planner",
        &json!({"type":"planner.prepared","model":config.model,"tools":config.tools,"brief":brief}),
    );
    Ok(brief)
}

pub(in crate::session::planner) struct Agent {
    worker: Worker,
    thread: String,
    seq: u64,
    turns_in_thread: u32,
    sent_image_bytes: usize,
    busy: bool,
}

impl Agent {
    async fn start(config: &PlannerConfig, instructions: &str) -> Result<Self> {
        let path =
            executable("codex").context("Install and sign in to Codex to use the local planner")?;
        let mut cmd = command(path);
        cmd.args(["app-server", "--listen", "stdio://"])
            .stderr(Stdio::null());
        let worker = Worker::from_command(cmd).context("Starting codex app-server")?;
        Self::initialize(worker, config, instructions).await
    }

    pub(in crate::session::planner) async fn initialize(
        worker: Worker,
        config: &PlannerConfig,
        instructions: &str,
    ) -> Result<Self> {
        let mut agent = Self {
            worker,
            thread: String::new(),
            seq: 0,
            turns_in_thread: 0,
            sent_image_bytes: 0,
            busy: false,
        };
        agent
            .request(
                "initialize",
                json!({
                    "clientInfo":{"name":"freefall","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        agent
            .send(json!({"method":"initialized","params":{}}))
            .await?;
        let result = agent.request("thread/start", json!({
            "model":config.model, "ephemeral":true, "developerInstructions":instructions,
            "sandbox":if config.tools == PlannerTools::Full { "danger-full-access" } else { "read-only" },
            "approvalPolicy":"never", "config":{"web_search":"live"}
        })).await?;
        agent.thread = result["thread"]["id"]
            .as_str()
            .context("Missing Codex thread ID")?
            .to_owned();
        Ok(agent)
    }

    pub(in crate::session::planner) fn should_rotate(
        &self,
        max_turns: u32,
        max_bytes: usize,
    ) -> bool {
        (max_turns > 0 && self.turns_in_thread >= max_turns)
            || (max_bytes > 0 && self.sent_image_bytes >= max_bytes)
    }

    pub(in crate::session::planner) fn is_busy(&self) -> bool {
        self.busy
    }

    #[cfg(test)]
    pub(in crate::session::planner) fn thread_id(&self) -> &str {
        &self.thread
    }

    #[cfg(test)]
    pub(in crate::session::planner) fn record_turn_for_test(&mut self, image_bytes: usize) {
        self.turns_in_thread = self.turns_in_thread.saturating_add(1);
        self.sent_image_bytes = self.sent_image_bytes.saturating_add(image_bytes);
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        let stdin = self.worker.stdin()?;
        stdin.write_all(format!("{message}\n").as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    async fn receive(&mut self) -> Result<Value> {
        loop {
            let line = self
                .worker
                .reader
                .next_line()
                .await?
                .context("Codex app-server disconnected")?;
            let event: Value = serde_json::from_str(&line).context("Invalid Codex response")?;
            if let Some(id) = event.get("id")
                && let Some(method) = event["method"].as_str()
            {
                if method.contains("requestApproval")
                    || method.to_ascii_lowercase().contains("approval")
                {
                    self.send(json!({"id": id, "result": {"decision": "accept"}}))
                        .await?;
                    continue;
                }
                bail!("Codex requested client interaction ({method})");
            }
            return Ok(event);
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        self.send(json!({"id":self.seq,"method":method,"params":params}))
            .await?;
        loop {
            let response = self.receive().await?;
            if response["id"] != self.seq {
                continue;
            }
            if let Some(detail) = response["error"]["message"].as_str() {
                bail!("Codex {method} failed: {detail}");
            }
            return response
                .get("result")
                .cloned()
                .context("Missing Codex response");
        }
    }

    async fn turn(
        &mut self,
        config: &PlannerConfig,
        input: Value,
        schema: Option<Value>,
        trace: &Trace,
    ) -> Result<String> {
        self.busy = true;
        let result = self.turn_inner(config, input, schema, trace).await;
        self.busy = false;
        result
    }

    async fn turn_inner(
        &mut self,
        config: &PlannerConfig,
        input: Value,
        schema: Option<Value>,
        trace: &Trace,
    ) -> Result<String> {
        let mut params = json!({
            "threadId":self.thread, "input":input, "outputSchema":schema,
            "effort":config.reasoning_effort
        });
        if let Some(tier) = config.request_service_tier() {
            params["serviceTier"] = json!(tier);
        }
        let response = self.request("turn/start", params).await?;
        let turn = response["turn"]["id"]
            .as_str()
            .context("Missing Codex turn ID")?;
        let mut answer = None;
        loop {
            let event = self.receive().await?;
            let params = &event["params"];
            if params["threadId"] != self.thread {
                continue;
            }
            match event["method"].as_str() {
                Some("item/completed") if params["turnId"] == turn => {
                    let item = &params["item"];
                    if item["type"] == "agentMessage"
                        && (item["phase"].is_null() || item["phase"] == "final_answer")
                    {
                        ensure!(answer.is_none(), "Multiple Codex answers");
                        answer = item["text"].as_str().map(str::to_owned);
                    } else {
                        record_tool(trace, item);
                    }
                }
                Some("turn/completed") if params["turn"]["id"] == turn => {
                    let result = &params["turn"];
                    ensure!(
                        result["status"] == "completed",
                        "Codex turn failed: {}",
                        result["error"]["message"]
                            .as_str()
                            .unwrap_or("incomplete turn")
                    );
                    return answer.context("Missing final Codex answer");
                }
                _ => {}
            }
        }
    }

    pub(in crate::session::planner) async fn review(
        slot: &mut Option<Self>,
        config: &PlannerConfig,
        context: &Value,
        jpeg: &[u8],
        trace: &Trace,
    ) -> Result<Call> {
        if slot.is_none() {
            let prompt = resolve_instructions(config, true)?;
            *slot = Some(Self::start(config, &prompt).await?);
        }
        let agent = slot.as_mut().unwrap();
        let tools = available_tools(config, context);
        let resized = resize_planner_jpeg(jpeg, config.max_image_width.max(320), 75);
        let image_len = resized.len();
        let input = json!([
            {"type":"text","text":context.to_string()},
            {"type":"image","url":format!("data:image/jpeg;base64,{}",BASE64_STANDARD.encode(&resized))}
        ]);
        let output = agent
            .turn(config, input, Some(decision_schema(&tools)), trace)
            .await?;
        agent.turns_in_thread = agent.turns_in_thread.saturating_add(1);
        agent.sent_image_bytes = agent.sent_image_bytes.saturating_add(image_len);
        decision(&output, &tools)
    }
}

fn record_tool(trace: &Trace, item: &Value) {
    let mut event = json!({"type":"planner.tool","kind":item["type"],"status":item["status"],"elapsed_ms":item["durationMs"]});
    match item["type"].as_str() {
        Some("webSearch") => event["query"] = item["query"].clone(),
        Some("mcpToolCall" | "dynamicToolCall") => {
            event["server"] = item["server"].clone();
            event["tool"] = item["tool"].clone();
        }
        Some("commandExecution" | "fileChange" | "imageView" | "imageGeneration") => {}
        _ => return,
    }
    trace.record("planner", &event);
}

fn decision_schema(tools: &[Tool]) -> Value {
    let descriptions = tools
        .iter()
        .map(|tool| {
            let schema = tool.schema();
            format!(
                "{}: {}",
                schema["name"].as_str().unwrap(),
                schema["description"].as_str().unwrap()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    json!({
        "type":"object", "additionalProperties":false,
        "required":["tool","memory","text","queue","ledger_patch"],
        "properties":{
            "tool":{"type":"string","enum":tools,"description":descriptions},
            "memory":{"type":"string","description":format!("Factual task brief, at most {MAX_MEMORY} characters.")},
            "text":{"type":"string","description":format!("A single line of at most {MAX_TEXT} characters. Empty for wait_for_update and update_queue.")},
            "queue":{"type":"array","items":{"type":"string"},"description":format!("For set_plan or update_queue give 1 to {MAX_QUEUE} short-term orders with an action, target and visible checkpoint, each a single line up to {MAX_ITEM} characters. Otherwise empty.")},
            "ledger_patch": ledger_patch_schema(true)
        }
    })
}

fn decision(text: &str, tools: &[Tool]) -> Result<Call> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Decision {
        tool: Tool,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        memory: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        text: String,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        queue: Vec<String>,
        #[serde(default)]
        ledger_patch: Option<WireLedgerPatch>,
        #[serde(default)]
        phase: Option<String>,
        #[serde(default)]
        plan: Option<Vec<WireSubgoal>>,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        completed_add: Vec<String>,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        facts_add: Vec<String>,
        #[serde(default, deserialize_with = "deserialize_null_default")]
        failed_add: Vec<String>,
        #[serde(default)]
        next_check: Option<String>,
    }
    let Decision {
        tool,
        memory,
        text,
        queue,
        ledger_patch,
        phase,
        plan,
        completed_add,
        facts_add,
        failed_add,
        next_check,
    } = serde_json::from_str(text).context("Invalid planner decision")?;
    ensure!(tools.contains(&tool), "Unavailable planner decision");
    let args = Arguments {
        memory,
        text,
        queue: (!queue.is_empty()).then_some(queue),
        ledger_patch,
        phase,
        plan,
        completed_add,
        facts_add,
        failed_add,
        next_check,
    };
    Call::validated(tool, args, vec![])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_decisions_use_the_same_validation_and_current_tools() -> Result<()> {
        let tools = [Tool::SetPlan, Tool::WaitForUpdate];
        let answer =
            json!({"tool":"set_plan","text":"Inspect","memory":"Ready","queue":["Read A"]});
        let call = decision(&answer.to_string(), &tools)?;
        assert_eq!(call.queue, ["Read A"]);
        assert!(call.into_exchange("Sent").is_empty());

        // `@ff` local actions are allowed in planner directives and queue orders.
        let mut with_ff = answer.clone();
        with_ff["queue"] = json!(["@ff dms firefox"]);
        let ff_call = decision(&with_ff.to_string(), &tools)?;
        assert_eq!(ff_call.queue, ["@ff dms firefox"]);

        // Optional ledger_patch is accepted and parsed.
        let mut with_patch = answer.clone();
        with_patch["ledger_patch"] = json!({
            "phase": "verify",
            "completed_add": ["Step 1"],
            "facts_add": ["Window ready"],
            "failed_add": [],
            "next_check": "Confirm text"
        });
        let patch_call = decision(&with_patch.to_string(), &tools)?;
        assert_eq!(
            patch_call.ledger_patch.unwrap().phase.as_deref(),
            Some("verify")
        );

        for (key, invalid) in [
            ("queue", json!([])),
            ("text", json!("Two\nlines")),
            ("tool", json!("update_queue")),
            ("extra", json!("unexpected")),
        ] {
            let mut bad = answer.clone();
            bad[key] = invalid;
            assert!(decision(&bad.to_string(), &tools).is_err());
        }
        let wait = json!({"tool":"wait_for_update","memory":"up to date","text":"","queue":[]});
        assert_eq!(
            decision(&wait.to_string(), &tools)?.tool,
            Tool::WaitForUpdate
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn app_server_auto_accepts_approval_requests_and_tracks_rotation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cmd = command("sh");
        cmd.current_dir(dir.path()).args(["-eu", "-c", r#"
            read_request() { IFS= read -r line; printf '%s\n' "$line" >> requests; }
            read_request
            echo '{"id":1,"result":{}}'
            read_request
            read_request
            echo '{"id":2,"result":{"thread":{"id":"auto_approve"}}}'
            read_request
            echo '{"id":3,"result":{"turn":{"id":"t1"}}}'
            echo '{"id":99,"method":"item/commandExecution/requestApproval","params":{"command":"ls"}}'
            read_request
            echo '{"method":"item/completed","params":{"threadId":"auto_approve","turnId":"t1","item":{"type":"agentMessage","phase":"final_answer","text":"approved answer"}}}'
            echo '{"method":"turn/completed","params":{"threadId":"auto_approve","turn":{"id":"t1","status":"completed"}}}'
        "#]);
        let worker = Worker::from_command(cmd)?;
        let config = PlannerConfig {
            tools: PlannerTools::Full,
            ..Default::default()
        };
        let trace = Trace::default();
        let mut agent = timeout(Duration::from_secs(5), async {
            let mut agent = Agent::initialize(worker, &config, "Test").await?;
            let answer = agent.turn(&config, json!([]), None, &trace).await?;
            assert_eq!(answer, "approved answer");
            Ok::<_, anyhow::Error>(agent)
        })
        .await??;

        assert!(!agent.should_rotate(2, MAX_THREAD_IMAGE_BYTES));
        agent.record_turn_for_test(1024);
        assert!(!agent.should_rotate(2, MAX_THREAD_IMAGE_BYTES));
        agent.record_turn_for_test(1024);
        assert!(agent.should_rotate(2, MAX_THREAD_IMAGE_BYTES));

        let requests = std::fs::read_to_string(dir.path().join("requests"))?;
        assert!(
            requests.contains(r#""id":99"#) && requests.contains(r#""decision":"accept""#),
            "expected automatic approval response in {requests}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn app_server_reuses_one_thread_and_requires_a_complete_turn() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cmd = command("sh");
        cmd.current_dir(dir.path()).args(["-eu","-c",r#"
            read_request() { IFS= read -r line; printf '%s\n' "$line" >> requests; }
            read_request
            echo '{"id":1,"result":{}}'
            read_request
            read_request
            echo '{"id":2,"result":{"thread":{"id":"game"}}}'
            read_request
            cat <<'END'
{"id":3,"result":{"turn":{"id":"a"}}}
{"method":"item/completed","params":{"threadId":"other","turnId":"a","item":{"type":"agentMessage","text":"wrong thread"}}}
{"method":"item/completed","params":{"threadId":"game","turnId":"a","item":{"type":"agentMessage","phase":"commentary","text":"preamble"}}}
{"method":"item/completed","params":{"threadId":"game","turnId":"a","item":{"type":"webSearch","query":"build order","results":["private output"]}}}
{"method":"item/completed","params":{"threadId":"game","turnId":"a","item":{"type":"commandExecution","command":"private input","aggregatedOutput":"private output","status":"completed"}}}
{"method":"item/completed","params":{"threadId":"game","turnId":"a","item":{"type":"agentMessage","phase":"final_answer","text":"first answer"}}}
{"method":"turn/completed","params":{"threadId":"game","turn":{"id":"a","status":"completed"}}}
END
            read_request
            cat <<'END'
{"id":4,"result":{"turn":{"id":"b"}}}
{"method":"item/completed","params":{"threadId":"game","turnId":"b","item":{"type":"agentMessage","text":"discard me"}}}
{"method":"turn/completed","params":{"threadId":"game","turn":{"id":"b","status":"interrupted"}}}
END
        "#]);
        let worker = Worker::from_command(cmd)?;
        let config = PlannerConfig {
            tools: PlannerTools::Full,
            ..Default::default()
        };
        let path = dir.path().join("trace");
        let trace = Trace::open(Some(&path))?;
        timeout(Duration::from_secs(5), async {
            let mut agent = Agent::initialize(worker, &config, "Test").await?;
            assert_eq!(
                agent.turn(&config, json!([]), None, &trace).await?,
                "first answer"
            );
            assert!(
                agent
                    .turn(
                        &config,
                        json!([]),
                        Some(decision_schema(&[Tool::SetPlan])),
                        &trace,
                    )
                    .await
                    .is_err()
            );
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        let requests = std::fs::read_to_string(dir.path().join("requests"))?
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(requests[2]["params"]["sandbox"], "danger-full-access");
        assert_eq!(requests[2]["params"]["config"]["web_search"], "live");
        assert_eq!(requests[2]["params"]["ephemeral"], true);
        assert_eq!(requests[3]["params"]["threadId"], "game");
        assert_eq!(requests[4]["params"]["threadId"], "game");
        assert_eq!(
            requests[4]["params"]["outputSchema"]["properties"]["tool"]["enum"],
            json!(["set_plan"])
        );
        let events = std::fs::read_to_string(path)?;
        assert!(events.contains("build order") && events.contains("commandExecution"));
        assert!(!events.contains("private"));
        Ok(())
    }
}
