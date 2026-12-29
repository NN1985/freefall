//! Wayland toplevels cannot request a global position or workspace pin.
//! Change only our mapped window. No persistent compositor rules or focus changes.
use std::{future::Future, time::Duration};

use anyhow::{Context, Result, bail};
use eframe::egui::Vec2;
use serde::Deserialize;
use tokio::{runtime::Handle, sync::watch, time::sleep};

use crate::process::run;

use super::BAR_APP_ID as APP_ID;

const MAPPED_RETRY_DELAYS_MS: &[u64] = &[0, 40, 80, 160, 320, 640, 1000];
const COALESCE_DELAY: Duration = Duration::from_millis(45);
/// Wayland clients cannot hide a mapped toplevel, so park the bar here while it is in the tray.
const HIDDEN_WORKSPACE: &str = "special:freefall";

trait Hyprctl {
    fn run(&mut self, args: &[&str]) -> impl Future<Output = Result<String>> + Send;
}

struct SystemHyprctl;

impl Hyprctl for SystemHyprctl {
    async fn run(&mut self, args: &[&str]) -> Result<String> {
        run("hyprctl", args).await
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Workspace {
    /// Omitted for named and special workspaces by recent Hyprland; negative in older ones.
    #[serde(default)]
    id: i64,
    name: String,
}

impl Workspace {
    fn selector(&self) -> String {
        if self.id > 0 {
            self.id.to_string()
        } else {
            format!("name:{}", self.name)
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Client {
    address: String,
    class: String,
    pid: i64,
    mapped: bool,
    #[serde(default)]
    xwayland: bool,
    floating: bool,
    pinned: bool,
    monitor: i64,
    #[serde(default)]
    workspace: Workspace,
    at: [i32; 2],
    size: [i32; 2],
}

fn valid_address(address: &str) -> bool {
    address
        .strip_prefix("0x")
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl Client {
    fn is_bar(&self, pid: u32) -> bool {
        self.mapped
            && !self.xwayland
            && self.pid == i64::from(pid)
            && self.class == APP_ID
            && valid_address(&self.address)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Monitor {
    id: i64,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    scale: f32,
    #[serde(default)]
    transform: u8,
    #[serde(default)]
    reserved: [i32; 4],
}

impl Monitor {
    fn position(&self, bar: &Client, previous_width: Option<i32>) -> [i32; 2] {
        let [left, top, right, bottom] = self.reserved;
        let (w, h) = if self.transform % 2 == 1 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let width = (w as f32 / self.scale).round() as i32 - left - right;
        let height = (h as f32 / self.scale).round() as i32 - top - bottom;
        let origin = [self.x + left, self.y + top];
        let free_x = (width - bar.size[0]).max(0);
        let free_y = (height - bar.size[1]).max(0);
        // A resize normally leaves the top-left corner fixed. Keep the horizontal
        // center anchored around the bar's current position (which preserves user
        // drags) and clamp within the usable area.
        let [x, y] = match previous_width {
            None => [origin[0] + free_x / 2, origin[1] + 10],
            Some(prev_width) => [bar.at[0] + (prev_width - bar.size[0]) / 2, bar.at[1]],
        };
        [
            x.clamp(origin[0], origin[0] + free_x),
            y.clamp(origin[1], origin[1] + free_y),
        ]
    }
}

fn dispatch_succeeded(output: &str) -> bool {
    output.trim().eq_ignore_ascii_case("ok")
}

fn batch_succeeded(output: &str) -> bool {
    let compact: String = output
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let (chunks, remainder) = compact.as_bytes().as_chunks::<2>();
    !chunks.is_empty() && remainder.is_empty() && chunks.iter().all(|c| c == b"ok")
}

struct Placement {
    pid: u32,
    retry_delays_ms: &'static [u64],
    legacy_dispatch: bool,
    configured_address: Option<String>,
    last_address: Option<String>,
    last_width: Option<i32>,
}

impl Placement {
    fn new(pid: u32, retry_delays_ms: &'static [u64]) -> Self {
        Self {
            pid,
            retry_delays_ms,
            legacy_dispatch: false,
            configured_address: None,
            last_address: None,
            last_width: None,
        }
    }

    async fn dispatch<H: Hyprctl>(
        &mut self,
        hyprctl: &mut H,
        target: &str,
        method: &str,
        params: &str,
        legacy: &str,
        args: &str,
    ) -> Result<()> {
        let mut lua_error = None;
        let expr = format!("hl.dsp.window.{method}({{window='{target}',{params}}})");
        if !self.legacy_dispatch {
            // hyprctl prints "Invalid dispatcher" (or a Lua error) and may still
            // exit 0. Treat only "ok" as success so hyprlang configs fall back
            // to legacy dispatchers while Lua configs stay on `hl.dsp.window.*`.
            match hyprctl.run(&["dispatch", &expr]).await {
                Ok(out) if dispatch_succeeded(&out) => return Ok(()),
                Ok(out) if !out.is_empty() && !out.eq_ignore_ascii_case("invalid dispatcher") => {
                    lua_error = Some(out);
                }
                _ => {}
            }
        }
        let out = hyprctl.run(&["dispatch", legacy, args]).await?;
        if !(dispatch_succeeded(&out) || out.is_empty()) {
            if let Some(err) = lua_error {
                bail!("Hyprland {method} failed: {err}");
            }
            bail!("Hyprland {legacy} failed: {out}");
        }
        self.legacy_dispatch = true;
        Ok(())
    }

    async fn clients<H: Hyprctl>(&self, hyprctl: &mut H) -> Result<Vec<Client>> {
        Ok(serde_json::from_str(
            &hyprctl.run(&["-j", "clients"]).await?,
        )?)
    }

    async fn mapped_bar<H: Hyprctl>(&self, hyprctl: &mut H) -> Result<Client> {
        // A new Wayland surface has no client entry until the first frame commits.
        for &delay in self.retry_delays_ms {
            if delay > 0 {
                sleep(Duration::from_millis(delay)).await;
            }
            if let Some(client) = self
                .clients(hyprctl)
                .await?
                .into_iter()
                .find(|c| c.is_bar(self.pid))
            {
                return Ok(client);
            }
        }
        bail!("No mapped Freefall bar")
    }

    async fn find_client_by_address<H: Hyprctl>(
        &self,
        hyprctl: &mut H,
        address: &str,
    ) -> Result<Option<Client>> {
        Ok(self
            .clients(hyprctl)
            .await?
            .into_iter()
            .find(|c| c.is_bar(self.pid) && c.address == address))
    }

    async fn suppress_frame<H: Hyprctl>(hyprctl: &mut H, target: &str) {
        const MODERN_PROPS: [&str; 4] = ["decorate 0", "border_size 0", "no_shadow 1", "no_blur 1"];
        const LEGACY_PROPS: [&str; 3] = ["bordersize 0", "noshadow 1", "noblur 1"];

        // Suppress the rectangular frame around the transparent corners.
        let modern = MODERN_PROPS
            .map(|property| format!("setprop {target} {property}"))
            .join(" ; ");
        match hyprctl.run(&["--batch", &modern]).await {
            Ok(reply) if reply.is_empty() || batch_succeeded(&reply) => {}
            Ok(_) => {
                // Hyprland < 0.53 uses non-underscored setprop names.
                let legacy = LEGACY_PROPS
                    .map(|property| format!("setprop {target} {property}"))
                    .join(" ; ");
                if let Err(err) = hyprctl.run(&["--batch", &legacy]).await {
                    eprintln!("[BAR] Could not clear Hyprland bar decorations: {err:#}");
                }
            }
            Err(err) => {
                eprintln!("[BAR] Could not clear Hyprland bar decorations: {err:#}");
            }
        }
    }

    async fn conceal<H: Hyprctl>(&mut self, hyprctl: &mut H) -> Result<()> {
        self.configured_address = None;
        let Some(bar) = self
            .clients(hyprctl)
            .await?
            .into_iter()
            .find(|c| c.is_bar(self.pid))
        else {
            return Ok(());
        };
        let target = format!("address:{}", bar.address);
        // A pinned window follows the active workspace.
        if bar.pinned {
            self.dispatch(hyprctl, &target, "pin", "action='disable'", "pin", &target)
                .await?;
        }
        self.move_to_workspace(hyprctl, &target, HIDDEN_WORKSPACE)
            .await
    }

    async fn move_to_workspace<H: Hyprctl>(
        &mut self,
        hyprctl: &mut H,
        target: &str,
        selector: &str,
    ) -> Result<()> {
        let quoted = selector.replace('\\', r"\\").replace('\'', r"\'");
        self.dispatch(
            hyprctl,
            target,
            "move",
            &format!("workspace='{quoted}',follow=false"),
            "movetoworkspacesilent",
            &format!("{selector},{target}"),
        )
        .await
    }

    async fn reveal<H: Hyprctl>(&mut self, hyprctl: &mut H, target: &str) -> Result<()> {
        let active: Workspace =
            serde_json::from_str(&hyprctl.run(&["-j", "activeworkspace"]).await?)?;
        self.move_to_workspace(hyprctl, target, &active.selector())
            .await
    }

    async fn apply<H: Hyprctl>(&mut self, hyprctl: &mut H, force_configure: bool) -> Result<()> {
        let mut bar = self.mapped_bar(hyprctl).await?;
        let target = format!("address:{}", bar.address);
        let needs_configure =
            force_configure || self.configured_address.as_deref() != Some(bar.address.as_str());

        if needs_configure {
            if bar.workspace.name == HIDDEN_WORKSPACE {
                self.reveal(hyprctl, &target).await?;
                bar = self
                    .find_client_by_address(hyprctl, &bar.address)
                    .await?
                    .context("Freefall bar unmapped while leaving the tray")?;
            }
            if !bar.floating {
                self.dispatch(
                    hyprctl,
                    &target,
                    "float",
                    "action='set'",
                    "setfloating",
                    &target,
                )
                .await?;
                // Re-query after floating so placement uses the floating geometry
                // rather than the stale tiled size and coordinates.
                bar = self
                    .find_client_by_address(hyprctl, &bar.address)
                    .await?
                    .context("Freefall bar unmapped after floating")?;
                if !bar.floating {
                    bail!("Hyprland did not float the Freefall bar");
                }
            }
            if !bar.pinned {
                self.dispatch(hyprctl, &target, "pin", "action='set'", "pin", &target)
                    .await?;
            }
            Self::suppress_frame(hyprctl, &target).await;
            if self.last_address.as_deref() != Some(bar.address.as_str()) {
                self.last_width = None;
                self.last_address = Some(bar.address.clone());
            }
            self.configured_address = Some(bar.address.clone());
        }

        if !bar.floating || bar.size[0] <= 0 || bar.size[1] <= 0 {
            return Ok(());
        }

        let monitors: Vec<Monitor> =
            serde_json::from_str(&hyprctl.run(&["-j", "monitors"]).await?)?;
        let monitor = monitors
            .iter()
            .find(|m| m.id == bar.monitor && m.scale.is_finite() && m.scale > 0.0)
            .context("Bar monitor unavailable")?;
        let [x, y] = monitor.position(&bar, self.last_width);
        if [x, y] != bar.at {
            self.dispatch(
                hyprctl,
                &target,
                "move",
                &format!("x={x},y={y},relative=false"),
                "movewindowpixel",
                &format!("exact {x} {y},{target}"),
            )
            .await?;
        }
        self.last_width = Some(bar.size[0]);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Signal {
    Hidden,
    Configure(u64),
    Resize(u64),
}

pub(super) struct PlacementHandle {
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

    pub(super) fn hide(&mut self) {
        if self.visible || self.mapped_size.is_some() {
            self.visible = false;
            self.mapped_size = None;
            self.tx.send_replace(Signal::Hidden);
        }
    }

    /// A parked bar gets no frames, so bring it back without waiting for `observe_ui`.
    pub(super) fn show(&mut self) {
        if !self.visible {
            self.visible = true;
            self.seq = self.seq.wrapping_add(1);
            self.tx.send_replace(Signal::Configure(self.seq));
        }
    }

    pub(super) fn observe_ui(&mut self, bar_visible: bool, size: Vec2) {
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
            self.tx.send_replace(Signal::Configure(self.seq));
        } else if self.mapped_size != Some(rounded) {
            self.mapped_size = Some(rounded);
            self.seq = self.seq.wrapping_add(1);
            self.tx.send_replace(Signal::Resize(self.seq));
        }
    }
}

async fn worker_loop<H: Hyprctl>(
    mut rx: watch::Receiver<Signal>,
    mut placement: Placement,
    mut hyprctl: H,
    coalesce_delay: Duration,
) {
    let mut pending_configure = false;
    let mut pending_run = false;
    let mut pending_hide = false;

    loop {
        if std::mem::take(&mut pending_hide)
            && let Err(err) = placement.conceal(&mut hyprctl).await
        {
            eprintln!("[BAR] Could not hide the Hyprland bar: {err:#}");
        }
        if !pending_run {
            if rx.changed().await.is_err() {
                return;
            }
            match *rx.borrow_and_update() {
                Signal::Hidden => {
                    pending_hide = true;
                    pending_configure = false;
                    continue;
                }
                Signal::Configure(_) => {
                    pending_configure = true;
                    pending_run = true;
                }
                Signal::Resize(_) => {
                    pending_run = true;
                }
            }
        }

        // Coalesce rapid resize bursts while cancelling immediately on hide/exit.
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
                            pending_hide = true;
                            pending_configure = false;
                            pending_run = false;
                            cancelled = true;
                            break;
                        }
                        Signal::Configure(_) => {
                            pending_configure = true;
                        }
                        Signal::Resize(_) => {}
                    }
                }
            }
        }
        if cancelled {
            continue;
        }

        let force_configure = pending_configure;
        pending_configure = false;
        pending_run = false;

        let mut hide_or_close = false;
        let mut rerun_requested = false;
        let outcome = {
            let apply = placement.apply(&mut hyprctl, force_configure);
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
                            Signal::Configure(_) => {
                                pending_configure = true;
                                rerun_requested = true;
                            }
                            Signal::Resize(_) => {
                                rerun_requested = true;
                            }
                        }
                    }
                }
            }
        };

        if hide_or_close {
            pending_hide = true;
            pending_configure = false;
            pending_run = false;
            continue;
        }

        if let Some(Err(err)) = outcome {
            eprintln!("[BAR] Could not place the Hyprland bar: {err:#}");
        }
        if rerun_requested {
            pending_run = true;
        }
    }
}

