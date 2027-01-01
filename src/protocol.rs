//! Signaling and data-channel messages. Only this process reads account credentials.
use std::env;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::{self, Credentials};
use crate::backend::{
    Capture,
    capture::{Compositor, Monitor},
};
use crate::config::PlannerMode;
#[cfg(not(windows))]
use crate::options::ydotool_socket;
use crate::options::{McpRunMode, Mode, Options, chrome, executable};
use crate::platform;

#[derive(Clone, Copy, Debug)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    pub ink: bool,
}

fn niri_displays(active: &str, mut names: Vec<String>) -> Result<String> {
    let count = names.len();
    let captured = names
        .iter_mut()
        .find(|name| *name == active)
        .context("Captured Niri output is no longer enabled")?;
    if count == 1 {
        return Ok(String::new());
    }
    captured.push_str(" (active)");
    Ok(format!("\nDisplays: {}.", names.join(", ")))
}

#[cfg(not(windows))]
fn detect_dms_active() -> bool {
    if executable("dms").is_none() {
        return false;
    }
    let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
        return false;
    };
    let dir = Path::new(&runtime_dir);
    if dir.join("dms.path").exists() {
        return true;
    }
    std::fs::read_dir(dir).ok().is_some_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("dms-") && name.ends_with(".sock"))
        })
    })
}

#[cfg(windows)]
fn detect_dms_active() -> bool {
    false
}

#[cfg(not(windows))]
fn friendly_desktop_app(desktop_id: &str) -> String {
    let stem = desktop_id
        .trim()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .strip_suffix(".desktop")
        .unwrap_or_else(|| desktop_id.trim());
    match stem.to_ascii_lowercase().as_str() {
        "google-chrome" | "google-chrome-stable" => "Google Chrome".into(),
        "chromium" | "chromium-browser" => "Chromium".into(),
        "zen" | "zen-browser" | "app.zen_browser.zen" => "Zen Browser".into(),
        "firefox" | "org.mozilla.firefox" => "Firefox".into(),
        "brave-browser" => "Brave".into(),
        "org.gnome.nautilus" | "nautilus" => "Nautilus".into(),
        "thunar" => "Thunar".into(),
        "org.kde.dolphin" | "dolphin" => "Dolphin".into(),
        "com.mitchellh.ghostty" | "ghostty" => "Ghostty".into(),
        "kitty" => "Kitty".into(),
        "alacritty" => "Alacritty".into(),
        "org.wezfurlong.wezterm" | "wezterm" => "WezTerm".into(),
        "foot" => "Foot".into(),
        "code" | "visual-studio-code" | "com.microsoft.vscode" => "VS Code".into(),
        "cursor" => "Cursor".into(),
        "dev.zed.zed" | "zed" => "Zed".into(),
        "wechat" | "com.tencent.wechat" => "WeChat".into(),
        "bytedance-feishu" | "feishu" => "Feishu".into(),
        "com.alibabainc.dingtalk" | "dingtalk" => "DingTalk".into(),
        "org.telegram.desktop" | "telegramdesktop" => "Telegram".into(),
        "obsidian" => "Obsidian".into(),
        _ => stem.rsplit('.').next().unwrap_or(stem).to_owned(),
    }
}

#[cfg(not(windows))]
fn desktop_apps_summary() -> String {
    let Some(home) = env::var_os("HOME").filter(|v| !v.is_empty()) else {
        return String::new();
    };
    let home_dir = Path::new(&home);
    let config_dir = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir.join(".config"));
    let mimeapps_path = config_dir.join("mimeapps.list");
    let user_apps_dir = home_dir.join(".local/share/applications");

    let mut default_browser: Option<String> = None;
    let mut default_files: Option<String> = None;
    let mut default_editor: Option<String> = None;
    let has_mimeapps = if let Ok(raw) = std::fs::read_to_string(&mimeapps_path) {
        let mut in_defaults = false;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                in_defaults = trimmed == "[Default Applications]";
                continue;
            }
            if !in_defaults || trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((mime, handler)) = trimmed.split_once('=') else {
                continue;
            };
            let app = friendly_desktop_app(handler);
            if app.is_empty() {
                continue;
            }
            match mime.trim() {
                "x-scheme-handler/https" | "x-scheme-handler/http" | "text/html"
                    if default_browser.is_none() =>
                {
                    default_browser = Some(app);
                }
                "inode/directory" if default_files.is_none() => {
                    default_files = Some(app);
                }
                "text/plain" if default_editor.is_none() => {
                    default_editor = Some(app);
                }
                _ => {}
            }
        }
        true
    } else {
        false
    };

    let has_user_apps = user_apps_dir.is_dir();
    if !has_mimeapps && !has_user_apps {
        return String::new();
    }

    let mut installed = Vec::new();
    let user_flatpak_apps_dir = home_dir.join(".local/share/flatpak/exports/share/applications");
    let app_dirs = [
        user_apps_dir.as_path(),
        user_flatpak_apps_dir.as_path(),
        Path::new("/var/lib/flatpak/exports/share/applications"),
        Path::new("/usr/share/applications"),
        Path::new("/usr/local/share/applications"),
    ];
    let known: &[(&[&str], &str)] = &[
        (&["com.mitchellh.ghostty.desktop", "ghostty.desktop"], "Ghostty"),
        (&["kitty.desktop"], "Kitty"),
        (&["alacritty.desktop"], "Alacritty"),
        (&["org.wezfurlong.wezterm.desktop", "wezterm.desktop"], "WezTerm"),
        (&["google-chrome.desktop"], "Google Chrome"),
        (&["zen.desktop", "app.zen_browser.zen.desktop"], "Zen Browser"),
        (&["firefox.desktop", "org.mozilla.firefox.desktop"], "Firefox"),
        (&["org.gnome.Nautilus.desktop", "nautilus.desktop"], "Nautilus"),
        (&["code.desktop", "com.microsoft.VSCode.desktop"], "VS Code"),
        (&["cursor.desktop"], "Cursor"),
        (&["dev.zed.Zed.desktop", "zed.desktop"], "Zed"),
        (&["wechat.desktop", "com.tencent.wechat.desktop"], "WeChat"),
        (
            &[
                "cn.feishu.Feishu.desktop",
                "bytedance-feishu.desktop",
                "feishu.desktop",
            ],
            "Feishu",
        ),
        (&["com.alibabainc.dingtalk.desktop", "dingtalk.desktop"], "DingTalk"),
        (&["obsidian.desktop"], "Obsidian"),
    ];
    for (files, label) in known {
        if files
            .iter()
            .any(|file| app_dirs.iter().any(|dir| dir.join(file).is_file()))
        {
            installed.push(*label);
        }
    }

    let has_cyime = user_apps_dir.join("cyime-settings.desktop").is_file()
        || home_dir
            .join(".local/share/ibus/component/cyime.xml")
            .is_file()
        || home_dir
            .join(".local/share/ibus/component/cyime-linux.xml")
            .is_file();
    let im = ["GTK_IM_MODULE", "QT_IM_MODULE", "XMODIFIERS"]
        .into_iter()
        .find_map(|key| env::var(key).ok())
        .map(|val| val.trim().to_ascii_lowercase())
        .and_then(|val| {
            if val.contains("fcitx") {
                Some("fcitx")
            } else if val.contains("ibus") {
                if has_cyime {
                    Some("ibus (CyIME)")
                } else {
                    Some("ibus")
                }
            } else {
                None
            }
        });

    let mut lines = Vec::new();
    let mut defaults = Vec::new();
    if let Some(browser) = default_browser {
        defaults.push(format!("browser={browser}"));
    }
    if let Some(files) = default_files {
        defaults.push(format!("files={files}"));
    }
    if let Some(editor) = default_editor {
        defaults.push(format!("editor={editor}"));
    }
    if !defaults.is_empty() {
        lines.push(format!("Default desktop apps: {}.", defaults.join(", ")));
    }
    if !installed.is_empty() {
        lines.push(format!("Common installed apps: {}.", installed.join(", ")));
    }
    if let Some(im) = im {
        lines.push(format!(
            "Input method: {im} (prefer English/ASCII in app launchers and shortcuts)."
        ));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("\n{}", lines.join("\n"))
    }
}

#[cfg(windows)]
fn desktop_apps_summary() -> String {
    String::new()
}

