//! Generic OpenAI-compatible Vision Chat Completions client for the parent planner.
//!
//! Supports dual-frame visual diffs (previous reference frame + current screen),
//! JPEG resizing to cap token cost, credential lookup via environment variables or
//! `~/.agents/models.yaml`, and dual-track response parsing (native `tool_calls`
//! with automatic JSON-in-content fallback).
use std::{
    env, fmt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use image::{ExtendedColorType, GenericImageView, codecs::jpeg::JpegEncoder, imageops::FilterType};
use reqwest::header;
use serde_json::{Value, json};

use super::codex::{
    Arguments, Call, Tool, available_tools, ledger_patch_schema, resolve_instructions,
};
use crate::config::PlannerConfig;

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_CURRENT_QUALITY: u8 = 75;
const DEFAULT_PREV_QUALITY: u8 = 65;
const MAX_PREV_IMAGE_WIDTH: u32 = 768;

/// Downscale a JPEG/PNG screenshot to at most `max_width` pixels wide and encode as JPEG.
///
/// Preserves the input bytes verbatim when already a JPEG within `max_width` so callers
/// avoid redundant recompression overhead. Never panics on invalid or empty input.
pub(crate) fn resize_planner_jpeg(jpeg: &[u8], max_width: u32, quality: u8) -> Vec<u8> {
    if jpeg.is_empty() || max_width == 0 {
        return jpeg.to_vec();
    }
    let Ok(img) = image::load_from_memory(jpeg) else {
        return jpeg.to_vec();
    };
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return jpeg.to_vec();
    }
    let is_jpeg = jpeg.starts_with(&[0xff, 0xd8]);
    if width <= max_width && is_jpeg {
        return jpeg.to_vec();
    }
    let processed = if width > max_width {
        let new_height = ((u64::from(height) * u64::from(max_width)) / u64::from(width)).max(1) as u32;
        img.resize_exact(max_width, new_height, FilterType::Triangle)
    } else {
        img
    };
    let rgb = processed.to_rgb8();
    let (out_w, out_h) = rgb.dimensions();
    let mut encoded = Vec::new();
    let quality = quality.clamp(1, 100);
    if JpegEncoder::new_with_quality(&mut encoded, quality)
        .encode(rgb.as_raw(), out_w, out_h, ExtendedColorType::Rgb8)
        .is_ok()
    {
        encoded
    } else {
        jpeg.to_vec()
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct YamlProviderEntry {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
}

impl fmt::Debug for YamlProviderEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("YamlProviderEntry")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ResolvedEndpoint {
    pub chat_completions_url: String,
    pub api_key: Option<String>,
}

impl fmt::Debug for ResolvedEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedEndpoint")
            .field("chat_completions_url", &self.chat_completions_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

fn default_models_yaml_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = env::var_os("HOME");
    home.filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".agents").join("models.yaml"))
}

fn strip_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].to_owned();
        }
        return rest.trim_end_matches('"').to_owned();
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return rest[..end].to_owned();
        }
        return rest.trim_end_matches('\'').to_owned();
    }
    // Strip inline `# comment` when preceded by whitespace.
    let without_comment = match trimmed.find(" #") {
        Some(idx) => &trimmed[..idx],
        None => trimmed,
    };
    without_comment.trim().to_owned()
}

fn expand_env_placeholder(value: String) -> Option<String> {
    if let Some(inner) = value.strip_prefix("${").and_then(|v| v.strip_suffix('}')) {
        return env::var(inner.trim())
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
    }
    (!value.is_empty()).then_some(value)
}

/// Lightweight line-level reader for `~/.agents/models.yaml` (`providers.<name>`).
/// Extracts `openai_url` (or `base_url`) and `api_key` without external YAML deps.
pub(super) fn read_models_yaml_provider(
    path: &Path,
    provider_name: &str,
) -> Result<YamlProviderEntry> {
    let target = provider_name.trim();
    ensure!(!target.is_empty(), "Empty models_yaml_provider name");
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Reading models.yaml at {}", path.display()))?;
    parse_models_yaml_provider(&content, target)
}

