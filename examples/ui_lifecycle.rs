//! Run the actual freefall page in a disposable Chrome profile. Offline unless --live is given.
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::{Command as StdCommand, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use freefall::options::chrome;
use futures_util::{SinkExt, StreamExt};
use hound::{WavReader, WavWriter};
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};
use uuid::Uuid;

const RAPID_CONNECTIONS: usize = 10;

const DRIVER: &str = r#"
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
async function until(ready, label, seconds = 10) {
  const end = performance.now() + seconds * 1000;
  while (performance.now() < end) {
    if (ready()) return;
    await wait(40);
  }
  const detail = ['notice', 'audioStats', 'reply'].map(id => el(id).textContent).join(' | ');
  throw new Error('Timed out waiting for ' + label + ' (' + detail + ')');
}
const check = (ok, msg) => { if (!ok) throw new Error(msg); };
const greenAt = (x, y) => ctx.getImageData(x, y, 1, 1).data[1];
async function checkOverlay() {
  const edge = () => greenAt(canvas.width/2, canvas.height/2-70);
  await overlay('test');
  await until(() => edge() > 155, 'cyan box');
  await overlay('clear');
  await until(() => edge() < 120, 'clear');
}
async function visibleInk() {
  await until(() => {
    const pixels = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
    let cyan = 0;
    for (let i = 0; i < pixels.length; i += 4) {
      if (pixels[i] < 100 && pixels[i+1] > 150 && pixels[i+2] > 150 && ++cyan > 150) return true;
    }
    return false;
  }, 'visible reply ink');
}
async function disconnect(s, waitForClose = true) {
  const button = el('sessionBtn');
  check(button.textContent === (s.ready ? 'Stop' : 'Cancel'), 'Wrong session action');
  button.click();
  check(!current && !button.disabled && button.textContent === 'Connect', 'UI still connected');
  check(s.abort.signal.aborted && (!s.pc || s.pc.signalingState === 'closed'), 'Peer still running');
  check(s.tracks.every(t => t.readyState === 'ended'), 'Media still active');
  if (waitForClose) await until(() => s.ws.readyState === WebSocket.CLOSED, 'socket close');
}
async function checkLocalSession({reconnected = false, reject = false} = {}) {
  const peer = new RTCPeerConnection();
  const channel = peer.createDataChannel('', {negotiated:true, id:0, ordered:true});
  const originalFetch = window.fetch;
  window.fetch = async (url, options) => {
    if (url !== '/offer') return originalFetch(url, options);
    await peer.setRemoteDescription({type:'offer', sdp:JSON.parse(options.body).sdp});
    await peer.setLocalDescription(await peer.createAnswer());
    await until(() => peer.iceGatheringState === 'complete', 'local peer ICE');
    return Response.json({transport:{sdp:peer.localDescription.sdp}});
  };
  try {
    const button = el('sessionBtn');
    button.click();
    const s = current;
    await until(() => channel.readyState === 'open' && s.dc?.readyState === 'open', 'local channel');
    check(button.textContent === 'Cancel', 'Session started before session.created');
    if (reject) {
      const message = 'You have reached your usage limit.';
      const closed = new Promise(resolve => s.ws.addEventListener('close', resolve, {once:true}));
      channel.send(JSON.stringify({type:'error', error:{code:'rate_limit_exceeded', message}}));
      await until(() => !current, 'startup rejection');
      check((await closed).code === 1011, 'Session did not close with an error');
      check(el('notice').className === 'error' && el('notice').textContent === message,
        'Lost startup error on disconnect');
      return;
    }
    channel.send(JSON.stringify({type:'session.created'}));
    await until(() => s.ready && !el('sendBtn').disabled, 'local session');
    const messages = [];
    channel.onmessage = event => messages.push(JSON.parse(event.data));
    if (PLANNER) {
      await until(() => !el('plannerPanel').hidden, 'planner controls');
      const field = el('plannerInterval');
      const reports = el('plannerReports');
      const expand = el('plannerExpand'), details = el('plannerDetails'), activity = el('plannerActivity');
      check(!details.hidden && !activity.children.length && el('plannerModel').textContent, 'Stale planner pane');
      check(field.valueAsNumber === (reconnected ? 42 : 15), 'Wrong initial review interval');
      check(reports.checked === !reconnected, 'Wrong initial report timing');
      if (!reconnected) {
        field.value = '1';
        field.dispatchEvent(new Event('change'));
        check(field.valueAsNumber === 15 && el('plannerSettingError').textContent, 'Invalid interval accepted');
        field.value = '42';
        field.dispatchEvent(new Event('change'));
        await until(() => s.plannerInterval === 42, 'live review interval');
        reports.click();
        await until(() => s.plannerReports === false, 'fixed review timing');
        check(!el('plannerSettingError').textContent, 'Unexpected settings error');
      }
      expand.click();
      check(details.hidden && expand.getAttribute('aria-expanded') === 'false', 'Planner did not collapse');
      s.ws.dispatchEvent(new MessageEvent('message', {data:JSON.stringify({
        kind:'planner_activity', activity:{
          goal:'Sort the queue', latest_update:'High priority first', directive_number:2,
          directive:{text:'Read the top row', accepted:true},
          queue:{text:'1. Check <em>priority</em>\n2. Read status', accepted:true},
          message:{text:'Use the left pane', accepted:false},
          reports:[{directive_number:1, text:'<b>Two queues</b>'}]
        }
      })}));
      check(details.hidden && el('plannerText').textContent.includes('Use the left pane'), 'Lost collapsed progress');
      expand.click();
      check(!details.hidden && expand.getAttribute('aria-expanded') === 'true', 'Planner did not open');
      check(activity.textContent.includes('Directive #2 · received') && activity.textContent.includes('Message · awaiting receipt')
        && activity.textContent.includes('Queue · received') && activity.textContent.includes('<em>priority</em>') && !activity.querySelector('em')
        && activity.textContent.includes('Skydive · #1') && activity.textContent.includes('High priority first')
        && activity.textContent.includes('<b>Two queues</b>') && !activity.querySelector('b'), 'Incorrect planner exchange');
      expand.click();
      s.ws.dispatchEvent(new MessageEvent('message', {data:JSON.stringify({
        kind:'planner_activity', activity:{
          goal:'Sort the queue', directive_number:2, reports:[],
          directive:{text:'Read the top row', accepted:true},
          queue:{text:'1. Read status\n2. Sort', accepted:false}
        }
      })}));
      check(el('plannerText').textContent === '1. Read status' && activity.textContent.includes('2. Sort'),
        'Collapsed planner should show the first priority and keep the rest in details');
      check(el('plannerToggle').getClientRects().length > 0, 'Collapsed pane hid pause');
      el('plannerToggle').click();
      await until(() => el('plannerToggle').textContent === 'Resume', 'local planner pause');
      check(details.hidden && !activity.children.length, 'Pause left a stale directive');
      expand.click();
      el('plannerToggle').click();
      await until(() => el('plannerToggle').textContent === 'Pause', 'local planner resume');
      el('plannerToggle').click();
      await until(() => el('plannerToggle').textContent === 'Resume', 'pause before typing');
    }
    el('promptInput').value = 'Check the queue';
    el('sendBtn').click();
    if (PLANNER) {
      await until(() => el('plannerText').textContent.includes('queued'), 'queued planner input');
      check(el('plannerText').textContent.includes('/planner resume'), 'Planner status hidden');
      check(el('plannerActivity').textContent.includes('Check the queue'), 'Missing queued goal');
      el('plannerExpand').click();
    } else {
      await until(() => messages.length, 'typed input');
      const [message] = messages;
      check(message.type === 'input.text.append' && message.text === 'Check the queue'
        && message.event_id && message.submission_id, 'Unexpected typed input');
    }
    channel.send(JSON.stringify({type:'computer.safety.started'}));
    await until(() => el('notice').className === 'warn', 'safety warning');
    check(messages.length === (PLANNER ? 0 : 1), 'Extra typed input');
    await disconnect(s);
    check(el('plannerPanel').hidden && !el('plannerActivity').children.length, 'Stale planner controls');
    button.dispatchEvent(new MouseEvent('click', {detail:2}));
    check(!current, 'Double-clicking Stop started another session');
    check(!el('notice').textContent, 'Warning remained after Stop');
  } finally {
    window.fetch = originalFetch;
    peer.close();
  }
}
async function offline() {
  if (PLANNER) {
    check(!el('micEnabled').checked, 'Planner enabled the microphone by default');
    check(el('promptInput').placeholder.includes('planner'), 'Missing planner prompt');
  }
  const icon = new Image();
  icon.src = document.querySelector('link[rel="icon"]').href;
  await Promise.all([icon.decode(), document.querySelector('#topbar img').decode()]);
  await checkOverlay();
  check(!current && el('sessionBtn').textContent === 'Connect', 'Overlay started a connection');
  let offers = 0, canceled = 0;
  const originalFetch = window.fetch;
  window.fetch = (url, options) => {
    if (url !== '/offer') return originalFetch(url, options);
    offers++;
    return new Promise((_, reject) => options.signal.addEventListener('abort', () => {
      canceled++;
      reject(new DOMException('Canceled', 'AbortError'));
    }, {once:true}));
  };
  let release;
  const deferred = new Promise(resolve => { release = resolve; });
  const track = canvas.captureStream(1).getVideoTracks()[0];
  navigator.mediaDevices.getUserMedia = () => deferred;
  el('micEnabled').checked = true;
  el('sessionBtn').click();
  const first = current;
  await until(() => first.ws.readyState === WebSocket.OPEN, 'first socket');
  await disconnect(first);
  release({getTracks:() => [track], getAudioTracks:() => [track]});
  await until(() => track.readyState === 'ended', 'late mic cleanup');
  navigator.mediaDevices.getUserMedia = () => Promise.reject(new Error('Test denial'));
  const capture = canvas.captureStream.bind(canvas);
  let startedWithFrame = false;
  canvas.captureStream = fps => {
    startedWithFrame = greenAt(310, 330) > 145;
    return capture(fps);
  };
  for (let i = 0; i < 2; i++) {
    el('sessionBtn').click();
    const s = current;
    await until(() => s.pc?.localDescription, 'text fallback');
    check(startedWithFrame, 'Started streaming a placeholder');
    await until(() => s.pc.iceGatheringState === 'complete', 'ICE');
    await wait(150);
    await checkOverlay();
    await disconnect(s);
  }
  el('sessionBtn').click();
  const last = current;
  await until(() => last.pc?.localDescription, 'final offer');
  await until(() => !current, 'automatic disconnect');
  check(last.tracks.every(t => t.readyState === 'ended'), 'Session limit left a track running');
  check(last.pc.signalingState === 'closed', 'Session limit left the peer connected');
  check(el('notice').textContent.includes('time limit'), 'Missing timeout status');
  check(offers === 3 && canceled === 3, 'Uncanceled offers ' + offers + '/' + canceled);
  for (let i = 0; i < RAPID_COUNT; ++i) {
    el('sessionBtn').click();
    const s = current;
    await until(() => !current || s.pc?.localDescription, 'rapid reconnect');
    check(current === s, 'Rapid reconnect failed at ' + (i + 1) + ': ' + el('notice').textContent);
    await disconnect(s, i === RAPID_COUNT - 1);
  }
  check(offers === canceled, 'Rapid disconnect left an offer running');
  const rejection = 'Skydive offer failed (HTTP 403 Forbidden): Simulated denial';
  window.fetch = (url, options) => url === '/offer'
    ? Promise.resolve(Response.json({error:rejection}, {status:403}))
    : originalFetch(url, options);
  el('sessionBtn').click();
  const denied = current;
  await until(() => !current && denied.ws.readyState === WebSocket.CLOSED, 'offer rejection');
  check(el('notice').textContent === rejection, 'Missing offer rejection detail');
  window.fetch = originalFetch;
  await checkLocalSession({reject:true});
  await checkLocalSession();
  if (PLANNER) await checkLocalSession({reconnected:true});
}
async function live() {
  el('micEnabled').checked = false;
  for (const label of ['FIRST','SECOND']) {
    el('sessionBtn').click();
    const s = current;
    await until(() => !el('sendBtn').disabled, 'session created');
    el('promptInput').value = 'Use text1 to put ' + label + ' in large cyan ink above the green button.';
    el('sendBtn').click();
    await until(() => el('reply').textContent.toUpperCase().includes(label), 'reply ' + label);
    await visibleInk();
    await disconnect(s);
  }
}
async function voice() {
  el('micEnabled').checked = true;
  el('sessionBtn').click();
  const s = current;
  await until(() => !el('sendBtn').disabled, 'session created');
  check(s.mic?.enabled, 'No microphone track');
  el('muteMicBtn').click();
  check(!s.mic.enabled, 'Mute failed');
  el('muteMicBtn').click();
  check(s.mic.enabled, 'Unmute failed');
  await until(() => el('reply').textContent.toUpperCase().includes('OCEAN'), 'spoken instruction', 18);
  await visibleInk();
  await stats(s);
  uiLog('[VOICE] ' + el('audioStats').textContent);
  check(s.micEnergy > 0, 'No microphone signal measured');
  el('clearAudioBtn').click();
  await wait(500);
  await disconnect(s);
}
await (TEST_MODE)();
"#;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Parser)]
#[command(about = "Run the actual freefall page in a disposable Chrome profile")]
struct Args {
    /// Exercise parent-directed text routing with the local peer.
    #[arg(long, conflicts_with = "live")]
    planner: bool,
    #[arg(long)]
    live: bool,
    #[arg(long, requires = "live")]
    voice: bool,
    #[arg(long, default_value_os_t = default_binary())]
    binary: PathBuf,
}

