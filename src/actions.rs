//! Exact, locally configured commands. Only action names and descriptions go into the offer.
use std::{collections::BTreeMap, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process_group};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Child,
    time::timeout,
};

use crate::{
    backend::capture::{ActionBanner, Capture, sanitize_banner_text},
    process::{command, isolate_process_group},
};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Actions(BTreeMap<String, Action>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Action {
    pub(crate) description: String,
    pub(crate) argv: Vec<String>,
}

impl Actions {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.0.len() <= 256, "Configure at most 256 local actions");
        for (name, action) in &self.0 {
            ensure!(
                (1..=64).contains(&name.len())
                    && name.trim() == name
                    && name.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b" -_".contains(&b)),
                "Use 1–64 lowercase letters, numbers, spaces, hyphens or underscores for an action name"
            );
            ensure!(
                !action.description.trim().is_empty()
                    && action.description.len() <= 512
                    && !action.description.contains(char::is_control),
                "Use a short, one-line description for @ff {name}"
            );
            ensure!(
                action.argv.first().is_some_and(|s| !s.trim().is_empty())
                    && action.argv.iter().all(|s| !s.contains('\0')),
                "Missing or invalid argv for @ff {name}"
            );
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn entries(&self) -> &BTreeMap<String, Action> {
        &self.0
    }

    pub fn insert(&mut self, name: String, action: Action) {
        self.0.insert(name, action);
    }

    pub fn remove(&mut self, name: &str) -> Option<Action> {
        self.0.remove(name)
    }

    pub fn describe(&self, context: &mut String) {
        context.push_str("\nFreefall has a local Actions prompt. To run a listed action for the user, send the exact @ff phrase on the left in one text typing action. Freefall captures it regardless of focus. Do not click, press Enter, add arguments or open a terminal. Check the next frame. Output and errors appear near the top left.\n");
        for (name, action) in &self.0 {
            context.push_str(&format!("@ff {name} = {}\n", action.description));
        }
    }

    pub fn request<'a>(&self, text: &'a str) -> Option<&'a str> {
        if self.is_empty() {
            return None;
        }
        let rest = text.strip_prefix("@ff")?;
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            // Reject malformed requests locally instead of typing them into another app.
            Some(rest.strip_prefix(' ').unwrap_or_default())
        } else {
            None
        }
    }

    pub fn run(&self, name: &str) -> Option<impl Future<Output = Result<String>> + '_> {
        Some(self.0.get(name)?.run())
    }

    pub fn show_result(
        name: &str,
        result: Result<String>,
        capture: &Capture,
        rev: u64,
    ) -> Result<()> {
        let banner = match &result {
            Ok(output) if output.is_empty() => None,
            Ok(output) => ActionBanner::new(&format!("@ff {name} • {output}"), "cyan"),
            Err(error) => {
                let detail = sanitize_banner_text(&error.to_string());
                let detail = if detail.is_empty() {
                    "Local action failed"
                } else {
                    &detail
                };
                ActionBanner::new(&format!("@ff • {detail}"), "orange")
            }
        };
        if let Some(banner) = banner {
            capture.set_banner_if_unchanged(rev, banner);
        }
        result.map(|_| ())
    }
}

// A disconnect drops the command future, including while a helper owns stdout.
struct Running {
    child: Child,
    #[cfg(windows)]
    job: Option<usize>,
}

impl Running {
    fn new(child: Child) -> Self {
        #[cfg(windows)]
        let job = child.id().and_then(attach_kill_on_close_job);
        Self {
            child,
            #[cfg(windows)]
            job,
        }
    }
}

#[cfg(windows)]
fn attach_kill_on_close_job(pid: u32) -> Option<usize> {
    use std::mem::size_of;
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE},
        },
    };
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            return None;
        }
        let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
        if process.is_null() {
            CloseHandle(job);
            return None;
        }
        let assigned = AssignProcessToJobObject(job, process);
        CloseHandle(process);
        if assigned == 0 {
            CloseHandle(job);
            return None;
        }
        Some(job as usize)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id().and_then(|id| Pid::from_raw(id as i32)) {
            let _ = kill_process_group(pid, Signal::KILL);
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(job as _);
            }
        }
        let _ = self.child.start_kill();
    }
}

const SCRUBBED_ENV: &[&str] = &[
    crate::auth::ENV_ACCESS_TOKEN,
    crate::auth::ENV_ACCOUNT_ID,
    "OPENAI_API_KEY",
    "FREEFALL_PLANNER_API_KEY",
    "FREEFALL_WEBOS_KEY",
];

fn scrub_sensitive_env(cmd: &mut tokio::process::Command) {
    for key in SCRUBBED_ENV {
        cmd.env_remove(key);
    }
}