pub(super) fn parse_models_yaml_provider(
    content: &str,
    provider_name: &str,
) -> Result<YamlProviderEntry> {
    let target = provider_name.trim();
    let mut in_providers = false;
    let mut top_provider_indent: Option<usize> = None;
    let mut provider_indent: Option<usize> = None;
    let mut child_indent: Option<usize> = None;
    let mut openai_url: Option<String> = None;
    let mut base_url: Option<String> = None;
    let mut api_key: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start_matches(' ').len();

        if !in_providers {
            if indent == 0 && (trimmed == "providers:" || trimmed.starts_with("providers: ")) {
                in_providers = true;
            }
            continue;
        }

        if indent == 0 {
            break;
        }

        if let Some(p_indent) = provider_indent {
            if indent <= p_indent {
                break;
            }
            let expected = *child_indent.get_or_insert(indent);
            if indent != expected {
                // Skip deeper nested sections (such as `models:` items).
                continue;
            }
            if let Some((key, val)) = trimmed.split_once(':') {
                let key = key.trim();
                let Some(val) = expand_env_placeholder(strip_yaml_scalar(val)) else {
                    continue;
                };
                match key {
                    "openai_url" => openai_url = Some(val),
                    "base_url" => base_url = Some(val),
                    "api_key" => api_key = Some(val),
                    _ => {}
                }
            }
        } else {
            let expected_top = *top_provider_indent.get_or_insert(indent);
            if indent != expected_top {
                continue;
            }
            if let Some((key, rest)) = trimmed.split_once(':') {
                let key = strip_yaml_scalar(key);
                if key == target && (rest.trim().is_empty() || rest.trim().starts_with('#')) {
                    provider_indent = Some(indent);
                }
            }
        }
    }

    ensure!(
        provider_indent.is_some(),
        "Provider {target:?} not found in models.yaml"
    );

    Ok(YamlProviderEntry {
        base_url: openai_url.or(base_url),
        api_key,
    })
}

fn env_var_non_empty(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    env::var(trimmed)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn normalize_chat_completions_url(base: &str) -> Result<String> {
    let trimmed = base.trim().trim_end_matches('/');
    ensure!(
        !trimmed.is_empty()
            && (trimmed.starts_with("http://") || trimmed.starts_with("https://")),
        "Planner api_base must be an http:// or https:// URL"
    );
    if trimmed.ends_with("/chat/completions") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("{trimmed}/chat/completions"))
    }
}

pub(super) fn resolve_endpoint(
    config: &PlannerConfig,
    models_yaml_override: Option<&Path>,
) -> Result<ResolvedEndpoint> {
    let yaml_entry = match config
        .models_yaml_provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(provider_name) => {
            let path = models_yaml_override
                .map(Path::to_path_buf)
                .or_else(default_models_yaml_path)
                .context("Could not determine home directory for ~/.agents/models.yaml")?;
            Some(read_models_yaml_provider(&path, provider_name)?)
        }
        None => None,
    };

    let base_url = config
        .api_base
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| yaml_entry.as_ref().and_then(|e| e.base_url.clone()))
        .context("Configure planner api_base or models_yaml_provider for OpenAI-compatible mode")?;

    let api_key = config
        .api_key_env
        .as_deref()
        .and_then(env_var_non_empty)
        .or_else(|| env_var_non_empty("FREEFALL_PLANNER_API_KEY"))
        .or_else(|| yaml_entry.as_ref().and_then(|e| e.api_key.clone()))
        .or_else(|| env_var_non_empty("OPENAI_API_KEY"));

    Ok(ResolvedEndpoint {
        chat_completions_url: normalize_chat_completions_url(&base_url)?,
        api_key,
    })
}

