//! Feed test commands into the production backend on a private Sway display.
use std::{env, process::Command};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use freefall::{Tone, backend::Backend, options::Options};
use serde_json::{Value, json};
use tokio::io::{self, AsyncBufReadExt, BufReader};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    ensure!(
        env::var("WLR_BACKENDS").as_deref() == Ok("headless")
            && env::var_os("SWAYSOCK").is_some()
            && env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none()
            && env::var_os("NIRI_SOCKET").is_none()
            && env::var_os("UMBRIEL_SOCKET").is_none()
            && env::var_os("WAYLAND_SOCKET").is_none()
            && env::var("HOME")? == env::var("XDG_RUNTIME_DIR")?
            && env::var("YDOTOOL_SOCKET")? == format!("{}/blocked", env::var("HOME")?),
        "Private Sway required"
    );
    let outputs: Vec<Value> = serde_json::from_slice(
        &Command::new("swaymsg")
            .args(["-r", "-t", "get_outputs"])
            .output()?
            .stdout,
    )?;
    ensure!(
        outputs.len() == 1 && outputs[0]["name"] == "HEADLESS-1",
        "Unexpected display"
    );
    let mut args = vec![
        "freefall".to_owned(),
        "--mode".to_owned(),
        "linux".to_owned(),
    ];
    args.extend(env::args().skip(1));
    let opts = Options::parse_from(args);
    let mut backend = Backend::open(&opts).await?;
    ensure!(backend.screen.ink, "Layer shell required");
    let mut lines = BufReader::new(io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let cmd: Value = serde_json::from_str(&line)?;
        let outcome = if let Some(visible) = cmd["overlay_visible"].as_bool() {
            backend
                .renderer
                .as_ref()
                .context("Missing overlay")?
                .set_visible(visible)
                .await
        } else if cmd["reopen_overlay"] == true {
            backend
                .renderer
                .as_ref()
                .context("Missing overlay")?
                .retarget("HEADLESS-1")
                .await
        } else if let Some(text) = cmd["error_status"].as_str() {
            backend
                .renderer
                .as_ref()
                .context("Missing overlay")?
                .status(text, Tone::Error)
                .await
        } else if cmd["reset_overlay"] == true {
            backend
                .renderer
                .as_ref()
                .context("Missing overlay")?
                .reset()
                .await
        } else {
            backend.execute(&cmd).await
        };
        let result = match outcome {
            Ok(()) => json!({"ok":true}),
            Err(e) => json!({"ok":false,"error":format!("{e:#}")}),
        };
        println!("{result}");
    }
    backend.reset().await?;
    Ok(())
}