fn default_binary() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("target/release/freefall")
}

fn synthetic_mic(tmp: &Path) -> Result<Vec<String>> {
    let path = tmp.join("spoken.wav");
    let status = StdCommand::new("espeak-ng")
        .args(["-v", "en-us", "-s", "145", "-w"])
        .arg(&path)
        .arg("Write the word Ocean in large cyan letters above the green button.")
        .status()
        .context("running espeak-ng")?;
    ensure!(status.success(), "espeak-ng failed with {status}");

    let (spec, samples) = {
        let mut reader = WavReader::open(&path)?;
        let spec = reader.spec();
        let samples: Vec<i16> = reader.samples::<i16>().collect::<Result<_, _>>()?;
        (spec, samples)
    };
    let mut writer = WavWriter::create(&path, spec)?;
    let silence = 4 * spec.sample_rate as usize * spec.channels as usize;
    for _ in 0..silence {
        writer.write_sample(0i16)?;
    }
    for sample in samples {
        writer.write_sample(sample)?;
    }
    for _ in 0..silence {
        writer.write_sample(0i16)?;
    }
    writer.finalize()?;

    Ok(vec![
        "--use-fake-device-for-media-stream".into(),
        "--use-fake-ui-for-media-stream".into(),
        format!(
            "--use-file-for-fake-audio-capture={}%noloop",
            path.display()
        ),
    ])
}