impl Screen {
    pub async fn prepare_session(self, opts: &Options, capture: &Capture) -> Result<Value> {
        let bindings = crate::backend::bindings::discover(opts)
            .await
            .unwrap_or_else(|e| {
                eprintln!("[BINDINGS] Could not read compositor shortcuts: {e:#}");
                String::new()
            });
        let displays = if let Some(active) = capture.niri_output()? {
            let data = crate::process::run("niri", &["msg", "-j", "outputs"]).await?;
            Some(niri_displays(&active, Monitor::niri_names(&data)?)?)
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let x11_replies = opts.replies.is_some() || (opts.bar && capture.is_x11());
        #[cfg(not(target_os = "linux"))]
        let x11_replies = false;
        let custom_prompt = opts.resolve_system_prompt()?;
        let is_raw = custom_prompt.is_some() && opts.system_prompt_raw();
        let mut session = self.session_with_bindings_and_prompt(
            opts,
            &bindings,
            displays.as_deref(),
            x11_replies,
            custom_prompt.as_deref(),
        );
        if !is_raw
            && let Some(layout) = capture.layout()
            && let Some(context) = session["context"].as_str()
        {
            session["context"] = Value::String(format!("{context}{layout}"));
        }
        Ok(session)
    }

    pub fn session(self, opts: &Options) -> Value {
        #[cfg(target_os = "linux")]
        let x11_replies = opts.replies.is_some();
        #[cfg(not(target_os = "linux"))]
        let x11_replies = false;
        self.session_with_bindings(opts, "", None, x11_replies)
    }

    fn session_with_bindings(
        self,
        opts: &Options,
        bindings: &str,
        niri: Option<&str>,
        x11_replies: bool,
    ) -> Value {
        let custom_prompt = opts.resolve_system_prompt().unwrap_or_default();
        self.session_with_bindings_and_prompt(
            opts,
            bindings,
            niri,
            x11_replies,
            custom_prompt.as_deref(),
        )
    }

    fn session_with_bindings_and_prompt(
        self,
        opts: &Options,
        bindings: &str,
        niri: Option<&str>,
        x11_replies: bool,
        custom_prompt: Option<&str>,
    ) -> Value {
        let directed = opts.planner_enabled();
        let mut computer = json!({
            "platform": platform::profile(opts.mode),
            "command_extensions": ["confirm", "hangup"],
            "reasoning_effort": opts.reasoning_effort(),
            "timing": {"sleep_mode":"relative","client_monotonic":true,"client_action_freshness":true},
        });
        if let Some(keyboard) = platform::extra_keys(opts.mode) {
            computer["keyboard"] = keyboard;
        }
        if self.ink {
            computer["drawing"] = json!({"supported":["ink","annotations.clear"]});
        } else if directed || opts.mcp_mode().is_some() {
            computer["drawing"] = json!({"supported":["ink"]});
        }

        let context = if let Some(custom) = custom_prompt {
            let mut context = custom.to_owned();
            if opts.system_prompt_raw() {
                if let Some(extra) = opts.context().map(str::trim).filter(|s| !s.is_empty()) {
                    context.push('\n');
                    context.push_str(extra);
                }
            } else {
                let is_niri = niri.is_some();
                if let Some(displays) = niri {
                    context.push_str(displays);
                }
                if let Some(extra) = opts.context().map(str::trim).filter(|s| !s.is_empty()) {
                    context.push('\n');
                    context.push_str(extra);
                }
                if !directed && let Some(notes) = opts.session_context() {
                    context.push_str("\n\nSession notes:\n");
                    context.push_str(notes);
                }
                if opts.mode == Mode::Linux && opts.share_hyprland_bindings() && !bindings.is_empty()
                {
                    if is_niri {
                        context.push_str("\nNiri shortcuts for this computer. Prefer a matching shortcut over launching an app or using menus. Hold cmd for Super, option for Alt, and any other listed modifiers, press the lowercase key once, then release.\n");
                    } else {
                        context.push_str("\nHyprland shortcuts for this computer. Prefer a matching shortcut over launching an app or using menus. Hold cmd for Super, option for Alt, and any other listed modifiers, press the lowercase key once, then release. Use these labels only as a reference.\n");
                    }
                    context.push_str(bindings);
                }
                if opts.mode == Mode::Linux {
                    let apps = desktop_apps_summary();
                    if !apps.is_empty() {
                        context.push_str(&apps);
                    }
                }
                if opts.has_local_actions() {
                    opts.actions.describe(&mut context);
                }
            }
            context
        } else {
            let is_niri = niri.is_some();
            let has_niri_shortcuts = is_niri
                && opts.mode == Mode::Linux
                && opts.share_hyprland_bindings()
                && !bindings.is_empty();
            let dms_active = opts.mode == Mode::Linux && detect_dms_active();
            let device = platform::instructions_with_capabilities(
                opts.mode,
                is_niri,
                has_niri_shortcuts,
                dms_active,
            );
            let (w, h) = (self.width, self.height);
            let mut context = format!(
                "You are controlling a {w}x{h} {device} Click coordinates are in image pixels (0..{w}, 0..{h}). When the task is complete, wait for further instructions. Use hangup only when asked to end the session."
            );
            if directed {
                let continuous = opts.planner_config().mode == PlannerMode::Continuous;
                let voice_standby = !opts.planner_text_only();
                if voice_standby {
                    context.push_str(" You are the real-time operator for a parent planner. \
                        When a '[Planner] Directive:' is active, follow that directive and each new directive replaces the previous one. \
                        Choose individual actions using the current screen. \
                        A '[Planner] Message:' can clarify, answer or ask a question without changing the objective. \
                        On '[Planner] Hold', stop and release all inputs. \
                        When no '[Planner] Directive:' is active, you may act directly on spoken user instructions over audio.");
                } else {
                    context.push_str(" You are the real-time operator for a parent planner. \
                        Wait for a typed '[Planner] Directive:' before acting. Each directive replaces the previous one. \
                        Work only within that objective. Choose individual actions using the current screen. \
                        A '[Planner] Message:' can clarify, answer or ask a question without changing the objective. \
                        On '[Planner] Hold', stop and release all inputs. Audio cannot assign a new task.");
                }
                if continuous {
                    context.push_str(" The parent manages strategy and may give you several short-term orders at once. \
                        The directive sets your role and limits. The queue tells you what to do now. \
                        Handle selection, positioning and timing efficiently. Move to the next feasible item immediately. \
                        During waits do other queued work. If a prerequisite is pending, check again shortly. \
                        When the same standing orders arrive with a new queue, replace the remaining priorities. \
                        Finish any current gesture, check the live screen and skip completed items. \
                        If an order stops making sense, report what changed and continue other feasible orders. \
                        Leave changes of plan to the parent. When the queue is exhausted, report once and wait for orders. \
                        Stop when the task is complete. \
                        Send reports about significant changes, blockers, questions or completion");
                } else {
                    context.push_str(" Report milestones, completion, blockers and questions");
                }
                context.push_str(
                    " to the parent with the prefix [To Planner] in a short status label or text1 ink reply (delivered to the parent without drawing on screen). Never type reports into an app.",
                );
                if !continuous {
                    context.push_str(" If blocked, wait for the parent's answer. When finished, wait for a new directive.");
                }
            } else {
                context.push_str(
                    " Periodic '[Task Anchor]' and '[Session Refreshed]' messages restate the active goal and recent progress; follow them and continue from the live screen.",
                );
            }
            if let Some(displays) = niri {
                context.push_str(displays);
            }
            if let Some(extra) = opts.context().map(str::trim).filter(|s| !s.is_empty()) {
                context.push('\n');
                context.push_str(extra);
            }
            if !directed && let Some(notes) = opts.session_context() {
                context.push_str("\n\nSession notes:\n");
                context.push_str(notes);
            }
            if opts.mode == Mode::Linux && opts.share_hyprland_bindings() && !bindings.is_empty() {
                if is_niri {
                    context.push_str("\nNiri shortcuts for this computer. Prefer a matching shortcut over launching an app or using menus. Hold cmd for Super, option for Alt, and any other listed modifiers, press the lowercase key once, then release.\n");
                } else {
                    context.push_str("\nHyprland shortcuts for this computer. Prefer a matching shortcut over launching an app or using menus. Hold cmd for Super, option for Alt, and any other listed modifiers, press the lowercase key once, then release. Use these labels only as a reference.\n");
                }
                context.push_str(bindings);
            }
            if opts.mode == Mode::Linux {
                let apps = desktop_apps_summary();
                if !apps.is_empty() {
                    context.push_str(&apps);
                }
            }
            if self.ink {
                let text_only = opts.ios_text_only();
                let planner_text_only = directed && opts.planner_text_only();
                if directed && text_only && opts.planner_text_only() {
                    context.push_str(" The only drawing tool is text1. Use it for [To Planner] reports, which go to the parent. Any position works. Do not use pens or the eraser.");
                } else if directed && text_only {
                    context.push_str(" The only drawing tool is text1. Use text1 directly for replies to the user (which go to a panel beside the phone), and start text1 with [To Planner] only when reporting progress or blockers to the parent (delivered without showing on screen). Any position works. Do not use pens or the eraser.");
                } else if directed && !opts.planner_text_only() {
                    context.push_str(" Enabled drawing tools: pen, pen2, pen3, pen4, pen5, pen6, pen7, text1, eraser. Use pen for outlines and boxes. For content meant for the user, draw it directly on screen with text1 (no prefix). Start text1 with [To Planner] only when reporting progress or blockers to the parent planner (messages prefixed with [To Planner] are delivered to the parent without drawing on screen).");
                } else if directed {
                    context.push_str(" Enabled drawing tools: pen, pen2, pen3, pen4, pen5, pen6, pen7, text1, eraser. Use pen for outlines and boxes, and text1 for [To Planner] reports (delivered to the parent without drawing on screen).");
                } else if text_only {
                    context.push_str(" The only drawing tool is text1. Its text goes to a panel beside the phone and never appears in the video, so any position works. Do not use pens or the eraser.");
                } else {
                    context.push_str(" Enabled drawing tools: pen, pen2, pen3, pen4, pen5, pen6, pen7, text1, eraser. Use pen for outlines and boxes, and text1 for visible labels.");
                }
                if opts.mode == Mode::Ios && !text_only {
                    context.push_str(" The user sees drawings over a live view of the phone on their computer, not on the phone itself.");
                } else if opts.mode == Mode::Webos {
                    if !planner_text_only && opts.webos_toasts_enabled() {
                        context.push_str(" The user sees drawings over a live view of the TV on their computer, and brief text1 replies also appear as on-screen toast notifications on the TV.");
                    } else {
                        context.push_str(" The user sees drawings over a live view of the TV on their computer, not on the TV itself.");
                    }
                }
                if x11_replies {
                    context.push_str(" For diagram labels and callouts, start the text1 text with '@label ' and supply a point at the target. Draw each box as a closed pen stroke first, then place its short label inside. Omit the prefix for ordinary floating replies.");
                }
                let toasts = opts.mode == Mode::Webos && opts.webos_toasts_enabled();
                if !planner_text_only && !text_only && !toasts {
                    context.push_str(r" Write formulas in text1 as LaTeX between \( and \), such as \(\frac{a}{b}\). They are drawn as equations. Do not type LaTeX into an app unless asked.");
                }
                if !planner_text_only && text_only {
                    context.push_str(" Answer spoken or typed questions with a brief text1 ink reply.");
                } else if !planner_text_only {
                    context.push_str(" Answer spoken or typed questions on screen with a brief, readable text1 ink reply. Leave room for the reply and keep it visible until the next request.");
                }
                if opts.has_local_actions() {
                    opts.actions.describe(&mut context);
                } else {
                    context.push_str(" Use text for typing into an app only.");
                }
            } else if directed {
                context.push_str(" Enabled drawing tools: text1. Use text1 only for [To Planner] reports to the parent; they are delivered to the planner without drawing on screen.");
            }
            if !self.ink && opts.has_local_actions() {
                opts.actions.describe(&mut context);
            }
            if let Some(mcp_mode) = opts.mcp_mode() {
                match mcp_mode {
                    McpRunMode::Inspect => {
                        context.push_str(
                            " MCP mode: INSPECT (read-only). Do NOT click, move, drag, scroll, type, press keys, or draw shapes on screen; all input and shape drawing commands are blocked. Inspect the live screen, answer the user's goal concisely via a single text1 ink reply (captured as text without drawing on screen), and immediately call computer.stop.",
                        );
                    }
                    McpRunMode::Annotate => {
                        context.push_str(
                            " MCP mode: ANNOTATE (transparent overlay only). Do NOT click, move, drag, scroll, type, press keys, or trigger hotkeys; all keyboard and mouse input commands are blocked. Draw clear visual annotations (pen/boxes/arrows) and/or a concise text1 reply on the transparent overlay to address the goal, then immediately call computer.stop.",
                        );
                    }
                    McpRunMode::Operate => {
                        context.push_str(
                            " MCP mode: OPERATE. Complete the user's desktop goal safely and efficiently. When finished or blocked, report a concise summary via text1 ink and immediately call computer.stop.",
                        );
                    }
                }
            }
            context
        };
        let mut session = json!({"type":"skydive", "computer":computer, "context":context});
        if !directed && !opts.rollover_resuming() && !opts.prompt().is_empty() {
            session["input"] = json!([{"type":"message","role":"user","content":[{"type":"input_text","text":opts.prompt()}]}]);
        }
        session
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn display_mode_for(compositor: Compositor, xdg_session_type: Option<&str>, x11: bool) -> String {
    match compositor {
        Compositor::Niri => "Niri (Wayland)".to_owned(),
        Compositor::Sway => "Sway (Wayland)".to_owned(),
        Compositor::Hyprland => "Hyprland (Wayland)".to_owned(),
        Compositor::Umbriel => "Umbriel (Wayland)".to_owned(),
        Compositor::GnomeWayland => "GNOME (Wayland)".to_owned(),
        Compositor::KdeWayland => "KDE Plasma (Wayland)".to_owned(),
        Compositor::GenericWayland if x11 => "Wayland (generic, XWayland set)".to_owned(),
        Compositor::GenericWayland => "Wayland (generic)".to_owned(),
        Compositor::X11 => "X11".to_owned(),
        Compositor::Windows => "Windows".to_owned(),
        Compositor::None => {
            if let Some(kind) = xdg_session_type.filter(|v| !v.is_empty()) {
                format!("headless (XDG_SESSION_TYPE={kind})")
            } else {
                "headless (no display)".to_owned()
            }
        }
    }
}

fn format_endpoint_error(creds: &Credentials, status: StatusCode, body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = creds.redact(&collapsed);
    if redacted.is_empty() {
        return format!("HTTP {status}");
    }
    format!("HTTP {status}: {}", error_snippet(redacted))
}

fn error_snippet(text: String) -> String {
    const MAX_LEN: usize = 200;
    if let Some((end, _)) = text.char_indices().nth(MAX_LEN) {
        format!("{}...", &text[..end])
    } else {
        text
    }
}

pub(crate) fn startup_error(error: &Value) -> String {
    let field = |key: &str| {
        error[key]
            .as_str()
            .map(crate::backend::capture::sanitize_banner_text)
            .filter(|text| !text.is_empty())
            .map(error_snippet)
    };
    let mut summary = match field("message") {
        Some(message) => format!("Skydive: {message}"),
        None => "Skydive rejected the session".to_owned(),
    };
    let details: Vec<_> = ["code", "param"].into_iter().filter_map(field).collect();
    if !details.is_empty() {
        summary.push_str(&format!(" ({})", details.join(", ")));
    }
    summary
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeSeverity {
    Ok,
    Warn,
    Error,
    Info,
}

impl ProbeSeverity {
    pub fn max(self, other: Self) -> Self {
        let rank = |s: Self| match s {
            Self::Info => 0,
            Self::Ok => 1,
            Self::Warn => 2,
            Self::Error => 3,
        };
        if rank(other) > rank(self) {
            other
        } else {
            self
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeCheck {
    pub key: String,
    pub value: String,
    pub severity: ProbeSeverity,
}

impl ProbeCheck {
    pub fn new(key: impl Into<String>, value: impl Into<String>, severity: ProbeSeverity) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
            severity,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeSection {
    pub title: String,
    pub key_width: usize,
    pub checks: Vec<ProbeCheck>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountUsageSummary {
    pub plan_type: Option<String>,
    pub used_percent: Option<u64>,
    pub limit_reached: Option<bool>,
    pub allowed: Option<bool>,
    pub credits_balance: Option<String>,
    pub skydive_available: Option<bool>,
}

impl AccountUsageSummary {
    pub fn format_concise_usage(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(plan) = &self.plan_type {
            parts.push(format!("plan {plan}"));
        }
        if let Some(used) = self.used_percent {
            if self.limit_reached == Some(true) {
                parts.push(format!("{used}% used (limit reached)"));
            } else {
                parts.push(format!("{used}% used"));
            }
        } else if self.limit_reached == Some(true) {
            parts.push("limit reached".into());
        }
        if self.allowed == Some(false) && self.limit_reached != Some(true) {
            parts.push("allowed=false".into());
        }
        if let Some(balance) = &self.credits_balance {
            parts.push(format!("balance {balance}"));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProbeCounts {
    pub ok: usize,
    pub warn: usize,
    pub error: usize,
    pub info: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeSummaryRow {
    pub group: &'static str,
    pub label: &'static str,
    pub value: String,
    pub severity: ProbeSeverity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeReport {
    pub sections: Vec<ProbeSection>,
    pub account: AccountUsageSummary,
}

impl ProbeReport {
    pub fn format_text(&self) -> String {
        self.to_string()
    }

    pub fn redact_with(&mut self, creds: &Credentials) {
        for section in &mut self.sections {
            for check in &mut section.checks {
                check.key = creds.redact(&check.key);
                check.value = creds.redact(&check.value);
            }
        }
        if let Some(plan) = &mut self.account.plan_type {
            *plan = creds.redact(plan);
        }
        if let Some(balance) = &mut self.account.credits_balance {
            *balance = creds.redact(balance);
        }
    }

    pub fn counts(&self) -> ProbeCounts {
        let mut counts = ProbeCounts::default();
        for section in &self.sections {
            for check in &section.checks {
                match check.severity {
                    ProbeSeverity::Ok => counts.ok += 1,
                    ProbeSeverity::Warn => counts.warn += 1,
                    ProbeSeverity::Error => counts.error += 1,
                    ProbeSeverity::Info => counts.info += 1,
                }
            }
        }
        counts
    }

    pub fn section(&self, title: &str) -> Option<&ProbeSection> {
        self.sections.iter().find(|s| s.title == title)
    }

    pub fn check(&self, section_title: &str, key: &str) -> Option<&ProbeCheck> {
        self.section(section_title)?
            .checks
            .iter()
            .find(|c| c.key == key)
    }

    /// Concise status rows for GUI summaries, derived from the same `ProbeReport` data.
    pub fn summary_rows(&self) -> Vec<ProbeSummaryRow> {
        let mut rows = Vec::new();

        // Display & Overlay
        if let Some(display) = self.check("System & Display", "display_mode") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Display",
                value: display.value.clone(),
                severity: display.severity,
            });
        }
        if let Some(gnome_ext) = self.check("System & Display", "gnome-overlay-ext") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Overlay",
                value: format!("GNOME extension {}", gnome_ext.value),
                severity: gnome_ext.severity,
            });
        } else if let Some(layer) = self.check("System & Display", "wlr-layer-shell") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Overlay",
                value: format!("wlr-layer-shell: {}", layer.value),
                severity: layer.severity,
            });
        } else if let Some(overlay) = self.check("System & Display", "overlay") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Overlay",
                value: overlay.value.clone(),
                severity: overlay.severity,
            });
        }
        if let Some(niri_rule) = self.check("System & Display", "niri-overlay-capture") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Overlay rule",
                value: niri_rule.value.clone(),
                severity: niri_rule.severity,
            });
        }
        if let (Some(sc), Some(rd)) = (
            self.check("System & Display", "portal ScreenCast"),
            self.check("System & Display", "portal RemoteDesktop"),
        ) {
            let severity = sc.severity.max(rd.severity);
            let value = if sc.severity == ProbeSeverity::Ok && rd.severity == ProbeSeverity::Ok {
                "ScreenCast & RemoteDesktop available".into()
            } else {
                format!("ScreenCast: {} · RemoteDesktop: {}", sc.value, rd.value)
            };
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Portals",
                value,
                severity,
            });
        }
        if let Some(audio) = self.check("System & Display", "audio_backend") {
            rows.push(ProbeSummaryRow {
                group: "Display & Overlay",
                label: "Audio",
                value: audio.value.clone(),
                severity: audio.severity,
            });
        }

        // Helpers & Tools
        if let Some(helpers) = self.section("Helpers")
            && !helpers.checks.is_empty()
        {
            let failing: Vec<&ProbeCheck> = helpers
                .checks
                .iter()
                .filter(|c| matches!(c.severity, ProbeSeverity::Warn | ProbeSeverity::Error))
                .collect();
            let (value, severity) = if failing.is_empty() {
                let names: Vec<&str> = helpers.checks.iter().map(|c| c.key.as_str()).collect();
                (format!("{} ready", names.join(", ")), ProbeSeverity::Ok)
            } else {
                let severity = failing
                    .iter()
                    .fold(ProbeSeverity::Info, |acc, c| acc.max(c.severity));
                let desc: Vec<String> = failing
                    .iter()
                    .map(|c| format!("{}: {}", c.key, c.value))
                    .collect();
                (desc.join(" · "), severity)
            };
            rows.push(ProbeSummaryRow {
                group: "Helpers & Tools",
                label: "Helpers",
                value,
                severity,
            });
        }
        if let Some(tools) = self.section("Tools") {
            let tool_checks: Vec<&ProbeCheck> = tools
                .checks
                .iter()
                .filter(|c| c.key != "wake_model" && c.key != "YDOTOOL_SOCKET")
                .collect();
            if !tool_checks.is_empty() {
                let found = tool_checks
                    .iter()
                    .filter(|c| c.severity == ProbeSeverity::Ok)
                    .count();
                let warned: Vec<&str> = tool_checks
                    .iter()
                    .filter(|c| matches!(c.severity, ProbeSeverity::Warn | ProbeSeverity::Error))
                    .map(|c| c.key.as_str())
                    .collect();
                let (value, severity) = if warned.is_empty() {
                    (
                        format!("{found}/{} detected", tool_checks.len()),
                        if found > 0 {
                            ProbeSeverity::Ok
                        } else {
                            ProbeSeverity::Info
                        },
                    )
                } else {
                    let severity = tool_checks
                        .iter()
                        .filter(|c| {
                            matches!(c.severity, ProbeSeverity::Warn | ProbeSeverity::Error)
                        })
                        .fold(ProbeSeverity::Info, |acc, c| acc.max(c.severity));
                    (
                        format!(
                            "missing {} ({found}/{} detected)",
                            warned.join(", "),
                            tool_checks.len()
                        ),
                        severity,
                    )
                };
                rows.push(ProbeSummaryRow {
                    group: "Helpers & Tools",
                    label: "Tools",
                    value,
                    severity,
                });
            }
        }

        // Wake model
        if let Some(wake) = self.check("Tools", "wake_model") {
            rows.push(ProbeSummaryRow {
                group: "Wake model",
                label: "Cache",
                value: wake.value.clone(),
                severity: wake.severity,
            });
        }

        // Auth & Account
        if let Some(auth_check) = self.check("Account", "auth") {
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "Auth",
                value: auth_check.value.clone(),
                severity: auth_check.severity,
            });
        }
        if let Some(hint) = self.check("Account", "hint") {
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "Hint",
                value: hint.value.clone(),
                severity: hint.severity,
            });
        }
        if let Some(http_err) = self.check("Account", "http_client") {
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "HTTP client",
                value: http_err.value.clone(),
                severity: http_err.severity,
            });
        }
        if let Some(usage) = self.check("Account", "wham/usage") {
            let value = if usage.severity == ProbeSeverity::Error {
                usage.value.clone()
            } else {
                self.account
                    .format_concise_usage()
                    .unwrap_or_else(|| usage.value.clone())
            };
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "Usage",
                value,
                severity: usage.severity,
            });
        }
        if let Some(tbo) = self.check("Account", "tbo/primary") {
            let value = match self.account.skydive_available {
                Some(true) => "available".into(),
                Some(false) => "unavailable".into(),
                None => tbo.value.clone(),
            };
            rows.push(ProbeSummaryRow {
                group: "Auth & Account",
                label: "Skydive",
                value,
                severity: tbo.severity,
            });
        }

        rows
    }
}

