use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use image::ImageFormat;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use tokio::time::sleep;

use super::{
    capture::{ActionBanner, Dimensions, convert_frame},
    keys,
};
use crate::{
    cursor::Cursor,
    frame::{FrameEncoding, VideoFrame},
    mirror::Mirror,
    options::Options,
    protocol::Screen,
};

pub const DEFAULT_WDA_URL: &str = "http://127.0.0.1:8100";
pub const DEFAULT_MJPEG_PORT: u16 = 9100;

/// 9:19.5 portrait frame with even dimensions for H.264, matching modern Face ID iPhones.
pub const SCREEN: Screen = Screen {
    width: 540,
    height: 1170,
    ink: false,
};

const MJPEG_FRESHNESS: Duration = Duration::from_millis(1500);
const MJPEG_FIRST_WAIT: Duration = Duration::from_millis(200);
const MJPEG_MAX_BUFFER: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IosConfig {
    pub wda_url: String,
    pub mjpeg_url: Option<String>,
}

impl IosConfig {
    pub fn from_options(opts: &Options) -> Self {
        Self::resolve(opts, |name| std::env::var(name).ok())
    }

    fn resolve(opts: &Options, env: impl Fn(&str) -> Option<String>) -> Self {
        let wda_url = opts
            .ios_wda_url
            .clone()
            .or_else(|| env("FREEFALL_IOS_WDA_URL"))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| opts.loaded_config.ios_wda_url.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_WDA_URL.to_owned())
            .trim_end_matches('/')
            .to_owned();

        let raw_mjpeg = opts
            .ios_mjpeg_url
            .clone()
            .or_else(|| env("FREEFALL_IOS_MJPEG_URL"))
            .or_else(|| opts.loaded_config.ios_mjpeg_url.clone());
        let mjpeg_url = match raw_mjpeg {
            Some(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty()
                    || trimmed.eq_ignore_ascii_case("none")
                    || trimmed.eq_ignore_ascii_case("off")
                {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => derive_mjpeg_url(&wda_url),
        };

        Self { wda_url, mjpeg_url }
    }
}

/// Derive the default WDA MJPEG endpoint (port 9100 on the same host) when the
/// WDA URL uses the standard 8100 port.
pub(crate) fn derive_mjpeg_url(wda_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(wda_url).ok()?;
    if parsed.port() != Some(8100) {
        return None;
    }
    let mut mjpeg = parsed;
    mjpeg.set_port(Some(DEFAULT_MJPEG_PORT)).ok()?;
    mjpeg.set_path("");
    mjpeg.set_query(None);
    mjpeg.set_fragment(None);
    Some(mjpeg.to_string().trim_end_matches('/').to_owned())
}

type LatestFrame = Arc<Mutex<Option<(Vec<u8>, Instant)>>>;

#[derive(Clone)]
pub struct IosCapture {
    http: Client,
    wda_url: String,
    mjpeg_url: Option<String>,
    screen: Screen,
    dimensions: Dimensions,
    latest_mjpeg: LatestFrame,
    mjpeg_started: Arc<AtomicBool>,
    mirror: Option<Mirror>,
}

impl IosCapture {
    pub fn new(
        config: IosConfig,
        screen: Screen,
        dimensions: Dimensions,
        mirror: Option<Mirror>,
    ) -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            http,
            wda_url: config.wda_url,
            mjpeg_url: config.mjpeg_url,
            screen,
            dimensions,
            latest_mjpeg: Arc::new(Mutex::new(None)),
            mjpeg_started: Arc::new(AtomicBool::new(false)),
            mirror,
        }
    }

    fn ensure_mjpeg_task(&self) {
        let Some(url) = self.mjpeg_url.clone() else {
            return;
        };
        if self.mjpeg_started.swap(true, Ordering::AcqRel) {
            return;
        }
        let http = self.http.clone();
        let latest = self.latest_mjpeg.clone();
        tokio::spawn(async move {
            run_mjpeg_reader(http, url, latest).await;
        });
    }

    fn fresh_mjpeg_frame(&self) -> Option<Vec<u8>> {
        let guard = self.latest_mjpeg.lock().unwrap();
        let (bytes, ts) = guard.as_ref()?;
        (ts.elapsed() <= MJPEG_FRESHNESS).then(|| bytes.clone())
    }

    async fn convert(
        &self,
        data: Vec<u8>,
        format: ImageFormat,
        banner: Option<ActionBanner>,
        encoding: FrameEncoding,
    ) -> Result<VideoFrame> {
        let screen = self.screen;
        let dims = self.dimensions.clone();
        let mirror = self.mirror.clone();
        tokio::task::spawn_blocking(move || {
            let raw = if mirror.is_some() {
                FrameEncoding::NativeRaw
            } else {
                encoding
            };
            let frame = convert_frame(data, format, screen, Some(dims), banner.as_ref(), raw)?;
            match mirror {
                Some(mirror) => mirror.compose(frame, encoding),
                None => Ok(frame),
            }
        })
        .await?
    }

    pub async fn frame(
        &self,
        banner: Option<ActionBanner>,
        encoding: FrameEncoding,
    ) -> Result<VideoFrame> {
        if self.mjpeg_url.is_some() {
            let first = !self.mjpeg_started.load(Ordering::Acquire);
            self.ensure_mjpeg_task();
            let deadline = Instant::now() + MJPEG_FIRST_WAIT;
            while first && self.fresh_mjpeg_frame().is_none() && Instant::now() < deadline {
                sleep(Duration::from_millis(15)).await;
            }
            if let Some(data) = self.fresh_mjpeg_frame() {
                return self
                    .convert(data, ImageFormat::Jpeg, banner, encoding)
                    .await;
            }
        }

        let resp = self
            .http
            .get(format!("{}/screenshot", self.wda_url))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .with_context(|| format!("WDA screenshot request failed ({})", self.wda_url))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .context("Invalid JSON from WDA /screenshot")?;
        ensure!(
            status.is_success(),
            "WDA /screenshot failed ({status}): {body}"
        );
        let b64 = body["value"]
            .as_str()
            .context("Missing base64 image in WDA /screenshot response")?;
        let png = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .context("Invalid base64 PNG from WDA /screenshot")?;
        self.convert(png, ImageFormat::Png, banner, encoding).await
    }
}

