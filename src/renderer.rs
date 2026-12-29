//! Keep rendering and platform overlay handles on one dedicated thread.
//! Each command is acknowledged after it has been applied to the sandbox or committed.
use std::{sync::Arc, thread, time::Duration};

use anyhow::{Context, Result, bail};
use image::RgbImage;
use serde_json::Value;
#[cfg(any(target_os = "linux", windows))]
use tokio::runtime::Handle;
use tokio::{
    sync::{Notify, mpsc, oneshot},
    time::timeout,
};

#[cfg(target_os = "linux")]
use crate::ink::View;
use crate::{
    ink::Tone,
    overlay::{OutputTarget, WinOverlayTarget},
    protocol::Screen,
    sandbox::Sandbox,
};

#[derive(Debug, Default)]
pub struct Applied {
    pub step: u8,
    pub cleared: bool,
}

/// Keep safety events distinct from labels and confirmation prompts even when
/// they have the same tone or an empty message.
#[derive(Clone, Copy, Debug)]
pub(crate) enum StatusKind {
    Message(Tone),
    SafetyCheck,
    SafetyBlocked,
    SafetyFinished,
}

impl StatusKind {
    pub fn tone(self) -> Tone {
        match self {
            Self::Message(tone) => tone,
            Self::SafetyCheck => Tone::Warning,
            Self::SafetyBlocked => Tone::Error,
            Self::SafetyFinished => Tone::Info,
        }
    }
}
pub(crate) enum Request {
    Apply(Value, oneshot::Sender<Result<Applied>>),
    Status(String, StatusKind, oneshot::Sender<Result<()>>),
    Visible(bool, oneshot::Sender<Result<()>>),
    Reset(oneshot::Sender<Result<()>>),
    #[cfg(target_os = "linux")]
    Retarget(String, oneshot::Sender<Result<()>>),
    #[cfg(target_os = "linux")]
    Typewriter(bool, oneshot::Sender<Result<()>>),
    Frame(oneshot::Sender<Result<Vec<u8>>>),
    RawFrame(oneshot::Sender<Result<RgbImage>>),
}

#[derive(Clone)]
pub struct Renderer {
    send: mpsc::Sender<Request>,
    status_closed: Arc<Notify>,
    #[cfg(target_os = "linux")]
    pub(crate) x11_samples: Option<Arc<Vec<Value>>>,
    #[cfg(target_os = "linux")]
    pub(crate) wayland_views: Arc<[View]>,
}

impl Renderer {
    pub(crate) fn is_closed(&self) -> bool {
        self.send.is_closed()
    }

    pub(crate) fn channel() -> (Self, mpsc::Receiver<Request>) {
        let (send, requests) = mpsc::channel(8);
        (
            Self {
                send,
                status_closed: Arc::default(),
                #[cfg(target_os = "linux")]
                x11_samples: None,
                #[cfg(target_os = "linux")]
                wayland_views: Arc::default(),
            },
            requests,
        )
    }

