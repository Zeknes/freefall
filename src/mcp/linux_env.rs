//! Auto-discover desktop session environment variables when `freefall mcp` is
//! launched over SSH (where `XDG_RUNTIME_DIR`, `WAYLAND_DISPLAY`, `NIRI_SOCKET`,
//! or `DBUS_SESSION_BUS_ADDRESS` are often unset).

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::FileTypeExt;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredEnv {
    pub updates: BTreeMap<&'static str, String>,
}

fn is_socket(path: &Path) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path).is_ok_and(|m| m.file_type().is_socket())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn is_connectable_unix_socket(path: &Path) -> bool {
    #[cfg(unix)]
    {
        if !is_socket(path) {
            return false;
        }
        std::os::unix::net::UnixStream::connect(path).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn env_present(get: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn sorted_socket_names(dir: &Path, predicate: impl Fn(&str) -> bool) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !predicate(&name) {
                return None;
            }
            let path = entry.path();
            is_socket(&path).then_some(name)
        })
        .collect();
    names.sort();
    names
}

fn pick_best_socket(dir: &Path, names: &[String]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    // Prefer a socket that actually accepts a connection (avoids stale sockets after crashes).
    if let Some(live) = names
        .iter()
        .find(|name| is_connectable_unix_socket(&dir.join(name)))
    {
        return Some(live.clone());
    }
    names.first().cloned()
}

pub fn discover_linux_session_env_in(
    runtime_dir_fallback: Option<&Path>,
    x11_unix_dir: &Path,
    get: impl Fn(&str) -> Option<String>,
) -> DiscoveredEnv {
    let mut updates: BTreeMap<&'static str, String> = BTreeMap::new();

    let runtime_dir = match env_present(&get, "XDG_RUNTIME_DIR") {
        Some(existing) => Some(PathBuf::from(existing)),
        None => runtime_dir_fallback
            .filter(|dir| dir.is_dir())
            .map(|dir| {
                let s = dir.to_string_lossy().into_owned();
                updates.insert("XDG_RUNTIME_DIR", s);
                dir.to_path_buf()
            }),
    };

    let mut wayland_display = env_present(&get, "WAYLAND_DISPLAY");
    let mut x11_display = env_present(&get, "DISPLAY");

    if let Some(ref rt) = runtime_dir {
        if env_present(&get, "DBUS_SESSION_BUS_ADDRESS").is_none() {
            let bus = rt.join("bus");
            if is_socket(&bus) {
                updates.insert(
                    "DBUS_SESSION_BUS_ADDRESS",
                    format!("unix:path={}", bus.display()),
                );
            }
        }

        if wayland_display.is_none() {
            let candidates = sorted_socket_names(rt, |name| {
                name.starts_with("wayland-") && !name.ends_with(".lock")
            });
            if let Some(sock) = pick_best_socket(rt, &candidates) {
                updates.insert("WAYLAND_DISPLAY", sock.clone());
                wayland_display = Some(sock);
            }
        }

        if env_present(&get, "NIRI_SOCKET").is_none() {
            let preferred_prefix = wayland_display
                .as_deref()
                .map(|wd| format!("niri.{wd}."));
            let mut candidates = sorted_socket_names(rt, |name| {
                name.starts_with("niri.") && name.ends_with(".sock")
            });
            if let Some(prefix) = &preferred_prefix {
                candidates.sort_by_key(|name| (!name.starts_with(prefix), name.clone()));
            }
            if let Some(sock) = pick_best_socket(rt, &candidates) {
                updates.insert("NIRI_SOCKET", rt.join(sock).to_string_lossy().into_owned());
            }
        }

        if env_present(&get, "SWAYSOCK").is_none() {
            let candidates = sorted_socket_names(rt, |name| {
                name.starts_with("sway-ipc.") && name.ends_with(".sock")
            });
            if let Some(sock) = pick_best_socket(rt, &candidates) {
                updates.insert("SWAYSOCK", rt.join(sock).to_string_lossy().into_owned());
            }
        }

        if env_present(&get, "HYPRLAND_INSTANCE_SIGNATURE").is_none() {
            let hypr_dir = rt.join("hypr");
            if let Ok(entries) = fs::read_dir(&hypr_dir) {
                let mut sigs: Vec<String> = entries
                    .flatten()
                    .filter_map(|entry| {
                        let sig = entry.file_name().into_string().ok()?;
                        let sock = entry.path().join(".socket.sock");
                        is_socket(&sock).then_some(sig)
                    })
                    .collect();
                sigs.sort();
                if let Some(sig) = sigs
                    .iter()
                    .find(|s| is_connectable_unix_socket(&hypr_dir.join(s).join(".socket.sock")))
                    .or_else(|| sigs.first())
                {
                    updates.insert("HYPRLAND_INSTANCE_SIGNATURE", sig.clone());
                }
            }
        }
    }

    if wayland_display.is_none() && x11_display.is_none() && x11_unix_dir.is_dir() {
        let mut x_socks = sorted_socket_names(x11_unix_dir, |name| {
            name.strip_prefix('X')
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        });
        x_socks.sort_by_key(|name| {
            name.strip_prefix('X')
                .and_then(|n| n.parse::<u32>().ok())
                .unwrap_or(u32::MAX)
        });
        if let Some(sock) = pick_best_socket(x11_unix_dir, &x_socks)
            && let Some(num) = sock.strip_prefix('X')
        {
            let disp = format!(":{num}");
            updates.insert("DISPLAY", disp.clone());
            x11_display = Some(disp);
        }
    }

    if env_present(&get, "XDG_SESSION_TYPE").is_none() {
        if wayland_display.is_some() {
            updates.insert("XDG_SESSION_TYPE", "wayland".to_owned());
        } else if x11_display.is_some() {
            updates.insert("XDG_SESSION_TYPE", "x11".to_owned());
        }
    }

    DiscoveredEnv { updates }
}

/// Probe and export missing Linux desktop session variables before spawning threads.
///
/// Must be called while the process is still single-threaded (before building the
/// Tokio multi-thread runtime).
#[cfg(target_os = "linux")]
pub fn bootstrap_linux_session_env() -> DiscoveredEnv {
    let uid = rustix::process::getuid().as_raw();
    let fallback = PathBuf::from(format!("/run/user/{uid}"));
    let discovered = discover_linux_session_env_in(
        Some(&fallback),
        Path::new("/tmp/.X11-unix"),
        |key| env::var(key).ok(),
    );
    for (key, value) in &discovered.updates {
        // SAFETY: Called once at process startup before the Tokio runtime or worker
        // threads are created.
        unsafe {
            env::set_var(key, value);
        }
    }
    discovered
}

#[cfg(not(target_os = "linux"))]
pub fn bootstrap_linux_session_env() -> DiscoveredEnv {
    DiscoveredEnv::default()
}