/// One serialized worker. Coalesce resize bursts and sleep while idle, including
/// while a live microphone causes repaints. Dropping the handle ends the worker.
pub(super) fn start(runtime: &Handle) -> PlacementHandle {
    let (tx, rx) = watch::channel(Signal::Hidden);
    let placement = Placement::new(std::process::id(), MAPPED_RETRY_DELAYS_MS);
    runtime.spawn(worker_loop(rx, placement, SystemHyprctl, COALESCE_DELAY));
    PlacementHandle::new(tx)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use anyhow::anyhow;
    use serde_json::json;

    use super::*;

    fn bar() -> Client {
        Client {
            address: "0xabc123".into(),
            class: APP_ID.into(),
            pid: 42,
            mapped: true,
            xwayland: false,
            floating: true,
            pinned: false,
            monitor: 0,
            workspace: Workspace {
                id: 1,
                name: "1".into(),
            },
            at: [0, 0],
            size: [320, 60],
        }
    }

    fn client_json(c: &Client) -> serde_json::Value {
        json!({
            "address": c.address,
            "class": c.class,
            "pid": c.pid,
            "mapped": c.mapped,
            "xwayland": c.xwayland,
            "floating": c.floating,
            "pinned": c.pinned,
            "monitor": c.monitor,
            "workspace": if c.workspace.id > 0 {
                json!({ "id": c.workspace.id, "name": c.workspace.name })
            } else {
                json!({ "name": c.workspace.name })
            },
            "at": c.at,
            "size": c.size,
        })
    }

    fn monitor_json(m: &Monitor) -> serde_json::Value {
        json!({
            "id": m.id,
            "x": m.x,
            "y": m.y,
            "width": m.width,
            "height": m.height,
            "scale": m.scale,
            "transform": m.transform,
            "reserved": m.reserved,
        })
    }

    fn standard_monitor() -> Monitor {
        Monitor {
            id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            transform: 0,
            reserved: [0, 30, 0, 0],
        }
    }

    struct MockHyprctl {
        calls: Vec<Vec<String>>,
        replies: VecDeque<Result<String>>,
    }

    impl MockHyprctl {
        fn new(replies: Vec<Result<String>>) -> Self {
            Self {
                calls: Vec::new(),
                replies: replies.into(),
            }
        }
    }

    impl Hyprctl for MockHyprctl {
        async fn run(&mut self, args: &[&str]) -> Result<String> {
            self.calls
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            self.replies
                .pop_front()
                .unwrap_or_else(|| Err(anyhow!("unexpected hyprctl call: {args:?}")))
        }
    }

    #[test]
    fn targets_only_our_mapped_wayland_bar() {
        let mut c = bar();
        assert!(c.is_bar(42));
        assert!(!c.is_bar(43));
        c.mapped = false;
        assert!(!c.is_bar(42));
        c.mapped = true;
        c.xwayland = true;
        assert!(!c.is_bar(42));
        c.xwayland = false;
        c.class = "overlay".into();
        assert!(!c.is_bar(42));
        c.class = APP_ID.into();
        c.address = "0x0; junk".into();
        assert!(!c.is_bar(42));
        c.address = "0x".into();
        assert!(!c.is_bar(42));
    }

    #[test]
    fn batch_succeeded_accepts_ok_variants_and_rejects_errors() {
        assert!(batch_succeeded("ok"));
        assert!(batch_succeeded("ok\nok\nok\nok"));
        assert!(batch_succeeded("okokokok"));
        assert!(batch_succeeded("OK\nOK"));
        assert!(!batch_succeeded(""));
        assert!(!batch_succeeded("ok\nProp not found\nok"));
        assert!(!batch_succeeded("Invalid prop"));
    }

    #[test]
    fn top_center_respects_scale_rotation_panels_and_drag() {
        let m = Monitor {
            id: 0,
            x: -1280,
            y: 20,
            width: 1080,
            height: 1920,
            scale: 1.5,
            transform: 1,
            reserved: [20, 30, 0, 10],
        };
        let mut c = bar();
        c.at = m.position(&c, None);
        assert_eq!(c.at, [-790, 60]);
        let prev = Some(c.size[0]);
        c.size = [720, 500];
        assert_eq!(m.position(&c, prev), [-990, 60]);
        c.at = [-180, 630];
        assert_eq!(m.position(&c, prev), [-720, 230]);
        c.at = [-1020, 90];
        assert_eq!(m.position(&c, Some(c.size[0])), c.at);
    }

    #[tokio::test]
    async fn initial_tiled_bar_requeries_floating_geometry_before_positioning() -> Result<()> {
        let tiled = Client {
            floating: false,
            pinned: false,
            at: [0, 30],
            size: [1920, 1050],
            ..bar()
        };
        let floated = Client {
            floating: true,
            pinned: false,
            at: [100, 200],
            size: [360, 48],
            ..bar()
        };
        let mut mock = MockHyprctl::new(vec![
            // mapped_bar query returns tiled bar
            Ok(json!([client_json(&tiled)]).to_string()),
            // Lua float succeeds
            Ok("ok".into()),
            // re-query after float returns real floating size
            Ok(json!([client_json(&floated)]).to_string()),
            // Lua pin succeeds
            Ok("ok".into()),
            // modern setprop batch succeeds
            Ok("ok\nok\nok\nok".into()),
            // monitors query
            Ok(json!([monitor_json(&standard_monitor())]).to_string()),
            // Lua move to top-center: (1920 - 360) / 2 = 780, 30 + 10 = 40
            Ok("ok".into()),
        ]);

        let mut placement = Placement::new(42, &[0]);
        placement.apply(&mut mock, true).await?;

        assert_eq!(placement.last_width, Some(360));
        assert_eq!(placement.configured_address.as_deref(), Some("0xabc123"));
        assert!(!placement.legacy_dispatch);
        assert_eq!(
            mock.calls,
            vec![
                vec!["-j", "clients"],
                vec![
                    "dispatch",
                    "hl.dsp.window.float({window='address:0xabc123',action='set'})",
                ],
                vec!["-j", "clients"],
                vec![
                    "dispatch",
                    "hl.dsp.window.pin({window='address:0xabc123',action='set'})",
                ],
                vec![
                    "--batch",
                    "setprop address:0xabc123 decorate 0 ; setprop address:0xabc123 border_size 0 ; setprop address:0xabc123 no_shadow 1 ; setprop address:0xabc123 no_blur 1",
                ],
                vec!["-j", "monitors"],
                vec![
                    "dispatch",
                    "hl.dsp.window.move({window='address:0xabc123',x=780,y=40,relative=false})",
                ],
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn already_pinned_bar_does_not_toggle_pin() -> Result<()> {
        let already_pinned = Client {
            floating: true,
            pinned: true,
            at: [780, 40],
            size: [360, 48],
            ..bar()
        };
        let mut mock = MockHyprctl::new(vec![
            Ok(json!([client_json(&already_pinned)]).to_string()),
            Ok("ok\nok\nok\nok".into()),
            Ok(json!([monitor_json(&standard_monitor())]).to_string()),
        ]);

        let mut placement = Placement::new(42, &[0]);
        placement.apply(&mut mock, true).await?;

        assert!(
            !mock
                .calls
                .iter()
                .any(|c| c.iter().any(|a| a.contains("pin")))
        );
        assert!(
            !mock
                .calls
                .iter()
                .any(|c| c.iter().any(|a| a.contains("float")))
        );
        assert!(
            !mock
                .calls
                .iter()
                .any(|c| c.iter().any(|a| a.contains("move")))
        );
        Ok(())
    }

    #[tokio::test]
    async fn hyprlang_fallback_caches_legacy_dispatch_and_handles_legacy_setprop() -> Result<()> {
        let initial = Client {
            floating: true,
            pinned: false,
            at: [100, 100],
            size: [360, 48],
            ..bar()
        };
        let mut mock = MockHyprctl::new(vec![
            Ok(json!([client_json(&initial)]).to_string()),
            // Lua pin fails on hyprlang -> falls back to legacy pin and caches legacy_dispatch
            Ok("Invalid dispatcher".into()),
            Ok("ok".into()),
            // Hyprland < 0.53 rejects snake_case setprop -> falls back to legacy names
            Ok("ok\nProp not found\nProp not found\nProp not found".into()),
            Ok("ok\nok\nok".into()),
            Ok(json!([monitor_json(&standard_monitor())]).to_string()),
            // Move goes directly to legacy movewindowpixel without re-probing hl.dsp.*
            Ok("ok".into()),
        ]);

        let mut placement = Placement::new(42, &[0]);
        placement.apply(&mut mock, true).await?;

        assert!(placement.legacy_dispatch);
        assert_eq!(
            mock.calls,
            vec![
                vec!["-j", "clients"],
                vec![
                    "dispatch",
                    "hl.dsp.window.pin({window='address:0xabc123',action='set'})",
                ],
                vec!["dispatch", "pin", "address:0xabc123"],
                vec![
                    "--batch",
                    "setprop address:0xabc123 decorate 0 ; setprop address:0xabc123 border_size 0 ; setprop address:0xabc123 no_shadow 1 ; setprop address:0xabc123 no_blur 1",
                ],
                vec![
                    "--batch",
                    "setprop address:0xabc123 bordersize 0 ; setprop address:0xabc123 noshadow 1 ; setprop address:0xabc123 noblur 1",
                ],
                vec!["-j", "monitors"],
                vec![
                    "dispatch",
                    "movewindowpixel",
                    "exact 780 40,address:0xabc123"
                ],
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn lua_nonzero_exit_falls_back_to_legacy_and_lua_error_is_preserved() -> Result<()> {
        // Non-zero exit on Lua attempt still falls back to legacy.
        let mut mock_fallback =
            MockHyprctl::new(vec![Err(anyhow!("hyprctl exited with 1")), Ok("ok".into())]);
        let mut placement = Placement::new(42, &[0]);
        placement
            .dispatch(
                &mut mock_fallback,
                "address:0xabc123",
                "pin",
                "action='set'",
                "pin",
                "address:0xabc123",
            )
            .await?;
        assert!(placement.legacy_dispatch);

        // Real Lua error is preserved when legacy also fails.
        let mut mock_lua_err = MockHyprctl::new(vec![
            Ok("lua error: bad window argument".into()),
            Ok("Invalid dispatcher".into()),
        ]);
        let mut placement = Placement::new(42, &[0]);
        let err = placement
            .dispatch(
                &mut mock_lua_err,
                "address:0xabc123",
                "pin",
                "action='set'",
                "pin",
                "address:0xabc123",
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("lua error: bad window argument"));
        Ok(())
    }

    #[tokio::test]
    async fn resize_respects_manual_unpin_and_unfloat_while_show_reconfigures() -> Result<()> {
        let initial = Client {
            floating: true,
            pinned: false,
            at: [780, 40],
            size: [360, 48],
            ..bar()
        };
        // User manually unpins, then expands bar to 480x320.
        let manually_unpinned = Client {
            floating: true,
            pinned: false,
            at: [780, 40],
            size: [480, 320],
            ..bar()
        };
        // User manually tiles bar, then collapses bar.
        let manually_tiled = Client {
            floating: false,
            pinned: false,
            at: [0, 30],
            size: [960, 1050],
            ..bar()
        };
        // A remapped bar has a new address.
        let remapped = Client {
            address: "0xdef456".into(),
            floating: true,
            pinned: false,
            at: [50, 50],
            size: [360, 48],
            ..bar()
        };

        let mut mock = MockHyprctl::new(vec![
            // 1. Initial configure: pins, clears props, already at [780, 40]
            Ok(json!([client_json(&initial)]).to_string()),
            Ok("ok".into()),
            Ok("ok\nok\nok\nok".into()),
            Ok(json!([monitor_json(&standard_monitor())]).to_string()),
            // 2. Resize while manually unpinned: centers horizontally (780 + (360-480)/2 = 720), does NOT re-pin
            Ok(json!([client_json(&manually_unpinned)]).to_string()),
            Ok(json!([monitor_json(&standard_monitor())]).to_string()),
            Ok("ok".into()),
            // 3. Resize while manually tiled: does NOT re-float, pin, or move
            Ok(json!([client_json(&manually_tiled)]).to_string()),
            // 4. Show with new address: re-pins, clears props, moves to top-center
            Ok(json!([client_json(&remapped)]).to_string()),
            Ok("ok".into()),
            Ok("ok\nok\nok\nok".into()),
            Ok(json!([monitor_json(&standard_monitor())]).to_string()),
            Ok("ok".into()),
        ]);

        let mut placement = Placement::new(42, &[0]);
        placement.apply(&mut mock, true).await?;
        let calls_after_init = mock.calls.len();

        placement.apply(&mut mock, false).await?;
        let resize_unpinned_calls = &mock.calls[calls_after_init..];
        assert_eq!(
            resize_unpinned_calls,
            &[
                vec!["-j", "clients"],
                vec!["-j", "monitors"],
                vec![
                    "dispatch",
                    "hl.dsp.window.move({window='address:0xabc123',x=720,y=40,relative=false})",
                ],
            ]
        );

        let calls_before_tiled = mock.calls.len();
        placement.apply(&mut mock, false).await?;
        assert_eq!(&mock.calls[calls_before_tiled..], &[vec!["-j", "clients"]]);

        let calls_before_show = mock.calls.len();
        placement.apply(&mut mock, true).await?;
        assert_eq!(
            &mock.calls[calls_before_show..],
            &[
                vec!["-j", "clients"],
                vec![
                    "dispatch",
                    "hl.dsp.window.pin({window='address:0xdef456',action='set'})",
                ],
                vec![
                    "--batch",
                    "setprop address:0xdef456 decorate 0 ; setprop address:0xdef456 border_size 0 ; setprop address:0xdef456 no_shadow 1 ; setprop address:0xdef456 no_blur 1",
                ],
                vec!["-j", "monitors"],
                vec![
                    "dispatch",
                    "hl.dsp.window.move({window='address:0xdef456',x=780,y=40,relative=false})",
                ],
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn skips_zero_size_bar_and_rejects_invalid_monitor_scale() -> Result<()> {
        let zero_size = Client {
            floating: true,
            pinned: true,
            size: [0, 0],
            ..bar()
        };
        let mut mock = MockHyprctl::new(vec![
            Ok(json!([client_json(&zero_size)]).to_string()),
            Ok("ok\nok\nok\nok".into()),
        ]);
        let mut placement = Placement::new(42, &[0]);
        placement.apply(&mut mock, true).await?;
        assert_eq!(placement.last_width, None);
        assert_eq!(mock.calls.len(), 2);

        let valid_bar = Client {
            floating: true,
            pinned: true,
            size: [360, 48],
            ..bar()
        };
        let bad_scale_monitor = Monitor {
            scale: 0.0,
            ..standard_monitor()
        };
        let mut mock_bad_scale = MockHyprctl::new(vec![
            Ok(json!([client_json(&valid_bar)]).to_string()),
            Ok("ok\nok\nok\nok".into()),
            Ok(json!([monitor_json(&bad_scale_monitor)]).to_string()),
        ]);
        let mut placement = Placement::new(42, &[0]);
        let err = placement
            .apply(&mut mock_bad_scale, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Bar monitor unavailable"));
        Ok(())
    }

    #[tokio::test]
    async fn worker_coalesces_configure_and_resize_and_cancels_on_hide() -> Result<()> {
        use std::sync::{Arc, Mutex};

        struct SharedMock {
            calls: Arc<Mutex<Vec<Vec<String>>>>,
            replies: Arc<Mutex<VecDeque<Result<String>>>>,
        }

        impl Hyprctl for SharedMock {
            async fn run(&mut self, args: &[&str]) -> Result<String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push(args.iter().map(|s| (*s).to_owned()).collect());
                self.replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| Ok("[]".into()))
            }
        }

        // 1. Coalescing Configure + Resize within debounce preserves Configure.
        let initial = Client {
            floating: true,
            pinned: false,
            at: [720, 40],
            size: [480, 320],
            ..bar()
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(VecDeque::from(vec![
            Ok(json!([client_json(&initial)]).to_string()),
            Ok("ok".into()),
            Ok("ok\nok\nok\nok".into()),
            Ok(json!([monitor_json(&standard_monitor())]).to_string()),
        ])));
        let (tx, rx) = watch::channel(Signal::Hidden);
        let mut handle = PlacementHandle::new(tx);

        // Zero or non-finite sizes are ignored.
        handle.observe_ui(true, Vec2::ZERO);
        handle.observe_ui(true, Vec2::new(f32::NAN, 48.0));
        assert!(!handle.visible);

        let worker = tokio::spawn(worker_loop(
            rx,
            Placement::new(42, &[0]),
            SharedMock {
                calls: calls.clone(),
                replies: replies.clone(),
            },
            Duration::from_millis(20),
        ));

        handle.observe_ui(true, Vec2::new(360.0, 48.0));
        handle.observe_ui(true, Vec2::new(480.0, 320.0));
        sleep(Duration::from_millis(70)).await;

        {
            let recorded = calls.lock().unwrap();
            assert_eq!(recorded.len(), 4);
            assert!(recorded[1].iter().any(|a| a.contains("pin")));
            assert!(recorded[2].iter().any(|a| a.contains("setprop")));
        }

        // Hide while idle resets visible state; drop exits worker cleanly.
        handle.hide();
        assert!(!handle.visible);
        assert_eq!(handle.mapped_size, None);
        drop(handle);
        worker.await?;

        // 2. Hide cancels an in-flight mapped_bar backoff immediately.
        let cancel_calls = Arc::new(Mutex::new(Vec::new()));
        let cancel_replies = Arc::new(Mutex::new(VecDeque::from(vec![Ok("[]".into())])));
        let (tx2, rx2) = watch::channel(Signal::Hidden);
        let mut handle2 = PlacementHandle::new(tx2);
        let worker2 = tokio::spawn(worker_loop(
            rx2,
            Placement::new(42, &[0, 5_000]),
            SharedMock {
                calls: cancel_calls.clone(),
                replies: cancel_replies,
            },
            Duration::from_millis(5),
        ));

        handle2.observe_ui(true, Vec2::new(360.0, 48.0));
        sleep(Duration::from_millis(30)).await;
        assert_eq!(cancel_calls.lock().unwrap().len(), 1);
        handle2.hide();
        drop(handle2);
        tokio::time::timeout(Duration::from_millis(500), worker2)
            .await
            .context("worker should cancel backoff immediately on hide/drop")??;
        // Only the hide's own window lookup follows; the backoff never retries.
        assert_eq!(cancel_calls.lock().unwrap().len(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn hide_parks_the_bar_and_show_returns_it_to_the_active_workspace() -> Result<()> {
        let shown = Client {
            pinned: true,
            at: [500, 200],
            size: [360, 48],
            ..bar()
        };
        let parked = Client {
            pinned: false,
            workspace: Workspace {
                id: 0,
                name: HIDDEN_WORKSPACE.into(),
            },
            ..shown.clone()
        };
        let returned = Client {
            pinned: false,
            ..shown.clone()
        };
        let mut mock = MockHyprctl::new(vec![
            Ok(json!([client_json(&shown)]).to_string()),
            Ok("ok".into()),
            Ok("ok".into()),
            Ok(json!([client_json(&parked)]).to_string()),
            Ok(json!({"name": "it's"}).to_string()),
            Ok("ok".into()),
            Ok(json!([client_json(&returned)]).to_string()),
            Ok("ok".into()),
            Ok("ok\nok\nok\nok".into()),
            Ok(json!([monitor_json(&standard_monitor())]).to_string()),
        ]);
        let mut placement = Placement::new(42, &[0]);
        placement.last_address = Some(shown.address.clone());
        placement.last_width = Some(360);
        placement.conceal(&mut mock).await?;
        placement.apply(&mut mock, true).await?;

        let dispatched: Vec<_> = mock
            .calls
            .iter()
            .filter(|c| c[0] == "dispatch")
            .map(|c| c[1].as_str())
            .collect();
        // No final x/y move: the bar keeps the position it was hidden at.
        assert_eq!(
            dispatched,
            [
                "hl.dsp.window.pin({window='address:0xabc123',action='disable'})",
                "hl.dsp.window.move({window='address:0xabc123',workspace='special:freefall',follow=false})",
                r"hl.dsp.window.move({window='address:0xabc123',workspace='name:it\'s',follow=false})",
                "hl.dsp.window.pin({window='address:0xabc123',action='set'})",
            ]
        );
        Ok(())
    }
}
