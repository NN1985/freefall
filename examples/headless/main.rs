//! Wayland acceptance tests. The live path is opt-in and restricted to an isolated display.
#[cfg(target_os = "linux")]
mod recording;
#[cfg(target_os = "linux")]
mod voice;

#[cfg(not(target_os = "linux"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("The headless Sway acceptance harness is only supported on Linux");
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    linux::run()
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{recording, voice};
    use std::{
        env,
        fs::{self, File},
        io::{Cursor, Write},
        os::unix::fs::FileTypeExt,
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    use anyhow::{Context, Result, bail, ensure};
    use clap::{Parser, ValueEnum};
    use freefall::options::{chrome, executable};
    use image::{
        DynamicImage, GrayImage, ImageFormat, Luma, Rgb, RgbImage,
        imageops::{self, FilterType},
    };
    use recording::ScreenRecorder;
    use rustix::process::{Pid, Signal, kill_process};
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        process::{Child as TokioChild, ChildStdin, Command as TokioCommand},
        time::{sleep, timeout},
    };
    use voice::{VirtualAudio, output_with_timeout, run_status_timeout, stop};

    const MOUSEPAD_PROMPT: &str = concat!(
        "Open Mousepad. Type exactly \"Freefall is running\" into its empty document. ",
        "Draw a cyan rectangular outline around that line and add a separate large cyan ink label ",
        "NATIVE below it. Leave the drawing on screen."
    );
    const GALCULATOR_PROMPT: &str = concat!(
        "Open Galculator. Use the keyboard to calculate 17 times 6. After the answer is visible, ",
        "draw a cyan rectangular outline around the calculator's display ",
        "and add a separate large cyan ink label TOTAL below it. Leave the drawing on screen."
    );

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum WebCase {
        Reply,
        Guide,
        Browse,
        Haiku,
        Todo,
        Plot,
    }

    impl WebCase {
        fn as_str(self) -> &'static str {
            match self {
                Self::Reply => "reply",
                Self::Guide => "guide",
                Self::Browse => "browse",
                Self::Haiku => "haiku",
                Self::Todo => "todo",
                Self::Plot => "plot",
            }
        }

        fn urls(self) -> Result<Vec<String>> {
            Ok(match self {
                Self::Reply | Self::Guide => vec!["https://en.wikipedia.org/wiki/Saturn".into()],
                Self::Browse => vec!["https://www.wikipedia.org/".into()],
                Self::Haiku => {
                    let verse = Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/verse.html")
                        .canonicalize()
                        .context("resolving tests/verse.html")?;
                    vec![
                        "https://en.wikipedia.org/wiki/Mount_Fuji".into(),
                        format!("file://{}", verse.display()),
                    ]
                }
                Self::Todo => vec!["https://todomvc.com/examples/react/dist/".into()],
                Self::Plot => vec!["https://www.desmos.com/calculator".into()],
            })
        }

        fn prompt(self) -> &'static str {
            match self {
                Self::Reply => "What planet is this page about? Tell me one quick fact about it.",
                Self::Guide => concat!(
                    "Write the word Rings, in all capital letters, directly below the photo of the planet. ",
                    "Use large bright cyan lettering. Also draw a bright cyan rectangle around the photo."
                ),
                Self::Browse => concat!(
                    "Use Chrome. On Wikipedia's home page search for Saturn and go to the article about the planet. ",
                    "Find the link in that article to Titan, its largest moon. Ctrl-click that link to open it in a new ",
                    "tab and switch to that tab. Click the main photo of Titan to enlarge it. ",
                    "Leave the large moon photo visible and hang up. Stay on Wikipedia."
                ),
                Self::Haiku => concat!(
                    "Use the two open browser windows. Select just the main article heading on Wikipedia on the left by ",
                    "dragging across it. Copy it with Ctrl+C and paste with Ctrl+V into the title field on the right. ",
                    "Do not type the title manually. Write your own vivid 5-7-5 English haiku about the subject in the ",
                    "poem field, exactly three short lines. Then change the font to Serif, center the text and hang up. ",
                    "Leave the finished page visible."
                ),
                Self::Todo => concat!(
                    "In this TodoMVC demo, add three separate tasks in this order: Pack the tent, Find a trail, ",
                    "Watch the sunrise. Check off the first two and click Active to show just the remaining task. ",
                    "Then click All again to display the whole list and hang up."
                ),
                Self::Plot => concat!(
                    "In the open Desmos graphing calculator use the expression list to plot a big smiley face with ",
                    "a circular head, two circular eyes and an upward-curving smile. Use equations with domain ",
                    "restrictions as needed. Fit it nicely in view. Do not save or log in. When finished, hang up."
                ),
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum PaintCase {
        House,
        Lake,
    }

    impl PaintCase {
        fn prompt(self) -> &'static str {
            match self {
                Self::House => {
                    "Draw a simple colorful house with a triangular red roof, a blue door, two windows and a yellow sun."
                }
                Self::Lake => concat!(
                    "Draw a colorful landscape filling the canvas. Include turquoise water along the bottom, two green ",
                    "mountains with white snowcaps, a yellow sun, and a little red sailboat with a white sail in the ",
                    "foreground. Use bold filled colors. No text."
                ),
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum TransportArg {
        Chrome,
        Rust,
    }

    impl TransportArg {
        fn as_str(self) -> &'static str {
            match self {
                Self::Chrome => "chrome",
                Self::Rust => "rust",
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
    enum AppCase {
        Mousepad,
        Galculator,
    }

    impl AppCase {
        fn as_str(self) -> &'static str {
            match self {
                Self::Mousepad => "mousepad",
                Self::Galculator => "galculator",
            }
        }
    }

    fn app_id(app: &str) -> Result<&'static str> {
        match app {
            "mousepad" => Ok("org.xfce.mousepad"),
            "galculator" => Ok("galculator"),
            "kolourpaint" => Ok("org.kde.kolourpaint"),
            other => bail!("Unknown app {other}"),
        }
    }

    fn app_prompt(app: &str) -> Option<&'static str> {
        match app {
            "mousepad" => Some(MOUSEPAD_PROMPT),
            "galculator" => Some(GALCULATOR_PROMPT),
            _ => None,
        }
    }

    fn title_case(word: &str) -> String {
        let mut chars = word.chars();
        match chars.next() {
            None => String::new(),
            Some(first) => first.to_uppercase().chain(chars).collect(),
        }
    }

    fn default_binary() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/freefall")
    }

    #[derive(Parser)]
    #[command(
        about = "Wayland acceptance tests. The live path is opt-in and restricted to an isolated display."
    )]
    struct Args {
        /// Use a real, metered Skydive session per case
        #[arg(long)]
        live: bool,
        /// Send three typed tasks across two apps in one session
        #[arg(long)]
        conversation: bool,
        /// Use a virtual mic and record the private readback sink
        #[arg(long)]
        voice: bool,
        /// Save screen.mp4 and timestamped frames of the private desktop
        #[arg(long)]
        record: bool,
        /// Use disposable browser windows on the private display
        #[arg(long, value_enum)]
        web: Option<WebCase>,
        /// Draw inside KolourPaint with annotations disabled
        #[arg(long, value_enum, num_args = 0..=1, default_missing_value = "house")]
        paint: Option<PaintCase>,
        #[arg(long, value_enum, default_value_t = TransportArg::Rust)]
        transport: TransportArg,
        #[arg(long, value_enum)]
        case: Option<AppCase>,
        #[arg(long, default_value_t = 1)]
        repeat: usize,
        #[arg(long)]
        timeout: Option<f64>,
        /// Test an installed freefall executable
        #[arg(long, default_value_os_t = default_binary())]
        binary: PathBuf,
        /// Parent directory for private logs and screenshots
        #[arg(long)]
        artifacts: Option<PathBuf>,
        #[arg(long, hide = true, num_args = 2)]
        child: Option<Vec<String>>,
    }

    impl Args {
        fn timeout_secs(&self) -> f64 {
            self.timeout.unwrap_or_else(|| {
                if self.paint.is_some() || self.web.is_some() {
                    50.0
                } else if self.conversation || self.voice {
                    30.0
                } else {
                    20.0
                }
            })
        }

        fn validate_and_resolve(&self) -> Result<Option<String>> {
            let mut selected = self.case.map(|c| c.as_str().to_owned());
            if let Some(web) = self.web {
                ensure!(
                    self.live
                        && self.transport == TransportArg::Rust
                        && !self.conversation
                        && !self.voice
                        && self.case.is_none()
                        && self.paint.is_none(),
                    "--web requires a standalone --live Rust session"
                );
                selected = Some(web.as_str().to_owned());
            }
            if self.paint.is_some() {
                ensure!(
                    self.live
                        && self.transport == TransportArg::Rust
                        && !self.conversation
                        && !self.voice
                        && self.case.is_none(),
                    "--paint requires a standalone --live Rust session"
                );
                selected = Some("kolourpaint".into());
            }
            if self.conversation {
                ensure!(
                    self.live
                        && self.transport == TransportArg::Rust
                        && !self.voice
                        && self.case.is_none(),
                    "--conversation requires --live with Rust and without --voice or --case"
                );
                selected = Some("conversation".into());
            }
            if self.voice {
                ensure!(
                    self.live
                        && self.transport == TransportArg::Rust
                        && self.case != Some(AppCase::Mousepad),
                    "--voice requires --live with the Rust calculator case"
                );
                selected = Some("galculator".into());
            }
            let t = self.timeout_secs();
            ensure!(
                self.repeat >= 1 && t > 0.0 && t <= 120.0,
                "Use a positive repeat count and a timeout of at most 120 seconds"
            );
            Ok(selected)
        }
    }

    fn wait_for<T>(
        mut condition: impl FnMut() -> Option<T>,
        message: &str,
        timeout_secs: f64,
    ) -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs);
        while Instant::now() < deadline {
            if let Some(result) = condition() {
                return Ok(result);
            }
            thread::sleep(Duration::from_millis(50));
        }
        bail!("{message}")
    }

    fn find_matching_socket(dir: &Path, predicate: impl Fn(&str) -> bool) -> Option<PathBuf> {
        fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            (predicate(&name) && fs::metadata(&path).is_ok_and(|m| m.file_type().is_socket()))
                .then_some(path)
        })
    }

    struct Desktop {
        wayland_display: String,
        swaysock: String,
        server: Child,
    }

    impl Desktop {
        fn start(output: &Path) -> Result<Self> {
            let home = PathBuf::from(env::var("HOME")?);
            let config = home.join("sway.conf");
            fs::write(
                &config,
                "xwayland disable\noutput * mode 1280x720\nseat seat0 fallback true\n",
            )?;
            let log = File::create(output.join("sway.log"))?;
            let log_err = log.try_clone()?;
            let server = Command::new("sway")
                .arg("-c")
                .arg(&config)
                .stdin(Stdio::null())
                .stdout(Stdio::from(log))
                .stderr(Stdio::from(log_err))
                .spawn()
                .context("starting headless sway")?;
            let pid = server.id();
            let mut desktop = Self {
                wayland_display: String::new(),
                swaysock: String::new(),
                server,
            };

            let wayland = wait_for(
                || find_matching_socket(&home, |name| name.starts_with("wayland-")),
                "No display",
                4.0,
            )?;
            let ipc_suffix = format!(".{pid}.sock");
            let ipc = wait_for(
                || {
                    find_matching_socket(&home, |name| {
                        name.starts_with("sway-ipc.") && name.ends_with(&ipc_suffix)
                    })
                },
                "No Sway socket",
                4.0,
            )?;
            desktop.wayland_display = wayland
                .file_name()
                .context("wayland socket name")?
                .to_string_lossy()
                .into_owned();
            desktop.swaysock = ipc.to_string_lossy().into_owned();

            ensure!(
                fs::metadata(&ipc).is_ok_and(|m| m.file_type().is_socket())
                    && Path::new(&env::var("XDG_RUNTIME_DIR")?) == home,
                "Unexpected socket"
            );
            ensure!(
                [
                    "DISPLAY",
                    "HYPRLAND_INSTANCE_SIGNATURE",
                    "NIRI_SOCKET",
                    "UMBRIEL_SOCKET",
                    "WAYLAND_SOCKET"
                ]
                .into_iter()
                .all(|key| env::var_os(key).is_none()),
                "Host display detected"
            );
            ensure!(
                env::var("YDOTOOL_SOCKET")? == home.join("blocked").to_string_lossy(),
                "Host input enabled"
            );
            let outputs = desktop.sway("get_outputs")?;
            let names: Vec<&str> = outputs
                .as_array()
                .context("get_outputs array")?
                .iter()
                .filter_map(|o| o["name"].as_str())
                .collect();
            ensure!(
                names == ["HEADLESS-1"],
                "Refusing input outside private display"
            );
            Ok(desktop)
        }

        fn env_pairs(&self) -> Vec<(String, String)> {
            vec![
                ("WAYLAND_DISPLAY".into(), self.wayland_display.clone()),
                ("SWAYSOCK".into(), self.swaysock.clone()),
            ]
        }

        fn apply_env(&self, cmd: &mut Command) {
            cmd.env("WAYLAND_DISPLAY", &self.wayland_display)
                .env("SWAYSOCK", &self.swaysock);
        }

        fn apply_tokio_env(&self, cmd: &mut TokioCommand) {
            cmd.env("WAYLAND_DISPLAY", &self.wayland_display)
                .env("SWAYSOCK", &self.swaysock);
        }

        fn run(&self, program: &str, args: &[&str]) -> Result<Vec<u8>> {
            let mut cmd = Command::new(program);
            cmd.args(args);
            self.apply_env(&mut cmd);
            output_with_timeout(&mut cmd, Duration::from_secs(4), None)
        }

        fn sway(&self, command: &str) -> Result<Value> {
            let raw = self.run("swaymsg", &["-r", "-t", command])?;
            Ok(serde_json::from_slice(&raw)?)
        }

        fn windows(&self) -> Result<Vec<Value>> {
            let mut found = Vec::new();
            let mut stack = vec![self.sway("get_tree")?];
            while let Some(node) = stack.pop() {
                if node["visible"].as_bool() == Some(true)
                    && node["pid"].as_i64().is_some_and(|p| p > 0)
                {
                    found.push(node.clone());
                }
                if let Some(children) = node["nodes"].as_array() {
                    stack.extend(children.iter().cloned());
                }
                if let Some(floating) = node["floating_nodes"].as_array() {
                    stack.extend(floating.iter().cloned());
                }
            }
            Ok(found)
        }

        fn find_app(&self, app: &str) -> Option<i64> {
            let target = app_id(app).ok()?;
            self.windows().ok()?.into_iter().find_map(|w| {
                (w["app_id"].as_str() == Some(target))
                    .then(|| w["pid"].as_i64())
                    .flatten()
            })
        }

        fn capture(&self) -> Result<RgbImage> {
            let raw = self.run("grim", &["-"])?;
            Ok(image::load_from_memory(&raw)?.to_rgb8())
        }
    }

    impl Drop for Desktop {
        fn drop(&mut self) {
            if self.server.try_wait().ok().flatten().is_some() {
                return;
            }
            if let Some(pid) = Pid::from_raw(self.server.id() as i32) {
                let _ = kill_process(pid, Signal::TERM);
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if self.server.try_wait().ok().flatten().is_some() {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.server.kill();
            let _ = self.server.wait();
        }
    }

    // --- Image helpers mirroring Pillow operations ---

    fn cyan(img: &RgbImage) -> GrayImage {
        GrayImage::from_fn(img.width(), img.height(), |x, y| {
            let [r, g, b] = img.get_pixel(x, y).0;
            let val = g.min(b).saturating_sub(r);
            Luma([if val > 110 { 255 } else { 0 }])
        })
    }

    fn crop_gray(img: &GrayImage, left: i32, top: i32, right: i32, bottom: i32) -> GrayImage {
        let x1 = left.clamp(0, img.width() as i32) as u32;
        let y1 = top.clamp(0, img.height() as i32) as u32;
        let x2 = right.clamp(0, img.width() as i32) as u32;
        let y2 = bottom.clamp(0, img.height() as i32) as u32;
        if x2 <= x1 || y2 <= y1 {
            return GrayImage::new(0, 0);
        }
        imageops::crop_imm(img, x1, y1, x2 - x1, y2 - y1).to_image()
    }

    fn crop_rgb(img: &RgbImage, left: i32, top: i32, right: i32, bottom: i32) -> RgbImage {
        let x1 = left.clamp(0, img.width() as i32) as u32;
        let y1 = top.clamp(0, img.height() as i32) as u32;
        let x2 = right.clamp(0, img.width() as i32) as u32;
        let y2 = bottom.clamp(0, img.height() as i32) as u32;
        if x2 <= x1 || y2 <= y1 {
            return RgbImage::new(0, 0);
        }
        imageops::crop_imm(img, x1, y1, x2 - x1, y2 - y1).to_image()
    }

    fn bbox_gray(img: &GrayImage) -> Option<(u32, u32, u32, u32)> {
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        for (x, y, px) in img.enumerate_pixels() {
            if px.0[0] != 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x + 1);
                max_y = max_y.max(y + 1);
            }
        }
        (min_x < u32::MAX).then_some((min_x, min_y, max_x, max_y))
    }

    fn bbox_rgb(img: &RgbImage) -> Option<(u32, u32, u32, u32)> {
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        for (x, y, px) in img.enumerate_pixels() {
            if px.0 != [0, 0, 0] {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x + 1);
                max_y = max_y.max(y + 1);
            }
        }
        (min_x < u32::MAX).then_some((min_x, min_y, max_x, max_y))
    }

    fn difference_rgb(a: &RgbImage, b: &RgbImage) -> RgbImage {
        RgbImage::from_fn(a.width(), a.height(), |x, y| {
            let p = a.get_pixel(x, y).0;
            let q = b.get_pixel(x, y).0;
            Rgb([
                p[0].abs_diff(q[0]),
                p[1].abs_diff(q[1]),
                p[2].abs_diff(q[2]),
            ])
        })
    }

    fn darker_rgb(a: &RgbImage, b: &RgbImage) -> RgbImage {
        RgbImage::from_fn(a.width(), a.height(), |x, y| {
            let p = a.get_pixel(x, y).0;
            let q = b.get_pixel(x, y).0;
            Rgb([p[0].min(q[0]), p[1].min(q[1]), p[2].min(q[2])])
        })
    }

    fn rgb_to_luma(img: &RgbImage) -> GrayImage {
        DynamicImage::ImageRgb8(img.clone()).to_luma8()
    }

    fn invert_gray(img: &GrayImage) -> GrayImage {
        GrayImage::from_fn(img.width(), img.height(), |x, y| {
            Luma([255 - img.get_pixel(x, y).0[0]])
        })
    }

    fn projection_gray(img: &GrayImage) -> (Vec<bool>, Vec<bool>) {
        let mut cols = vec![false; img.width() as usize];
        let mut rows = vec![false; img.height() as usize];
        for (x, y, px) in img.enumerate_pixels() {
            if px.0[0] != 0 {
                cols[x as usize] = true;
                rows[y as usize] = true;
            }
        }
        (cols, rows)
    }

    fn autocontrast(img: &GrayImage, cutoff_percent: u64) -> GrayImage {
        let mut hist = [0u64; 256];
        for px in img.pixels() {
            hist[px.0[0] as usize] += 1;
        }
        let total: u64 = hist.iter().sum();
        if total == 0 {
            return img.clone();
        }
        let cut = (total * cutoff_percent) / 100;
        let mut lo = 0usize;
        let mut acc = 0u64;
        for (i, &count) in hist.iter().enumerate() {
            acc += count;
            if acc > cut {
                lo = i;
                break;
            }
        }
        let mut hi = 255usize;
        let mut acc = 0u64;
        for (i, &count) in hist.iter().enumerate().rev() {
            acc += count;
            if acc > cut {
                hi = i;
                break;
            }
        }
        if hi <= lo {
            return img.clone();
        }
        let scale = 255.0 / (hi - lo) as f64;
        GrayImage::from_fn(img.width(), img.height(), |x, y| {
            let v = img.get_pixel(x, y).0[0] as f64;
            let mapped = ((v - lo as f64) * scale).round().clamp(0.0, 255.0) as u8;
            Luma([mapped])
        })
    }

    fn ocr(img: &GrayImage, mode: u8) -> Result<String> {
        let w = img.width() + 20;
        let h = img.height() + 20;
        let mut expanded = GrayImage::from_pixel(w, h, Luma([255]));
        imageops::overlay(&mut expanded, img, 10, 10);
        let scaled = imageops::resize(&expanded, w * 3, h * 3, FilterType::CatmullRom);
        let mut buf = Cursor::new(Vec::new());
        DynamicImage::ImageLuma8(scaled).write_to(&mut buf, ImageFormat::Png)?;

        let mode_str = mode.to_string();
        let mut cmd = Command::new("tesseract");
        cmd.args(["stdin", "stdout", "--psm", &mode_str])
            .stderr(Stdio::null());
        let text = output_with_timeout(&mut cmd, Duration::from_secs(5), Some(&buf.into_inner()))?;
        Ok(String::from_utf8(text)?
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "))
    }

    fn ink_point(value: &Value, last: Option<[f64; 2]>) -> Result<[f64; 2]> {
        // Decode trace coordinates independently of the renderer under test.
        let axes: [Value; 2] = if let Some(s) = value.as_str() {
            let mut parts = s.split(',');
            let x = parts.next().context("missing x")?.to_owned();
            let y = parts.next().context("missing y")?.to_owned();
            [Value::String(x), Value::String(y)]
        } else if let Some(obj) = value.as_object() {
            [
                obj.get("x").context("missing x")?.clone(),
                obj.get("y").context("missing y")?.clone(),
            ]
        } else if let Some(arr) = value.as_array() {
            ensure!(arr.len() == 2, "point must have 2 elements");
            [arr[0].clone(), arr[1].clone()]
        } else {
            bail!("unsupported point format: {value}");
        };

        let mut point = [0.0; 2];
        for (i, axis) in axes.iter().enumerate() {
            let (relative, raw) = if let Some(obj) = axis.as_object() {
                if let Some(v) = obj.get("relative") {
                    (true, v)
                } else {
                    (false, obj.get("absolute").context("missing absolute")?)
                }
            } else {
                let rel = axis
                    .as_str()
                    .is_some_and(|s| s.trim().starts_with('+') || s.trim().starts_with('-'));
                (rel, axis)
            };
            let num = if let Some(f) = raw.as_f64() {
                f
            } else if let Some(s) = raw.as_str() {
                s.trim().parse::<f64>()?
            } else {
                bail!("unsupported axis value: {raw}");
            };
            let base = if relative {
                last.context("relative coordinate without prior point")?[i]
            } else {
                0.0
            };
            point[i] = num + base;
        }
        Ok(point)
    }

    fn check_box(mask: &GrayImage, points: &[Value]) -> Result<(f64, f64, f64, f64)> {
        let mut coords = Vec::with_capacity(points.len());
        for value in points {
            let prev = coords.last().copied();
            coords.push(ink_point(value, prev)?);
        }
        let left = coords.iter().map(|p| p[0]).fold(f64::INFINITY, f64::min);
        let right = coords
            .iter()
            .map(|p| p[0])
            .fold(f64::NEG_INFINITY, f64::max);
        let top = coords.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
        let bottom = coords
            .iter()
            .map(|p| p[1])
            .fold(f64::NEG_INFINITY, f64::max);
        ensure!(
            right - left > 60.0 && bottom - top > 12.0,
            "Outline too small"
        );

        let corners = [
            (left, top),
            (right, top),
            (right, bottom),
            (left, bottom),
            (left, top),
        ];
        for pair in corners.windows(2) {
            let (x, y) = pair[0];
            let (ex, ey) = pair[1];
            let mut hits = 0usize;
            for step in 1..20 {
                let xx = (x + step as f64 * (ex - x) / 20.0).round() as i32;
                let yy = (y + step as f64 * (ey - y) / 20.0).round() as i32;
                if bbox_gray(&crop_gray(mask, xx - 4, yy - 4, xx + 5, yy + 5)).is_some() {
                    hits += 1;
                }
            }
            ensure!(
                hits >= 15,
                "Missing side from ({x}, {y}) to ({ex}, {ey}) ({hits}/19)"
            );
        }
        Ok((left, top, right, bottom))
    }

    fn check_text_pixels(region: &GrayImage, expected: &str) -> Result<()> {
        let (x1, y1, x2, y2) = bbox_gray(region).context("No visible label")?;
        let cropped = crop_gray(region, x1 as i32, y1 as i32, x2 as i32, y2 as i32);
        let actual = ocr(&invert_gray(&cropped), 7)?;
        ensure!(
            actual.eq_ignore_ascii_case(expected),
            "Expected label {expected:?}, OCR saw {actual:?}"
        );
        println!("Verified label {actual:?} on screen");
        Ok(())
    }

    fn check_label(mask: &GrayImage, label: &Value, expected: &str) -> Result<()> {
        let pts = label["points"].as_array().context("missing label points")?;
        let [fx, fy] = ink_point(&pts[0], None)?;
        let x = fx.round() as i32;
        let y = fy.round() as i32;
        let size = label["size"].as_f64().context("missing label size")? as i32;
        let region = crop_gray(
            mask,
            (x - 5).max(0),
            y.max(0),
            (x + size * (expected.len() as i32 + 1)).min(mask.width() as i32),
            (y + 2 * size).min(mask.height() as i32),
        );
        check_text_pixels(&region, expected)
    }

    fn read_line(frame: &RgbImage) -> Result<String> {
        // Exclude the blinking caret at either end of the fixture's first line.
        let cropped = crop_rgb(frame, 6, 57, 176, 76);
        let line = GrayImage::from_fn(cropped.width(), cropped.height(), |x, y| {
            let b = cropped.get_pixel(x, y).0[2];
            Luma([if b < 128 { 0 } else { 255 }])
        });
        ocr(&line, 7)
    }

    fn read_result(frame: &RgbImage) -> Result<String> {
        let cropped = crop_rgb(frame, 1100, 61, 1265, 103);
        ocr(&rgb_to_luma(&cropped), 7)
    }

    // --- Offline replay driver ---

    struct ReplayClient {
        child: TokioChild,
        stdin: Option<ChildStdin>,
        stdout: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    }

    impl ReplayClient {
        fn spawn(desktop: &Desktop, args: &[&str]) -> Result<Self> {
            let exe = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/examples/replay");
            let mut cmd = TokioCommand::new(exe);
            cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped());
            desktop.apply_tokio_env(&mut cmd);
            let mut child = cmd.spawn().context("starting replay example")?;
            let stdin = child.stdin.take();
            let stdout = BufReader::new(child.stdout.take().context("replay stdout")?).lines();
            Ok(Self {
                child,
                stdin,
                stdout,
            })
        }

        async fn perform(&mut self, command: Value) -> Result<()> {
            let line = format!("{command}\n");
            let stdin = self.stdin.as_mut().context("replay stdin closed")?;
            stdin.write_all(line.as_bytes()).await?;
            stdin.flush().await?;

            timeout(Duration::from_secs(15), async {
                while let Some(out) = self.stdout.next_line().await? {
                    if out.starts_with('{') {
                        let result: Value = serde_json::from_str(&out)?;
                        ensure!(
                            result["ok"].as_bool() == Some(true),
                            "{command}: {}",
                            result["error"].as_str().unwrap_or("unknown error")
                        );
                        return Ok(());
                    }
                    println!("{out}");
                }
                bail!("Replay exited before replying to {command}")
            })
            .await
            .context("Replay command timed out")?
        }

        async fn close(mut self) -> Result<()> {
            self.stdin.take();
            match timeout(Duration::from_secs(4), self.child.wait()).await {
                Ok(res) => {
                    ensure!(res?.success(), "Replay failed");
                    Ok(())
                }
                Err(_) => {
                    let _ = self.child.kill().await;
                    let _ = self.child.wait().await;
                    bail!("Replay did not exit on EOF")
                }
            }
        }
    }

    async fn offline(desktop: &Desktop, output: &Path) -> Result<()> {
        let box_cmd = json!({
            "type": "computer.ink",
            "tool": "pen",
            "color": "cyan",
            "size": 6,
            "points": ["156,288", "464,288", "464,436", "156,436", "156,288"],
        });
        let label_cmd = json!({
            "type": "computer.ink",
            "tool": "text1",
            "color": "cyan",
            "size": 28,
            "points": ["160,210"],
            "text": "Hello World",
        });

        {
            let mut replay = ReplayClient::spawn(desktop, &[])?;
            for (i, app) in ["mousepad", "galculator"].into_iter().enumerate() {
                let ws = (i + 1).to_string();
                desktop.run("swaymsg", &["workspace", &ws])?;
                replay
                    .perform(json!({"type": "computer.hotkey", "name": "spotlight"}))
                    .await?;
                replay
                    .perform(json!({"type": "computer.hotkey", "name": "spotlight"}))
                    .await?;
                replay
                    .perform(json!({"type": "computer.text", "text": title_case(app)}))
                    .await?;
                replay
                    .perform(json!({"type": "computer.press", "key": "enter"}))
                    .await?;
                let pid = wait_for(
                    || desktop.find_app(app),
                    &format!("{app} window never appeared"),
                    4.0,
                )?;
                println!("Verified {app} window, pid {pid}");

                if app == "mousepad" {
                    replay
                        .perform(json!({"type": "computer.text", "text": "Freefall is running"}))
                        .await?;
                    sleep(Duration::from_millis(200)).await;
                    let image = desktop.capture()?;
                    image.save(output.join("typing.png"))?;
                    let line = read_line(&image)?;
                    ensure!(
                        line == "Freefall is running",
                        "Unexpected typed line {line:?}"
                    );

                    replay
                    .perform(json!({"type": "computer.move", "x": {"absolute": 6}, "y": {"absolute": 66}}))
                    .await?;
                    replay
                        .perform(json!({"type": "computer.drag", "button": "left"}))
                        .await?;
                    for x in [50, 100, 150, 215] {
                        replay
                        .perform(json!({"type": "computer.move", "x": {"absolute": x}, "y": {"absolute": 66}}))
                        .await?;
                    }
                    replay.perform(json!({"type": "computer.release"})).await?;
                    replay
                        .perform(json!({"type": "computer.text", "text": "Freefall is working"}))
                        .await?;
                    sleep(Duration::from_millis(150)).await;
                    let edited = desktop.capture()?;
                    edited.save(output.join("drag.png"))?;
                    let line = read_line(&edited)?;
                    ensure!(
                        line == "Freefall is working",
                        "Drag did not select text, saw {line:?}"
                    );

                    let doc: String = (1..58).map(|n| format!("\nDocument line {n:02}")).collect();
                    replay
                        .perform(json!({"type": "computer.text", "text": doc}))
                        .await?;
                    replay
                        .perform(json!({"type": "computer.hold", "key": "ctrl"}))
                        .await?;
                    replay
                        .perform(json!({"type": "computer.press", "key": "home"}))
                        .await?;
                    replay.perform(json!({"type": "computer.release"})).await?;
                    sleep(Duration::from_millis(300)).await;
                    ensure!(
                        read_line(&desktop.capture()?)? == "Freefall is working",
                        "Could not return to top with Ctrl+Home"
                    );

                    replay
                        .perform(json!({"type": "computer.scroll", "dy": -240, "dx": 0}))
                        .await?;
                    sleep(Duration::from_millis(400)).await;
                    let scrolled = desktop.capture()?;
                    scrolled.save(output.join("scroll.png"))?;
                    ensure!(
                        read_line(&scrolled)? != "Freefall is working",
                        "Scroll down left editor at top"
                    );
                    replay
                        .perform(json!({"type": "computer.scroll", "dy": 480, "dx": 0}))
                        .await?;
                    sleep(Duration::from_millis(400)).await;
                    ensure!(
                        read_line(&desktop.capture()?)? == "Freefall is working",
                        "Scroll up did not return to top"
                    );
                    println!(
                        "Verified drag selection, replacement, Ctrl+Home and both scroll directions"
                    );
                } else {
                    sleep(Duration::from_millis(200)).await;
                    replay
                        .perform(json!({
                            "type": "computer.ink",
                            "tool": "pen",
                            "color": "cyan",
                            "size": 36,
                            "points": ["120,550", "140,550"],
                        }))
                        .await?;
                    sleep(Duration::from_millis(150)).await;
                    ensure!(
                        cyan(&desktop.capture()?).get_pixel(130, 550).0[0] != 0,
                        "Missing ink over calculator button 1"
                    );
                    replay
                    .perform(json!({"type": "computer.move", "x": {"absolute": 130}, "y": {"absolute": 550}}))
                    .await?;
                    replay
                        .perform(json!({"type": "computer.click", "button": "left"}))
                        .await?;
                    for ch in "7*6".chars() {
                        replay
                            .perform(json!({"type": "computer.press", "character": ch.to_string()}))
                            .await?;
                    }
                    replay
                        .perform(json!({"type": "computer.press", "key": "enter"}))
                        .await?;
                    sleep(Duration::from_millis(150)).await;
                    let image = desktop.capture()?;
                    image.save(output.join("calculator.png"))?;
                    let result = read_result(&image)?;
                    ensure!(result == "102", "Expected 17 × 6 = 102, saw {result:?}");
                    replay.perform(json!({"type": "annotations.clear"})).await?;
                    println!(
                        "Verified click through visible ink and keyboard calculation 17 × 6 = 102"
                    );
                }
            }

            sleep(Duration::from_millis(200)).await;
            let before = desktop.capture()?;
            replay.perform(box_cmd.clone()).await?;
            let points = box_cmd["points"].as_array().context("box points")?;
            sleep(Duration::from_millis(150)).await;
            check_box(&cyan(&desktop.capture()?), points)?;
            replay.perform(json!({"overlay_visible":false})).await?;
            sleep(Duration::from_millis(150)).await;
            let hidden = difference_rgb(&desktop.capture()?, &before);
            ensure!(
                bbox_rgb(&crop_rgb(&hidden, 130, 200, 500, 460)).is_none(),
                "Hiding ink failed"
            );
            replay.perform(json!({"overlay_visible":true})).await?;
            sleep(Duration::from_millis(150)).await;
            check_box(&cyan(&desktop.capture()?), points)?;
            replay.perform(json!({"overlay_visible":false})).await?;
            replay.perform(json!({"reopen_overlay":true})).await?;
            replay.perform(box_cmd.clone()).await?;
            replay.perform(label_cmd.clone()).await?;
            sleep(Duration::from_millis(150)).await;
            let hidden = difference_rgb(&desktop.capture()?, &before);
            ensure!(
                bbox_rgb(&crop_rgb(&hidden, 130, 200, 500, 460)).is_none(),
                "Hidden overlay still visible"
            );
            replay.perform(json!({"overlay_visible":true})).await?;
            sleep(Duration::from_millis(150)).await;
            let frame = desktop.capture()?;
            frame.save(output.join("ink.png"))?;
            let mask = cyan(&frame);
            check_box(&mask, points)?;
            check_label(&mask, &label_cmd, "Hello World")?;
            println!("Verified hiding and restoring ink, including a label added while hidden");
            replay.perform(json!({"type": "annotations.clear"})).await?;
            sleep(Duration::from_millis(150)).await;
            let diff = difference_rgb(&desktop.capture()?, &before);
            ensure!(
                bbox_rgb(&crop_rgb(&diff, 130, 200, 500, 460)).is_none(),
                "Clear left marks"
            );
            // Resetting a hidden overlay clears ink and restores visibility for future drawings.
            replay.perform(json!({"overlay_visible":false})).await?;
            replay.perform(box_cmd.clone()).await?;
            replay.perform(json!({"reset_overlay":true})).await?;
            sleep(Duration::from_millis(150)).await;
            let reset_diff = difference_rgb(&desktop.capture()?, &before);
            ensure!(
                bbox_rgb(&crop_rgb(&reset_diff, 130, 200, 500, 460)).is_none(),
                "Reset left marks"
            );
            replay.perform(box_cmd.clone()).await?;
            sleep(Duration::from_millis(150)).await;
            check_box(&cyan(&desktop.capture()?), points)?;
            replay.perform(json!({"type": "annotations.clear"})).await?;
            sleep(Duration::from_millis(150)).await;

            // Only the close button of an error status takes clicks.
            let banner = |frame: &RgbImage| {
                let diff = difference_rgb(frame, &before);
                bbox_rgb(&crop_rgb(&diff, 0, 0, diff.width() as i32, 90))
            };
            replay
                .perform(json!({"error_status":"Blocked: sample explanation"}))
                .await?;
            sleep(Duration::from_millis(150)).await;
            let frame = desktop.capture()?;
            frame.save(output.join("blocked.png"))?;
            let (left, top, right, bottom) = banner(&frame).context("Missing error status")?;
            for (x, closes) in [(left + 40, false), (right - 28, true)] {
                let y = (top + bottom) / 2;
                replay
                    .perform(json!({"type": "computer.move", "x": {"absolute": x}, "y": {"absolute": y}}))
                    .await?;
                replay
                    .perform(json!({"type": "computer.click", "button": "left"}))
                    .await?;
                sleep(Duration::from_millis(200)).await;
                let frame = desktop.capture()?;
                frame.save(output.join(format!("blocked-{closes}.png")))?;
                let shown = banner(&frame).is_some_and(|b| b.2 - b.0 > (right - left) / 2);
                ensure!(shown != closes, "Click at {x},{y}: status shown is {shown}");
            }
            println!("Verified closing an error status by its button only");
            replay.close().await?;
        }
        // Verify opt-in Wayland typewriter reveal, partial erasure during reveal, and hidden stability.
        {
            let before = desktop.capture()?;
            let mut replay = ReplayClient::spawn(desktop, &["--typewriter"])?;
            // Visible typewriter reply settles cleanly via the overlay frame timer.
            replay.perform(label_cmd.clone()).await?;
            sleep(Duration::from_millis(350)).await;
            check_label(&cyan(&desktop.capture()?), &label_cmd, "Hello World")?;
            replay.perform(json!({"type": "annotations.clear"})).await?;
            sleep(Duration::from_millis(150)).await;

            let long_label = json!({
                "type": "computer.ink",
                "tool": "text1",
                "color": "cyan",
                "size": 36,
                "points": ["160,210"],
                "text": "Typewriter reveal test message on Wayland",
            });
            replay.perform(long_label.clone()).await?;
            // Partially erase the left side of the card while the reveal is still running.
            replay
                .perform(json!({
                    "type": "computer.ink",
                    "tool": "eraser",
                    "size": 36,
                    "points": ["180,225"],
                }))
                .await?;
            // Hide while animating and wait past the reveal window; overlay must never reappear.
            replay.perform(json!({"overlay_visible": false})).await?;
            sleep(Duration::from_millis(700)).await;
            let hidden = difference_rgb(&desktop.capture()?, &before);
            ensure!(
                bbox_rgb(&crop_rgb(&hidden, 120, 190, 900, 320)).is_none(),
                "Hidden typewriter overlay reappeared during reveal"
            );
            // Restore after settle: the erased region must remain transparent while text is visible.
            replay.perform(json!({"overlay_visible": true})).await?;
            sleep(Duration::from_millis(150)).await;
            let restored = desktop.capture()?;
            let restored_diff = difference_rgb(&restored, &before);
            ensure!(
                bbox_rgb(&crop_rgb(&restored_diff, 175, 220, 185, 230)).is_none(),
                "Partially erased typewriter region reappeared after settle"
            );
            ensure!(
                bbox_rgb(&crop_rgb(&restored_diff, 230, 200, 750, 290)).is_some(),
                "Settled typewriter text missing after restore"
            );
            replay.perform(json!({"reset_overlay": true})).await?;
            sleep(Duration::from_millis(150)).await;
            let cleared = difference_rgb(&desktop.capture()?, &before);
            ensure!(
                bbox_rgb(&crop_rgb(&cleared, 120, 190, 900, 320)).is_none(),
                "Typewriter reset left marks"
            );
            replay.close().await?;
            println!(
                "Verified opt-in Wayland typewriter reveal, partial erasure, and hidden stability"
            );
        }
        Ok(())
    }

    // --- Trace parsing & live checks ---

    fn trace_events(path: &Path) -> Result<Vec<Value>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        // The writer may still be appending the last line.
        let raw = fs::read_to_string(path)?;
        raw.split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .map(|line| Ok(serde_json::from_str(line)?))
            .collect()
    }

    fn ready_updates(events: &[Value]) -> Vec<&Value> {
        events
            .iter()
            .filter(|item| item["dir"] == "in")
            .filter_map(|item| item["event"]["updates"].as_array())
            .flatten()
            .filter(|u| u["op"] == "ready")
            .collect()
    }

    fn verified_commands(events: &[Value]) -> Result<Vec<Value>> {
        ensure!(
            events.iter().any(|e| e["dir"] == "end"),
            "Missing disconnect"
        );
        ensure!(
            !events.iter().any(|e| e["event"]["type"] == "error"),
            "Protocol error"
        );
        let ready = ready_updates(events);
        let ids: Vec<&str> = ready
            .iter()
            .filter_map(|u| u["command_id"].as_str())
            .collect();
        let results: Vec<&Value> = events
            .iter()
            .filter(|e| e["dir"] == "out")
            .filter_map(|e| e["event"]["results"].as_array())
            .flatten()
            .collect();
        let result_ids: Vec<&str> = results
            .iter()
            .filter_map(|r| r["command_id"].as_str())
            .collect();
        let unique: std::collections::BTreeSet<&str> = ids.iter().copied().collect();
        ensure!(
            !ids.is_empty() && unique.len() == ids.len() && ids == result_ids,
            "Bad acknowledgments"
        );
        ensure!(
            results.iter().all(|r| r["status"] == "succeeded"),
            "Command failed"
        );
        Ok(ready.into_iter().map(|u| u["command"].clone()).collect())
    }

    fn check_screen(
        desktop: &Desktop,
        output: &Path,
        events: &[Value],
        app: &str,
        label: &str,
        edited: bool,
    ) -> Result<()> {
        let commands: Vec<&Value> = ready_updates(events)
            .into_iter()
            .map(|u| &u["command"])
            .collect();
        let strokes: Vec<&Value> = commands
            .iter()
            .copied()
            .filter(|c| c["tool"].as_str().unwrap_or_default().starts_with("pen"))
            .collect();
        let labels: Vec<&Value> = commands
            .iter()
            .copied()
            .filter(|c| {
                c["tool"] == "text1"
                    && c["text"]
                        .as_str()
                        .is_some_and(|t| t.eq_ignore_ascii_case(label))
            })
            .collect();
        let frame = desktop.capture()?;
        frame.save(output)?;
        let last_stroke = strokes
            .last()
            .with_context(|| format!("Missing box or label {label}"))?;
        let last_label = labels
            .last()
            .with_context(|| format!("Missing box or label {label}"))?;

        let mask = cyan(&frame);
        let (left, top, right, bottom) = check_box(
            &mask,
            last_stroke["points"].as_array().context("stroke points")?,
        )?;
        let (x1, y1, x2, y2) = if app == "mousepad" {
            let line = read_line(&frame)?;
            let expected = if edited {
                "Freefall is working"
            } else {
                "Freefall is running"
            };
            ensure!(line == expected, "Unexpected document text {line:?}");
            (8.0, 61.0, 173.0, 71.0)
        } else {
            let result = read_result(&frame)?;
            ensure!(
                result == "102",
                "Expected calculator result 102, saw {result:?}"
            );
            (1204.0, 71.0, 1256.0, 94.0)
        };
        ensure!(
            left <= x1 && top <= y1 && right >= x2 && bottom >= y2,
            "Box missed the {app} content"
        );
        let label_pts = last_label["points"].as_array().context("label points")?;
        let [_, label_y] = ink_point(&label_pts[0], None)?;
        ensure!(label_y >= bottom, "Label {label} was not below the box");
        check_label(&mask, last_label, label)
    }

    fn paint(desktop: &Desktop, output: &Path, args: &Args, paint_case: PaintCase) -> Result<()> {
        let trace = output.join("session.jsonl");
        let log = File::create(output.join("session.log"))?;
        let log_err = log.try_clone()?;
        let timeout_secs = args.timeout_secs();
        let mut cmd = Command::new(&args.binary);
        cmd.args([
            "--mode",
            "linux",
            "--transport",
            "rust",
            "--no-overlay",
            "--no-mic",
            "--trace",
        ])
        .arg(&trace)
        .args(["--timeout", &timeout_secs.to_string(), "--prompt"])
        .arg(format!(
            "Open KolourPaint. {} Use the app's drawing tools and mouse drags. \
         Do not save or close the picture. When the drawing is complete, hang up.",
            paint_case.prompt()
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
        desktop.apply_env(&mut cmd);
        run_status_timeout(&mut cmd, Duration::from_secs_f64(timeout_secs + 10.0))?;

        let frame = desktop.capture()?;
        frame.save(output.join("painting.png"))?;
        fs::write(
            output.join("windows.json"),
            serde_json::to_string(&desktop.sway("get_tree")?)?,
        )?;
        ensure!(
            desktop.find_app("kolourpaint").is_some(),
            "KolourPaint not visible"
        );
        let events = trace_events(&trace)?;
        let commands: Vec<String> = verified_commands(&events)?
            .into_iter()
            .filter_map(|cmd| cmd["type"].as_str().map(str::to_owned))
            .collect();
        let drags = commands
            .iter()
            .filter(|c| c.as_str() == "computer.drag")
            .count();
        println!(
            "KolourPaint received {} commands including {drags} drags",
            commands.len()
        );
        ensure!(
            !commands.iter().any(|c| c == "computer.ink") && drags > 0,
            "Expected drawing in the app"
        );

        let canvas = crop_rgb(&frame, 72, 92, 470, 390);
        let colored = canvas
            .pixels()
            .filter(|px| {
                let [r, g, b] = px.0;
                let hi = r.max(g).max(b);
                let lo = r.min(g).min(b);
                hi - lo >= 75
            })
            .count();
        ensure!(colored > 500, "No colored drawing in the canvas");
        Ok(())
    }

    struct DemoWindows {
        processes: Vec<Child>,
    }

    impl DemoWindows {
        fn start(desktop: &Desktop, output: &Path, which: WebCase) -> Result<Self> {
            let chrome_bin = chrome().context("Chrome or Chromium is required")?;
            let home = PathBuf::from(env::var("HOME")?);
            let log = File::create(output.join("windows.log"))?;
            let mut windows = Self {
                processes: Vec::new(),
            };
            for (index, url) in which.urls()?.into_iter().enumerate() {
                let log_out = log.try_clone()?;
                let log_err = log.try_clone()?;
                let mut cmd = Command::new(&chrome_bin);
                cmd.args([
                    "--ozone-platform=wayland",
                    &format!("--user-data-dir={}/browser{index}", home.display()),
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--disable-background-networking",
                    "--disable-extensions",
                    "--password-store=basic",
                    "--mute-audio",
                ]);
                if which == WebCase::Haiku {
                    cmd.arg(format!("--app={url}"));
                } else {
                    cmd.arg(&url);
                }
                cmd.env_remove("CODEX_HOME")
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(log_out))
                    .stderr(Stdio::from(log_err));
                desktop.apply_env(&mut cmd);
                let proc = cmd.spawn().context("starting demo browser window")?;
                let pid = proc.id() as i64;
                windows.processes.push(proc);
                wait_for(
                    || {
                        desktop
                            .windows()
                            .ok()?
                            .into_iter()
                            .any(|w| w["pid"].as_i64() == Some(pid))
                            .then_some(())
                    },
                    "No browser window",
                    8.0,
                )?;
            }
            thread::sleep(Duration::from_secs(3));
            desktop.capture()?.save(output.join("before.png"))?;
            Ok(windows)
        }
    }

    impl Drop for DemoWindows {
        fn drop(&mut self) {
            for proc in self.processes.iter_mut().rev() {
                stop(proc);
            }
        }
    }

    fn spans(projection: &[bool], minimum: usize) -> Vec<(usize, usize)> {
        let mut result = Vec::new();
        let mut start = None;
        for (i, &active) in projection.iter().chain(std::iter::once(&false)).enumerate() {
            if active && start.is_none() {
                start = Some(i);
            } else if !active
                && let Some(begin) = start.take()
                && i - begin >= minimum
            {
                result.push((begin, i));
            }
        }
        result
    }

    fn read_overlay(frame: &RgbImage, before: &RgbImage, cleared: &RgbImage) -> Result<String> {
        // Ignore page text and browser animations. Read only regions that appeared and disappeared with the ink.
        let changed = darker_rgb(
            &difference_rgb(frame, before),
            &difference_rgb(frame, cleared),
        );
        let luma = rgb_to_luma(&changed);
        let diff = GrayImage::from_fn(luma.width(), luma.height(), |x, y| {
            Luma([if luma.get_pixel(x, y).0[0] > 24 {
                255
            } else {
                0
            }])
        });
        let (_, y_proj) = projection_gray(&diff);
        let mut lines = Vec::new();
        for (top, bottom) in spans(&y_proj, 12) {
            let row = crop_gray(&diff, 0, top as i32, frame.width() as i32, bottom as i32);
            let (x_proj, _) = projection_gray(&row);
            for (left, right) in spans(&x_proj, 20) {
                let cell = crop_gray(&row, left as i32, 0, right as i32, row.height() as i32);
                let Some((_, b_top, _, b_bottom)) = bbox_gray(&cell) else {
                    continue;
                };
                let cropped = crop_rgb(
                    frame,
                    left as i32 + 3,
                    top as i32 + b_top as i32,
                    right as i32 - 3,
                    top as i32 + b_bottom as i32,
                );
                let mut region = rgb_to_luma(&cropped);
                let total: u64 = region.pixels().map(|p| p.0[0] as u64).sum();
                let count = (region.width() as u64 * region.height() as u64).max(1);
                if total / count < 128 {
                    region = invert_gray(&region);
                }
                let text = ocr(&autocontrast(&region, 3), 6)?;
                lines.push(text.trim_matches(['|', ' ']).to_owned());
            }
        }
        Ok(lines.join(" "))
    }

    fn check_guide(frame: &RgbImage, cleared: &RgbImage, commands: &[Value]) -> Result<()> {
        let strokes: Vec<&Value> = commands
            .iter()
            .filter(|cmd| cmd["tool"].as_str().unwrap_or_default().starts_with("pen"))
            .collect();
        let labels: Vec<&Value> = commands
            .iter()
            .filter(|cmd| cmd["tool"] == "text1")
            .collect();
        let last_stroke = strokes.last().context("Missing photo box")?;
        let received: Vec<&str> = labels
            .iter()
            .filter_map(|cmd| cmd["text"].as_str())
            .collect();
        ensure!(
            received.last().copied() == Some("RINGS"),
            "Expected RINGS label, received {received:?}"
        );

        let mask = cyan(frame);
        let (fl, ft, fr, fb) = check_box(
            &mask,
            last_stroke["points"].as_array().context("stroke points")?,
        )?;
        let (left, top, right, bottom) = (
            fl.round() as i32,
            ft.round() as i32,
            fr.round() as i32,
            fb.round() as i32,
        );
        // The label's background can touch the border. Read only the letters below a visible gap.
        let below = crop_gray(&mask, left, bottom, right, frame.height() as i32);
        let (_, rows) = projection_gray(&below);
        let gap = rows
            .iter()
            .position(|&active| !active)
            .context("No gap below the photo box")?;
        check_text_pixels(
            &crop_gray(
                &below,
                0,
                gap as i32 + 1,
                below.width() as i32,
                below.height() as i32,
            ),
            "RINGS",
        )?;
        // The Saturn photo has a black background surrounding a lighter disk.
        ensure!(
            (236..430).contains(&(right - left)) && (86..215).contains(&(bottom - top)),
            "Unexpected photo box size"
        );
        let picture = rgb_to_luma(&crop_rgb(cleared, left + 5, top + 5, right - 5, bottom - 5));
        let total = (picture.width() * picture.height()).max(1) as f64;
        let dark = picture.pixels().filter(|p| p.0[0] < 25).count() as f64 / total;
        let center = picture
            .get_pixel(picture.width() / 2, picture.height() / 2)
            .0[0];
        ensure!(
            dark > 0.25 && dark < 0.86 && center > 60,
            "Box missed Saturn"
        );
        ensure!(
            bbox_gray(&crop_gray(
                &cyan(cleared),
                left,
                top,
                right,
                frame.height() as i32
            ))
            .is_none(),
            "Cyan ink remained after clear"
        );
        println!("Verified spoken follow-up marked the planet photo and cleared cleanly");
        Ok(())
    }

    fn spoken_reply(desktop: &Desktop, output: &Path, args: &Args, which: WebCase) -> Result<()> {
        let trace = output.join("session.jsonl");
        let log_path = output.join("session.log");
        let timeout_secs = args.timeout_secs();
        let audio = VirtualAudio::start(output, true)?;

        let log = File::create(&log_path)?;
        let log_err = log.try_clone()?;
        let mut cmd = Command::new(&args.binary);
        cmd.args([
            "--mode",
            "linux",
            "--interactive",
            "--transport",
            "rust",
            "--trace",
        ])
        .arg(&trace)
        .args(["--mic", "--timeout", &timeout_secs.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
        desktop.apply_env(&mut cmd);
        audio.apply_env(&mut cmd);

        let mut proc = cmd.spawn().context("starting freefall spoken_reply")?;
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs);
        let mut last_first = 0usize;

        let session_result: Result<()> = (|| {
            let turns: &[WebCase] = if which == WebCase::Guide {
                &[WebCase::Reply, WebCase::Guide]
            } else {
                &[WebCase::Reply]
            };
            for &turn in turns {
                let first = ready_updates(&trace_events(&trace)?).len();
                last_first = first;
                let mut mic = audio.inject(turn.prompt(), 2)?;
                let turn_res: Result<()> = (|| {
                    let mut replies = Vec::new();
                    while proc.try_wait()?.is_none() && Instant::now() < deadline {
                        let events = trace_events(&trace)?;
                        let ready = ready_updates(&events);
                        let commands: Vec<&Value> = ready[first.min(ready.len())..]
                            .iter()
                            .map(|u| &u["command"])
                            .collect();
                        replies = commands
                            .iter()
                            .filter(|c| c["tool"] == "text1")
                            .filter_map(|c| c["text"].as_str().map(str::to_owned))
                            .collect();
                        let answer = replies.join(" ").to_lowercase();
                        let complete = if turn == WebCase::Reply {
                            answer.contains("saturn") && answer.split_whitespace().count() >= 4
                        } else {
                            !replies.is_empty()
                                && commands.iter().any(|c| {
                                    c["tool"].as_str().unwrap_or_default().starts_with("pen")
                                })
                        };
                        if mic.try_wait()?.is_some_and(|s| s.code() == Some(0)) && complete {
                            thread::sleep(Duration::from_secs_f64(if turn == WebCase::Reply {
                                1.6
                            } else {
                                3.2
                            }));
                            desktop
                                .capture()?
                                .save(output.join(if turn == WebCase::Reply {
                                    "after.png"
                                } else {
                                    "guide.png"
                                }))?;
                            return Ok(());
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    bail!(
                        "Incomplete {} response, received {replies:?}. Check {}",
                        turn.as_str(),
                        log_path.display()
                    )
                })();
                stop(&mut mic);
                turn_res?;
            }

            let mut stdin = proc.stdin.take().context("missing freefall stdin")?;
            stdin.write_all(b"/clear\n")?;
            stdin.flush()?;
            thread::sleep(Duration::from_millis(350));
            desktop.capture()?.save(output.join("cleared.png"))?;
            stdin.write_all(b"/quit\n")?;
            stdin.flush()?;
            drop(stdin);

            let wait_deadline = Instant::now() + Duration::from_secs(5);
            let status = loop {
                if let Some(status) = proc.try_wait()? {
                    break status;
                }
                ensure!(Instant::now() < wait_deadline, "Speech test exited early");
                thread::sleep(Duration::from_millis(50));
            };
            ensure!(status.code() == Some(0), "Speech test exited early");
            Ok(())
        })();

        stop(&mut proc);
        session_result?;
        audio.finish()?;

        let events = trace_events(&trace)?;
        ensure!(
            !events.iter().any(|e| {
                e["event"]["prompt"].as_str().is_some_and(|s| !s.is_empty())
                    || e["event"]["type"] == "input.text.append"
            }),
            "Spoken test sent text"
        );
        let commands = verified_commands(&events)?;
        ensure!(
            !commands.iter().any(|c| c["type"] == "computer.text"),
            "Response typed into a window"
        );
        let stats = events
            .iter()
            .find(|e| e["dir"] == "stats" && e["event"]["final"] == true)
            .map(|e| &e["event"])
            .context("Missing final audio stats")?;
        let tx_peak = stats["tx_peak"].as_u64().unwrap_or(0);
        let audio_tx = stats["audio_tx"].as_u64().unwrap_or(0);
        let audio_rx = stats["audio_rx"].as_u64().unwrap_or(0);
        ensure!(tx_peak > 1000 && audio_tx > 100, "No voice input");

        let cleared = image::open(output.join("cleared.png"))?.to_rgb8();
        let after = image::open(output.join("after.png"))?.to_rgb8();
        let before = image::open(output.join("before.png"))?.to_rgb8();
        let answer = read_overlay(&after, &before, &cleared)?;
        ensure!(
            answer.to_lowercase().contains("saturn") && answer.split_whitespace().count() >= 4,
            "Could not read the overlay: {answer:?}"
        );
        println!("Verified on-screen reply to speech: {answer:?}");
        if which == WebCase::Guide {
            let guide = image::open(output.join("guide.png"))?.to_rgb8();
            check_guide(
                &guide,
                &cleared,
                &commands[last_first.min(commands.len())..],
            )?;
        }
        println!("Microphone sent {audio_tx} packets, received {audio_rx} audio packets");
        Ok(())
    }

    fn browser_case(desktop: &Desktop, output: &Path, args: &Args, which: WebCase) -> Result<()> {
        let trace = output.join("session.jsonl");
        let log = File::create(output.join("session.log"))?;
        let log_err = log.try_clone()?;
        let timeout_secs = args.timeout_secs();
        let mut cmd = Command::new(&args.binary);
        cmd.args([
            "--mode",
            "linux",
            "--transport",
            "rust",
            "--no-overlay",
            "--no-mic",
            "--trace",
        ])
        .arg(&trace)
        .args([
            "--timeout",
            &timeout_secs.to_string(),
            "--prompt",
            which.prompt(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
        desktop.apply_env(&mut cmd);
        run_status_timeout(&mut cmd, Duration::from_secs_f64(timeout_secs + 10.0))?;

        desktop.capture()?.save(output.join("after.png"))?;
        let events = trace_events(&trace)?;
        let commands = verified_commands(&events)?;
        ensure!(
            commands.last().and_then(|c| c["type"].as_str()) == Some("computer.hangup"),
            "No model hangup"
        );
        if which == WebCase::Haiku {
            let copied = String::from_utf8(desktop.run("wl-paste", &["--no-newline"])?)?
                .trim()
                .to_owned();
            ensure!(copied == "Mount Fuji", "Unexpected clipboard {copied:?}");
            ensure!(
                !commands
                    .iter()
                    .any(|c| c["text"].as_str().map(str::trim) == Some(copied.as_str())),
                "Retyped the title"
            );
            let shortcuts: Vec<Option<&str>> = commands
                .windows(2)
                .filter(|pair| {
                    pair[0]["key"] == "ctrl"
                        && pair[0]["type"] == "computer.hold"
                        && pair[1]["type"] == "computer.press"
                })
                .map(|pair| pair[1]["character"].as_str())
                .collect();
            let c_pos = shortcuts
                .iter()
                .position(|&ch| ch == Some("c"))
                .context("Expected Ctrl+C then Ctrl+V")?;
            ensure!(
                shortcuts[c_pos + 1..].contains(&Some("v")),
                "Expected Ctrl+C then Ctrl+V"
            );
            println!("Verified the article title on the private Wayland clipboard");
        }
        println!("Browser demo completed with {} commands", commands.len());
        Ok(())
    }

    fn send_sigint_and_wait(proc: &mut Child, timeout: Duration) -> Result<bool> {
        if proc.try_wait()?.is_some() {
            return Ok(true);
        }
        if let Some(pid) = Pid::from_raw(proc.id() as i32) {
            let _ = kill_process(pid, Signal::INT);
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if proc.try_wait()?.is_some() {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(false)
    }

    fn live(
        desktop: &Desktop,
        output: &Path,
        args: &Args,
        app: &str,
        audio: Option<&VirtualAudio>,
    ) -> Result<()> {
        let trace = output.join("session.jsonl");
        let timeout_secs = args.timeout_secs();
        let log = File::create(output.join("session.log"))?;
        let log_err = log.try_clone()?;

        let mut cmd = Command::new(&args.binary);
        cmd.args([
            "--mode",
            "linux",
            "--transport",
            args.transport.as_str(),
            "--trace",
        ])
        .arg(&trace)
        .args(["--timeout", &timeout_secs.to_string()]);

        if args.conversation {
            cmd.args(["--interactive", "--no-mic"]);
        } else if args.voice {
            cmd.args(["--mic", "--play-audio", "--speak-labels", "--audio-output"])
                .arg(output.join("remote.wav"));
        } else {
            cmd.args(["--no-mic", "--prompt"])
                .arg(app_prompt(app).context("missing app prompt")?);
        }
        cmd.stdin(if args.conversation {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
        desktop.apply_env(&mut cmd);
        if let Some(audio) = audio {
            audio.apply_env(&mut cmd);
        }

        let steps: Vec<(&str, &str, Option<&str>)> = if args.conversation {
            vec![
                ("mousepad", "NATIVE", Some(MOUSEPAD_PROMPT)),
                (
                    "mousepad",
                    "EDITED",
                    Some(concat!(
                        "In the same editor select all text with Ctrl+A. Replace it with exactly ",
                        "\"Freefall is working\". Draw a cyan rectangular outline around that line. ",
                        "Put a separate large cyan label EDITED below it."
                    )),
                ),
                ("galculator", "TOTAL", Some(GALCULATOR_PROMPT)),
            ]
        } else {
            vec![(
                app,
                if app == "mousepad" { "NATIVE" } else { "TOTAL" },
                app_prompt(app),
            )]
        };

        let mut verified = false;
        let mut error = String::from("No labeled box");
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs + 15.0);
        let mut proc = cmd.spawn().context("starting freefall live")?;
        let mut speech: Option<Child> = None;

        let run_result: Result<()> = (|| {
            if let Some(audio) = audio {
                speech = Some(audio.inject(
                    concat!(
                        "Open the calculator app called Galculator, with a G. ",
                        "Use your keyboard to calculate seventeen times six. ",
                        "Put a cyan box around the result display. ",
                        "Below the box, draw a large cyan label saying Total, in capital letters."
                    ),
                    1,
                )?);
            }

            for (index, &(application, label, prompt)) in steps.iter().enumerate() {
                verified = false;
                error = format!("Missing {application} window");
                if let Some(stdin) = proc.stdin.as_mut() {
                    if index > 0 {
                        stdin.write_all(b"/clear\n")?;
                        stdin.flush()?;
                        // Exclude Sway's cyan focus border at the far right of the window.
                        wait_for(
                            || {
                                let img = desktop.capture().ok()?;
                                bbox_gray(&cyan(&crop_rgb(&img, 0, 40, 1276, 714)))
                                    .is_none()
                                    .then_some(())
                            },
                            "Ink still visible after /clear",
                            4.0,
                        )?;
                    }
                    let text = prompt.context("missing conversation prompt")?;
                    stdin.write_all(format!("{text}\n").as_bytes())?;
                    stdin.flush()?;
                }
                let name = if args.conversation {
                    format!("{}-{}.png", index + 1, label.to_lowercase())
                } else {
                    "screen.png".into()
                };
                while proc.try_wait()?.is_none() {
                    ensure!(Instant::now() < deadline, "Client failed to shut down");
                    thread::sleep(Duration::from_millis(200));
                    if desktop.find_app(application).is_none() {
                        continue;
                    }
                    match check_screen(
                        desktop,
                        &output.join(&name),
                        &trace_events(&trace)?,
                        application,
                        label,
                        label == "EDITED",
                    ) {
                        Ok(()) => {
                            verified = true;
                            break;
                        }
                        Err(exc) => error = format!("{exc:#}"),
                    }
                }
                if !verified {
                    break;
                }
            }

            if proc.try_wait()?.is_none() {
                if let Some(mut stdin) = proc.stdin.take() {
                    stdin.write_all(b"/quit\n")?;
                    stdin.flush()?;
                    drop(stdin);
                    let wait_deadline = Instant::now() + Duration::from_secs(7);
                    while Instant::now() < wait_deadline && proc.try_wait()?.is_none() {
                        thread::sleep(Duration::from_millis(50));
                    }
                } else {
                    if args.voice {
                        thread::sleep(Duration::from_secs(2));
                    }
                    let _ = send_sigint_and_wait(&mut proc, Duration::from_secs(7))?;
                }
            }
            Ok(())
        })();

        if let Some(mut s) = speech {
            stop(&mut s);
        }
        if proc.try_wait()?.is_none() && !send_sigint_and_wait(&mut proc, Duration::from_secs(5))? {
            stop(&mut proc);
        }
        run_result?;

        let status = proc.wait()?;
        ensure!(
            status.code() == Some(0),
            "Client exited with {:?}",
            status.code()
        );
        let events = trace_events(&trace)?;
        if args.voice {
            ensure!(
                events
                    .iter()
                    .filter(|item| item["dir"] == "start")
                    .all(|item| item["event"]["prompt"].as_str().is_none_or(str::is_empty)),
                "Text prompt sent"
            );
            let stats = events
                .iter()
                .find(|e| e["dir"] == "stats" && e["event"]["final"] == true)
                .map(|e| &e["event"])
                .context("Missing final audio stats")?;
            let tx_peak = stats["tx_peak"].as_u64().unwrap_or(0);
            let audio_tx = stats["audio_tx"].as_u64().unwrap_or(0);
            let audio_rx = stats["audio_rx"].as_u64().unwrap_or(0);
            ensure!(tx_peak > 1000 && audio_tx > 100, "No speech sent");
            println!("Microphone peak {tx_peak}, sent {audio_tx}, received {audio_rx} packets");
        }
        if args.conversation {
            let submissions: Vec<&str> = events
                .iter()
                .filter(|e| e["event"]["type"] == "input.text.append")
                .filter_map(|e| e["event"]["event_id"].as_str())
                .collect();
            let accepted: Vec<&str> = events
                .iter()
                .filter(|e| e["event"]["type"] == "input.accepted")
                .filter_map(|e| e["event"]["client_event_id"].as_str())
                .collect();
            ensure!(
                submissions == accepted && submissions.len() == steps.len(),
                "Missing text acknowledgment ({error})"
            );
        }
        let after = desktop.capture()?;
        ensure!(
            bbox_gray(&cyan(&crop_rgb(&after, 4, 40, 1276, 714))).is_none(),
            "Ink remained after disconnect"
        );
        let ready = verified_commands(&events)?;
        ensure!(verified, "Failed {app} screen check: {error}");
        println!("{app}: {} commands acknowledged, disconnected", ready.len());
        Ok(())
    }

    fn run_child(args: &Args, output: &Path, app: &str) -> Result<()> {
        let desktop = Desktop::start(output)?;
        let _windows = match args.web {
            Some(which) => Some(DemoWindows::start(&desktop, output, which)?),
            None => None,
        };
        let recorder = if args.record {
            Some(ScreenRecorder::start(output, desktop.env_pairs())?)
        } else {
            None
        };

        let body = if let Some(which) = args.web {
            match which {
                WebCase::Reply | WebCase::Guide => spoken_reply(&desktop, output, args, which),
                _ => browser_case(&desktop, output, args, which),
            }
        } else if let Some(paint_case) = args.paint {
            paint(&desktop, output, args, paint_case)
        } else if args.voice {
            let audio = VirtualAudio::start(output, false)?;
            let res = live(&desktop, output, args, app, Some(&audio));
            if res.is_ok() {
                audio.finish()?;
            }
            res
        } else if args.live {
            live(&desktop, output, args, app, None)
        } else {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(offline(&desktop, output))
        };

        if let Some(rec) = recorder {
            if body.is_ok() {
                rec.finish()?;
            } else {
                drop(rec);
            }
        }
        body
    }

    fn resolve_codex_home() -> Result<PathBuf> {
        let path = match env::var_os("CODEX_HOME") {
            Some(raw) => {
                let s = raw.to_string_lossy();
                if let Some(stripped) = s.strip_prefix("~/") {
                    PathBuf::from(env::var("HOME")?).join(stripped)
                } else {
                    PathBuf::from(raw)
                }
            }
            None => PathBuf::from(env::var("HOME")?).join(".codex"),
        };
        Ok(path.canonicalize().unwrap_or(path))
    }

    fn launch(output: &Path, args: &Args, app: &str) -> Result<bool> {
        let tmp = tempfile::Builder::new().prefix("freefall-").tempdir()?;
        let home = tmp.path();
        let apps_dir = home.join("share/applications");
        fs::create_dir_all(&apps_dir)?;
        for folder in ["cache", ".config", "state"] {
            fs::create_dir(home.join(folder))?;
        }
        let bus = home.join("bus.conf");
        fs::write(
            &bus,
            "<busconfig><type>session</type><listen>unix:tmpdir=/tmp</listen>\
         <policy context=\"default\"><allow send_destination=\"*\"/><allow receive_sender=\"*\"/>\
         <allow own=\"*\"/></policy></busconfig>",
        )?;

        let mut app_names = vec!["mousepad", "galculator"];
        if args.paint.is_some() {
            app_names.push("kolourpaint");
        }
        for name in app_names {
            let exe = executable(name)
                .with_context(|| format!("Missing {name}. Use the headless Nix shell."))?;
            fs::write(
                apps_dir.join(format!("{name}.desktop")),
                format!(
                    "[Desktop Entry]\nName={}\nType=Application\nExec={}\n",
                    title_case(name),
                    exe.display()
                ),
            )?;
        }

        let mut cmd = Command::new("dbus-run-session");
        cmd.arg(format!("--config-file={}", bus.display()))
            .arg("--")
            .arg(env::current_exe()?)
            .args(env::args_os().skip(1))
            .arg("--child")
            .arg(output)
            .arg(app);

        for key in [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "HYPRLAND_INSTANCE_SIGNATURE",
            "NIRI_SOCKET",
            "UMBRIEL_SOCKET",
            "SWAYSOCK",
            "DBUS_SESSION_BUS_ADDRESS",
            "CODEX_HOME",
            "PYTHONPATH",
        ] {
            cmd.env_remove(key);
        }
        if args.live {
            cmd.env("CODEX_HOME", resolve_codex_home()?);
        } else {
            let current_path = env::var("PATH").unwrap_or_default();
            cmd.env(
                "PATH",
                format!(
                    "{}/target/release:{current_path}",
                    env!("CARGO_MANIFEST_DIR")
                ),
            );
        }
        cmd.env("HOME", home)
            .env("XDG_RUNTIME_DIR", home)
            .env("XDG_DATA_HOME", home.join("share"))
            .env("XDG_DATA_DIRS", home.join("share"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("XDG_CACHE_HOME", home.join("cache"))
            .env("YDOTOOL_SOCKET", home.join("blocked"))
            .env("GDK_BACKEND", "wayland")
            .env("GTK_USE_PORTAL", "0")
            .env("NO_AT_BRIDGE", "1")
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .env("XDG_CURRENT_DESKTOP", "sway");

        let log = File::create(output.join("desktop.log"))?;
        cmd.stderr(Stdio::from(log));
        let status = cmd.status().context("starting dbus-run-session")?;
        Ok(status.success())
    }

    pub(super) fn run() -> Result<()> {
        let args = Args::parse();
        let selected = args.validate_and_resolve()?;

        if let Some(child) = &args.child {
            return run_child(&args, Path::new(&child[0]), &child[1]);
        }

        let cases: Vec<String> = if args.live {
            match selected {
                Some(case) => vec![case],
                None => vec!["mousepad".into(), "galculator".into()],
            }
        } else {
            vec!["offline".into()]
        };

        let mut builder = tempfile::Builder::new();
        builder.prefix("freefall-check-");
        let dir = match &args.artifacts {
            Some(parent) => builder.tempdir_in(parent)?,
            None => builder.tempdir()?,
        }
        .keep();
        let directory = dir.canonicalize().unwrap_or(dir);
        println!("Artifacts in {}", directory.display());

        let mut failures = Vec::new();
        for i in 0..args.repeat {
            for app in &cases {
                let name = format!("{app}-{}", i + 1);
                let output = directory.join(&name);
                fs::create_dir(&output)?;
                if !launch(&output, &args, app)? {
                    let text = fs::read_to_string(output.join("desktop.log")).unwrap_or_default();
                    let start = text
                        .char_indices()
                        .rev()
                        .nth(1200)
                        .map(|(idx, _)| idx)
                        .unwrap_or(0);
                    eprintln!("{}", &text[start..]);
                    failures.push(name);
                }
            }
        }
        if !failures.is_empty() {
            bail!("Failed: {}", failures.join(", "));
        }
        println!("Passed {} private desktop cases", args.repeat * cases.len());
        Ok(())
    }
}