impl fmt::Display for ProbeReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "=== freefall Probe (local diagnostics and account checks, no WebRTC session) ==="
        )?;
        for section in &self.sections {
            writeln!(f, "[{}]", section.title)?;
            let width = section.key_width;
            for check in &section.checks {
                writeln!(f, "  {:width$}: {}", check.key, check.value)?;
            }
        }
        Ok(())
    }
}

fn json_value_display(v: &Value) -> Option<String> {
    if v.is_null() {
        None
    } else if let Some(s) = v.as_str() {
        Some(s.to_owned())
    } else {
        Some(v.to_string())
    }
}

fn parse_wham_usage(
    creds: &Credentials,
    data: &Value,
    account: &mut AccountUsageSummary,
) -> ProbeCheck {
    let limits = data
        .get("skydive_rate_limit")
        .filter(|limits| !limits.is_null())
        .unwrap_or(&data["rate_limit"]);
    let parsed_usage = crate::usage::Usage::parse(data);
    let plan_type = json_value_display(&data["plan_type"]).map(|s| creds.redact(&s));
    let used_percent = limits["primary_window"]["used_percent"]
        .as_u64()
        .or_else(|| {
            limits["primary_window"]["used_percent"]
                .as_f64()
                .map(|v| v.round().clamp(0.0, 100.0) as u64)
        });
    let limit_reached = if parsed_usage.as_ref().is_some_and(|u| u.reached) {
        Some(true)
    } else {
        limits["limit_reached"].as_bool()
    };
    let credits_balance = json_value_display(&data["credits"]["balance"]).map(|s| creds.redact(&s));

    account.plan_type = plan_type;
    account.used_percent = used_percent;
    account.limit_reached = limit_reached;
    account.allowed = limits["allowed"].as_bool();
    account.credits_balance = credits_balance;

    let mut summary = format!(
        "plan={} used={}% limit_reached={} balance={}",
        data["plan_type"],
        limits["primary_window"]["used_percent"],
        limit_reached.map_or_else(|| limits["limit_reached"].to_string(), |v| v.to_string()),
        data["credits"]["balance"]
    );
    if let Some(allowed) = account.allowed {
        summary.push_str(&format!(" allowed={allowed}"));
    }
    let severity = if limit_reached == Some(true) || account.allowed == Some(false) {
        ProbeSeverity::Warn
    } else {
        ProbeSeverity::Ok
    };
    ProbeCheck::new("wham/usage", creds.redact(&summary), severity)
}

fn parse_tbo_primary(
    creds: &Credentials,
    data: &Value,
    account: &mut AccountUsageSummary,
) -> ProbeCheck {
    let available = data["selection"]["available"].as_bool();
    account.skydive_available = available;
    let summary = format!("available={}", data["selection"]["available"]);
    let severity = match available {
        Some(true) => ProbeSeverity::Ok,
        Some(false) => ProbeSeverity::Warn,
        None => ProbeSeverity::Info,
    };
    ProbeCheck::new("tbo/primary", creds.redact(&summary), severity)
}

async fn probe_endpoint(
    http: &Client,
    creds: &Credentials,
    path: &str,
    account: &mut AccountUsageSummary,
) -> ProbeCheck {
    let url = if path == "wham/usage" {
        "https://chatgpt.com/backend-api/wham/usage?source=skydive".to_owned()
    } else {
        format!("https://chatgpt.com/backend-api/{path}")
    };
    let mut request = http.get(url).timeout(Duration::from_secs(15));
    if path == "tbo/primary" {
        request = request.header("X-OpenAI-Product-Sku", "aeon");
    }
    let response = match request.send().await {
        Ok(resp) => resp,
        Err(e) => {
            return ProbeCheck::new(path, creds.redact(&e.to_string()), ProbeSeverity::Error);
        }
    };
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return ProbeCheck::new(
            path,
            format_endpoint_error(creds, status, &body),
            ProbeSeverity::Error,
        );
    }
    let data = match response.json::<Value>().await {
        Ok(data) => data,
        Err(e) => {
            return ProbeCheck::new(path, creds.redact(&e.to_string()), ProbeSeverity::Error);
        }
    };
    if path == "wham/usage" {
        parse_wham_usage(creds, &data, account)
    } else {
        parse_tbo_primary(creds, &data, account)
    }
}

fn missing_tool_label(tool: &str) -> &'static str {
    if tool == "codex" {
        "(not installed; optional — use `freefall --login`)"
    } else {
        "(missing)"
    }
}

#[cfg(any(not(windows), test))]
mod niri_overlay_probe {
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    use super::{ProbeCheck, ProbeSeverity};

    const MAX_INCLUDE_DEPTH: usize = 16;
    const BLOCKED_RULE_WARNING: &str = r#"warn (remove block-out-from "screen-capture" on fullscreen freefall-overlay; Niri blacks out screen capture!)"#;

    struct KdlCursor<'a> {
        src: &'a str,
        bytes: &'a [u8],
        pos: usize,
    }

    struct KdlNode {
        commented: bool,
        name: String,
        args: Vec<String>,
        props: Vec<(String, String)>,
        has_block: bool,
    }

    impl<'a> KdlCursor<'a> {
        fn new(src: &'a str) -> Self {
            Self {
                src,
                bytes: src.as_bytes(),
                pos: 0,
            }
        }

        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }

        fn peek_at(&self, offset: usize) -> Option<u8> {
            self.bytes.get(self.pos + offset).copied()
        }

        fn skip_line_comment(&mut self) {
            while let Some(b) = self.peek() {
                if b == b'\n' {
                    break;
                }
                self.pos += 1;
            }
        }

        fn skip_block_comment(&mut self) {
            self.pos += 2;
            let mut depth = 1usize;
            while self.pos < self.bytes.len() && depth > 0 {
                if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'*') {
                    depth += 1;
                    self.pos += 2;
                } else if self.peek() == Some(b'*') && self.peek_at(1) == Some(b'/') {
                    depth -= 1;
                    self.pos += 2;
                } else {
                    self.pos += 1;
                }
            }
        }

        fn skip_ws(&mut self, include_newlines: bool) {
            loop {
                match self.peek() {
                    Some(b' ' | b'\t' | b'\r') => self.pos += 1,
                    Some(b'\n') if include_newlines => self.pos += 1,
                    Some(b'\\') => {
                        let mut p = self.pos + 1;
                        while matches!(self.bytes.get(p), Some(b' ' | b'\t' | b'\r')) {
                            p += 1;
                        }
                        if self.bytes.get(p) == Some(&b'\n') {
                            self.pos = p + 1;
                        } else if self.bytes.get(p) == Some(&b'/')
                            && self.bytes.get(p + 1) == Some(&b'/')
                        {
                            self.pos = p;
                            self.skip_line_comment();
                            if self.peek() == Some(b'\n') {
                                self.pos += 1;
                            }
                        } else {
                            break;
                        }
                    }
                    Some(b'/') if self.peek_at(1) == Some(b'/') => self.skip_line_comment(),
                    Some(b'/') if self.peek_at(1) == Some(b'*') => self.skip_block_comment(),
                    _ => break,
                }
            }
        }

        fn skip_node_separators(&mut self) {
            loop {
                self.skip_ws(true);
                if self.peek() == Some(b';') {
                    self.pos += 1;
                } else {
                    break;
                }
            }
        }

        fn read_quoted_string(&mut self) -> Option<String> {
            if self.peek() != Some(b'"') {
                return None;
            }
            self.pos += 1;
            let mut out = String::new();
            while self.pos < self.bytes.len() {
                let ch = self.src[self.pos..].chars().next()?;
                self.pos += ch.len_utf8();
                match ch {
                    '"' => return Some(out),
                    '\\' => {
                        let esc = self.src[self.pos..].chars().next()?;
                        self.pos += esc.len_utf8();
                        match esc {
                            'n' => out.push('\n'),
                            'r' => out.push('\r'),
                            't' => out.push('\t'),
                            '\\' => out.push('\\'),
                            '"' => out.push('"'),
                            '/' => out.push('/'),
                            other => out.push(other),
                        }
                    }
                    other => out.push(other),
                }
            }
            None
        }

        fn read_raw_string(&mut self) -> Option<String> {
            let start = self.pos;
            let mut p = start;
            if self.bytes.get(p) == Some(&b'r') {
                p += 1;
            }
            let mut hashes = 0usize;
            while self.bytes.get(p) == Some(&b'#') {
                hashes += 1;
                p += 1;
            }
            if self.bytes.get(p) != Some(&b'"') || (self.bytes[start] != b'r' && hashes == 0) {
                return None;
            }
            p += 1;
            let content_start = p;
            while p < self.bytes.len() {
                if self.bytes[p] == b'"' {
                    let mut matched = 0usize;
                    while matched < hashes && self.bytes.get(p + 1 + matched) == Some(&b'#') {
                        matched += 1;
                    }
                    if matched == hashes {
                        let value = self.src[content_start..p].to_owned();
                        self.pos = p + 1 + hashes;
                        return Some(value);
                    }
                }
                p += 1;
            }
            self.pos = self.bytes.len();
            None
        }

        fn read_atom(&mut self) -> Option<String> {
            if self.peek() == Some(b'"') {
                return self.read_quoted_string();
            }
            if matches!(self.peek(), Some(b'r' | b'#')) {
                let saved = self.pos;
                if let Some(s) = self.read_raw_string() {
                    return Some(s);
                }
                self.pos = saved;
            }
            let start = self.pos;
            while let Some(b) = self.peek() {
                if matches!(
                    b,
                    b' ' | b'\t' | b'\r' | b'\n' | b';' | b'{' | b'}' | b'=' | b'"' | b'(' | b')'
                ) {
                    break;
                }
                if b == b'/' && matches!(self.peek_at(1), Some(b'/' | b'*' | b'-')) {
                    break;
                }
                self.pos += 1;
            }
            (self.pos > start).then(|| self.src[start..self.pos].to_owned())
        }

        fn skip_block(&mut self) {
            if self.peek() != Some(b'{') {
                return;
            }
            self.pos += 1;
            let mut depth = 1usize;
            while self.pos < self.bytes.len() && depth > 0 {
                match self.peek() {
                    Some(b'/') if self.peek_at(1) == Some(b'/') => self.skip_line_comment(),
                    Some(b'/') if self.peek_at(1) == Some(b'*') => self.skip_block_comment(),
                    Some(b'"') => {
                        let _ = self.read_quoted_string();
                    }
                    Some(b'r' | b'#') => {
                        let saved = self.pos;
                        if self.read_raw_string().is_none() {
                            self.pos = saved + 1;
                        }
                    }
                    Some(b'{') => {
                        depth += 1;
                        self.pos += 1;
                    }
                    Some(b'}') => {
                        depth -= 1;
                        self.pos += 1;
                    }
                    _ => self.pos += 1,
                }
            }
        }

        fn consume_slashdash(&mut self) -> bool {
            if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'-') {
                self.pos += 2;
                self.skip_ws(true);
                true
            } else {
                false
            }
        }

        fn read_node_header(&mut self) -> Option<KdlNode> {
            self.skip_node_separators();
            if self.pos >= self.bytes.len() || self.peek() == Some(b'}') {
                return None;
            }
            let commented = self.consume_slashdash();
            let name = self.read_atom()?;
            let mut args = Vec::new();
            let mut props = Vec::new();
            let mut has_block = false;
            loop {
                self.skip_ws(false);
                match self.peek() {
                    None | Some(b'\n' | b';' | b'}') => {
                        if self.peek() == Some(b';') {
                            self.pos += 1;
                        }
                        break;
                    }
                    Some(b'{') => {
                        has_block = true;
                        break;
                    }
                    _ => {
                        let entry_commented = self.consume_slashdash();
                        if self.peek() == Some(b'{') {
                            if entry_commented {
                                self.skip_block();
                                continue;
                            }
                            has_block = true;
                            break;
                        }
                        let Some(token) = self.read_atom() else {
                            self.pos += 1;
                            continue;
                        };
                        if self.peek() == Some(b'=') {
                            self.pos += 1;
                            if let Some(value) = self.read_atom()
                                && !entry_commented
                            {
                                props.push((token, value));
                            }
                        } else if !entry_commented {
                            args.push(token);
                        }
                    }
                }
            }
            Some(KdlNode {
                commented,
                name,
                args,
                props,
                has_block,
            })
        }
    }

    fn layer_rule_blocks_freefall_overlay(cursor: &mut KdlCursor<'_>) -> bool {
        if cursor.peek() != Some(b'{') {
            return false;
        }
        cursor.pos += 1;
        let mut matches_overlay = false;
        let mut blocks_capture = false;
        loop {
            cursor.skip_node_separators();
            if cursor.pos >= cursor.bytes.len() {
                break;
            }
            if cursor.peek() == Some(b'}') {
                cursor.pos += 1;
                break;
            }
            let Some(child) = cursor.read_node_header() else {
                break;
            };
            if child.has_block {
                cursor.skip_block();
            }
            if child.commented {
                continue;
            }
            match child.name.as_str() {
                "match" => {
                    if child
                        .props
                        .iter()
                        .any(|(k, v)| k == "namespace" && v.contains("freefall-overlay"))
                    {
                        matches_overlay = true;
                    }
                }
                "block-out-from" => {
                    if child
                        .args
                        .first()
                        .is_some_and(|arg| arg == "screen-capture")
                    {
                        blocks_capture = true;
                    }
                }
                _ => {}
            }
        }
        matches_overlay && blocks_capture
    }

    fn resolve_include_path(raw: &str, base_dir: Option<&Path>) -> Option<PathBuf> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
            return Some(PathBuf::from(home).join(rest));
        }
        let candidate = PathBuf::from(trimmed);
        if candidate.is_absolute() {
            Some(candidate)
        } else {
            base_dir.map(|dir| dir.join(candidate))
        }
    }

    fn scan_kdl_for_overlay_block(
        content: &str,
        base_dir: Option<&Path>,
        visited: &mut HashSet<PathBuf>,
        depth: usize,
    ) -> bool {
        let mut cursor = KdlCursor::new(content);
        while let Some(node) = cursor.read_node_header() {
            if node.commented {
                if node.has_block {
                    cursor.skip_block();
                }
                continue;
            }
            if node.name == "layer-rule" && node.has_block {
                if layer_rule_blocks_freefall_overlay(&mut cursor) {
                    return true;
                }
                continue;
            }
            if node.name == "include" {
                if node.has_block {
                    cursor.skip_block();
                }
                if depth >= MAX_INCLUDE_DEPTH {
                    continue;
                }
                let Some(raw_path) = node.args.first() else {
                    continue;
                };
                let Some(include_path) = resolve_include_path(raw_path, base_dir) else {
                    continue;
                };
                let canonical =
                    std::fs::canonicalize(&include_path).unwrap_or_else(|_| include_path.clone());
                if !visited.insert(canonical) {
                    continue;
                }
                if let Ok(included) = std::fs::read_to_string(&include_path)
                    && scan_kdl_for_overlay_block(
                        &included,
                        include_path.parent(),
                        visited,
                        depth + 1,
                    )
                {
                    return true;
                }
                continue;
            }
            if node.has_block {
                cursor.skip_block();
            }
        }
        false
    }

    pub(super) fn check_at(config_path: Option<&Path>) -> ProbeCheck {
        let blocked = config_path.is_some_and(|path| {
            let Ok(content) = std::fs::read_to_string(path) else {
                return false;
            };
            let mut visited = HashSet::new();
            visited.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
            scan_kdl_for_overlay_block(&content, path.parent(), &mut visited, 0)
        });
        if blocked {
            ProbeCheck::new(
                "niri-overlay-capture",
                BLOCKED_RULE_WARNING,
                ProbeSeverity::Warn,
            )
        } else {
            ProbeCheck::new(
                "niri-overlay-capture",
                "ok (capture unblocked)",
                ProbeSeverity::Ok,
            )
        }
    }

    #[cfg(not(windows))]
    pub(super) fn check_default() -> ProbeCheck {
        let path = crate::config::default_config_dir().map(|dir| dir.join("niri/config.kdl"));
        check_at(path.as_deref())
    }
}

