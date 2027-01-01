use std::{
    collections::BTreeSet,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use enigo::{Axis, Coordinate, Direction, Enigo, Key as EnigoKey, Keyboard, Mouse, Settings};
use serde_json::{Value, json};
use tokio::{
    process::Child,
    sync::watch,
    time::{Instant, sleep, timeout},
};

#[cfg(target_os = "linux")]
use super::portal::PortalInput;
use super::{
    PortalGrants,
    capture::{Capture, Compositor, DisplayTarget, Monitor, Source},
    keys,
};

#[cfg(not(target_os = "linux"))]
pub struct PortalInput;

#[cfg(not(target_os = "linux"))]
impl PortalInput {
    pub(crate) fn grants(&self) -> PortalGrants {
        PortalGrants::NONE
    }
    pub async fn move_to(&mut self, _: Cursor, _: crate::protocol::Screen) -> Result<()> {
        bail!("Portal input is only supported on Linux")
    }
    pub async fn button(&mut self, _: u32, _: bool) -> Result<()> {
        bail!("Portal input is only supported on Linux")
    }
    pub async fn scroll(&mut self, _: i32, _: i32) -> Result<()> {
        bail!("Portal input is only supported on Linux")
    }
    pub async fn key_code(&mut self, _: u32, _: bool) -> Result<()> {
        bail!("Portal input is only supported on Linux")
    }
    pub async fn press_chord(&mut self, _: u32, _: &[u32], _: Option<char>) -> Result<()> {
        bail!("Portal input is only supported on Linux")
    }
    pub async fn type_text(&mut self, _: &str) -> Result<()> {
        bail!("Portal input is only supported on Linux")
    }
    pub async fn release_all(&mut self) -> Result<()> {
        Ok(())
    }
}
use crate::{
    cursor::Cursor,
    options::{executable, ydotool_socket},
    process::{Worker, command, output, run},
    renderer::Renderer,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum InputBackend {
    Sway,
    Niri,
    Hyprland,
    Umbriel,
    Portal,
    X11Enigo,
    GenericWaylandYdotool,
    Unavailable,
}

fn hyprctl_dispatch_succeeded(output: &str) -> bool {
    output.trim().eq_ignore_ascii_case("ok")
}

pub(crate) fn select_input_backend(
    compositor: Compositor,
    has_portal: bool,
    has_ydotool: bool,
    has_ydotool_socket: bool,
) -> InputBackend {
    match compositor {
        Compositor::Sway => InputBackend::Sway,
        Compositor::Niri => InputBackend::Niri,
        Compositor::Hyprland => InputBackend::Hyprland,
        Compositor::Umbriel => InputBackend::Umbriel,
        Compositor::X11 => InputBackend::X11Enigo,
        Compositor::GnomeWayland | Compositor::KdeWayland => {
            if has_portal {
                InputBackend::Portal
            } else {
                InputBackend::Unavailable
            }
        }
        Compositor::GenericWayland => {
            if has_portal {
                InputBackend::Portal
            } else if has_ydotool && has_ydotool_socket {
                InputBackend::GenericWaylandYdotool
            } else {
                InputBackend::Unavailable
            }
        }
        Compositor::Windows | Compositor::None => InputBackend::Unavailable,
    }
}

#[cfg(target_os = "linux")]
async fn dbus_call_unit(
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
) -> Result<()> {
    timeout(Duration::from_millis(1500), async {
        let conn = ashpd::zbus::Connection::session()
            .await
            .map_err(|e| anyhow!("D-Bus session connection failed: {e}"))?;
        conn.call_method(Some(destination), path, Some(interface), method, &())
            .await
            .map_err(|e| anyhow!("D-Bus {destination}.{method} failed: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("D-Bus call timed out")?
}

#[cfg(not(target_os = "linux"))]
async fn dbus_call_unit(_: &str, _: &str, _: &str, _: &str) -> Result<()> {
    bail!("D-Bus calls are only supported on Linux")
}

#[cfg(target_os = "linux")]
async fn dbus_call_bool(
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
    arg: bool,
) -> Result<()> {
    timeout(Duration::from_millis(1500), async {
        let conn = ashpd::zbus::Connection::session()
            .await
            .map_err(|e| anyhow!("D-Bus session connection failed: {e}"))?;
        conn.call_method(Some(destination), path, Some(interface), method, &(arg,))
            .await
            .map_err(|e| anyhow!("D-Bus {destination}.{method} failed: {e}"))?;
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("D-Bus call timed out")?
}

#[cfg(not(target_os = "linux"))]
async fn dbus_call_bool(_: &str, _: &str, _: &str, _: &str, _: bool) -> Result<()> {
    bail!("D-Bus calls are only supported on Linux")
}

const UNCONFIRMED: &str = "Wayland input release was not confirmed";

#[derive(PartialEq)]
enum HyprlandInput {
    Undecided,
    Virtual,
    Ydotool,
}

#[derive(PartialEq)]
enum HyprlandTarget {
    Wayland(u64),
    XWayland { address: u64, pid: u32 },
    DmsLauncher,
}

#[derive(Clone, Copy, PartialEq)]
enum DmsLauncher {
    Island,
    UmbrielLayer,
}

async fn launcher_status() -> Result<Value> {
    let data = run("dms", &["ipc", "call", "island", "status"]).await?;
    Ok(serde_json::from_str(&data)?)
}

/// DMS only reports focus for the launcher inside its island. Its separate
/// launcher window is a layer surface, so ask the compositor about that one.
async fn umbriel_launcher_focused() -> Result<bool> {
    let data = run("umbriel", &["layers", "--json"]).await?;
    let layers: Vec<Value> = serde_json::from_str(&data)?;
    Ok(layers.iter().any(|layer| {
        layer["focused"] == true
            && matches!(
                layer["namespace"].as_str(),
                Some("dms:spotlight" | "dms:launcher" | "dms:app-launcher")
            )
    }))
}

impl HyprlandTarget {
    async fn active() -> Result<Self> {
        let raw = run("hyprctl", &["activewindow", "-j"]).await?;
        let window: Value = serde_json::from_str(&raw)?;
        let address = window["address"]
            .as_str()
            .and_then(|s| s.strip_prefix("0x"))
            .and_then(|s| u64::from_str_radix(s, 16).ok())
            .filter(|&addr| addr != 0)
            .context("Missing or invalid Hyprland keyboard focus")?;
        match window["xwayland"].as_bool() {
            Some(false) => Ok(Self::Wayland(address)),
            Some(true) => {
                let pid = window["pid"]
                    .as_u64()
                    .and_then(|pid| u32::try_from(pid).ok())
                    .filter(|&pid| pid != 0)
                    .context("Missing or invalid XWayland window PID")?;
                Ok(Self::XWayland { address, pid })
            }
            None => bail!("Missing Hyprland window type"),
        }
    }

    async fn check(&self) -> Result<()> {
        let focused = match self {
            Self::DmsLauncher => launcher_status().await?["launcherInputFocused"] == true,
            _ => Self::active().await? == *self,
        };
        ensure!(focused, "Hyprland keyboard focus changed");
        Ok(())
    }
}

enum WaylandDevices {
    Idle,
    Running {
        worker: Box<Worker>,
        // Cancellation can leave a partial request or an unread acknowledgement.
        dirty: bool,
        may_hold_input: bool,
    },
    Unconfirmed,
}

async fn stop_confirmed(worker: &mut Worker) -> Result<()> {
    drop(worker.writer.take());
    let status = match timeout(Duration::from_secs(1), worker.child.wait()).await {
        Ok(status) => status.context("Waiting for Wayland worker")?,
        Err(_) => {
            worker
                .child
                .kill()
                .await
                .context("Stopping stalled Wayland worker")?;
            bail!("Wayland worker timed out during shutdown");
        }
    };
    // Exit 2 reports a command failure after a successful release round trip.
    ensure!(
        matches!(status.code(), Some(0 | 2)),
        "Wayland worker exited with {status}"
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum X11Action {
    Move,
    Pointer,
    Keyboard,
    Release,
}

pub struct Linux {
    monitor: Arc<Monitor>,
    capture: watch::Sender<Option<DisplayTarget>>,
    epoch: u64,
    focus_uncertain: bool,
    cursor: Cursor,
    devices: WaylandDevices,
    hyprland_input: HyprlandInput,
    portal: Option<PortalInput>,
    enigo: Option<Arc<Mutex<Enigo>>>,
    pointer_invalid: bool,
    launcher: Option<Child>,
    dms: Option<DmsLauncher>,
    legacy_dispatch: bool,
    typewriter: bool,
    buttons: BTreeSet<String>,
    held_keys: BTreeSet<u32>,
    pub(super) modifiers: Vec<String>,
    pending_keys: Vec<u32>,
    pending_enigo_keys: Vec<EnigoKey>,
}

impl Linux {
    pub fn new(monitor: Monitor, portal: Option<PortalInput>, typewriter: bool) -> (Self, Capture) {
        let monitor = Arc::new(monitor);
        let epoch = u64::from(monitor.compositor == Compositor::Niri);
        let (send, receive) = watch::channel(Some(DisplayTarget {
            epoch,
            monitor: monitor.clone(),
        }));
        let linux = Self {
            capture: send,
            epoch,
            focus_uncertain: false,
            cursor: Cursor::center(monitor.screen),
            monitor,
            devices: WaylandDevices::Idle,
            hyprland_input: HyprlandInput::Undecided,
            portal,
            enigo: None,
            pointer_invalid: false,
            launcher: None,
            dms: None,
            legacy_dispatch: false,
            typewriter,
            buttons: BTreeSet::new(),
            held_keys: BTreeSet::new(),
            modifiers: vec![],
            pending_keys: vec![],
            pending_enigo_keys: vec![],
        };
        (linux, Capture::new(Source::Linux(receive)))
    }

    fn requires_virtual_input(&self) -> bool {
        matches!(
            self.monitor.compositor,
            Compositor::Sway | Compositor::Niri | Compositor::Umbriel
        )
    }

    pub(super) fn check_input(&self) -> Result<()> {
        ensure!(
            !matches!(self.devices, WaylandDevices::Unconfirmed),
            UNCONFIRMED
        );
        Ok(())
    }

    pub(super) fn has_holds(&self) -> bool {
        !self.buttons.is_empty() || !self.held_keys.is_empty() || !self.modifiers.is_empty()
    }

    fn dirty(&self) -> bool {
        matches!(self.devices, WaylandDevices::Running { dirty: true, .. })
    }

    fn niri(&self) -> bool {
        self.monitor.compositor == Compositor::Niri
    }
    fn hyprland(&self) -> bool {
        self.monitor.compositor == Compositor::Hyprland
    }
    fn umbriel(&self) -> bool {
        self.monitor.compositor == Compositor::Umbriel
    }
    fn gnome(&self) -> bool {
        self.monitor.compositor == Compositor::GnomeWayland
    }
    fn kde(&self) -> bool {
        self.monitor.compositor == Compositor::KdeWayland
    }
    fn x11(&self) -> bool {
        self.monitor.compositor == Compositor::X11
    }
    fn generic_wayland(&self) -> bool {
        self.monitor.compositor == Compositor::GenericWayland
    }

    fn portal_scoped(&self) -> bool {
        self.monitor.compositor.uses_portal() || self.portal.is_some()
    }

    fn portal_grants(&self) -> PortalGrants {
        self.portal
            .as_ref()
            .map_or(PortalGrants::NONE, PortalInput::grants)
    }

    fn ensure_portal_pointer(&self) -> Result<()> {
        let grants = self.portal_grants();
        if !grants.any() {
            bail!(
                "Portal session has no granted input permissions (view-only); \
                 pointer input is disabled"
            );
        }
        ensure!(
            grants.pointer,
            "RemoteDesktop portal did not grant pointer input"
        );
        Ok(())
    }

    fn ensure_portal_keyboard(&self) -> Result<()> {
        let grants = self.portal_grants();
        if !grants.any() {
            bail!(
                "Portal session has no granted input permissions (view-only); \
                 keyboard input is disabled"
            );
        }
        ensure!(
            grants.keyboard,
            "RemoteDesktop portal did not grant keyboard input"
        );
        Ok(())
    }

    fn portal_pointer(&mut self) -> Result<&mut PortalInput> {
        self.ensure_portal_pointer()?;
        self.portal
            .as_mut()
            .context("Portal input transport unavailable")
    }

    fn portal_keyboard(&mut self) -> Result<&mut PortalInput> {
        self.ensure_portal_keyboard()?;
        self.portal
            .as_mut()
            .context("Portal input transport unavailable")
    }

    fn input_backend(&self) -> InputBackend {
        select_input_backend(
            self.monitor.compositor,
            self.portal.as_ref().is_some_and(|p| p.grants().any()),
            executable("ydotool").is_some(),
            ydotool_socket().is_some(),
        )
    }

    fn ydotool_available(&self) -> bool {
        self.input_backend() == InputBackend::GenericWaylandYdotool
    }

    fn generic_wayland_unavailable_error() -> anyhow::Error {
        anyhow!(
            "Wayland input on this compositor requires ydotool with a running ydotoold daemon \
             (start ydotoold or set YDOTOOL_SOCKET), or run under X11 (enigo), Sway, Niri, Hyprland, or Umbriel"
        )
    }

    async fn enigo_input<F>(&mut self, action: X11Action, op: F) -> Result<()>
    where
        F: FnOnce(&mut Enigo) -> Result<()> + Send + 'static,
    {
        #[cfg(target_os = "linux")]
        let desktop = self
            .monitor
            .x11
            .clone()
            .filter(|_| action != X11Action::Release);
        #[cfg(not(target_os = "linux"))]
        let _ = action;
        let enigo = if let Some(existing) = &self.enigo {
            existing.clone()
        } else {
            let created = timeout(
                Duration::from_secs(3),
                tokio::task::spawn_blocking(|| {
                    Enigo::new(&Settings::default())
                        .map_err(|e| anyhow!("Failed to initialize X11 input via enigo: {e}"))
                }),
            )
            .await
            .context("Initializing X11 input timed out")??;
            let shared = Arc::new(Mutex::new(created?));
            self.enigo = Some(shared.clone());
            shared
        };
        timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || {
                let mut guard = enigo
                    .lock()
                    .map_err(|_| anyhow!("X11 input lock poisoned"))?;
                #[cfg(target_os = "linux")]
                if let Some(desktop) = desktop {
                    desktop.check()?;
                    if matches!(action, X11Action::Keyboard | X11Action::Pointer) {
                        desktop.check_target(action == X11Action::Keyboard)?;
                    }
                }
                op(&mut guard)
            }),
        )
        .await
        .context("X11 input timed out")??
    }

    // Keep the intended output across cancelled repairs, even while capture is suspended.
    fn pin(&mut self, next: Monitor) {
        self.monitor = Arc::new(next);
        self.focus_uncertain = false;
    }

    fn publish(&mut self) -> Result<()> {
        self.epoch = self
            .epoch
            .checked_add(1)
            .context("Display epoch exhausted")?;
        self.capture.send_replace(Some(DisplayTarget {
            epoch: self.epoch,
            monitor: self.monitor.clone(),
        }));
        Ok(())
    }

    pub(super) async fn prepare_action(&mut self) -> Result<()> {
        self.check_input()?;
        if self.niri() {
            ensure!(self.capture.borrow().is_some(), "Niri display unavailable");
            if self.has_holds() || self.dirty() {
                // EOF round-trips all releases before focus can warp the pointer.
                self.stop_devices().await?;
            }
            self.focus_uncertain = true;
        }
        Ok(())
    }

    pub(super) async fn restore_display(&mut self, renderer: &mut Option<Renderer>) -> Result<()> {
        if !self.requires_virtual_input() && !self.buttons.is_empty() {
            self.release_buttons().await?;
            self.hyprland_input = HyprlandInput::Undecided;
        }
        if !self.niri() {
            return Ok(());
        }
        self.stop_devices().await?;
        if !self.focus_uncertain {
            let data = run("niri", &["msg", "-j", "outputs"]).await?;
            let outputs = serde_json::from_str(&data)?;
            if let Some(output) = self.monitor.pinned_output(&outputs)? {
                if let Some(next) = self.monitor.niri_replacement(output) {
                    self.pin(next);
                } else if self.capture.borrow().is_some()
                    && !renderer.as_ref().is_some_and(Renderer::is_closed)
                {
                    return Ok(());
                }
            } else {
                self.focus_uncertain = true;
            }
        }
        self.capture.send_replace(None);
        if self.focus_uncertain {
            let mut next = Monitor::detect(Compositor::Niri).await?;
            next.screen = self.monitor.screen;
            self.pin(next);
        }
        let next = &self.monitor;
        if let Some(overlay) = renderer {
            if overlay.is_closed() {
                *overlay = Renderer::wayland(
                    next.screen,
                    next.output.clone().map(crate::overlay::OutputTarget::Name),
                    self.typewriter,
                )
                .await?;
            } else {
                overlay
                    .retarget(next.output.as_deref().context("Missing Niri output name")?)
                    .await?;
            }
        }
        self.publish()
    }

    pub(super) async fn sync_niri_monitor(&mut self, renderer: &Renderer) -> Result<()> {
        self.check_input()?;
        if !self.niri() {
            return Ok(());
        }
        ensure!(self.capture.borrow().is_some(), "Niri display unavailable");
        let next = Monitor::focused_output()
            .await
            .and_then(|target| self.monitor.niri_change(&target));
        let Some(next) = next.transpose() else {
            self.focus_uncertain = false;
            return Ok(());
        };

        self.capture.send_replace(None);
        let pinned = next.map(|monitor| self.pin(monitor));
        self.stop_devices().await?;
        pinned?;
        renderer
            .retarget(
                self.monitor
                    .output
                    .as_deref()
                    .context("Missing Niri output name")?,
            )
            .await?;
        self.publish()
    }

    async fn stop_devices(&mut self) -> Result<()> {
        self.check_input()?;
        let held = self.has_holds();
        let scoped = self.requires_virtual_input();
        let WaylandDevices::Running {
            worker,
            dirty,
            may_hold_input,
        } = &mut self.devices
        else {
            return Ok(());
        };
        *dirty = true;
        let result = stop_confirmed(worker).await;
        if result.is_err() && scoped && (*may_hold_input || held) {
            self.devices = WaylandDevices::Unconfirmed;
            if self.niri() {
                self.capture.send_replace(None);
            }
            return result.context(UNCONFIRMED);
        }
        self.devices = WaylandDevices::Idle;
        // A helper used only for Super shortcuts cannot release ydotool holds.
        if self.hyprland_input != HyprlandInput::Ydotool {
            self.buttons.clear();
            self.held_keys.clear();
            self.modifiers.clear();
        }
        result
    }

    async fn start_devices(&mut self) -> Result<()> {
        self.check_input()?;
        if matches!(self.devices, WaylandDevices::Idle) {
            let args = if self.niri() {
                Some([
                    "--output",
                    self.monitor
                        .output
                        .as_deref()
                        .context("Missing Niri output name")?,
                ])
            } else if self.umbriel() || self.hyprland() {
                self.monitor
                    .output
                    .as_deref()
                    .map(|name| ["--output", name])
            } else {
                None
            };
            let worker = Worker::start_graceful("freefall-wayland", args.into_iter().flatten())?;
            self.devices = WaylandDevices::Running {
                worker: Box::new(worker),
                dirty: true,
                may_hold_input: false,
            };
            let WaylandDevices::Running { worker, dirty, .. } = &mut self.devices else {
                unreachable!()
            };
            if let Err(error) = worker.expect("ready").await {
                self.stop_devices().await?;
                return Err(error);
            }
            *dirty = false;
            if self.hyprland() && self.hyprland_input == HyprlandInput::Undecided {
                self.hyprland_input = HyprlandInput::Virtual;
            }
        }
        Ok(())
    }

    async fn send_device_input(&mut self, payload: Value) -> Result<()> {
        self.start_devices().await?;
        let WaylandDevices::Running {
            worker,
            dirty,
            may_hold_input,
        } = &mut self.devices
        else {
            unreachable!()
        };
        *dirty = true;
        *may_hold_input = match payload["op"].as_str() {
            Some("move" | "scroll") => false,
            Some("button" | "key") => payload["down"] == true,
            Some("modifiers") => payload["mods"] != 0,
            _ => true,
        };
        if let Err(error) = worker.input(payload).await {
            self.stop_devices().await?;
            return Err(error);
        }
        *dirty = false;
        *may_hold_input = false;
        Ok(())
    }

    // Negotiate before sending input. Once a button might be down, switching
    // devices or replaying an unacknowledged event can leave it stuck.
    async fn use_virtual_input(&mut self) -> bool {
        if !self.hyprland() {
            return self.requires_virtual_input();
        }
        match self.hyprland_input {
            HyprlandInput::Virtual => return true,
            HyprlandInput::Ydotool => return false,
            HyprlandInput::Undecided => {}
        }
        if let Err(err) = self.start_devices().await {
            eprintln!(
                "[INPUT] Hyprland virtual devices unavailable: {err:#}. Falling back to ydotool."
            );
            self.hyprland_input = HyprlandInput::Ydotool;
            return false;
        }
        true
    }

    async fn dispatch(&mut self, expression: &str, legacy: &[&str]) -> Result<()> {
        let mut lua_error = None;
        if !self.legacy_dispatch {
            // hyprctl prints "Invalid dispatcher" (or a Lua error) and still
            // exits 0. Treat only "ok" as success so hyprlang configs fall back
            // to the legacy dispatcher while Lua configs stay on `hl.dsp.*`.
            match run("hyprctl", &["dispatch", expression]).await {
                Ok(out) if hyprctl_dispatch_succeeded(&out) => return Ok(()),
                Ok(out) if !out.is_empty() && !out.eq_ignore_ascii_case("invalid dispatcher") => {
                    lua_error = Some(out);
                }
                _ => {}
            }
        }
        let mut args = vec!["dispatch"];
        args.extend_from_slice(legacy);
        let out = run("hyprctl", &args).await?;
        if !(hyprctl_dispatch_succeeded(&out) || out.is_empty()) {
            if let Some(err) = lua_error {
                bail!("hyprctl dispatch {expression} failed: {err}");
            }
            bail!("hyprctl {} failed: {out}", args.join(" "));
        }
        self.legacy_dispatch = true;
        Ok(())
    }

    async fn ydotool(&self, args: &[&str]) -> Result<()> {
        ensure!(
            !self.requires_virtual_input(),
            "Global input is disabled for {:?}",
            self.monitor.compositor
        );
        ensure!(
            !self.portal_scoped(),
            "Global ydotool input is disabled for portal sessions"
        );
        ensure!(
            self.monitor.compositor != Compositor::None,
            "No display server detected (set WAYLAND_DISPLAY or DISPLAY)"
        );
        if self.generic_wayland() && !self.ydotool_available() {
            return Err(Self::generic_wayland_unavailable_error());
        }
        let mut cmd = command("ydotool");
        if let Some(socket) = ydotool_socket() {
            cmd.env("YDOTOOL_SOCKET", socket);
        }
        let result = output(cmd.args(args), Duration::from_secs(3)).await;
        if self.hyprland_input == HyprlandInput::Ydotool {
            result.context("Hyprland input needs a working freefall-wayland helper or ydotool with a running ydotoold")?;
        } else {
            result?;
        }
        Ok(())
    }

    fn pointer_target(&self, cmd: &Value) -> Result<Cursor> {
        if self.x11() && self.pointer_invalid {
            ensure!(
                cmd.get("x").is_some()
                    && cmd.get("y").is_some()
                    && cmd["x"].get("relative").is_none()
                    && cmd["y"].get("relative").is_none(),
                "Provide an absolute on-screen position after a failed move"
            );
        }
        self.cursor.resolve(cmd, self.monitor.screen, self.x11())
    }

    fn pointer_position(&self, cursor: Cursor) -> Result<(i32, i32)> {
        #[cfg(target_os = "linux")]
        if let Some(desktop) = &self.monitor.x11 {
            return desktop.layout.position(cursor);
        }
        self.monitor.check_hyprland_pointer(cursor)?;
        Ok(self.monitor.position(cursor))
    }

    async fn move_to(&mut self, cursor: Cursor) -> Result<()> {
        let Cursor { x, y } = cursor;
        #[cfg(target_os = "linux")]
        if let Some(desktop) = &self.monitor.x11 {
            if !self.buttons.is_empty() {
                desktop.layout.check_segment(self.cursor, cursor)?;
            }
            desktop.check()?;
        }
        let (sx, sy) = self.pointer_position(cursor)?;
        if self.requires_virtual_input() {
            let screen = self.monitor.screen;
            self.send_device_input(json!({
                "op":"move", "x":x, "y":y, "width":screen.width, "height":screen.height,
                "transform":self.monitor.transform,
            }))
            .await?;
        } else if self.hyprland() {
            // hyprctl warps the seat cursor in layout coordinates. Button
            // events go through zwlr_virtual_pointer; Hyprland delivers those
            // at that device's last motion, not at the hyprctl position, so
            // the virtual pointer has to move too (hyprwm/Hyprland#4167).
            let virtual_ok = self.use_virtual_input().await;
            self.dispatch(
                &format!("hl.dsp.cursor.move({{x={sx},y={sy}}})"),
                &["movecursor", &sx.to_string(), &sy.to_string()],
            )
            .await?;
            if virtual_ok {
                let screen = self.monitor.screen;
                self.send_device_input(json!({
                    "op":"move", "x":x, "y":y,
                    "width":screen.width, "height":screen.height,
                    "transform":self.monitor.transform,
                }))
                .await?;
            }
        } else if self.portal_scoped() {
            let screen = self.monitor.screen;
            self.portal_pointer()?.move_to(cursor, screen).await?;
        } else if self.x11() {
            self.enigo_input(X11Action::Move, move |enigo| {
                enigo
                    .move_mouse(sx, sy, Coordinate::Abs)
                    .map_err(|e| anyhow!("X11 pointer move failed: {e}"))?;
                ensure!(
                    enigo.location()? == (sx, sy),
                    "X11 pointer missed the selected display"
                );
                Ok(())
            })
            .await?;
        } else {
            self.ydotool(&[
                "mousemove",
                "--absolute",
                "-x",
                &sx.to_string(),
                "-y",
                &sy.to_string(),
            ])
            .await?;
        }
        self.cursor = cursor;
        self.pointer_invalid = false;
        Ok(())
    }

    async fn ensure_output_cursor(&mut self) -> Result<()> {
        self.monitor.check_hyprland_pointer(self.cursor)?;
        if self.niri() {
            self.move_to(self.cursor).await?;
        }
        Ok(())
    }

    async fn button(&mut self, button: &str, down: bool) -> Result<()> {
        let code = keys::button(button)?;
        if down {
            self.monitor.check_hyprland_pointer(self.cursor)?;
        }
        if self.portal_scoped() {
            self.ensure_portal_pointer()?;
            if down {
                self.buttons.insert(button.to_owned());
            }
            self.portal_pointer()?.button(code, down).await?;
            if !down {
                self.buttons.remove(button);
            }
            return Ok(());
        }
        let virtual_input = self.use_virtual_input().await;
        // Track host presses before awaiting them. The worker releases unacknowledged
        // virtual presses on EOF.
        if down && !virtual_input {
            self.buttons.insert(button.to_owned());
        }
        if virtual_input {
            self.send_device_input(json!({"op":"button","code":code,"down":down}))
                .await?;
            if down {
                self.buttons.insert(button.to_owned());
            }
        } else if self.x11() {
            let enigo_button = keys::enigo_button(button)?;
            let expected = down
                .then(|| self.pointer_position(self.cursor))
                .transpose()?;
            let dir = if down {
                Direction::Press
            } else {
                Direction::Release
            };
            self.enigo_input(
                if down {
                    X11Action::Pointer
                } else {
                    X11Action::Release
                },
                move |enigo| {
                    ensure!(
                        expected.is_none() || Some(enigo.location()?) == expected,
                        "X11 pointer moved before press"
                    );
                    enigo
                        .button(enigo_button, dir)
                        .map_err(|e| anyhow!("X11 mouse button failed: {e}"))
                },
            )
            .await?;
        } else {
            let action = if down { 0x40 } else { 0x80 };
            self.ydotool(&["click", &format!("{:#x}", action + code - 272)])
                .await?;
        }
        if !down {
            self.buttons.remove(button);
        }
        Ok(())
    }

    async fn send_keys(&self, sequence: impl IntoIterator<Item = (u32, bool)>) -> Result<()> {
        let seq: Vec<_> = sequence
            .into_iter()
            .map(|(k, down)| format!("{k}:{}", u8::from(down)))
            .collect();
        if seq.is_empty() {
            return Ok(());
        }
        let mut args = vec!["key"];
        args.extend(seq.iter().map(String::as_str));
        self.ydotool(&args).await
    }

    async fn release_pending_keys(&mut self) -> Result<()> {
        if !self.pending_enigo_keys.is_empty() {
            let keys: Vec<EnigoKey> = self.pending_enigo_keys.drain(..).rev().collect();
            if self.enigo.is_some() {
                self.enigo_input(X11Action::Release, move |enigo| {
                    for key in keys {
                        enigo
                            .key(key, Direction::Release)
                            .map_err(|e| anyhow!("X11 key release failed: {e}"))?;
                    }
                    Ok(())
                })
                .await?;
            }
        }
        if !self.pending_keys.is_empty() {
            let keys: Vec<u32> = self.pending_keys.drain(..).rev().collect();
            if self.portal_scoped() {
                let portal = self.portal_keyboard()?;
                for code in keys {
                    portal.key_code(code, false).await?;
                }
            } else {
                self.send_keys(keys.into_iter().map(|k| (k, false))).await?;
            }
        }
        Ok(())
    }

    async fn start_pointer_modifiers(&mut self) -> Result<()> {
        if self.modifiers.is_empty() || self.use_virtual_input().await {
            return Ok(());
        }
        if self.portal_scoped() {
            self.ensure_portal_keyboard()?;
            let codes = keys::codes(&self.modifiers)?;
            self.pending_keys = codes.clone();
            for code in codes {
                self.portal_keyboard()?.key_code(code, true).await?;
            }
            return Ok(());
        }
        if self.x11() {
            let mods: Vec<EnigoKey> = self
                .modifiers
                .iter()
                .map(|m| keys::enigo_modifier(m))
                .collect::<Result<_>>()?;
            self.pending_enigo_keys = mods.clone();
            self.enigo_input(X11Action::Keyboard, move |enigo| {
                for key in mods {
                    enigo
                        .key(key, Direction::Press)
                        .map_err(|e| anyhow!("X11 modifier press failed: {e}"))?;
                }
                Ok(())
            })
            .await?;
        } else {
            self.pending_keys = keys::codes(&self.modifiers)?;
            self.send_keys(self.pending_keys.iter().map(|&k| (k, true)))
                .await?;
        }
        Ok(())
    }

    async fn press_x11(&mut self, key: &str, mods: &[String]) -> Result<()> {
        let mut enigo_mods: Vec<EnigoKey> = mods
            .iter()
            .map(|m| keys::enigo_modifier(m))
            .collect::<Result<_>>()?;
        if enigo_mods.is_empty() && key.chars().count() == 1 && !key.contains(['\n', '\r', '\t']) {
            return self.type_part(key, None).await;
        }
        let target =
            if !enigo_mods.is_empty() && key.len() == 1 && key.as_bytes()[0].is_ascii_uppercase() {
                if !enigo_mods.contains(&EnigoKey::Shift) && !enigo_mods.contains(&EnigoKey::RShift)
                {
                    enigo_mods.push(EnigoKey::Shift);
                }
                EnigoKey::Unicode(key.as_bytes()[0].to_ascii_lowercase() as char)
            } else {
                keys::enigo_key(key)?
            };
        self.pending_enigo_keys = enigo_mods.clone();
        self.enigo_input(X11Action::Keyboard, move |enigo| {
            for &m in &enigo_mods {
                enigo
                    .key(m, Direction::Press)
                    .map_err(|e| anyhow!("X11 modifier press failed: {e}"))?;
            }
            let click_result = enigo
                .key(target, Direction::Click)
                .map_err(|e| anyhow!("X11 key press failed: {e}"));
            let mut release_err = None;
            for &m in enigo_mods.iter().rev() {
                if let Err(e) = enigo.key(m, Direction::Release)
                    && release_err.is_none()
                {
                    release_err = Some(anyhow!("X11 modifier release failed: {e}"));
                }
            }
            click_result?;
            if let Some(err) = release_err {
                return Err(err);
            }
            Ok(())
        })
        .await?;
        self.pending_enigo_keys.clear();
        Ok(())
    }

    async fn press(&mut self, key: &str, mods: &[String]) -> Result<()> {
        self.press_with_target(key, mods, None).await
    }

    async fn press_with_target(
        &mut self,
        key: &str,
        mods: &[String],
        target: Option<&HyprlandTarget>,
    ) -> Result<()> {
        if self.x11() {
            return self.press_x11(key, mods).await;
        }
        if self.portal_scoped() {
            self.ensure_portal_keyboard()?;
            if mods.is_empty() && key.chars().count() == 1 && !key.contains(['\n', '\r', '\t']) {
                return self.type_part(key, None).await;
            }
            let mask = keys::mask(mods)?;
            if let Some((code, shifted)) = keys::key(key) {
                let mut mod_codes = keys::codes(mods)?;
                if shifted && mask & 1 == 0 {
                    mod_codes.push(42);
                }
                let mut chars = key.chars();
                let letter = chars.next().filter(|_| chars.next().is_none());
                return self
                    .portal_keyboard()?
                    .press_chord(code, &mod_codes, letter)
                    .await;
            }
            if let Ok((_, code, _)) = keys::modifier(&key.to_ascii_lowercase()) {
                let mod_codes = keys::codes(mods)?;
                return self
                    .portal_keyboard()?
                    .press_chord(code, &mod_codes, None)
                    .await;
            }
            bail!("Unsupported key for portal input: {key}");
        }
        ensure!(
            self.monitor.compositor != Compositor::None,
            "No display server detected (set WAYLAND_DISPLAY or DISPLAY)"
        );
        let mask = keys::mask(mods)?;
        let super_chord = self.hyprland() && mask & keys::SUPER_MASK != 0;
        if let Some((code, shifted)) = keys::key(key) {
            // Hyprland matches physical shortcuts against its keymap. wtype
            // assigns temporary keycodes which can trigger a different binding.
            let ctrl_alt_fn = matches!(code, 59..=68 | 87 | 88) && mask & (4 | 8) == (4 | 8);
            let shortcut = !mods.is_empty() || key.len() > 1 || key == " ";
            let virtual_input = self.requires_virtual_input()
                || super_chord
                || self.hyprland() && (code == keys::KEY_LEFTMETA || ctrl_alt_fn)
                || shortcut && self.use_virtual_input().await;
            self.check_launcher_key(code).await?;
            if let Some(target) = target {
                target.check().await?;
            }
            if virtual_input {
                return self
                    .send_device_input(
                        json!({"op":"press","code":code,"mods":mask|u32::from(shifted)}),
                    )
                    .await;
            }
            let can_ydotool = if self.generic_wayland() {
                self.ydotool_available()
            } else {
                executable("ydotool").is_some()
            };
            if shortcut && can_ydotool {
                let mut codes = keys::codes(mods)?;
                if shifted && mask & 1 == 0 {
                    codes.push(42);
                }
                codes.push(code);
                self.pending_keys = codes;
                self.send_keys(
                    self.pending_keys
                        .iter()
                        .map(|&k| (k, true))
                        .chain(self.pending_keys.iter().rev().map(|&k| (k, false))),
                )
                .await?;
                self.pending_keys.clear();
                return Ok(());
            }
        }
        ensure!(!super_chord, "Unsupported key in Super shortcut: {key}");
        if mods.is_empty() && key.chars().count() == 1 && !key.contains(['\n', '\r', '\t']) {
            let target = self.text_target().await?;
            return self.type_part(key, target.as_ref()).await;
        }
        let name = keys::wtype_key(key);
        ensure!(!name.is_empty(), "Missing key name");
        let mut args = vec!["-s", "45"];
        for m in mods {
            args.extend(["-M", keys::modifier(m)?.0]);
        }
        args.extend(["-k", &name]);
        if self.generic_wayland() {
            if executable("wtype").is_some() && run("wtype", &args).await.is_ok() {
                return Ok(());
            }
            return Err(Self::generic_wayland_unavailable_error());
        }
        run("wtype", &args).await?;
        Ok(())
    }

    async fn text_target(&self) -> Result<Option<HyprlandTarget>> {
        if !cfg!(target_os = "linux") || !self.hyprland() || self.portal_scoped() {
            return Ok(None);
        }
        ensure!(
            self.modifiers.is_empty() && self.held_keys.is_empty(),
            "Release held keys before typing text"
        );
        // A layer-shell launcher can have keyboard focus over an unrelated XWayland window.
        if self.dms.is_some() {
            self.wait_for_launcher(false).await?;
            return Ok(Some(HyprlandTarget::DmsLauncher));
        }
        Ok(Some(HyprlandTarget::active().await?))
    }

    async fn hyprland_text(&mut self, mut text: &str, target: &HyprlandTarget) -> Result<()> {
        // wtype assigns temporary codes starting at KEY_1. XWayland can read
        // "Yes" as "123", and Chromium can treat codes 14/15 as Backspace/Tab.
        const BATCH: usize = 40;
        let printable = text.bytes().all(|b| matches!(b, b' '..=b'~'));
        if printable && self.use_virtual_input().await {
            sleep(Duration::from_millis(45)).await;
            for i in 0..text.len() {
                if i % BATCH == 0 {
                    target.check().await?;
                }
                let (code, shifted) =
                    keys::key(&text[i..=i]).context("Unsupported printable key")?;
                self.send_device_input(json!({"op":"press","code":code,"mods":u32::from(shifted)}))
                    .await?;
            }
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let HyprlandTarget::XWayland { pid, .. } = *target {
            // Verify the X server is targeting the same client before typing.
            let mut chars = text.chars().peekable();
            while chars.peek().is_some() {
                let owned: String = chars.by_ref().take(BATCH).collect();
                target.check().await?;
                self.enigo_input(X11Action::Keyboard, move |enigo| {
                    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
                    let (conn, _) = x11rb::connect(None)?;
                    let focus = conn.get_input_focus()?.reply()?.focus;
                    let atom = conn.intern_atom(true, b"_NET_WM_PID")?.reply()?.atom;
                    let prop = conn
                        .get_property(false, focus, atom, AtomEnum::CARDINAL, 0, 1)?
                        .reply()?;
                    let owner = prop.value32().and_then(|mut values| values.next());
                    ensure!(owner == Some(pid), "XWayland keyboard focus mismatch");
                    enigo
                        .text(&owned)
                        .map_err(|e| anyhow!("XWayland text input failed: {e}"))
                })
                .await?;
            }
            return Ok(());
        }
        let wtype = executable("wtype").is_some();
        ensure!(
            wtype || printable && executable("ydotool").is_some(),
            "Hyprland needs freefall-wayland or ydotoold for ASCII text and wtype for native Wayland Unicode text"
        );
        // Limit each wtype keymap to codes 2..=13.
        let limit = if wtype { 12 } else { BATCH };
        while !text.is_empty() {
            let end = text
                .char_indices()
                .nth(limit)
                .map_or(text.len(), |(i, _)| i);
            let (part, tail) = text.split_at(end);
            target.check().await?;
            if wtype {
                run("wtype", &["-s", "45", "--", part]).await?;
            } else {
                self.ydotool_type(part).await?;
            }
            text = tail;
        }
        Ok(())
    }

    async fn type_part(&mut self, text: &str, target: Option<&HyprlandTarget>) -> Result<()> {
        if let Some(target) = target {
            return self.hyprland_text(text, target).await;
        }
        if self.umbriel() && self.dms.is_some() {
            self.wait_for_launcher(false).await?;
        }
        if self.portal_scoped() {
            return self.portal_keyboard()?.type_text(text).await;
        }
        if self.x11() {
            let owned = text.to_owned();
            return self
                .enigo_input(X11Action::Keyboard, move |enigo| {
                    enigo
                        .text(&owned)
                        .map_err(|e| anyhow!("X11 text input failed: {e}"))
                })
                .await;
        }
        ensure!(
            self.monitor.compositor != Compositor::None,
            "No display server detected (set WAYLAND_DISPLAY or DISPLAY)"
        );
        if self.generic_wayland() {
            if executable("wtype").is_some()
                && run("wtype", &["-s", "45", "--", text]).await.is_ok()
            {
                return Ok(());
            }
            if self.ydotool_available() {
                return self.ydotool_type(text).await;
            }
            return Err(Self::generic_wayland_unavailable_error());
        }
        if self.requires_virtual_input() || executable("wtype").is_some() {
            run("wtype", &["-s", "45", "--", text]).await?;
        } else {
            self.ydotool_type(text).await?;
        }
        Ok(())
    }

    async fn ydotool_type(&self, text: &str) -> Result<()> {
        ensure!(
            text.is_ascii(),
            "ydotool can only type ASCII text; install wtype to type {text:?}"
        );
        self.ydotool(&["type", "--key-delay", "1", "--", text])
            .await
    }

    async fn type_text(&mut self, text: &str) -> Result<()> {
        ensure!(!text.contains('\0'), "Invalid text");
        if self.portal_scoped() {
            self.ensure_portal_keyboard()?;
        }
        if text.is_empty() {
            return Ok(());
        }
        let target = self.text_target().await?;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        // EIS validates the whole command before an Enter can submit a prefix.
        #[cfg(target_os = "linux")]
        if self.portal.as_ref().is_some_and(PortalInput::uses_eis) {
            return self.portal_keyboard()?.type_text(&text).await;
        }
        let launcher = self.dms;
        for chunk in text.split_inclusive(['\n', '\t']) {
            ensure!(self.dms == launcher, "Launcher closed during text input");
            let part = chunk.trim_end_matches(['\n', '\t']);
            if !part.is_empty() {
                self.type_part(part, target.as_ref()).await?;
            }
            if chunk.ends_with('\n') {
                self.press_with_target("enter", &[], target.as_ref())
                    .await?;
            }
            if chunk.ends_with('\t') {
                self.press_with_target("tab", &[], target.as_ref()).await?;
            }
        }
        Ok(())
    }

    async fn check_launcher_key(&mut self, code: u32) -> Result<()> {
        if self.dms.is_none() {
            return Ok(());
        }
        if self.umbriel() {
            // Start the worker before the final focus check.
            self.start_devices().await?;
        }
        let result = if code == keys::KEY_ENTER || self.umbriel() {
            self.wait_for_launcher(code == keys::KEY_ENTER).await
        } else {
            Ok(())
        };
        // Keep guarding retries after a refused Enter. Escape cancels even if focus was lost.
        if code == keys::KEY_ESC || (code == keys::KEY_ENTER && result.is_ok()) {
            self.dms = None;
        }
        result
    }

    async fn wait_for_umbriel_launcher() -> Result<DmsLauncher> {
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            // Without an island host DMS omits launcherInputFocused altogether.
            if launcher_status()
                .await
                .is_ok_and(|s| s["launcherInputFocused"] == true)
            {
                return Ok(DmsLauncher::Island);
            }
            if umbriel_launcher_focused().await? {
                return Ok(DmsLauncher::UmbrielLayer);
            }
            ensure!(Instant::now() < deadline, "No focused DMS launcher");
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_for_launcher(&self, require_match: bool) -> Result<()> {
        if self.dms == Some(DmsLauncher::UmbrielLayer) {
            if require_match {
                // The standalone launcher debounces app search but reports no count.
                sleep(Duration::from_millis(180)).await;
            }
            ensure!(umbriel_launcher_focused().await?, "DMS launcher lost focus");
            return Ok(());
        }

        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let status = launcher_status().await?;
            if !self.umbriel() && status.get("launcherInputFocused").is_none() {
                // Older DMS versions don't report focus.
                sleep(Duration::from_millis(180)).await;
                return Ok(());
            }
            let focused = status["launcherInputFocused"] == true;
            ensure!(focused || !self.umbriel(), "DMS launcher lost focus");
            if focused
                && (!require_match || status["launcherResultCount"].as_u64().unwrap_or(0) > 0)
            {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "No focused launcher result");
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn open_launcher(&mut self) -> Result<()> {
        if self.portal_scoped() {
            self.ensure_portal_keyboard()?;
        }
        if let Some(launcher) = &mut self.launcher
            && launcher.try_wait()?.is_none()
        {
            return Ok(());
        }
        if self.gnome() {
            if dbus_call_unit(
                "org.gnome.Shell",
                "/org/gnome/Shell",
                "org.gnome.Shell",
                "FocusSearch",
            )
            .await
            .is_ok()
            {
                sleep(Duration::from_millis(180)).await;
                return Ok(());
            }
            self.press("super", &[])
                .await
                .context("Could not open GNOME Overview search")?;
            sleep(Duration::from_millis(220)).await;
            return Ok(());
        }
        if self.kde() {
            if dbus_call_unit("org.kde.krunner", "/App", "org.kde.krunner.App", "display")
                .await
                .is_ok()
            {
                sleep(Duration::from_millis(180)).await;
                return Ok(());
            }
            self.press("space", &["alt".into()])
                .await
                .context("Could not open KDE KRunner")?;
            sleep(Duration::from_millis(180)).await;
            return Ok(());
        }
        if self.portal_scoped() {
            return self.press("super", &[]).await;
        }
        self.dms = None;
        if (self.hyprland() || self.umbriel())
            && executable("dms").is_some()
            && run("dms", &["ipc", "call", "launcher", "open"])
                .await
                .is_ok()
        {
            // Once DMS accepted open, never stack another launcher on top of it.
            self.dms = Some(if self.umbriel() {
                let result = Self::wait_for_umbriel_launcher().await;
                if result.is_err() {
                    let _ = run("dms", &["ipc", "call", "launcher", "close"]).await;
                }
                result?
            } else {
                self.wait_for_launcher(false).await?;
                DmsLauncher::Island
            });
            return Ok(());
        }
        if !self.x11()
            && executable("noctalia").is_some()
            && run("noctalia", &["msg", "panel-open", "launcher"])
                .await
                .is_ok()
        {
            sleep(Duration::from_millis(180)).await;
            return Ok(());
        }
        let candidates: &[(&str, &[&str])] = if self.x11() {
            &[
                ("rofi", &["-show", "drun"]),
                (
                    "fuzzel",
                    &["--prompt=Open app: ", "--no-exit-on-keyboard-focus-loss"],
                ),
                ("dmenu_run", &[]),
                ("dmenu", &[]),
            ]
        } else {
            &[
                (
                    "fuzzel",
                    &["--prompt=Open app: ", "--no-exit-on-keyboard-focus-loss"],
                ),
                ("rofi", &["-show", "drun"]),
                ("wofi", &["--show", "drun"]),
            ]
        };
        for (program, args) in candidates {
            if executable(program).is_none() {
                continue;
            }
            let mut launcher = command(program).args(*args).stdout(Stdio::null()).spawn()?;
            if timeout(Duration::from_millis(200), launcher.wait())
                .await
                .is_err()
            {
                self.launcher = Some(launcher);
                return Ok(());
            }
        }
        if self.x11() || (self.generic_wayland() && self.ydotool_available()) {
            return self.press("super", &[]).await;
        }
        bail!("No application launcher started")
    }

    async fn hotkey(&mut self, cmd: &Value) -> Result<()> {
        if self.portal_scoped() {
            self.ensure_portal_keyboard()?;
        }
        if let Some(name) = cmd["name"].as_str() {
            return match name.to_ascii_lowercase().as_str() {
                "spotlight" | "spotlight_window" => self.open_launcher().await,
                "show_desktop" if self.hyprland() => {
                    self.dispatch(
                        "hl.dsp.workspace.toggle_special()",
                        &["togglespecialworkspace"],
                    )
                    .await
                }
                "show_desktop" if self.umbriel() => {
                    run("umbriel", &["msg", "workspace-toggle-show-desktop"]).await?;
                    Ok(())
                }
                "show_desktop" if self.gnome() => self.press("d", &["super".into()]).await,
                "show_desktop" if self.kde() => {
                    if dbus_call_bool("org.kde.KWin", "/KWin", "org.kde.KWin", "showDesktop", true)
                        .await
                        .is_ok()
                    {
                        return Ok(());
                    }
                    self.press("d", &["super".into()]).await
                }
                key @ ("space_left" | "space_right") if self.hyprland() => {
                    let target = if key == "space_left" { "e-1" } else { "e+1" };
                    self.dispatch(
                        &format!("hl.dsp.focus({{workspace=\"{target}\"}})"),
                        &["workspace", target],
                    )
                    .await
                }
                key @ ("space_left" | "space_right") if self.niri() => {
                    let action = if key == "space_left" {
                        "focus-workspace-up"
                    } else {
                        "focus-workspace-down"
                    };
                    run("niri", &["msg", "action", action]).await?;
                    Ok(())
                }
                key @ ("space_left" | "space_right") if self.umbriel() => {
                    let action = if key == "space_left" {
                        "workspace-previous"
                    } else {
                        "workspace-next"
                    };
                    run("umbriel", &["msg", action]).await?;
                    Ok(())
                }
                key @ ("space_left" | "space_right") if self.gnome() => {
                    let arrow = if key == "space_left" { "left" } else { "right" };
                    self.press(arrow, &["super".into(), "alt".into()]).await
                }
                key @ ("space_left" | "space_right") if self.kde() => {
                    let method = if key == "space_left" {
                        "previousDesktop"
                    } else {
                        "nextDesktop"
                    };
                    if dbus_call_unit("org.kde.KWin", "/KWin", "org.kde.KWin", method)
                        .await
                        .is_ok()
                    {
                        return Ok(());
                    }
                    let arrow = if key == "space_left" { "left" } else { "right" };
                    self.press(arrow, &["ctrl".into(), "super".into()]).await
                }
                _ => bail!("Unsupported hotkey: {name}"),
            };
        }
        let keys: Vec<String> = serde_json::from_value(cmd["keys"].clone())?;
        let (key, mods) = keys.split_last().context("Empty hotkey")?;
        self.press(key, mods).await
    }

    async fn drag(&mut self, cmd: &Value, button: &str) -> Result<()> {
        if self.portal_scoped() {
            self.ensure_portal_pointer()?;
        }
        keys::button(button)?;
        if self.x11() {
            for key in ["from", "to"] {
                if let Some(point) = cmd.get(key) {
                    ensure!(
                        point.get("x").is_some() || point.get("y").is_some(),
                        "Invalid drag {key} coordinate"
                    );
                }
            }
            ensure!(
                cmd.get("path").is_none(),
                "Use from/to or held moves for an X11 drag path"
            );
        }
        let start = self.pointer_target(cmd.get("from").unwrap_or(&Value::Null))?;
        let target = cmd.get("to").unwrap_or(cmd);
        let held = target.get("x").is_none() && target.get("y").is_none();
        let end = start.resolve(target, self.monitor.screen, self.x11())?;
        let path = (1..=8)
            .map(|i| {
                let interpolate = |x: u32, y: u32| (x * (8 - i) + y * i + 4) / 8;
                Cursor {
                    x: interpolate(start.x, end.x),
                    y: interpolate(start.y, end.y),
                }
            })
            .collect::<Vec<_>>();
        #[cfg(target_os = "linux")]
        if let Some(desktop) = &self.monitor.x11 {
            let mut previous = start;
            for &next in &path {
                desktop.layout.check_segment(previous, next)?;
                previous = next;
            }
        }
        for &point in &path {
            self.monitor.check_hyprland_pointer(point)?;
        }
        if cmd.get("from").is_some() || self.x11() {
            self.move_to(start).await?;
        } else {
            self.ensure_output_cursor().await?;
        }
        self.button(button, true).await?;
        if held {
            return Ok(());
        }
        // execute() releases on errors, reset() on session cancellation.
        for point in path {
            sleep(Duration::from_millis(15)).await;
            self.move_to(point).await?;
        }
        self.button(button, false).await
    }

    async fn key_edge(&mut self, code: u32, down: bool) -> Result<()> {
        if self.portal_scoped() {
            self.ensure_portal_keyboard()?;
            if self.held_keys.contains(&code) == down {
                return Ok(());
            }
            if down {
                self.held_keys.insert(code);
            }
            self.portal_keyboard()?.key_code(code, down).await?;
            if !down {
                self.held_keys.remove(&code);
            }
            return Ok(());
        }
        if self.held_keys.contains(&code) == down {
            return Ok(());
        }
        let virtual_input = self.use_virtual_input().await;
        if down {
            self.check_launcher_key(code).await?;
        }
        if down && !virtual_input {
            self.held_keys.insert(code);
        } else if !down && self.x11() && self.enigo.is_none() {
            // Device startup failed before the press could be sent.
            self.held_keys.remove(&code);
            return Ok(());
        }
        if virtual_input {
            self.send_device_input(json!({"op":"key","code":code,"down":down}))
                .await?;
            if down {
                self.held_keys.insert(code);
            }
        } else if self.x11() {
            let direction = if down {
                Direction::Press
            } else {
                Direction::Release
            };
            // XKB keycodes start eight above the corresponding evdev codes.
            self.enigo_input(
                if down {
                    X11Action::Keyboard
                } else {
                    X11Action::Release
                },
                move |enigo| {
                    enigo
                        .raw((code + 8) as u16, direction)
                        .map_err(|e| anyhow!("X11 key event failed: {e}"))
                },
            )
            .await?;
        } else {
            self.send_keys([(code, down)]).await?;
        }
        if !down {
            self.held_keys.remove(&code);
        }
        Ok(())
    }

    async fn hold(&mut self, key: &str, down: bool) -> Result<()> {
        let mut err = None;
        let next = if !down && key.is_empty() {
            err = self.release_held_inputs().await.err();
            if let Some(portal) = &mut self.portal
                && let Err(e) = portal.release_all().await
            {
                err.get_or_insert(e);
            }
            Vec::new()
        } else {
            if self.portal_scoped() {
                self.ensure_portal_keyboard()?;
            }
            let Ok((_, code, _)) = keys::modifier(key) else {
                let (code, _) =
                    keys::key(key).with_context(|| format!("Unsupported held key: {key}"))?;
                return self.key_edge(code, down).await;
            };
            let mut next = self.modifiers.clone();
            next.retain(|m| !keys::modifier(m).is_ok_and(|(_, held, _)| held == code));
            if down {
                next.push(key.to_owned());
            }
            next
        };
        if self.requires_virtual_input()
            || (!self.modifiers.is_empty() || !next.is_empty()) && self.use_virtual_input().await
        {
            let mods = keys::mask(&next)?;
            if let Err(e) = self
                .send_device_input(json!({"op":"modifiers","mods":mods}))
                .await
            {
                return Err(err.unwrap_or(e));
            }
        }
        self.modifiers = next;
        err.map_or(Ok(()), Err)
    }

    async fn inspect(&self) -> String {
        let (w, h) = *self.monitor.dimensions.read().unwrap();
        let screen = self.monitor.screen;
        let mut description = format!("display={w}x{h}; stream={}x{}", screen.width, screen.height);
        let (window, class) = match self.monitor.compositor {
            Compositor::Hyprland => (run("hyprctl", &["activewindow", "-j"]).await, "class"),
            Compositor::Niri => (
                run("niri", &["msg", "-j", "focused-window"]).await,
                "app_id",
            ),
            Compositor::Umbriel => (
                run("umbriel", &["focused-window", "--json"]).await,
                "app_id",
            ),
            _ => return description,
        };
        if let Ok(data) = window
            && let Ok(win) = serde_json::from_str::<Value>(&data)
            && win.is_object()
        {
            description.push_str(&format!(
                "; active_class={}; active_title={}",
                win[class], win["title"]
            ));
        }
        description
    }

    async fn action(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let button = cmd["button"].as_str().unwrap_or("left");
        match kind {
            "computer.move" => self.move_to(self.pointer_target(cmd)?).await?,
            "computer.click" => {
                let count = cmd
                    .get("count")
                    .or_else(|| cmd.get("clicks"))
                    .map_or(Some(1), Value::as_u64)
                    .context("Invalid click count")?;
                ensure!((1..=3).contains(&count), "Invalid click count");
                keys::button(button)?;
                if self.portal_scoped() {
                    self.ensure_portal_pointer()?;
                }
                self.dms = None;
                if self.x11() || cmd.get("x").is_some() || cmd.get("y").is_some() {
                    self.move_to(self.pointer_target(cmd)?).await?;
                } else {
                    self.ensure_output_cursor().await?;
                }
                self.start_pointer_modifiers().await?;
                for _ in 0..count {
                    self.button(button, true).await?;
                    self.button(button, false).await?;
                }
                self.release_pending_keys().await?;
            }
            "computer.drag" => self.drag(cmd, button).await?,
            "computer.scroll" => {
                if self.portal_scoped() {
                    self.ensure_portal_pointer()?;
                }
                self.ensure_output_cursor().await?;
                let (dx, dy) = keys::scroll(cmd);
                if self.use_virtual_input().await {
                    // A negative vertical service delta scrolls down, opposite to Wayland.
                    self.send_device_input(json!({"op":"scroll","dx":-dx,"dy":-dy}))
                        .await?;
                } else if self.portal_scoped() {
                    self.start_pointer_modifiers().await?;
                    let scroll_result = self.portal_pointer()?.scroll(dx, dy).await;
                    let release_result = self.release_pending_keys().await;
                    scroll_result?;
                    release_result?;
                } else if self.x11() {
                    // A lone numeric y is the legacy scroll delta, not a position.
                    let vertical = cmd.get("dy").is_some() || cmd.get("delta_y").is_some();
                    let legacy = !vertical
                        && cmd.get("x").is_none()
                        && cmd.get("dx").is_none()
                        && cmd.get("delta_x").is_none()
                        && cmd["y"].is_number();
                    let dy = if vertical || legacy { dy } else { 0 };
                    let target = self.pointer_target(if legacy { &Value::Null } else { cmd })?;
                    self.move_to(target).await?;
                    let expected = self.pointer_position(target)?;
                    self.start_pointer_modifiers().await?;
                    let scroll_result = self
                        .enigo_input(X11Action::Pointer, move |enigo| {
                            ensure!(
                                enigo.location()? == expected,
                                "X11 pointer moved before scroll"
                            );
                            if dy != 0 {
                                enigo
                                    .scroll(-dy, Axis::Vertical)
                                    .map_err(|e| anyhow!("X11 vertical scroll failed: {e}"))?;
                            }
                            if dx != 0 {
                                enigo
                                    .scroll(-dx, Axis::Horizontal)
                                    .map_err(|e| anyhow!("X11 horizontal scroll failed: {e}"))?;
                            }
                            Ok(())
                        })
                        .await;
                    let release_result = self.release_pending_keys().await;
                    scroll_result?;
                    release_result?;
                } else {
                    self.start_pointer_modifiers().await?;
                    self.ydotool(&["mousemove", "-w", "--", &dx.to_string(), &dy.to_string()])
                        .await?;
                    self.release_pending_keys().await?;
                }
            }
            "computer.hold" | "computer.release" => {
                let down = kind == "computer.hold";
                let field = |name: &str| cmd[name].as_str().filter(|s| !s.is_empty());
                if let Some(button) = field("button") {
                    if down && self.x11() {
                        self.move_to(self.pointer_target(cmd)?).await?;
                    } else if down {
                        self.ensure_output_cursor().await?;
                    }
                    self.button(&button.to_ascii_lowercase(), down).await?;
                } else {
                    let key = field("key").or_else(|| field("character")).unwrap_or("");
                    if down && self.x11() && keys::button(&key.to_ascii_lowercase()).is_ok() {
                        self.move_to(self.pointer_target(cmd)?).await?;
                    }
                    self.hold(&key.to_ascii_lowercase(), down).await?;
                }
            }
            "computer.press" => {
                let key = cmd["character"]
                    .as_str()
                    .or_else(|| cmd["key"].as_str())
                    .context("Missing key")?;
                self.press(key, &self.modifiers.clone()).await?;
            }
            "computer.hotkey" => self.hotkey(cmd).await?,
            "computer.text" => {
                self.type_text(cmd["text"].as_str().context("Missing text")?)
                    .await?
            }
            "computer.inspect" => println!("[COMMAND OUTPUT] {}", self.inspect().await),
            _ => bail!("Unsupported command: {kind}"),
        }
        Ok(())
    }

    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        self.check_input()?;
        ensure!(self.capture.borrow().is_some(), "Niri display unavailable");
        // Recover before constructing any payload from the previous modifier state.
        if self.dirty() {
            self.stop_devices().await?;
        }
        let result = async {
            #[cfg(target_os = "linux")]
            if let Some(desktop) = &self.monitor.x11 {
                desktop.check()?;
            }
            self.action(kind, cmd).await
        }
        .await;
        if result.is_err() {
            if self.x11()
                && matches!(
                    kind,
                    "computer.move"
                        | "computer.click"
                        | "computer.scroll"
                        | "computer.drag"
                        | "computer.hold"
                )
            {
                self.pointer_invalid = true;
            }
            self.release_held_inputs()
                .await
                .and(self.release_pending_keys().await)?;
        }
        result
    }

    async fn release_held_inputs(&mut self) -> Result<()> {
        if self.dirty() && self.hyprland_input != HyprlandInput::Ydotool {
            return self.stop_devices().await;
        }
        self.check_input()?;
        let mut result = Ok(());
        for code in self.held_keys.clone() {
            if let Err(e) = self.key_edge(code, false).await {
                self.held_keys.remove(&code);
                result = result.and(Err(e));
            }
        }
        result.and(self.release_buttons().await)
    }

    async fn release_buttons(&mut self) -> Result<()> {
        let mut result = Ok(());
        for button in self.buttons.clone() {
            if !self.buttons.contains(&button) {
                break;
            }
            result = result.and(self.button(&button, false).await);
        }
        result
    }

    pub async fn reset(&mut self) -> Result<()> {
        self.pointer_invalid = false;
        // Cancellation can happen after the process changed focus but before the IPC query.
        if self.focus_uncertain {
            self.capture.send_replace(None);
        }
        let held = self.release_held_inputs().await;
        let keys = self.release_pending_keys().await;
        let portal = if let Some(portal) = &mut self.portal {
            portal.release_all().await
        } else {
            Ok(())
        };
        let stopped = self.stop_devices().await;
        if self.check_input().is_ok() {
            self.modifiers.clear();
        }
        if self.buttons.is_empty() {
            self.hyprland_input = HyprlandInput::Undecided;
        }
        self.dms = None;
        if let Some(enigo) = self.enigo.take() {
            let _ = tokio::task::spawn_blocking(move || drop(enigo)).await;
        }
        if let Some(mut launcher) = self.launcher.take() {
            let _ = launcher.kill().await;
        }
        stopped.and(held).and(keys).and(portal)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod display_tests {
    use super::*;
    use crate::{backend::Backend, input_fixture::*, renderer::Request};
    use std::fs;

    const DP3: &str =
        r#"{"name":"DP-3","logical":{"x":0,"y":0,"width":1080,"height":1920,"transform":"90"}}"#;

    fn expect_switch(desktop: &mut Backend) -> tokio::task::JoinHandle<()> {
        let (renderer, mut requests) = Renderer::channel();
        desktop.renderer = Some(renderer);
        tokio::spawn(async move {
            let Some(Request::Retarget(output, reply)) = requests.recv().await else {
                panic!()
            };
            assert_eq!(output, "DP-3");
            reply.send(Ok(())).unwrap();
            let Some(Request::Reset(reply)) = requests.recv().await else {
                panic!()
            };
            reply.send(Ok(())).unwrap();
        })
    }

    #[test]
    fn niri_switch_moves_capture_clones_and_restarts_input_after_eof() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::niri_switch_moves_capture_clones_and_restarts_input_after_eof",
            "NIRI_SOCKET",
            async {
                wayland_worker()?;
                let opts = niri_action_options()?;
                let mut desktop = Backend::open(&opts).await?;
                let overlay = expect_switch(&mut desktop);
                let capture = desktop.capture.clone();
                let hold = json!({"type":"computer.hold","key":"ctrl"});
                desktop.execute(&hold).await?;
                fs::write("focus", DP3)?;
                image::RgbImage::from_pixel(1280, 720, image::Rgb([220, 20, 20]))
                    .save("screen.jpg")?;
                assert_eq!(capture.jpeg().await?, fs::read("screen.jpg")?);
                fs::write("require-eof", "")?;
                desktop
                    .execute(&json!({"type":"computer.text","text":"@ff next"}))
                    .await?;
                assert!(!capture.has_banner());
                assert!(desktop.modifiers().is_empty());
                assert_eq!(fs::read_to_string("stopped")?, "eof\n");
                assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
                image::RgbImage::from_pixel(405, 720, image::Rgb([20, 20, 220]))
                    .save("portrait.jpg")?;
                let frame = image::load_from_memory(&capture.jpeg().await?)?.into_rgb8();
                assert_eq!(frame.dimensions(), (1280, 720));
                assert!(frame.get_pixel(640, 360)[2] > 200);
                desktop.execute(&json!({"type":"computer.click"})).await?;
                desktop.reset().await?;
                overlay.await?;
                assert_eq!(
                    fs::read_to_string("output")?,
                    "--output DP-2\n--output DP-3\n"
                );
                assert_eq!(
                    wayland_packets()?,
                    [
                        json!({"op":"modifiers","mods":4}),
                        json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"90"}),
                        json!({"op":"button","code":272,"down":true}),
                        json!({"op":"button","code":272,"down":false}),
                    ]
                );
                Ok(())
            },
        )
    }

    #[test]
    fn niri_switch_stops_a_running_worker_without_holds() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::niri_switch_stops_a_running_worker_without_holds",
            "NIRI_SOCKET",
            async {
                wayland_worker()?;
                let opts = niri_action_options()?;
                let motion = json!({"type":"computer.move","x":41,"y":67});
                let action = json!({"type":"computer.text","text":"@ff next"});
                let mut desktop = Backend::open(&opts).await?;
                let overlay = expect_switch(&mut desktop);
                desktop.execute(&motion).await?;
                fs::write("focus", DP3)?;
                desktop.execute(&action).await?;
                assert_eq!(fs::read_to_string("stopped")?, "eof\n");
                assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
                desktop.execute(&json!({"type":"computer.click"})).await?;
                assert_eq!(
                    fs::read_to_string("output")?,
                    "--output DP-2\n--output DP-3\n"
                );
                assert_eq!(
                    wayland_packets()?,
                    [
                        json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                        json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"90"}),
                        json!({"op":"button","code":272,"down":true}),
                        json!({"op":"button","code":272,"down":false}),
                    ]
                );
                desktop.reset().await?;
                overlay.await?;

                fs::write("focus", "null")?;
                let mut desktop = Backend::open(&opts).await?;
                desktop.renderer = Some(Renderer::sandbox(false)?);
                desktop.execute(&motion).await?;
                fs::write("focus", DP3)?;
                fs::write("fail-stop", "")?;
                let error = desktop.execute(&action).await.unwrap_err();
                assert!(
                    error.to_string().contains("Wayland worker exited"),
                    "{error:#}"
                );
                assert_eq!(desktop.capture.current_epoch(), None);
                assert!(desktop.capture.jpeg().await.is_err());
                desktop.reset().await?;
                assert_eq!(desktop.capture.current_epoch(), None);
                Ok(())
            },
        )
    }

    #[test]
    fn hyprland_retries_failed_button_release_before_admission() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::hyprland_retries_failed_button_release_before_admission",
            "HYPRLAND_INSTANCE_SIGNATURE",
            async {
                let mut desktop = Backend::open(&linux_options()).await?;
                assert_eq!(desktop.capture.current_epoch(), Some(0));
                desktop.execute(&json!({"type":"computer.drag"})).await?;
                fs::write("fail-up", "")?;
                assert!(desktop.reset().await.is_err());
                assert!(desktop.restore_display().await.is_err());
                fs::remove_file("fail-up")?;
                desktop.restore_display().await?;
                desktop
                    .execute(&json!({"type":"computer.move","x":41,"y":67}))
                    .await?;
                desktop.reset().await?;
                assert!(fs::read_to_string("calls")?.ends_with(concat!(
                    "ydotool click 0x40\n",
                    "ydotool click 0x80\n",
                    "ydotool click 0x80\n",
                    "ydotool click 0x80\n",
                    "hyprctl dispatch hl.dsp.cursor.move({x=82,y=134})\n",
                    "hyprctl dispatch movecursor 82 134\n",
                )));
                Ok(())
            },
        )
    }

    #[test]
    fn reconnect_preserves_the_pin_and_recovers_removed_outputs() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::reconnect_preserves_the_pin_and_recovers_removed_outputs",
            "NIRI_SOCKET",
            async {
                let (mut linux, capture) =
                    Linux::new(Monitor::detect(Compositor::Niri).await?, None, false);
                let other = json!({"name":"DP-3","logical":{"x":0,"y":0,"width":1080,"height":1920,"transform":"90"}});
                fs::write("focus", other.to_string())?;
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-2"));
                assert_eq!(capture.current_epoch(), Some(1));

                let changed = json!({"name":"DP-2","logical":{"x":100,"y":0,"width":800,"height":600,"transform":"180"}});
                fs::write("outputs", json!({"DP-2":changed, "DP-3":other}).to_string())?;
                let (renderer, mut requests) = Renderer::channel();
                let mut renderer = Some(renderer);
                tokio::select! {
                    result = linux.restore_display(&mut renderer) => panic!("Unexpected restore: {result:?}"),
                    Some(Request::Retarget(name, _)) = requests.recv() => assert_eq!(name, "DP-2"),
                }
                assert_eq!(capture.current_epoch(), None);
                drop(requests);
                assert!(renderer.as_ref().unwrap().is_closed());
                // The fixture has no compositor. A dead overlay must prevent admission.
                fs::remove_file("fixture")?;
                assert!(linux.restore_display(&mut renderer).await.is_err());
                assert_eq!(capture.current_epoch(), None);
                let (replacement, mut requests) = Renderer::channel();
                let mut renderer = Some(replacement);
                let retry = async {
                    let Some(Request::Retarget(name, reply)) = requests.recv().await else {
                        panic!()
                    };
                    assert_eq!(name, "DP-2");
                    reply.send(Ok(())).unwrap();
                    Ok::<_, anyhow::Error>(())
                };
                tokio::try_join!(linux.restore_display(&mut renderer), retry)?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-2"));
                assert_eq!(linux.monitor.logical_rect, Some((100, 0, 800, 600)));
                assert_eq!(capture.current_epoch(), Some(2));

                fs::write("outputs", json!({"DP-3":other}).to_string())?;
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-3"));
                assert_eq!(capture.current_epoch(), Some(3));
                fs::write("focus", changed.to_string())?;
                fs::write("outputs", json!({"DP-2":changed}).to_string())?;
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-2"));
                assert_eq!(linux.monitor.screen.width, 1280);
                assert_eq!(capture.current_epoch(), Some(4));
                fs::write(
                    "outputs",
                    json!({"DP-2":{"name":"DP-2","logical":null}, "DP-3":other}).to_string(),
                )?;
                fs::write("focus", other.to_string())?;
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-3"));
                assert_eq!(capture.current_epoch(), Some(5));

                fs::write("outputs", json!({"DP-2":changed, "DP-3":other}).to_string())?;
                linux.prepare_action().await?;
                fs::write("focus", changed.to_string())?;
                linux.reset().await?;
                assert_eq!(capture.current_epoch(), None);
                linux.restore_display(&mut None).await?;
                assert_eq!(capture.niri_output()?.as_deref(), Some("DP-2"));
                Ok(())
            },
        )
    }

    #[test]
    fn portal_view_only_blocks_all_input_and_unscoped_helpers() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::portal_view_only_blocks_all_input_and_unscoped_helpers",
            "FREEFALL_PORTAL_TEST",
            async {
                use std::{io::ErrorKind, os::unix::net::UnixListener, path::Path};

                // zbus falls back to $XDG_RUNTIME_DIR/bus when DBUS_SESSION_BUS_ADDRESS is unset.
                let bus = UnixListener::bind("bus")?;
                bus.set_nonblocking(true)?;

                for compositor in [Compositor::GnomeWayland, Compositor::KdeWayland] {
                    let (mut linux, _) = Linux::new(Monitor::default_for(compositor), None, false);
                    assert_eq!(linux.input_backend(), InputBackend::Unavailable);

                    let ydotool_err = linux.ydotool(&["click", "0x40"]).await.unwrap_err();
                    assert!(
                        ydotool_err
                            .to_string()
                            .contains("Global ydotool input is disabled for portal sessions"),
                        "{ydotool_err:#}"
                    );

                    for (kind, cmd) in [
                        ("computer.move", json!({"x": 100, "y": 200})),
                        ("computer.click", json!({"x": 100, "y": 200})),
                        ("computer.click", json!({})),
                        (
                            "computer.drag",
                            json!({"from": {"x": 10, "y": 10}, "to": {"x": 50, "y": 50}}),
                        ),
                        ("computer.scroll", json!({"delta_y": -120})),
                        ("computer.scroll", json!({"delta_x": 0, "delta_y": 0})),
                        ("computer.hold", json!({"button": "left"})),
                        ("computer.release", json!({"button": "left"})),
                        ("computer.hold", json!({"key": "ctrl"})),
                        ("computer.hold", json!({"key": "a"})),
                        ("computer.release", json!({"key": "ctrl"})),
                        ("computer.release", json!({"key": "a"})),
                        ("computer.press", json!({"key": "return"})),
                        ("computer.press", json!({"key": "a"})),
                        ("computer.hotkey", json!({"keys": ["ctrl", "c"]})),
                        ("computer.hotkey", json!({"name": "spotlight"})),
                        ("computer.hotkey", json!({"name": "spotlight_window"})),
                        ("computer.hotkey", json!({"name": "show_desktop"})),
                        ("computer.hotkey", json!({"name": "space_left"})),
                        ("computer.hotkey", json!({"name": "space_right"})),
                        ("computer.text", json!({"text": "hello"})),
                        ("computer.text", json!({"text": ""})),
                    ] {
                        let err = linux.execute(kind, &cmd).await.unwrap_err();
                        assert!(
                            err.to_string().contains("view-only"),
                            "{compositor:?} {kind} {cmd}: {err:#}"
                        );
                    }

                    // Release-all, inspect, and reset remain clean no-ops in view-only mode.
                    linux.execute("computer.release", &json!({})).await?;
                    linux.execute("computer.inspect", &json!({})).await?;
                    linux.reset().await?;

                    assert!(linux.modifiers.is_empty());
                    assert!(linux.buttons.is_empty());
                    assert!(linux.held_keys.is_empty());
                    assert!(linux.pending_keys.is_empty());
                }

                assert!(
                    !Path::new("calls").exists(),
                    "unexpected helper calls: {:?}",
                    fs::read_to_string("calls")
                );
                assert_eq!(bus.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
                Ok(())
            },
        )
    }

    #[test]
    fn portal_partial_grants_scope_pointer_and_keyboard_independently() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::portal_partial_grants_scope_pointer_and_keyboard_independently",
            "FREEFALL_PORTAL_TEST",
            async {
                use super::super::portal::FakePortalEvent;
                use std::{io::ErrorKind, os::unix::net::UnixListener, path::Path};

                let bus = UnixListener::bind("bus")?;
                bus.set_nonblocking(true)?;

                for compositor in [Compositor::GnomeWayland, Compositor::KdeWayland] {
                    // Pointer-only grant: pointer actions work via portal, keyboard/hotkeys fail.
                    let events = Arc::new(Mutex::new(Vec::new()));
                    let portal = PortalInput::fake(
                        PortalGrants {
                            pointer: true,
                            keyboard: false,
                        },
                        events.clone(),
                    );
                    let (mut linux, _) =
                        Linux::new(Monitor::default_for(compositor), Some(portal), false);
                    assert_eq!(linux.input_backend(), InputBackend::Portal);

                    linux
                        .execute("computer.move", &json!({"x": 120, "y": 240}))
                        .await?;
                    linux.execute("computer.click", &json!({})).await?;
                    linux
                        .execute("computer.scroll", &json!({"delta_y": -120}))
                        .await?;
                    linux
                        .execute("computer.hold", &json!({"button": "left"}))
                        .await?;

                    // Denied keyboard command fails AND releases the held mouse button via portal.
                    let err = linux
                        .execute("computer.text", &json!({"text": "blocked"}))
                        .await
                        .unwrap_err();
                    assert!(err.to_string().contains("keyboard"), "{err:#}");
                    assert!(linux.buttons.is_empty());

                    for (kind, cmd) in [
                        ("computer.press", json!({"key": "return"})),
                        ("computer.hotkey", json!({"keys": ["ctrl", "l"]})),
                        ("computer.hotkey", json!({"name": "spotlight"})),
                        ("computer.hotkey", json!({"name": "show_desktop"})),
                        ("computer.hotkey", json!({"name": "space_left"})),
                        ("computer.hotkey", json!({"name": "space_right"})),
                        ("computer.hold", json!({"key": "ctrl"})),
                        ("computer.hold", json!({"key": "a"})),
                        ("computer.release", json!({"key": "ctrl"})),
                        ("computer.release", json!({"key": "a"})),
                    ] {
                        let err = linux.execute(kind, &cmd).await.unwrap_err();
                        assert!(
                            err.to_string().contains("keyboard"),
                            "{compositor:?} pointer-only {kind}: {err:#}"
                        );
                    }
                    assert!(linux.modifiers.is_empty());
                    assert!(linux.held_keys.is_empty());
                    linux.execute("computer.release", &json!({})).await?;
                    linux.reset().await?;

                    let recorded = events.lock().unwrap().clone();
                    assert!(
                        recorded.iter().all(|ev| matches!(
                            ev,
                            FakePortalEvent::Move { .. }
                                | FakePortalEvent::Button { .. }
                                | FakePortalEvent::Scroll { .. }
                                | FakePortalEvent::ReleaseAll
                        )),
                        "unexpected non-pointer event: {recorded:?}"
                    );
                    assert!(recorded.contains(&FakePortalEvent::Move { x: 120, y: 240 }));
                    assert!(recorded.contains(&FakePortalEvent::Button {
                        code: 272,
                        down: true,
                    }));
                    assert!(recorded.contains(&FakePortalEvent::Button {
                        code: 272,
                        down: false,
                    }));
                    assert_eq!(bus.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

                    // Keyboard-only grant: keyboard actions work via portal, pointer actions fail
                    // before sending any held pointer modifiers.
                    let events = Arc::new(Mutex::new(Vec::new()));
                    let portal = PortalInput::fake(
                        PortalGrants {
                            pointer: false,
                            keyboard: true,
                        },
                        events.clone(),
                    );
                    let (mut linux, _) =
                        Linux::new(Monitor::default_for(compositor), Some(portal), false);
                    assert_eq!(linux.input_backend(), InputBackend::Portal);

                    linux
                        .execute("computer.text", &json!({"text": "hi"}))
                        .await?;
                    linux
                        .execute("computer.hotkey", &json!({"keys": ["ctrl", "c"]}))
                        .await?;
                    linux
                        .execute("computer.hold", &json!({"key": "ctrl"}))
                        .await?;
                    assert_eq!(linux.modifiers, ["ctrl"]);

                    let before_denied_pointer = events.lock().unwrap().len();
                    for (kind, cmd) in [
                        ("computer.move", json!({"x": 50, "y": 60})),
                        ("computer.click", json!({})),
                        ("computer.click", json!({"x": 50, "y": 60})),
                        (
                            "computer.drag",
                            json!({"from": {"x": 10, "y": 10}, "to": {"x": 20, "y": 20}}),
                        ),
                        ("computer.scroll", json!({"delta_y": -120})),
                        ("computer.hold", json!({"button": "left"})),
                        ("computer.release", json!({"button": "left"})),
                    ] {
                        let err = linux.execute(kind, &cmd).await.unwrap_err();
                        assert!(
                            err.to_string().contains("pointer"),
                            "{compositor:?} keyboard-only {kind}: {err:#}"
                        );
                    }
                    // No spurious Ctrl press/release should have been emitted for denied pointer ops.
                    assert_eq!(events.lock().unwrap().len(), before_denied_pointer);
                    assert!(linux.buttons.is_empty());

                    // Holding a regular key then hitting a denied pointer op cleanly releases the key.
                    linux.execute("computer.hold", &json!({"key": "a"})).await?;
                    assert!(
                        linux
                            .execute("computer.move", &json!({"x": 10, "y": 10}))
                            .await
                            .is_err()
                    );
                    assert!(linux.held_keys.is_empty());
                    linux.reset().await?;

                    let recorded = events.lock().unwrap().clone();
                    assert!(
                        recorded.iter().all(|ev| matches!(
                            ev,
                            FakePortalEvent::KeyCode { .. }
                                | FakePortalEvent::PressChord { .. }
                                | FakePortalEvent::TypeText(_)
                                | FakePortalEvent::ReleaseAll
                        )),
                        "unexpected non-keyboard event: {recorded:?}"
                    );
                    assert!(recorded.contains(&FakePortalEvent::TypeText("hi".into())));
                    assert!(recorded.contains(&FakePortalEvent::KeyCode {
                        code: 30,
                        down: false,
                    }));
                }

                assert!(
                    !Path::new("calls").exists(),
                    "unexpected helper calls: {:?}",
                    fs::read_to_string("calls")
                );
                Ok(())
            },
        )
    }

    #[test]
    fn generic_wayland_without_portal_preserves_ydotool_and_wtype() -> Result<()> {
        isolated_on(
            "backend::linux::display_tests::generic_wayland_without_portal_preserves_ydotool_and_wtype",
            "FREEFALL_GENERIC_WAYLAND_TEST",
            async {
                let (mut linux, _) = Linux::new(
                    Monitor::default_for(Compositor::GenericWayland),
                    None,
                    false,
                );
                assert_eq!(linux.input_backend(), InputBackend::GenericWaylandYdotool);
                linux
                    .execute("computer.move", &json!({"x": 40, "y": 60}))
                    .await?;
                linux.execute("computer.click", &json!({})).await?;
                linux
                    .execute("computer.text", &json!({"text": "generic"}))
                    .await?;
                linux.reset().await?;
                assert_eq!(
                    fs::read_to_string("calls")?,
                    concat!(
                        "ydotool mousemove --absolute -x 40 -y 60\n",
                        "ydotool click 0x40\n",
                        "ydotool click 0x80\n",
                        "wtype -s 45 -- generic\n",
                    )
                );
                Ok(())
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hyprctl_dispatch_succeeds_only_on_ok() {
        assert!(hyprctl_dispatch_succeeded("ok"));
        assert!(hyprctl_dispatch_succeeded("OK"));
        assert!(hyprctl_dispatch_succeeded("ok\n"));
        assert!(!hyprctl_dispatch_succeeded(""));
        assert!(!hyprctl_dispatch_succeeded("Invalid dispatcher"));
        assert!(!hyprctl_dispatch_succeeded(
            "warning: Bad special workspace"
        ));
        assert!(!hyprctl_dispatch_succeeded(
            "current config provider doesn't support dispatch"
        ));
        assert!(!hyprctl_dispatch_succeeded(
            "eval is only supported with the lua config manager"
        ));
    }

    #[test]
    fn input_backend_selection_prioritizes_native_compositors() {
        for available in [true, false] {
            assert_eq!(
                select_input_backend(Compositor::Niri, available, available, available),
                InputBackend::Niri
            );
        }
        assert_eq!(
            select_input_backend(Compositor::Sway, false, true, true),
            InputBackend::Sway
        );
        assert_eq!(
            select_input_backend(Compositor::Sway, false, false, false),
            InputBackend::Sway
        );
        assert_eq!(
            select_input_backend(Compositor::Hyprland, false, true, true),
            InputBackend::Hyprland
        );
        for available in [true, false] {
            assert_eq!(
                select_input_backend(Compositor::Umbriel, available, available, available),
                InputBackend::Umbriel
            );
        }
        assert_eq!(
            select_input_backend(Compositor::X11, false, false, false),
            InputBackend::X11Enigo
        );
        assert_eq!(
            select_input_backend(Compositor::GnomeWayland, true, false, false),
            InputBackend::Portal
        );
        assert_eq!(
            select_input_backend(Compositor::KdeWayland, true, false, false),
            InputBackend::Portal
        );
        assert_eq!(
            select_input_backend(Compositor::GnomeWayland, false, true, true),
            InputBackend::Unavailable
        );
        assert_eq!(
            select_input_backend(Compositor::KdeWayland, false, true, true),
            InputBackend::Unavailable
        );
        assert_eq!(
            select_input_backend(Compositor::KdeWayland, false, false, false),
            InputBackend::Unavailable
        );
        assert_eq!(
            select_input_backend(Compositor::GenericWayland, true, false, false),
            InputBackend::Portal
        );
        assert_eq!(
            select_input_backend(Compositor::GenericWayland, false, true, true),
            InputBackend::GenericWaylandYdotool
        );
        assert_eq!(
            select_input_backend(Compositor::GenericWayland, false, true, false),
            InputBackend::Unavailable
        );
        assert_eq!(
            select_input_backend(Compositor::GenericWayland, false, false, true),
            InputBackend::Unavailable
        );
        assert_eq!(
            select_input_backend(Compositor::None, true, true, true),
            InputBackend::Unavailable
        );
    }

    #[tokio::test]
    async fn wayland_devices_refuse_global_ydotool_and_x11_init_is_lazy() -> Result<()> {
        for compositor in [Compositor::Sway, Compositor::Niri, Compositor::Umbriel] {
            let (linux, _) = Linux::new(Monitor::default_for(compositor), None, false);
            let err = linux.ydotool(&["--help"]).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Global input is disabled for {compositor:?}")
            );
        }

        let (none, _) = Linux::new(Monitor::default_for(Compositor::None), None, false);
        let err = none.ydotool(&["click", "0x40"]).await.unwrap_err();
        assert!(
            err.to_string().contains("No display server detected"),
            "{err:#}"
        );

        let (mut x11, _) = Linux::new(Monitor::default_for(Compositor::X11), None, false);
        assert_eq!(x11.input_backend(), InputBackend::X11Enigo);
        assert!(x11.enigo.is_none());
        x11.execute("computer.hold", &json!({"key": "ctrl"}))
            .await?;
        assert_eq!(x11.modifiers, ["ctrl"]);
        assert!(x11.enigo.is_none());
        x11.reset().await?;
        assert!(x11.modifiers.is_empty());
        assert!(x11.buttons.is_empty());
        assert!(x11.pending_enigo_keys.is_empty());
        Ok(())
    }
}
