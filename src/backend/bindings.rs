use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::Result;
use serde_json::Value;

use super::{capture, keys};
use crate::{
    options::{Mode, Options},
    process::run,
};

const MAX_BYTES: usize = 128 * 1024;
const MAX_DESCRIPTION_LEN: usize = 512;
const MAX_INCLUDE_DEPTH: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NiriBindAction {
    Action(Vec<String>),
    Spawn(Vec<String>),
    SpawnSh(String),
}

#[derive(Clone, Debug, Default)]
pub(crate) struct NiriBindings {
    pub(crate) prompt_text: String,
    pub(crate) dispatch: HashMap<(u32, String), NiriBindAction>,
}

pub(crate) async fn discover(opts: &Options) -> Result<String> {
    if !opts.share_hyprland_bindings() || opts.mode != Mode::Linux {
        return Ok(String::new());
    }
    match capture::current_compositor() {
        capture::Compositor::Hyprland => {
            let data = run("hyprctl", &["-j", "binds"]).await?;
            Ok(shortcuts(serde_json::from_str(&data)?))
        }
        capture::Compositor::Niri => Ok(discover_niri().prompt_text),
        _ => Ok(String::new()),
    }
}

fn niri_config_path() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("niri/config.kdl"));
    }
    let home = env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".config/niri/config.kdl"))
}

pub(crate) fn discover_niri() -> NiriBindings {
    let Some(path) = niri_config_path() else {
        return NiriBindings::default();
    };
    let Ok(content) = fs::read_to_string(&path) else {
        return NiriBindings::default();
    };
    let mut visited = HashSet::new();
    visited.insert(fs::canonicalize(&path).unwrap_or_else(|_| path.clone()));
    parse_niri_config_inner(&content, path.parent(), &mut visited, 0)
}

#[cfg(test)]
pub(crate) fn parse_niri_config(content: &str, base_dir: Option<&Path>) -> NiriBindings {
    let mut visited = HashSet::new();
    parse_niri_config_inner(content, base_dir, &mut visited, 0)
}

pub(crate) fn normalize_niri_key(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("xf86")
        || lower.starts_with("mouse")
        || lower.starts_with("wheel")
        || lower.starts_with("touchpad")
        || lower.contains("scroll")
        || lower.contains("button")
    {
        return None;
    }
    let normalized = match lower.as_str() {
        "return" | "enter" | "\r" | "\n" => "enter",
        "space" | " " => "space",
        "page_up" | "pageup" => "page_up",
        "page_down" | "pagedown" => "page_down",
        "bracketleft" | "left_bracket" | "[" => "bracketleft",
        "bracketright" | "right_bracket" | "]" => "bracketright",
        "minus" | "-" | "_" => "minus",
        "equal" | "=" | "+" => "equal",
        "comma" | "," => "comma",
        "period" | "." => "period",
        "slash" | "/" | "?" => "slash",
        "esc" | "escape" => "escape",
        other => other,
    };
    if normalized.is_empty()
        || !normalized
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        || keys::key(normalized).is_none()
        || keys::modifier(normalized).is_ok()
    {
        return None;
    }
    Some(normalized.to_owned())
}

fn parse_niri_chord(chord: &str) -> Option<(u32, String)> {
    let parts: Vec<&str> = chord.split('+').collect();
    let (key_part, mod_parts) = parts.split_last()?;
    if mod_parts.is_empty() || key_part.is_empty() {
        return None;
    }
    let mut mask = 0u32;
    for &m in mod_parts {
        if m.is_empty() {
            return None;
        }
        let bit = match m.to_ascii_lowercase().as_str() {
            "mod" | "super" | "win" | "meta" => keys::SUPER_MASK,
            "ctrl" | "control" => 4,
            "alt" => 8,
            "shift" => 1,
            _ => return None,
        };
        mask |= bit;
    }
    if mask & keys::SUPER_MASK == 0 || mask & !(keys::SUPER_MASK | 1 | 4 | 8) != 0 {
        return None;
    }
    let key = normalize_niri_key(key_part)?;
    Some((mask, key))
}