#[cfg(not(windows))]
fn missing_tool_severity(compositor: Compositor, tool: &str) -> ProbeSeverity {
    match (compositor, tool) {
        (_, "pacat") => ProbeSeverity::Warn,
        (Compositor::Hyprland, "grim" | "hyprctl") => ProbeSeverity::Warn,
        (Compositor::Sway, "grim") => ProbeSeverity::Warn,
        (Compositor::Niri, "niri" | "grim" | "wtype") => ProbeSeverity::Warn,
        (Compositor::Umbriel, "grim" | "umbriel") => ProbeSeverity::Warn,
        (Compositor::X11, "xdotool") => ProbeSeverity::Warn,
        _ => ProbeSeverity::Info,
    }
}

pub async fn probe_report() -> ProbeReport {
    probe_report_with_model_dir(None).await
}

pub async fn probe_report_with_model_dir(wake_model_dir: Option<&Path>) -> ProbeReport {
    probe_report_for(wake_model_dir, None).await
}

pub(crate) async fn probe_report_for(
    wake_model_dir: Option<&Path>,
    accounts: Option<&auth::Accounts>,
) -> ProbeReport {
    let mut sections = Vec::new();
    let mut account = AccountUsageSummary::default();

    let mut sys_checks = vec![ProbeCheck::new(
        "os/arch",
        format!("{}/{}", env::consts::OS, env::consts::ARCH),
        ProbeSeverity::Info,
    )];
    if let Some(log_dir) = crate::log_file::log_dir() {
        sys_checks.push(ProbeCheck::new(
            "log_dir",
            crate::config::display_path(&log_dir),
            ProbeSeverity::Info,
        ));
    }

    #[cfg(not(windows))]
    let compositor = {
        let xdg_session_type = env::var("XDG_SESSION_TYPE").ok().filter(|v| !v.is_empty());
        let xdg_current_desktop = env::var("XDG_CURRENT_DESKTOP")
            .ok()
            .filter(|v| !v.is_empty());
        let wayland_display = env::var("WAYLAND_DISPLAY").ok().filter(|v| !v.is_empty());
        let display = env::var("DISPLAY").ok().filter(|v| !v.is_empty());
        let crate::backend::capture::DisplayInfo {
            compositor,
            niri_socket,
            umbriel_socket,
        } = crate::backend::capture::display_info();
        let display_mode =
            display_mode_for(compositor, xdg_session_type.as_deref(), display.is_some());
        sys_checks.push(ProbeCheck::new(
            "display_mode",
            display_mode.clone(),
            if compositor == Compositor::None {
                ProbeSeverity::Error
            } else {
                ProbeSeverity::Ok
            },
        ));
        sys_checks.push(ProbeCheck::new(
            "XDG_SESSION_TYPE",
            xdg_session_type.as_deref().unwrap_or("unset"),
            ProbeSeverity::Info,
        ));
        sys_checks.push(ProbeCheck::new(
            "XDG_CURRENT_DESKTOP",
            xdg_current_desktop.as_deref().unwrap_or("unset"),
            ProbeSeverity::Info,
        ));
        sys_checks.push(ProbeCheck::new(
            "WAYLAND_DISPLAY",
            wayland_display
                .as_deref()
                .map_or_else(|| "unset".to_owned(), |v| format!("set ({v})")),
            ProbeSeverity::Info,
        ));
        sys_checks.push(ProbeCheck::new(
            "DISPLAY",
            display
                .as_deref()
                .map_or_else(|| "unset".to_owned(), |v| format!("set ({v})")),
            ProbeSeverity::Info,
        ));
        for key in ["HYPRLAND_INSTANCE_SIGNATURE", "SWAYSOCK"] {
            let set = env::var_os(key).is_some_and(|v| !v.is_empty());
            sys_checks.push(ProbeCheck::new(
                key,
                if set { "set" } else { "unset" },
                ProbeSeverity::Info,
            ));
        }

        let (niri_text, niri_sev) = match niri_socket {
            Some(true) => ("set (matches WAYLAND_DISPLAY)", ProbeSeverity::Ok),
            Some(false) => (
                "set (different display or unreachable)",
                ProbeSeverity::Warn,
            ),
            None => ("unset", ProbeSeverity::Info),
        };
        sys_checks.push(ProbeCheck::new("NIRI_SOCKET", niri_text, niri_sev));

        let (umbriel_text, umbriel_sev) = match umbriel_socket {
            Some(true) => ("set (matches WAYLAND_DISPLAY)", ProbeSeverity::Ok),
            Some(false) => (
                "set (different display or unreachable)",
                ProbeSeverity::Warn,
            ),
            None => ("unset", ProbeSeverity::Info),
        };
        sys_checks.push(ProbeCheck::new("UMBRIEL_SOCKET", umbriel_text, umbriel_sev));

        if compositor == Compositor::Niri {
            sys_checks.push(niri_overlay_probe::check_default());
        }

        #[cfg(target_os = "linux")]
        if wayland_display.is_some() {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(crate::overlay::layer_shell_version());
            });
            let (layer, layer_sev) = match tokio::time::timeout(Duration::from_secs(2), rx).await {
                Ok(Ok(Ok(v))) => (format!("supported (v{v})"), ProbeSeverity::Ok),
                Ok(Ok(Err(e))) => (
                    format!("unavailable ({e:#})"),
                    if compositor == Compositor::GnomeWayland {
                        ProbeSeverity::Info
                    } else {
                        ProbeSeverity::Warn
                    },
                ),
                Ok(Err(_)) => ("probe failed".into(), ProbeSeverity::Warn),
                Err(_) => ("compositor timed out".into(), ProbeSeverity::Warn),
            };
            sys_checks.push(ProbeCheck::new("wlr-layer-shell", layer, layer_sev));

            let portals = crate::backend::portal::probe_portals().await;
            let portal_required = matches!(
                compositor,
                Compositor::GnomeWayland | Compositor::KdeWayland
            );
            let portal_sev = |status: &str| {
                if status.starts_with("available") {
                    ProbeSeverity::Ok
                } else if portal_required {
                    ProbeSeverity::Error
                } else {
                    ProbeSeverity::Info
                }
            };
            sys_checks.push(ProbeCheck::new(
                "portal ScreenCast",
                portals.screencast.clone(),
                portal_sev(&portals.screencast),
            ));
            sys_checks.push(ProbeCheck::new(
                "portal RemoteDesktop",
                portals.remote_desktop.clone(),
                portal_sev(&portals.remote_desktop),
            ));
            if display_mode == "GNOME (Wayland)" {
                let (ext, ext_sev) = match crate::gnome_overlay::extension_version().await {
                    Ok(v) => (format!("active (v{v})"), ProbeSeverity::Ok),
                    Err(_) => (
                        "inactive (run `freefall --install-gnome-extension`)".into(),
                        ProbeSeverity::Warn,
                    ),
                };
                sys_checks.push(ProbeCheck::new("gnome-overlay-ext", ext, ext_sev));
            }
            if executable("dms").is_some() {
                let (dms_val, dms_sev) = match tokio::time::timeout(
                    Duration::from_secs(2),
                    crate::process::run("dms", &["ipc", "call", "lock", "isLocked"]),
                )
                .await
                {
                    Ok(Ok(out)) => {
                        let trimmed = out.trim();
                        let val = if trimmed.is_empty() {
                            "reachable".to_owned()
                        } else {
                            format!("reachable (locked={trimmed})")
                        };
                        (val, ProbeSeverity::Ok)
                    }
                    Ok(Err(e)) => (format!("unreachable ({e:#})"), ProbeSeverity::Warn),
                    Err(_) => ("timed out".into(), ProbeSeverity::Warn),
                };
                sys_checks.push(ProbeCheck::new("dms_ipc", dms_val, dms_sev));
            }
        } else {
            sys_checks.push(ProbeCheck::new(
                "wlr-layer-shell",
                "skipped (no Wayland display)",
                ProbeSeverity::Info,
            ));
        }
        compositor
    };

    #[cfg(windows)]
    {
        let monitors = Monitor::list_windows().await.ok().unwrap_or_default();
        let (display_mode, display_sev) = if monitors.is_empty() {
            (
                "Windows desktop (no monitors reported)".to_owned(),
                ProbeSeverity::Warn,
            )
        } else {
            (
                format!("Windows desktop ({} monitor(s))", monitors.len()),
                ProbeSeverity::Ok,
            )
        };
        sys_checks.push(ProbeCheck::new("display_mode", display_mode, display_sev));
        for monitor in &monitors {
            sys_checks.push(ProbeCheck::new(
                format!("monitor[{}]", monitor.index),
                monitor.summary(),
                ProbeSeverity::Info,
            ));
        }
        sys_checks.push(ProbeCheck::new(
            "overlay",
            "Win32 layered window",
            ProbeSeverity::Ok,
        ));
        sys_checks.push(ProbeCheck::new(
            "audio_backend",
            "WASAPI (cpal)",
            ProbeSeverity::Ok,
        ));
    }

    sections.push(ProbeSection {
        title: "System & Display".into(),
        key_width: 28,
        checks: sys_checks,
    });

    #[cfg(target_os = "linux")]
    let helpers: &[&str] = &["freefall-rtc", "freefall-wayland"];
    #[cfg(not(target_os = "linux"))]
    let helpers: &[&str] = &["freefall-rtc"];
    let mut helper_checks = Vec::with_capacity(helpers.len());
    for name in helpers {
        match crate::process::sibling(name) {
            Ok(path) => helper_checks.push(ProbeCheck::new(
                *name,
                path.display().to_string(),
                ProbeSeverity::Ok,
            )),
            Err(e) => {
                #[cfg(not(windows))]
                let sev = if *name == "freefall-rtc" || compositor.uses_wayland_layer_shell() {
                    ProbeSeverity::Error
                } else {
                    ProbeSeverity::Warn
                };
                #[cfg(windows)]
                let sev = ProbeSeverity::Error;
                helper_checks.push(ProbeCheck::new(*name, e.to_string(), sev));
            }
        }
    }
    sections.push(ProbeSection {
        title: "Helpers".into(),
        key_width: 16,
        checks: helper_checks,
    });

    #[cfg(not(windows))]
    let tools: &[&str] = &[
        "grim",
        "hyprctl",
        "niri",
        "umbriel",
        "ydotool",
        "wtype",
        "xdotool",
        "dms",
        "noctalia",
        "fuzzel",
        "adb",
        "pacat",
        "espeak-ng",
        "codex",
        "chrome",
    ];
    #[cfg(windows)]
    let tools: &[&str] = &["adb", "codex", "chrome"];
    let mut tool_checks = Vec::with_capacity(tools.len() + 2);
    for tool in tools {
        let path = if *tool == "chrome" {
            chrome()
        } else {
            executable(tool)
        };
        let (value, severity) = match path {
            Some(path) => (path.display().to_string(), ProbeSeverity::Ok),
            None => {
                #[cfg(not(windows))]
                let sev = missing_tool_severity(compositor, tool);
                #[cfg(windows)]
                let sev = ProbeSeverity::Info;
                let missing = missing_tool_label(tool);
                (missing.into(), sev)
            }
        };
        tool_checks.push(ProbeCheck::new(*tool, value, severity));
    }
    #[cfg(not(windows))]
    {
        let sock = ydotool_socket();
        let (value, sev) = match sock {
            Some(path) => (path.display().to_string(), ProbeSeverity::Ok),
            None => ("(none)".into(), ProbeSeverity::Info),
        };
        tool_checks.push(ProbeCheck::new("YDOTOOL_SOCKET", value, sev));
    }
    let (wake_val, wake_sev) = match crate::wake::model::resolve_cached(wake_model_dir) {
        Ok(Some(files)) => (
            format!("cached ({})", files.dir.display()),
            ProbeSeverity::Ok,
        ),
        Ok(None) => (
            "not cached (downloads on first enable)".into(),
            ProbeSeverity::Info,
        ),
        Err(e) => (format!("invalid ({e:#})"), ProbeSeverity::Error),
    };
    tool_checks.push(ProbeCheck::new("wake_model", wake_val, wake_sev));
    sections.push(ProbeSection {
        title: "Tools".into(),
        key_width: 16,
        checks: tool_checks,
    });

    let mut account_checks = Vec::new();
    let mut resolved_creds: Option<Credentials> = None;
    let result = match accounts {
        Some(accounts) => auth::resolve_for(accounts).await,
        None => auth::resolve().await,
    };
    match result {
        Ok(creds) => {
            account_checks.push(ProbeCheck::new(
                "auth",
                creds.source().to_string(),
                ProbeSeverity::Ok,
            ));
            let (acct_val, acct_sev) = match creds.account_id() {
                Some(id) => (id.to_owned(), ProbeSeverity::Ok),
                None => ("(not set)".into(), ProbeSeverity::Warn),
            };
            account_checks.push(ProbeCheck::new("account_id", acct_val, acct_sev));
            match creds.client() {
                Ok(http) => {
                    for path in ["wham/usage", "tbo/primary"] {
                        account_checks
                            .push(probe_endpoint(&http, &creds, path, &mut account).await);
                    }
                }
                Err(e) => {
                    account_checks.push(ProbeCheck::new(
                        "http_client",
                        creds.redact(&format!("{e:#}")),
                        ProbeSeverity::Error,
                    ));
                }
            }
            resolved_creds = Some(creds);
        }
        Err(e) => {
            let hint = if let Some(profile) = accounts.and_then(|a| a.current.as_ref()) {
                auth::profile_sign_in_hint(&profile.name)
            } else {
                auth::default_sign_in_hint()
            };
            let msg = format!("{e:#}");
            let reason = msg
                .strip_suffix(&format!(" {hint}"))
                .unwrap_or(&msg)
                .trim_end_matches('.');
            account_checks.push(ProbeCheck::new(
                "auth",
                format!("missing ({reason})"),
                ProbeSeverity::Error,
            ));
            account_checks.push(ProbeCheck::new("hint", hint, ProbeSeverity::Info));
        }
    }
    sections.push(ProbeSection {
        title: "Account".into(),
        key_width: 16,
        checks: account_checks,
    });

    let mut report = ProbeReport { sections, account };
    if let Some(creds) = &resolved_creds {
        report.redact_with(creds);
    } else if let Ok(token) = env::var(auth::ENV_ACCESS_TOKEN)
        && !token.trim().is_empty()
    {
        let env_creds = Credentials::new(token, None, auth::AuthSource::Env);
        report.redact_with(&env_creds);
    }
    report
}