async fn wait_for_value<T>(mut read: impl FnMut() -> Option<T>, label: &str) -> Result<T> {
    for _ in 0..160 {
        if let Some(value) = read() {
            return Ok(value);
        }
        sleep(Duration::from_millis(50)).await;
    }
    bail!("Timed out waiting for {label}")
}

fn extract_loopback_url(text: &str) -> Option<String> {
    let prefix = "http://127.0.0.1:";
    let start = text.find(prefix)?;
    let rest = &text[start + prefix.len()..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && rest.as_bytes().get(digits) == Some(&b'/') {
        Some(text[start..start + prefix.len() + digits + 1].to_owned())
    } else {
        None
    }
}

async fn check_origin(client: &reqwest::Client, url: &str) -> Result<()> {
    let response = client
        .post(format!("{url}offer"))
        .header("Origin", "https://example.invalid")
        .send()
        .await?;
    ensure!(
        response.status() == 403,
        "Unexpected cross-origin access (status {})",
        response.status()
    );

    let response = client
        .get(url)
        .header("Host", "example.invalid")
        .send()
        .await?;
    ensure!(
        response.status() == 403,
        "Unexpected external host access (status {})",
        response.status()
    );

    let body = json!({"id": "00000000-0000-4000-b000-000000000000", "sdp": "offline"});
    let response = client
        .post(format!("{url}offer"))
        .header("Origin", url.trim_end_matches('/'))
        .json(&body)
        .send()
        .await?;
    ensure!(
        response.status() == 409,
        "Offer allowed without an active connection (status {})",
        response.status()
    );
    Ok(())
}

async fn connect_ws(ws_url: &str, origin: Option<&str>) -> Result<WsStream> {
    let mut request = ws_url.into_client_request()?;
    if let Some(origin) = origin {
        request
            .headers_mut()
            .insert("Origin", HeaderValue::from_str(origin)?);
    }
    let (stream, _) = tokio_tungstenite::connect_async(request).await?;
    Ok(stream)
}

async fn recv_binary(ws: &mut WsStream) -> Result<()> {
    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Binary(_) => return Ok(()),
            Message::Ping(_) | Message::Pong(_) => {}
            other => bail!("Expected binary WebSocket frame, got {other:?}"),
        }
    }
    bail!("WebSocket closed before binary frame")
}

