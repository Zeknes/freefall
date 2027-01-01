//! Android target helpers for Freefall MCP:
//! - Route 2 (`android-adb`): ADB device inventory (`adb devices -l`), zero network required.
//! - Route 1 (`android-app`): HTTP JSON client for the native Android Freefall App control API,
//!   supporting both LAN URLs (`http://host:port`) and zero-network USB tunnels
//!   (`adb-forward:<serial>[:<port>]`).

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, header};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::{
    auth,
    backend::android::adb_args,
    options::executable,
    process::{command, output},
};

pub const DEFAULT_ANDROID_APP_PORT: u16 = 18765;
pub const ENV_ANDROID_APP_ENDPOINT: &str = "FREEFALL_ANDROID_APP_ENDPOINT";
pub const ENV_ANDROID_APP_TOKEN: &str = "FREEFALL_ANDROID_APP_TOKEN";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AdbDevice {
    pub serial: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AdbInventory {
    pub adb_available: bool,
    pub devices: Vec<AdbDevice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Parse `adb devices -l` stdout into structured device entries.
pub fn parse_adb_devices(raw: &str) -> Vec<AdbDevice> {
    let mut devices = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("List of devices")
            || trimmed.starts_with('*')
        {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        let mut model = None;
        let mut device = None;
        let mut transport_id = None;
        for token in parts {
            if let Some(val) = token.strip_prefix("model:") {
                model = Some(val.to_owned());
            } else if let Some(val) = token.strip_prefix("device:") {
                device = Some(val.to_owned());
            } else if let Some(val) = token.strip_prefix("transport_id:") {
                transport_id = Some(val.to_owned());
            }
        }
        devices.push(AdbDevice {
            serial: serial.to_owned(),
            state: state.to_owned(),
            model,
            device,
            transport_id,
        });
    }
    devices
}

pub async fn probe_adb_inventory() -> AdbInventory {
    if executable("adb").is_none() {
        return AdbInventory {
            adb_available: false,
            devices: Vec::new(),
            error: Some("adb binary not found in PATH".to_owned()),
        };
    }
    match output(command("adb").args(["devices", "-l"]), Duration::from_millis(1500)).await {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            AdbInventory {
                adb_available: true,
                devices: parse_adb_devices(&text),
                error: None,
            }
        }
        Err(err) => AdbInventory {
            adb_available: true,
            devices: Vec::new(),
            error: Some(format!("{err:#}")),
        },
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AndroidAppEndpoint {
    Http {
        base_url: String,
    },
    AdbForward {
        serial: Option<String>,
        remote_port: u16,
    },
}

impl AndroidAppEndpoint {
    /// Parse an Android App endpoint:
    /// - `http://host:port` or `https://host:port`
    /// - `adb-forward:<serial>[:<remote_port>]`
    /// - `adb-forward::<remote_port>` or `adb-forward:` (default device + default port 18765)
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(
            !trimmed.is_empty() && !trimmed.chars().any(char::is_control),
            "Android app endpoint must be non-empty single-line text"
        );
        if let Some(rest) = trimmed.strip_prefix("adb-forward:") {
            let (serial_part, port_part) = match rest.rsplit_once(':') {
                Some((s, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                    (s.trim(), Some(p.trim()))
                }
                _ => (rest.trim(), None),
            };
            let serial = (!serial_part.is_empty()).then(|| serial_part.to_owned());
            let remote_port = match port_part {
                Some(p) => {
                    let port: u16 = p
                        .parse()
                        .context("Invalid port in adb-forward endpoint")?;
                    ensure!(port > 0, "Remote port in adb-forward endpoint must be > 0");
                    port
                }
                None => DEFAULT_ANDROID_APP_PORT,
            };
            return Ok(Self::AdbForward {
                serial,
                remote_port,
            });
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let parsed = reqwest::Url::parse(trimmed)
                .with_context(|| format!("Invalid Android app HTTP URL '{trimmed}'"))?;
            ensure!(
                parsed.host_str().is_some(),
                "Android app URL must include a host"
            );
            return Ok(Self::Http {
                base_url: trimmed.trim_end_matches('/').to_owned(),
            });
        }
        bail!(
            "Unsupported Android app endpoint '{trimmed}': expected http(s)://host:port or adb-forward:<serial>[:<port>]"
        )
    }
}

/// Active `adb forward` tunnel that removes its loopback mapping when cleaned up.
pub struct AdbForwardTunnel {
    serial: Option<String>,
    local_port: u16,
}

impl AdbForwardTunnel {
    pub async fn open(serial: Option<String>, remote_port: u16) -> Result<Self> {
        let remote_spec = format!("tcp:{remote_port}");
        let args = adb_args(serial.as_deref(), &["forward", "tcp:0", &remote_spec]);
        let stdout = output(command("adb").args(args), Duration::from_secs(3))
            .await
            .context("Opening adb forward tunnel to Android Freefall app")?;
        let text = String::from_utf8(stdout)
            .context("Non-UTF8 output from adb forward")?;
        let local_port: u16 = text
            .trim()
            .parse()
            .with_context(|| format!("Unexpected local port from adb forward: '{}'", text.trim()))?;
        ensure!(local_port > 0, "adb forward returned invalid local port 0");
        Ok(Self { serial, local_port })
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.local_port)
    }

    pub async fn close(self) {
        let local_spec = format!("tcp:{}", self.local_port);
        let args = adb_args(self.serial.as_deref(), &["forward", "--remove", &local_spec]);
        let _ = output(command("adb").args(args), Duration::from_secs(2)).await;
    }
}

pub struct ConnectedAndroidApp {
    pub base_url: String,
    pub token: Option<String>,
    pub tunnel: Option<AdbForwardTunnel>,
}

impl ConnectedAndroidApp {
    pub async fn connect(endpoint_raw: &str, token: Option<String>) -> Result<Self> {
        if let Some(ref t) = token {
            auth::register_redaction_secret(t);
        }
        match AndroidAppEndpoint::parse(endpoint_raw)? {
            AndroidAppEndpoint::Http { base_url } => Ok(Self {
                base_url,
                token,
                tunnel: None,
            }),
            AndroidAppEndpoint::AdbForward {
                serial,
                remote_port,
            } => {
                let tunnel = AdbForwardTunnel::open(serial, remote_port).await?;
                let base_url = tunnel.base_url();
                Ok(Self {
                    base_url,
                    token,
                    tunnel: Some(tunnel),
                })
            }
        }
    }

    fn build_client(&self, req_timeout: Duration) -> Result<Client> {
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        if let Some(token) = self.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let mut val = header::HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| anyhow!("Android app token contains invalid HTTP header characters"))?;
            val.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, val);
        }
        Client::builder()
            .default_headers(headers)
            .timeout(req_timeout)
            .build()
            .context("Creating HTTP client for Android Freefall app")
    }

    pub async fn get_status(&self) -> Result<Value> {
        let client = self.build_client(Duration::from_secs(5))?;
        let url = format!("{}/status", self.base_url);
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| anyhow!("GET {url} failed: {}", auth::redact_known_secrets(&e.to_string())))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        ensure!(
            status.is_success(),
            "Android app /status returned HTTP {status}: {}",
            auth::redact_known_secrets(&body)
        );
        serde_json::from_str(&body).context("Parsing Android app /status JSON")
    }

    pub async fn post_run(&self, body: &Value, wait_timeout: Duration) -> Result<Value> {
        self.post_json("/run", body, wait_timeout + Duration::from_secs(10))
            .await
    }

    pub async fn post_confirm(&self, body: &Value, wait_timeout: Duration) -> Result<Value> {
        self.post_json("/confirm", body, wait_timeout + Duration::from_secs(10))
            .await
    }

    pub async fn post_stop(&self) -> Result<Value> {
        self.post_json("/stop", &json!({}), Duration::from_secs(5))
            .await
    }

    async fn post_json(&self, path: &str, body: &Value, req_timeout: Duration) -> Result<Value> {
        let client = self.build_client(req_timeout)?;
        let url = format!("{}{path}", self.base_url);
        let resp = timeout(req_timeout, client.post(&url).json(body).send())
            .await
            .with_context(|| format!("POST {url} timed out"))?
            .map_err(|e| anyhow!("POST {url} failed: {}", auth::redact_known_secrets(&e.to_string())))?;
        let status = resp.status();
        let raw = resp.text().await.unwrap_or_default();
        ensure!(
            status.is_success(),
            "Android app {path} returned HTTP {status}: {}",
            auth::redact_known_secrets(&raw)
        );
        serde_json::from_str(&raw)
            .with_context(|| format!("Parsing Android app {path} JSON response"))
    }

    pub async fn close(self) {
        if let Some(tunnel) = self.tunnel {
            tunnel.close().await;
        }
    }
}

pub fn resolve_endpoint(explicit: Option<&str>) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var(ENV_ANDROID_APP_ENDPOINT)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

pub fn resolve_token(explicit: Option<&str>) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            std::env::var(ENV_ANDROID_APP_TOKEN)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}