async fn read_bounded_output<R: AsyncRead + Unpin>(stream: R, limit: usize) -> Result<String> {
    let mut reader = BufReader::new(stream);
    loop {
        let chunk = reader.fill_buf().await?;
        let skip = chunk
            .iter()
            .take_while(|b| b.is_ascii_whitespace() || b.is_ascii_control())
            .count();
        if skip == 0 {
            break;
        }
        reader.consume(skip);
    }
    let mut data = Vec::new();
    (&mut reader)
        .take(limit as u64 + 1)
        .read_to_end(&mut data)
        .await?;
    let truncated = data.len() > limit;
    if truncated {
        data.truncate(limit);
        trim_incomplete_utf8(&mut data);
        tokio::io::copy(&mut reader, &mut tokio::io::sink()).await?;
    }
    let raw = String::from_utf8_lossy(&data);
    let mut text = sanitize_banner_text(&raw);
    if truncated && !text.is_empty() {
        text.push('…');
    }
    Ok(text)
}

impl Action {
    async fn run(&self) -> Result<String> {
        let (program, args) = self.argv.split_first().context("Missing action program")?;
        let mut cmd = command(program);
        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        scrub_sensitive_env(&mut cmd);
        isolate_process_group(&mut cmd);
        let mut child = Running::new(cmd.spawn().context("Could not start local action")?);
        let stdout = child.child.stdout.take().context("Missing action output")?;
        let stderr = child.child.stderr.take().context("Missing action stderr")?;
        timeout(Duration::from_secs(30), async {
            const LIMIT: usize = 8192;
            let (stdout_text, stderr_text) = tokio::try_join!(
                read_bounded_output(stdout, LIMIT),
                read_bounded_output(stderr, LIMIT),
            )?;
            let status = child.child.wait().await?;
            if !status.success() {
                let detail = match (stderr_text.is_empty(), stdout_text.is_empty()) {
                    (false, true) => format!(": {stderr_text}"),
                    (true, false) => format!(": {stdout_text}"),
                    (false, false) => format!(": {stderr_text} | {stdout_text}"),
                    (true, true) => String::new(),
                };
                bail!("Local action failed ({status}){detail}");
            }
            if stdout_text.is_empty() {
                Ok(stderr_text)
            } else {
                Ok(stdout_text)
            }
        })
        .await
        .context("Local action timed out")?
    }
}

