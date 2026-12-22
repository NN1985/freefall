//! Skydive's drawings and replies for a phone that has no overlay of its own.
use std::{
    io::{IsTerminal, Read},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use eframe::egui;
use image::RgbImage;
use serde_json::Value;
use tiny_skia::{IntSize, Pixmap};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin},
    sync::watch,
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    frame::{FrameEncoding, RawPixelFormat, VideoFrame},
    ink::{Ink, is_reply},
    protocol::Screen,
    renderer::{Applied, Renderer, Request},
};

const MAX_FRAME: usize = 16 * 1024 * 1024;
const MAX_FRAME_PIXELS: u64 = 64 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

struct WindowHandle {
    frames: watch::Sender<Bytes>,
    cancel: CancellationToken,
}

impl Drop for WindowHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Paints ink over captured phone frames and shows the result in a window.
#[derive(Clone)]
pub struct Mirror {
    ink: Arc<Mutex<Ink>>,
    visible: Arc<AtomicBool>,
    window: Option<Arc<WindowHandle>>,
}

impl Mirror {
    pub fn open(screen: Screen, window: bool) -> Result<(Self, Renderer)> {
        let window = if window && !cfg!(test) {
            open_window()
                .inspect_err(|e| eprintln!("[MIRROR] Window unavailable: {e:#}"))
                .ok()
        } else {
            None
        };
        Self::with_window(screen, window)
    }

    fn with_window(screen: Screen, window: Option<Arc<WindowHandle>>) -> Result<(Self, Renderer)> {
        let mirror = Self {
            ink: Arc::new(Mutex::new(Ink::new(screen.width, screen.height))),
            visible: Arc::new(AtomicBool::new(true)),
            window,
        };
        let renderer = mirror.serve()?;
        Ok((mirror, renderer))
    }

    fn serve(&self) -> Result<Renderer> {
        let (renderer, mut requests) = Renderer::channel();
        let ink = self.ink.clone();
        let visible = self.visible.clone();
        thread::Builder::new()
            .name("mirror".into())
            .spawn(move || {
                while let Some(request) = requests.blocking_recv() {
                    match request {
                        Request::Apply(cmd, reply) => {
                            let cleared = ink.lock().unwrap().apply(&cmd);
                            let _ = reply.send(cleared.map(|cleared| Applied { step: 0, cleared }));
                        }
                        Request::Status(text, kind, reply) => {
                            ink.lock().unwrap().set_status(text, kind.tone());
                            let _ = reply.send(Ok(()));
                        }
                        Request::Visible(show, reply) => {
                            visible.store(show, Ordering::Release);
                            let _ = reply.send(Ok(()));
                        }
                        Request::Reset(reply) => {
                            ink.lock().unwrap().reset();
                            visible.store(true, Ordering::Release);
                            let _ = reply.send(Ok(()));
                        }
                        other => reject(other),
                    }
                }
            })?;
        Ok(renderer)
    }

    /// Paint the current ink over `frame` and update the window.
    pub fn compose(&self, frame: VideoFrame, encoding: FrameEncoding) -> Result<VideoFrame> {
        let mut rgb = match frame {
            VideoFrame::Raw {
                format: RawPixelFormat::Rgb24,
                width,
                height,
                data,
            } => RgbImage::from_raw(width, height, data.to_vec())
                .context("Unexpected phone frame layout")?,
            VideoFrame::Raw { .. } => bail!("Unsupported phone frame pixel format"),
            VideoFrame::Jpeg(data) => image::load_from_memory(&data)?.into_rgb8(),
        };
        if self.visible.load(Ordering::Acquire) {
            let ink = self.ink.lock().unwrap();
            if !ink.is_empty() {
                rgb = paint(&ink, &rgb)?;
            }
        }
        let frame = VideoFrame::from_rgb_image(rgb)?;
        let active_window = self.window.as_ref().filter(|w| !w.frames.is_closed());
        let jpeg = match (active_window, encoding) {
            (None, FrameEncoding::NativeRaw) => return Ok(frame),
            _ => frame.clone().into_jpeg_bytes()?,
        };
        if let Some(window) = active_window {
            window.frames.send_replace(jpeg.clone());
        }
        Ok(match encoding {
            FrameEncoding::NativeRaw => frame,
            FrameEncoding::Jpeg => VideoFrame::jpeg(jpeg),
        })
    }
}