    pub fn sandbox(demo: bool) -> Result<Self> {
        let (renderer, mut requests) = Self::channel();
        thread::Builder::new()
            .name("sandbox".into())
            .spawn(move || {
                let mut sandbox = Sandbox::new(demo);
                while let Some(request) = requests.blocking_recv() {
                    match request {
                        Request::Apply(cmd, reply) => {
                            let _ = reply.send(sandbox.execute(&cmd));
                        }
                        Request::Frame(reply) => {
                            let _ = reply.send(sandbox.frame());
                        }
                        Request::RawFrame(reply) => {
                            let _ = reply.send(sandbox.render_rgb());
                        }
                        Request::Status(text, tone, reply) => {
                            sandbox.ink.set_status(text, tone.tone());
                            let _ = reply.send(Ok(()));
                        }
                        Request::Visible(_, reply) => {
                            let _ = reply.send(Err(anyhow::anyhow!(
                                "Overlay visibility toggle is not supported in sandbox mode"
                            )));
                        }
                        #[cfg(target_os = "linux")]
                        Request::Retarget(_, reply) | Request::Typewriter(_, reply) => {
                            let _ =
                                reply.send(Err(anyhow::anyhow!("Sandbox has no Wayland output")));
                        }
                        Request::Reset(reply) => {
                            sandbox = Sandbox::new(demo);
                            let _ = reply.send(Ok(()));
                        }
                    }
                }
            })?;
        Ok(renderer)
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn x11(
        desktop: std::sync::Arc<crate::backend::x11::Desktop>,
        opts: &crate::options::Options,
    ) -> Result<Self> {
        let (mut renderer, requests) = Self::channel();
        let bounds = desktop.layout.bounds;
        let offset = (bounds.x, bounds.y);
        let size = bounds.size();
        let screen = desktop.layout.screen;
        renderer.x11_samples = Some(Arc::new(crate::demo::display_samples(&desktop.layout)));
        let runtime = Handle::current();
        let preferences = opts.replies.clone().or_else(|| {
            opts.bar
                .then(|| tokio::sync::watch::channel(Default::default()).0)
        });
        let mic = opts.mic();
        let (started, ready) = oneshot::channel();
        thread::Builder::new()
            .name("x11-overlay".into())
            .spawn(
                move || match crate::x11_overlay::X11Overlay::open(offset, size) {
                    Ok(mut overlay) => {
                        overlay.attach(desktop, preferences, mic);
                        if started.send(Ok(())).is_ok() {
                            overlay.run(screen, requests, runtime);
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                },
            )?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("X11 overlay startup timed out")???;
        Ok(renderer)
    }

    #[cfg(target_os = "linux")]
    pub async fn wayland(
        screen: Screen,
        target: Option<OutputTarget>,
        typewriter: bool,
    ) -> Result<Self> {
        Self::wayland_view(screen, target, None, Arc::default(), typewriter).await
    }

    /// Every surface gets the same layout so reply placement agrees across crops.
    #[cfg(target_os = "linux")]
    pub async fn wayland_outputs(
        screen: Screen,
        outputs: Vec<(String, View)>,
        typewriter: bool,
    ) -> Result<Self> {
        anyhow::ensure!(!outputs.is_empty(), "No Wayland outputs to share");
        let views: Arc<[View]> = outputs.iter().map(|(_, view)| *view).collect();
        let mut children = Vec::with_capacity(outputs.len());
        for (name, view) in outputs {
            children.push(
                Self::wayland_view(
                    screen,
                    Some(OutputTarget::Name(name.clone())),
                    Some(view),
                    views.clone(),
                    typewriter,
                )
                .await
                .with_context(|| format!("Overlay on {name}"))?,
            );
        }
        let mut renderer = Self::fan_out(children);
        renderer.wayland_views = views;
        Ok(renderer)
    }

    #[cfg(target_os = "linux")]
    fn fan_out(children: Vec<Self>) -> Self {
        use futures_util::future::{select_all, try_join_all};

        let (renderer, mut requests) = Self::channel();
        let status_closed = renderer.status_closed.clone();
        tokio::spawn(async move {
            loop {
                let request = tokio::select! {
                    request = requests.recv() => request,
                    _ = select_all(children.iter().map(|c| Box::pin(c.send.closed()))) => None,
                    _ = select_all(children.iter().map(|c| Box::pin(c.status_closed()))) => {
                        status_closed.notify_one();
                        continue;
                    }
                };
                let Some(request) = request else { break };
                match request {
                    Request::Apply(cmd, reply) => {
                        let results = try_join_all(children.iter().map(|c| c.apply(&cmd))).await;
                        let _ = reply.send(results.map(|mut all| all.swap_remove(0)));
                    }
                    Request::Status(text, tone, reply) => {
                        let results =
                            try_join_all(children.iter().map(|c| c.display_status(&text, tone)))
                                .await;
                        let _ = reply.send(results.map(drop));
                    }
                    #[cfg(target_os = "linux")]
                    Request::Typewriter(enabled, reply) => {
                        let results =
                            try_join_all(children.iter().map(|c| c.set_typewriter(enabled))).await;
                        let _ = reply.send(results.map(drop));
                    }
                    Request::Visible(visible, reply) => {
                        let results =
                            try_join_all(children.iter().map(|c| c.set_visible(visible))).await;
                        let _ = reply.send(results.map(drop));
                    }
                    Request::Reset(reply) => {
                        let results = try_join_all(children.iter().map(Self::reset)).await;
                        let _ = reply.send(results.map(drop));
                    }
                    #[cfg(target_os = "linux")]
                    Request::Retarget(output, reply) => {
                        let _ = reply.send(Err(anyhow::anyhow!(
                            "Cannot move a multi-output overlay to {output}"
                        )));
                    }
                    Request::Frame(reply) => {
                        let _ = reply.send(Err(anyhow::anyhow!(
                            "Overlay does not provide screen capture frames"
                        )));
                    }
                    Request::RawFrame(reply) => {
                        let _ = reply.send(Err(anyhow::anyhow!(
                            "Use grim or PipeWire for Wayland capture"
                        )));
                    }
                }
            }
        });
        renderer
    }

    #[cfg(target_os = "linux")]
    async fn wayland_view(
        screen: Screen,
        target: Option<OutputTarget>,
        view: Option<View>,
        views: Arc<[View]>,
        typewriter: bool,
    ) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let status_closed = renderer.status_closed.clone();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("overlay".into())
            .spawn(move || {
                match crate::overlay::Overlay::open(screen, target.as_ref(), view, true, typewriter)
                {
                    Ok(mut overlay) => {
                        overlay.set_text_areas(&views);
                        if started.send(Ok(())).is_ok()
                            && let Err(e) =
                                runtime.block_on(overlay.run(screen, requests, &status_closed))
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                }
            })?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("Overlay startup timed out")???;
        Ok(renderer)
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn wayland(
        _screen: Screen,
        _target: Option<OutputTarget>,
        _typewriter: bool,
    ) -> Result<Self> {
        bail!("Wayland overlay is only supported on Linux")
    }

    #[cfg(target_os = "linux")]
    pub async fn gnome_dbus(screen: Screen, rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        let (renderer, requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("gnome-overlay".into())
            .spawn(move || {
                match runtime.block_on(crate::gnome_overlay::GnomeOverlay::open(screen, rect)) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = runtime.block_on(overlay.run(requests))
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                }
            })?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("GNOME overlay startup timed out")???;
        Ok(renderer)
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn gnome_dbus(_screen: Screen, _rect: Option<(i32, i32, u32, u32)>) -> Result<Self> {
        bail!("GNOME overlay is only supported on Linux")
    }

    #[cfg(windows)]
    pub async fn windows(screen: Screen, target: WinOverlayTarget) -> Result<Self> {
        Self::windows_outputs(screen, vec![target]).await
    }

    #[cfg(windows)]
    pub async fn windows_outputs(screen: Screen, targets: Vec<WinOverlayTarget>) -> Result<Self> {
        anyhow::ensure!(!targets.is_empty(), "No Windows monitors to share");
        let (renderer, requests) = Self::channel();
        let (started, ready) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("overlay".into())
            .spawn(
                move || match crate::overlay::WinOverlay::open(screen, targets) {
                    Ok(overlay) => {
                        if started.send(Ok(())).is_ok()
                            && let Err(e) = overlay.run(&runtime, requests)
                        {
                            eprintln!("[OVERLAY] {e:#}");
                        }
                    }
                    Err(e) => {
                        let _ = started.send(Err(e));
                    }
                },
            )?;
        timeout(Duration::from_secs(4), ready)
            .await
            .context("Windows overlay startup timed out")???;
        Ok(renderer)
    }

    #[cfg(not(windows))]
    pub async fn windows(_screen: Screen, _target: WinOverlayTarget) -> Result<Self> {
        bail!("Windows overlay is only supported on Windows")
    }

    #[cfg(not(windows))]
    pub async fn windows_outputs(_screen: Screen, _targets: Vec<WinOverlayTarget>) -> Result<Self> {
        bail!("Windows overlay is only supported on Windows")
    }

    async fn request<T>(
        &self,
        message: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        timeout(Duration::from_secs(3), async {
            let (reply, wait) = oneshot::channel();
            if self.send.send(message(reply)).await.is_err() {
                bail!("Renderer unavailable");
            }
            wait.await.context("Renderer closed")?
        })
        .await
        .context("Renderer timed out")?
    }

    pub async fn apply(&self, cmd: &Value) -> Result<Applied> {
        self.request(|reply| Request::Apply(cmd.clone(), reply))
            .await
    }

    pub async fn status(&self, text: &str, tone: Tone) -> Result<()> {
        self.display_status(text, StatusKind::Message(tone)).await
    }

    /// Resolves each time the user closes the status on the overlay itself.
    pub(crate) async fn status_closed(&self) {
        self.status_closed.notified().await;
    }

    #[cfg(test)]
    pub(crate) fn close_status_for_tests(&self) {
        self.status_closed.notify_one();
    }

    pub(crate) async fn display_status(&self, text: &str, kind: StatusKind) -> Result<()> {
        self.request(|reply| Request::Status(text.to_owned(), kind, reply))
            .await
    }

    pub async fn set_visible(&self, visible: bool) -> Result<()> {
        self.request(|reply| Request::Visible(visible, reply)).await
    }

    #[cfg(target_os = "linux")]
    pub async fn set_typewriter(&self, enabled: bool) -> Result<()> {
        self.request(|reply| Request::Typewriter(enabled, reply))
            .await
    }

    pub async fn frame(&self) -> Result<Vec<u8>> {
        self.request(Request::Frame).await
    }

    pub(crate) async fn raw_frame(&self) -> Result<RgbImage> {
        self.request(Request::RawFrame).await
    }

    pub async fn retarget(&self, output: &str) -> Result<()> {
        #[cfg(target_os = "linux")]
        return self
            .request(|reply| Request::Retarget(output.to_owned(), reply))
            .await;
        #[cfg(not(target_os = "linux"))]
        bail!("Wayland output {output} is only supported on Linux")
    }

    pub async fn reset(&self) -> Result<()> {
        self.request(Request::Reset).await
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn child(cleared: bool) -> (Renderer, tokio::task::JoinHandle<usize>) {
        let (renderer, mut requests) = Renderer::channel();
        let served = tokio::spawn(async move {
            let mut served = 0;
            while let Some(request) = requests.recv().await {
                served += 1;
                match request {
                    Request::Apply(_, reply) => {
                        let _ = reply.send(Ok(Applied { step: 0, cleared }));
                    }
                    Request::Typewriter(enabled, reply) => {
                        assert!(enabled);
                        let _ = reply.send(Ok(()));
                    }
                    Request::Reset(reply) => {
                        return served + usize::from(reply.send(Ok(())).is_ok());
                    }
                    _ => {}
                }
            }
            served
        });
        (renderer, served)
    }

    #[tokio::test]
    async fn fan_out_reaches_every_output_and_closes_with_any_of_them() -> Result<()> {
        let (a, a_served) = child(true);
        let (b, b_served) = child(true);
        let closed_on_b = b.status_closed.clone();
        let renderer = Renderer::fan_out(vec![a, b]);
        closed_on_b.notify_one();
        timeout(Duration::from_secs(1), renderer.status_closed()).await?;
        assert!(renderer.apply(&serde_json::json!({})).await?.cleared);
        renderer.set_typewriter(true).await?;
        renderer.reset().await?;
        assert_eq!((a_served.await?, b_served.await?), (4, 4));
        timeout(Duration::from_secs(1), renderer.send.closed()).await?;
        assert!(renderer.retarget("DP-1").await.is_err());
        Ok(())
    }
}
