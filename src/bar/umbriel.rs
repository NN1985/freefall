//! Umbriel can minimize and focus a specific window. Workspace moves only
//! target the focused window, which may no longer be ours after a focus call.
use std::{future::Future, time::Duration};

use anyhow::{Context, Result, ensure};
use eframe::egui;
use serde::Deserialize;
use tokio::{runtime::Handle, sync::watch, time::sleep};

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
    app_id: String,
    pid: i64,
    xwayland: bool,
    minimized: bool,
}

async fn own_window(umbriel: &mut impl Umbriel, pid: u32) -> Result<Window> {
    let windows: Vec<Window> = serde_json::from_str(&umbriel.run(&["windows", "--json"]).await?)?;
    windows
        .into_iter()
        .find(|w| !w.xwayland && w.app_id == APP_ID && w.pid == i64::from(pid) && !w.id.is_empty())
        .context("Freefall bar is not mapped")
}

type Request = (u64, bool);

async fn apply(
    umbriel: &mut impl Umbriel,
    pid: u32,
    requests: &watch::Receiver<Request>,
    visible: &mut bool,
) -> Result<()> {
    let (_, show) = *requests.borrow();
    let mut delays = [50, 150, 300, 500].into_iter();
    loop {
        if requests.has_changed().unwrap_or(true) {
            return Ok(());
        }
        let attempt = async {
            let bar = own_window(umbriel, pid).await?;
            *visible = !bar.minimized;
            if requests.has_changed().unwrap_or(true) {
                return Ok(());
            }
            if show {
                // Raise a visible bar too. A locked session can silently ignore focus.
                umbriel.run(&["msg", "window-focus", &bar.id]).await?;
                if bar.minimized {
                    ensure!(
                        !own_window(umbriel, pid).await?.minimized,
                        "bar is still minimized"
                    );
                }
                *visible = true;
            } else if !bar.minimized {
                // Keep Show available if a timeout makes the outcome unknowable.
                *visible = false;
                umbriel.run(&["msg", "window-minimize", &bar.id]).await?;
            }
            Ok(())
        }
        .await;
        let (Err(_), Some(delay)) = (&attempt, delays.next()) else {
            return attempt;
        };
        // The first frame may not have mapped yet, or the compositor may be busy.
        sleep(Duration::from_millis(delay)).await;
    }
}

async fn worker(
    mut requests: watch::Receiver<Request>,
    results: watch::Sender<Request>,
    ctx: egui::Context,
    mut umbriel: impl Umbriel,
    pid: u32,
) {
    let mut visible = true;
    while requests.changed().await.is_ok() {
        let (seq, show) = *requests.borrow_and_update();
        let result = tokio::time::timeout(
            Duration::from_secs(4),
            apply(&mut umbriel, pid, &requests, &mut visible),
        )
        .await
        .context("Umbriel visibility request timed out")
        .and_then(|r| r);
        if let Err(err) = result {
            let verb = if show { "show" } else { "hide" };
            eprintln!("[BAR] Could not {verb} the Umbriel bar: {err:#}");
            // A timed-out command may have taken effect.
            if !requests.has_changed().unwrap_or(true)
                && let Ok(bar) = own_window(&mut umbriel, pid).await
            {
                visible = !bar.minimized;
            }
        }
        if visible != show && !requests.has_changed().unwrap_or(true) {
            results.send_replace((seq, visible));
            ctx.request_repaint();
        }
    }
}

pub(super) struct VisibilityHandle {
    requests: watch::Sender<Request>,
    results: watch::Receiver<Request>,
}

impl VisibilityHandle {
    pub(super) fn set(&self, visible: bool) {
        self.requests.send_modify(|(seq, show)| {
            *seq = seq.wrapping_add(1);
            *show = visible;
        });
    }

    pub(super) fn correction(&mut self) -> Option<bool> {
        if !self.results.has_changed().ok()? {
            return None;
        }
        let (seq, visible) = *self.results.borrow_and_update();
        (seq == self.requests.borrow().0).then_some(visible)
    }
}