async fn run_mjpeg_reader(http: Client, url: String, latest: LatestFrame) {
    let mut backoff = Duration::from_millis(250);
    loop {
        match http.get(&url).send().await {
            Ok(mut resp) if resp.status().is_success() => {
                backoff = Duration::from_millis(250);
                let mut buf = Vec::with_capacity(128 * 1024);
                while let Ok(Some(chunk)) = resp.chunk().await {
                    if buf.len() + chunk.len() > MJPEG_MAX_BUFFER {
                        buf.clear();
                    }
                    buf.extend_from_slice(&chunk);
                    while let Some(frame) = extract_mjpeg_frame(&mut buf) {
                        *latest.lock().unwrap() = Some((frame, Instant::now()));
                    }
                }
            }
            _ => {}
        }
        sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// Extract one complete JPEG frame from a WDA MJPEG byte buffer, preferring
/// multipart `Content-Length` headers and falling back to SOI/EOI markers.
pub(crate) fn extract_mjpeg_frame(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    if let Some(hdr_end) = find_subsequence(buf, b"\r\n\r\n") {
        let header_text = std::str::from_utf8(&buf[..hdr_end]).ok();
        let content_length = header_text.and_then(|h| {
            h.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
        });
        if let Some(len) = content_length {
            let body_start = hdr_end + 4;
            if len == 0 {
                buf.drain(..body_start);
                return None;
            }
            if buf.len() < body_start + len {
                return None;
            }
            let frame = buf[body_start..body_start + len].to_vec();
            buf.drain(..body_start + len);
            if frame.starts_with(&[0xff, 0xd8]) && frame.ends_with(&[0xff, 0xd9]) {
                return Some(frame);
            }
            return None;
        }
    }

    let soi = find_subsequence(buf, &[0xff, 0xd8])?;
    if soi > 0 {
        buf.drain(..soi);
    }
    let eoi_rel = find_subsequence(&buf[2..], &[0xff, 0xd9])?;
    let end = 2 + eoi_rel + 2;
    let frame = buf[..end].to_vec();
    buf.drain(..end);
    Some(frame)
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub struct Ios {
    http: Client,
    wda_url: String,
    cursor: Cursor,
    frame_dimensions: Dimensions,
    points_size: Option<(u32, u32)>,
    session_id: Option<String>,
    drag: Option<Cursor>,
}

impl Ios {
    pub fn new(config: IosConfig, frame_dimensions: Dimensions) -> Self {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            http,
            wda_url: config.wda_url,
            cursor: Cursor::center(SCREEN),
            frame_dimensions,
            points_size: None,
            session_id: None,
            drag: None,
        }
    }

    pub fn cancel_drag(&mut self) {
        self.drag = None;
    }

    async fn create_session(&mut self) -> Result<String> {
        let resp = self
            .http
            .post(format!("{}/session", self.wda_url))
            .json(&json!({ "capabilities": {} }))
            .send()
            .await
            .with_context(|| format!("Failed to create WDA session ({})", self.wda_url))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .context("Invalid JSON from WDA POST /session")?;
        ensure!(
            status.is_success(),
            "WDA POST /session failed ({status}): {body}"
        );
        let sid = body["sessionId"]
            .as_str()
            .or_else(|| body["value"]["sessionId"].as_str())
            .filter(|s| !s.is_empty())
            .context("WDA POST /session response missing sessionId")?
            .to_owned();
        self.session_id = Some(sid.clone());
        Ok(sid)
    }

    async fn ensure_session(&mut self) -> Result<String> {
        if let Some(sid) = &self.session_id {
            return Ok(sid.clone());
        }
        self.create_session().await
    }

    async fn post_session(&mut self, suffix: &str, payload: &Value) -> Result<Value> {
        for attempt in 0..2 {
            let sid = self.ensure_session().await?;
            let url = format!("{}/session/{sid}{suffix}", self.wda_url);
            let resp = self
                .http
                .post(&url)
                .json(payload)
                .send()
                .await
                .with_context(|| format!("WDA request failed: POST {suffix}"))?;
            let status = resp.status();
            let body: Value = resp
                .json()
                .await
                .with_context(|| format!("Invalid JSON from WDA POST {suffix}"))?;
            if status.is_success() && body["value"]["error"].is_null() {
                return Ok(body);
            }
            let err_code = body["value"]["error"].as_str().unwrap_or_default();
            let stale = status == StatusCode::NOT_FOUND
                || err_code.eq_ignore_ascii_case("invalid session id");
            if stale && attempt == 0 {
                self.session_id = None;
                continue;
            }
            bail!("WDA POST {suffix} failed ({status}): {body}");
        }
        unreachable!()
    }

    /// Return the iOS screen size in logical points (the coordinate space used
    /// by WDA W3C touch actions), refreshing if orientation appears to have flipped.
    async fn logical_size(&mut self) -> Result<(u32, u32)> {
        let frame_dims = *self.frame_dimensions.read().unwrap();
        if let Some((pw, ph)) = self.points_size {
            let orientation_matches = frame_dims.0 == 0
                || frame_dims.1 == 0
                || ((frame_dims.0 > frame_dims.1) == (pw > ph));
            if orientation_matches {
                return Ok((pw, ph));
            }
        }

        if let Ok(resp) = self
            .http
            .get(format!("{}/wda/screen", self.wda_url))
            .send()
            .await
            && resp.status().is_success()
            && let Ok(body) = resp.json::<Value>().await
            && let Some(size) = parse_size(&body["value"]["screenSize"])
        {
            self.points_size = Some(size);
            return Ok(size);
        }

        let resp = self
            .http
            .get(format!("{}/window/size", self.wda_url))
            .send()
            .await
            .with_context(|| format!("Failed to query WDA screen size ({})", self.wda_url))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .context("Invalid JSON from WDA GET /window/size")?;
        ensure!(
            status.is_success(),
            "WDA GET /window/size failed ({status}): {body}"
        );
        let size = parse_size(&body["value"])
            .context("Missing width/height in WDA /window/size response")?;
        self.points_size = Some(size);
        Ok(size)
    }

    async fn tap(&mut self, target: Cursor) -> Result<()> {
        let size = self.logical_size().await?;
        let (x, y) = target.scale(SCREEN, size);
        self.post_session(
            "/actions",
            &json!({
                "actions": [{
                    "type": "pointer",
                    "id": "finger",
                    "parameters": { "pointerType": "touch" },
                    "actions": [
                        { "type": "pointerMove", "duration": 0, "x": x, "y": y },
                        { "type": "pointerDown", "button": 0 },
                        { "type": "pause", "duration": 20 },
                        { "type": "pointerUp", "button": 0 }
                    ]
                }]
            }),
        )
        .await?;
        Ok(())
    }

    async fn swipe(&mut self, start: Cursor, end: Cursor, duration_ms: u64) -> Result<()> {
        ensure!(start != end, "Empty iOS swipe");
        let size = self.logical_size().await?;
        let (sx, sy) = start.scale(SCREEN, size);
        let (ex, ey) = end.scale(SCREEN, size);
        self.post_session(
            "/actions",
            &json!({
                "actions": [{
                    "type": "pointer",
                    "id": "finger",
                    "parameters": { "pointerType": "touch" },
                    "actions": [
                        { "type": "pointerMove", "duration": 0, "x": sx, "y": sy },
                        { "type": "pointerDown", "button": 0 },
                        { "type": "pause", "duration": 10 },
                        { "type": "pointerMove", "duration": duration_ms, "x": ex, "y": ey },
                        { "type": "pointerUp", "button": 0 }
                    ]
                }]
            }),
        )
        .await?;
        Ok(())
    }

    async fn type_keys(&mut self, text: &str) -> Result<()> {
        ensure!(!text.is_empty(), "Empty iOS text");
        let value: Vec<String> = text.chars().map(|c| c.to_string()).collect();
        self.post_session("/wda/keys", &json!({ "value": value }))
            .await?;
        Ok(())
    }

    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let pending = self.drag.take();
        ensure!(
            pending.is_none() || matches!(kind, "computer.move" | "computer.release"),
            "Interrupted iOS drag"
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
                    self.tap(target).await?;
                    self.cursor = target;
                } else {
                    let start = self.cursor.target(&cmd["from"], SCREEN)?;
                    let target = cmd.get("to").unwrap_or(cmd);
                    if target.get("x").is_some() || target.get("y").is_some() {
                        let end = start.target(target, SCREEN)?;
                        self.swipe(start, end, 300).await?;
                        self.cursor = end;
                    } else {
                        self.cursor = start;
                        self.drag = Some(start);
                    }
                }
            }
            "computer.release" => {
                if let Some(start) = pending {
                    self.swipe(start, self.cursor, 300).await?;
                }
            }
            "computer.scroll" => {
                let (dx, dy) = keys::scroll(cmd);
                let center = Cursor::center(SCREEN);
                let offset = |sign: i32| Cursor {
                    x: (center.x as i32 + sign * dx * 20).clamp(0, (SCREEN.width - 1) as i32)
                        as u32,
                    y: (center.y as i32 + sign * dy * 45).clamp(0, (SCREEN.height - 1) as i32)
                        as u32,
                };
                self.swipe(offset(-1), offset(1), 250).await?;
            }
            "computer.press" if cmd["key"].is_string() && cmd["character"].is_null() => {
                let key = cmd["key"].as_str().unwrap_or_default().to_ascii_lowercase();
                match key.as_str() {
                    "home" | "escape" | "esc" => {
                        // /wda/homescreen is a no-op while Spotlight is open.
                        self.post_session("/wda/pressButton", &json!({ "name": "home" }))
                            .await?;
                    }
                    "volume_up" | "volumeup" => {
                        self.post_session("/wda/pressButton", &json!({ "name": "volumeUp" }))
                            .await?;
                    }
                    "volume_down" | "volumedown" => {
                        self.post_session("/wda/pressButton", &json!({ "name": "volumeDown" }))
                            .await?;
                    }
                    "enter" | "return" => self.type_keys("\n").await?,
                    "backspace" => self.type_keys("\u{8}").await?,
                    "space" => self.type_keys(" ").await?,
                    "tab" => self.type_keys("\t").await?,
                    "up" | "arrowup" => self.type_keys("\u{e013}").await?,
                    "down" | "arrowdown" => self.type_keys("\u{e015}").await?,
                    "left" | "arrowleft" => self.type_keys("\u{e012}").await?,
                    "right" | "arrowright" => self.type_keys("\u{e014}").await?,
                    other if other.chars().count() == 1 => {
                        self.type_keys(cmd["key"].as_str().unwrap_or_default())
                            .await?;
                    }
                    other => bail!("Unsupported iOS key: {other}"),
                }
            }
            "computer.text" | "computer.press" => {
                let text = cmd["text"]
                    .as_str()
                    .or_else(|| cmd["character"].as_str())
                    .context("Missing iOS text")?;
                self.type_keys(text).await?;
            }
            _ => bail!("Unsupported iOS command: {kind}"),
        }
        Ok(())
    }
}

