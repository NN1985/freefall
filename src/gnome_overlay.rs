//! GNOME Shell D-Bus click-through overlay client and extension installer.
//!
//! GNOME Mutter does not implement `zwlr_layer_shell_v1`. When the optional
//! `freefall-overlay@freefall.local` GNOME Shell extension is enabled, this
//! module renders `Ink` via `tiny-skia` to a private PNG in `$XDG_RUNTIME_DIR`
//! and asks the extension to composite it onto a non-reactive `St.DrawingArea`
//! in `Main.uiGroup`.
use std::{env, path::PathBuf};
#[cfg(any(target_os = "linux", test))]
use std::{fs, path::Path};

use anyhow::{Context as _, Result};

#[cfg(target_os = "linux")]
use anyhow::{anyhow, ensure};
#[cfg(target_os = "linux")]
use ashpd::zbus::Connection;
#[cfg(target_os = "linux")]
use image::{ColorType, ImageEncoder, codecs::png::PngEncoder};
#[cfg(target_os = "linux")]
use std::{os::unix::fs::OpenOptionsExt, time::Duration};
#[cfg(target_os = "linux")]
use tiny_skia::Pixmap;
#[cfg(target_os = "linux")]
use tokio::{sync::mpsc, time::timeout};

#[cfg(target_os = "linux")]
use crate::{ink::Ink, protocol::Screen, renderer::Request};

pub const EXTENSION_UUID: &str = "freefall-overlay@freefall.local";
#[cfg(target_os = "linux")]
const DBUS_DEST: &str = "org.gnome.Shell";
#[cfg(target_os = "linux")]
const DBUS_PATH: &str = "/org/freefall/Overlay";
#[cfg(target_os = "linux")]
const DBUS_IFACE: &str = "org.freefall.Overlay";

#[cfg(any(target_os = "linux", test))]
const EXTENSION_METADATA: &str = include_str!("../contrib/gnome-extension/metadata.json");
#[cfg(any(target_os = "linux", test))]
const EXTENSION_JS: &str = include_str!("../contrib/gnome-extension/extension.js");

#[cfg(target_os = "linux")]
pub async fn extension_version() -> Result<u32> {
    timeout(Duration::from_millis(1500), async {
        let conn = Connection::session()
            .await
            .map_err(|e| anyhow!("D-Bus session unavailable: {e}"))?;
        let reply = conn
            .call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Version", &())
            .await
            .map_err(|e| anyhow!("GNOME overlay extension not active ({e})"))?;
        let version: u32 = reply
            .body()
            .deserialize()
            .map_err(|e| anyhow!("Invalid extension Version reply: {e}"))?;
        Ok(version)
    })
    .await
    .context("GNOME overlay extension probe timed out")?
}

