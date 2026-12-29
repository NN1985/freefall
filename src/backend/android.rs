use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::{capture::Dimensions, keys};
use crate::{cursor::Cursor, process::run, protocol::Screen};

pub const SCREEN: Screen = Screen {
    width: 540,
    height: 1200,
    ink: false,
};

pub struct Android {
    cursor: Cursor,
    dimensions: Dimensions,
    drag: Option<Cursor>,
}

fn text_argument(text: &str) -> Result<String> {
    // adb shell joins arguments into a command on the device.
    ensure!(
        !text.is_empty()
            && text.chars().all(|c| c.is_ascii() && !c.is_control())
            && !text.contains("%s"),
        "ADB input text requires printable ASCII without %s"
    );
    Ok(format!(
        "'{}'",
        text.replace('\'', "'\\''").replace(' ', "%s")
    ))
}

/// Centers a swipe on the pointer, away from the edges that trigger system gestures.
fn scroll_endpoints(base: Cursor, dx: i32, dy: i32) -> (Cursor, Cursor) {
    let axis = |at: u32, delta: i32, size: u32| {
        if delta == 0 {
            return (at, at);
        }
        let margin = size / 10;
        let distance = delta.unsigned_abs().min(size - 2 * margin);
        let low = at
            .saturating_sub(distance / 2)
            .clamp(margin, size - margin - distance);
        if delta > 0 {
            (low, low + distance)
        } else {
            (low + distance, low)
        }
    };
    let (x, u) = axis(base.x, dx.saturating_mul(40), SCREEN.width);
    let (y, v) = axis(base.y, dy.saturating_mul(90), SCREEN.height);
    (Cursor { x, y }, Cursor { x: u, y: v })
}

impl Android {
    pub fn new(dimensions: Dimensions) -> Self {
        Self {
            cursor: Cursor::center(SCREEN),
            dimensions,
            drag: None,
        }
    }

    pub fn cancel_drag(&mut self) {
        self.drag = None;
    }

    pub(super) fn has_holds(&self) -> bool {
        self.drag.is_some()
    }

    fn size(&self) -> Result<(u32, u32)> {
        let dims = *self.dimensions.read().unwrap();
        ensure!(dims.0 > 0 && dims.1 > 0, "No device capture yet");
        Ok(dims)
    }

    async fn swipe(&self, start: Cursor, end: Cursor) -> Result<()> {
        ensure!(start != end, "Empty Android swipe");
        let size = self.size()?;
        let (x, y) = start.scale(SCREEN, size);
        let (u, v) = end.scale(SCREEN, size);
        run(
            "adb",
            &[
                "shell",
                "input",
                "swipe",
                &x.to_string(),
                &y.to_string(),
                &u.to_string(),
                &v.to_string(),
                "300",
            ],
        )
        .await?;
        Ok(())
    }

    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        // ADB accepts complete swipes. Keep the gesture local until release.
        let pending = self.drag.take();
        ensure!(
            pending.is_none() || matches!(kind, "computer.move" | "computer.release"),
            "Interrupted Android drag"
        );
        match kind {
            "computer.move" => {
                self.cursor = self.cursor.target(cmd, SCREEN)?;
                self.drag = pending;
            }
            "computer.click" | "computer.drag" => {
                ensure!(
                    cmd["button"].is_null() || cmd["button"] == "left",
                    "Expected a touchscreen gesture"
                );
                if kind == "computer.click" {
                    let target = self.cursor.target(cmd, SCREEN)?;
                    let (x, y) = target.scale(SCREEN, self.size()?);
                    run(
                        "adb",
                        &["shell", "input", "tap", &x.to_string(), &y.to_string()],
                    )
                    .await?;
                    self.cursor = target;
                } else {
                    let start = self.cursor.target(&cmd["from"], SCREEN)?;
                    let target = cmd.get("to").unwrap_or(cmd);
                    if target.get("x").is_some() || target.get("y").is_some() {
                        let end = start.target(target, SCREEN)?;
                        self.swipe(start, end).await?;
                        self.cursor = end;
                    } else {
                        self.cursor = start;
                        self.drag = Some(start);
                    }
                }
            }
            "computer.release" => {
                if let Some(start) = pending {
                    self.swipe(start, self.cursor).await?;
                }
            }
            "computer.scroll" => {
                let (dx, dy) = keys::scroll(cmd);
                let base = if cmd.get("x").is_some() || cmd.get("y").is_some() {
                    let target = self.cursor.target(cmd, SCREEN)?;
                    self.cursor = target;
                    target
                } else {
                    self.cursor
                };
                let (start, end) = scroll_endpoints(base, dx, dy);
                self.swipe(start, end).await?;
            }
            "computer.press" if cmd["key"].is_string() && cmd["character"].is_null() => {
                let code = match cmd["key"].as_str().unwrap_or_default() {
                    "enter" | "return" => "66",
                    "backspace" => "67",
                    "escape" => "4",
                    "home" => "3",
                    "space" => "62",
                    "tab" => "61",
                    "up" => "19",
                    "down" => "20",
                    "left" => "21",
                    "right" => "22",
                    _ => bail!("Unsupported Android key"),
                };
                run("adb", &["shell", "input", "keyevent", code]).await?;
            }
            "computer.text" | "computer.press" => {
                let text = cmd["text"]
                    .as_str()
                    .or_else(|| cmd["character"].as_str())
                    .context("Missing Android text")?;
                run("adb", &["shell", "input", "text", &text_argument(text)?]).await?;
            }
            _ => bail!("Unsupported Android command: {kind}"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adb_input_is_one_literal_shell_argument() -> Result<()> {
        assert_eq!(text_argument("isn't $5")?, "'isn'\\''t%s$5'");
        assert!(text_argument("line\nbreak").is_err());
        assert!(text_argument("é").is_err());
        Ok(())
    }

    #[test]
    fn scroll_swipes_stay_clear_of_the_screen_edges() {
        let (left, right) = (SCREEN.width / 10, SCREEN.width - SCREEN.width / 10);
        let (top, bottom) = (SCREEN.height / 10, SCREEN.height - SCREEN.height / 10);
        for base in [Cursor { x: 0, y: 0 }, Cursor::center(SCREEN)] {
            let (start, end) = scroll_endpoints(base, 100, -100);
            assert_eq!(start, Cursor { x: left, y: bottom });
            assert_eq!(end, Cursor { x: right, y: top });
        }
        let center = Cursor::center(SCREEN);
        let (start, end) = scroll_endpoints(center, 0, 1);
        assert_eq!((start.x, end.x), (center.x, center.x));
        assert_eq!((start.y, end.y), (center.y - 45, center.y + 45));
    }
}
