//! Persistent per-run diagnostic log file under `$XDG_STATE_HOME/freefall/logs/`.
//!
//! Automatically enabled for interactive, desktop, and bar runs so full session
//! lifecycles, capture diagnostics, planner reviews, and overlay events can be
//! inspected after an issue occurs. All records pass through `auth::redact_known_secrets`
//! before touching disk and files are created with `0600` permissions on Unix.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use crate::auth;
use crate::config;
use crate::options::Options;

pub const MAX_LOG_FILES: usize = 20;
const LOG_PREFIX: &str = "freefall-";
const LOG_SUFFIX: &str = ".log";
const LATEST_LINK_NAME: &str = "latest.log";

struct ActiveLogger {
    path: PathBuf,
    file: Mutex<File>,
}

static GLOBAL_LOGGER: OnceLock<ActiveLogger> = OnceLock::new();

/// Default persistent log directory (`$XDG_STATE_HOME/freefall/logs` or `~/.local/state/freefall/logs`).
pub fn log_dir() -> Option<PathBuf> {
    config::default_state_dir().map(|dir| dir.join("logs"))
}

/// Active log file path for the current process, if automatic logging is enabled.
pub fn active_log_path() -> Option<PathBuf> {
    GLOBAL_LOGGER.get().map(|logger| logger.path.clone())
}

/// Open a new per-run log file in the default state directory and register it globally.
pub fn init_default() -> Option<PathBuf> {
    if let Some(existing) = active_log_path() {
        return Some(existing);
    }
    let dir = log_dir()?;
    match open_in_dir(&dir, std::process::id(), SystemTime::now(), MAX_LOG_FILES) {
        Ok((path, file)) => {
            let _ = GLOBAL_LOGGER.set(ActiveLogger {
                path: path.clone(),
                file: Mutex::new(file),
            });
            active_log_path().or(Some(path))
        }
        Err(err) => {
            eprintln!("[LOG] Could not open diagnostic log in {}: {err:#}", dir.display());
            None
        }
    }
}

/// Append a redacted, timestamped line to the active process log file (no-op if disabled).
pub fn record(tag: &str, message: &str) {
    let Some(logger) = GLOBAL_LOGGER.get() else {
        return;
    };
    let line = format_record(SystemTime::now(), tag, message);
    if let Ok(mut guard) = logger.file.lock() {
        let _ = guard.write_all(line.as_bytes());
        let _ = guard.flush();
    }
}

/// Format-args convenience wrapper around [`record`].
pub fn record_fmt(tag: &str, args: fmt::Arguments<'_>) {
    if GLOBAL_LOGGER.get().is_none() {
        return;
    }
    record(tag, &args.to_string());
}

/// Record a concise startup configuration summary (never including secrets).
pub fn record_startup_summary(opts: &Options, display_mode: &str) {
    let planner = opts.planner_config();
    let proxy = match opts.rtc_http_proxy() {
        Ok(Some(addr)) => addr.to_string(),
        Ok(None) => "none".to_owned(),
        Err(_) => "invalid".to_owned(),
    };
    let log_path = active_log_path()
        .map(|p| config::display_path(&p))
        .unwrap_or_else(|| "disabled".to_owned());
    let summary = format!(
        "version={} pid={} mode={:?} transport={:?} bar={} ui={} interactive={} display_mode=\"{}\" overlay={} planner_enabled={} planner_provider={:?} planner_model=\"{}\" planner_mode={:?} rtc_http_proxy=\"{}\" log_path=\"{}\"",
        env!("CARGO_PKG_VERSION"),
        std::process::id(),
        opts.mode,
        opts.transport(),
        opts.bar,
        opts.ui,
        opts.interactive,
        display_mode,
        opts.overlay(),
        opts.planner_enabled(),
        planner.provider,
        planner.model,
        planner.mode,
        proxy,
        log_path,
    );
    record("STARTUP", &summary);
}

/// Standalone file logger handle used by tests and isolated callers.
pub struct LogFile {
    path: PathBuf,
    file: Mutex<File>,
}