fn extension_base_dir() -> Result<PathBuf> {
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("Could not determine XDG_DATA_HOME or HOME")?;
    Ok(data.join("gnome-shell/extensions"))
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn install_extension_into(extensions_dir: &Path) -> Result<PathBuf> {
    let target = extensions_dir.join(EXTENSION_UUID);
    fs::create_dir_all(&target).with_context(|| format!("Creating {}", target.display()))?;
    fs::write(target.join("metadata.json"), EXTENSION_METADATA)?;
    fs::write(target.join("extension.js"), EXTENSION_JS)?;
    Ok(target)
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
enum ExtensionState {
    Undiscovered,
    Inactive,
    Active,
    Failed(String),
    OutOfDate,
}

#[cfg(target_os = "linux")]
async fn extension_state(proxy: &ashpd::zbus::Proxy<'_>) -> Result<ExtensionState> {
    use ashpd::zbus::OwnedVariant;
    use std::collections::HashMap;

    let info: HashMap<String, OwnedVariant> =
        proxy.call("GetExtensionInfo", &(EXTENSION_UUID,)).await?;
    // org.gnome.Shell.Extensions encodes the state as a double and returns
    // an empty dictionary for an extension it hasn't discovered.
    Ok(match info.get("state").map(f64::try_from).transpose()? {
        None | Some(99.0) => ExtensionState::Undiscovered,
        Some(1.0) => ExtensionState::Active,
        Some(3.0) => ExtensionState::Failed(
            info.get("error")
                .and_then(|v| <&str>::try_from(v).ok())
                .unwrap_or_default()
                .to_owned(),
        ),
        Some(4.0) => ExtensionState::OutOfDate,
        _ => ExtensionState::Inactive,
    })
}

#[cfg(target_os = "linux")]
fn activation_message(
    shell: &str,
    state: ExtensionState,
    user_extensions: bool,
    was_active: bool,
) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Metadata {
        #[serde(rename = "shell-version")]
        versions: Vec<String>,
    }
    let Metadata { versions } = serde_json::from_str(EXTENSION_METADATA)?;
    let major = shell.split('.').next().unwrap_or_default();

    Ok(match state {
        ExtensionState::Active if was_active =>
            "The overlay was already active. Log out and back in to load any updated code.".into(),
        ExtensionState::Active => "The overlay is active. Try it with `freefall --demo`.".into(),
        ExtensionState::Failed(error) => format!(
            "GNOME Shell failed to load the overlay. {error}\nRun `gnome-extensions info {EXTENSION_UUID}` for details."
        ),
        _ if !versions.iter().any(|v| v == major) => format!(
            "The overlay is inactive. This extension does not support GNOME Shell {shell}.\nSupported Shell versions are {}. Install a compatible Freefall release.",
            versions.join(", ")
        ),
        ExtensionState::OutOfDate => format!(
            "GNOME Shell {shell} still marks the overlay as incompatible. The installed files support this version.\nLog out and back in so GNOME Shell reads the new metadata."
        ),
        _ if !user_extensions =>
            "GNOME Shell has user extensions turned off. Turn them on in Extensions, then run `freefall --install-gnome-extension` again.".into(),
        ExtensionState::Undiscovered => format!(
            "GNOME Shell {shell} has not discovered the overlay yet.\nLog out and back in, then run `gnome-extensions enable {EXTENSION_UUID}`."
        ),
        ExtensionState::Inactive => format!(
            "The overlay is not active. Check `gnome-extensions info {EXTENSION_UUID}` for details."
        ),
    })
}

#[cfg(target_os = "linux")]
async fn enable_extension() -> Result<String> {
    let conn = Connection::session().await?;
    let service = "org.gnome.Shell.Extensions";
    let proxy =
        ashpd::zbus::Proxy::new(&conn, service, "/org/gnome/Shell/Extensions", service).await?;
    let shell: String = proxy.get_property("ShellVersion").await?;
    let user_extensions: bool = proxy.get_property("UserExtensionsEnabled").await?;
    let mut state = extension_state(&proxy).await?;
    let was_active = state == ExtensionState::Active;
    let enabled: bool = proxy.call("EnableExtension", &(EXTENSION_UUID,)).await?;

    // EnableExtension acknowledges the preference change before loading finishes.
    if enabled && user_extensions && !was_active {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            state = extension_state(&proxy).await?;
            if state != ExtensionState::Inactive {
                break;
            }
        }
    }
    activation_message(&shell, state, user_extensions, was_active)
}

