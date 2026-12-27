//! Zero-account click-through desktop ink overlay showcase (`--demo`).
//! Never reads `auth.json`, never contacts OpenAI, and never injects input.
#[cfg(not(windows))]
use std::env;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::{
    backend::Backend,
    ink::{Tone, View},
    options::{Mode, Options},
    protocol::Screen,
    renderer::Renderer,
    sandbox,
};

pub const DEMO_BANNER: &str = "Freefall Demo — click-through desktop ink (no account required)";
pub const DEMO_LABEL: &str = "Try clicking right through this overlay!";

#[derive(Clone, Debug)]
pub struct DemoStep {
    pub title: &'static str,
    pub status: Option<(&'static str, Tone)>,
    pub commands: Vec<Value>,
    pub hold: Duration,
}

fn clamp_x(x: i32, screen: Screen) -> i32 {
    let max_x = (screen.width as i32 - 20).max(20);
    x.clamp(20, max_x)
}

fn clamp_y(y: i32, screen: Screen) -> i32 {
    let max_y = (screen.height as i32 - 20).max(20);
    y.clamp(20, max_y)
}

fn pt(x: i32, y: i32, screen: Screen) -> Value {
    json!([clamp_x(x, screen), clamp_y(y, screen)])
}

/// Sample click-through ink overlay used by the native bar's "Test Overlay" action.
pub fn sample_overlay_commands(screen: Screen) -> Vec<Value> {
    sample_in_view(View {
        x: 0.,
        y: 0.,
        width: screen.width as f32,
        height: screen.height as f32,
        status: false,
    })
}

fn sample_in_view(view: View) -> Vec<Value> {
    let cx = view.x + view.width / 2.;
    let cy = view.y + view.height / 2.;
    let hw = (view.width / 5.).clamp(160., 260.).min(view.width * 0.4);
    let hh = (view.height / 8.).clamp(64., 100.).min(view.height * 0.4);
    vec![
        json!({
            "type": "computer.ink",
            "tool": "pen",
            "color": "cyan",
            "size": 5,
            "points": [
                [cx - hw, cy - hh],
                [cx + hw, cy - hh],
                [cx + hw, cy + hh],
                [cx - hw, cy + hh],
                [cx - hw, cy - hh],
            ],
        }),
        json!({
            "type": "computer.ink",
            "tool": "text1",
            "color": "cyan",
            "size": 26,
            "points": [[cx - hw + 24_f32.min(hw), cy - 18_f32.min(hh)]],
            "text": "freefall Overlay OK — click right through!",
        }),
    ]
}

/// Labels and outlines share the same transform as real annotations.
#[cfg(target_os = "linux")]
pub(crate) fn display_samples(layout: &crate::backend::x11::Layout) -> Vec<Value> {
    let colors = ["cyan", "orange", "green", "pink", "yellow", "purple"];
    let mut commands = Vec::new();
    for (i, output) in layout.regions.iter().enumerate() {
        let r = output.rect;
        let (x, y) = layout.video_point((r.x, r.y));
        let (right, bottom) = layout.video_point((r.x + r.width as i32, r.y + r.height as i32));
        let (w, h) = (right - x, bottom - y);
        let color = colors[i % colors.len()];
        // A few physical pixels of clearance keeps the whole stroke visible
        // at an outer edge or a shared seam, independently of video scale.
        let scale = f64::from(layout.screen.height) / f64::from(layout.bounds.height);
        let size = (w * 0.75 / (output.name.chars().count() as f64 + 1.0))
            .min(22.0 * scale)
            .min(h / 5.0);
        let margin = (5.0 * scale).max(1.5).min(w.min(h) * 0.25);
        commands.push(
            json!({"type":"annotations.rect", "color":color, "stroke_width":(3.0 * scale).max(2.0),
            "from":[x+margin,y+margin], "to":[right-margin,bottom-margin]}),
        );
        commands.push(
            json!({"type":"annotations.label", "text":output.name, "color":color,
            "size": size, "at":[x + w * 0.12, y + h * 0.45]}),
        );
    }
    commands
}

pub(crate) async fn draw_sample_overlay(renderer: &Renderer, screen: Screen) -> Result<()> {
    #[cfg(target_os = "linux")]
    if let Some(samples) = &renderer.x11_samples {
        renderer
            .apply(&Value::Array(samples.as_ref().clone()))
            .await?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if !renderer.wayland_views.is_empty() {
        for cmd in renderer
            .wayland_views
            .iter()
            .copied()
            .flat_map(sample_in_view)
        {
            renderer.apply(&cmd).await?;
        }
        return Ok(());
    }
    for cmd in sample_overlay_commands(screen) {
        renderer.apply(&cmd).await?;
    }
    Ok(())
}

/// Build the scripted ~9s demo command sequence scaled to `screen`.
pub fn script(screen: Screen) -> Vec<DemoStep> {
    let cx = screen.width as i32 / 2;
    let cy = screen.height as i32 / 2;
    let hw = ((screen.width as i32) / 4).clamp(200, 300);
    let hh = ((screen.height as i32) / 7).clamp(75, 110);

    let box_left = cx - hw;
    let box_right = cx + hw;
    let box_top = cy - hh;
    let box_bottom = cy + hh;

    let arrow_start = (box_left - 110, box_top - 75);
    let arrow_tip = (box_left - 12, box_top - 10);
    let head_a = (arrow_tip.0 - 30, arrow_tip.1 - 4);
    let head_b = (arrow_tip.0 - 14, arrow_tip.1 - 28);

    let underline_y = box_bottom + 36;
    let underline_left = box_left + 32;
    let underline_right = box_right - 32;

    vec![
        DemoStep {
            title: "Cyan outline box",
            status: Some((DEMO_BANNER, Tone::Info)),
            commands: vec![json!({
                "type": "computer.ink",
                "tool": "pen",
                "color": "cyan",
                "size": 6,
                "points": [
                    pt(box_left, box_top, screen),
                    pt(box_right, box_top, screen),
                    pt(box_right, box_bottom, screen),
                    pt(box_left, box_bottom, screen),
                    pt(box_left, box_top, screen),
                ],
            })],
            hold: Duration::from_millis(1600),
        },
        DemoStep {
            title: "Pointer arrow and click-through label",
            status: None,
            commands: vec![
                json!({
                    "type": "computer.ink",
                    "tool": "pen",
                    "color": "orange",
                    "size": 6,
                    "points": [
                        pt(arrow_start.0, arrow_start.1, screen),
                        pt(arrow_tip.0, arrow_tip.1, screen),
                    ],
                }),
                json!({
                    "type": "computer.ink",
                    "tool": "pen",
                    "color": "orange",
                    "size": 6,
                    "points": [
                        pt(head_a.0, head_a.1, screen),
                        pt(arrow_tip.0, arrow_tip.1, screen),
                        pt(head_b.0, head_b.1, screen),
                    ],
                }),
                json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "color": "cyan",
                    "size": 28,
                    "points": [pt(box_left + 22, cy - 20, screen)],
                    "text": DEMO_LABEL,
                }),
            ],
            hold: Duration::from_millis(2000),
        },
        DemoStep {
            title: "Multi-color highlight stroke",
            status: Some((
                "Freefall Demo — multi-color ink strokes & labels",
                Tone::Info,
            )),
            commands: vec![
                json!({
                    "type": "computer.ink",
                    "tool": "pen2",
                    "color": "green",
                    "size": 6,
                    "points": [
                        pt(underline_left, underline_y, screen),
                        pt(underline_right, underline_y, screen),
                    ],
                }),
                json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "color": "green",
                    "size": 22,
                    "points": [pt(underline_left + 12, underline_y + 18, screen)],
                    "text": "Zero account · Zero input injection",
                }),
            ],
            hold: Duration::from_millis(2000),
        },
        DemoStep {
            title: "Eraser clears pointer and highlight strokes",
            status: Some((
                "Freefall Demo — erasing strokes with tool: \"eraser\"",
                Tone::Warning,
            )),
            commands: vec![
                json!({
                    "type": "computer.ink",
                    "tool": "eraser",
                    "size": 52,
                    "points": [
                        pt(arrow_start.0 - 10, arrow_start.1 - 10, screen),
                        pt(arrow_tip.0 + 6, arrow_tip.1 + 4, screen),
                    ],
                }),
                json!({
                    "type": "computer.ink",
                    "tool": "eraser",
                    "size": 30,
                    "points": [
                        pt(underline_left - 12, underline_y, screen),
                        pt(underline_right + 12, underline_y, screen),
                    ],
                }),
            ],
            hold: Duration::from_millis(2000),
        },
        DemoStep {
            title: "Clear all annotations cleanly",
            status: Some((
                "Freefall Demo — cleared via annotations.clear. Exiting cleanly…",
                Tone::Info,
            )),
            commands: vec![json!({"type": "annotations.clear"})],
            hold: Duration::from_millis(1400),
        },
    ]
}