impl LogFile {
    pub fn open_in(dir: &Path, pid: u32, max_files: usize) -> Result<Self> {
        let (path, file) = open_in_dir(dir, pid, SystemTime::now(), max_files)?;
        Ok(Self {
            path,
            file: Mutex::new(file),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write_line(&self, tag: &str, message: &str) -> Result<()> {
        let line = format_record(SystemTime::now(), tag, message);
        let mut guard = self.file.lock().unwrap();
        guard.write_all(line.as_bytes())?;
        guard.flush()?;
        Ok(())
    }
}

fn open_in_dir(
    dir: &Path,
    pid: u32,
    now: SystemTime,
    max_files: usize,
) -> Result<(PathBuf, File)> {
    fs::create_dir_all(dir)
        .with_context(|| format!("Creating log directory {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }

    let base_stamp = format_utc_filename_ts(now);
    let mut attempt = 0u32;
    let (file_name, path, file) = loop {
        let name = if attempt == 0 {
            format!("{LOG_PREFIX}{base_stamp}-{pid}{LOG_SUFFIX}")
        } else {
            format!("{LOG_PREFIX}{base_stamp}-{pid}-{attempt}{LOG_SUFFIX}")
        };
        let candidate = dir.join(&name);
        let mut open = OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        open.mode(0o600);
        match open.open(&candidate) {
            Ok(f) => break (name, candidate, f),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt < 100 => {
                attempt += 1;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("Creating log file {}", candidate.display()));
            }
        }
    };

    update_latest_link(dir, &file_name);
    prune_old_logs(dir, max_files.max(1));
    Ok((path, file))
}

fn update_latest_link(dir: &Path, target_name: &str) {
    let latest = dir.join(LATEST_LINK_NAME);
    #[cfg(unix)]
    {
        let tmp = dir.join(format!(".latest-{}.tmp", std::process::id()));
        let _ = fs::remove_file(&tmp);
        if std::os::unix::fs::symlink(target_name, &tmp).is_ok() {
            if fs::rename(&tmp, &latest).is_err() {
                let _ = fs::remove_file(&latest);
                let _ = std::os::unix::fs::symlink(target_name, &latest);
                let _ = fs::remove_file(&tmp);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = fs::write(&latest, format!("{target_name}\n"));
    }
}

fn prune_old_logs(dir: &Path, max_files: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut logs: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            (name.starts_with(LOG_PREFIX) && name.ends_with(LOG_SUFFIX)).then_some(name)
        })
        .collect();
    if logs.len() <= max_files {
        return;
    }
    // Filenames embed UTC `YYYYMMDD-HHMMSS`, so lexicographic order is chronological.
    logs.sort_by(|a, b| b.cmp(a));
    for stale in logs.into_iter().skip(max_files) {
        let _ = fs::remove_file(dir.join(stale));
    }
}

fn format_record(now: SystemTime, tag: &str, message: &str) -> String {
    let ts = format_utc_iso_ms(now);
    let redacted = auth::redact_known_secrets(message);
    let sanitized = redacted.replace('\r', "").replace('\n', "\\n");
    format!("{ts} [{tag}] {sanitized}\n")
}

/// Howard Hinnant's civil-from-days algorithm: converts Unix timestamp to UTC
/// `(year, month, day, hour, minute, second, millis)`.
fn utc_components(now: SystemTime) -> (i64, u32, u32, u32, u32, u32, u32) {
    let dur = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400) as u32;
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let mut y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    (y, m as u32, d as u32, hour, minute, second, millis)
}

fn format_utc_filename_ts(now: SystemTime) -> String {
    let (y, m, d, hh, mm, ss, _) = utc_components(now);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

fn format_utc_iso_ms(now: SystemTime) -> String {
    let (y, m, d, hh, mm, ss, ms) = utc_components(now);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn utc_formatting_matches_known_epoch_timestamps() {
        let epoch = UNIX_EPOCH;
        assert_eq!(format_utc_filename_ts(epoch), "19700101-000000");
        assert_eq!(format_utc_iso_ms(epoch), "1970-01-01T00:00:00.000Z");

        // 2026-12-31T08:03:23.456Z = 1798704203.456s
        let ts = UNIX_EPOCH + Duration::from_secs(1_798_704_203) + Duration::from_millis(456);
        assert_eq!(format_utc_filename_ts(ts), "20261231-080323");
        assert_eq!(format_utc_iso_ms(ts), "2026-12-31T08:03:23.456Z");
    }

    #[test]
    fn log_file_writes_redacted_lines_updates_latest_and_prunes_old_files() -> Result<()> {
        let dir = tempfile::tempdir()?;

        // Seed 22 older log files so pruning keeps only the newest 20 (including our new one).
        for i in 0..22u32 {
            let name = format!("freefall-20250101-0000{i:02}-1000.log");
            fs::write(dir.path().join(name), "old\n")?;
        }

        let secret = "sk-test-supersecret-1234567890abcdef";
        auth::register_redaction_secret(secret);

        let log = LogFile::open_in(dir.path(), 4242, MAX_LOG_FILES)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(log.path())?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "log file must be 0600, got {mode:o}");
        }

        log.write_line(
            "TEST",
            &format!(
                "token={secret} auth=Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig123456 proxy=http://alice:hunter2@127.0.0.1:7890\nline2"
            ),
        )?;

        let contents = fs::read_to_string(log.path())?;
        assert!(contents.contains("[TEST]"), "missing tag: {contents}");
        assert!(!contents.contains(secret), "secret leaked: {contents}");
        assert!(!contents.contains("eyJhbGciOiJIUzI1NiJ9"), "jwt leaked: {contents}");
        assert!(!contents.contains("hunter2"), "proxy password leaked: {contents}");
        assert!(contents.contains("<redacted>"), "expected redaction marker: {contents}");
        assert!(contents.contains("\\nline2"), "expected single-line newline escaping: {contents}");

        // Verify latest.log points to the newly created file.
        #[cfg(unix)]
        {
            let target = fs::read_link(dir.path().join(LATEST_LINK_NAME))?;
            assert_eq!(
                target.file_name(),
                log.path().file_name(),
                "latest.log should point to the newest log file"
            );
        }

        // Verify rotation kept at most MAX_LOG_FILES (20) freefall-*.log files.
        let remaining: Vec<String> = fs::read_dir(dir.path())?
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                (name.starts_with(LOG_PREFIX) && name.ends_with(LOG_SUFFIX)).then_some(name)
            })
            .collect();
        assert_eq!(remaining.len(), MAX_LOG_FILES);
        assert!(
            !remaining.contains(&"freefall-20250101-000000-1000.log".to_owned()),
            "oldest log should have been pruned"
        );
        assert!(
            !remaining.contains(&"freefall-20250101-000001-1000.log".to_owned()),
            "second oldest log should have been pruned"
        );
        assert!(
            !remaining.contains(&"freefall-20250101-000002-1000.log".to_owned()),
            "third oldest log should have been pruned"
        );
        Ok(())
    }
}