fn format_chord(mask: u32, key: &str) -> String {
    let mut chord = String::from("cmd");
    for (bit, modifier) in [(4, "+ctrl"), (8, "+option"), (1, "+shift")] {
        if mask & bit != 0 {
            chord.push_str(modifier);
        }
    }
    chord.push('+');
    chord.push_str(key);
    chord
}

fn extract_dms_ipc_target<'a>(tokens: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let tokens: Vec<&str> = tokens.into_iter().collect();
    for window in tokens.windows(4) {
        let bin = Path::new(window[0].trim_matches(['"', '\'']))
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(window[0]);
        if bin.eq_ignore_ascii_case("dms")
            && window[1].eq_ignore_ascii_case("ipc")
            && window[2].eq_ignore_ascii_case("call")
        {
            let target = window[3]
                .trim_matches(|c: char| matches!(c, '"' | '\'' | ';'))
                .to_ascii_lowercase();
            if !target.is_empty() {
                return Some(target);
            }
        }
    }
    None
}

pub(crate) fn dms_ipc_target(action: &NiriBindAction) -> Option<String> {
    match action {
        NiriBindAction::Spawn(argv) => extract_dms_ipc_target(argv.iter().map(String::as_str)),
        NiriBindAction::SpawnSh(cmd) => extract_dms_ipc_target(cmd.split_whitespace()),
        NiriBindAction::Action(_) => None,
    }
}

fn is_dangerous_action(action: &NiriBindAction) -> bool {
    if matches!(dms_ipc_target(action).as_deref(), Some("lock")) {
        return true;
    }
    match action {
        NiriBindAction::Action(args) => matches!(
            args.first().map(String::as_str),
            Some("quit" | "power-off-monitors")
        ),
        NiriBindAction::Spawn(_) | NiriBindAction::SpawnSh(_) => false,
    }
}

fn describe_niri_action(action: &NiriBindAction) -> Option<String> {
    if let Some(target) = dms_ipc_target(action) {
        match target.as_str() {
            "spotlight" | "launcher" => return sanitize_description("Open DMS launcher"),
            "clipboard" => return sanitize_description("Toggle DMS clipboard"),
            "notifications" => return sanitize_description("Toggle DMS notifications"),
            _ => {}
        }
    }
    let desc = match action {
        NiriBindAction::Spawn(argv) => {
            if argv.is_empty() {
                return None;
            }
            format!("Open {}", argv.join(" "))
        }
        NiriBindAction::SpawnSh(cmd) => {
            let trimmed = cmd.trim();
            if trimmed.is_empty() {
                return None;
            }
            format!("Run {trimmed}")
        }
        NiriBindAction::Action(args) => {
            let first = args.first()?.as_str();
            let rest = &args[1..];
            match first {
                "toggle-overview" => "Toggle Niri overview".to_owned(),
                "close-window" => "Close focused window".to_owned(),
                "maximize-column" => "Maximize column".to_owned(),
                "fullscreen-window" => "Toggle fullscreen window".to_owned(),
                "toggle-window-floating" => "Toggle window floating".to_owned(),
                "switch-focus-between-floating-and-tiling" => {
                    "Switch focus between floating and tiling".to_owned()
                }
                "show-hotkey-overlay" => "Show hotkey overlay".to_owned(),
                "screenshot" => "Take screenshot".to_owned(),
                "screenshot-screen" => "Screenshot screen".to_owned(),
                "screenshot-window" => "Screenshot window".to_owned(),
                "focus-workspace" if !rest.is_empty() => format!("Focus workspace {}", rest[0]),
                "move-column-to-workspace" if !rest.is_empty() => {
                    format!("Move column to workspace {}", rest[0])
                }
                "move-window-to-workspace" if !rest.is_empty() => {
                    format!("Move window to workspace {}", rest[0])
                }
                "focus-column-first" => "Focus first column".to_owned(),
                "focus-column-last" => "Focus last column".to_owned(),
                "set-column-width" if !rest.is_empty() => {
                    format!("Set column width {}", rest[0])
                }
                "set-window-height" if !rest.is_empty() => {
                    format!("Set window height {}", rest[0])
                }
                other => {
                    let words = other.replace('-', " ");
                    let mut chars = words.chars();
                    let titled = match chars.next() {
                        Some(first_ch) => {
                            format!("{}{}", first_ch.to_ascii_uppercase(), chars.as_str())
                        }
                        None => return None,
                    };
                    if rest.is_empty() {
                        titled
                    } else {
                        format!("{titled} {}", rest.join(" "))
                    }
                }
            }
        }
    };
    sanitize_description(&desc)
}