/// Report desktop preview failures instead of passing an invisible sandbox
/// preview when a requested Windows or X11 overlay cannot open.
pub async fn open_preview_renderer(opts: &Options) -> Result<(Renderer, Screen, bool)> {
    if opts.overlay() && !opts.mode.is_remote() {
        #[cfg(windows)]
        {
            let mut win_opts = opts.clone();
            win_opts.mode = Mode::Windows;
            win_opts.demo = true;
            win_opts.set_overlay(true);
            let backend = Backend::open(&win_opts).await?;
            let renderer = backend
                .renderer
                .ok_or_else(|| anyhow::anyhow!("Windows overlay unavailable"))?;
            return Ok((renderer, backend.screen, true));
        }
        #[cfg(not(windows))]
        if env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            || (cfg!(target_os = "linux") && env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()))
        {
            let mut linux_opts = opts.clone();
            linux_opts.mode = Mode::Linux;
            linux_opts.demo = true;
            linux_opts.set_overlay(true);
            match Backend::open(&linux_opts).await {
                Ok(backend) => {
                    if let Some(renderer) = backend.renderer {
                        return Ok((renderer, backend.screen, true));
                    }
                }
                // Never report a successful, invisible sandbox preview for a failed X11 test.
                #[cfg(target_os = "linux")]
                Err(e)
                    if crate::backend::capture::current_compositor()
                        == crate::backend::capture::Compositor::X11 =>
                {
                    return Err(e);
                }
                Err(_) => {}
            }
        }
    }
    let renderer = Renderer::sandbox(false)?;
    Ok((renderer, sandbox::SCREEN, false))
}