fn trim_incomplete_utf8(data: &mut Vec<u8>) {
    if let Some(start) = data.iter().rposition(|&b| (b & 0b1100_0000) != 0b1000_0000)
        && data.len() - start <= 3
        && std::str::from_utf8(&data[start..]).is_err_and(|e| e.error_len().is_none())
    {
        data.truncate(start);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::{backend::capture::Source, renderer::Renderer};
    use crate::{
        options::{Mode, Options},
        sandbox::SCREEN,
    };
    use clap::Parser;
    use serde_json::json;
    #[cfg(unix)]
    use std::fs;

    #[test]
    fn action_menu_shares_only_names_and_descriptions_with_desktop_overlays() -> Result<()> {
        let mut opts = Options::parse_from(["freefall"]);
        opts.actions = serde_json::from_value(json!({
            "blue": {"description":"Visit the blue room", "argv":["private-program", "private-argument"]}
        }))?;
        opts.actions.validate()?;
        for (mode, ink, enabled) in [
            (Mode::Linux, true, true),
            (Mode::Linux, false, true),
            (Mode::Windows, true, true),
            (Mode::Windows, false, true),
            (Mode::Sandbox, true, false),
            (Mode::Android, true, false),
            (Mode::Ios, true, false),
            (Mode::Webos, true, false),
        ] {
            opts.mode = mode;
            let mut screen = SCREEN;
            screen.ink = ink;
            let offer = screen.session(&opts);
            let context = offer["context"].as_str().unwrap();
            assert_eq!(context.contains("@ff blue = Visit the blue room"), enabled);
            assert!(!offer.to_string().contains("private-"));
        }
        Ok(())
    }

    #[test]
    fn malformed_actions_are_rejected_before_connecting() {
        for entry in [
            json!({"bad\nname":{"description":"Task","argv":["date"]}}),
            json!({"task":{"description":"Task","argv":[]}}),
            json!({"task":{"description":"Task","argv":[""]}}),
            json!({"task":{"description":"Two\nlines","argv":["date"]}}),
        ] {
            let actions: Actions = serde_json::from_value(entry).unwrap();
            assert!(actions.validate().is_err());
        }
        assert_eq!(Actions::default().request("@ff task"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn action_results_only_change_capture_until_silent_success() -> Result<()> {
        let renderer = Renderer::sandbox(false)?;
        renderer.apply(&json!({"type":"annotations.label","text":"Keep","x":32,"y":240,"drawing_id":"note"})).await?;
        let capture = Capture::new(Source::Sandbox(renderer.clone()));
        let peer = capture.clone();
        let initial = renderer.frame().await?;
        let silent = Action {
            description: "Silent".into(),
            argv: vec!["sh".into(), "-c".into(), "printf '  \n  '".into()],
        };
        for result in [Ok("Window list".into()), Err(anyhow::anyhow!("Failed"))] {
            let success = result.is_ok();
            assert_eq!(
                Actions::show_result("list", result, &capture, capture.clear_banner()).is_ok(),
                success
            );
            assert!(renderer.frame().await? == initial);
            let image = image::load_from_memory(&peer.jpeg().await?)?.into_rgb8();
            assert!(
                image::imageops::crop_imm(&image, 36, 94, 200, 65)
                    .to_image()
                    .pixels()
                    .any(|p| if success {
                        p[1] > 145 && p[2] > 145 && p[0] < 100
                    } else {
                        p[0] > 175 && p[1] > 70 && p[2] < 110
                    })
            );
            let rev = capture.clear_banner();
            Actions::show_result("quiet", silent.run().await, &capture, rev)?;
            assert!(peer.jpeg().await? == initial);
            assert!(renderer.frame().await? == initial);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn large_output_is_drained_and_bounded() -> Result<()> {
        let action = Action {
            description: "Large output".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                r#"head -c 100000 /dev/zero | tr '\0' '0'"#.into(),
            ],
        };
        let output = action.run().await?;
        assert_eq!(output, format!("{}…", "0".repeat(8192)));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn leading_control_bytes_utf8_boundaries_and_invalid_errors_are_sanitized() -> Result<()>
    {
        let leading_nuls = Action {
            description: "Leading control bytes".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                r#"head -c 1000 /dev/zero; printf '\007\n  ok\0world\n'"#.into(),
            ],
        };
        assert_eq!(leading_nuls.run().await?, "ok world");

        let utf8_boundary = Action {
            description: "UTF-8 boundary".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                r#"head -c 8190 /dev/zero | tr '\0' 'a'; printf '\344\270\255'"#.into(),
            ],
        };
        let bounded = utf8_boundary.run().await?;
        assert_eq!(bounded, format!("{}…", "a".repeat(8190)));
        assert!(!bounded.contains('\u{FFFD}'));

        let bidi = Action {
            description: "BiDi control".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                r#"printf '\342\200\256safe\n'"#.into(),
            ],
        };
        assert_eq!(bidi.run().await?, "safe");

        let renderer = Renderer::sandbox(false)?;
        let capture = Capture::new(Source::Sandbox(renderer));
        let rev = capture.clear_banner();
        let huge_error = format!("bad\0error\n{}", "E".repeat(80 * 1024));
        assert!(
            Actions::show_result("bad", Err(anyhow::anyhow!(huge_error)), &capture, rev).is_err()
        );
        let text = capture.banner_text().context("expected error banner")?;
        assert!(!text.contains('\0'));
        assert!(text.ends_with('…'));
        assert!(capture.jpeg().await?.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_an_action_also_stops_its_helpers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let action = Action {
            description: "Delayed output".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                r#"(touch "$1/started" && sleep 0.4 && touch "$1/finished") & wait"#.into(),
                "helper".into(),
                dir.path().display().to_string(),
            ],
        };
        let started = dir.path().join("started");
        tokio::select! {
            result = action.run() => panic!("action finished too soon: {result:?}"),
            ready = timeout(Duration::from_secs(2), async {
                while !started.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }) => ready?,
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!fs::exists(dir.path().join("finished"))?);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inherits_desktop_env_and_scrubs_sensitive_credentials() -> Result<()> {
        if let Ok(expected) = std::env::var("CARGO_PKG_NAME") {
            let inherit = Action {
                description: "Read inherited env".into(),
                argv: vec!["sh".into(), "-c".into(), r#"printf '%s' "$CARGO_PKG_NAME""#.into()],
            };
            assert_eq!(inherit.run().await?, expected);
        }

        let mut cmd = command("sh");
        cmd.args([
            "-c",
            r#"printf '%s|%s|%s|%s|%s' "$XDG_DATA_DIRS" "$FREEFALL_ACCESS_TOKEN" "$FREEFALL_ACCOUNT_ID" "$OPENAI_API_KEY" "$FREEFALL_PLANNER_API_KEY""#,
        ])
        .env("XDG_DATA_DIRS", "/custom/xdg")
        .env(crate::auth::ENV_ACCESS_TOKEN, "secret-access")
        .env(crate::auth::ENV_ACCOUNT_ID, "secret-account")
        .env("OPENAI_API_KEY", "sk-secret")
        .env("FREEFALL_PLANNER_API_KEY", "pk-secret");
        scrub_sensitive_env(&mut cmd);
        let output = cmd.output().await?;
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout)?, "/custom/xdg||||");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stderr_is_surfaced_on_failure_and_empty_stdout() -> Result<()> {
        let failing = Action {
            description: "Fail with stderr".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "printf 'missing socket\\n' >&2; exit 2".into(),
            ],
        };
        let err = failing.run().await.unwrap_err().to_string();
        assert!(err.contains("missing socket"), "{err}");

        let stderr_only = Action {
            description: "Success with stderr only".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "printf 'switched workspace\\n' >&2".into(),
            ],
        };
        assert_eq!(stderr_only.run().await?, "switched workspace");

        let stdout_and_stderr = Action {
            description: "Success with both streams".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "printf 'primary result\\n'; printf 'noisy warning\\n' >&2".into(),
            ],
        };
        assert_eq!(stdout_and_stderr.run().await?, "primary result");
        Ok(())
    }
}