fn parse_size(v: &Value) -> Option<(u32, u32)> {
    let w = v["width"].as_f64()?.round() as u32;
    let h = v["height"].as_f64()?.round() as u32;
    (w > 0 && h > 0).then_some((w, h))
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use axum::{
        Json, Router,
        extract::{Path, State},
        routing::{get, post},
    };
    use std::sync::RwLock;

    #[test]
    fn derives_mjpeg_port_only_for_standard_wda_port() {
        assert_eq!(
            derive_mjpeg_url("http://127.0.0.1:8100").as_deref(),
            Some("http://127.0.0.1:9100")
        );
        assert_eq!(
            derive_mjpeg_url("http://192.168.1.50:8100").as_deref(),
            Some("http://192.168.1.50:9100")
        );
        assert_eq!(derive_mjpeg_url("http://127.0.0.1:8200"), None);
    }

    #[test]
    fn extracts_mjpeg_frames_from_content_length_and_markers() {
        let jpeg1 = vec![0xff, 0xd8, 0x01, 0x02, 0xff, 0xd9];
        let jpeg2 = vec![0xff, 0xd8, 0xaa, 0xbb, 0xcc, 0xff, 0xd9];
        let mut buf = Vec::new();
        buf.extend_from_slice(
            format!(
                "--BoundaryString\r\nContent-type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                jpeg1.len()
            )
            .as_bytes(),
        );
        buf.extend_from_slice(&jpeg1);
        buf.extend_from_slice(b"\r\n\r\n");
        buf.extend_from_slice(&jpeg2);

        assert_eq!(extract_mjpeg_frame(&mut buf), Some(jpeg1));
        assert_eq!(extract_mjpeg_frame(&mut buf), Some(jpeg2));
        assert_eq!(extract_mjpeg_frame(&mut buf), None);
    }

    #[derive(Clone, Default)]
    struct MockWda {
        requests: Arc<Mutex<Vec<(String, Value)>>>,
        invalidate_next_session: Arc<AtomicBool>,
        session_counter: Arc<std::sync::atomic::AtomicUsize>,
    }

    async fn spawn_mock_wda(state: MockWda) -> String {
        let app = Router::new()
            .route(
                "/wda/screen",
                get(|| async {
                    Json(json!({
                        "value": {
                            "scale": 3,
                            "screenSize": { "width": 402, "height": 874 }
                        },
                        "sessionId": null
                    }))
                }),
            )
            .route(
                "/screenshot",
                get(|| async {
                    let img = image::RgbaImage::from_pixel(120, 260, image::Rgba([30, 90, 200, 255]));
                    let mut png = std::io::Cursor::new(Vec::new());
                    img.write_to(&mut png, ImageFormat::Png).unwrap();
                    let b64 = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
                    Json(json!({ "value": b64, "sessionId": null }))
                }),
            )
            .route(
                "/session",
                post(|State(st): State<MockWda>, Json(body): Json<Value>| async move {
                    let n = st.session_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    st.requests.lock().unwrap().push(("/session".into(), body));
                    Json(json!({ "sessionId": format!("sess-{n}"), "value": { "sessionId": format!("sess-{n}") } }))
                }),
            )
            .route(
                "/session/{sid}/actions",
                post(
                    |State(st): State<MockWda>, Path(sid): Path<String>, Json(body): Json<Value>| async move {
                        if st.invalidate_next_session.swap(false, Ordering::AcqRel) {
                            return (
                                StatusCode::NOT_FOUND,
                                Json(json!({ "value": { "error": "invalid session id" } })),
                            );
                        }
                        st.requests
                            .lock()
                            .unwrap()
                            .push((format!("/session/{sid}/actions"), body));
                        (StatusCode::OK, Json(json!({ "value": null, "sessionId": sid })))
                    },
                ),
            )
            .route(
                "/session/{sid}/wda/keys",
                post(
                    |State(st): State<MockWda>, Path(sid): Path<String>, Json(body): Json<Value>| async move {
                        st.requests
                            .lock()
                            .unwrap()
                            .push((format!("/session/{sid}/wda/keys"), body));
                        Json(json!({ "value": null, "sessionId": sid }))
                    },
                ),
            )
            .route(
                "/session/{sid}/wda/pressButton",
                post(
                    |State(st): State<MockWda>, Path(sid): Path<String>, Json(body): Json<Value>| async move {
                        st.requests
                            .lock()
                            .unwrap()
                            .push((format!("/session/{sid}/wda/pressButton"), body));
                        Json(json!({ "value": null, "sessionId": sid }))
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn wda_capture_and_input_scale_to_logical_points_and_recover_stale_sessions() -> Result<()>
    {
        let mock = MockWda::default();
        let url = spawn_mock_wda(mock.clone()).await;
        let cfg = IosConfig {
            wda_url: url,
            mjpeg_url: None,
        };
        let dims = Arc::new(RwLock::new((0, 0)));
        let capture = IosCapture::new(cfg.clone(), SCREEN, dims.clone(), None);
        let jpeg = capture
            .frame(None, FrameEncoding::Jpeg)
            .await?
            .into_jpeg_bytes()?;
        assert_eq!(*dims.read().unwrap(), (120, 260));
        assert_eq!(
            image::load_from_memory(&jpeg)?.to_rgb8().dimensions(),
            (SCREEN.width, SCREEN.height)
        );

        let mut ios = Ios::new(cfg, dims);
        // Click exact center -> should scale to (201, 437) logical points, not (60, 130) pixels.
        ios.execute("computer.click", &json!({"x": 270, "y": 585}))
            .await?;

        // Force stale session 404 on next action -> should auto-recreate session and succeed.
        mock.invalidate_next_session.store(true, Ordering::Release);
        ios.execute(
            "computer.drag",
            &json!({"from": {"x": 100, "y": 200}, "to": {"x": 400, "y": 900}}),
        )
        .await?;
        ios.execute("computer.text", &json!({"text": "hi!"}))
            .await?;
        ios.execute("computer.press", &json!({"key": "home"}))
            .await?;

        let log = mock.requests.lock().unwrap();
        assert_eq!(log[0].0, "/session");
        assert_eq!(log[1].0, "/session/sess-1/actions");
        let tap_move = &log[1].1["actions"][0]["actions"][0];
        assert_eq!(tap_move["x"], 201);
        assert_eq!(tap_move["y"], 437);

        // Recovered session 2 for drag, then reused for keys and home.
        assert_eq!(log[2].0, "/session");
        assert_eq!(log[3].0, "/session/sess-2/actions");
        assert_eq!(log[4].0, "/session/sess-2/wda/keys");
        assert_eq!(log[4].1["value"], json!(["h", "i", "!"]));
        assert_eq!(log[5].0, "/session/sess-2/wda/pressButton");
        assert_eq!(log[5].1["name"], "home");
        Ok(())
    }

    #[test]
    fn urls_prefer_cli_then_env_then_config() {
        let mut opts = Options::parse_from(["freefall", "--mode", "ios"]);
        opts.loaded_config.ios_wda_url = Some("http://10.0.0.5:8100/".into());
        assert_eq!(
            IosConfig::resolve(&opts, |_| None),
            IosConfig {
                wda_url: "http://10.0.0.5:8100".into(),
                mjpeg_url: Some("http://10.0.0.5:9100".into()),
            }
        );
        let env =
            |name: &str| (name == "FREEFALL_IOS_WDA_URL").then(|| "http://10.0.0.7:8100".into());
        assert_eq!(
            IosConfig::resolve(&opts, env).wda_url,
            "http://10.0.0.7:8100"
        );
        opts.loaded_config.ios_mjpeg_url = Some("off".into());
        opts.ios_wda_url = Some("http://10.0.0.6:8100".into());
        assert_eq!(
            IosConfig::resolve(&opts, env),
            IosConfig {
                wda_url: "http://10.0.0.6:8100".into(),
                mjpeg_url: None,
            }
        );
    }

    #[tokio::test]
    async fn mjpeg_stream_provides_frames_without_calling_screenshot() -> Result<()> {
        use axum::{body::Body, http::header};

        let img = image::RgbImage::from_pixel(120, 260, image::Rgb([10, 180, 90]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&img)?;
        let mut payload = Vec::new();
        for _ in 0..3 {
            payload.extend_from_slice(
                format!(
                    "--BoundaryString\r\nContent-type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                    jpeg.len()
                )
                .as_bytes(),
            );
            payload.extend_from_slice(&jpeg);
            payload.extend_from_slice(b"\r\n\r\n");
        }

        let screenshot_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits = screenshot_hits.clone();
        let mjpeg_app = Router::new().route(
            "/",
            get(move || {
                let bytes = payload.clone();
                async move {
                    (
                        [(
                            header::CONTENT_TYPE,
                            "multipart/x-mixed-replace; boundary=BoundaryString",
                        )],
                        Body::from(bytes),
                    )
                }
            }),
        );
        let wda_app = Router::new().route(
            "/screenshot",
            get(move || {
                hits.fetch_add(1, Ordering::Relaxed);
                async { StatusCode::INTERNAL_SERVER_ERROR }
            }),
        );

        let mjpeg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let mjpeg_addr = mjpeg_listener.local_addr()?;
        tokio::spawn(async move {
            let _ = axum::serve(mjpeg_listener, mjpeg_app).await;
        });
        let wda_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let wda_addr = wda_listener.local_addr()?;
        tokio::spawn(async move {
            let _ = axum::serve(wda_listener, wda_app).await;
        });

        let cfg = IosConfig {
            wda_url: format!("http://{wda_addr}"),
            mjpeg_url: Some(format!("http://{mjpeg_addr}")),
        };
        let dims = Arc::new(RwLock::new((0, 0)));
        let capture = IosCapture::new(cfg, SCREEN, dims.clone(), None);
        let frame = capture
            .frame(None, FrameEncoding::Jpeg)
            .await?
            .into_jpeg_bytes()?;
        assert_eq!(screenshot_hits.load(Ordering::Relaxed), 0);
        assert_eq!(*dims.read().unwrap(), (120, 260));
        assert_eq!(
            image::load_from_memory(&frame)?.to_rgb8().dimensions(),
            (SCREEN.width, SCREEN.height)
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires a running WebDriverAgent at FREEFALL_IOS_WDA_URL or 127.0.0.1:8100"]
    async fn live_wda_smoke_capture_and_input() -> Result<()> {
        use crate::backend::Backend;

        // 1) MJPEG capture path (default port 9100 when WDA is on 8100)
        let opts = Options::parse_from(["freefall", "--mode", "ios"]);
        let mut backend = Backend::open(&opts).await?;
        let t0 = Instant::now();
        let mjpeg_frame = backend.capture.jpeg().await?;
        let mjpeg_ms = t0.elapsed().as_millis();
        let mjpeg_dims = image::load_from_memory(&mjpeg_frame)?
            .to_rgb8()
            .dimensions();
        assert_eq!(mjpeg_dims, (SCREEN.width, SCREEN.height));
        println!(
            "[LIVE WDA] MJPEG frame: {} bytes ({}x{}) in {} ms",
            mjpeg_frame.len(),
            mjpeg_dims.0,
            mjpeg_dims.1,
            mjpeg_ms
        );

        // 2) Fallback /screenshot path (--ios-mjpeg-url off)
        let opts_png = Options::parse_from(["freefall", "--mode", "ios", "--ios-mjpeg-url", "off"]);
        let png_backend = Backend::open(&opts_png).await?;
        let t1 = Instant::now();
        let png_frame = png_backend.capture.jpeg().await?;
        let png_ms = t1.elapsed().as_millis();
        let png_dims = image::load_from_memory(&png_frame)?.to_rgb8().dimensions();
        assert_eq!(png_dims, (SCREEN.width, SCREEN.height));
        println!(
            "[LIVE WDA] /screenshot frame: {} bytes ({}x{}) in {} ms",
            png_frame.len(),
            png_dims.0,
            png_dims.1,
            png_ms
        );

        // 3) Live input via Backend::execute, checking the screen after each step
        async fn settled(backend: &Backend) -> Result<image::RgbImage> {
            sleep(Duration::from_millis(1500)).await;
            Ok(image::load_from_memory(&backend.capture.jpeg().await?)?.to_rgb8())
        }
        let difference = |a: &image::RgbImage, b: &image::RgbImage| {
            let total: u64 = a
                .as_raw()
                .iter()
                .zip(b.as_raw())
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            total as f64 / a.as_raw().len() as f64
        };
        let press_home = json!({ "type": "computer.press", "key": "home" });
        backend.execute(&press_home).await?;
        let home = settled(&backend).await?;

        let mut previous = home.clone();
        for (step, command) in [
            (
                "drag opens Spotlight",
                json!({
                    "type": "computer.drag",
                    "from": { "x": 270, "y": 400 },
                    "to": { "x": 270, "y": 750 }
                }),
            ),
            (
                "text",
                json!({ "type": "computer.text", "text": "freefall" }),
            ),
            ("home leaves Spotlight", press_home.clone()),
            (
                "click on the Search pill",
                json!({ "type": "computer.click", "x": 270, "y": 972 }),
            ),
            (
                "text after click",
                json!({ "type": "computer.text", "text": "Settings" }),
            ),
            (
                "enter opens Settings",
                json!({ "type": "computer.press", "key": "enter" }),
            ),
            // iOS returns to Spotlight from an app that Spotlight opened.
            ("leave Settings for Spotlight", press_home.clone()),
            ("home leaves Spotlight again", press_home.clone()),
        ] {
            backend.execute(&command).await?;
            let frame = settled(&backend).await?;
            let changed = difference(&previous, &frame);
            let from_home = difference(&home, &frame);
            println!("[LIVE WDA] {step}: changed {changed:.1}, from home {from_home:.1}");
            assert!(changed > 1.0, "{step} did not change the screen");
            if step.starts_with("home") {
                assert!(from_home < 5.0, "{step} did not return to the Home Screen");
            }
            previous = frame;
        }
        println!("[LIVE WDA] Input (drag, click, text, enter, home) verified end-to-end!");
        Ok(())
    }
}