pub async fn run(opts: &Options) -> Result<()> {
    let (renderer, screen, desktop_overlay) = open_preview_renderer(opts).await?;
    let target = if desktop_overlay {
        format!(
            "Desktop click-through overlay ({}x{})",
            screen.width, screen.height
        )
    } else {
        format!("Sandbox renderer ({}x{})", screen.width, screen.height)
    };
    println!("[DEMO] {DEMO_BANNER}");
    println!("[DEMO] Renderer: {target} (press Ctrl+C to exit early)");

    let steps = script(screen);
    let playback = async {
        #[cfg(target_os = "linux")]
        if renderer.x11_samples.is_some() && opts.monitors() != crate::options::Monitors::Focused {
            draw_sample_overlay(&renderer, screen).await?;
            sleep(Duration::from_secs(3)).await;
            return Ok(());
        }
        for (idx, step) in steps.iter().enumerate() {
            println!("[DEMO] Step {}/{}: {}", idx + 1, steps.len(), step.title);
            if let Some((banner, tone)) = step.status {
                renderer.status(banner, tone).await?;
            }
            for cmd in &step.commands {
                renderer.apply(cmd).await?;
            }
            if !desktop_overlay {
                let frame = renderer.frame().await?;
                println!("[DEMO] Rendered sandbox frame ({} bytes JPEG)", frame.len());
            }
            sleep(step.hold).await;
        }
        Ok::<(), anyhow::Error>(())
    };

    let result = tokio::select! {
        res = playback => res,
        sig = crate::interrupt() => {
            println!("[DEMO] Interrupted, resetting overlay…");
            sig
        }
    };
    let _ = renderer.reset().await;
    println!("[DEMO] Clean shutdown complete.");
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ink::Ink, sandbox::Sandbox};
    use tiny_skia::Pixmap;

    fn ink_pixels(ink: &Ink, width: i32, height: i32) -> Result<Vec<u32>> {
        let mut pixmap = Pixmap::new(width as u32, height as u32)
            .ok_or_else(|| anyhow::anyhow!("Failed to allocate test pixmap"))?;
        ink.paint(&mut pixmap, width, height)?;
        Ok(pixmap
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&[r, g, b, a]| u32::from_be_bytes([a, r, g, b]))
            .collect())
    }

    fn non_zero_count(pixels: &[u32]) -> usize {
        pixels.iter().filter(|&&p| p != 0).count()
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_preview_does_not_hide_invalid_display_errors_in_the_sandbox() {
        use clap::Parser;
        let opts = Options::parse_from([
            "freefall",
            "--mode",
            "windows",
            "--demo",
            "--monitors",
            "missing-display-48052",
        ]);
        assert!(open_preview_renderer(&opts).await.is_err());
    }

    #[test]
    fn demo_script_executes_cleanly_on_sandbox_and_ink() -> Result<()> {
        let screen = sandbox::SCREEN;
        let steps = script(screen);
        assert_eq!(steps.len(), 5);

        let total: Duration = steps.iter().map(|s| s.hold).sum();
        assert!(
            total >= Duration::from_secs(8) && total <= Duration::from_secs(10),
            "expected 8..=10s showcase, got {total:?}"
        );

        let mut ink = Ink::new(screen.width, screen.height);
        let mut box_sandbox = Sandbox::new(false);
        let mut counts = Vec::new();

        for step in &steps {
            for cmd in &step.commands {
                ink.apply(cmd)?;
                box_sandbox.execute(cmd)?;
            }
            let px = ink_pixels(&ink, screen.width as i32, screen.height as i32)?;
            counts.push(non_zero_count(&px));
            let jpeg = box_sandbox.frame()?;
            assert!(jpeg.starts_with(&[0xff, 0xd8]));
        }

        // Step 1 draws the cyan box.
        assert!(counts[0] > 1_000, "cyan box should draw visible pixels");
        // Step 2 adds arrow + text1 label.
        assert!(counts[1] > counts[0], "arrow + label should add pixels");
        // Step 3 adds green underline + caption.
        assert!(counts[2] > counts[1], "highlight should add pixels");
        // Step 4 eraser removes arrow + green underline cleanly.
        assert!(counts[3] < counts[2], "eraser should remove strokes");
        // Step 5 annotations.clear removes all ink.
        assert_eq!(counts[4], 0, "annotations.clear must clear all ink");
        Ok(())
    }

    #[test]
    fn demo_script_scales_for_ultrawide_and_compact_screens() -> Result<()> {
        for (width, height) in [(1720, 720), (1920, 1080), (800, 600)] {
            let screen = Screen {
                width,
                height,
                ink: true,
            };
            let mut ink = Ink::new(width, height);
            for step in script(screen) {
                if let Some((text, tone)) = step.status {
                    ink.set_status(text.to_owned(), tone);
                }
                for cmd in step.commands {
                    ink.apply(&cmd)?;
                }
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_overlay_draws_on_each_output_even_when_the_center_is_in_a_gap() -> Result<()> {
        use crate::renderer::Request;
        let screen = Screen {
            width: 1280,
            height: 720,
            ink: true,
        };
        let (mut renderer, mut requests) = Renderer::channel();
        let left = View {
            x: 0.,
            y: 0.,
            width: 480.,
            height: 360.,
            status: true,
        };
        let right = View {
            x: 800.,
            y: 360.,
            status: false,
            ..left
        };
        renderer.wayland_views = [left, right].into();
        let mut ink = Ink::new(screen.width, screen.height);
        ink.set_text_areas(&renderer.wayland_views);
        let draw = async move { draw_sample_overlay(&renderer, screen).await };
        let apply = async {
            while let Some(Request::Apply(cmd, reply)) = requests.recv().await {
                reply
                    .send(ink.apply(&cmd).map(|_| Default::default()))
                    .unwrap();
            }
        };
        let (result, ()) = tokio::join!(draw, apply);
        result?;
        let pixels = ink_pixels(&ink, 1280, 720)?;
        let (top, bottom) = pixels.split_at(1280 * 360);
        assert!(non_zero_count(top) > 1000 && non_zero_count(bottom) > 1000);
        for row in top.as_chunks::<1280>().0 {
            assert_eq!(non_zero_count(&row[480..]), 0);
        }
        for row in bottom.as_chunks::<1280>().0 {
            assert_eq!(non_zero_count(&row[..800]), 0);
        }
        Ok(())
    }

    #[test]
    fn sample_overlay_commands_render_cleanly() -> Result<()> {
        let screen = sandbox::SCREEN;
        let mut ink = Ink::new(screen.width, screen.height);
        for cmd in sample_overlay_commands(screen) {
            ink.apply(&cmd)?;
        }
        let px = ink_pixels(&ink, screen.width as i32, screen.height as i32)?;
        assert!(non_zero_count(&px) > 1_000);
        Ok(())
    }
}