async fn recv_json(ws: &mut WsStream) -> Result<Value> {
    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Text(text) => return Ok(serde_json::from_str(&text)?),
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => bail!("DevTools WebSocket closed"),
            _ => {}
        }
    }
    bail!("DevTools WebSocket ended")
}

async fn check_handoff(url: &str) -> Result<()> {
    let ws_base = url.replacen("http://", "ws://", 1);
    let origin = url.trim_end_matches('/');

    timeout(Duration::from_secs(5), async {
        let first_url = format!("{ws_base}ws?id={}", Uuid::new_v4());
        let mut first = connect_ws(&first_url, Some(origin)).await?;
        recv_binary(&mut first).await?;

        // Simulate Chrome opening the next socket while the close frame is still in flight.
        let second_url = format!("{ws_base}ws?id={}", Uuid::new_v4());
        let second_origin = origin.to_owned();
        let mut pending =
            tokio::spawn(async move { connect_ws(&second_url, Some(&second_origin)).await });
        if let Ok(joined) = timeout(Duration::from_millis(100), &mut pending).await {
            let mut second = joined??;
            let _ = second.close(None).await;
            bail!("Two simultaneous sessions were allowed");
        }
        let _ = first.close(None).await;
        drop(first);

        let mut second = pending.await??;
        recv_binary(&mut second).await?;
        let _ = second.close(None).await;
        Ok(())
    })
    .await
    .context("Timed out waiting for WebSocket handoff")?
}