fn compat_tool_schema(tool: Tool) -> Value {
    let mut base = tool.schema();
    // Many OpenAI-compatible gateways reject OpenAI strict-mode schemas with optional properties.
    if let Some(params) = base.get_mut("parameters").and_then(Value::as_object_mut) {
        if let Some(props) = params.get_mut("properties").and_then(Value::as_object_mut) {
            props.insert("ledger_patch".into(), ledger_patch_schema(false));
        }
        if let Some(required) = params.get_mut("required").and_then(Value::as_array_mut) {
            required.retain(|v| v.as_str() != Some("ledger_patch"));
        }
    }
    json!({
        "type": "function",
        "function": {
            "name": base["name"],
            "description": base["description"],
            "parameters": base["parameters"],
        }
    })
}

pub(super) fn system_prompt(config: &PlannerConfig) -> Result<String> {
    if let Some(mut custom) = config.resolve_system_prompt()? {
        if !config.instructions.trim().is_empty() {
            custom.push_str("\n\nUser's standing planner instructions:\n");
            custom.push_str(config.instructions.trim());
        }
        return Ok(custom);
    }
    let mut prompt = resolve_instructions(config, false)?;
    prompt.push_str(
        "\nInvoke exactly one of the provided planner tools. If tool calling is unavailable, \
         return a single raw JSON object with keys `tool`, `memory`, `text`, `queue`, and optional `ledger_patch`.",
    );
    Ok(prompt)
}

fn build_request_body(
    config: &PlannerConfig,
    context: &Value,
    tools: &[Tool],
    current_jpeg: &[u8],
    prev_jpeg: Option<&[u8]>,
    tool_choice: &str,
) -> Result<Value> {
    let max_width = config.max_image_width.max(320);
    let current_resized = resize_planner_jpeg(current_jpeg, max_width, DEFAULT_CURRENT_QUALITY);
    let current_url = format!(
        "data:image/jpeg;base64,{}",
        BASE64_STANDARD.encode(&current_resized)
    );

    let mut content = vec![json!({"type": "text", "text": context.to_string()})];
    if let Some(prev) = prev_jpeg
        && !prev.is_empty()
    {
        let prev_width = max_width.min(MAX_PREV_IMAGE_WIDTH);
        let prev_resized = resize_planner_jpeg(prev, prev_width, DEFAULT_PREV_QUALITY);
        let prev_url = format!(
            "data:image/jpeg;base64,{}",
            BASE64_STANDARD.encode(&prev_resized)
        );
        content.push(json!({
            "type": "text",
            "text": "Previous review frame (reference for visual progress):"
        }));
        content.push(json!({
            "type": "image_url",
            "image_url": {"url": prev_url, "detail": "low"}
        }));
    }
    content.push(json!({"type": "text", "text": "Current screen:"}));
    content.push(json!({
        "type": "image_url",
        "image_url": {"url": current_url, "detail": "high"}
    }));

    let tool_defs: Vec<Value> = tools.iter().copied().map(compat_tool_schema).collect();
    Ok(json!({
        "model": config.model,
        "messages": [
            {"role": "system", "content": system_prompt(config)?},
            {"role": "user", "content": content}
        ],
        "tools": tool_defs,
        "tool_choice": tool_choice,
        "parallel_tool_calls": false,
    }))
}

fn parse_tool_name(name: &str) -> Result<Tool> {
    match name.trim() {
        "set_directive" => Ok(Tool::SetDirective),
        "set_plan" => Ok(Tool::SetPlan),
        "update_queue" => Ok(Tool::UpdateQueue),
        "message_skydive" => Ok(Tool::MessageSkydive),
        "wait_for_update" | "wait" => Ok(Tool::WaitForUpdate),
        "ask_user" => Ok(Tool::AskUser),
        "finish_task" | "stop" => Ok(Tool::FinishTask),
        other => bail!("Unknown planner tool {other:?}"),
    }
}

