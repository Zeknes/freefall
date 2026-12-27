//! Wayland toplevels cannot request a global position on Niri.
//! Float only our mapped bar window and anchor it top-center without persistent rules.
use std::{future::Future, time::Duration};

use anyhow::{Context, Result, bail};
use eframe::egui::Vec2;
use serde::Deserialize;
use tokio::{runtime::Handle, sync::watch, time::sleep};

use crate::process::run;

use super::BAR_APP_ID as APP_ID;

const MAPPED_RETRY_DELAYS_MS: &[u64] = &[0, 40, 80, 160, 320, 640, 1000];
const COALESCE_DELAY: Duration = Duration::from_millis(45);
const TOP_MARGIN_Y: i32 = 10;

trait NiriMsg {
    fn run(&mut self, args: &[&str]) -> impl Future<Output = Result<String>> + Send;
}

struct SystemNiriMsg;

impl NiriMsg for SystemNiriMsg {
    async fn run(&mut self, args: &[&str]) -> Result<String> {
        run("niri", args).await
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct WindowLayout {
    #[serde(default)]
    window_size: Option<[i32; 2]>,
    #[serde(default)]
    tile_size: Option<[f64; 2]>,
}

#[derive(Clone, Debug, Deserialize)]
struct NiriWindow {
    id: u64,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    pid: Option<i64>,
    #[serde(default)]
    is_floating: bool,
    #[serde(default)]
    layout: WindowLayout,
}

impl NiriWindow {
    fn is_bar(&self, pid: u32) -> bool {
        self.app_id.as_deref() == Some(APP_ID) && self.pid == Some(i64::from(pid))
    }

    fn width(&self) -> Option<i32> {
        self.layout
            .window_size
            .map(|size| size[0])
            .filter(|&w| w > 0)
            .or_else(|| {
                self.layout
                    .tile_size
                    .map(|size| size[0].round() as i32)
                    .filter(|&w| w > 0)
            })
    }
}

#[derive(Clone, Debug, Deserialize)]
struct LogicalOutput {
    width: i32,
}

#[derive(Clone, Debug, Deserialize)]
struct FocusedOutput {
    logical: Option<LogicalOutput>,
}

struct Placement {
    pid: u32,
    retry_delays_ms: &'static [u64],
    configured_id: Option<u64>,
    last_placed: Option<(u64, i32)>,
}

impl Placement {
    fn new(pid: u32, retry_delays_ms: &'static [u64]) -> Self {
        Self {
            pid,
            retry_delays_ms,
            configured_id: None,
            last_placed: None,
        }
    }

    fn on_hidden(&mut self) {
        self.configured_id = None;
        self.last_placed = None;
    }

    async fn windows<N: NiriMsg>(&self, niri: &mut N) -> Result<Vec<NiriWindow>> {
        Ok(serde_json::from_str(
            &niri.run(&["msg", "-j", "windows"]).await?,
        )?)
    }

    async fn mapped_bar<N: NiriMsg>(&self, niri: &mut N) -> Result<NiriWindow> {
        for &delay in self.retry_delays_ms {
            if delay > 0 {
                sleep(Duration::from_millis(delay)).await;
            }
            if let Some(win) = self
                .windows(niri)
                .await?
                .into_iter()
                .find(|w| w.is_bar(self.pid))
            {
                return Ok(win);
            }
        }
        bail!("No mapped Freefall bar on Niri")
    }

    async fn find_window_by_id<N: NiriMsg>(
        &self,
        niri: &mut N,
        id: u64,
    ) -> Result<Option<NiriWindow>> {
        Ok(self
            .windows(niri)
            .await?
            .into_iter()
            .find(|w| w.is_bar(self.pid) && w.id == id))
    }

    async fn apply<N: NiriMsg>(
        &mut self,
        niri: &mut N,
        force_configure: bool,
        observed_width: Option<i32>,
    ) -> Result<()> {
        let mut bar = self.mapped_bar(niri).await?;
        let id_str = bar.id.to_string();
        let needs_configure = force_configure || self.configured_id != Some(bar.id);

        if needs_configure {
            if !bar.is_floating {
                niri.run(&["msg", "action", "move-window-to-floating", "--id", &id_str])
                    .await?;
                bar = self
                    .find_window_by_id(niri, bar.id)
                    .await?
                    .context("Freefall bar unmapped after floating on Niri")?;
                if !bar.is_floating {
                    bail!("Niri did not float the Freefall bar");
                }
            }
            if self.configured_id != Some(bar.id) {
                self.last_placed = None;
            }
            self.configured_id = Some(bar.id);
        }

        if !bar.is_floating {
            return Ok(());
        }

        let Some(bar_width) = observed_width
            .filter(|&w| w > 0)
            .or_else(|| bar.width())
        else {
            return Ok(());
        };

        let output_raw = niri.run(&["msg", "-j", "focused-output"]).await?;
        let output: Option<FocusedOutput> = serde_json::from_str(&output_raw)?;
        let Some(logical_width) = output
            .and_then(|o| o.logical)
            .map(|l| l.width)
            .filter(|&w| w > 0)
        else {
            return Ok(());
        };

        let x = (logical_width - bar_width).max(0) / 2;
        if needs_configure || self.last_placed != Some((bar.id, x)) {
            let x_str = x.to_string();
            let y_str = TOP_MARGIN_Y.to_string();
            niri.run(&[
                "msg",
                "action",
                "move-floating-window",
                "--id",
                &id_str,
                "-x",
                &x_str,
                "-y",
                &y_str,
            ])
            .await?;
            self.last_placed = Some((bar.id, x));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Hidden,
    Configure(u64, i32),
    Resize(u64, i32),
}

pub(crate) struct PlacementHandle {
    tx: watch::Sender<Signal>,
    visible: bool,
    mapped_size: Option<[i32; 2]>,
    seq: u64,
}

impl PlacementHandle {
    fn new(tx: watch::Sender<Signal>) -> Self {
        Self {
            tx,
            visible: false,
            mapped_size: None,
            seq: 0,
        }
    }

    pub(crate) fn hide(&mut self) {
        if self.visible || self.mapped_size.is_some() {
            self.visible = false;
            self.mapped_size = None;
            self.tx.send_replace(Signal::Hidden);
        }
    }

    pub(crate) fn observe_ui(&mut self, bar_visible: bool, size: Vec2) {
        if !bar_visible {
            self.hide();
            return;
        }
        if !(size.x.is_finite() && size.y.is_finite() && size.x > 0.0 && size.y > 0.0) {
            return;
        }
        let rounded = [size.x.round() as i32, size.y.round() as i32];
        if !self.visible {
            self.visible = true;
            self.mapped_size = Some(rounded);
            self.seq = self.seq.wrapping_add(1);
            self.tx.send_replace(Signal::Configure(self.seq, rounded[0]));
        } else if self.mapped_size != Some(rounded) {
            self.mapped_size = Some(rounded);
            self.seq = self.seq.wrapping_add(1);
            self.tx.send_replace(Signal::Resize(self.seq, rounded[0]));
        }
    }
}

async fn worker_loop<N: NiriMsg>(
    mut rx: watch::Receiver<Signal>,
    mut placement: Placement,
    mut niri: N,
    coalesce_delay: Duration,
) {
    let mut pending_configure = false;
    let mut pending_run = false;
    let mut observed_width = None;

    loop {
        if !pending_run {
            if rx.changed().await.is_err() {
                return;
            }
            match *rx.borrow_and_update() {
                Signal::Hidden => {
                    placement.on_hidden();
                    pending_configure = false;
                    observed_width = None;
                    continue;
                }
                Signal::Configure(_, width) => {
                    pending_configure = true;
                    pending_run = true;
                    observed_width = Some(width);
                }
                Signal::Resize(_, width) => {
                    pending_run = true;
                    observed_width = Some(width);
                }
            }
        }

        let debounce = sleep(coalesce_delay);
        tokio::pin!(debounce);
        let mut cancelled = false;
        loop {
            tokio::select! {
                () = &mut debounce => break,
                changed = rx.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    match *rx.borrow_and_update() {
                        Signal::Hidden => {
                            placement.on_hidden();
                            pending_configure = false;
                            pending_run = false;
                            observed_width = None;
                            cancelled = true;
                            break;
                        }
                        Signal::Configure(_, width) => {
                            pending_configure = true;
                            observed_width = Some(width);
                        }
                        Signal::Resize(_, width) => {
                            observed_width = Some(width);
                        }
                    }
                }
            }
        }
        if cancelled {
            continue;
        }

        let force_configure = pending_configure;
        let width_snapshot = observed_width;
        pending_configure = false;
        pending_run = false;

        let mut hide_or_close = false;
        let mut rerun_requested = false;
        let _outcome = {
            let apply = placement.apply(&mut niri, force_configure, width_snapshot);
            tokio::pin!(apply);
            loop {
                tokio::select! {
                    res = &mut apply => break Some(res),
                    changed = rx.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        match *rx.borrow_and_update() {
                            Signal::Hidden => {
                                hide_or_close = true;
                                break None;
                            }
                            Signal::Configure(_, width) => {
                                pending_configure = true;
                                observed_width = Some(width);
                                rerun_requested = true;
                            }
                            Signal::Resize(_, width) => {
                                observed_width = Some(width);
                                rerun_requested = true;
                            }
                        }
                    }
                }
            }
        };

        if hide_or_close {
            placement.on_hidden();
            pending_configure = false;
            pending_run = false;
            observed_width = None;
            continue;
        }

        if rerun_requested {
            pending_run = true;
        }
    }
}

/// One serialized worker for Niri bar placement. Coalesces resize bursts and
/// sleeps while idle. Dropping the handle ends the worker.
pub(crate) fn start(runtime: &Handle) -> PlacementHandle {
    let (tx, rx) = watch::channel(Signal::Hidden);
    let placement = Placement::new(std::process::id(), MAPPED_RETRY_DELAYS_MS);
    runtime.spawn(worker_loop(rx, placement, SystemNiriMsg, COALESCE_DELAY));
    PlacementHandle::new(tx)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use anyhow::anyhow;
    use serde_json::json;

    use super::*;

    struct MockNiriMsg {
        calls: Vec<Vec<String>>,
        replies: VecDeque<Result<String>>,
    }

    impl MockNiriMsg {
        fn new(replies: Vec<Result<String>>) -> Self {
            Self {
                calls: Vec::new(),
                replies: replies.into(),
            }
        }
    }

    impl NiriMsg for MockNiriMsg {
        async fn run(&mut self, args: &[&str]) -> Result<String> {
            self.calls
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            self.replies
                .pop_front()
                .unwrap_or_else(|| Err(anyhow!("unexpected niri call: {args:?}")))
        }
    }

    fn window_json(id: u64, app_id: &str, pid: i64, is_floating: bool, width: i32) -> serde_json::Value {
        json!({
            "id": id,
            "app_id": app_id,
            "pid": pid,
            "is_floating": is_floating,
            "layout": {
                "window_size": [width, 50],
                "tile_size": [width as f64, 50.0]
            }
        })
    }

    #[tokio::test]
    async fn floats_tiled_bar_and_positions_top_center() -> Result<()> {
        let mut mock = MockNiriMsg::new(vec![
            Ok(json!([
                window_json(10, "ghostty", 100, false, 1700),
                window_json(42, APP_ID, 777, false, 1700),
            ])
            .to_string()),
            Ok(String::new()),
            Ok(json!([window_json(42, APP_ID, 777, true, 480)]).to_string()),
            Ok(json!({"name": "HDMI-A-1", "logical": {"width": 3440, "height": 1440}}).to_string()),
            Ok(String::new()),
        ]);
        let mut placement = Placement::new(777, &[0]);
        placement.apply(&mut mock, true, Some(480)).await?;
        // (3440 - 480) / 2 = 1480
        assert_eq!(
            mock.calls,
            vec![
                vec!["msg", "-j", "windows"],
                vec!["msg", "action", "move-window-to-floating", "--id", "42"],
                vec!["msg", "-j", "windows"],
                vec!["msg", "-j", "focused-output"],
                vec![
                    "msg",
                    "action",
                    "move-floating-window",
                    "--id",
                    "42",
                    "-x",
                    "1480",
                    "-y",
                    "10",
                ],
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn already_floating_bar_recenters_on_resize_without_refloating() -> Result<()> {
        let mut mock = MockNiriMsg::new(vec![
            Ok(json!([window_json(42, APP_ID, 777, true, 360)]).to_string()),
            Ok(json!({"name": "HDMI-A-1", "logical": {"width": 1920, "height": 1080}}).to_string()),
            Ok(String::new()),
            // Resize to 624 wide: (1920 - 624) / 2 = 648
            Ok(json!([window_json(42, APP_ID, 777, true, 624)]).to_string()),
            Ok(json!({"name": "HDMI-A-1", "logical": {"width": 1920, "height": 1080}}).to_string()),
            Ok(String::new()),
        ]);
        let mut placement = Placement::new(777, &[0]);
        placement.apply(&mut mock, true, Some(360)).await?;
        placement.apply(&mut mock, false, Some(624)).await?;
        assert!(
            !mock
                .calls
                .iter()
                .any(|call| call.iter().any(|arg| arg == "move-window-to-floating"))
        );
        assert_eq!(
            mock.calls.last().unwrap(),
            &vec![
                "msg",
                "action",
                "move-floating-window",
                "--id",
                "42",
                "-x",
                "648",
                "-y",
                "10",
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn worker_tolerates_niri_errors_and_exits_cleanly_on_drop() -> Result<()> {
        struct FailingNiri;
        impl NiriMsg for FailingNiri {
            async fn run(&mut self, _args: &[&str]) -> Result<String> {
                Err(anyhow!("niri unavailable"))
            }
        }
        let (tx, rx) = watch::channel(Signal::Hidden);
        let mut handle = PlacementHandle::new(tx);
        let worker = tokio::spawn(worker_loop(
            rx,
            Placement::new(777, &[0]),
            FailingNiri,
            Duration::from_millis(5),
        ));
        handle.observe_ui(true, Vec2::new(480.0, 50.0));
        sleep(Duration::from_millis(30)).await;
        handle.hide();
        drop(handle);
        tokio::time::timeout(Duration::from_millis(500), worker).await??;
        Ok(())
    }

    #[tokio::test]
    async fn prefers_observed_egui_width_over_stale_niri_tiled_width() -> Result<()> {
        let mut mock = MockNiriMsg::new(vec![
            Ok(json!([window_json(42, APP_ID, 777, false, 1702)]).to_string()),
            Ok(String::new()),
            // Niri still reports stale tiled width (1702) right after floating,
            // while egui observed logical width is 420.
            Ok(json!([window_json(42, APP_ID, 777, true, 1702)]).to_string()),
            Ok(json!({"name": "HDMI-A-1", "logical": {"width": 3440, "height": 1440}}).to_string()),
            Ok(String::new()),
            // Fallback to bar.width() when observed_width is None or non-positive.
            Ok(json!([window_json(42, APP_ID, 777, true, 600)]).to_string()),
            Ok(json!({"name": "HDMI-A-1", "logical": {"width": 3440, "height": 1440}}).to_string()),
            Ok(String::new()),
        ]);
        let mut placement = Placement::new(777, &[0]);
        placement.apply(&mut mock, true, Some(420)).await?;
        // (3440 - 420) / 2 = 1510 (not (3440 - 1702) / 2 = 869)
        assert_eq!(
            mock.calls.last().unwrap(),
            &vec![
                "msg",
                "action",
                "move-floating-window",
                "--id",
                "42",
                "-x",
                "1510",
                "-y",
                "10",
            ]
        );

        placement.apply(&mut mock, false, Some(0)).await?;
        // Falls back to bar.width() = 600: (3440 - 600) / 2 = 1420
        assert_eq!(
            mock.calls.last().unwrap(),
            &vec![
                "msg",
                "action",
                "move-floating-window",
                "--id",
                "42",
                "-x",
                "1420",
                "-y",
                "10",
            ]
        );
        Ok(())
    }
}