async fn exercise(client: &reqwest::Client, tmp: &Path, url: &str, driver: &str) -> Result<()> {
    // Chrome chooses a private debugging port for this disposable profile only.
    let active = tmp.join("chrome/DevToolsActivePort");
    let port = wait_for_value(
        || {
            fs::read_to_string(&active).ok().and_then(|s| {
                s.lines()
                    .next()
                    .filter(|l| !l.is_empty())
                    .map(str::to_owned)
            })
        },
        "test browser",
    )
    .await?;

    let tabs: Vec<Value> = client
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .send()
        .await?
        .json()
        .await?;
    let debugger_url = tabs
        .iter()
        .find(|t| t["type"] == "page" && t["url"] == "about:blank")
        .and_then(|t| t["webSocketDebuggerUrl"].as_str())
        .context("Missing about:blank page target")?;

    let mut ws = connect_ws(debugger_url, None).await?;
    ws.send(Message::Text(
        json!({"id": 1, "method": "Page.enable"}).to_string().into(),
    ))
    .await?;
    ws.send(Message::Text(
        json!({"id": 2, "method": "Page.navigate", "params": {"url": url}})
            .to_string()
            .into(),
    ))
    .await?;

    timeout(Duration::from_secs(8), async {
        loop {
            let msg = recv_json(&mut ws).await?;
            if msg["method"] == "Page.loadEventFired" {
                return Ok::<_, anyhow::Error>(());
            }
        }
    })
    .await
    .context("Timed out waiting for Page.loadEventFired")??;

    let expression = format!("(async () => {{\n{driver}\n}})()");
    ws.send(Message::Text(
        json!({
            "id": 3,
            "method": "Runtime.evaluate",
            "params": {"expression": expression, "awaitPromise": true}
        })
        .to_string()
        .into(),
    ))
    .await?;

    let response = timeout(Duration::from_secs(55), async {
        loop {
            let msg = recv_json(&mut ws).await?;
            if msg["id"] == 3 {
                return Ok::<_, anyhow::Error>(msg);
            }
        }
    })
    .await
    .context("Timed out waiting for browser driver")??;

    if let Some(error) = response.get("error") {
        bail!("{error}");
    }
    if let Some(details) = response["result"].get("exceptionDetails") {
        let message = details["exception"]["description"]
            .as_str()
            .or_else(|| details["text"].as_str())
            .unwrap_or("Browser exception");
        bail!("{message}");
    }
    Ok(())
}