fn paint(ink: &Ink, rgb: &RgbImage) -> Result<RgbImage> {
    let (width, height) = rgb.dimensions();
    let rgba = rgb
        .pixels()
        .flat_map(|p| [p[0], p[1], p[2], 255])
        .collect::<Vec<_>>();
    let size = IntSize::from_wh(width, height).context("Empty phone frame")?;
    let mut pixmap = Pixmap::from_vec(rgba, size).context("Invalid phone frame")?;
    ink.paint(&mut pixmap, width as i32, height as i32)?;
    let painted = pixmap
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[r, g, b, _]| [r, g, b])
        .collect();
    RgbImage::from_raw(width, height, painted).context("Invalid mirrored frame")
}

/// Accept written replies only. The session forwards them to the bar and terminal.
pub fn text_replies() -> Renderer {
    let (renderer, mut requests) = Renderer::channel();
    tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            match request {
                Request::Apply(cmd, reply) => {
                    let _ = reply.send(apply_text_reply(&cmd));
                }
                Request::Status(_, _, reply) | Request::Reset(reply) => {
                    let _ = reply.send(Ok(()));
                }
                other => reject(other),
            }
        }
    });
    renderer
}

fn apply_text_reply(cmd: &Value) -> Result<Applied> {
    let kind = cmd["type"].as_str().unwrap_or_default();
    let short = kind.rsplit('.').next().unwrap_or_default();
    if short == "clear" {
        return Ok(Applied {
            step: 0,
            cleared: true,
        });
    }
    ensure!(is_reply(cmd), "Only text1 replies are shown in this mode");
    let text = cmd["text"].as_str().context("Missing ink text")?;
    ensure!(
        !text.trim().is_empty() && !text.contains('\0') && text.len() <= 64 * 1024,
        "Invalid ink text"
    );
    Ok(Applied {
        step: 0,
        cleared: false,
    })
}

fn reject(request: Request) {
    let error = || anyhow::anyhow!("Not supported for a phone");
    match request {
        Request::Apply(_, reply) => drop(reply.send(Err(error()))),
        Request::Status(_, _, reply) | Request::Visible(_, reply) | Request::Reset(reply) => {
            drop(reply.send(Err(error())))
        }
        #[cfg(target_os = "linux")]
        Request::Retarget(_, reply) | Request::Typewriter(_, reply) => {
            drop(reply.send(Err(error())))
        }
        Request::Frame(reply) => drop(reply.send(Err(error()))),
        Request::RawFrame(reply) => drop(reply.send(Err(error()))),
    }
}

/// The bar already owns this process's event loop, so the window runs in a child.
fn open_window() -> Result<Arc<WindowHandle>> {
    let child = crate::process::command(std::env::current_exe()?)
        .arg("--mirror-window")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context("Cannot start the phone mirror")?;
    let (handle, _task) = drive_window(child, WRITE_TIMEOUT, SHUTDOWN_GRACE)?;
    Ok(handle)
}

async fn write_frame(stdin: &mut ChildStdin, frame: &[u8]) -> std::io::Result<()> {
    stdin.write_all(&(frame.len() as u32).to_be_bytes()).await?;
    stdin.write_all(frame).await?;
    stdin.flush().await
}

