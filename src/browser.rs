//! The Chrome peer is served on loopback. Only the active WebSocket can signal
//! an offer, and dropping that connection cancels any pending HTTP request.
use std::{
    net::Ipv4Addr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{
        Query, Request, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
    time::{interval, sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    backend::{Backend, Capture},
    brand,
    config::ConfigFile,
    ink::Tone,
    options::{Mode, Options, browser_candidates},
    process::{ProcessTree, command},
    protocol::{self, Screen, Trace},
    renderer::Renderer,
    session::{self, ConnectionState, ControlCommand, Packet, SessionEvent},
};

fn page(opts: &Options, screen: Screen) -> String {
    let connect = !opts.ui || opts.auto_connect();
    let mut target = match opts.mode {
        Mode::Sandbox => "Sandbox",
        Mode::Linux => "Linux desktop",
        Mode::Windows => "Windows desktop",
        Mode::Android => "Android",
        Mode::Ios => "iOS",
        Mode::Webos => "webOS TV",
    }
    .to_owned();
    if opts.mode != Mode::Sandbox && screen.ink && opts.has_local_actions() {
        target.push_str(" · @ff actions");
    }
    if opts.planner_enabled() {
        target.push_str(" · Planner");
    }
    include_str!("ui.html")
        .replace("@WIDTH@", &screen.width.to_string())
        .replace("@HEIGHT@", &screen.height.to_string())
        .replace("@TARGET@", &target)
        .replace("@MIC@", &opts.browser_mic().to_string())
        .replace("@AUTO@", &connect.to_string())
        .replace("@PLANNER@", &opts.planner_enabled().to_string())
        .replace("@INK@", if screen.ink { "" } else { "disabled" })
        .replace(
            "@PREVIEW@",
            if opts.mode.is_desktop() { "hidden" } else { "" },
        )
        .replace("@ICON@", &BASE64_STANDARD.encode(brand::ICON))
        .replace("@WORDMARK@", &BASE64_STANDARD.encode(brand::WORDMARK_DARK))
}

struct OfferSlot {
    id: Uuid,
    cancel: CancellationToken,
    used: bool,
    planner: Option<protocol::PlannerClient>,
    memory: Option<crate::task_memory::Link>,
}

struct PendingPeer {
    id: Uuid,
    attached: oneshot::Sender<()>,
}

struct BarBridge {
    control: mpsc::Receiver<ControlCommand>,
    observer: mpsc::UnboundedSender<SessionEvent>,
}
struct App {
    opts: Options,
    trace: Trace,
    screen: Screen,
    capture: Capture,
    renderer: Mutex<Option<Renderer>>,
    backend: Arc<AsyncMutex<Backend>>,
    backend_reset: AtomicBool,
    active: Mutex<Option<OfferSlot>>,
    stop: CancellationToken,
    finished: mpsc::Sender<Result<()>>,
    pending_peer: Mutex<Option<PendingPeer>>,
    // A native bar owns one peer per Connect, unlike the reusable browser UI.
    bar: Mutex<Option<BarBridge>>,
    bar_observer: Option<mpsc::UnboundedSender<SessionEvent>>,
    port: u16,
}

impl App {
    fn new(
        opts: Options,
        backend: Backend,
        trace: Trace,
        port: u16,
        finished: mpsc::Sender<Result<()>>,
    ) -> Self {
        Self {
            opts,
            trace,
            port,
            finished,
            pending_peer: Mutex::new(None),
            bar: Mutex::new(None),
            bar_observer: None,
            screen: backend.screen,
            capture: backend.capture.clone(),
            renderer: Mutex::new(backend.renderer.clone()),
            backend: Arc::new(AsyncMutex::new(backend)),
            backend_reset: AtomicBool::new(false),
            active: Mutex::new(None),
            stop: CancellationToken::new(),
        }
    }

    async fn restore_display(&self, backend: &mut Backend) -> Result<()> {
        let result = backend.restore_display().await;
        *self.renderer.lock().unwrap() = backend.renderer.clone();
        result
    }
}

type Shared = Arc<App>;

struct Lease(Shared, Uuid);
impl Drop for Lease {
    fn drop(&mut self) {
        let mut active = self.0.active.lock().unwrap();
        if let Some(slot) = active.take_if(|slot| slot.id == self.1) {
            slot.cancel.cancel();
        }
    }
}

fn allowed_request(request: &Request, port: u16) -> bool {
    let header = |name| {
        request
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    };
    let host = header("host");
    (host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}"))
        && header("sec-fetch-site") != "cross-site"
        && (request.uri().path() == "/" || header("origin") == format!("http://{host}"))
}

async fn local_only(State(app): State<Shared>, request: Request, next: Next) -> Response {
    if !allowed_request(&request, app.port) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn index(State(app): State<Shared>) -> Html<String> {
    Html(page(&app.opts, app.screen))
}

#[derive(Deserialize)]
struct Offer {
    id: String,
    sdp: String,
}

async fn offer(State(app): State<Shared>, Json(body): Json<Offer>) -> Result<Response, StatusCode> {
    let id = Uuid::parse_str(&body.id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let (cancel, planner, memory) = {
        let mut active = app.active.lock().unwrap();
        let slot = active
            .as_mut()
            .filter(|s| s.id == id && !s.used)
            .ok_or(StatusCode::CONFLICT)?;
        slot.used = true;
        (slot.cancel.clone(), slot.planner.take(), slot.memory.take())
    };
    let reply = tokio::select! {
        biased;
        _ = cancel.cancelled()=>return Err(StatusCode::GONE),
        result = protocol::signal_with_planner(&app.opts,app.screen,&app.capture,&app.trace,&body.sdp,planner,memory)=>result,
    };
    match reply {
        Ok((status, sdp)) if status.is_success() => {
            Ok((status, Json(json!({"transport":{"sdp":sdp}}))).into_response())
        }
        Ok((status, message)) => Ok((status, Json(json!({"error": message}))).into_response()),
        Err(e) => {
            eprintln!("[OFFER] {e:#}");
            Err(StatusCode::BAD_GATEWAY)
        }
    }
}

async fn browser_log(State(app): State<Shared>, Json(message): Json<Value>) -> Json<Value> {
    if let Some(line) = message["message"].as_str() {
        session::log(&app.trace, line);
        if let Some(observer) = &app.bar_observer
            && !session::suppressed_chrome_bar_log(line)
        {
            let _ = observer.send(SessionEvent::Log(line.to_owned()));
        }
    }
    Json(json!({"ok":true}))
}

async fn overlay(app: Shared, test: bool) -> Response {
    match update_overlay(&app, test).await {
        Ok(Some(jpeg)) => ([(header::CONTENT_TYPE, "image/jpeg")], jpeg).into_response(),
        Ok(None) => Json(json!({"ok":true})).into_response(),
        Err(e) => Json(json!({"ok":false, "reason":e.to_string()})).into_response(),
    }
}

async fn update_overlay(app: &App, test: bool) -> Result<Option<Vec<u8>>> {
    if !test {
        app.capture.clear_banner();
    }
    let closed = app
        .renderer
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(Renderer::is_closed);
    // Keep admission out until the control has reached the restored layer.
    let _backend_guard = if (closed || app.capture.current_epoch().is_none())
        && app.active.lock().unwrap().is_none()
    {
        let mut backend = timeout(Duration::from_secs(1), app.backend.lock())
            .await
            .context("Display busy")?;
        app.restore_display(&mut backend).await?;
        Some(backend)
    } else {
        None
    };
    let renderer = app
        .renderer
        .lock()
        .unwrap()
        .clone()
        .context("Overlay unavailable")?;
    if test {
        let (x, y) = (app.screen.width as i32 / 2, app.screen.height as i32 / 2);
        let points = [
            [x - 180, y - 70],
            [x + 180, y - 70],
            [x + 180, y + 70],
            [x - 180, y + 70],
            [x - 180, y - 70],
        ];
        renderer
            .apply(&json!({
                "type":"computer.ink", "tool":"pen", "color":"cyan", "points":points, "size":4
            }))
            .await?;
        renderer
            .apply(&json!({
                "type":"computer.ink", "tool":"text1", "color":"cyan", "points":[[x-140,y-18]],
                "size":26, "text":"freefall Overlay OK"
            }))
            .await?;
    } else {
        renderer.apply(&json!({"type":"annotations.clear"})).await?;
        renderer.status("", Tone::Info).await?;
    }
    if app.opts.mode == Mode::Sandbox && app.active.lock().unwrap().is_none() {
        return Ok(Some(renderer.frame().await?));
    }
    Ok(None)
}

async fn read(mut stream: SplitStream<WebSocket>, incoming: session::Incoming) -> Result<()> {
    while let Some(frame) = timeout(Duration::from_secs(25), stream.next())
        .await
        .context("Browser heartbeat expired")?
    {
        match frame? {
            Message::Text(data) => incoming.send(serde_json::from_str(&data)?).await?,
            Message::Close(_) => break,
            _ => {}
        }
    }
    Ok(())
}

async fn write(
    sink: &mut SplitSink<WebSocket, Message>,
    mut outgoing: mpsc::Receiver<Packet>,
) -> Result<()> {
    let mut heartbeat = interval(Duration::from_secs(10));
    loop {
        tokio::select! {
            _ = heartbeat.tick()=>sink.send(Message::Ping(Default::default())).await?,
            packet = outgoing.recv()=> match packet {
                Some(Packet::Frame(frame,delivered))=>{
                    let jpeg = frame.into_jpeg_bytes()?;
                    delivered.transmit(sink.send(Message::Binary(jpeg))).await?;
                }
                Some(Packet::Json(value))=>sink.send(Message::Text(value.to_string().into())).await?,
                None=>break,
            }
        }
    }
    Ok(())
}

async fn connection(
    app: Shared,
    lease: Lease,
    socket: WebSocket,
    mut backend: tokio::sync::OwnedMutexGuard<Backend>,
    attached: Option<oneshot::Sender<()>>,
) {
    if let Some(attached) = attached {
        let _ = attached.send(());
    }
    let (mut sink, stream) = socket.split();
    let mut opts = app.opts.clone();
    // The control page can save timing changes between connections.
    if opts.ui
        && opts.planner_enabled()
        && let Some(path) = opts.resolve_reload_path()
        && let Ok(saved) = ConfigFile::load_from_path(&path)
    {
        let saved = saved.planner.unwrap_or_default();
        let planner = opts.loaded_config.planner.get_or_insert_default();
        planner.interval_seconds = saved.interval_seconds;
        planner.review_on_report = saved.review_on_report;
    }
    let (session, events, peer) = session::pair(&opts, &app.trace, &backend.capture);
    let (session, control) = match app.bar.lock().unwrap().take() {
        Some(bar) => (session.with_observer(bar.observer), Some(bar.control)),
        None if opts.bar => return,
        None => (session, None),
    };
    if let Some(slot) = app.active.lock().unwrap().as_mut() {
        slot.planner = session.planner_client();
        slot.memory = session.memory.clone();
    }
    let mut reason = "Disconnected";
    let mut code = 1000;
    let limit = async {
        if let Some(limit) = app.opts.limit() {
            sleep(limit).await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    let result = {
        let writer = write(&mut sink, peer.outgoing);
        tokio::pin!(writer);
        tokio::select! {
            biased;
            _ = app.stop.cancelled()=>Ok(()),
            _ = limit=>{
                reason = "Session time limit reached";
                println!("[TIMEOUT] {reason}");
                Ok(())
            }
            result = session.run_with_control(&mut backend,events,control)=>{
                // A failed switch queues its command results just before ending the session.
                if app.capture.current_epoch().is_none() || backend.check_input().is_err() {
                    match timeout(Duration::from_millis(500), writer).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => eprintln!("[SESSION] Sending final results: {e:#}"),
                        Err(_) => eprintln!("[SESSION] Timed out sending final results"),
                    }
                }
                result
            }
            result = read(stream,peer.incoming)=>result,
            result = &mut writer=>result,
        }
    };
    drop(lease);
    if let Err(e) = &result {
        eprintln!("[SESSION] {e:#}");
        reason = "Session failed. Check freefall logs.";
        code = 1011;
    }
    app.trace.record("end", &json!({"transport":"chrome"}));
    let close = sink.send(Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    })));
    let (_, reset) = tokio::join!(timeout(Duration::from_millis(500), close), backend.reset());
    app.backend_reset.store(true, Ordering::Release);
    if let Err(error) = &reset {
        eprintln!("[SESSION] Reset failed: {error:#}");
    }
    drop(backend);
    if !app.opts.ui {
        let outcome = reset.and(result).and_then(|_| {
            ensure!(
                *peer.ready.borrow() || app.stop.is_cancelled(),
                "Connection closed before the session started"
            );
            Ok(())
        });
        let _ = app.finished.send(outcome).await;
    }
}

#[derive(Deserialize)]
struct ConnectionId {
    id: String,
}

async fn upgrade(
    State(app): State<Shared>,
    Query(query): Query<ConnectionId>,
    ws: WebSocketUpgrade,
) -> Result<Response, StatusCode> {
    let id = Uuid::parse_str(&query.id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let attached = if !app.opts.ui {
        Some(claim_peer(&app.pending_peer, id).ok_or(StatusCode::GONE)?)
    } else {
        None
    };
    // The next upgrade can arrive before the previous socket's close frame.
    let mut backend = tokio::select! {
        biased;
        _ = app.stop.cancelled() => return Err(StatusCode::GONE),
        result = timeout(Duration::from_secs(1), app.backend.clone().lock_owned()) => {
            result.map_err(|_| StatusCode::CONFLICT)?
        }
    };
    app.restore_display(&mut backend).await.map_err(|e| {
        eprintln!("[DISPLAY] Cannot restore display: {e:#}");
        StatusCode::SERVICE_UNAVAILABLE
    })?;
    app.backend_reset.store(false, Ordering::Release);
    *app.active.lock().unwrap() = Some(OfferSlot {
        id,
        cancel: app.stop.child_token(),
        used: false,
        planner: None,
        memory: None,
    });
    let lease = Lease(app.clone(), id);
    Ok(ws
        .max_message_size(1024 * 1024)
        .on_upgrade(move |socket| connection(app, lease, socket, backend, attached)))
}

fn routes(app: Shared) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/offer", post(offer))
        .route("/log", post(browser_log))
        .route(
            "/overlay/test",
            post(|State(app): State<Shared>| overlay(app, true)),
        )
        .route(
            "/overlay/clear",
            post(|State(app): State<Shared>| overlay(app, false)),
        )
        .route("/ws", get(upgrade))
        .layer(middleware::from_fn_with_state(app.clone(), local_only))
        .with_state(app)
}

// The WebSocket upgrade and the startup timer compete for the same one-shot claim.
// A delayed launcher cannot take over the next attempt or replay a session.
fn claim_peer(pending: &Mutex<Option<PendingPeer>>, id: Uuid) -> Option<oneshot::Sender<()>> {
    let mut slot = pending.lock().unwrap();
    if slot.as_ref().is_some_and(|peer| peer.id == id) {
        slot.take().map(|peer| peer.attached)
    } else {
        None
    }
}

async fn wait_interrupt(enabled: bool) -> Result<()> {
    if enabled {
        crate::interrupt().await
    } else {
        std::future::pending().await
    }
}

const STARTUP_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
const STARTUP_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const LAUNCHER_HANDOFF_GRACE: Duration = Duration::from_secs(3);

enum StartupStep {
    Attached,
    UpgradeFailed,
    TimedOut,
    Exited(std::io::Result<std::process::ExitStatus>),
}

enum StartupOutcome {
    Attached,
    UpgradeFailed(String),
    Failed(String),
}

enum StartupSelect {
    Cancelled,
    Interrupted(Result<()>),
    Completed(StartupOutcome),
}

async fn headless_with(
    app: &App,
    url: &str,
    mut finished: mpsc::Receiver<Result<()>>,
    browsers: Vec<PathBuf>,
    listen_interrupt: bool,
    total_timeout: Duration,
    attempt_timeout: Duration,
) -> Result<()> {
    if app.stop.is_cancelled() {
        return Ok(());
    }
    ensure!(
        !browsers.is_empty(),
        "Chrome, Chromium or Edge required for --transport chrome"
    );
    let interrupt = wait_interrupt(listen_interrupt);
    tokio::pin!(interrupt);
    let startup_end = tokio::time::Instant::now() + total_timeout;
    let mut failures = Vec::new();
    for chrome in browsers {
        if app.stop.is_cancelled() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= startup_end {
            break;
        }
        let name = chrome
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        println!("[Browser] Starting {name}");
        let id = Uuid::new_v4();
        let (attached_tx, mut attached_rx) = oneshot::channel();
        *app.pending_peer.lock().unwrap() = Some(PendingPeer {
            id,
            attached: attached_tx,
        });
        let profile = tempfile::Builder::new()
            .prefix("freefall-chrome-")
            .tempdir()?;
        let mut cmd = command(chrome);
        cmd.env_remove(crate::auth::ENV_ACCESS_TOKEN)
            .env_remove(crate::auth::ENV_ACCOUNT_ID)
            .arg("--headless=new")
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .args([
                "--no-first-run",
                "--password-store=basic",
                "--mute-audio",
                "--disable-background-networking",
                "--autoplay-policy=no-user-gesture-required",
            ])
            .arg(format!("{url}#peer={id}"))
            .env_remove("CODEX_HOME");
        let mut child = match ProcessTree::spawn(&mut cmd) {
            Ok(child) => child,
            Err(err) => {
                let _ = claim_peer(&app.pending_peer, id);
                let reason = format!("{name} could not start: {err}");
                eprintln!("[Browser] {reason}");
                failures.push(reason);
                continue;
            }
        };
        let end = startup_end.min(tokio::time::Instant::now() + attempt_timeout);
        let startup_select = {
            let startup = async {
                let step = tokio::select! {
                    attached = &mut attached_rx => match attached {
                        Ok(()) => StartupStep::Attached,
                        Err(_) => StartupStep::UpgradeFailed,
                    },
                    _ = tokio::time::sleep_until(end) => StartupStep::TimedOut,
                    status = child.wait() => StartupStep::Exited(status),
                };
                match step {
                    StartupStep::Attached => StartupOutcome::Attached,
                    StartupStep::UpgradeFailed => StartupOutcome::UpgradeFailed(format!(
                        "{name} failed during WebSocket upgrade"
                    )),
                    StartupStep::TimedOut => {
                        StartupOutcome::Failed(format!("{name} did not attach"))
                    }
                    StartupStep::Exited(Ok(status)) => {
                        // A Windows launcher can hand off to a separate browser process.
                        if status.success() {
                            let until =
                                end.min(tokio::time::Instant::now() + LAUNCHER_HANDOFF_GRACE);
                            match tokio::time::timeout_at(until, &mut attached_rx).await {
                                Ok(Ok(())) => return StartupOutcome::Attached,
                                Ok(Err(_)) => {
                                    return StartupOutcome::UpgradeFailed(format!(
                                        "{name} failed during WebSocket upgrade"
                                    ));
                                }
                                Err(_) => {}
                            }
                        }
                        StartupOutcome::Failed(format!("{name} exited before attaching ({status})"))
                    }
                    StartupStep::Exited(Err(err)) => StartupOutcome::Failed(format!(
                        "failed waiting for {name} before attaching: {err}"
                    )),
                }
            };
            tokio::select! {
                biased;
                _ = app.stop.cancelled() => StartupSelect::Cancelled,
                signal = &mut interrupt => StartupSelect::Interrupted(signal),
                outcome = startup => StartupSelect::Completed(outcome),
            }
        };
        match startup_select {
            StartupSelect::Cancelled => {
                let _ = claim_peer(&app.pending_peer, id);
                app.stop.cancel();
                child.terminate(Duration::from_secs(1)).await;
                return Ok(());
            }
            StartupSelect::Interrupted(signal) => {
                let _ = claim_peer(&app.pending_peer, id);
                app.stop.cancel();
                child.terminate(Duration::from_secs(1)).await;
                return signal;
            }
            StartupSelect::Completed(StartupOutcome::Attached) => {}
            StartupSelect::Completed(StartupOutcome::UpgradeFailed(reason)) => {
                eprintln!("[Browser] {reason}");
                failures.push(reason);
                child.terminate(Duration::from_secs(1)).await;
                continue;
            }
            StartupSelect::Completed(StartupOutcome::Failed(reason)) => {
                if claim_peer(&app.pending_peer, id).is_some() {
                    eprintln!("[Browser] {reason}");
                    failures.push(reason);
                    child.terminate(Duration::from_secs(1)).await;
                    continue;
                }
                // An upgrade claimed this peer just as startup timed out or exited.
                // Wait for the in-flight upgrade to finish attaching or fail.
                enum ClaimRace {
                    Cancelled,
                    Interrupted(Result<()>),
                    Result(std::result::Result<(), oneshot::error::RecvError>),
                }
                let race = tokio::select! {
                    biased;
                    _ = app.stop.cancelled() => ClaimRace::Cancelled,
                    signal = &mut interrupt => ClaimRace::Interrupted(signal),
                    res = &mut attached_rx => ClaimRace::Result(res),
                };
                match race {
                    ClaimRace::Cancelled => {
                        app.stop.cancel();
                        child.terminate(Duration::from_secs(1)).await;
                        return Ok(());
                    }
                    ClaimRace::Interrupted(signal) => {
                        app.stop.cancel();
                        child.terminate(Duration::from_secs(1)).await;
                        return signal;
                    }
                    ClaimRace::Result(Ok(())) => {}
                    ClaimRace::Result(Err(_)) => {
                        eprintln!("[Browser] {reason}");
                        failures.push(reason);
                        child.terminate(Duration::from_secs(1)).await;
                        continue;
                    }
                }
            }
        }
        // After attachment the session owns the control channel. Do not
        // repeat a potentially billable offer on another browser.
        let deadline = async {
            if let Some(limit) = app.opts.limit() {
                sleep(limit + Duration::from_secs(3)).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let result = tokio::select! {
            biased;
            _ = app.stop.cancelled() => Ok(()),
            outcome = finished.recv() => outcome.unwrap_or_else(|| Err(anyhow::anyhow!("Browser stopped"))),
            status = child.wait(), if !child.has_exited() => match status {
                Ok(status) => Err(anyhow::anyhow!("{name} exited with {status}")),
                Err(error) => Err(error).context("Waiting for browser"),
            },
            signal = &mut interrupt => signal,
            _ = deadline => Err(anyhow::anyhow!("Browser session timed out")),
        };
        *app.pending_peer.lock().unwrap() = None;
        app.stop.cancel();
        child.terminate(Duration::from_secs(3)).await;
        return result;
    }
    if failures.is_empty() {
        anyhow::bail!("No browser attached before startup timed out");
    }
    anyhow::bail!("No browser attached: {}", failures.join("; "))
}

pub async fn run(opts: Options, backend: Backend, trace: Trace) -> Result<()> {
    serve(opts, backend, trace, None, CancellationToken::new(), None).await
}

pub(crate) async fn run_controlled(
    opts: &Options,
    backend: Backend,
    trace: Trace,
    control: mpsc::Receiver<ControlCommand>,
    observer: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    run_controlled_with(opts, backend, trace, control, observer, cancel, None).await
}

async fn run_controlled_with(
    opts: &Options,
    backend: Backend,
    trace: Trace,
    control: mpsc::Receiver<ControlCommand>,
    observer: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
    browsers: Option<Vec<PathBuf>>,
) -> Result<()> {
    let bar = BarBridge {
        control,
        observer: observer.clone(),
    };
    let result = serve(
        opts.clone(),
        backend,
        trace,
        Some(bar),
        cancel.child_token(),
        browsers,
    )
    .await;
    if let Err(error) = &result {
        let _ = observer.send(SessionEvent::Log(format!("Session error: {error:#}")));
    }
    let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
    result
}

async fn serve(
    opts: Options,
    mut backend: Backend,
    trace: Trace,
    bar: Option<BarBridge>,
    stop: CancellationToken,
    browsers: Option<Vec<PathBuf>>,
) -> Result<()> {
    let bar_observer = bar.as_ref().map(|b| b.observer.clone());
    let listen_interrupt = !opts.bar && bar.is_none();
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, opts.port)).await {
        Ok(listener) => listener,
        Err(err) => {
            let reset = backend.reset().await;
            if let Err(reset_err) = &reset {
                eprintln!("[SESSION] Reset failed: {reset_err:#}");
                if let Some(observer) = &bar_observer {
                    let _ = observer.send(SessionEvent::Log(format!("Reset error: {reset_err:#}")));
                }
            }
            reset?;
            return Err(err.into());
        }
    };
    let port = listener.local_addr()?.port();
    let url = format!("http://127.0.0.1:{port}/");
    let (finished, outcome) = mpsc::channel(1);
    let mut app = App::new(opts, backend, trace, port, finished);
    app.stop = stop;
    app.bar = Mutex::new(bar);
    app.bar_observer = bar_observer;
    let app = Arc::new(app);
    let server = axum::serve(listener, routes(app.clone()))
        .with_graceful_shutdown(app.stop.clone().cancelled_owned());
    let mut server = tokio::spawn(async move { server.await });
    println!(
        "[SERVER] freefall listening on {url} (mode={:?})",
        app.opts.mode
    );
    let client = async {
        if app.opts.ui {
            println!("[UI] Open {url} in Chrome and click Connect to start a live session.");
            tokio::select! {
                biased;
                _ = app.stop.cancelled() => Ok(()),
                signal = wait_interrupt(listen_interrupt) => {
                    app.stop.cancel();
                    signal
                }
            }
        } else {
            let candidates = browsers.unwrap_or_else(browser_candidates);
            headless_with(
                &app,
                &url,
                outcome,
                candidates,
                listen_interrupt,
                STARTUP_TOTAL_TIMEOUT,
                STARTUP_ATTEMPT_TIMEOUT,
            )
            .await
        }
    };
    tokio::pin!(client);
    let result = tokio::select! {
        biased;
        result = &mut client => result,
        ended = &mut server => {
            ended??;
            // Headless shutdown stops the server before it finishes reaping Chrome.
            ensure!(app.stop.is_cancelled(), "Control server stopped unexpectedly");
            client.await
        }
    };
    app.stop.cancel();
    if !server.is_finished() && timeout(Duration::from_secs(2), &mut server).await.is_err() {
        server.abort();
    }
    // Upgraded WebSockets outlive the HTTP server until their input has been released.
    let mut guard = timeout(Duration::from_secs(6), app.backend.lock())
        .await
        .context("Timed out releasing browser input")?;
    if !app.backend_reset.swap(true, Ordering::AcqRel) {
        let reset = guard.reset().await;
        if let Err(reset_err) = &reset {
            eprintln!("[SESSION] Reset failed: {reset_err:#}");
            if let Some(observer) = &app.bar_observer {
                let _ = observer.send(SessionEvent::Log(format!("Reset error: {reset_err:#}")));
            }
        }
        reset?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn expired_browser_cannot_claim_a_retry_or_replay_a_session() {
        let first = Uuid::new_v4();
        let next = Uuid::new_v4();
        let (tx1, _rx1) = oneshot::channel();
        let (tx2, _rx2) = oneshot::channel();
        let slot = Mutex::new(Some(PendingPeer {
            id: first,
            attached: tx1,
        }));
        assert!(claim_peer(&slot, first).is_some());
        *slot.lock().unwrap() = Some(PendingPeer {
            id: next,
            attached: tx2,
        });
        assert!(claim_peer(&slot, first).is_none());
        assert!(claim_peer(&slot, next).is_some());
        assert!(claim_peer(&slot, next).is_none());
    }

    fn ws_request(
        port: u16,
        id: Uuid,
    ) -> Result<tokio_tungstenite::tungstenite::handshake::client::Request> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = format!("ws://127.0.0.1:{port}/ws?id={id}").into_client_request()?;
        req.headers_mut()
            .insert("Origin", format!("http://127.0.0.1:{port}").parse()?);
        Ok(req)
    }

    async fn connect_ws_status(port: u16, id: Uuid) -> Result<StatusCode> {
        use tokio_tungstenite::tungstenite::Error as WsError;
        match tokio_tungstenite::connect_async(ws_request(port, id)?).await {
            Ok((mut socket, response)) => {
                let _ = socket.close(None).await;
                Ok(response.status())
            }
            Err(WsError::Http(response)) => Ok(response.status()),
            Err(err) => Err(err.into()),
        }
    }

    #[tokio::test]
    async fn ws_upgrade_rejects_stale_unknown_and_concurrent_peer_claims() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let opts = Options::parse_from(["freefall", "--transport", "chrome"]);
        let backend = Backend::open(&opts).await?;
        let (finished, mut outcome) = mpsc::channel(4);
        let app = Arc::new(App::new(opts, backend, Trace::default(), port, finished));
        let server = axum::serve(listener, routes(app.clone()))
            .with_graceful_shutdown(app.stop.clone().cancelled_owned());
        let server = tokio::spawn(async move { server.await });

        // Unknown peer ID when nothing is pending returns 410 Gone.
        assert_eq!(
            connect_ws_status(port, Uuid::new_v4()).await?,
            StatusCode::GONE
        );

        let id1 = Uuid::new_v4();
        let wrong_id = Uuid::new_v4();
        let (tx1, rx1) = oneshot::channel();
        *app.pending_peer.lock().unwrap() = Some(PendingPeer {
            id: id1,
            attached: tx1,
        });

        // Wrong peer ID returns 410 Gone without consuming the pending claim.
        assert_eq!(connect_ws_status(port, wrong_id).await?, StatusCode::GONE);
        assert!(
            app.pending_peer
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|p| p.id == id1)
        );

        // Hold the backend lock so the winning upgrade pauses after claiming pending_peer.
        let backend_hold = app.backend.clone().lock_owned().await;
        let first_req = ws_request(port, id1)?;
        let first_upgrade =
            tokio::spawn(async move { tokio_tungstenite::connect_async(first_req).await });

        // Wait until the first upgrade atomically claims pending_peer.
        timeout(Duration::from_secs(2), async {
            while app.pending_peer.lock().unwrap().is_some() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("first upgrade did not claim pending_peer")?;

        // A second concurrent upgrade for the exact same ID must immediately get 410 Gone.
        assert_eq!(connect_ws_status(port, id1).await?, StatusCode::GONE);

        // Releasing the backend lets the winning upgrade finish and notify attachment.
        drop(backend_hold);
        let (mut ws1, resp1) = first_upgrade.await??;
        assert_eq!(resp1.status(), StatusCode::SWITCHING_PROTOCOLS);
        timeout(Duration::from_secs(2), rx1)
            .await
            .context("attached signal timed out")??;
        let _ = ws1.close(None).await;
        let _ = timeout(Duration::from_secs(2), outcome.recv()).await;

        // Replaying the already-used ID returns 410 Gone.
        assert_eq!(connect_ws_status(port, id1).await?, StatusCode::GONE);

        // A subsequent retry with a new ID still rejects the stale ID and accepts the new ID.
        let id2 = Uuid::new_v4();
        let (tx2, rx2) = oneshot::channel();
        *app.pending_peer.lock().unwrap() = Some(PendingPeer {
            id: id2,
            attached: tx2,
        });
        assert_eq!(connect_ws_status(port, id1).await?, StatusCode::GONE);
        let (mut ws2, resp2) = tokio_tungstenite::connect_async(ws_request(port, id2)?).await?;
        assert_eq!(resp2.status(), StatusCode::SWITCHING_PROTOCOLS);
        timeout(Duration::from_secs(2), rx2)
            .await
            .context("second attached signal timed out")??;
        let _ = ws2.close(None).await;
        let _ = timeout(Duration::from_secs(2), outcome.recv()).await;

        app.stop.cancel();
        server.await??;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn headless_retries_after_candidate_failure_and_cleans_up_process_tree() -> Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir()?;
        let write_script = |name: &str, body: &str| -> Result<PathBuf> {
            let path = dir.path().join(name);
            fs::write(&path, body)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            Ok(path)
        };

        let failing_stub = write_script("stub-fail", "#!/bin/sh\nexit 42\n")?;
        let args_file = dir.path().join("args.txt");
        let child_pid_file = dir.path().join("grandchild.pid");
        let attach_stub = write_script(
            "stub-attach",
            &format!(
                "#!/bin/sh\nsleep 30 &\necho $! > \"{}\"\nprintf '%s\\n' \"$@\" > \"{}.tmp\"\nmv \"{}.tmp\" \"{}\"\nwait\n",
                child_pid_file.display(),
                args_file.display(),
                args_file.display(),
                args_file.display(),
            ),
        )?;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let url = format!("http://127.0.0.1:{port}/");
        let opts = Options::parse_from(["freefall", "--transport", "chrome"]);
        let backend = Backend::open(&opts).await?;
        let (finished, outcome) = mpsc::channel(1);
        let app = Arc::new(App::new(opts, backend, Trace::default(), port, finished));
        let server = axum::serve(listener, routes(app.clone()))
            .with_graceful_shutdown(app.stop.clone().cancelled_owned());
        let server = tokio::spawn(async move { server.await });

        let app_for_client = app.clone();
        let args_path = args_file.clone();
        let peer_driver = tokio::spawn(async move {
            let content = timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(text) = fs::read_to_string(&args_path)
                        && text.contains("#peer=")
                    {
                        return text;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .context("second browser stub was not started")?;

            let profile_dir = content
                .lines()
                .find_map(|line| line.strip_prefix("--user-data-dir="))
                .map(PathBuf::from)
                .context("missing --user-data-dir argument")?;
            let peer_id = content
                .lines()
                .find_map(|line| line.split_once("#peer=").map(|(_, id)| id.trim()))
                .context("missing #peer= argument")?;
            let peer_id = Uuid::parse_str(peer_id)?;
            let (mut socket, resp) =
                tokio_tungstenite::connect_async(ws_request(port, peer_id)?).await?;
            assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

            // Give headless() a moment to observe attachment, then stop cleanly.
            sleep(Duration::from_millis(50)).await;
            app_for_client.stop.cancel();
            let _ = socket.close(None).await;
            Ok::<PathBuf, anyhow::Error>(profile_dir)
        });

        let result = headless_with(
            &app,
            &url,
            outcome,
            vec![failing_stub, attach_stub],
            false,
            Duration::from_secs(10),
            Duration::from_secs(5),
        )
        .await;
        result?;

        let profile_dir = peer_driver.await??;
        assert!(
            !profile_dir.exists(),
            "temp profile directory leaked: {}",
            profile_dir.display()
        );

        let grandchild_pid: i32 = fs::read_to_string(&child_pid_file)?.trim().parse()?;
        let pid =
            rustix::process::Pid::from_raw(grandchild_pid).context("invalid grandchild pid")?;
        assert!(
            matches!(
                rustix::process::test_kill_process(pid),
                Err(rustix::io::Errno::SRCH)
            ),
            "grandchild process {grandchild_pid} survived process-group termination"
        );

        server.await??;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn headless_aggregates_candidate_failures_cleanly() -> Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir()?;
        let write_script = |name: &str, code: i32| -> Result<PathBuf> {
            let path = dir.path().join(name);
            fs::write(&path, format!("#!/bin/sh\nexit {code}\n"))?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
            Ok(path)
        };

        let first = write_script("stub-first", 17)?;
        let second = write_script("stub-second", 23)?;

        let opts = Options::parse_from(["freefall", "--transport", "chrome"]);
        let backend = Backend::open(&opts).await?;
        let (finished, outcome) = mpsc::channel(1);
        let app = App::new(opts, backend, Trace::default(), 0, finished);

        let err = headless_with(
            &app,
            "http://127.0.0.1:0/",
            outcome,
            vec![first, second],
            false,
            Duration::from_secs(10),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err()
        .to_string();

        assert!(err.contains("stub-first"), "{err}");
        assert!(err.contains("stub-second"), "{err}");
        assert!(err.contains("17"), "{err}");
        assert!(err.contains("23"), "{err}");
        assert!(!err.contains("ExitStatus("), "{err}");
        assert!(!err.contains("unix_wait_status"), "{err}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn offline_overlay_recovers_after_a_failed_niri_retarget() -> Result<()> {
        use crate::{input_fixture::*, renderer::Request};
        use std::fs;

        isolated_on(
            "browser::tests::offline_overlay_recovers_after_a_failed_niri_retarget",
            "NIRI_SOCKET",
            async {
                let opts = niri_action_options()?;
                let mut backend = Backend::open(&opts).await?;
                let (renderer, mut requests) = Renderer::channel();
                backend.renderer = Some(renderer);
                let app = App::new(opts, backend, Trace::default(), 0, mpsc::channel(1).0);
                let mut backend = app.backend.lock().await;
                let dp3 = json!({"name":"DP-3","logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}});
                fs::write("focus", dp3.to_string())?;
                let action = json!({"type":"computer.text","text":"@ff next"});
                let fail = async move {
                    let Some(Request::Retarget(output, reply)) = requests.recv().await else {
                        panic!()
                    };
                    assert_eq!(output, "DP-3");
                    reply
                        .send(Err(anyhow::anyhow!("Output disappeared")))
                        .unwrap();
                };
                let (result, ()) = tokio::join!(backend.execute(&action), fail);
                assert_eq!(result.unwrap_err().to_string(), "Output disappeared");
                assert_eq!(app.capture.current_epoch(), None);
                assert!(app.renderer.lock().unwrap().as_ref().unwrap().is_closed());
                fs::write("focus", "null")?;

                app.backend_reset.store(false, Ordering::Release);
                *app.active.lock().unwrap() = Some(OfferSlot {
                    id: Uuid::new_v4(),
                    cancel: CancellationToken::new(),
                    used: false,
                    planner: None,
                    memory: None,
                });
                assert!(matches!(
                    futures_util::poll!(Box::pin(update_overlay(&app, false))),
                    std::task::Poll::Ready(Err(_))
                ));
                *app.active.lock().unwrap() = None;

                // Stand in for Wayland with a replacement channel, keeping the browser's closed clone.
                let (replacement, mut requests) = Renderer::channel();
                backend.renderer = Some(replacement);
                drop(backend);
                let mut overlay = async |expected: &str| {
                    let Some(Request::Retarget(output, reply)) = requests.recv().await else {
                        panic!("expected Retarget to {expected} before offline drawing")
                    };
                    assert_eq!(output, expected);
                    reply.send(Ok(())).unwrap();
                    for kind in ["computer.ink", "computer.ink", "annotations.clear"] {
                        let Some(Request::Apply(cmd, reply)) = requests.recv().await else {
                            panic!()
                        };
                        assert_eq!(cmd["type"], kind);
                        reply.send(Ok(crate::renderer::Applied::default())).unwrap();
                    }
                    let Some(Request::Status(_, _, reply)) = requests.recv().await else {
                        panic!()
                    };
                    reply.send(Ok(())).unwrap();
                    Ok::<_, anyhow::Error>(())
                };
                let controls = async |expected: &str| {
                    update_overlay(&app, true).await?;
                    assert_eq!(app.capture.niri_output()?.as_deref(), Some(expected));
                    update_overlay(&app, false).await?;
                    Ok::<_, anyhow::Error>(())
                };
                tokio::try_join!(controls("DP-2"), overlay("DP-2"))?;

                // Shutdown fails before Retarget, leaving the old layer reachable.
                wayland_worker()?;
                let mut backend = app.backend.lock().await;
                backend
                    .execute(&json!({"type":"computer.move","x":41,"y":67}))
                    .await?;
                fs::write("focus", dp3.to_string())?;
                fs::write("outputs", json!({"DP-3":dp3}).to_string())?;
                fs::write("fail-stop", "")?;
                let error = backend.execute(&action).await.unwrap_err();
                assert!(
                    error.to_string().contains("Wayland worker exited"),
                    "{error:#}"
                );
                assert_eq!(app.capture.current_epoch(), None);
                assert!(!app.renderer.lock().unwrap().as_ref().unwrap().is_closed());
                drop(backend);
                tokio::try_join!(controls("DP-3"), overlay("DP-3"))?;
                Ok(())
            },
        )
    }

    #[test]
    fn local_actions_are_visible_only_when_available() -> Result<()> {
        let mut opts = Options::parse_from([
            "freefall",
            "--ui",
            "--mode",
            "linux",
            "--session-config",
            "examples/hyprland.json",
        ]);
        opts.load_session_config()?;
        let mut screen = crate::sandbox::SCREEN;
        assert!(page(&opts, screen).contains("Linux desktop · @ff actions"));
        screen.ink = false;
        assert!(!page(&opts, screen).contains("@ff actions"));
        Ok(())
    }

    #[test]
    fn browser_defaults_and_preview_follow_the_target() {
        let opts = Options::parse_from(["freefall", "--ui", "--mode", "linux"]);
        let html = page(
            &opts,
            Screen {
                width: 1720,
                height: 720,
                ink: true,
            },
        );
        for token in [
            "AUTO_CONNECT = false",
            "USE_MIC = true",
            "Linux desktop",
            "width=\"1720\" height=\"720\" hidden",
            "negotiated: true, id: 0",
            "sessionBtn",
            "testOverlayBtn",
            "clearAudioBtn",
            "remoteAudio",
            "muteMicBtn",
            "confirmBanner",
            "confirmAllowBtn",
            "confirmDenyBtn",
            "confirm_request",
            "confirm_response",
            "confirm_clear",
        ] {
            assert!(html.contains(token), "{token}");
        }
        let opts = Options::parse_from(["freefall", "--transport", "chrome"]);
        let html = page(&opts, crate::sandbox::SCREEN);
        assert!(html.contains("AUTO_CONNECT = true") && html.contains("USE_MIC = false"));
    }
    #[tokio::test]
    async fn cancelled_chromium_bar_reports_disconnect_without_opening_a_browser() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar", "--transport", "chrome"]);
        let backend = Backend::open(&opts).await?;
        let html = page(&opts, backend.screen);
        assert!(html.contains("AUTO_CONNECT = true") && html.contains("USE_MIC = false"));
        let (_tx, control) = mpsc::channel(1);
        let (observer, mut events) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        cancel.cancel();
        timeout(
            Duration::from_secs(3),
            run_controlled(&opts, backend, Trace::default(), control, observer, cancel),
        )
        .await??;
        assert!(matches!(
            events.recv().await,
            Some(SessionEvent::State(ConnectionState::Disconnected))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn run_controlled_resets_backend_on_early_bind_and_browser_failures() -> Result<()> {
        use crate::renderer::Request;

        // 1. Early failure when no Chromium binary is found still resets the backend.
        {
            let opts = Options::parse_from(["freefall", "--bar", "--transport", "chrome"]);
            let mut backend = Backend::open(&opts).await?;
            let (renderer, mut requests) = Renderer::channel();
            backend.renderer = Some(renderer);
            let (_tx, control) = mpsc::channel(1);
            let (observer, mut events) = mpsc::unbounded_channel();
            let cancel = CancellationToken::new();

            let reset_watcher = tokio::spawn(async move {
                while let Some(req) = requests.recv().await {
                    if let Request::Reset(reply) = req {
                        let _ = reply.send(Ok(()));
                        return true;
                    }
                }
                false
            });

            let err = timeout(
                Duration::from_secs(3),
                run_controlled_with(
                    &opts,
                    backend,
                    Trace::default(),
                    control,
                    observer,
                    cancel,
                    Some(Vec::new()),
                ),
            )
            .await?
            .unwrap_err();
            assert!(
                err.to_string().contains("Chrome, Chromium or Edge"),
                "{err:#}"
            );
            assert!(
                timeout(Duration::from_secs(2), reset_watcher).await??,
                "backend.reset() did not run when browser discovery failed"
            );

            let mut saw_error = false;
            let mut saw_disconnected = false;
            while let Ok(ev) = events.try_recv() {
                match ev {
                    SessionEvent::Log(line) if line.starts_with("Session error:") => {
                        saw_error = true;
                    }
                    SessionEvent::State(ConnectionState::Disconnected) => saw_disconnected = true,
                    _ => {}
                }
            }
            assert!(saw_error && saw_disconnected);
        }

        // 2. Early failure on TcpListener::bind still resets the backend.
        {
            let occupied = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let occupied_port = occupied.local_addr()?.port();
            let opts = Options::parse_from([
                "freefall",
                "--bar",
                "--transport",
                "chrome",
                "--port",
                &occupied_port.to_string(),
            ]);
            let mut backend = Backend::open(&opts).await?;
            let (renderer, mut requests) = Renderer::channel();
            backend.renderer = Some(renderer);
            let (_tx, control) = mpsc::channel(1);
            let (observer, mut events) = mpsc::unbounded_channel();
            let cancel = CancellationToken::new();

            let reset_watcher = tokio::spawn(async move {
                while let Some(req) = requests.recv().await {
                    if let Request::Reset(reply) = req {
                        let _ = reply.send(Ok(()));
                        return true;
                    }
                }
                false
            });

            let err = timeout(
                Duration::from_secs(3),
                run_controlled_with(
                    &opts,
                    backend,
                    Trace::default(),
                    control,
                    observer,
                    cancel,
                    Some(Vec::new()),
                ),
            )
            .await?
            .unwrap_err();
            drop(occupied);
            assert!(
                timeout(Duration::from_secs(2), reset_watcher).await??,
                "backend.reset() did not run after bind failure ({err:#})"
            );
            let mut saw_disconnected = false;
            while let Ok(ev) = events.try_recv() {
                if matches!(ev, SessionEvent::State(ConnectionState::Disconnected)) {
                    saw_disconnected = true;
                }
            }
            assert!(saw_disconnected);
        }

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_controlled_loopback_lifecycle_forwards_controls_confirm_and_http_logs()
    -> Result<()> {
        use futures_util::{SinkExt, StreamExt};
        use std::{fs, os::unix::fs::PermissionsExt};
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let dir = tempfile::tempdir()?;
        let args_file = dir.path().join("args.txt");
        let trace_path = dir.path().join("trace.jsonl");
        let stub = dir.path().join("stub-chrome");
        fs::write(
            &stub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}.tmp\"\nmv \"{}.tmp\" \"{}\"\nsleep 30\n",
                args_file.display(),
                args_file.display(),
                args_file.display(),
            ),
        )?;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))?;

        let opts = Options::parse_from(["freefall", "--bar", "--transport", "chrome"]);
        let backend = Backend::open(&opts).await?;
        let trace = Trace::open(Some(&trace_path))?;
        let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();

        let run_handle = tokio::spawn({
            let opts = opts.clone();
            let cancel = cancel.clone();
            let stub = stub.clone();
            async move {
                run_controlled_with(
                    &opts,
                    backend,
                    trace,
                    ctrl_rx,
                    obs_tx,
                    cancel,
                    Some(vec![stub]),
                )
                .await
            }
        });

        let content = timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = fs::read_to_string(&args_file)
                    && text.contains("#peer=")
                {
                    return text;
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .context("stub browser did not write launch args")?;

        let profile_dir = content
            .lines()
            .find_map(|line| line.strip_prefix("--user-data-dir="))
            .map(PathBuf::from)
            .context("missing --user-data-dir")?;
        let launch_url = content
            .lines()
            .find(|line| line.contains("#peer="))
            .context("missing peer URL")?;
        let (base_url, peer_id_str) = launch_url
            .split_once("#peer=")
            .context("malformed peer URL")?;
        let port: u16 = base_url
            .trim_start_matches("http://127.0.0.1:")
            .trim_end_matches('/')
            .parse()?;
        let peer_id = Uuid::parse_str(peer_id_str.trim())?;

        // Pre-WS POST /log must forward non-suppressed errors to the bar observer
        // while keeping suppressed [STATS] in trace only.
        let http = reqwest::Client::new();
        let origin = format!("http://127.0.0.1:{port}");
        for message in ["[FATAL] Pre-WS boot error", "[STATS] pre-ws tick"] {
            let resp = http
                .post(format!("{origin}/log"))
                .header("Origin", &origin)
                .json(&json!({ "message": message }))
                .send()
                .await?;
            assert_eq!(resp.status(), StatusCode::OK);
        }

        let (mut ws, resp) = tokio_tungstenite::connect_async(ws_request(port, peer_id)?).await?;
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);

        // Deliver session.created over the WebSocket.
        ws.send(WsMessage::Text(
            json!({"kind":"dc_recv","raw":json!({"type":"session.created"}).to_string()})
                .to_string()
                .into(),
        ))
        .await?;

        // Wait for Connected state and verify pre-WS [FATAL] arrived (and [STATS] did not).
        let mut seen_logs = Vec::new();
        timeout(Duration::from_secs(5), async {
            while let Some(ev) = obs_rx.recv().await {
                match ev {
                    SessionEvent::Log(line) => seen_logs.push(line),
                    SessionEvent::State(ConnectionState::Connected) => break,
                    _ => {}
                }
            }
        })
        .await
        .context("timed out waiting for Connected")?;
        assert!(
            seen_logs.iter().any(|l| l == "[FATAL] Pre-WS boot error"),
            "{seen_logs:?}"
        );
        assert!(
            !seen_logs.iter().any(|l| l.contains("[STATS]")),
            "{seen_logs:?}"
        );

        // Wait for the initial JPEG frame so session freshness accepts commands.
        timeout(Duration::from_secs(5), async {
            while let Some(frame) = ws.next().await {
                if matches!(frame?, WsMessage::Binary(_)) {
                    return Ok::<(), anyhow::Error>(());
                }
            }
            anyhow::bail!("WebSocket closed before initial frame")
        })
        .await??;

        // SubmitText through BarBridge arrives as dc_send on the WebSocket.
        ctrl_tx
            .send(ControlCommand::SubmitText("Highlight submit".into()))
            .await?;
        let sent_text = timeout(Duration::from_secs(5), async {
            while let Some(frame) = ws.next().await {
                if let WsMessage::Text(txt) = frame? {
                    let msg: Value = serde_json::from_str(&txt)?;
                    if msg["kind"] == "dc_send" && msg["event"]["type"] == "input.text.append" {
                        return Ok::<Value, anyhow::Error>(msg);
                    }
                }
            }
            anyhow::bail!("WebSocket closed before SubmitText")
        })
        .await??;
        assert_eq!(sent_text["event"]["text"], "Highlight submit");

        // Confirm prompt goes to bar observer (NOT UI-only confirm_request over WS)
        // and ConfirmResponse resolves the command with succeeded status.
        ws.send(WsMessage::Text(
            json!({
                "kind":"dc_recv",
                "raw": json!({
                    "type":"computer.commands",
                    "updates":[{
                        "op":"ready",
                        "command_id":"bar_c1",
                        "command":{"type":"computer.confirm","title":"Run action?","detail":"Confirm detail"}
                    }]
                }).to_string()
            })
            .to_string()
            .into(),
        ))
        .await?;

        let confirm_req = timeout(Duration::from_secs(5), async {
            while let Some(ev) = obs_rx.recv().await {
                if let SessionEvent::ConfirmPrompt(Some(req)) = ev {
                    return Ok::<_, anyhow::Error>(req);
                }
            }
            anyhow::bail!("observer closed before ConfirmPrompt")
        })
        .await??;
        assert_eq!(confirm_req.command_id, "bar_c1");
        assert_eq!(confirm_req.title, "Run action?");

        ctrl_tx
            .send(ControlCommand::ConfirmResponse {
                command_id: "bar_c1".into(),
                approved: true,
            })
            .await?;

        let ack = timeout(Duration::from_secs(5), async {
            while let Some(frame) = ws.next().await {
                if let WsMessage::Text(txt) = frame? {
                    let msg: Value = serde_json::from_str(&txt)?;
                    assert_ne!(
                        msg["kind"], "confirm_request",
                        "UI-only confirm_request must not be sent under --bar"
                    );
                    assert_ne!(
                        msg["kind"], "confirm_clear",
                        "UI-only confirm_clear must not be sent under --bar"
                    );
                    if msg["event"]["type"] == "computer.command.results" {
                        return Ok::<Value, anyhow::Error>(msg);
                    }
                }
            }
            anyhow::bail!("WebSocket closed before confirm results")
        })
        .await??;
        assert_eq!(ack["event"]["results"][0]["command_id"], "bar_c1");
        assert_eq!(ack["event"]["results"][0]["status"], "succeeded");

        // Clean Disconnect ends run_controlled without any Session error.
        ctrl_tx.send(ControlCommand::Disconnect).await?;
        timeout(Duration::from_secs(5), run_handle).await???;
        let _ = ws.close(None).await;

        let mut saw_disconnected = false;
        while let Ok(ev) = obs_rx.try_recv() {
            match ev {
                SessionEvent::Log(line) => {
                    assert!(
                        !line.starts_with("Session error:"),
                        "unexpected error on clean disconnect: {line}"
                    );
                }
                SessionEvent::State(ConnectionState::Disconnected) => saw_disconnected = true,
                _ => {}
            }
        }
        assert!(saw_disconnected);
        assert!(
            !profile_dir.exists(),
            "temp profile directory leaked: {}",
            profile_dir.display()
        );
        let trace_text = fs::read_to_string(&trace_path)?;
        assert!(
            trace_text.contains("[STATS] pre-ws tick"),
            "suppressed bar [STATS] must still be written to trace: {trace_text}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_after_ws_attach_before_session_created_reports_no_session_error()
    -> Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir()?;
        for attempt in 0..3 {
            let args_file = dir.path().join(format!("args-{attempt}.txt"));
            let stub = dir.path().join(format!("stub-cancel-{attempt}"));
            fs::write(
                &stub,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}.tmp\"\nmv \"{}.tmp\" \"{}\"\nsleep 30\n",
                    args_file.display(),
                    args_file.display(),
                    args_file.display(),
                ),
            )?;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))?;

            let opts = Options::parse_from(["freefall", "--bar", "--transport", "chrome"]);
            let backend = Backend::open(&opts).await?;
            let (_ctrl_tx, ctrl_rx) = mpsc::channel(4);
            let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
            let cancel = CancellationToken::new();

            let run_handle = tokio::spawn({
                let opts = opts.clone();
                let cancel = cancel.clone();
                let stub = stub.clone();
                async move {
                    run_controlled_with(
                        &opts,
                        backend,
                        Trace::default(),
                        ctrl_rx,
                        obs_tx,
                        cancel,
                        Some(vec![stub]),
                    )
                    .await
                }
            });

            let content = timeout(Duration::from_secs(5), async {
                loop {
                    if let Ok(text) = fs::read_to_string(&args_file)
                        && text.contains("#peer=")
                    {
                        return text;
                    }
                    sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .context("stub did not start")?;

            let launch_url = content
                .lines()
                .find(|line| line.contains("#peer="))
                .context("missing peer URL")?;
            let (base_url, peer_id_str) = launch_url.split_once("#peer=").unwrap();
            let port: u16 = base_url
                .trim_start_matches("http://127.0.0.1:")
                .trim_end_matches('/')
                .parse()?;
            let peer_id = Uuid::parse_str(peer_id_str.trim())?;

            // Attach WebSocket, then immediately cancel before session.created arrives.
            let (mut ws, resp) =
                tokio_tungstenite::connect_async(ws_request(port, peer_id)?).await?;
            assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
            sleep(Duration::from_millis(30)).await;
            cancel.cancel();
            let _ = ws.close(None).await;

            timeout(Duration::from_secs(5), run_handle).await???;
            let mut saw_disconnected = false;
            while let Ok(ev) = obs_rx.try_recv() {
                match ev {
                    SessionEvent::Log(line) => {
                        assert!(
                            !line.contains("Session error:")
                                && !line.contains("Connection closed before the session started"),
                            "spurious error on cancel: {line}"
                        );
                    }
                    SessionEvent::State(ConnectionState::Disconnected) => saw_disconnected = true,
                    _ => {}
                }
            }
            assert!(saw_disconnected);
        }
        Ok(())
    }

    #[tokio::test]
    async fn browser_clear_overlay_clears_capture_banner() -> Result<()> {
        use crate::backend::capture::ActionBanner;

        let opts = Options::parse_from(["freefall", "--ui"]);
        let backend = Backend::open(&opts).await?;
        let capture = backend.capture.clone();
        let plain = capture.jpeg().await?;
        let rev = capture.clear_banner();
        capture.set_banner_if_unchanged(
            rev,
            ActionBanner::new("@ff os • Linux", "cyan").context("banner")?,
        );
        assert!(capture.jpeg().await? != plain);

        let (finished, _rx) = mpsc::channel(1);
        let app = App::new(opts, backend, Trace::default(), 0, finished);
        let frame = update_overlay(&app, false).await?;
        assert!(frame.is_some());
        assert!(capture.banner_text().is_none());
        assert!(capture.jpeg().await? == plain);
        Ok(())
    }
}