pub async fn probe() -> Result<()> {
    probe_for(&auth::Accounts::load(None, false)?).await
}

/// Concise human-readable description of the active display environment for startup logs.
pub fn current_display_mode() -> String {
    #[cfg(not(windows))]
    {
        let xdg_session_type = env::var("XDG_SESSION_TYPE").ok().filter(|v| !v.is_empty());
        let display = env::var("DISPLAY").ok().filter(|v| !v.is_empty());
        let info = crate::backend::capture::display_info();
        display_mode_for(info.compositor, xdg_session_type.as_deref(), display.is_some())
    }
    #[cfg(windows)]
    {
        "Windows".to_owned()
    }
}

pub async fn probe_for(accounts: &auth::Accounts) -> Result<()> {
    let report = probe_report_for(None, Some(accounts)).await;
    print!("{}", report.format_text());
    Ok(())
}

#[derive(Clone, Default)]
pub struct Trace(Option<Arc<Mutex<File>>>);

impl Trace {
    pub fn open(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let mut open = OpenOptions::new();
        open.append(true).create(true);
        #[cfg(unix)]
        open.mode(0o600);
        let file = open
            .open(path)
            .with_context(|| format!("Opening trace {}", path.display()))?;
        Ok(Self(Some(Arc::new(Mutex::new(file)))))
    }

    pub fn record(&self, direction: &str, event: &Value) {
        let Some(file) = &self.0 else { return };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let entry = json!({"ts":ts,"dir":direction,"event":event});
        if let Err(e) = writeln!(file.lock().unwrap(), "{entry}") {
            eprintln!("[TRACE] {e}");
        }
    }
}

fn memory_directory() -> Result<std::path::PathBuf> {
    Ok(crate::config::default_state_dir()
        .context("No user state directory")?
        .join("task-memory"))
}

pub(crate) async fn browse_task_memory(
    accounts: auth::Accounts,
    sandbox: bool,
    delete: Option<crate::task_memory::Deletion>,
) -> Result<crate::task_memory::Listing> {
    let creds = auth::resolve_for(&accounts).await?;
    let key = creds.task_memory_key(sandbox)?;
    let dir = memory_directory()?;
    tokio::task::spawn_blocking(move || crate::task_memory::listing_for(&dir, &key, delete)).await?
}

pub async fn reset_task_memory(opts: &Options) -> Result<bool> {
    let creds = auth::resolve_for(&opts.accounts).await?;
    crate::task_memory::reset(
        &memory_directory()?,
        &creds.task_memory_key(opts.mode == Mode::Sandbox)?,
    )
}

/// Returns the HTTP status with the answer SDP on success or a displayable
/// rejection message on failure.
pub async fn signal(
    opts: &Options,
    screen: Screen,
    capture: &Capture,
    trace: &Trace,
    sdp: &str,
) -> Result<(StatusCode, String)> {
    signal_with_planner(opts, screen, capture, trace, sdp, None, None).await
}