#[cfg(target_os = "linux")]
pub async fn install_extension() -> Result<()> {
    let target = install_extension_into(&extension_base_dir()?)?;
    println!("Installed GNOME Shell extension to {}", target.display());
    match timeout(Duration::from_secs(5), enable_extension()).await {
        Ok(Ok(message)) => println!("{message}"),
        Ok(Err(err)) => eprintln!(
            "Could not confirm activation with GNOME Shell ({err}).\nRun `gnome-extensions enable {EXTENSION_UUID}` in your GNOME session."
        ),
        Err(_) => eprintln!(
            "GNOME Shell did not respond in time. Check `gnome-extensions info {EXTENSION_UUID}`."
        ),
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn install_extension() -> Result<()> {
    let _ = extension_base_dir;
    anyhow::bail!("--install-gnome-extension is only supported on Linux")
}

#[cfg(any(target_os = "linux", test))]
fn premul_rgba_to_straight_rgba(premul: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(premul.len());
    for px in premul.as_chunks::<4>().0 {
        let a = px[3];
        if a == 0 {
            rgba.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            rgba.extend_from_slice(px);
        } else {
            let unpremul =
                |c: u8| ((u16::from(c) * 255 + u16::from(a) / 2) / u16::from(a)).min(255) as u8;
            rgba.extend_from_slice(&[unpremul(px[0]), unpremul(px[1]), unpremul(px[2]), a]);
        }
    }
    rgba
}

#[cfg(target_os = "linux")]
pub struct GnomeOverlay {
    conn: Connection,
    ink: Ink,
    visible: bool,
    width: u32,
    height: u32,
    png_path: PathBuf,
    tmp_path: PathBuf,
}

#[cfg(target_os = "linux")]
impl GnomeOverlay {
    pub async fn open(screen: Screen, rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        let conn = Connection::session()
            .await
            .map_err(|e| anyhow!("D-Bus session unavailable: {e}"))?;
        let reply = timeout(
            Duration::from_millis(1500),
            conn.call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Version", &()),
        )
        .await
        .context("GNOME overlay extension timed out")?
        .map_err(|e| {
            anyhow!(
                "GNOME overlay extension not active ({e}). Run `freefall --install-gnome-extension` for click-through ink on GNOME Wayland"
            )
        })?;
        let version: u32 = reply
            .body()
            .deserialize()
            .map_err(|e| anyhow!("Invalid extension Version reply: {e}"))?;
        ensure!(version >= 1, "Unsupported GNOME overlay extension version");

        let (x, y, w, h) = rect.unwrap_or((0, 0, 0, 0));
        conn.call_method(
            Some(DBUS_DEST),
            DBUS_PATH,
            Some(DBUS_IFACE),
            "SetMonitor",
            &(x, y, w as i32, h as i32),
        )
        .await
        .map_err(|e| anyhow!("GNOME overlay SetMonitor failed: {e}"))?;

        let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(env::temp_dir);
        let pid = std::process::id();
        let png_path = runtime_dir.join(format!("freefall-overlay-{pid}.png"));
        let tmp_path = runtime_dir.join(format!("freefall-overlay-{pid}.tmp.png"));

        let (render_w, render_h) = if w > 0 && h > 0 {
            (w, h)
        } else {
            (screen.width, screen.height)
        };
        let overlay = Self {
            conn,
            ink: Ink::new(screen.width, screen.height),
            visible: true,
            width: render_w.clamp(1, 8192),
            height: render_h.clamp(1, 8192),
            png_path,
            tmp_path,
        };
        overlay.clear_remote().await?;
        Ok(overlay)
    }

    async fn clear_remote(&self) -> Result<()> {
        let _ = fs::remove_file(&self.png_path);
        let _ = fs::remove_file(&self.tmp_path);
        self.conn
            .call_method(Some(DBUS_DEST), DBUS_PATH, Some(DBUS_IFACE), "Clear", &())
            .await
            .map_err(|e| anyhow!("GNOME overlay Clear failed: {e}"))?;
        Ok(())
    }

    async fn redraw(&self) -> Result<()> {
        if self.ink.is_empty() {
            return self.clear_remote().await;
        }
        let mut pixmap =
            Pixmap::new(self.width, self.height).context("Failed to allocate overlay buffer")?;
        self.ink
            .paint(&mut pixmap, self.width as i32, self.height as i32)?;
        let rgba = premul_rgba_to_straight_rgba(pixmap.data());
        {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&self.tmp_path)?;
            PngEncoder::new(&mut file).write_image(
                &rgba,
                self.width,
                self.height,
                ColorType::Rgba8.into(),
            )?;
        }
        fs::rename(&self.tmp_path, &self.png_path)?;
        let path_str = self
            .png_path
            .to_str()
            .context("Overlay PNG path is not valid UTF-8")?;
        self.conn
            .call_method(
                Some(DBUS_DEST),
                DBUS_PATH,
                Some(DBUS_IFACE),
                "SetPng",
                &(path_str,),
            )
            .await
            .map_err(|e| anyhow!("GNOME overlay SetPng failed: {e}"))?;
        Ok(())
    }

    pub(crate) async fn run(mut self, mut requests: mpsc::Receiver<Request>) -> Result<()> {
        while let Some(request) = requests.recv().await {
            match request {
                Request::Apply(cmd, reply) => {
                    let res = match self.ink.apply(&cmd) {
                        Ok(cleared) if self.visible => self
                            .redraw()
                            .await
                            .map(|()| crate::renderer::Applied { cleared, step: 0 }),
                        Ok(cleared) => Ok(crate::renderer::Applied { cleared, step: 0 }),
                        Err(e) => Err(e),
                    };
                    let _ = reply.send(res);
                }
                Request::Status(text, tone, reply) => {
                    self.ink.set_status(text, tone.tone());
                    let res = if self.visible {
                        self.redraw().await
                    } else {
                        Ok(())
                    };
                    let _ = reply.send(res);
                }
                Request::Visible(next, reply) => {
                    let res = if self.visible == next {
                        Ok(())
                    } else if next {
                        self.redraw().await
                    } else {
                        self.clear_remote().await
                    };
                    if res.is_ok() {
                        self.visible = next;
                    }
                    let _ = reply.send(res);
                }
                Request::Typewriter(_, reply) => {
                    let _ = reply.send(Err(anyhow!(
                        "Typewriter animation requires a Wayland layer-shell overlay"
                    )));
                }
                Request::Retarget(_, reply) => {
                    let _ = reply.send(Err(anyhow!("Cannot move a GNOME overlay to Niri")));
                }
                Request::Reset(reply) => {
                    self.ink.reset();
                    self.visible = true;
                    let _ = reply.send(self.clear_remote().await);
                }
                Request::Frame(reply) => {
                    let _ = reply.send(Err(anyhow!("Use PipeWire portal for GNOME capture")));
                }
                Request::RawFrame(reply) => {
                    let _ = reply.send(Err(anyhow!("Use PipeWire portal for GNOME capture")));
                }
            }
        }
        let _ = self.clear_remote().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_extension_installer_writes_valid_metadata_and_esm_script() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let installed = install_extension_into(dir.path())?;
        assert_eq!(installed, dir.path().join(EXTENSION_UUID));

        let meta_raw = fs::read_to_string(installed.join("metadata.json"))?;
        let meta: serde_json::Value = serde_json::from_str(&meta_raw)?;
        assert_eq!(meta["uuid"], EXTENSION_UUID);
        let versions = meta["shell-version"].as_array().context("shell-version")?;
        assert!(versions.iter().any(|v| v == "46"));
        assert!(versions.iter().any(|v| v == "48"));
        assert!(versions.iter().any(|v| v == "51"));

        let js = fs::read_to_string(installed.join("extension.js"))?;
        assert!(js.contains("import Cairo from 'cairo'"));
        assert!(js.contains("import Meta from 'gi://Meta'"));
        assert!(js.contains("reactive: false"));
        assert!(js.contains("org.freefall.Overlay"));
        assert!(js.contains("cr.$dispose()"));
        assert!(js.contains("freefall-bar"));
        assert!(js.contains("Meta.WindowClientType.WAYLAND"));
        assert!(js.contains("Meta.WindowType.NORMAL"));
        assert!(js.contains("is_override_redirect()"));
        assert!(js.contains("win.unmake_above()"));
        assert!(js.contains("win.unstick()"));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installer_distinguishes_discovery_from_shell_version_mismatches() -> Result<()> {
        use ExtensionState::*;
        let fresh = activation_message("51.2", Undiscovered, true, false)?;
        assert!(fresh.contains("not discovered"));
        assert!(fresh.contains(&format!("gnome-extensions enable {EXTENSION_UUID}")));

        let stale = activation_message("51.2", OutOfDate, true, false)?;
        assert!(stale.contains("new metadata"));
        for state in [Undiscovered, OutOfDate] {
            let unsupported = activation_message("44.1", state, true, false)?;
            assert!(unsupported.contains("GNOME Shell 44.1"));
            assert!(unsupported.contains("45, 46"));
            assert!(!unsupported.contains("Log out"));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installer_reports_live_state_instead_of_the_enable_preference() -> Result<()> {
        use ExtensionState::*;
        assert!(activation_message("51", Inactive, false, false)?.contains("turned off"));
        assert!(activation_message("51", Inactive, true, false)?.contains("not active"));
        assert!(activation_message("51", Active, true, false)?.contains("is active"));
        assert!(activation_message("51", Active, true, true)?.contains("already active"));
        let error = Failed("TypeError in enable()".into());
        assert!(activation_message("51", error, true, false)?.contains("TypeError in enable()"));
        Ok(())
    }

    #[test]
    fn premultiplied_rgba_unpremultiplies_to_straight_rgba() {
        // Transparent, opaque (R=30, G=20, B=10, A=255), half-alpha cyan (R=0, G=128, B=128, A=128)
        let premul = [0, 0, 0, 0, 30, 20, 10, 255, 0, 128, 128, 128];
        let rgba = premul_rgba_to_straight_rgba(&premul);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 0]);
        assert_eq!(&rgba[4..8], &[30, 20, 10, 255]);
        assert_eq!(&rgba[8..12], &[0, 255, 255, 128]);
    }
}
