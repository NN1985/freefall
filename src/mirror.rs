//! Skydive's drawings and replies for a phone that has no overlay of its own.
use std::{
    io::Read,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use eframe::egui;
use image::RgbImage;
use tiny_skia::{IntSize, Pixmap};
use tokio::{io::AsyncWriteExt, sync::watch, time::timeout};

use crate::{
    frame::{FrameEncoding, VideoFrame},
    ink::{Ink, is_reply},
    protocol::Screen,
    renderer::{Applied, Renderer, Request},
};

const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Paints ink over captured phone frames and shows the result in a window.
#[derive(Clone)]
pub struct Mirror {
    ink: Arc<Mutex<Ink>>,
    visible: Arc<AtomicBool>,
    window: Option<watch::Sender<Bytes>>,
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
                width,
                height,
                data,
                ..
            } => RgbImage::from_raw(width, height, data.to_vec())
                .context("Unexpected phone frame layout")?,
            VideoFrame::Jpeg(data) => image::load_from_memory(&data)?.into_rgb8(),
        };
        if self.visible.load(Ordering::Acquire) {
            let ink = self.ink.lock().unwrap();
            if !ink.is_empty() {
                rgb = paint(&ink, &rgb)?;
            }
        }
        let frame = VideoFrame::from_rgb_image(rgb)?;
        let jpeg = match (&self.window, encoding) {
            (None, FrameEncoding::NativeRaw) => return Ok(frame),
            _ => frame.clone().into_jpeg_bytes()?,
        };
        if let Some(window) = &self.window {
            window.send_replace(jpeg.clone());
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
                    let kind = cmd["type"].as_str().unwrap_or_default();
                    let cleared = kind.ends_with(".clear");
                    let _ = reply.send(if cleared || is_reply(&cmd) {
                        Ok(Applied { step: 0, cleared })
                    } else {
                        Err(anyhow::anyhow!("Only text1 replies are shown in this mode"))
                    });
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
fn open_window() -> Result<watch::Sender<Bytes>> {
    let mut child = crate::process::command(std::env::current_exe()?)
        .arg("--mirror-window")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .context("Cannot start the phone mirror")?;
    let mut stdin = child.stdin.take().context("Mirror input unavailable")?;
    let (frames, mut latest) = watch::channel(Bytes::new());
    tokio::spawn(async move {
        while latest.changed().await.is_ok() {
            let frame = latest.borrow_and_update().clone();
            let sent = async {
                stdin.write_all(&(frame.len() as u32).to_be_bytes()).await?;
                stdin.write_all(&frame).await?;
                stdin.flush().await
            };
            if sent.await.is_err() {
                println!("[MIRROR] Window closed. Reconnect to open it again.");
                return;
            }
        }
        drop(stdin);
        let _ = timeout(Duration::from_secs(2), child.wait()).await;
    });
    Ok(frames)
}

fn read_frame(input: &mut impl Read) -> Result<egui::ColorImage> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    ensure!((1..=MAX_FRAME).contains(&len), "Invalid mirror frame size");
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    let rgb = image::load_from_memory(&data)?.into_rgb8();
    let size = [rgb.width() as usize, rgb.height() as usize];
    Ok(egui::ColorImage::from_rgb(size, rgb.as_raw()))
}

struct MirrorApp {
    frames: Receiver<egui::ColorImage>,
    texture: Option<egui::TextureHandle>,
}

impl eframe::App for MirrorApp {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        if let Some(image) = self.frames.try_iter().last() {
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
}

/// Show length-prefixed JPEG frames from stdin until it closes.
pub fn run_window() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Freefall phone")
            .with_app_id("freefall-mirror")
            .with_inner_size([400.0, 866.0])
            .with_min_inner_size([200.0, 433.0])
            .with_active(false),
        ..Default::default()
    };
    let result = eframe::run_native(
        "freefall-mirror",
        options,
        Box::new(|cc| {
            let (send, frames) = channel();
            let ctx = cc.egui_ctx.clone();
            thread::spawn(move || {
                let mut input = std::io::stdin().lock();
                while let Ok(image) = read_frame(&mut input) {
                    if send.send(image).is_err() {
                        return;
                    }
                    ctx.request_repaint();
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
    async fn text_mode_accepts_replies_and_rejects_strokes() -> Result<()> {
        let renderer = text_replies();
        let text = json!({"type":"computer.ink","tool":"text1","text":"Hi","points":[[10,10]]});
        assert!(!renderer.apply(&text).await?.cleared);
        assert!(
            renderer
                .apply(&json!({"type":"annotations.clear"}))
                .await?
                .cleared
        );
        let pen = json!({"type":"computer.ink","tool":"pen","points":[[10,10],[20,20]]});
        assert!(renderer.apply(&pen).await.is_err());
        Ok(())
    }

    #[test]
    fn window_frames_are_length_checked() -> Result<()> {
        let jpeg = blank()?.into_jpeg_bytes()?;
        let mut packet = (jpeg.len() as u32).to_be_bytes().to_vec();
        packet.extend_from_slice(&jpeg);
        assert_eq!(
            read_frame(&mut packet.as_slice())?.resolution(),
            [540, 1170]
        );
        assert!(read_frame(&mut &packet[..40]).is_err());
        assert!(read_frame(&mut [0xff; 8].as_slice()).is_err());
        Ok(())
    }
}