fn extract_json_object(content: &str) -> Option<&str> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Check fenced code blocks first (```json ... ``` or ``` ... ```).
    if let Some(start) = trimmed.find("```") {
        let after_fence = &trimmed[start + 3..];
        let body_start = after_fence.find('\n').map(|i| i + 1).unwrap_or(0);
        let body = &after_fence[body_start..];
        if let Some(end) = body.find("```") {
            let block = body[..end].trim();
            if block.starts_with('{') && block.ends_with('}') {
                return Some(block);
            }
        }
    }
    // Fall back to balanced outer braces.
    let start = trimmed.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for (offset, ch) in trimmed[start..].char_indices() {
        if in_string {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&trimmed[start..start + offset + 1]);
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_message_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn parse_arguments_value(value: &Value) -> Result<Arguments> {
    match value {
        Value::String(raw) => serde_json::from_str(raw).context("Invalid planner tool arguments"),
        Value::Object(_) => {
            serde_json::from_value(value.clone()).context("Invalid planner tool arguments")
        }
        _ => bail!("Missing planner tool arguments"),
    }
}

pub(super) fn decode_chat_completion(body: &[u8], allowed_tools: &[Tool]) -> Result<Call> {
    let root: Value = serde_json::from_slice(body).context("Invalid OpenAI-compatible response")?;
    let message = root
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .context("Missing choices[0].message in planner response")?;

    // Track 1: standard OpenAI function calling (`tool_calls`).
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array)
        && let Some(first) = calls.first()
    {
        let function = first
            .get("function")
            .context("Missing function payload in tool_calls[0]")?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .context("Missing function name in tool_calls[0]")?;
        let tool = parse_tool_name(name)?;
        ensure!(
            allowed_tools.contains(&tool),
            "Unavailable planner tool {name:?}"
        );
        let args = parse_arguments_value(&function["arguments"])?;
        return Call::validated(tool, args, vec![]);
    }

    // Track 2: JSON fallback from `message.content`.
    let text = extract_message_text(message);
    let json_slice =
        extract_json_object(&text).context("Planner returned neither tool_calls nor a JSON object")?;
    let mut obj: Value =
        serde_json::from_str(json_slice).context("Invalid JSON fallback in planner content")?;
    let map = obj
        .as_object_mut()
        .context("Planner JSON fallback must be an object")?;

    let tool_name = map
        .remove("tool")
        .or_else(|| map.remove("action"))
        .or_else(|| map.remove("name"))
        .and_then(|v| v.as_str().map(ToOwned::to_owned))
        .context("Planner JSON fallback missing `tool` field")?;
    let tool = parse_tool_name(&tool_name)?;
    ensure!(
        allowed_tools.contains(&tool),
        "Unavailable planner tool {tool_name:?}"
    );

    // Support both flat `{"tool": ..., "memory": ..., "text": ...}` and nested `{"tool": ..., "arguments": {...}}`.
    let args_val = if let Some(nested) = map.remove("arguments") {
        nested
    } else {
        // Normalize empty queue array for tools that do not take a queue.
        if !tool.has_queue()
            && map
                .get("queue")
                .is_some_and(|q| q.is_null() || q.as_array().is_some_and(Vec::is_empty))
        {
            map.remove("queue");
        }
        if !map.contains_key("memory") {
            map.insert("memory".into(), Value::String(String::new()));
        }
        Value::Object(std::mem::take(map))
    };
    let args = parse_arguments_value(&args_val)?;
    Call::validated(tool, args, vec![])
}

#[derive(Default)]
pub(super) struct OpenAiCompat {
    client: reqwest::Client,
    #[cfg(test)]
    pub(super) models_yaml_override: Option<PathBuf>,
}