async fn stop(proc: &mut Child) -> Result<()> {
    if proc.try_wait()?.is_some() {
        return Ok(());
    }
    #[cfg(unix)]
    if let Some(pid) = proc.id().and_then(|id| Pid::from_raw(id as i32)) {
        let _ = kill_process(pid, Signal::TERM);
    }
    #[cfg(not(unix))]
    {
        let _ = proc.kill().await;
    }
    if timeout(Duration::from_secs(6), proc.wait()).await.is_err() {
        let _ = proc.kill().await;
        let _ = proc.wait().await;
        bail!("Process did not exit after SIGTERM");
    }
    Ok(())
}

async fn check_capture_failure(binary: &Path, tmp: &Path) -> Result<()> {
    let trace = tmp.join("no-display.jsonl");
    let log_path = tmp.join("no-display.log");
    let log = File::create(&log_path)?;
    let log_err = log.try_clone()?;

    let mut cmd = Command::new(binary);
    for key in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "SWAYSOCK",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "NIRI_SOCKET",
        "UMBRIEL_SOCKET",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("HOME", tmp)
        .env("CODEX_HOME", tmp)
        .env("XDG_RUNTIME_DIR", tmp)
        .env("PULSE_SERVER", format!("unix:{}/disabled", tmp.display()))
        .args([
            "--mode",
            "linux",
            "--no-overlay",
            "--transport",
            "chrome",
            "--timeout",
            "7",
            "--trace",
        ])
        .arg(&trace)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));

    let mut proc = cmd.spawn().context("spawning capture failure probe")?;
    let waited = timeout(Duration::from_secs(16), proc.wait()).await;
    let status = match waited {
        Ok(res) => res?,
        Err(_) => {
            let _ = stop(&mut proc).await;
            bail!("Capture failure check timed out");
        }
    };

    let output = fs::read_to_string(&log_path)?;
    let tail = &output[output.len().saturating_sub(500)..];
    ensure!(
        status.code() == Some(1) && output.contains("freefall: Screen capture failed"),
        "Missing display returned {:?}. {:?}",
        status.code(),
        tail
    );
    let events: Vec<String> = fs::read_to_string(&trace)?
        .lines()
        .map(|line| {
            let v: Value = serde_json::from_str(line)?;
            Ok(v["dir"].as_str().unwrap_or_default().to_owned())
        })
        .collect::<Result<_>>()?;
    ensure!(
        events.iter().any(|d| d == "end") && !events.iter().any(|d| d == "start"),
        "Expected a local capture failure before signaling, got {events:?}"
    );
    println!("Chrome reported missing display before signaling");
    Ok(())
}

fn check_trace(trace: &Path, live: bool, voice: bool, planner: bool) -> Result<()> {
    let events: Vec<Value> = fs::read_to_string(trace)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let expected = if voice {
        1
    } else if live {
        2
    } else {
        9 + RAPID_CONNECTIONS + usize::from(planner)
    };
    let ends = events.iter().filter(|e| e["dir"] == "end").count();
    if ends != expected {
        let dirs: Vec<_> = events
            .iter()
            .map(|e| e["dir"].as_str().unwrap_or(""))
            .collect();
        bail!("Missing disconnect event in {dirs:?}");
    }
    let errors: Vec<_> = events
        .iter()
        .filter(|e| e["event"]["type"] == "error")
        .collect();
    ensure!(
        !events.iter().any(|e| e["dir"] == "failure"),
        "Execution error"
    );
    if live {
        ensure!(errors.is_empty(), "Unexpected protocol error");
    } else {
        ensure!(
            errors.len() == 1 && errors[0]["event"]["error"]["code"] == "rate_limit_exceeded",
            "Expected only the simulated usage limit rejection"
        );
    }
    for entry in &events {
        let message = entry["event"]["message"].as_str().unwrap_or_default();
        if !live && message == "[FATAL] Skydive offer failed (HTTP 403 Forbidden): Simulated denial"
        {
            continue;
        }
        if message.starts_with("[JS ERR]")
            || message.starts_with("[JS REJECT]")
            || message.starts_with("[FATAL]")
        {
            bail!("{message}");
        }
        if message.starts_with("[VOICE]") || message.starts_with("[SKYDIVE TEXT]") {
            println!("{message}");
        }
    }
    if voice {
        ensure!(
            !events
                .iter()
                .any(|e| e["event"]["type"] == "input.text.append"),
            "Unexpected text steering in voice test"
        );
    }
    if live {
        let commands: Vec<&str> = events
            .iter()
            .filter(|e| e["event"]["type"] == "computer.commands")
            .filter_map(|e| e["event"]["updates"].as_array())
            .flatten()
            .filter(|u| u["op"] == "ready")
            .filter_map(|u| u["command"]["type"].as_str())
            .collect();
        ensure!(
            !commands
                .iter()
                .any(|kind| matches!(*kind, "computer.click" | "computer.text" | "computer.press")),
            "Unrequested input during annotation task: {commands:?}"
        );
    }
    if live && !voice {
        let accepted = events
            .iter()
            .filter(|e| e["event"]["type"] == "input.accepted")
            .count();
        ensure!(accepted == 2, "Text steering not acknowledged");
    }
    if !live {
        ensure!(
            !events.iter().any(|e| e["dir"] == "start"),
            "Offline test tried signaling"
        );
    }
    println!("Verified {expected} browser connections and disconnects");
    Ok(())
}