fn sanitize_description(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_DESCRIPTION_LEN
        || trimmed.contains(char::is_control)
    {
        return None;
    }
    Some(trimmed.to_owned())
}

struct KdlCursor<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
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
        self.pos += 2; // consume "/*"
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
            let rest = &self.src[self.pos..];
            let ch = rest.chars().next()?;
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

    fn read_atom(&mut self) -> Option<(String, bool)> {
        if self.peek() == Some(b'"') {
            return self.read_quoted_string().map(|s| (s, true));
        }
        if matches!(self.peek(), Some(b'r' | b'#')) {
            let saved = self.pos;
            if let Some(s) = self.read_raw_string() {
                return Some((s, true));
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
        if self.pos == start {
            None
        } else {
            Some((self.src[start..self.pos].to_owned(), false))
        }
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

    /// Reads a node's header (name, positional args, properties) and returns
    /// whether the node was slashdashed and whether a `{ ... }` child block follows.
    fn read_node_header(&mut self) -> Option<KdlNodeHeader> {
        self.skip_node_separators();
        if self.pos >= self.bytes.len() || self.peek() == Some(b'}') {
            return None;
        }
        let commented = self.consume_slashdash();
        let (name, _) = self.read_atom()?;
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
                    let Some((token, quoted)) = self.read_atom() else {
                        // Advance past any unexpected punctuation to guarantee progress.
                        self.pos += 1;
                        continue;
                    };
                    if self.peek() == Some(b'=') {
                        self.pos += 1;
                        if let Some((value, val_quoted)) = self.read_atom()
                            && !entry_commented
                        {
                            props.push((token, value, val_quoted));
                        }
                    } else if !entry_commented {
                        args.push((token, quoted));
                    }
                }
            }
        }
        Some(KdlNodeHeader {
            commented,
            name,
            args,
            props,
            has_block,
        })
    }
}

struct KdlNodeHeader {
    commented: bool,
    name: String,
    args: Vec<(String, bool)>,
    props: Vec<(String, String, bool)>,
    has_block: bool,
}

fn parse_bind_action(cursor: &mut KdlCursor<'_>) -> Option<NiriBindAction> {
    if cursor.peek() != Some(b'{') {
        return None;
    }
    cursor.pos += 1;
    let mut action = None;
    loop {
        cursor.skip_node_separators();
        if cursor.pos >= cursor.bytes.len() {
            break;
        }
        if cursor.peek() == Some(b'}') {
            cursor.pos += 1;
            break;
        }
        let Some(node) = cursor.read_node_header() else {
            break;
        };
        if node.has_block {
            cursor.skip_block();
        }
        if node.commented || action.is_some() {
            continue;
        }
        action = match node.name.as_str() {
            "spawn" => {
                let argv: Vec<String> = node.args.into_iter().map(|(v, _)| v).collect();
                (!argv.is_empty()).then_some(NiriBindAction::Spawn(argv))
            }
            "spawn-sh" => node
                .args
                .into_iter()
                .next()
                .map(|(v, _)| v)
                .filter(|v| !v.trim().is_empty())
                .map(NiriBindAction::SpawnSh),
            other => {
                let mut cmd = Vec::with_capacity(1 + node.args.len());
                cmd.push(other.to_owned());
                cmd.extend(node.args.into_iter().map(|(v, _)| v));
                Some(NiriBindAction::Action(cmd))
            }
        };
    }
    action
}