async fn reap(mut child: Child, grace: Duration) {
    if timeout(grace, child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
}

fn report_window_exit(status: std::io::Result<std::process::ExitStatus>) {
    match status {
        Ok(status) if status.success() => {
            println!("[MIRROR] Window closed. Reconnect to open it again.");
        }
        Ok(status) => {
            eprintln!("[MIRROR] Window exited ({status}).");
        }
        Err(e) => {
            eprintln!("[MIRROR] Window wait failed: {e}");
        }
    }
}

fn drive_window(
    mut child: Child,
    write_timeout: Duration,
    shutdown_grace: Duration,
) -> Result<(Arc<WindowHandle>, JoinHandle<()>)> {
    let mut stdin = child.stdin.take().context("Mirror input unavailable")?;
    let (frames, mut latest) = watch::channel(Bytes::new());
    let cancel = CancellationToken::new();
    let cancel_task = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            let frame = tokio::select! {
                biased;
                _ = cancel_task.cancelled() => break,
                status = child.wait() => {
                    report_window_exit(status);
                    return;
                }
                changed = latest.changed() => match changed {
                    Ok(()) => latest.borrow_and_update().clone(),
                    Err(_) => break,
                },
            };
            if !(1..=MAX_FRAME).contains(&frame.len()) {
                continue;
            }
            let write = tokio::select! {
                biased;
                _ = cancel_task.cancelled() => break,
                res = timeout(write_timeout, write_frame(&mut stdin, &frame)) => res,
            };
            match write {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    drop(stdin);
                    match timeout(shutdown_grace, child.wait()).await {
                        Ok(status) => report_window_exit(status),
                        Err(_) => {
                            let _ = child.kill().await;
                            eprintln!("[MIRROR] Window closed unexpectedly.");
                        }
                    }
                    return;
                }
                Err(_) => {
                    eprintln!("[MIRROR] Window stopped responding; closing it.");
                    drop(stdin);
                    let _ = child.kill().await;
                    return;
                }
            }
        }
        drop(stdin);
        reap(child, shutdown_grace).await;
    });
    Ok((Arc::new(WindowHandle { frames, cancel }), task))
}