async fn run(args: Args) -> Result<()> {
    let chrome_bin = chrome().context("Chrome or Chromium is required")?;
    let tmp_dir = tempfile::Builder::new().prefix("freefall-ui-").tempdir()?;
    let tmp = tmp_dir.path();

    if !args.live {
        check_capture_failure(&args.binary, tmp).await?;
    }

    let trace = tmp.join("browser.jsonl");
    let log_path = tmp.join("server.log");
    let mode = if args.voice {
        "voice"
    } else if args.live {
        "live"
    } else {
        "offline"
    };
    let driver = DRIVER
        .replace("TEST_MODE", mode)
        .replace("RAPID_COUNT", &RAPID_CONNECTIONS.to_string());

    let log = File::create(&log_path)?;
    let log_err = log.try_clone()?;
    let mut server_cmd = Command::new(&args.binary);
    server_cmd
        .args(["--ui", "--trace"])
        .arg(&trace)
        .args(["--timeout", if args.live { "30" } else { "2" }])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    if !args.live {
        let settings = tmp.join("settings.toml");
        fs::write(&settings, "")?;
        server_cmd
            .env("CODEX_HOME", tmp)
            .env("XDG_CONFIG_HOME", tmp)
            .arg("--config")
            .arg(settings)
            .arg(if args.planner {
                "--planner"
            } else {
                "--no-planner"
            });
    }
    let mut server = server_cmd.spawn().context("starting freefall --ui")?;

    let body_result: Result<()> = async {
        let url = wait_for_value(
            || {
                fs::read_to_string(&log_path)
                    .ok()
                    .and_then(|s| extract_loopback_url(&s))
            },
            "local server",
        )
        .await?;

        let client = reqwest::Client::new();
        check_origin(&client, &url).await?;
        if !args.live {
            check_handoff(&url).await?;
        }

        let mut chrome_cmd = Command::new(&chrome_bin);
        chrome_cmd
            .args(["--headless=new", "--remote-debugging-port=0"])
            .args(if args.voice {
                synthetic_mic(tmp)?
            } else {
                Vec::new()
            })
            .args([
                &format!("--user-data-dir={}/chrome", tmp.display()),
                "--no-first-run",
                "--password-store=basic",
                "--mute-audio",
                "--disable-background-networking",
                "--autoplay-policy=no-user-gesture-required",
                "about:blank",
            ])
            .env("PULSE_SERVER", format!("unix:{}/disabled", tmp.display()))
            .env("CODEX_HOME", tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut proc = chrome_cmd.spawn().context("starting headless Chrome")?;

        let exercise_result = exercise(&client, tmp, &url, &driver).await;
        let stop_chrome = stop(&mut proc).await;
        exercise_result?;
        stop_chrome?;
        Ok(())
    }
    .await;

    let stop_server = stop(&mut server).await;
    body_result?;
    stop_server?;

    let status = server.try_wait()?.context("Server status unavailable")?;
    ensure!(
        status.code() == Some(0),
        "Server exited with {:?}",
        status.code()
    );
    check_trace(&trace, args.live, args.voice, args.planner)?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    run(Args::parse()).await
}