pub(super) fn start(runtime: &Handle, ctx: egui::Context) -> VisibilityHandle {
    let (requests, rx) = watch::channel((0, true));
    let (tx, results) = watch::channel((0, true));
    runtime.spawn(worker(rx, tx, ctx, SystemUmbriel, std::process::id()));
    VisibilityHandle { requests, results }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use serde_json::json;
    use tokio::sync::{mpsc, oneshot};

    use super::*;

    type Call = (String, oneshot::Sender<Result<String>>);
    struct Fake(mpsc::UnboundedSender<Call>);

    impl Umbriel for Fake {
        async fn run(&mut self, args: &[&str]) -> Result<String> {
            let (tx, rx) = oneshot::channel();
            self.0.send((args.join(" "), tx)).unwrap();
            rx.await?
        }
    }

    fn setup() -> (VisibilityHandle, mpsc::UnboundedReceiver<Call>) {
        let (requests, rx) = watch::channel((0, true));
        let (tx, results) = watch::channel((0, true));
        let (calls, log) = mpsc::unbounded_channel();
        tokio::spawn(worker(rx, tx, egui::Context::default(), Fake(calls), 42));
        (VisibilityHandle { requests, results }, log)
    }

    fn windows(minimized: bool) -> String {
        json!([
            {"id":"other","app_id":"Alacritty","pid":42,"xwayland":false,"minimized":false},
            {"id":"second","app_id":APP_ID,"pid":7,"xwayland":false,"minimized":false},
            {"id":"spoof","app_id":APP_ID,"pid":42,"xwayland":true,"minimized":false},
            {"id":"","app_id":APP_ID,"pid":42,"xwayland":false,"minimized":false},
            {"id":"bar","app_id":APP_ID,"pid":42,"xwayland":false,"minimized":minimized}
        ])
        .to_string()
    }

    async fn expect(
        calls: &mut mpsc::UnboundedReceiver<Call>,
        expected: &str,
    ) -> oneshot::Sender<Result<String>> {
        let (args, reply) = calls.recv().await.unwrap();
        assert_eq!(args, expected);
        reply
    }

    async fn reply(calls: &mut mpsc::UnboundedReceiver<Call>, args: &str, result: Result<String>) {
        expect(calls, args).await.send(result).unwrap();
    }

    async fn listing(calls: &mut mpsc::UnboundedReceiver<Call>, minimized: bool) {
        reply(calls, "windows --json", Ok(windows(minimized))).await;
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_mapping_and_only_targets_the_native_bar_by_id() {
        let (handle, mut calls) = setup();
        handle.set(false);
        reply(&mut calls, "windows --json", Ok("[]".into())).await;
        listing(&mut calls, false).await;
        reply(&mut calls, "msg window-minimize bar", Ok(String::new())).await;
        for minimized in [true, false] {
            handle.set(true);
            listing(&mut calls, minimized).await;
            reply(&mut calls, "msg window-focus bar", Ok(String::new())).await;
            if minimized {
                listing(&mut calls, false).await;
            }
        }
        drop(handle);
        assert!(calls.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn superseded_lookup_never_dispatches_and_pending_requests_coalesce() {
        let (handle, mut calls) = setup();
        handle.set(true);
        let lookup = expect(&mut calls, "windows --json").await;
        handle.set(false);
        handle.set(true);
        handle.set(false);
        lookup.send(Ok(windows(false))).unwrap();
        listing(&mut calls, false).await;
        reply(&mut calls, "msg window-minimize bar", Ok(String::new())).await;
        drop(handle);
        assert!(calls.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_reconciles_with_minimized_state_and_ignores_stale_results() {
        let (mut handle, mut calls) = setup();
        for show in [false, true] {
            let mut changed = handle.results.clone();
            handle.set(show);
            listing(&mut calls, show).await;
            let action = if show {
                "msg window-focus bar"
            } else {
                "msg window-minimize bar"
            };
            let hung = expect(&mut calls, action).await;
            listing(&mut calls, show).await;
            assert!(hung.is_closed());
            changed.changed().await.unwrap();
            if show {
                handle.set(false);
                handle.set(true);
                assert_eq!(handle.correction(), None);
            } else {
                assert_eq!(handle.correction(), Some(true));
                assert_eq!(handle.correction(), None);
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retries_failed_and_silently_ignored_restores() {
        let (handle, mut calls) = setup();
        handle.set(true);
        listing(&mut calls, true).await;
        reply(&mut calls, "msg window-focus bar", Err(anyhow!("busy"))).await;
        for still_minimized in [true, false] {
            listing(&mut calls, true).await;
            reply(&mut calls, "msg window-focus bar", Ok(String::new())).await;
            listing(&mut calls, still_minimized).await;
        }
        drop(handle);
        assert!(calls.recv().await.is_none());
    }
}