fn read_first_byte(input: &mut impl Read) -> std::io::Result<Option<u8>> {
    let mut byte = [0u8; 1];
    loop {
        match input.read(&mut byte) {
            Ok(0) => return Ok(None),
            Ok(_) => return Ok(Some(byte[0])),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn read_frame(input: &mut impl Read) -> Result<Option<egui::ColorImage>> {
    let Some(first) = read_first_byte(input)? else {
        return Ok(None);
    };
    let mut len = [first, 0, 0, 0];
    input.read_exact(&mut len[1..])?;
    let len = u32::from_be_bytes(len) as usize;
    ensure!((1..=MAX_FRAME).contains(&len), "Invalid mirror frame size");
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    let dims = image::ImageReader::new(std::io::Cursor::new(&data))
        .with_guessed_format()?
        .into_dimensions()?;
    ensure!(
        dims.0 > 0 && dims.1 > 0 && u64::from(dims.0) * u64::from(dims.1) <= MAX_FRAME_PIXELS,
        "Invalid mirror frame dimensions"
    );
    let rgb = image::load_from_memory(&data)?.into_rgb8();
    let size = [rgb.width() as usize, rgb.height() as usize];
    Ok(Some(egui::ColorImage::from_rgb(size, rgb.as_raw())))
}

#[derive(Clone, Default)]
struct FrameSlot {
    latest: Arc<Mutex<Option<egui::ColorImage>>>,
    closed: Arc<AtomicBool>,
}

impl FrameSlot {
    fn replace(&self, image: egui::ColorImage) -> bool {
        if self.closed.load(Ordering::Acquire) {
            return false;
        }
        *self.latest.lock().unwrap() = Some(image);
        true
    }

    fn take(&self) -> Option<egui::ColorImage> {
        self.latest.lock().unwrap().take()
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.latest.lock().unwrap().take();
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

struct MirrorApp {
    frames: FrameSlot,
    texture: Option<egui::TextureHandle>,
}

impl Drop for MirrorApp {
    fn drop(&mut self) {
        self.frames.close();
    }
}

impl eframe::App for MirrorApp {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        if let Some(image) = self.frames.take() {
            let options = egui::TextureOptions::LINEAR;
            match &mut self.texture {
                Some(texture) => texture.set(image, options),
                None => self.texture = Some(ui.ctx().load_texture("phone", image, options)),
            }
        }
        let area = ui.max_rect();
        ui.painter().rect_filled(area, 0.0, egui::Color32::BLACK);
        ui.centered_and_justified(|ui| match &self.texture {
            Some(texture) => ui.add(egui::Image::new(texture).shrink_to_fit()),
            None => ui.colored_label(egui::Color32::GRAY, "Waiting for the phone…"),
        });
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.frames.close();
    }
}

/// Show length-prefixed JPEG frames from stdin until it closes.
pub fn run_window() -> Result<()> {
    ensure!(
        !std::io::stdin().is_terminal(),
        "--mirror-window is an internal helper that reads frames from stdin"
    );
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Freefall phone")
            .with_app_id("freefall-mirror")
            .with_inner_size([400.0, 866.0])
            .with_min_inner_size([200.0, 433.0])
            .with_active(false),
        ..Default::default()
    };
    let reader_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let error_slot = reader_error.clone();
    let result = eframe::run_native(
        "freefall-mirror",
        options,
        Box::new(move |cc| {
            let frames = FrameSlot::default();
            let slot = frames.clone();
            let ctx = cc.egui_ctx.clone();
            thread::spawn(move || {
                let mut input = std::io::stdin().lock();
                loop {
                    match read_frame(&mut input) {
                        Ok(Some(image)) => {
                            if !slot.replace(image) {
                                return;
                            }
                            ctx.request_repaint();
                        }
                        Ok(None) => break,
                        Err(err) => {
                            if !slot.is_closed() {
                                *error_slot.lock().unwrap() = Some(err);
                            }
                            break;
                        }
                    }
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx.request_repaint();
            });
            Ok(Box::new(MirrorApp {
                frames,
                texture: None,
            }))
        }),
    );
    if let Err(e) = result {
        bail!("Phone mirror failed: {e}");
    }
    if let Some(err) = reader_error.lock().unwrap().take() {
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SCREEN: Screen = Screen {
        width: 540,
        height: 1170,
        ink: true,
    };

    fn blank() -> Result<VideoFrame> {
        VideoFrame::from_rgb_image(RgbImage::from_pixel(540, 1170, image::Rgb([40; 3])))
    }

    #[tokio::test]
    async fn ink_is_painted_over_phone_frames_until_hidden_or_reset() -> Result<()> {
        let (mirror, renderer) = Mirror::open(SCREEN, false)?;
        let raw = FrameEncoding::NativeRaw;
        assert_eq!(mirror.compose(blank()?, raw)?, blank()?);
        renderer
            .apply(&json!({"type":"computer.ink","tool":"pen","color":"cyan","size":12,"points":[[100,300],[400,300]]}))
            .await?;
        let drawn = mirror.compose(blank()?, raw)?;
        assert_ne!(drawn, blank()?);
        renderer.set_visible(false).await?;
        assert_eq!(mirror.compose(blank()?, raw)?, blank()?);
        renderer.set_visible(true).await?;
        assert_eq!(mirror.compose(blank()?, raw)?, drawn);
        assert!(mirror.compose(blank()?, FrameEncoding::Jpeg)?.is_jpeg());
        renderer.reset().await?;
        assert_eq!(mirror.compose(blank()?, raw)?, blank()?);
        Ok(())
    }

    #[tokio::test]
    async fn text_mode_accepts_replies_and_rejects_strokes_and_empty_text() -> Result<()> {
        let renderer = text_replies();
        let text = json!({"type":"computer.ink","tool":"text1","text":"Hi","points":[[10,10]]});
        assert!(!renderer.apply(&text).await?.cleared);
        let no_points = json!({"type":"computer.ink","tool":"text1","text":"No coords"});
        assert!(!renderer.apply(&no_points).await?.cleared);
        for clear in [
            json!({"type":"annotations.clear"}),
            json!({"type":"drawing.clear"}),
            json!({"type":"clear"}),
        ] {
            assert!(renderer.apply(&clear).await?.cleared);
        }
        for rejected in [
            json!({"type":"computer.ink","tool":"pen","points":[[10,10],[20,20]]}),
            json!({"type":"computer.ink","tool":"eraser","points":[[10,10]]}),
            json!({"type":"annotations.box","x":0,"y":0,"width":20,"height":20}),
            json!({"type":"computer.ink","tool":"text1","points":[[10,10]]}),
            json!({"type":"computer.ink","tool":"text1","text":"   ","points":[[10,10]]}),
            json!({"type":"computer.ink","tool":"text1","text":"bad\0text","points":[[10,10]]}),
        ] {
            assert!(renderer.apply(&rejected).await.is_err(), "{rejected}");
        }
        Ok(())
    }

    #[test]
    fn window_frames_distinguish_clean_eof_from_malformed_input() -> Result<()> {
        let jpeg = blank()?.into_jpeg_bytes()?;
        let mut packet = (jpeg.len() as u32).to_be_bytes().to_vec();
        packet.extend_from_slice(&jpeg);
        let mut stream = packet.as_slice();
        assert_eq!(
            read_frame(&mut stream)?.expect("first frame").resolution(),
            [540, 1170]
        );
        assert!(read_frame(&mut stream)?.is_none(), "clean EOF returns None");
        // Truncated 1-3 byte length header is an error, not clean EOF.
        assert!(read_frame(&mut &packet[..2]).is_err());
        // Zero length and oversized length are rejected.
        assert!(read_frame(&mut [0u8; 4].as_slice()).is_err());
        assert!(read_frame(&mut [0xff; 8].as_slice()).is_err());
        // Truncated JPEG payload and garbage bytes are rejected.
        assert!(read_frame(&mut &packet[..40]).is_err());
        let mut garbage = 4u32.to_be_bytes().to_vec();
        garbage.extend_from_slice(b"nope");
        assert!(read_frame(&mut garbage.as_slice()).is_err());
        Ok(())
    }

    #[test]
    fn frame_slot_replaces_unrendered_frames_without_queuing() {
        let slot = FrameSlot::default();
        let first = egui::ColorImage::filled([2, 2], egui::Color32::RED);
        let second = egui::ColorImage::filled([2, 2], egui::Color32::BLUE);
        assert!(slot.replace(first));
        assert!(slot.replace(second));
        let taken = slot.take().expect("latest frame");
        assert_eq!(taken.pixels()[0], egui::Color32::BLUE);
        assert!(slot.take().is_none());
        slot.close();
        assert!(!slot.replace(egui::ColorImage::filled([2, 2], egui::Color32::GREEN)));
        assert!(slot.take().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn window_child_reaps_on_drop_early_exit_and_stuck_pipe() -> Result<()> {
        // 1. Normal shutdown: dropping Mirror closes stdin and reaps the child cleanly.
        let child = crate::process::command("sh")
            .args(["-c", "cat >/dev/null"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let (handle, task) = drive_window(
            child,
            Duration::from_millis(300),
            Duration::from_millis(500),
        )?;
        let (mirror, _) = Mirror::with_window(SCREEN, Some(handle))?;
        let frame = mirror.compose(blank()?, FrameEncoding::NativeRaw)?;
        assert!(frame.is_raw());
        drop(mirror);
        timeout(Duration::from_secs(2), task).await??;

        // 2. User closes window early: task detects exit, reaps child, and compose keeps working.
        let child = crate::process::command("sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let (handle, task) = drive_window(
            child,
            Duration::from_millis(300),
            Duration::from_millis(500),
        )?;
        let (mirror, _) = Mirror::with_window(SCREEN, Some(handle.clone()))?;
        timeout(Duration::from_secs(2), task).await??;
        assert!(handle.frames.is_closed());
        assert!(mirror.compose(blank()?, FrameEncoding::NativeRaw)?.is_raw());
        drop(mirror);

        // 3. Stuck child that never reads stdin and ignores SIGTERM: dropping Mirror cancels
        // the blocked write and kills/reaps it promptly.
        let child = crate::process::command("sh")
            .args(["-c", "trap '' TERM; while :; do sleep 1; done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let (handle, task) =
            drive_window(child, Duration::from_secs(30), Duration::from_millis(100))?;
        let (mirror, _) = Mirror::with_window(SCREEN, Some(handle.clone()))?;
        // Push a large payload to fill the OS pipe buffer while the child never reads.
        handle
            .frames
            .send_replace(Bytes::from(vec![0xaa; 1024 * 1024]));
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(handle);
        drop(mirror);
        timeout(Duration::from_secs(2), task).await??;

        // 4. Stuck child during an active session: write timeout kills/reaps it without blocking compose.
        let child = crate::process::command("sh")
            .args(["-c", "while :; do sleep 1; done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let (handle, task) = drive_window(
            child,
            Duration::from_millis(100),
            Duration::from_millis(100),
        )?;
        let (mirror, _) = Mirror::with_window(SCREEN, Some(handle.clone()))?;
        handle
            .frames
            .send_replace(Bytes::from(vec![0xbb; 1024 * 1024]));
        timeout(Duration::from_secs(2), task).await??;
        assert!(handle.frames.is_closed());
        assert!(mirror.compose(blank()?, FrameEncoding::NativeRaw)?.is_raw());
        drop(handle);
        drop(mirror);
        Ok(())
    }
}