async fn offer_detail(creds: &Credentials, mut reply: reqwest::Response) -> Option<String> {
    // Never forward the raw body to the bar, Chrome or the trace.
    const MAX_ERROR_BYTES: usize = 16 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = reply.chunk().await.ok()? {
        if bytes.len() + chunk.len() > MAX_ERROR_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let data: Value = serde_json::from_slice(&bytes).ok()?;
    let field = |path: &str| {
        let raw = data.pointer(path)?.as_str()?;
        let mut text = creds.redact(raw);
        if let Some(id) = creds.account_id().filter(|id| !id.is_empty()) {
            text = text.replace(id, "<redacted>");
        }
        let clean = crate::backend::capture::sanitize_banner_text(&text);
        (!clean.is_empty()).then(|| error_snippet(clean))
    };
    let message = [
        "/detail",
        "/detail/message",
        "/error/message",
        "/message",
        "/error",
    ]
    .into_iter()
    .find_map(field);
    let code = ["/detail/code", "/error/code", "/code"]
        .into_iter()
        .find_map(field);
    match (message, code) {
        (Some(message), Some(code)) if message != code => Some(format!("{message} ({code})")),
        (message, code) => message.or(code),
    }
}

async fn offer_failure(creds: &Credentials, reply: reqwest::Response) -> String {
    let status = reply.status();
    let prefix = format!("Skydive offer failed (HTTP {status})");
    if reply
        .headers()
        .get("cf-mitigated")
        .is_some_and(|v| v == "challenge")
    {
        return format!("{prefix}: Cloudflare requested a browser challenge.");
    }
    if let Some(detail) = offer_detail(creds, reply).await {
        return format!("{prefix}: {detail}");
    }
    if status == StatusCode::FORBIDDEN {
        return format!(
            "{prefix}. Usage figures do not confirm Skydive access. Check the selected account with freefall --probe."
        );
    }
    prefix
}

// Bind reviews to the account that successfully opened this connection.
pub(crate) type PlannerClient = Arc<std::sync::OnceLock<Client>>;

pub(crate) async fn signal_with_planner(
    opts: &Options,
    screen: Screen,
    capture: &Capture,
    trace: &Trace,
    sdp: &str,
    planner: Option<PlannerClient>,
    memory: Option<crate::task_memory::Link>,
) -> Result<(StatusCode, String)> {
    let creds = auth::resolve_for(&opts.accounts).await?;
    let http = creds.client()?;
    let mut session = screen.prepare_session(opts, capture).await?;
    if opts.task_memory_enabled() {
        let link = memory.context("Task memory requires a session transport")?;
        let dir = memory_directory()?;
        session = link
            .prepare(
                dir,
                creds.task_memory_key(opts.mode == Mode::Sandbox)?,
                session,
            )
            .await?;
        println!(
            "[Memory] Starting at revision {} (resume={})",
            session["state_snapshot"]["revision"], session["history"]["resume"]
        );
    }
    let context_len = session["context"]
        .as_str()
        .map_or(0, str::len);
    crate::log_file::record(
        "SKYDIVE",
        &format!(
            "Signaling WebRTC offer mode={:?} transport={:?} screen={}x{} ink={} context_len={} task_memory={}",
            opts.mode,
            opts.transport(),
            screen.width,
            screen.height,
            screen.ink,
            context_len,
            opts.task_memory_enabled()
        ),
    );
    trace.record("start", &json!({"mode":opts.mode, "transport":opts.transport(), "prompt":opts.prompt(), "ink":screen.ink}));
    let reply = http
        .post("https://chatgpt.com/realtime/sd")
        .json(&json!({"session":session,"transport":{"type":"webrtc","dcid":0,"sdp":sdp}}))
        .send()
        .await
        .map_err(|e| {
            let msg = format!(
                "Submitting the WebRTC offer: {}",
                creds.redact(&e.to_string())
            );
            crate::log_file::record("SKYDIVE", &format!("Offer request error: {msg}"));
            anyhow!(msg)
        })?;
    let status = reply.status();
    if !status.is_success() {
        let detail = offer_failure(&creds, reply).await;
        crate::log_file::record("SKYDIVE", &format!("Offer rejected status={status}: {detail}"));
        return Ok((status, detail));
    }
    let body: Value = reply
        .json()
        .await
        .map_err(|e| anyhow!("Reading WebRTC answer: {}", creds.redact(&e.to_string())))?;
    let sdp = body["transport"]["sdp"]
        .as_str()
        .context("Missing SDP answer")?;
    let media = directions(sdp);
    println!("[RTC] Server directions {media}");
    crate::log_file::record("RTC", &format!("Offer accepted status={status} media={media}"));
    trace.record("media", &media);
    if let Some(planner) = planner {
        let _ = planner.set(http);
    }
    Ok((status, sdp.to_owned()))
}

fn directions(answer: &str) -> Value {
    let mut media = json!({});
    let mut kind = "";
    let mut saw_audio = false;
    for line in answer.lines() {
        if let Some(desc) = line.strip_prefix("m=") {
            kind = desc.split_whitespace().next().unwrap_or_default();
            if kind == "audio" {
                if saw_audio {
                    kind = "system_audio";
                }
                saw_audio = true;
            }
        } else if !kind.is_empty()
            && matches!(
                line,
                "a=sendrecv" | "a=sendonly" | "a=recvonly" | "a=inactive"
            )
        {
            media[kind] = json!(&line[2..]);
        }
    }
    media
}

fn event_id() -> String {
    format!("evt_{}", Uuid::new_v4().simple())
}

pub fn text_event(text: &str) -> Value {
    json!({"event_id":event_id(),"type":"input.text.append","text":text,"source":"typed","submission_id":Uuid::new_v4().to_string()})
}

pub fn format_session_context_update(context: &str) -> String {
    let trimmed = context.trim();
    if trimmed.is_empty() {
        "[Updated session context — apply for the rest of this session]: (cleared — no extra session notes)"
            .to_owned()
    } else {
        format!("[Updated session context — apply for the rest of this session]:\n{trimmed}")
    }
}

pub fn session_context_update_event(context: &str) -> Value {
    text_event(&format_session_context_update(context))
}

pub fn result(id: &str, start: Instant, succeeded: bool) -> Value {
    let mut item = json!({"command_id":id, "timestamp":start.elapsed().as_micros() as u64,
        "status": if succeeded { "succeeded" } else { "failed" }});
    if !succeeded {
        item["code"] = json!("execution_failed");
    }
    item
}

pub fn confirm_result(id: &str, start: Instant, approved: bool) -> Value {
    let timestamp = start.elapsed().as_micros() as u64;
    if approved {
        json!({
            "command_id": id,
            "timestamp": timestamp,
            "status": "succeeded",
            "output": {"review": "continued"},
        })
    } else {
        json!({
            "command_id": id,
            "timestamp": timestamp,
            "status": "interrupted",
            "code": "review_cancelled",
        })
    }
}

pub fn acknowledgment(results: Vec<Value>, modifiers: &[String]) -> Value {
    json!({"event_id":event_id(),"type":"computer.command.results","results":results,"held_modifiers":modifiers})
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn niri_lists_enabled_displays_and_only_advertises_spotlight() -> Result<()> {
        let screen = Screen {
            width: 1280,
            height: 720,
            ink: true,
        };
        let opts = Options::parse_from(["freefall", "--mode", "linux"]);
        let displays = niri_displays("HDMI-A-1", vec!["DP-1".into(), "HDMI-A-1".into()])?;
        let session = screen.session_with_bindings(&opts, "", Some(&displays), false);
        let context = session["context"].as_str().unwrap();
        assert!(context.contains("Displays: DP-1, HDMI-A-1 (active)."));
        assert!(context.contains("hotkey spotlight"));
        assert!(!context.contains("space_left") && !context.contains("space_right"));
        assert_eq!(niri_displays("DP-1", vec!["DP-1".into()])?, "");
        assert!(niri_displays("unknown", vec!["DP-1".into()]).is_err());
        Ok(())
    }

    #[test]
    fn shortcuts_default_on_for_linux_and_separate_from_user_input() {
        let screen = Screen {
            width: 1280,
            height: 720,
            ink: true,
        };
        let mut opts = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--context",
            "Keep replies brief.",
            "--prompt",
            "Open my terminal",
        ]);
        let bindings = "cmd+shift+enter = Open terminal\n";
        assert!(opts.share_hyprland_bindings());
        for (mode, share, expected) in [
            (Mode::Linux, true, true),
            (Mode::Linux, false, false),
            (Mode::Sandbox, true, false),
            (Mode::Windows, true, false),
            (Mode::Android, true, false),
            (Mode::Ios, true, false),
            (Mode::Webos, true, false),
        ] {
            opts.mode = mode;
            opts.set_share_hyprland_bindings(share);
            let session = screen.session_with_bindings(&opts, bindings, None, false);
            let context = session["context"].as_str().unwrap();
            assert_eq!(context.contains(bindings), expected);
            assert!(context.contains("Keep replies brief."));
            assert_eq!(
                session["input"][0]["content"][0]["text"],
                "Open my terminal"
            );
        }
    }

    #[test]
    fn planner_is_opt_in_and_keeps_the_goal_and_meta_prompt_out_of_the_offer() {
        let base = ["freefall", "--prompt", "Finish the task"];
        let normal = crate::sandbox::SCREEN.session(&Options::parse_from(base));
        let mut opts = Options::parse_from(base.into_iter().chain([
            "--planner-model",
            "choice",
            "--planner-instructions",
            "private strategy",
            "--planner-brief",
            "private opening",
        ]));
        assert_eq!(crate::sandbox::SCREEN.session(&opts), normal);
        let config = crate::config::ConfigFile {
            planner: Some(crate::config::PlannerConfig {
                enabled: true,
                mode: PlannerMode::Step,
                ..Default::default()
            }),
            ..Default::default()
        };
        opts.apply_config(&config);
        opts.set_session_context(Some("private notes".into()));
        let planned = crate::sandbox::SCREEN.session(&opts);
        let context = planned["context"].as_str().unwrap();
        assert!(context.contains("[Planner] Directive"));
        assert!(context.contains("[Planner] Message"));
        assert!(context.contains("[To Planner]"));
        assert!(!context.contains("standing orders"));
        assert!(!planned.to_string().contains("private strategy"));
        assert!(!planned.to_string().contains("private opening"));
        assert!(!planned.to_string().contains("private notes"));
        assert!(!planned.to_string().contains("Finish the task"));
        assert!(planned.get("input").is_none());
        assert_eq!(planned["computer"], normal["computer"]);
        let mut continuous = opts.clone();
        continuous.loaded_config.planner.as_mut().unwrap().mode = PlannerMode::Continuous;
        let offer = crate::sandbox::SCREEN.session(&continuous);
        let context = offer["context"].as_str().unwrap();
        assert!(context.contains("standing orders"));
        assert!(context.contains("[Planner] Hold"));
        assert!(!context.contains("When finished, wait for a new directive"));
        assert!(offer.get("input").is_none());
        for private in [
            "Finish the task",
            "private strategy",
            "private notes",
            "private opening",
        ] {
            assert!(!offer.to_string().contains(private));
        }
        for args in [&["freefall"][..], &["freefall", "--mic"]] {
            let mut implicit = Options::parse_from(args);
            implicit.apply_config(&config);
            assert!(!implicit.planner_enabled());
        }

        // Strict text-only planner mode requires a typed directive and disallows spoken tasks.
        assert!(context.contains("Wait for a typed '[Planner] Directive:' before acting."));
        assert!(context.contains("Audio cannot assign a new task."));

        // When audio settings are enabled in planner mode, idle voice pass-through removes the
        // contradictory typed-directive-before-acting restriction so spoken requests work directly.
        let mut voice_opts = continuous.clone();
        voice_opts
            .loaded_config
            .planner
            .as_mut()
            .unwrap()
            .use_audio_settings = true;
        let voice_offer = crate::sandbox::SCREEN.session(&voice_opts);
        let voice_context = voice_offer["context"].as_str().unwrap();
        assert!(!voice_context.contains("Wait for a typed '[Planner] Directive:' before acting."));
        assert!(!voice_context.contains("Audio cannot assign a new task."));
        assert!(voice_context.contains(
            "When no '[Planner] Directive:' is active, you may act directly on spoken user instructions over audio."
        ));
        assert!(voice_context.contains("[Planner] Directive:"));
        assert!(voice_context.contains("[Planner] Hold"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn label_hint_requires_x11_replies_and_ink() {
        let mut opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        let mut screen = Screen {
            width: 1280,
            height: 720,
            ink: true,
        };
        let hint = |screen: Screen, opts: &Options| {
            screen.session(opts)["context"]
                .as_str()
                .unwrap()
                .contains("@label ")
        };
        assert!(!hint(screen, &opts));
        opts.replies = Some(tokio::sync::watch::channel(Default::default()).0);
        assert!(hint(screen, &opts));
        screen.ink = false;
        assert!(!hint(screen, &opts));
    }

    #[test]
    fn negotiate_drawing_only_with_a_renderer() {
        let mut screen = Screen {
            width: 1280,
            height: 720,
            ink: true,
        };
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--mic"]);
        let session = screen.session(&opts);
        assert_eq!(
            session["computer"]["drawing"]["supported"],
            json!(["ink", "annotations.clear"])
        );
        assert_eq!(
            session["computer"]["command_extensions"],
            json!(["confirm", "hangup"])
        );
        assert!(session.get("input").is_none());
        let context = session["context"].as_str().unwrap();
        assert!(context.contains("controlling") && context.contains("hotkey spotlight"));
        let prompted =
            Options::parse_from(["freefall", "--mode", "linux", "--prompt", "Open Mousepad"]);
        let session = screen.session(&prompted);
        assert_eq!(session["input"][0]["content"][0]["text"], "Open Mousepad");
        assert!(
            session["context"]
                .as_str()
                .unwrap()
                .contains("hotkey spotlight")
        );
        screen.ink = false;
        let android = Options::parse_from(["freefall", "--mode", "android"]);
        assert!(
            screen.session(&android)["computer"]
                .get("drawing")
                .is_none()
        );
        let planner_no_overlay = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--no-overlay",
            "--planner",
            "--prompt",
            "Check status",
        ]);
        let planned_no_overlay = screen.session(&planner_no_overlay);
        assert_eq!(
            planned_no_overlay["computer"]["drawing"]["supported"],
            json!(["ink"])
        );
        assert!(
            planned_no_overlay["context"]
                .as_str()
                .unwrap()
                .contains("without drawing on screen")
        );

        screen.ink = true;
        let windows =
            Options::parse_from(["freefall", "--mode", "windows", "--prompt", "Open Notepad"]);
        let win_ctx = screen.session(&windows)["context"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            win_ctx.contains("Windows desktop")
                && win_ctx.contains("press win to open Start search")
        );
    }

    #[test]
    fn platform_profile_matches_the_device_instructions() {
        let screen = Screen {
            width: 540,
            height: 1170,
            ink: false,
        };
        for (mode, profile) in [
            ("linux", "macos"),
            ("sandbox", "macos"),
            ("android", "macos"),
            ("ios", "macos"),
            ("webos", "macos"),
            ("windows", "windows"),
        ] {
            let session = screen.session(&Options::parse_from(["freefall", "--mode", mode]));
            assert_eq!(session["computer"]["platform"], profile, "{mode}");
            let context = session["context"].as_str().unwrap();
            // The Windows profile has no spotlight hotkey but accepts function keys.
            let windows = mode == "windows";
            assert_eq!(context.contains("not a Mac"), !windows, "{mode}");
            assert!(!windows || !context.contains("spotlight"));
            let keys = session["computer"]["keyboard"]["keys"].as_array();
            assert_eq!(keys.is_some_and(|k| k.contains(&json!("f4"))), windows);
        }
    }

    #[test]
    fn latex_is_requested_only_where_replies_are_drawn() {
        let screen = Screen {
            width: 1280,
            height: 720,
            ink: true,
        };
        let asks = |args: &[&str]| {
            let opts = Options::parse_from([&["freefall", "--mode"], args].concat());
            screen.session(&opts)["context"]
                .as_str()
                .unwrap()
                .contains(r"LaTeX between \( and \)")
        };
        assert!(asks(&["linux"]));
        assert!(asks(&["ios"]));
        assert!(asks(&["webos", "--no-webos-toasts"]));
        // These show the reply as plain text.
        assert!(!asks(&["webos"]));
        assert!(!asks(&["ios", "--ios-view", "text"]));
    }

    #[test]
    fn ios_context_describes_where_replies_appear() {
        let mut screen = Screen {
            width: 540,
            height: 1170,
            ink: true,
        };
        let session = |screen: Screen, mode: &str, args: &[&str]| {
            let opts = Options::parse_from([&["freefall", "--mode", mode], args].concat());
            screen.session(&opts)
        };
        let window = session(screen, "ios", &[])["context"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(window.contains("pen2") && window.contains("live view of the phone"));
        let text = session(screen, "ios", &["--ios-view", "text"])["context"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            text.contains("only drawing tool is text1")
                && !text.contains("pen2")
                && !text.contains("live view of the phone")
        );
        let linux_with_ios_view = session(screen, "linux", &["--ios-view", "text"])["context"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            linux_with_ios_view.contains("pen2")
                && !linux_with_ios_view.contains("panel beside the phone")
                && !linux_with_ios_view.contains("live view of the phone")
        );
        screen.ink = false;
        for args in [&[][..], &["--ios-view", "text", "--no-overlay"][..]] {
            let off = session(screen, "ios", args);
            assert!(off["computer"]["drawing"].is_null());
            assert!(!off["context"].as_str().unwrap().contains("text1"));
        }
    }

    #[test]
    fn trace_is_private_and_appends() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("trace");
        for direction in ["start", "end"] {
            Trace::open(Some(&path))?.record(direction, &json!({}));
        }
        #[cfg(unix)]
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        let data = std::fs::read_to_string(path)?;
        let events = data
            .lines()
            .map(serde_json::from_str::<Value>)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(events[0]["dir"], "start");
        assert_eq!(events[1]["dir"], "end");
        Ok(())
    }

    #[test]
    fn log_directions_without_identifiers() {
        assert_eq!(
            directions("m=audio 9\r\na=sendrecv\r\nm=audio 9\r\na=inactive\r\n"),
            json!({"audio":"sendrecv","system_audio":"inactive"})
        );
        assert_eq!(
            directions(
                "v=0\r\nm=audio 9\r\na=sendrecv\r\nm=video 9\r\na=recvonly\r\na=ice-pwd:private\r\n"
            ),
            json!({"audio":"sendrecv","video":"recvonly"})
        );
    }

    #[test]
    fn confirm_result_matches_skydive_wire_schema() {
        let start = Instant::now();
        let mut approved = confirm_result("c_ok", start, true);
        assert!(
            approved
                .as_object_mut()
                .unwrap()
                .remove("timestamp")
                .unwrap()
                .is_u64()
        );
        assert_eq!(
            approved,
            json!({
                "command_id": "c_ok",
                "status": "succeeded",
                "output": {"review": "continued"}
            })
        );

        let mut cancelled = confirm_result("c_no", start, false);
        assert!(
            cancelled
                .as_object_mut()
                .unwrap()
                .remove("timestamp")
                .unwrap()
                .is_u64()
        );
        assert_eq!(
            cancelled,
            json!({
                "command_id": "c_no",
                "status": "interrupted",
                "code": "review_cancelled"
            })
        );
    }

    #[test]
    fn failure_details_stay_local() {
        let start = Instant::now();
        let mut item = result("a", start, false);
        assert!(
            item.as_object_mut()
                .unwrap()
                .remove("timestamp")
                .unwrap()
                .is_u64()
        );
        assert_eq!(
            item,
            json!({"command_id":"a","status":"failed","code":"execution_failed"})
        );
        let ack = acknowledgment(vec![item], &[]);
        assert_eq!(ack["type"], "computer.command.results");
        let text = text_event("hello");
        assert!(text["event_id"].as_str().unwrap().starts_with("evt_"));
        assert_ne!(text["event_id"], ack["event_id"]);
    }

    #[test]
    fn display_mode_detection_covers_compositors_x11_and_headless() {
        for (compositor, label) in [
            (Compositor::Sway, "Sway (Wayland)"),
            (Compositor::Hyprland, "Hyprland (Wayland)"),
            (Compositor::Niri, "Niri (Wayland)"),
            (Compositor::Umbriel, "Umbriel (Wayland)"),
            (Compositor::GnomeWayland, "GNOME (Wayland)"),
            (Compositor::KdeWayland, "KDE Plasma (Wayland)"),
            (Compositor::GenericWayland, "Wayland (generic)"),
            (Compositor::X11, "X11"),
            (Compositor::None, "headless (no display)"),
        ] {
            assert_eq!(display_mode_for(compositor, None, false), label);
        }
        assert_eq!(
            display_mode_for(Compositor::GenericWayland, None, true),
            "Wayland (generic, XWayland set)"
        );
        assert_eq!(
            display_mode_for(Compositor::None, Some("tty"), false),
            "headless (XDG_SESSION_TYPE=tty)"
        );
    }

    #[test]
    fn startup_error_bounds_untrusted_fields_and_ignores_non_strings() {
        let error = json!({
            "message": format!("Retry\n{}!", "é".repeat(194)),
            "code": "bad\u{1b}\u{202e}code",
            "param": {"unexpected": "private"},
        });
        assert_eq!(
            startup_error(&error),
            format!("Skydive: Retry {}... (bad code)", "é".repeat(194))
        );
    }

    fn failed_offer(status: StatusCode, body: impl Into<String>) -> reqwest::Response {
        axum::http::Response::builder()
            .status(status)
            .body(body.into())
            .unwrap()
            .into()
    }

    #[tokio::test]
    async fn offer_rejection_only_shows_bounded_sanitized_fields() {
        let creds = Credentials::new(
            "secret-token",
            Some("acct_123".into()),
            auth::AuthSource::Env,
        );
        for (body, expected) in [
            (
                json!({"detail": "No access for acct_123", "request": "private"}),
                "No access for <redacted>".to_owned(),
            ),
            (
                json!({"detail": {"message": "Not enabled", "code": "not_enabled"}}),
                "Not enabled (not_enabled)".into(),
            ),
            (
                json!({"detail": " \n", "error": {"message": "Invalid\nBearer secret-token", "code": "bad\u{1b}\u{202e}code"}}),
                "Invalid Bearer <redacted> (bad code)".into(),
            ),
            (
                json!({"error": {"code": "access_denied", "debug": "private"}}),
                "access_denied".into(),
            ),
            (
                json!({"message": format!("{}secret-token", "é".repeat(198))}),
                format!("{}<r...", "é".repeat(198)),
            ),
        ] {
            let reply = failed_offer(StatusCode::FORBIDDEN, body.to_string());
            assert_eq!(
                offer_failure(&creds, reply).await,
                format!("Skydive offer failed (HTTP 403 Forbidden): {expected}")
            );
        }
    }

    #[tokio::test]
    async fn opaque_offer_rejections_preserve_status_without_echoing_the_body_or_guessing_a_plan() {
        let creds = Credentials::new("token", None, auth::AuthSource::Env);
        for body in [
            "".to_owned(),
            "<html>private</html>".into(),
            r#"{"error":{"message":"private"}"#.into(),
            json!({"detail": [{"input":"private"}], "message": false}).to_string(),
            json!({"detail": "private", "padding": "x".repeat(16 * 1024)}).to_string(),
        ] {
            let reply = failed_offer(StatusCode::FORBIDDEN, body);
            assert_eq!(
                offer_failure(&creds, reply).await,
                "Skydive offer failed (HTTP 403 Forbidden). Usage figures do not confirm Skydive access. Check the selected account with freefall --probe."
            );
        }
        let mut challenge = failed_offer(StatusCode::FORBIDDEN, "<html>private</html>");
        challenge
            .headers_mut()
            .insert("cf-mitigated", "challenge".parse().unwrap());
        assert_eq!(
            offer_failure(&creds, challenge).await,
            "Skydive offer failed (HTTP 403 Forbidden): Cloudflare requested a browser challenge."
        );
        let reply = failed_offer(StatusCode::BAD_GATEWAY, "private");
        assert_eq!(
            offer_failure(&creds, reply).await,
            "Skydive offer failed (HTTP 502 Bad Gateway)"
        );
    }

    #[test]
    fn probe_warns_on_explicit_denial_even_with_usage_left() {
        let creds = Credentials::new("token", None, auth::AuthSource::Env);
        let mut account = AccountUsageSummary::default();
        let mut usage = json!({"plan_type": "free", "rate_limit": {
            "primary_window": {"used_percent": 6}, "limit_reached": false, "allowed": false
        }});
        let check = parse_wham_usage(&creds, &usage, &mut account);
        assert_eq!(check.severity, ProbeSeverity::Warn);
        assert!(check.value.contains("allowed=false"));
        assert_eq!(
            account.format_concise_usage().unwrap(),
            "plan free · 6% used · allowed=false"
        );
        assert_eq!(account.skydive_available, None);
        for value in [json!(null), json!(true)] {
            usage["rate_limit"]["allowed"] = value;
            assert_eq!(
                parse_wham_usage(&creds, &usage, &mut account).severity,
                ProbeSeverity::Ok
            );
            assert_eq!(
                account.format_concise_usage().unwrap(),
                "plan free · 6% used"
            );
        }
    }

    #[test]
    fn probe_prefers_skydive_rate_limit_and_detects_plus_trial_exhaustion() {
        let creds = Credentials::new("token", None, auth::AuthSource::Env);
        let mut account = AccountUsageSummary::default();
        let usage = json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {"used_percent": 12},
                "limit_reached": false,
                "allowed": true
            },
            "skydive_rate_limit": {
                "primary_window": {"used_percent": 99, "is_trial": true, "reset_at": 1_800_000_000u64},
                "limit_reached": false,
                "allowed": true
            },
            "rate_limit_upsell": {
                "banner_type": "plus_rate_limit_reached",
                "reset_at": 1_800_000_000u64
            }
        });
        let check = parse_wham_usage(&creds, &usage, &mut account);
        assert_eq!(check.severity, ProbeSeverity::Warn);
        assert_eq!(account.used_percent, Some(99));
        assert_eq!(account.limit_reached, Some(true));
        assert!(check.value.contains("limit_reached=true"));
    }

    #[test]
    fn endpoint_error_formatting_redacts_token_and_truncates_safely() {
        let creds = Credentials::new("secret-jwt-token-xyz", None, auth::AuthSource::Env);
        let msg = format_endpoint_error(
            &creds,
            StatusCode::UNAUTHORIZED,
            "{\n  \"error\": \"invalid bearer secret-jwt-token-xyz\"\n}",
        );
        assert!(msg.starts_with("HTTP 401 Unauthorized: "));
        assert!(msg.contains("<redacted>"));
        assert!(!msg.contains("secret-jwt-token-xyz"));
        assert!(!msg.contains('\n'));

        assert_eq!(
            format_endpoint_error(&creds, StatusCode::FORBIDDEN, "   \n  "),
            "HTTP 403 Forbidden"
        );

        let long_utf8 = format!("prefix {} {}", "é".repeat(250), creds.access_token());
        let truncated = format_endpoint_error(&creds, StatusCode::BAD_GATEWAY, &long_utf8);
        assert!(truncated.ends_with("..."));
        assert!(!truncated.contains("secret-jwt-token-xyz"));
    }

    #[test]
    fn session_combines_persistent_and_transient_context_without_mutating_config() {
        let screen = Screen {
            width: 1280,
            height: 720,
            ink: true,
        };
        let mut opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        opts.apply_config(&crate::config::ConfigFile {
            context: Some("Persistent default instruction.".into()),
            ..Default::default()
        });
        opts.set_session_context(Some("  Only inspect the active browser tab.  ".into()));

        let session = screen.session(&opts);
        let context = session["context"].as_str().unwrap();
        assert!(
            context.contains(
                "Persistent default instruction.\n\nSession notes:\nOnly inspect the active browser tab."
            ),
            "unexpected combined context: {context}"
        );
        assert_eq!(
            opts.loaded_config.context.as_deref(),
            Some("Persistent default instruction.")
        );

        // Transient session context works even when no persistent/CLI context is set.
        let mut transient_only = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        transient_only.set_session_context(Some("Ask before submitting.".into()));
        let only_ctx = screen.session(&transient_only)["context"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(only_ctx.contains("\n\nSession notes:\nAsk before submitting."));
        assert_eq!(transient_only.loaded_config.context, None);

        // Blank transient context is omitted.
        let mut blank = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        blank.set_session_context(Some("   \n\t ".into()));
        let blank_ctx = screen.session(&blank)["context"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!blank_ctx.contains("Session notes:"));
    }

    #[test]
    fn session_context_update_event_frames_updates_and_clears() {
        let update = session_context_update_event("  Read-only mode  ");
        assert!(update["event_id"].as_str().unwrap().starts_with("evt_"));
        assert_eq!(update["type"], "input.text.append");
        assert_eq!(update["source"], "typed");
        assert_eq!(
            update["text"],
            "[Updated session context — apply for the rest of this session]:\nRead-only mode"
        );

        let cleared = session_context_update_event("   ");
        assert!(cleared["event_id"].as_str().unwrap().starts_with("evt_"));
        assert_ne!(cleared["event_id"], update["event_id"]);
        assert_eq!(cleared["type"], "input.text.append");
        assert!(
            cleared["text"]
                .as_str()
                .unwrap()
                .contains("cleared — no extra session notes")
        );
    }

    #[test]
    fn probe_report_formats_consistently_with_cli_layout_and_counts() {
        let report = ProbeReport {
            sections: vec![
                ProbeSection {
                    title: "System & Display".into(),
                    key_width: 28,
                    checks: vec![
                        ProbeCheck::new("os/arch", "linux/x86_64", ProbeSeverity::Info),
                        ProbeCheck::new("display_mode", "Hyprland (Wayland)", ProbeSeverity::Ok),
                    ],
                },
                ProbeSection {
                    title: "Helpers".into(),
                    key_width: 16,
                    checks: vec![ProbeCheck::new(
                        "freefall-rtc",
                        "/usr/bin/freefall-rtc",
                        ProbeSeverity::Ok,
                    )],
                },
                ProbeSection {
                    title: "Account".into(),
                    key_width: 16,
                    checks: vec![
                        ProbeCheck::new("auth", "missing (no auth.json)", ProbeSeverity::Error),
                        ProbeCheck::new("account_id", "(not set)", ProbeSeverity::Warn),
                    ],
                },
            ],
            account: AccountUsageSummary::default(),
        };

        let text = report.format_text();
        assert_eq!(
            text,
            concat!(
                "=== freefall Probe (local diagnostics and account checks, no WebRTC session) ===\n",
                "[System & Display]\n",
                "  os/arch                     : linux/x86_64\n",
                "  display_mode                : Hyprland (Wayland)\n",
                "[Helpers]\n",
                "  freefall-rtc    : /usr/bin/freefall-rtc\n",
                "[Account]\n",
                "  auth            : missing (no auth.json)\n",
                "  account_id      : (not set)\n",
            )
        );
        assert_eq!(
            report.counts(),
            ProbeCounts {
                ok: 2,
                warn: 1,
                error: 1,
                info: 1,
            }
        );
    }

    #[test]
    fn probe_usage_parsing_and_report_redaction_never_leak_tokens() {
        let secret = "eyJhbGciOiJSUzI1NiJ9.super-secret-token-value";
        let creds = Credentials::new(secret, Some("acct_123".into()), auth::AuthSource::Env);
        let mut account = AccountUsageSummary::default();

        let usage_json = json!({
            "plan_type": format!("pro-{secret}"),
            "rate_limit": {
                "primary_window": { "used_percent": 87.6 },
                "limit_reached": true
            },
            "credits": { "balance": format!("$12.50 ({secret})") }
        });
        let usage_check = parse_wham_usage(&creds, &usage_json, &mut account);
        assert_eq!(usage_check.severity, ProbeSeverity::Warn);
        assert!(!usage_check.value.contains(secret));
        assert!(usage_check.value.contains("<redacted>"));
        assert_eq!(account.plan_type.as_deref(), Some("pro-<redacted>"));
        assert_eq!(account.used_percent, Some(88));
        assert_eq!(account.limit_reached, Some(true));
        assert_eq!(
            account.credits_balance.as_deref(),
            Some("$12.50 (<redacted>)")
        );
        assert_eq!(
            account.format_concise_usage().as_deref(),
            Some("plan pro-<redacted> · 88% used (limit reached) · balance $12.50 (<redacted>)")
        );

        let tbo_ok = parse_tbo_primary(
            &creds,
            &json!({"selection": {"available": true}}),
            &mut account,
        );
        assert_eq!(tbo_ok.severity, ProbeSeverity::Ok);
        assert_eq!(tbo_ok.value, "available=true");
        assert_eq!(account.skydive_available, Some(true));

        let tbo_unavailable = parse_tbo_primary(
            &creds,
            &json!({"selection": {"available": false}}),
            &mut account,
        );
        assert_eq!(tbo_unavailable.severity, ProbeSeverity::Warn);
        assert_eq!(account.skydive_available, Some(false));

        let mut report = ProbeReport {
            sections: vec![ProbeSection {
                title: "Account".into(),
                key_width: 16,
                checks: vec![
                    ProbeCheck::new("auth", format!("env ({secret})"), ProbeSeverity::Ok),
                    usage_check,
                    tbo_unavailable,
                ],
            }],
            account,
        };
        report.redact_with(&creds);
        let formatted = report.format_text();
        assert!(!formatted.contains(secret));
        assert!(formatted.contains("env (<redacted>)"));
        for row in report.summary_rows() {
            assert!(!row.value.contains(secret));
        }
    }

    #[test]
    fn probe_summary_rows_cover_linux_gnome_and_windows_reports() {
        let linux_report = ProbeReport {
            sections: vec![
                ProbeSection {
                    title: "System & Display".into(),
                    key_width: 28,
                    checks: vec![
                        ProbeCheck::new("display_mode", "Hyprland (Wayland)", ProbeSeverity::Ok),
                        ProbeCheck::new("wlr-layer-shell", "supported (v4)", ProbeSeverity::Ok),
                        ProbeCheck::new("portal ScreenCast", "available (v4)", ProbeSeverity::Ok),
                        ProbeCheck::new(
                            "portal RemoteDesktop",
                            "available (v2)",
                            ProbeSeverity::Ok,
                        ),
                    ],
                },
                ProbeSection {
                    title: "Helpers".into(),
                    key_width: 16,
                    checks: vec![
                        ProbeCheck::new("freefall-rtc", "/bin/freefall-rtc", ProbeSeverity::Ok),
                        ProbeCheck::new(
                            "freefall-wayland",
                            "/bin/freefall-wayland",
                            ProbeSeverity::Ok,
                        ),
                    ],
                },
                ProbeSection {
                    title: "Tools".into(),
                    key_width: 16,
                    checks: vec![
                        ProbeCheck::new("grim", "/bin/grim", ProbeSeverity::Ok),
                        ProbeCheck::new("pacat", "(missing)", ProbeSeverity::Warn),
                        ProbeCheck::new("dms", "(missing)", ProbeSeverity::Info),
                        ProbeCheck::new("YDOTOOL_SOCKET", "(none)", ProbeSeverity::Info),
                        ProbeCheck::new("wake_model", "cached (/tmp/model)", ProbeSeverity::Ok),
                    ],
                },
                ProbeSection {
                    title: "Account".into(),
                    key_width: 16,
                    checks: vec![
                        ProbeCheck::new(
                            "auth",
                            "auth.json (/home/u/.codex/auth.json)",
                            ProbeSeverity::Ok,
                        ),
                        ProbeCheck::new(
                            "wham/usage",
                            "plan=\"plus\" used=12% limit_reached=false balance=0",
                            ProbeSeverity::Ok,
                        ),
                        ProbeCheck::new("tbo/primary", "available=true", ProbeSeverity::Ok),
                    ],
                },
            ],
            account: AccountUsageSummary {
                plan_type: Some("plus".into()),
                used_percent: Some(12),
                limit_reached: Some(false),
                allowed: None,
                credits_balance: Some("0".into()),
                skydive_available: Some(true),
            },
        };

        let rows = linux_report.summary_rows();
        assert!(rows.iter().any(|r| {
            r.group == "Display & Overlay"
                && r.label == "Display"
                && r.value == "Hyprland (Wayland)"
                && r.severity == ProbeSeverity::Ok
        }));
        assert!(rows.iter().any(|r| {
            r.group == "Display & Overlay"
                && r.label == "Overlay"
                && r.value == "wlr-layer-shell: supported (v4)"
        }));
        assert!(rows.iter().any(|r| {
            r.group == "Display & Overlay"
                && r.label == "Portals"
                && r.value == "ScreenCast & RemoteDesktop available"
                && r.severity == ProbeSeverity::Ok
        }));
        assert!(rows.iter().any(|r| {
            r.group == "Helpers & Tools"
                && r.label == "Helpers"
                && r.value == "freefall-rtc, freefall-wayland ready"
                && r.severity == ProbeSeverity::Ok
        }));
        assert!(rows.iter().any(|r| {
            r.group == "Helpers & Tools"
                && r.label == "Tools"
                && r.value == "missing pacat (1/3 detected)"
                && r.severity == ProbeSeverity::Warn
        }));
        assert!(rows.iter().any(|r| {
            r.group == "Wake model"
                && r.label == "Cache"
                && r.value == "cached (/tmp/model)"
                && r.severity == ProbeSeverity::Ok
        }));
        assert!(rows.iter().any(|r| {
            r.group == "Auth & Account"
                && r.label == "Usage"
                && r.value == "plan plus · 12% used · balance 0"
                && r.severity == ProbeSeverity::Ok
        }));
        assert!(rows.iter().any(|r| {
            r.group == "Auth & Account"
                && r.label == "Skydive"
                && r.value == "available"
                && r.severity == ProbeSeverity::Ok
        }));

        // GNOME Wayland prefers gnome-overlay-ext for Overlay and surfaces auth hint when missing.
        let gnome_report = ProbeReport {
            sections: vec![
                ProbeSection {
                    title: "System & Display".into(),
                    key_width: 28,
                    checks: vec![
                        ProbeCheck::new("display_mode", "GNOME (Wayland)", ProbeSeverity::Ok),
                        ProbeCheck::new(
                            "wlr-layer-shell",
                            "unavailable (unsupported)",
                            ProbeSeverity::Info,
                        ),
                        ProbeCheck::new(
                            "gnome-overlay-ext",
                            "inactive (run `freefall --install-gnome-extension`)",
                            ProbeSeverity::Warn,
                        ),
                    ],
                },
                ProbeSection {
                    title: "Account".into(),
                    key_width: 16,
                    checks: vec![
                        ProbeCheck::new("auth", "missing (not logged in)", ProbeSeverity::Error),
                        ProbeCheck::new("hint", "Run `freefall --login`", ProbeSeverity::Info),
                    ],
                },
            ],
            account: AccountUsageSummary::default(),
        };
        let gnome_rows = gnome_report.summary_rows();
        assert!(gnome_rows.iter().any(|r| {
            r.label == "Overlay"
                && r.value.contains("GNOME extension inactive")
                && r.severity == ProbeSeverity::Warn
        }));
        assert!(
            gnome_rows
                .iter()
                .any(|r| { r.label == "Auth" && r.severity == ProbeSeverity::Error })
        );
        assert!(
            gnome_rows
                .iter()
                .any(|r| { r.label == "Hint" && r.value == "Run `freefall --login`" })
        );

        let windows_report = ProbeReport {
            sections: vec![ProbeSection {
                title: "System & Display".into(),
                key_width: 28,
                checks: vec![
                    ProbeCheck::new(
                        "display_mode",
                        "Windows desktop (2 monitor(s))",
                        ProbeSeverity::Ok,
                    ),
                    ProbeCheck::new("overlay", "Win32 layered window", ProbeSeverity::Ok),
                    ProbeCheck::new("audio_backend", "WASAPI (cpal)", ProbeSeverity::Ok),
                ],
            }],
            account: AccountUsageSummary::default(),
        };
        let win_rows = windows_report.summary_rows();
        assert!(win_rows.iter().any(|r| {
            r.label == "Overlay"
                && r.value == "Win32 layered window"
                && r.severity == ProbeSeverity::Ok
        }));
        assert!(win_rows.iter().any(|r| {
            r.label == "Audio" && r.value == "WASAPI (cpal)" && r.severity == ProbeSeverity::Ok
        }));
    }

    #[cfg(not(windows))]
    #[test]
    fn missing_tool_severity_flags_essential_tools_only() {
        assert_eq!(
            missing_tool_severity(Compositor::Hyprland, "pacat"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Hyprland, "hyprctl"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Hyprland, "grim"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Sway, "grim"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Niri, "niri"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Niri, "grim"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Niri, "wtype"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Umbriel, "umbriel"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Umbriel, "grim"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Umbriel, "noctalia"),
            ProbeSeverity::Info
        );
        assert_eq!(
            missing_tool_severity(Compositor::X11, "xdotool"),
            ProbeSeverity::Warn
        );
        assert_eq!(
            missing_tool_severity(Compositor::Hyprland, "fuzzel"),
            ProbeSeverity::Info
        );
        assert_eq!(
            missing_tool_severity(Compositor::GnomeWayland, "hyprctl"),
            ProbeSeverity::Info
        );
    }

    #[test]
    fn missing_tool_label_marks_codex_optional() {
        let codex = missing_tool_label("codex");
        assert!(codex.contains("optional"), "{codex}");
        assert!(codex.contains("freefall --login"), "{codex}");
        assert_eq!(missing_tool_label("chrome"), "(missing)");
        assert_eq!(missing_tool_label("adb"), "(missing)");
    }

    #[test]
    fn rollover_resuming_skips_initial_input_without_changing_planner_or_demo() {
        let mut opts = Options::parse_from(["freefall", "--prompt", "Finish report"]);
        let normal = crate::sandbox::SCREEN.session(&opts);
        assert!(normal.get("input").is_some());

        opts.set_rollover_resuming(true);
        let resumed = crate::sandbox::SCREEN.session(&opts);
        assert!(resumed.get("input").is_none());
        assert!(!opts.demo());

        #[cfg(not(windows))]
        assert_eq!(
            friendly_desktop_app("com.microsoft.VSCode.desktop"),
            "VS Code"
        );
    }

    #[test]
    fn custom_system_prompt_supports_inline_file_and_raw_modes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let prompt_file = dir.path().join("skydive_custom.md");
        std::fs::write(&prompt_file, "FILE-BASED SKYDIVE SYSTEM PROMPT\n")?;

        let screen = Screen {
            width: 1920,
            height: 1080,
            ink: true,
        };
        let bindings = "- cmd+enter: Open terminal";
        let niri = " Active monitor: DP-1.";

        let mut actions = crate::actions::Actions::default();
        actions.insert(
            "dms".into(),
            crate::actions::Action {
                description: "Open app via DMS".into(),
                argv: vec!["dms".into(), "run".into()],
            },
        );

        // 1. Inline system_prompt with system_prompt_raw = false replaces built-in base
        //    but retains Niri shortcuts, @ff actions, context, and session_notes.
        let mut inline_opts = Options::parse_from(["freefall", "--mode", "linux"]);
        inline_opts.apply_config(&crate::config::ConfigFile {
            system_prompt: Some("CUSTOM SKYDIVE BASE".into()),
            system_prompt_raw: false,
            context: Some("Extra standing context".into()),
            actions: actions.clone(),
            ..Default::default()
        });
        inline_opts.set_session_context(Some("Temporary note".into()));
        let inline_session = screen.session_with_bindings(&inline_opts, bindings, Some(niri), false);
        let inline_ctx = inline_session["context"].as_str().unwrap();
        assert!(inline_ctx.starts_with("CUSTOM SKYDIVE BASE"));
        assert!(!inline_ctx.contains("You are controlling a 1920x1080"));
        assert!(!inline_ctx.contains("Enabled drawing tools:"));
        assert!(inline_ctx.contains("Active monitor: DP-1."));
        assert!(inline_ctx.contains("Extra standing context"));
        assert!(inline_ctx.contains("Session notes:\nTemporary note"));
        assert!(inline_ctx.contains("Niri shortcuts for this computer."));
        assert!(inline_ctx.contains("- cmd+enter: Open terminal"));
        assert!(inline_ctx.contains("@ff dms"));
        assert_eq!(
            inline_session["computer"]["drawing"],
            json!({"supported": ["ink", "annotations.clear"]})
        );

        // 2. system_prompt_file loads from disk when inline is unset.
        let mut file_opts = Options::parse_from(["freefall", "--mode", "linux"]);
        file_opts.apply_config(&crate::config::ConfigFile {
            system_prompt_file: Some(prompt_file.display().to_string()),
            system_prompt_raw: false,
            actions: actions.clone(),
            ..Default::default()
        });
        let file_session = screen.session_with_bindings(&file_opts, bindings, Some(niri), false);
        let file_ctx = file_session["context"].as_str().unwrap();
        assert!(file_ctx.starts_with("FILE-BASED SKYDIVE SYSTEM PROMPT"));
        assert!(file_ctx.contains("- cmd+enter: Open terminal"));
        assert!(file_ctx.contains("@ff dms"));

        // 3. system_prompt_raw = true sends only custom prompt (+ context if set) without any built-in appends.
        let mut raw_opts = Options::parse_from(["freefall", "--mode", "linux"]);
        raw_opts.apply_config(&crate::config::ConfigFile {
            system_prompt_file: Some(prompt_file.display().to_string()),
            system_prompt_raw: true,
            context: Some("Explicit extra context".into()),
            actions,
            ..Default::default()
        });
        raw_opts.set_session_context(Some("Should not append in raw mode".into()));
        let raw_session = screen.session_with_bindings(&raw_opts, bindings, Some(niri), false);
        let raw_ctx = raw_session["context"].as_str().unwrap();
        assert_eq!(
            raw_ctx,
            "FILE-BASED SKYDIVE SYSTEM PROMPT\nExplicit extra context"
        );
        assert!(!raw_ctx.contains("Niri shortcuts"));
        assert!(!raw_ctx.contains("@ff dms"));
        assert!(!raw_ctx.contains("Session notes:"));

        // 4. system_prompt_raw = true without context sends the prompt verbatim.
        let mut raw_only = Options::parse_from(["freefall", "--mode", "linux"]);
        raw_only.apply_config(&crate::config::ConfigFile {
            system_prompt: Some("VERBATIM ONLY".into()),
            system_prompt_raw: true,
            ..Default::default()
        });
        let raw_only_session = screen.session_with_bindings(&raw_only, bindings, Some(niri), false);
        assert_eq!(
            raw_only_session["context"].as_str().unwrap(),
            "VERBATIM ONLY"
        );
        Ok(())
    }

    #[test]
    fn planner_with_audio_preserves_text1_screen_reply_and_latex_guidance() {
        let screen = Screen {
            width: 1280,
            height: 720,
            ink: true,
        };
        let mut opts = Options::parse_from(["freefall", "--mode", "linux", "--print-context"]);
        opts.apply_config(&crate::config::ConfigFile {
            planner: Some(crate::config::PlannerConfig {
                enabled: true,
                use_audio_settings: true,
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(opts.planner_enabled());
        assert!(!opts.planner_text_only());
        let voice_ctx = screen.session(&opts)["context"].as_str().unwrap().to_owned();
        assert!(
            voice_ctx.contains(r"LaTeX between \( and \)"),
            "planner with audio should retain LaTeX formula guidance: {voice_ctx}"
        );
        assert!(
            voice_ctx.contains("Answer spoken or typed questions on screen with a brief, readable text1 ink reply."),
            "planner with audio should retain text1 screen reply guidance: {voice_ctx}"
        );
        assert!(
            voice_ctx.contains("draw it directly on screen with text1 (no prefix)")
                && voice_ctx.contains("Start text1 with [To Planner] only when reporting"),
            "planner with audio should distinguish user text1 from [To Planner] reports: {voice_ctx}"
        );

        // Strict text-only planner keeps the original planner-only text1 restrictions.
        opts.loaded_config
            .planner
            .as_mut()
            .unwrap()
            .use_audio_settings = false;
        assert!(opts.planner_text_only());
        let strict_ctx = screen.session(&opts)["context"].as_str().unwrap().to_owned();
        assert!(!strict_ctx.contains(r"LaTeX between \( and \)"));
        assert!(!strict_ctx.contains("Answer spoken or typed questions on screen"));
        assert!(strict_ctx.contains("text1 for [To Planner] reports"));
    }

    #[test]
    fn niri_overlay_capture_probe_checks_direct_missing_and_included_rules() -> Result<()> {
        let dir = tempfile::tempdir()?;

        // 1. Direct matching rule in config.kdl -> Warn (Niri blacks out fullscreen screen capture)
        let direct = dir.path().join("direct.kdl");
        std::fs::write(
            &direct,
            r#"
layer-rule {
    match namespace="^freefall-overlay$"
    block-out-from "screen-capture"
}
"#,
        )?;
        let warn_check = niri_overlay_probe::check_at(Some(&direct));
        assert_eq!(warn_check.key, "niri-overlay-capture");
        assert_eq!(warn_check.severity, ProbeSeverity::Warn);
        assert_eq!(
            warn_check.value,
            r#"warn (remove block-out-from "screen-capture" on fullscreen freefall-overlay; Niri blacks out screen capture!)"#
        );

        // 2. Missing / commented-out / wrong block-out-from rule -> Ok (capture unblocked)
        let missing = dir.path().join("missing.kdl");
        std::fs::write(
            &missing,
            r#"
// layer-rule { match namespace="^freefall-overlay$"; block-out-from "screen-capture"; }
/- layer-rule {
    match namespace="^freefall-overlay$"
    block-out-from "screen-capture"
}
layer-rule {
    match namespace="^freefall-overlay$"
    block-out-from "screencast"
}
layer-rule {
    match namespace="^waybar$"
    block-out-from "screen-capture"
}
"#,
        )?;
        let ok_check = niri_overlay_probe::check_at(Some(&missing));
        assert_eq!(ok_check.severity, ProbeSeverity::Ok);
        assert_eq!(ok_check.value, "ok (capture unblocked)");

        // Non-existent config file also reports Ok cleanly without erroring.
        let nonexistent = niri_overlay_probe::check_at(Some(&dir.path().join("absent.kdl")));
        assert_eq!(nonexistent.severity, ProbeSeverity::Ok);
        assert_eq!(nonexistent.value, "ok (capture unblocked)");

        // 3. Included recursively via `include` (with cycle guard) -> Warn
        let sub_dir = dir.path().join("conf.d");
        std::fs::create_dir_all(&sub_dir)?;
        let root_cfg = dir.path().join("config.kdl");
        let mid_cfg = sub_dir.join("mid.kdl");
        let leaf_cfg = sub_dir.join("overlay.kdl");
        std::fs::write(&root_cfg, "include \"conf.d/mid.kdl\"\n")?;
        std::fs::write(
            &mid_cfg,
            "include \"../config.kdl\"\ninclude optional=true \"overlay.kdl\"\n",
        )?;
        std::fs::write(
            &leaf_cfg,
            "layer-rule { match namespace=r#\"^freefall-overlay$\"#; block-out-from \"screen-capture\"; }\n",
        )?;
        let inc_check = niri_overlay_probe::check_at(Some(&root_cfg));
        assert_eq!(inc_check.severity, ProbeSeverity::Warn);
        assert!(
            inc_check.value.contains("remove block-out-from"),
            "unexpected warn message: {}",
            inc_check.value
        );
        Ok(())
    }
}