fn parse_niri_config_inner(
    content: &str,
    base_dir: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> NiriBindings {
    let mut entries: HashMap<(u32, String), (NiriBindAction, String)> = HashMap::new();
    collect_niri_entries(content, base_dir, visited, depth, &mut entries);

    let mut lines: Vec<(u32, String)> = Vec::with_capacity(entries.len());
    let mut dispatch = HashMap::with_capacity(entries.len());
    for ((mask, key), (action, description)) in entries {
        let chord = format_chord(mask, &key);
        lines.push((mask.count_ones(), format!("{chord} = {description}\n")));
        dispatch.insert((mask, key), action);
    }
    lines.sort_unstable();
    lines.dedup();
    let mut prompt_text = String::new();
    for (_, line) in lines {
        if prompt_text.len() + line.len() <= MAX_BYTES {
            prompt_text.push_str(&line);
        }
    }
    NiriBindings {
        prompt_text,
        dispatch,
    }
}

fn collect_niri_entries(
    content: &str,
    base_dir: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
    out: &mut HashMap<(u32, String), (NiriBindAction, String)>,
) {
    let mut cursor = KdlCursor::new(content);
    while let Some(node) = cursor.read_node_header() {
        if node.commented {
            if node.has_block {
                cursor.skip_block();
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
            let Some((raw_path, _)) = node.args.first() else {
                continue;
            };
            let include_path = {
                let candidate = PathBuf::from(raw_path);
                if candidate.is_absolute() {
                    candidate
                } else if let Some(dir) = base_dir {
                    dir.join(candidate)
                } else {
                    continue;
                }
            };
            let canonical = fs::canonicalize(&include_path).unwrap_or_else(|_| include_path.clone());
            if !visited.insert(canonical) {
                continue;
            }
            if let Ok(included) = fs::read_to_string(&include_path) {
                collect_niri_entries(&included, include_path.parent(), visited, depth + 1, out);
            }
            continue;
        }
        if node.name == "binds" && node.has_block {
            if cursor.peek() != Some(b'{') {
                continue;
            }
            cursor.pos += 1;
            loop {
                cursor.skip_node_separators();
                if cursor.pos >= cursor.bytes.len() {
                    break;
                }
                if cursor.peek() == Some(b'}') {
                    cursor.pos += 1;
                    break;
                }
                let Some(bind) = cursor.read_node_header() else {
                    break;
                };
                if bind.commented || !bind.has_block {
                    if bind.has_block {
                        cursor.skip_block();
                    }
                    continue;
                }
                let Some(action) = parse_bind_action(&mut cursor) else {
                    continue;
                };
                if is_dangerous_action(&action) {
                    continue;
                }
                let Some((mask, key)) = parse_niri_chord(&bind.name) else {
                    continue;
                };
                let overlay_title = bind.props.iter().find_map(|(k, v, quoted)| {
                    if k != "hotkey-overlay-title" {
                        return None;
                    }
                    if !quoted && v == "null" {
                        return None;
                    }
                    sanitize_description(v)
                });
                let Some(description) = overlay_title.or_else(|| describe_niri_action(&action))
                else {
                    continue;
                };
                out.insert((mask, key), (action, description));
            }
            continue;
        }
        if node.has_block {
            cursor.skip_block();
        }
    }
}

fn shortcut(bind: &Value) -> Option<(u32, String)> {
    let mask = u32::try_from(bind["modmask"].as_u64()?).ok()?;
    if mask & keys::SUPER_MASK == 0
        || mask & !(keys::SUPER_MASK | 1 | 4 | 8) != 0
        || bind["submap"].as_str().is_some_and(|s| !s.is_empty())
        || ["mouse", "release", "longPress", "catch_all"]
            .iter()
            .any(|field| bind[*field] == true)
    {
        return None;
    }
    let description = bind["description"].as_str()?.trim();
    if description.is_empty()
        || description.len() > MAX_DESCRIPTION_LEN
        || description.contains(char::is_control)
    {
        return None;
    }
    let name = bind["key"].as_str()?.to_ascii_lowercase();
    let key = match name.as_str() {
        "return" => "enter",
        other => other,
    };
    if !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        || keys::key(key).is_none()
        || keys::modifier(key).is_ok()
    {
        return None;
    }
    let chord = format_chord(mask, key);
    Some((mask.count_ones(), format!("{chord} = {description}\n")))
}

fn shortcuts(binds: Vec<Value>) -> String {
    let mut lines: Vec<_> = binds.iter().filter_map(shortcut).collect();
    // Keep simpler shortcuts first when the user's keymap is large.
    lines.sort_unstable();
    lines.dedup();
    let mut out = String::new();
    for (_, line) in lines {
        if out.len() + line.len() <= MAX_BYTES {
            out.push_str(&line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_described_super_keys_in_the_default_submap_are_shared() {
        let terminal = json!({"modmask":65,"key":"Return","description":"Open terminal",
            "dispatcher":"exec","arg":"private arguments"});
        let text = shortcuts(vec![
            terminal.clone(),
            terminal,
            json!({"modmask":64,"key":"3","description":"Focus workspace 3"}),
            json!({"modmask":72,"key":"T","description":"Toggle scratchpad"}),
            json!({"modmask":64,"key":"C","description":"Picker","submap":"picker"}),
            json!({"modmask":64,"key":"X","description":"Release","release":true}),
            json!({"modmask":64,"key":"mouse_down","description":"Scroll"}),
            json!({"modmask":64,"key":"Q","arg":"private"}),
            json!({"modmask":64,"key":"P","description":"Skip\nmultiple lines"}),
            json!({"modmask":4,"key":"L","description":"App command"}),
        ]);
        assert_eq!(
            text,
            "cmd+3 = Focus workspace 3\ncmd+option+t = Toggle scratchpad\ncmd+shift+enter = Open terminal\n"
        );
    }

    #[test]
    fn hyprland_allows_longer_descriptions_up_to_512_bytes() {
        let ok_desc = "a".repeat(250);
        let too_long = "b".repeat(513);
        let text = shortcuts(vec![
            json!({"modmask":64,"key":"A","description":ok_desc}),
            json!({"modmask":64,"key":"B","description":too_long}),
        ]);
        assert_eq!(text, format!("cmd+a = {}\n", "a".repeat(250)));
    }

    #[test]
    fn long_keymaps_preserve_complete_lines_and_simple_shortcuts() {
        let mut binds: Vec<_> = (0..500)
            .map(|i| json!({"modmask":77,"key":"A","description":format!("Switch to window number {i}")}))
            .collect();
        binds.push(json!({"modmask":64,"key":"1","description":"Focus workspace 1"}));
        let text = shortcuts(binds);
        assert!(text.starts_with("cmd+1 = Focus workspace 1\n"));
        assert!(text.len() <= MAX_BYTES && text.ends_with('\n'));
    }

    #[test]
    fn parse_niri_config_extracts_shortcuts_and_filters_unsafe_or_non_super_binds() {
        let config = r##"
// Top-level rules with raw regex strings and slashdash blocks
/* 块注释包含中文 /* 以及嵌套注释 */ */
window-rule {
    match app-id=r#"^org\.wezfurlong\.wezterm$"#
    match title=#"raw-v2 { brace }"#
    open-floating true
}
/-binds {
    Mod+Z { close-window; }
}
binds {
    Mod+Shift+Slash { show-hotkey-overlay; }
    XF86AudioRaiseVolume allow-when-locked=true { spawn-sh "wpctl set-volume @DEFAULT_AUDIO_SINK@ 0.05+"; }
    Mod+O repeat=false { toggle-overview; }
    Mod+Q repeat=false { close-window; }
    Ctrl+Q repeat=false { close-window; }
    Mod+Page_Up { focus-column-first; }
    Mod+Page_Down { focus-column-last; }
    Mod+WheelScrollDown cooldown-ms=150 { focus-column-right; }
    Mod+TouchpadScrollUp cooldown-ms=150 { focus-column-left; }
    Shift+MouseMiddle { fullscreen-window; }
    Mod+1 { focus-workspace 1; }
    Mod+9 { focus-workspace 9; }
    Mod+BracketLeft { consume-or-expel-window-left; }
    Mod+BracketRight { consume-or-expel-window-right; }
    Mod+Minus { set-column-width "-10%"; }
    Mod+Equal { set-column-width "+10%"; }
    Mod+Comma { consume-window-into-column; }
    Mod+Period { expel-window-from-column; }
    Mod+F { maximize-column; }
    Mod+Return hotkey-overlay-title="Open a Terminal: ghostty" { spawn "ghostty"; }
    Mod+Space { spawn-sh "dms ipc call spotlight toggle"; }
    Super+L hotkey-overlay-title="Lock the Screen: DMS" { spawn-sh "dms ipc call lock lock"; }
    Mod+Shift+V { spawn-sh "dms ipc call clipboard toggle"; }
    Mod+B { spawn "google-chrome"; }
    Mod+E { spawn "nautilus"; }
    Mod+S { spawn "flatpak" "run" "cn.feishu.Feishu"; }
    Mod+Alt+V hotkey-overlay-title="语音输入" { spawn-sh "python3 /tmp/voice.py"; }
    /-Mod+W { close-window; }
    Mod+Shift+E { quit; }
    Mod+Shift+P { power-off-monitors; }
}
"##;
        let parsed = parse_niri_config(config, None);
        assert!(parsed.prompt_text.contains("cmd+space = Open DMS launcher\n"));
        assert!(
            parsed
                .prompt_text
                .contains("cmd+enter = Open a Terminal: ghostty\n")
        );
        assert!(parsed.prompt_text.contains("cmd+b = Open google-chrome\n"));
        assert!(parsed.prompt_text.contains("cmd+e = Open nautilus\n"));
        assert!(
            parsed
                .prompt_text
                .contains("cmd+s = Open flatpak run cn.feishu.Feishu\n")
        );
        assert!(
            parsed
                .prompt_text
                .contains("cmd+shift+v = Toggle DMS clipboard\n")
        );
        assert!(parsed.prompt_text.contains("cmd+1 = Focus workspace 1\n"));
        assert!(parsed.prompt_text.contains("cmd+9 = Focus workspace 9\n"));
        assert!(parsed.prompt_text.contains("cmd+o = Toggle Niri overview\n"));
        assert!(parsed.prompt_text.contains("cmd+f = Maximize column\n"));
        assert!(parsed.prompt_text.contains("cmd+q = Close focused window\n"));
        assert!(parsed.prompt_text.contains("cmd+option+v = 语音输入\n"));
        assert!(parsed.prompt_text.contains("cmd+page_up = Focus first column\n"));
        assert!(parsed.prompt_text.contains("cmd+bracketleft = Consume or expel window left\n"));
        assert!(parsed.prompt_text.contains("cmd+minus = Set column width -10%\n"));
        assert!(parsed.prompt_text.contains("cmd+shift+slash = Show hotkey overlay\n"));

        // Filtered out entries
        assert!(!parsed.dispatch.contains_key(&(64, "z".into())));
        assert!(!parsed.dispatch.contains_key(&(64, "w".into())));
        assert!(!parsed.dispatch.contains_key(&(64, "l".into())));
        assert!(!parsed.dispatch.contains_key(&(65, "e".into())));
        assert!(!parsed.dispatch.contains_key(&(65, "p".into())));
        assert!(!parsed.prompt_text.contains("quit"));
        assert!(!parsed.prompt_text.contains("power-off-monitors"));
        assert!(!parsed.prompt_text.contains("Lock the Screen"));
        assert!(!parsed.prompt_text.contains("WheelScroll"));
        assert!(!parsed.prompt_text.contains("TouchpadScroll"));

        assert_eq!(
            parsed.dispatch.get(&(64, "b".into())),
            Some(&NiriBindAction::Spawn(vec!["google-chrome".into()]))
        );
        assert_eq!(
            parsed.dispatch.get(&(64, "s".into())),
            Some(&NiriBindAction::Spawn(vec![
                "flatpak".into(),
                "run".into(),
                "cn.feishu.Feishu".into()
            ]))
        );
        assert_eq!(
            parsed.dispatch.get(&(64, "space".into())),
            Some(&NiriBindAction::SpawnSh(
                "dms ipc call spotlight toggle".into()
            ))
        );
        assert_eq!(
            parsed.dispatch.get(&(64, "o".into())),
            Some(&NiriBindAction::Action(vec!["toggle-overview".into()]))
        );
        assert_eq!(
            parsed.dispatch.get(&(64, "1".into())),
            Some(&NiriBindAction::Action(vec![
                "focus-workspace".into(),
                "1".into()
            ]))
        );
    }

    #[test]
    fn parse_niri_config_follows_relative_includes_and_breaks_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let main_path = dir.path().join("config.kdl");
        let sub_path = dir.path().join("extra.kdl");
        fs::write(
            &sub_path,
            r#"
include "config.kdl"
binds {
    Mod+T hotkey-overlay-title="Open Terminal" { spawn "ghostty"; }
}
"#,
        )
        .unwrap();
        let main_content = r#"
include "extra.kdl"
include "missing.kdl"
binds {
    Mod+B { spawn "google-chrome"; }
}
"#;
        fs::write(&main_path, main_content).unwrap();

        let parsed = parse_niri_config(main_content, Some(dir.path()));
        assert_eq!(
            parsed.dispatch.get(&(64, "b".into())),
            Some(&NiriBindAction::Spawn(vec!["google-chrome".into()]))
        );
        assert_eq!(
            parsed.dispatch.get(&(64, "t".into())),
            Some(&NiriBindAction::Spawn(vec!["ghostty".into()]))
        );
        assert!(parsed.prompt_text.contains("cmd+t = Open Terminal\n"));
        assert!(parsed.prompt_text.contains("cmd+b = Open google-chrome\n"));
    }

    #[test]
    fn normalize_niri_key_maps_shifted_symbols_and_newlines() {
        assert_eq!(normalize_niri_key("?"), Some("slash".to_owned()));
        assert_eq!(normalize_niri_key("_"), Some("minus".to_owned()));
        assert_eq!(normalize_niri_key("+"), Some("equal".to_owned()));
        assert_eq!(normalize_niri_key("\n"), Some("enter".to_owned()));
        assert_eq!(normalize_niri_key("\r"), Some("enter".to_owned()));
    }

    #[test]
    fn dms_ipc_target_handles_spawn_and_spawn_sh_uniformly() {
        let spawn_spotlight = NiriBindAction::Spawn(vec![
            "dms".into(),
            "ipc".into(),
            "call".into(),
            "spotlight".into(),
            "toggle".into(),
        ]);
        let spawn_sh_launcher = NiriBindAction::SpawnSh("dms ipc call launcher open".into());
        let spawn_clipboard = NiriBindAction::Spawn(vec![
            "/usr/bin/dms".into(),
            "ipc".into(),
            "call".into(),
            "clipboard".into(),
            "toggle".into(),
        ]);
        let spawn_lock = NiriBindAction::Spawn(vec![
            "dms".into(),
            "ipc".into(),
            "call".into(),
            "lock".into(),
            "lock".into(),
        ]);

        assert_eq!(dms_ipc_target(&spawn_spotlight).as_deref(), Some("spotlight"));
        assert_eq!(dms_ipc_target(&spawn_sh_launcher).as_deref(), Some("launcher"));
        assert_eq!(dms_ipc_target(&spawn_clipboard).as_deref(), Some("clipboard"));
        assert_eq!(dms_ipc_target(&spawn_lock).as_deref(), Some("lock"));
        assert_eq!(
            describe_niri_action(&spawn_spotlight).as_deref(),
            Some("Open DMS launcher")
        );
        assert_eq!(
            describe_niri_action(&spawn_clipboard).as_deref(),
            Some("Toggle DMS clipboard")
        );
        assert!(is_dangerous_action(&spawn_lock));

        let parsed = parse_niri_config(
            r#"
binds {
    Mod+Space { spawn "dms" "ipc" "call" "spotlight" "toggle"; }
    Mod+Shift+V { spawn "dms" "ipc" "call" "clipboard" "toggle"; }
    Mod+L { spawn "dms" "ipc" "call" "lock" "lock"; }
}
"#,
            None,
        );
        assert!(parsed.prompt_text.contains("cmd+space = Open DMS launcher\n"));
        assert!(
            parsed
                .prompt_text
                .contains("cmd+shift+v = Toggle DMS clipboard\n")
        );
        assert!(!parsed.dispatch.contains_key(&(64, "l".into())));
    }
}
