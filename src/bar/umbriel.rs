//! Wayland clients cannot hide a mapped toplevel, so ask Umbriel to minimize the
//! bar while it is in the tray and to bring it back on the current workspace.
use std::future::Future;

use anyhow::{Context, Result};
use serde::Deserialize;
use tokio::{runtime::Handle, sync::watch};

use crate::process::run;

use super::BAR_APP_ID as APP_ID;

trait Umbriel {
    fn run(&mut self, args: &[&str]) -> impl Future<Output = Result<String>> + Send;
}

struct SystemUmbriel;

impl Umbriel for SystemUmbriel {
    async fn run(&mut self, args: &[&str]) -> Result<String> {
        run("umbriel", args).await
    }
}

#[derive(Debug, Deserialize)]
struct Window {
    id: String,
    app_id: Option<String>,
    pid: Option<i64>,
    visible: bool,
    workspace: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Workspace {
    id: String,
    /// Position on its output. Unnamed workspaces can only be selected this way.
    index: u32,
    output: Option<String>,
    focused: bool,
}

async fn own_window(umbriel: &mut impl Umbriel, pid: u32) -> Result<Window> {
    let windows: Vec<Window> = serde_json::from_str(&umbriel.run(&["windows", "--json"]).await?)?;
    windows
        .into_iter()
        .find(|w| w.app_id.as_deref() == Some(APP_ID) && w.pid == Some(pid.into()))
        .context("Freefall bar is not mapped")
}

async fn hide(umbriel: &mut impl Umbriel, pid: u32) -> Result<()> {
    let bar = own_window(umbriel, pid).await?;
    umbriel.run(&["msg", "window-minimize", &bar.id]).await?;
    Ok(())
}

async fn show(umbriel: &mut impl Umbriel, pid: u32) -> Result<()> {
    let bar = own_window(umbriel, pid).await?;
    // Focusing the bar switches to the workspace it was minimized on, so note the current one first.
    let current = if bar.visible {
        None
    } else {
        let workspaces: Vec<Workspace> =
            serde_json::from_str(&umbriel.run(&["workspaces", "--json"]).await?)?;
        workspaces.into_iter().find(|w| w.focused)
    };
    umbriel.run(&["msg", "window-focus", &bar.id]).await?;
    if let Some(current) = current
        && bar.workspace.as_deref() != Some(current.id.as_str())
    {
        let index = current.index.to_string();
        let mut args = vec!["msg", "window-move-to-workspace", "--index", &index];
        if let Some(output) = &current.output {
            args.extend(["--output", output]);
        }
        umbriel.run(&args).await?;
    }
    Ok(())
}

async fn worker(mut rx: watch::Receiver<bool>, mut umbriel: impl Umbriel, pid: u32) {
    while rx.changed().await.is_ok() {
        let visible = *rx.borrow_and_update();
        let result = if visible {
            show(&mut umbriel, pid).await
        } else {
            hide(&mut umbriel, pid).await
        };
        if let Err(err) = result {
            let verb = if visible { "show" } else { "hide" };
            eprintln!("[BAR] Could not {verb} the Umbriel bar: {err:#}");
        }
    }
}

/// Requests run one at a time, and only the latest pending one matters.
pub(super) struct VisibilityHandle(watch::Sender<bool>);

impl VisibilityHandle {
    pub(super) fn set(&self, visible: bool) {
        self.0.send_replace(visible);
    }
}

/// Dropping the handle ends the worker.
pub(super) fn start(runtime: &Handle) -> VisibilityHandle {
    let (tx, rx) = watch::channel(true);
    runtime.spawn(worker(rx, SystemUmbriel, std::process::id()));
    VisibilityHandle(tx)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    struct Fake {
        windows: Value,
        calls: Vec<String>,
    }

    impl Umbriel for Fake {
        async fn run(&mut self, args: &[&str]) -> Result<String> {
            self.calls.push(args.join(" "));
            Ok(match args {
                ["windows", "--json"] => self.windows.to_string(),
                ["workspaces", "--json"] => json!([
                    {"id":"ws-1","index":1,"output":"eDP-1","focused":false},
                    {"id":"ws-3","index":2,"output":"eDP-1","focused":true},
                    {"id":"ws-2","index":1,"output":"eDP-2","focused":false}
                ])
                .to_string(),
                _ => String::new(),
            })
        }
    }

    fn fake(visible: bool, workspace: &str) -> Fake {
        Fake {
            windows: json!([
                {"id":"other","app_id":"Alacritty","pid":42,"visible":true,"workspace":"ws-1"},
                {"id":"second","app_id":APP_ID,"pid":7,"visible":true,"workspace":"ws-1"},
                {"id":"bar","app_id":APP_ID,"pid":42,"visible":visible,"workspace":workspace}
            ]),
            calls: Vec::new(),
        }
    }

    #[tokio::test]
    async fn hides_only_this_process_window() -> Result<()> {
        let mut umbriel = fake(true, "ws-1");
        hide(&mut umbriel, 42).await?;
        assert_eq!(umbriel.calls, ["windows --json", "msg window-minimize bar"]);
        assert!(hide(&mut umbriel, 9).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn shows_the_bar_on_the_current_workspace() -> Result<()> {
        let mut elsewhere = fake(false, "ws-1");
        show(&mut elsewhere, 42).await?;
        assert_eq!(
            elsewhere.calls,
            [
                "windows --json",
                "workspaces --json",
                "msg window-focus bar",
                "msg window-move-to-workspace --index 2 --output eDP-1"
            ]
        );

        let mut here = fake(false, "ws-3");
        show(&mut here, 42).await?;
        assert_eq!(here.calls.last().unwrap(), "msg window-focus bar");

        // An already visible bar only takes focus.
        let mut visible = fake(true, "ws-1");
        show(&mut visible, 42).await?;
        assert_eq!(visible.calls, ["windows --json", "msg window-focus bar"]);
        Ok(())
    }
}