impl OpenAiCompat {
    pub(super) fn new() -> Self {
        let client = reqwest::Client::builder()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            #[cfg(test)]
            models_yaml_override: None,
        }
    }

    pub(super) async fn review(
        &self,
        config: &PlannerConfig,
        context: &Value,
        current_jpeg: &[u8],
        prev_jpeg: Option<&[u8]>,
    ) -> Result<Call> {
        #[cfg(test)]
        let yaml_override = self.models_yaml_override.as_deref();
        #[cfg(not(test))]
        let yaml_override: Option<&Path> = None;

        let endpoint = resolve_endpoint(config, yaml_override)?;
        if let Some(key) = endpoint.api_key.as_deref() {
            crate::auth::register_redaction_secret(key);
        }
        let tools = available_tools(config, context);

        let req_required =
            build_request_body(config, context, &tools, current_jpeg, prev_jpeg, "required")?;
        let (status, body) = self.send_once(&endpoint, &req_required).await?;

        // Some OpenAI-compatible gateways reject `tool_choice: "required"` with HTTP 400/422;
        // automatically retry once with `tool_choice: "auto"`.
        let (status, body) = if matches!(status.as_u16(), 400 | 422) {
            let preview = String::from_utf8_lossy(&body).to_ascii_lowercase();
            if preview.contains("tool_choice") || preview.contains("required") {
                crate::log_file::record(
                    "PLANNER",
                    &format!("OpenAI-compat HTTP {status} rejected tool_choice=required; retrying with auto"),
                );
                let req_auto =
                    build_request_body(config, context, &tools, current_jpeg, prev_jpeg, "auto")?;
                self.send_once(&endpoint, &req_auto).await?
            } else {
                (status, body)
            }
        } else {
            (status, body)
        };

        crate::log_file::record(
            "PLANNER",
            &format!(
                "OpenAI-compat HTTP status={} model={} bytes={}",
                status,
                config.model,
                body.len()
            ),
        );

        if !status.is_success() {
            let snippet = String::from_utf8_lossy(&body);
            let sanitized = match &endpoint.api_key {
                Some(key) if !key.is_empty() => snippet.replace(key, "<redacted>"),
                _ => snippet.into_owned(),
            };
            let short: String = sanitized.chars().take(240).collect();
            return Err(anyhow!(
                "OpenAI-compatible planner returned HTTP {status}: {short}"
            ));
        }

        decode_chat_completion(&body, &tools)
    }

    async fn send_once(
        &self,
        endpoint: &ResolvedEndpoint,
        payload: &Value,
    ) -> Result<(reqwest::StatusCode, Vec<u8>)> {
        let mut req = self
            .client
            .post(&endpoint.chat_completions_url)
            .header(header::CONTENT_TYPE, "application/json")
            .json(payload);
        if let Some(key) = &endpoint.api_key {
            req = req.bearer_auth(key);
        }
        let mut response = req.send().await.context("OpenAI-compatible planner request failed")?;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .context("Reading OpenAI-compatible planner response")?
        {
            ensure!(
                body.len() + chunk.len() <= MAX_RESPONSE_BYTES,
                "OpenAI-compatible planner response too large"
            );
            body.extend_from_slice(&chunk);
        }
        Ok((status, body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PlannerMode, PlannerProvider, PlannerTools};
    use axum::{Json, Router, routing::post};
    use image::{ImageBuffer, Rgb};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    fn make_jpeg(width: u32, height: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
        let img = ImageBuffer::from_pixel(width, height, Rgb([r, g, b]));
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, 80)
            .encode(img.as_raw(), width, height, ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    fn decode_data_url_dimensions(url: &str) -> (u32, u32) {
        let b64 = url
            .strip_prefix("data:image/jpeg;base64,")
            .expect("expected JPEG data URL");
        let bytes = BASE64_STANDARD.decode(b64).expect("valid base64");
        let img = image::load_from_memory(&bytes).expect("valid JPEG");
        img.dimensions()
    }

    #[test]
    fn resize_planner_jpeg_scales_large_frame_and_handles_corrupt_input() {
        let big = make_jpeg(2560, 1440, 20, 80, 160);
        let resized = resize_planner_jpeg(&big, 1280, 75);
        let img = image::load_from_memory(&resized).expect("resized JPEG decodes");
        assert_eq!(img.dimensions(), (1280, 720));

        let small = make_jpeg(640, 360, 10, 20, 30);
        assert_eq!(resize_planner_jpeg(&small, 1280, 75), small);

        let garbage = b"not a valid image";
        assert_eq!(resize_planner_jpeg(garbage, 1280, 75), garbage);
    }

    #[test]
    fn models_yaml_parser_extracts_provider_and_redacts_debug() -> Result<()> {
        let sample = r#"
providers:
  stabilizer-proart:
    name: Stabilizer
    api_key: "sk-secret-test-key"
    openai_url: http://127.0.0.1:18766/v1 # inline comment
    models:
      - id: gpt-6.3-astra
  custom-gw:
    base_url: 'https://example.invalid/v1'
    api_key: sk-other-secret
"#;
        let entry = parse_models_yaml_provider(sample, "stabilizer-proart")?;
        assert_eq!(entry.base_url.as_deref(), Some("http://127.0.0.1:18766/v1"));
        assert_eq!(entry.api_key.as_deref(), Some("sk-secret-test-key"));
        assert!(!format!("{entry:?}").contains("sk-secret-test-key"));

        let other = parse_models_yaml_provider(sample, "custom-gw")?;
        assert_eq!(other.base_url.as_deref(), Some("https://example.invalid/v1"));
        assert_eq!(other.api_key.as_deref(), Some("sk-other-secret"));
        Ok(())
    }

    #[tokio::test]
    async fn mock_server_resizes_2560x1440_sends_dual_frames_and_parses_tool_calls() -> Result<()> {
        let captured: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(req): Json<Value>| {
                let captured = Arc::clone(&captured_clone);
                async move {
                    captured.lock().unwrap().push(req);
                    Json(json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "set_plan",
                                        "arguments": json!({
                                            "memory": "Opened launcher",
                                            "text": "Open Firefox and navigate to dashboard",
                                            "queue": ["Press Super to open DMS", "Type firefox and press Enter"],
                                            "ledger_patch": {
                                                "phase": "launch_browser",
                                                "completed_add": ["Desktop verified"],
                                                "facts_add": ["DMS launcher active"],
                                                "failed_add": [],
                                                "next_check": "Firefox window visible"
                                            }
                                        }).to_string()
                                    }
                                }]
                            }
                        }]
                    }))
                }
            }),
        );

        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        tokio::spawn(axum::serve(listener, app).into_future());

        let config = PlannerConfig {
            enabled: true,
            mode: PlannerMode::Continuous,
            tools: PlannerTools::Limited,
            provider: PlannerProvider::OpenAiCompat,
            model: "test-vision-model".into(),
            api_base: Some(format!("http://{addr}/v1")),
            max_image_width: 1280,
            ..Default::default()
        };
        let context = json!({
            "task": { "goal": "Open Firefox", "directive": null }
        });
        let current = make_jpeg(2560, 1440, 40, 120, 200);
        let previous = make_jpeg(1920, 1080, 10, 10, 10);

        let client = OpenAiCompat {
            client: reqwest::Client::builder().no_proxy().build()?,
            models_yaml_override: None,
        };
        let call = client
            .review(&config, &context, &current, Some(&previous))
            .await?;

        assert_eq!(call.tool, Tool::SetPlan);
        assert_eq!(call.text, "Open Firefox and navigate to dashboard");
        assert_eq!(call.queue.len(), 2);
        let patch = call.ledger_patch.expect("ledger_patch parsed");
        assert_eq!(patch.phase.as_deref(), Some("launch_browser"));
        assert_eq!(patch.completed_add, vec!["Desktop verified"]);
        assert_eq!(patch.facts_add, vec!["DMS launcher active"]);
        assert_eq!(patch.next_check.as_deref(), Some("Firefox window visible"));

        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["tool_choice"], "required");
        let user_content = reqs[0]["messages"][1]["content"].as_array().unwrap();
        let image_urls: Vec<&str> = user_content
            .iter()
            .filter_map(|part| part.get("image_url")?.get("url")?.as_str())
            .collect();
        assert_eq!(image_urls.len(), 2, "expected previous + current frames");
        let (prev_w, _) = decode_data_url_dimensions(image_urls[0]);
        let (curr_w, curr_h) = decode_data_url_dimensions(image_urls[1]);
        assert!(prev_w <= 768, "prev frame width {prev_w} > 768");
        assert!(curr_w <= 1280, "current frame width {curr_w} > 1280");
        assert_eq!((curr_w, curr_h), (1280, 720));
        Ok(())
    }

    #[tokio::test]
    async fn mock_server_falls_back_to_json_in_message_content() -> Result<()> {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                Json(json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": "Here is the next step:\n```json\n{\"tool\":\"set_plan\",\"memory\":\"Fallback ok\",\"text\":\"Use @ff launch firefox\",\"queue\":[\"@ff dms firefox\"],\"ledger_patch\":{\"phase\":\"fallback_phase\",\"facts_add\":[\"JSON fallback works\"]}}\n```"
                        }
                    }]
                }))
            }),
        );

        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        tokio::spawn(axum::serve(listener, app).into_future());

        let config = PlannerConfig {
            enabled: true,
            mode: PlannerMode::Continuous,
            tools: PlannerTools::Limited,
            provider: PlannerProvider::OpenAiCompat,
            model: "fallback-model".into(),
            api_base: Some(format!("http://{addr}/v1")),
            ..Default::default()
        };
        let context = json!({
            "task": { "goal": "Launch Firefox", "directive": null }
        });
        let frame = make_jpeg(800, 600, 50, 50, 50);

        let client = OpenAiCompat {
            client: reqwest::Client::builder().no_proxy().build()?,
            models_yaml_override: None,
        };
        let call = client.review(&config, &context, &frame, None).await?;

        assert_eq!(call.tool, Tool::SetPlan);
        assert_eq!(call.memory, "Fallback ok");
        assert_eq!(call.text, "Use @ff launch firefox");
        assert_eq!(call.queue, vec!["@ff dms firefox"]);
        let patch = call.ledger_patch.expect("ledger_patch parsed from JSON fallback");
        assert_eq!(patch.phase.as_deref(), Some("fallback_phase"));
        assert_eq!(patch.facts_add, vec!["JSON fallback works"]);
        Ok(())
    }

    #[test]
    fn openai_compat_normalizes_null_text_memory_and_empty_queue_on_wait() -> Result<()> {
        let allowed = [Tool::SetPlan, Tool::WaitForUpdate, Tool::FinishTask];

        // Track 1: standard `tool_calls` with null text/memory and empty queue: [].
        let tool_call_body = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_wait_1",
                        "type": "function",
                        "function": {
                            "name": "wait_for_update",
                            "arguments": r#"{"text": null, "memory": null, "queue": []}"#
                        }
                    }]
                }
            }]
        });
        let call = decode_chat_completion(tool_call_body.to_string().as_bytes(), &allowed)?;
        assert_eq!(call.tool, Tool::WaitForUpdate);
        assert!(call.text.is_empty());
        assert!(call.memory.is_empty());
        assert!(call.queue.is_empty());

        // Track 2: JSON fallback in message.content with null text/memory and empty queue: [].
        let fallback_body = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": r#"{"tool": "wait_for_update", "text": null, "memory": null, "queue": []}"#
                }
            }]
        });
        let fallback_call = decode_chat_completion(fallback_body.to_string().as_bytes(), &allowed)?;
        assert_eq!(fallback_call.tool, Tool::WaitForUpdate);
        assert!(fallback_call.text.is_empty());
        assert!(fallback_call.memory.is_empty());
        assert!(fallback_call.queue.is_empty());
        Ok(())
    }

    #[test]
    fn models_yaml_ignores_nested_same_name_key_and_unset_env_placeholder() -> Result<()> {
        let sample = r#"
providers:
  outer-provider:
    openai_url: http://127.0.0.1:1111/v1
    nested:
      target-provider:
        openai_url: http://127.0.0.1:9999/v1
        api_key: wrong-key
  target-provider:
    openai_url: ${FREEFALL_DEFINITELY_UNSET_URL_VAR}
    base_url: http://127.0.0.1:2222/v1
    api_key: ${FREEFALL_DEFINITELY_UNSET_API_KEY_VAR}
"#;
        let entry = parse_models_yaml_provider(sample, "target-provider")?;
        assert_eq!(entry.base_url.as_deref(), Some("http://127.0.0.1:2222/v1"));
        assert_eq!(entry.api_key, None);
        Ok(())
    }
}
