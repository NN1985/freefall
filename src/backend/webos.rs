//! LG webOS TV backend over the local SSAP WebSocket API (with optional MJPEG capture).
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    io::Write,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use image::ImageFormat;
use reqwest::Client;
use rustls::{
    CertificateError, DigitallySignedStruct, Error as TlsError, OtherError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpStream, UdpSocket},
    sync::{Mutex as AsyncMutex, mpsc, oneshot},
    time::{sleep, timeout},
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_tungstenite::{client_async, tungstenite::Message};
use tokio_util::sync::CancellationToken;

use super::{
    capture::{ActionBanner, Dimensions, convert_frame},
    ios::extract_mjpeg_frame,
    keys,
};
use crate::{
    config::{default_config_dir, default_state_dir},
    cursor::Cursor,
    frame::{FrameEncoding, VideoFrame},
    mirror::Mirror,
    options::Options,
    protocol::Screen,
};

/// 16:9 landscape frame matching `ssap://tv/executeOneShot`'s native 960x540 output
/// (half of webOS's 1920x1080 logical UI, even dimensions for H.264).
pub const SCREEN: Screen = Screen {
    width: 960,
    height: 540,
    ink: false,
};

const WEBOS_LOGICAL_WIDTH: i32 = 1920;
const WEBOS_LOGICAL_HEIGHT: i32 = 1080;

const DEFAULT_SECURE_PORT: u16 = 3001;
const DEFAULT_INSECURE_PORT: u16 = 3000;
const PAIRED_TVS_FILE_NAME: &str = "webos-tvs.json";
const LEGACY_KEYS_FILE_NAME: &str = "webos-keys.json";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PAIR_TIMEOUT: Duration = Duration::from_secs(60);
const RPC_TIMEOUT: Duration = Duration::from_secs(8);
const SSDP_TIMEOUT: Duration = Duration::from_secs(2);
const UPNP_FETCH_TIMEOUT: Duration = Duration::from_millis(800);
const MJPEG_FRESHNESS: Duration = Duration::from_millis(1500);
const MJPEG_FIRST_WAIT: Duration = Duration::from_millis(200);
const MJPEG_MAX_BUFFER: usize = 8 * 1024 * 1024;

/// Re-zero the pointer after this much inactivity in case someone used the physical remote.
const POINTER_RECALIBRATE_IDLE: Duration = Duration::from_secs(30);
/// Calibrated on LG webOS 26 (OLED77G5WUA): `dx/dy = ±50` moves 58px in 1920x1080 space,
/// and `dx/dy = ±5` moves 11px in 1920x1080 space.
const BIG_STEP_DELTA: i32 = 50;
const BIG_STEP_PX: i32 = 58;
const MED_STEP_DELTA: i32 = 5;
const MED_STEP_PX: i32 = 11;
const SLAM_STEPS: usize = 36; // 36 * 58 = 2088 > 1920
const STEP_DELAY: Duration = Duration::from_millis(5);
const TOAST_MAX_CHARS: usize = 160;
const TOAST_DEDUP_WINDOW: Duration = Duration::from_secs(3);

const REGISTER_PERMISSIONS: &[&str] = &[
    "LAUNCH",
    "LAUNCH_WEBAPP",
    "APP_TO_APP",
    "CLOSE",
    "TEST_OPEN",
    "TEST_PROTECTED",
    "CONTROL_AUDIO",
    "CONTROL_DISPLAY",
    "CONTROL_INPUT_JOYSTICK",
    "CONTROL_INPUT_MEDIA_RECORDING",
    "CONTROL_INPUT_MEDIA_PLAYBACK",
    "CONTROL_INPUT_TV",
    "CONTROL_POWER",
    "READ_APP_STATUS",
    "READ_CURRENT_CHANNEL",
    "READ_INPUT_DEVICE_LIST",
    "READ_NETWORK_STATE",
    "READ_RUNNING_APPS",
    "READ_TV_CHANNEL_LIST",
    "WRITE_NOTIFICATION_TOAST",
    "READ_POWER_STATE",
    "READ_COUNTRY_INFO",
    "CONTROL_INPUT_TEXT",
    "CONTROL_MOUSE_AND_KEYBOARD",
    "READ_INSTALLED_APPS",
    "READ_UPDATE_INFO",
];

/// An LG webOS TV discovered on the local network or specified manually for pairing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredTv {
    /// Stable TV identifier (SSDP USN/UUID when discovered, or host fallback).
    pub id: String,
    /// Human-readable TV name (from UPnP friendlyName/modelNumber or host).
    pub name: String,
    /// Last known IP or hostname.
    pub address: String,
    /// Normalized WebSocket URL (`wss://<host>:3001` or `ws://<host>:3000`).
    pub url: String,
}

/// A paired LG webOS TV persisted in the per-user Freefall state directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedTv {
    pub id: String,
    pub name: String,
    pub address: String,
    pub url: String,
    pub client_key: String,
    /// Pinned SHA-256 hex digest of the TV's leaf TLS certificate (if connected over `wss://`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_sha256: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PairedTvStore {
    #[serde(default)]
    tvs: Vec<PairedTv>,
}

/// Progress updates reported by [`pair_tv`] for interactive UIs such as the control bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairProgress {
    Connecting,
    WaitingForAccept { remaining_secs: u64 },
    Paired(PairedTv),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebosConfig {
    pub url: Option<String>,
    pub client_key: Option<String>,
    pub cert_sha256: Option<String>,
    pub tv_id: Option<String>,
    pub tv_name: Option<String>,
    pub mjpeg_url: Option<String>,
    pub toasts: bool,
    pub state_dir: Option<PathBuf>,
    pub legacy_config_dir: Option<PathBuf>,
}

impl WebosConfig {
    pub fn from_options(opts: &Options) -> Self {
        Self::resolve(
            opts,
            |name| std::env::var(name).ok(),
            default_state_dir(),
            default_config_dir(),
        )
    }

    fn resolve(
        opts: &Options,
        env: impl Fn(&str) -> Option<String>,
        state_dir: Option<PathBuf>,
        legacy_config_dir: Option<PathBuf>,
    ) -> Self {
        let explicit_url = opts
            .webos_url
            .clone()
            .or_else(|| env("FREEFALL_WEBOS_URL"))
            .or_else(|| opts.loaded_config.webos_url.clone())
            .and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| normalize_ws_url(t))
            });

        let explicit_key = opts
            .webos_key
            .clone()
            .or_else(|| env("FREEFALL_WEBOS_KEY"))
            .or_else(|| opts.loaded_config.webos_key.clone())
            .and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            });

        let mjpeg_url = opts
            .webos_mjpeg_url
            .clone()
            .or_else(|| env("FREEFALL_WEBOS_MJPEG_URL"))
            .or_else(|| opts.loaded_config.webos_mjpeg_url.clone())
            .and_then(|s| {
                let t = s.trim();
                if t.is_empty() || t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("off") {
                    None
                } else {
                    Some(t.to_owned())
                }
            });

        let paired = load_paired_tvs_in(state_dir.as_deref(), legacy_config_dir.as_deref());
        let matched = if let Some(ref sel_id) = opts.webos_tv_id {
            paired.iter().find(|tv| &tv.id == sel_id).cloned()
        } else if let Some(ref url) = explicit_url {
            let host = host_from_url(url);
            paired
                .iter()
                .find(|tv| tv.url == *url || host.as_deref().is_some_and(|h| tv.address == h))
                .cloned()
        } else {
            paired.first().cloned()
        };

        let url = explicit_url.or_else(|| matched.as_ref().map(|tv| tv.url.clone()));
        let client_key = explicit_key.or_else(|| matched.as_ref().map(|tv| tv.client_key.clone()));
        let cert_sha256 = matched.as_ref().and_then(|tv| tv.cert_sha256.clone());
        let tv_id = matched.as_ref().map(|tv| tv.id.clone());
        let tv_name = matched.as_ref().map(|tv| tv.name.clone());

        Self {
            url,
            client_key,
            cert_sha256,
            tv_id,
            tv_name,
            mjpeg_url,
            toasts: opts.webos_toasts_enabled(),
            state_dir,
            legacy_config_dir,
        }
    }
}

pub(crate) fn normalize_ws_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        return trimmed.to_owned();
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        return format!("wss://{rest}");
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        return format!("ws://{rest}");
    }
    if let Some((_, port_str)) = trimmed.rsplit_once(':')
        && let Ok(port) = port_str.parse::<u16>()
    {
        let scheme = if port == DEFAULT_INSECURE_PORT {
            "ws"
        } else {
            "wss"
        };
        return format!("{scheme}://{trimmed}");
    }
    format!("wss://{trimmed}:{DEFAULT_SECURE_PORT}")
}

pub fn manual_discovered_tv(raw_address: &str) -> Result<DiscoveredTv> {
    let trimmed = raw_address.trim();
    ensure!(!trimmed.is_empty(), "Enter a TV IP address or hostname");
    let url = normalize_ws_url(trimmed);
    let address = host_from_url(&url).unwrap_or_else(|| trimmed.to_owned());
    Ok(DiscoveredTv {
        id: format!("manual:{address}"),
        name: format!("LG TV ({address})"),
        address,
        url,
    })
}

fn host_from_url(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
}

fn paired_tvs_path(state_dir: &Path) -> PathBuf {
    state_dir.join(PAIRED_TVS_FILE_NAME)
}

fn legacy_keys_path(config_dir: &Path) -> PathBuf {
    config_dir.join("freefall").join(LEGACY_KEYS_FILE_NAME)
}

/// Load paired TVs from the default per-user state directory, moving any
/// `~/.config/freefall/webos-keys.json` entries into it and removing that file.
pub fn load_paired_tvs() -> Vec<PairedTv> {
    load_paired_tvs_in(
        default_state_dir().as_deref(),
        default_config_dir().as_deref(),
    )
}

pub fn load_paired_tvs_in(
    state_dir: Option<&Path>,
    legacy_config_dir: Option<&Path>,
) -> Vec<PairedTv> {
    let mut store: PairedTvStore = state_dir
        .map(paired_tvs_path)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    if let (Some(dir), Some(cfg_dir)) = (state_dir, legacy_config_dir) {
        let legacy = legacy_keys_path(cfg_dir);
        if let Ok(data) = std::fs::read_to_string(&legacy)
            && let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(&data)
        {
            for (host, key) in map {
                let host = host.trim().to_owned();
                let key = key.trim().to_owned();
                if host.is_empty() || key.is_empty() {
                    continue;
                }
                let url = normalize_ws_url(&host);
                let already = store
                    .tvs
                    .iter()
                    .any(|tv| tv.address == host || tv.url == url);
                if !already {
                    store.tvs.push(PairedTv {
                        id: format!("legacy:{host}"),
                        name: format!("LG TV ({host})"),
                        address: host,
                        url,
                        client_key: key,
                        cert_sha256: None,
                    });
                }
            }
            // A leftover file would bring forgotten TVs back on the next load.
            if let Err(e) = write_paired_tv_store(dir, &store)
                .and_then(|()| std::fs::remove_file(&legacy).map_err(Into::into))
            {
                eprintln!("[WEBOS] Warning: could not migrate legacy webOS keys: {e:#}");
            }
        }
    }

    store.tvs
}

pub fn save_paired_tv(tv: PairedTv) -> Result<()> {
    let dir = default_state_dir().context("Could not resolve Freefall state directory")?;
    save_paired_tv_in(&dir, tv)
}

pub fn save_paired_tv_in(state_dir: &Path, tv: PairedTv) -> Result<()> {
    let mut store: PairedTvStore = std::fs::read_to_string(paired_tvs_path(state_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if let Some(existing) = store
        .tvs
        .iter_mut()
        .find(|e| e.id == tv.id || e.address == tv.address || e.url == tv.url)
    {
        *existing = tv;
    } else {
        store.tvs.push(tv);
    }
    write_paired_tv_store(state_dir, &store)
}

pub fn forget_paired_tv(id: &str) -> Result<bool> {
    let dir = default_state_dir().context("Could not resolve Freefall state directory")?;
    forget_paired_tv_in(&dir, id)
}

pub fn forget_paired_tv_in(state_dir: &Path, id: &str) -> Result<bool> {
    let mut store: PairedTvStore = std::fs::read_to_string(paired_tvs_path(state_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let before = store.tvs.len();
    store.tvs.retain(|tv| tv.id != id);
    let removed = store.tvs.len() != before;
    if removed {
        write_paired_tv_store(state_dir, &store)?;
    }
    Ok(removed)
}

fn write_paired_tv_store(state_dir: &Path, store: &PairedTvStore) -> Result<()> {
    std::fs::create_dir_all(state_dir)
        .with_context(|| format!("Failed to create {}", state_dir.display()))?;
    let path = paired_tvs_path(state_dir);
    let mut tmp = NamedTempFile::new_in(state_dir)
        .with_context(|| format!("Failed to create temp file in {}", state_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let json = serde_json::to_string_pretty(store)?;
    tmp.write_all(json.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.flush()?;
    tmp.persist(&path)
        .with_context(|| format!("Failed to save paired webOS TVs to {}", path.display()))?;
    Ok(())
}

fn parse_ssdp_header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    response.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn extract_ssdp_uuid(usn: &str) -> Option<String> {
    let lower = usn.to_ascii_lowercase();
    let idx = lower.find("uuid:")?;
    let rest = &usn[idx + 5..];
    let uuid = rest.split("::").next().unwrap_or(rest).trim();
    (!uuid.is_empty()).then(|| uuid.to_owned())
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let val = xml[start..end].trim();
    (!val.is_empty()).then_some(val)
}

fn clean_tv_display_name(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .strip_prefix("[LG] webOS TV ")
        .or_else(|| raw.trim().strip_prefix("[LG] "))
        .or_else(|| raw.trim().strip_prefix("webOS TV "))
        .unwrap_or(raw.trim());
    if cleaned.is_empty() {
        raw.trim().to_owned()
    } else if cleaned.to_ascii_lowercase().starts_with("lg ") {
        cleaned.to_owned()
    } else {
        format!("LG {cleaned}")
    }
}

const UPNP_MAX_BODY_BYTES: usize = 64 * 1024;
const SSDP_RESEND_DELAY: Duration = Duration::from_millis(700);

fn validate_upnp_location(location: &str, expected_ip: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(location).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?;
    if !host.eq_ignore_ascii_case(expected_ip) {
        return None;
    }
    Some(url)
}

async fn fetch_upnp_tv_name(http: &Client, location: &str, expected_ip: &str) -> Option<String> {
    let url = validate_upnp_location(location, expected_ip)?;
    let mut resp = timeout(UPNP_FETCH_TIMEOUT, http.get(url).send())
        .await
        .ok()?
        .ok()?;
    let mut body = Vec::new();
    while body.len() < UPNP_MAX_BODY_BYTES {
        let chunk = timeout(UPNP_FETCH_TIMEOUT, resp.chunk()).await.ok()?.ok()?;
        let Some(chunk) = chunk else { break };
        let remaining = UPNP_MAX_BODY_BYTES - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    let xml = String::from_utf8_lossy(&body);
    let raw = extract_xml_tag(&xml, "friendlyName")
        .or_else(|| extract_xml_tag(&xml, "modelNumber"))
        .or_else(|| extract_xml_tag(&xml, "modelName"))?;
    Some(clean_tv_display_name(raw))
}

async fn send_ssdp_probes(sock: &UdpSocket, multicast: SocketAddrV4) {
    for st in ["urn:lge-com:service:webos-second-screen:1", "ssdp:all"] {
        let query = format!(
            "M-SEARCH * HTTP/1.1\r\n\
             HOST: 239.255.255.250:1900\r\n\
             MAN: \"ssdp:discover\"\r\n\
             MX: 2\r\n\
             ST: {st}\r\n\r\n"
        );
        let _ = sock.send_to(query.as_bytes(), multicast).await;
    }
}

/// Discover all LG webOS TVs on the local network via SSDP M-SEARCH.
/// Never runs automatically in the background; call only on explicit user action.
pub async fn discover_tvs(cancel: CancellationToken) -> Result<Vec<DiscoveredTv>> {
    let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .await
        .context("Failed to bind UDP socket for LG webOS SSDP discovery")?;
    let multicast = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
    send_ssdp_probes(&sock, multicast).await;

    let mut found: BTreeMap<String, (DiscoveredTv, Option<String>)> = BTreeMap::new();
    let start = Instant::now();
    let deadline = start + SSDP_TIMEOUT;
    let resend_at = start + SSDP_RESEND_DELAY;
    let mut resent = false;
    let mut buf = [0u8; 4096];
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let wait = if !resent {
            remaining.min(resend_at.saturating_duration_since(Instant::now()))
        } else {
            remaining
        };
        let recv = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("LG TV discovery canceled"),
            r = timeout(wait, sock.recv_from(&mut buf)) => r,
        };
        match recv {
            Ok(Ok((n, addr))) => {
                let text = String::from_utf8_lossy(&buf[..n]);
                let lower = text.to_ascii_lowercase();
                if !(lower.contains("webos") || lower.contains("lge-com")) {
                    continue;
                }
                let ip = addr.ip().to_string();
                let usn = parse_ssdp_header(&text, "usn");
                let location = parse_ssdp_header(&text, "location").map(str::to_owned);
                let id = usn
                    .and_then(extract_ssdp_uuid)
                    .unwrap_or_else(|| ip.clone());
                let entry = found.entry(ip.clone()).or_insert_with(|| {
                    (
                        DiscoveredTv {
                            id: id.clone(),
                            name: format!("LG TV ({ip})"),
                            address: ip.clone(),
                            url: format!("wss://{ip}:{DEFAULT_SECURE_PORT}"),
                        },
                        location.clone(),
                    )
                });
                if entry.1.is_none() && location.is_some() {
                    entry.1 = location;
                }
                if entry.0.id == ip && id != ip {
                    entry.0.id = id;
                }
            }
            Err(_) if !resent => {
                resent = true;
                send_ssdp_probes(&sock, multicast).await;
            }
            Ok(Err(_)) | Err(_) => break,
        }
    }

    let http = Client::builder()
        .connect_timeout(UPNP_FETCH_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|_| Client::new());

    let mut tvs = Vec::with_capacity(found.len());
    for (_, (mut tv, loc)) in found {
        if cancel.is_cancelled() {
            bail!("LG TV discovery canceled");
        }
        if let Some(location) = loc
            && let Some(name) = fetch_upnp_tv_name(&http, &location, &tv.address).await
        {
            tv.name = name;
        }
        tvs.push(tv);
    }
    tvs.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.address.cmp(&b.address)));
    Ok(tvs)
}

fn cert_sha256_hex(cert: &CertificateDer<'_>) -> String {
    let digest = Sha256::digest(cert.as_ref());
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[derive(Debug)]
struct PinningLanTvCertVerifier {
    pinned_sha256: Arc<Mutex<Option<String>>>,
    observed_sha256: Arc<Mutex<Option<String>>>,
}

#[derive(Debug)]
struct CertPinMismatchError(String);

impl std::fmt::Display for CertPinMismatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CertPinMismatchError {}

impl ServerCertVerifier for PinningLanTvCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, TlsError> {
        let observed = cert_sha256_hex(end_entity);
        *self.observed_sha256.lock().unwrap() = Some(observed.clone());
        let mut pinned = self.pinned_sha256.lock().unwrap();
        if let Some(expected) = pinned.as_deref() {
            if !expected.eq_ignore_ascii_case(&observed) {
                return Err(TlsError::InvalidCertificate(CertificateError::Other(
                    OtherError(Arc::new(CertPinMismatchError(format!(
                        "LG TV TLS certificate changed (expected {}, got {}); forget and re-pair the TV in Settings if you reset or updated it",
                        &expected[..expected.len().min(12)],
                        &observed[..observed.len().min(12)]
                    )))),
                )));
            }
        } else {
            *pinned = Some(observed);
        }
        Ok(ServerCertVerified::assertion())
    }

    #[allow(deprecated)]
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    #[allow(deprecated)]
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    #[allow(deprecated)]
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::ring::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

enum WebosStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for WebosStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WebosStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

fn build_pinned_tls_config(
    pinned_sha256: Arc<Mutex<Option<String>>>,
    observed_sha256: Arc<Mutex<Option<String>>>,
) -> Result<rustls::ClientConfig> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinningLanTvCertVerifier {
        pinned_sha256,
        observed_sha256,
    });
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("Failed to configure TLS for webOS")?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

fn validate_tv_sub_url(
    candidate: &str,
    origin_url: &str,
    secure_scheme: &str,
    insecure_scheme: &str,
    kind: &str,
) -> Result<reqwest::Url> {
    let origin = reqwest::Url::parse(origin_url)
        .with_context(|| format!("Invalid webOS origin URL: {origin_url}"))?;
    let origin_host = origin
        .host_str()
        .with_context(|| format!("Missing host in webOS origin URL: {origin_url}"))?;
    let parsed = reqwest::Url::parse(candidate)
        .with_context(|| format!("Invalid webOS {kind} URL: {candidate}"))?;
    let host = parsed
        .host_str()
        .with_context(|| format!("Missing host in webOS {kind} URL: {candidate}"))?;
    // TVs answer with their IP address even when configured by name. The pinned
    // certificate still ties those connections to the same TV.
    let named = !matches!(origin_host.parse(), Ok(std::net::IpAddr::V4(_)));
    ensure!(
        host.eq_ignore_ascii_case(origin_host) || named && host.parse::<Ipv4Addr>().is_ok(),
        "Refusing webOS {kind} URL pointing to unexpected host {host} (expected {origin_host})"
    );
    let scheme = parsed.scheme();
    if origin.scheme() == "wss" {
        ensure!(
            scheme == secure_scheme,
            "Refusing non-{secure_scheme} webOS {kind} URL for a TLS-pinned TV: {candidate}"
        );
    } else {
        ensure!(
            scheme == secure_scheme || scheme == insecure_scheme,
            "Unsupported webOS {kind} URL scheme '{scheme}': {candidate}"
        );
    }
    Ok(parsed)
}

async fn connect_ws(
    url_str: &str,
    pinned_sha256: Arc<Mutex<Option<String>>>,
    cancel: &CancellationToken,
) -> Result<(
    tokio_tungstenite::WebSocketStream<WebosStream>,
    Option<String>,
)> {
    let parsed = reqwest::Url::parse(url_str)
        .with_context(|| format!("Invalid webOS WebSocket URL: {url_str}"))?;
    let scheme = parsed.scheme();
    let host = parsed
        .host_str()
        .with_context(|| format!("Missing host in webOS URL: {url_str}"))?;
    let port = parsed.port().unwrap_or(if scheme == "wss" {
        DEFAULT_SECURE_PORT
    } else {
        DEFAULT_INSECURE_PORT
    });

    let tcp = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("LG TV connection canceled"),
        r = timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))) => r
            .map_err(|_| anyhow::anyhow!("TV is off or unreachable at {host}:{port}"))?
            .map_err(|e| anyhow::anyhow!("TV is off or unreachable at {host}:{port}: {e}"))?,
    };
    let _ = tcp.set_nodelay(true);

    let observed_sha256 = Arc::new(Mutex::new(None));
    let stream = match scheme {
        "ws" => WebosStream::Plain(tcp),
        "wss" => {
            let tls_cfg = build_pinned_tls_config(pinned_sha256, observed_sha256.clone())?;
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let server_name = ServerName::try_from(host.to_owned())
                .or_else(|_| ServerName::try_from("localhost"))
                .context("Invalid TLS server name")?;
            let tls = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("LG TV connection canceled"),
                r = timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp)) => r
                    .with_context(|| format!("TLS handshake timed out for {url_str}"))?
                    .with_context(|| format!("TLS handshake failed for {url_str}"))?,
            };
            WebosStream::Tls(Box::new(tls))
        }
        other => bail!("Unsupported webOS URL scheme '{other}' (expected ws:// or wss://)"),
    };

    let (ws, _resp) = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("LG TV connection canceled"),
        r = timeout(CONNECT_TIMEOUT, client_async(url_str, stream)) => r
            .with_context(|| format!("WebSocket handshake timed out for {url_str}"))?
            .with_context(|| format!("WebSocket handshake failed for {url_str}"))?,
    };
    let cert_fp = observed_sha256.lock().unwrap().clone();
    Ok((ws, cert_fp))
}

fn build_register_message(client_key: Option<&str>) -> Value {
    let mut payload = json!({
        "forcePairing": false,
        "pairingType": "PROMPT",
        "manifest": {
            "manifestVersion": 1,
            "appVersion": "1.0",
            "permissions": REGISTER_PERMISSIONS,
        }
    });
    if let Some(key) = client_key {
        payload["client-key"] = Value::String(key.to_owned());
    }
    json!({
        "type": "register",
        "id": "reg_0",
        "payload": payload,
    })
}

#[derive(Debug)]
struct TvStandbyError(String);

impl std::fmt::Display for TvStandbyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TvStandbyError {}

fn is_standby_close(frame: Option<&tokio_tungstenite::tungstenite::protocol::CloseFrame>) -> bool {
    matches!(frame, Some(f) if u16::from(f.code) == 1008 || f.reason.contains("EWS"))
}

fn format_close_reason(
    frame: Option<tokio_tungstenite::tungstenite::protocol::CloseFrame>,
) -> String {
    match frame {
        Some(f) if u16::from(f.code) == 1008 || f.reason.contains("EWS") => {
            "TV is off or in standby — turn it on and try again".into()
        }
        Some(f) => format!("LG TV closed connection ({} {})", f.code, f.reason),
        None => "LG TV closed connection".into(),
    }
}

/// Pair with a discovered or manually addressed LG webOS TV, pinning its TLS certificate
/// fingerprint and persisting the pairing entry in the state directory.
pub async fn pair_tv(
    target: DiscoveredTv,
    state_dir: Option<PathBuf>,
    cancel: CancellationToken,
    on_progress: impl Fn(PairProgress) + Send + Sync,
) -> Result<PairedTv> {
    on_progress(PairProgress::Connecting);
    let (mut ws, cert_sha256) =
        connect_ws(&target.url, Arc::new(Mutex::new(None)), &cancel).await?;
    let reg = build_register_message(None);
    ws.send(Message::Text(reg.to_string().into()))
        .await
        .context("Failed to send SSAP pairing request")?;

    let deadline = Instant::now() + PAIR_TIMEOUT;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut waiting_for_prompt = false;

    let client_key = loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let _ = ws.close(None).await;
            bail!("Timed out waiting to accept the pairing prompt on your TV");
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = ws.close(None).await;
                bail!("TV pairing canceled");
            }
            _ = tick.tick(), if waiting_for_prompt => {
                on_progress(PairProgress::WaitingForAccept {
                    remaining_secs: remaining.as_secs().max(1),
                });
            }
            frame = timeout(remaining, ws.next()) => {
                let frame = frame.map_err(|_| anyhow::anyhow!("Timed out waiting to accept the pairing prompt on your TV"))?;
                let Some(msg) = frame else {
                    bail!("TV closed the connection before pairing completed");
                };
                let msg = msg.context("WebSocket read failed during TV pairing")?;
                match msg {
                    Message::Text(text) => {
                        let parsed: Value = serde_json::from_str(&text)
                            .with_context(|| format!("Invalid JSON from webOS TV: {text}"))?;
                        match parsed["type"].as_str().unwrap_or_default() {
                            "registered" => {
                                let key = parsed["payload"]["client-key"]
                                    .as_str()
                                    .unwrap_or_default()
                                    .to_owned();
                                ensure!(!key.is_empty(), "LG TV returned an empty client-key");
                                break key;
                            }
                            "response" if parsed["payload"]["pairingType"].as_str() == Some("PROMPT") => {
                                waiting_for_prompt = true;
                                on_progress(PairProgress::WaitingForAccept {
                                    remaining_secs: remaining.as_secs().max(1),
                                });
                            }
                            "error" => {
                                let err = parsed["error"].as_str().unwrap_or("pairing rejected");
                                bail!("LG TV rejected pairing: {err}");
                            }
                            _ => {}
                        }
                    }
                    Message::Close(frame) => bail!("{}", format_close_reason(frame)),
                    Message::Ping(data) => {
                        let _ = ws.send(Message::Pong(data)).await;
                    }
                    _ => {}
                }
            }
        }
    };

    // Best-effort query of the TV's modelName if the discovered name was generic.
    let mut name = target.name.clone();
    if name.starts_with("LG TV (") {
        let info_req = json!({
            "type": "request",
            "id": "sys_0",
            "uri": "ssap://system/getSystemInfo",
            "payload": {},
        });
        if ws
            .send(Message::Text(info_req.to_string().into()))
            .await
            .is_ok()
            && let Ok(Some(Ok(Message::Text(txt)))) =
                timeout(Duration::from_millis(1500), ws.next()).await
            && let Ok(parsed) = serde_json::from_str::<Value>(&txt)
            && let Some(model) = parsed["payload"]["modelName"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
        {
            name = clean_tv_display_name(model);
        }
    }
    let _ = ws.close(None).await;

    let paired = PairedTv {
        id: target.id,
        name,
        address: target.address,
        url: target.url,
        client_key,
        cert_sha256,
    };
    if let Some(dir) = state_dir.as_deref() {
        save_paired_tv_in(dir, paired.clone())?;
    }
    on_progress(PairProgress::Paired(paired.clone()));
    Ok(paired)
}

#[derive(Clone)]
struct SsapHandle {
    tx: mpsc::UnboundedSender<Message>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>,
    alive: Arc<AtomicBool>,
    cancel: CancellationToken,
}

#[derive(Clone)]
struct PointerHandle {
    tx: mpsc::UnboundedSender<String>,
    alive: Arc<AtomicBool>,
    cancel: CancellationToken,
}

struct WebosClientInner {
    config: WebosConfig,
    resolved_url: AsyncMutex<Option<String>>,
    pinned_cert_sha256: Arc<Mutex<Option<String>>>,
    ssap: AsyncMutex<Option<SsapHandle>>,
    pointer: AsyncMutex<Option<PointerHandle>>,
    /// Non-blocking snapshot of the latest open pointer sender for sync `cancel_drag`.
    pointer_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    next_id: AtomicU64,
    shutdown: CancellationToken,
}

impl Drop for WebosClientInner {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Shared authenticated SSAP + pointer WebSocket session for a single LG webOS TV.
/// Dropping the last clone cancels and closes all background socket tasks.
#[derive(Clone)]
pub struct WebosClient {
    inner: Arc<WebosClientInner>,
}

impl WebosClient {
    pub fn new(config: WebosConfig) -> Self {
        let initial_url = config.url.clone();
        let initial_pin = config.cert_sha256.clone();
        Self {
            inner: Arc::new(WebosClientInner {
                config,
                resolved_url: AsyncMutex::new(initial_url),
                pinned_cert_sha256: Arc::new(Mutex::new(initial_pin)),
                ssap: AsyncMutex::new(None),
                pointer: AsyncMutex::new(None),
                pointer_tx: Mutex::new(None),
                next_id: AtomicU64::new(1),
                shutdown: CancellationToken::new(),
            }),
        }
    }

    fn pinned_cert_sha256(&self) -> Arc<Mutex<Option<String>>> {
        Arc::clone(&self.inner.pinned_cert_sha256)
    }

    pub fn toasts_enabled(&self) -> bool {
        self.inner.config.toasts
    }

    async fn resolve_url(&self) -> Result<String> {
        let mut guard = self.inner.resolved_url.lock().await;
        if let Some(url) = guard.as_ref() {
            return Ok(url.clone());
        }
        let tvs = discover_tvs(self.inner.shutdown.child_token()).await?;
        let first = tvs.into_iter().next().context(
            "No LG webOS TV found via SSDP; pair a TV in the bar or pass --webos-url <TV_IP>",
        )?;
        println!("[WEBOS] Discovered {} at {}", first.name, first.address);
        *guard = Some(first.url.clone());
        Ok(first.url)
    }

    async fn ensure_ssap(&self) -> Result<SsapHandle> {
        let mut guard = self.inner.ssap.lock().await;
        if let Some(handle) = guard.as_ref()
            && handle.alive.load(Ordering::Acquire)
        {
            return Ok(handle.clone());
        }
        if let Some(old) = guard.take() {
            old.cancel.cancel();
        }

        let url = self.resolve_url().await?;
        let host = host_from_url(&url).unwrap_or_else(|| url.clone());
        let expected_fp = self.inner.config.cert_sha256.clone();

        let (mut ws, observed_fp) =
            connect_ws(&url, self.pinned_cert_sha256(), &self.inner.shutdown).await?;
        let reg = build_register_message(self.inner.config.client_key.as_deref());
        ws.send(Message::Text(reg.to_string().into()))
            .await
            .context("Failed to send SSAP register message")?;

        let mut prompted = false;
        let deadline = Instant::now() + PAIR_TIMEOUT;
        let client_key = loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .context("Timed out waiting for LG webOS TV pairing confirmation")?;
            let frame = tokio::select! {
                biased;
                _ = self.inner.shutdown.cancelled() => bail!("LG webOS client shut down"),
                r = timeout(remaining, ws.next()) => r
                    .context("Timed out waiting for LG webOS TV pairing response")?,
            };
            let Some(msg) = frame else {
                bail!("LG webOS TV closed the connection before pairing completed");
            };
            let msg = msg.context("SSAP WebSocket read failed during pairing")?;
            match msg {
                Message::Text(text) => {
                    let parsed: Value = serde_json::from_str(&text)
                        .with_context(|| format!("Invalid JSON from webOS TV: {text}"))?;
                    match parsed["type"].as_str().unwrap_or_default() {
                        "registered" => {
                            let key = parsed["payload"]["client-key"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            break key;
                        }
                        "response"
                            if parsed["payload"]["pairingType"].as_str() == Some("PROMPT") =>
                        {
                            if !prompted {
                                prompted = true;
                                println!(
                                    "[WEBOS] Accept the pairing prompt on your LG TV ({host})..."
                                );
                            }
                        }
                        "error" => {
                            let err = parsed["error"].as_str().unwrap_or("pairing error");
                            bail!("LG webOS TV rejected registration: {err}");
                        }
                        _ => {}
                    }
                }
                Message::Close(frame) => bail!("{}", format_close_reason(frame)),
                Message::Ping(data) => {
                    let _ = ws.send(Message::Pong(data)).await;
                }
                _ => {}
            }
        };

        // Persist newly paired key and/or pin certificate fingerprint on first TLS connect.
        let effective_key = if !client_key.is_empty() {
            Some(client_key)
        } else {
            self.inner.config.client_key.clone()
        };
        if let (Some(dir), Some(key)) = (self.inner.config.state_dir.as_deref(), effective_key)
            && (self.inner.config.client_key.is_none()
                || (expected_fp.is_none() && observed_fp.is_some()))
        {
            let tv = PairedTv {
                id: self
                    .inner
                    .config
                    .tv_id
                    .clone()
                    .unwrap_or_else(|| format!("manual:{host}")),
                name: self
                    .inner
                    .config
                    .tv_name
                    .clone()
                    .unwrap_or_else(|| format!("LG TV ({host})")),
                address: host.clone(),
                url: url.clone(),
                client_key: key,
                cert_sha256: observed_fp.or(expected_fp),
            };
            if let Err(e) = save_paired_tv_in(dir, tv) {
                eprintln!("[WEBOS] Warning: could not persist paired TV state: {e:#}");
            }
        }

        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
        let pending: Arc<Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let conn_cancel = self.inner.shutdown.child_token();

        let alive_w = alive.clone();
        let pending_w = pending.clone();
        let cancel_w = conn_cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_w.cancelled() => break,
                    msg = rx.recv() => match msg {
                        Some(msg) => {
                            if sink.send(msg).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            let _ = sink.close().await;
            alive_w.store(false, Ordering::Release);
            cancel_w.cancel();
            drain_pending(&pending_w, "SSAP connection closed");
        });

        let weak_tx = tx.downgrade();
        let alive_r = alive.clone();
        let pending_r = pending.clone();
        let cancel_r = conn_cancel.clone();
        tokio::spawn(async move {
            let mut close_reason = "SSAP connection closed".to_owned();
            let mut standby = false;
            loop {
                let item = tokio::select! {
                    biased;
                    _ = cancel_r.cancelled() => break,
                    item = stream.next() => item,
                };
                match item {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(parsed) = serde_json::from_str::<Value>(&text)
                            && let Some(id) = parsed["id"].as_str()
                            && let Some(waiter) = pending_r.lock().unwrap().remove(id)
                        {
                            let res = parse_ssap_response(parsed);
                            let _ = waiter.send(res);
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if let Some(strong) = weak_tx.upgrade() {
                            let _ = strong.send(Message::Pong(data));
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        standby = is_standby_close(frame.as_ref());
                        close_reason = format_close_reason(frame);
                        break;
                    }
                    Some(Err(_)) | None => break,
                    _ => {}
                }
            }
            alive_r.store(false, Ordering::Release);
            cancel_r.cancel();
            if standby {
                drain_pending_standby(&pending_r, &close_reason);
            } else {
                drain_pending(&pending_r, &close_reason);
            }
        });

        let handle = SsapHandle {
            tx,
            pending,
            alive,
            cancel: conn_cancel,
        };
        *guard = Some(handle.clone());
        Ok(handle)
    }

    /// Execute an idempotent SSAP request (may reconnect and retry once if the socket dropped).
    pub async fn request_idempotent(&self, uri: &str, payload: Value) -> Result<Value> {
        self.request_inner(uri, payload, true).await
    }

    /// Execute a non-idempotent SSAP command (such as `insertText`, `sendEnterKey`,
    /// `deleteCharacters`). Reconnects only if the socket was already closed *before* dispatch;
    /// never resends after a frame has been queued onto a live connection.
    pub async fn request_once(&self, uri: &str, payload: Value) -> Result<Value> {
        self.request_inner(uri, payload, false).await
    }

    async fn request_inner(
        &self,
        uri: &str,
        payload: Value,
        allow_retry_after_send: bool,
    ) -> Result<Value> {
        let mut attempt = 0;
        loop {
            let handle = self.ensure_ssap().await?;
            let id = format!("r_{}", self.inner.next_id.fetch_add(1, Ordering::Relaxed));
            let (otx, orx) = oneshot::channel();
            handle.pending.lock().unwrap().insert(id.clone(), otx);
            let msg = json!({
                "type": "request",
                "id": id,
                "uri": uri,
                "payload": payload,
            });
            if handle
                .tx
                .send(Message::Text(msg.to_string().into()))
                .is_err()
            {
                // Channel was closed before the writer ever saw this message — safe to reconnect once.
                handle.pending.lock().unwrap().remove(&id);
                handle.alive.store(false, Ordering::Release);
                handle.cancel.cancel();
                if attempt == 0 {
                    attempt += 1;
                    continue;
                }
                bail!("SSAP channel closed sending {uri}");
            }
            match timeout(RPC_TIMEOUT, orx).await {
                Ok(Ok(Ok(val))) => return Ok(val),
                Ok(Ok(Err(err))) => {
                    if err.is::<TvStandbyError>() {
                        return Err(err);
                    }
                    if allow_retry_after_send
                        && attempt == 0
                        && !handle.alive.load(Ordering::Acquire)
                    {
                        attempt += 1;
                        continue;
                    }
                    return Err(err);
                }
                Ok(Err(_)) => {
                    handle.alive.store(false, Ordering::Release);
                    handle.cancel.cancel();
                    if allow_retry_after_send && attempt == 0 {
                        attempt += 1;
                        continue;
                    }
                    bail!("SSAP connection closed while awaiting {uri}");
                }
                Err(_) => {
                    handle.pending.lock().unwrap().remove(&id);
                    bail!("Timed out waiting for webOS SSAP response to {uri}");
                }
            }
        }
    }

    async fn ensure_pointer(&self) -> Result<PointerHandle> {
        let mut guard = self.inner.pointer.lock().await;
        if let Some(handle) = guard.as_ref()
            && handle.alive.load(Ordering::Acquire)
        {
            return Ok(handle.clone());
        }
        if let Some(old) = guard.take() {
            old.cancel.cancel();
        }
        let resp = self
            .request_idempotent(
                "ssap://com.webos.service.networkinput/getPointerInputSocket",
                json!({}),
            )
            .await
            .context("Failed to request webOS pointer input socket")?;
        let socket_path = resp["payload"]["socketPath"]
            .as_str()
            .filter(|s| !s.is_empty())
            .with_context(|| format!("Missing socketPath in pointer socket response: {resp}"))?
            .to_owned();
        let origin_url = self.resolve_url().await?;
        validate_tv_sub_url(&socket_path, &origin_url, "wss", "ws", "pointer socket")?;

        let (ws, _) = connect_ws(
            &socket_path,
            self.pinned_cert_sha256(),
            &self.inner.shutdown,
        )
        .await
        .with_context(|| format!("Failed to connect pointer socket {socket_path}"))?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let alive = Arc::new(AtomicBool::new(true));
        let ptr_cancel = self.inner.shutdown.child_token();

        let alive_w = alive.clone();
        let cancel_w = ptr_cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_w.cancelled() => break,
                    frame = rx.recv() => match frame {
                        Some(frame) => {
                            if sink.send(Message::Text(frame.into())).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
            }
            let _ = sink.close().await;
            alive_w.store(false, Ordering::Release);
            cancel_w.cancel();
        });

        let alive_r = alive.clone();
        let cancel_r = ptr_cancel.clone();
        tokio::spawn(async move {
            loop {
                let item = tokio::select! {
                    biased;
                    _ = cancel_r.cancelled() => break,
                    item = stream.next() => item,
                };
                if matches!(item, Some(Ok(Message::Close(_))) | Some(Err(_)) | None) {
                    break;
                }
            }
            alive_r.store(false, Ordering::Release);
            cancel_r.cancel();
        });

        *self.inner.pointer_tx.lock().unwrap() = Some(tx.clone());
        let handle = PointerHandle {
            tx,
            alive,
            cancel: ptr_cancel,
        };
        *guard = Some(handle.clone());
        Ok(handle)
    }

    pub async fn pointer_send(&self, frame: &str) -> Result<()> {
        for attempt in 0..2 {
            let handle = self.ensure_pointer().await?;
            if handle.tx.send(frame.to_owned()).is_ok() {
                return Ok(());
            }
            handle.alive.store(false, Ordering::Release);
            handle.cancel.cancel();
            if attempt == 1 {
                bail!("Failed to send command to webOS pointer socket");
            }
        }
        unreachable!()
    }

    /// Best-effort synchronous send on an already-open pointer socket (used by sync `cancel_drag`).
    fn try_pointer_send(&self, frame: &str) -> bool {
        let guard = self.inner.pointer_tx.lock().unwrap();
        guard
            .as_ref()
            .is_some_and(|tx| tx.send(frame.to_owned()).is_ok())
    }
}

fn parse_ssap_response(parsed: Value) -> Result<Value> {
    if parsed["type"].as_str() == Some("error") {
        let err = parsed["error"].as_str().unwrap_or("SSAP request error");
        bail!("webOS SSAP error: {err} ({parsed})");
    }
    if parsed["payload"]["returnValue"].as_bool() == Some(false) {
        let err = parsed["payload"]["errorText"]
            .as_str()
            .or_else(|| parsed["error"].as_str())
            .unwrap_or("returnValue was false");
        bail!("webOS SSAP request failed: {err} ({parsed})");
    }
    Ok(parsed)
}

fn drain_pending(pending: &Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>, reason: &str) {
    for (_, tx) in pending.lock().unwrap().drain() {
        let _ = tx.send(Err(anyhow::anyhow!("{reason}")));
    }
}

fn drain_pending_standby(
    pending: &Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>,
    reason: &str,
) {
    for (_, tx) in pending.lock().unwrap().drain() {
        let _ = tx.send(Err(TvStandbyError(reason.to_owned()).into()));
    }
}

type LatestFrame = Arc<Mutex<Option<(Vec<u8>, Instant)>>>;

struct MjpegGuard {
    cancel: CancellationToken,
}

impl Drop for MjpegGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone)]
pub struct WebosCapture {
    client: WebosClient,
    http: Client,
    mjpeg_url: Option<String>,
    screen: Screen,
    dimensions: Dimensions,
    latest_mjpeg: LatestFrame,
    mjpeg_started: Arc<AtomicBool>,
    mjpeg_guard: Arc<MjpegGuard>,
    mirror: Option<Mirror>,
}

impl WebosCapture {
    pub fn new(
        client: WebosClient,
        mjpeg_url: Option<String>,
        screen: Screen,
        dimensions: Dimensions,
        mirror: Option<Mirror>,
    ) -> Self {
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .pool_max_idle_per_host(2);
        if let Ok(tls_cfg) =
            build_pinned_tls_config(client.pinned_cert_sha256(), Arc::new(Mutex::new(None)))
        {
            builder = builder.use_preconfigured_tls(tls_cfg);
        }
        let http = builder.build().unwrap_or_else(|_| Client::new());
        Self {
            client,
            http,
            mjpeg_url,
            screen,
            dimensions,
            latest_mjpeg: Arc::new(Mutex::new(None)),
            mjpeg_started: Arc::new(AtomicBool::new(false)),
            mjpeg_guard: Arc::new(MjpegGuard {
                cancel: CancellationToken::new(),
            }),
            mirror,
        }
    }

    pub fn mirror_window_open(&self) -> bool {
        self.mirror.as_ref().is_some_and(Mirror::is_window_open)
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
        let cancel = self.mjpeg_guard.cancel.clone();
        tokio::spawn(async move {
            run_mjpeg_reader(http, url, latest, cancel).await;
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

    pub(crate) async fn frame(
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
            .client
            .request_idempotent("ssap://tv/executeOneShot", json!({}))
            .await
            .context("webOS ssap://tv/executeOneShot failed")?;
        let image_uri = resp["payload"]["imageUri"]
            .as_str()
            .filter(|s| !s.is_empty())
            .with_context(|| format!("Missing imageUri in executeOneShot response: {resp}"))?;
        let origin_url = self.client.resolve_url().await?;
        let image_url = validate_tv_sub_url(image_uri, &origin_url, "https", "http", "screenshot")?;
        let img_resp = self
            .http
            .get(image_url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .with_context(|| format!("Failed to fetch webOS screenshot from {image_uri}"))?;
        let status = img_resp.status();
        ensure!(
            status.is_success(),
            "webOS screenshot fetch failed ({status}) for {image_uri}"
        );
        let bytes = img_resp
            .bytes()
            .await
            .context("Failed to read webOS screenshot bytes")?;
        let format = if image_uri.to_ascii_lowercase().ends_with(".png")
            || bytes.starts_with(&[0x89, b'P', b'N', b'G'])
        {
            ImageFormat::Png
        } else {
            ImageFormat::Jpeg
        };
        self.convert(bytes.to_vec(), format, banner, encoding).await
    }
}

async fn run_mjpeg_reader(
    http: Client,
    url: String,
    latest: LatestFrame,
    cancel: CancellationToken,
) {
    let mut backoff = Duration::from_millis(250);
    loop {
        let req = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            r = http.get(&url).send() => r,
        };
        if let Ok(mut resp) = req
            && resp.status().is_success()
        {
            backoff = Duration::from_millis(250);
            let mut buf = Vec::with_capacity(128 * 1024);
            loop {
                let chunk = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return,
                    c = resp.chunk() => c,
                };
                match chunk {
                    Ok(Some(chunk)) => {
                        if buf.len() + chunk.len() > MJPEG_MAX_BUFFER {
                            buf.clear();
                        }
                        buf.extend_from_slice(&chunk);
                        while let Some(frame) = extract_mjpeg_frame(&mut buf) {
                            *latest.lock().unwrap() = Some((frame, Instant::now()));
                        }
                    }
                    _ => break,
                }
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// Decompose a desired logical pixel delta (in 1920x1080 webOS space) into calibrated
/// `(dx, dy)` relative packets and return `(steps, actual_moved_dx, actual_moved_dy)`.
pub(crate) fn plan_pointer_steps(dx_px: i32, dy_px: i32) -> (Vec<(i32, i32)>, i32, i32) {
    let decompose = |delta: i32| -> (Vec<i32>, i32) {
        let sign = delta.signum();
        let mut rem = delta.abs();
        let mut out = Vec::new();
        let mut moved = 0;

        while rem >= BIG_STEP_PX {
            out.push(sign * BIG_STEP_DELTA);
            rem -= BIG_STEP_PX;
            moved += sign * BIG_STEP_PX;
        }
        while rem >= MED_STEP_PX {
            out.push(sign * MED_STEP_DELTA);
            rem -= MED_STEP_PX;
            moved += sign * MED_STEP_PX;
        }
        if rem >= 2 {
            let fine = (rem / 2).clamp(1, MED_STEP_DELTA - 1);
            out.push(sign * fine);
            moved += sign * (fine * 2);
        }
        (out, moved)
    };

    let (xs, moved_x) = decompose(dx_px);
    let (ys, moved_y) = decompose(dy_px);
    let len = xs.len().max(ys.len());
    let mut steps = Vec::with_capacity(len);
    for i in 0..len {
        let sx = xs.get(i).copied().unwrap_or(0);
        let sy = ys.get(i).copied().unwrap_or(0);
        steps.push((sx, sy));
    }
    (steps, moved_x, moved_y)
}

pub struct Webos {
    client: WebosClient,
    cursor: Cursor,
    /// Tracked TV pointer position in 1920x1080 logical space.
    logical_pos: Option<(i32, i32)>,
    last_pointer_move: Option<Instant>,
    last_toast: Mutex<Option<(String, Instant)>>,
    drag: Option<Cursor>,
    drag_button_down: bool,
}

impl Webos {
    pub fn new(client: WebosClient) -> Self {
        Self {
            client,
            cursor: Cursor::center(SCREEN),
            logical_pos: None,
            last_pointer_move: None,
            last_toast: Mutex::new(None),
            drag: None,
            drag_button_down: false,
        }
    }

    pub(super) fn has_holds(&self) -> bool {
        self.drag.is_some() || self.drag_button_down
    }

    /// Synchronously clear pending drag state and immediately queue `down:0` if the pointer
    /// button was pressed on the TV.
    pub fn cancel_drag(&mut self) {
        self.drag = None;
        if self.drag_button_down {
            self.drag_button_down = false;
            let _ = self
                .client
                .try_pointer_send("type:move\ndx:0\ndy:0\ndown:0\n\n");
        }
    }

    /// Reliably release any held drag pointer button on the TV.
    pub async fn release_drag(&mut self) -> Result<()> {
        self.drag = None;
        if self.drag_button_down {
            self.drag_button_down = false;
            self.client
                .pointer_send("type:move\ndx:0\ndy:0\ndown:0\n\n")
                .await?;
        }
        Ok(())
    }

    /// Queue a brief on-screen toast notification on the LG TV in the background
    /// (non-blocking, deduped, and disabled when `webos_toasts = false`).
    pub fn spawn_toast(&self, raw: &str) {
        if !self.client.toasts_enabled() {
            return;
        }
        let Some(message) = sanitize_toast_message(raw) else {
            return;
        };
        {
            let mut guard = self.last_toast.lock().unwrap();
            if let Some((prev, at)) = guard.as_ref()
                && prev == &message
                && at.elapsed() < TOAST_DEDUP_WINDOW
            {
                return;
            }
            *guard = Some((message.clone(), Instant::now()));
        }
        let client = self.client.clone();
        tokio::spawn(async move {
            if let Err(e) = client
                .request_once(
                    "ssap://system.notifications/createToast",
                    json!({ "message": message }),
                )
                .await
            {
                eprintln!("[WEBOS] Toast failed: {e:#}");
            }
        });
    }

    async fn button(&self, name: &str) -> Result<()> {
        let frame = format!("type:button\nname:{name}\n\n");
        self.client.pointer_send(&frame).await
    }

    async fn move_pointer(&mut self, target: Cursor, down: bool) -> Result<()> {
        let target_x = ((target.x as f64 / SCREEN.width as f64) * WEBOS_LOGICAL_WIDTH as f64)
            .round()
            .clamp(0.0, (WEBOS_LOGICAL_WIDTH - 1) as f64) as i32;
        let target_y = ((target.y as f64 / SCREEN.height as f64) * WEBOS_LOGICAL_HEIGHT as f64)
            .round()
            .clamp(0.0, (WEBOS_LOGICAL_HEIGHT - 1) as f64) as i32;

        let needs_recalibrate = !down
            && (self.logical_pos.is_none()
                || self
                    .last_pointer_move
                    .is_none_or(|t| t.elapsed() >= POINTER_RECALIBRATE_IDLE));

        if needs_recalibrate {
            let slam = format!("type:move\ndx:-{BIG_STEP_DELTA}\ndy:-{BIG_STEP_DELTA}\ndown:0\n\n");
            for _ in 0..SLAM_STEPS {
                self.client.pointer_send(&slam).await?;
                sleep(STEP_DELAY).await;
            }
            self.logical_pos = Some((0, 0));
        }

        let (cur_x, cur_y) = self.logical_pos.unwrap_or((0, 0));
        // Invalidate tracked pointer position before issuing relative moves so an
        // interrupted move forces corner recalibration on the next pointer action.
        self.logical_pos = None;
        let (steps, moved_x, moved_y) = plan_pointer_steps(target_x - cur_x, target_y - cur_y);
        let down_flag = if down { 1 } else { 0 };
        if down && steps.is_empty() {
            self.client
                .pointer_send("type:move\ndx:0\ndy:0\ndown:1\n\n")
                .await?;
            self.drag_button_down = true;
        }
        for (dx, dy) in steps {
            let frame = format!("type:move\ndx:{dx}\ndy:{dy}\ndown:{down_flag}\n\n");
            self.client.pointer_send(&frame).await?;
            if down {
                self.drag_button_down = true;
            }
            sleep(STEP_DELAY).await;
        }
        self.logical_pos = Some((
            (cur_x + moved_x).clamp(0, WEBOS_LOGICAL_WIDTH - 1),
            (cur_y + moved_y).clamp(0, WEBOS_LOGICAL_HEIGHT - 1),
        ));
        self.last_pointer_move = Some(Instant::now());
        self.cursor = target;
        Ok(())
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        ensure!(!text.is_empty(), "Empty webOS text");
        let send_enter = text.ends_with('\n') || text.ends_with('\r');
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if !trimmed.is_empty() {
            self.client
                .request_once(
                    "ssap://com.webos.service.ime/insertText",
                    json!({ "text": trimmed, "replace": false }),
                )
                .await
                .context("webOS IME insertText failed")?;
        }
        if send_enter {
            self.client
                .request_once("ssap://com.webos.service.ime/sendEnterKey", json!({}))
                .await
                .context("webOS IME sendEnterKey failed")?;
        }
        Ok(())
    }

    async fn press_key(&self, raw_key: &str) -> Result<()> {
        let key = raw_key.to_ascii_lowercase();
        match key.as_str() {
            "home" | "super" | "meta" | "cmd" | "command" | "spotlight" => {
                self.button("HOME").await?
            }
            "escape" | "esc" | "back" => self.button("BACK").await?,
            "enter" | "return" => self.button("ENTER").await?,
            "up" | "arrowup" => self.button("UP").await?,
            "down" | "arrowdown" => self.button("DOWN").await?,
            "left" | "arrowleft" => self.button("LEFT").await?,
            "right" | "arrowright" => self.button("RIGHT").await?,
            "tab" => self.button("RIGHT").await?,
            "backspace" | "delete" | "del" => {
                self.client
                    .request_once(
                        "ssap://com.webos.service.ime/deleteCharacters",
                        json!({ "count": 1 }),
                    )
                    .await
                    .context("webOS IME deleteCharacters failed")?;
            }
            "space" => self.type_text(" ").await?,
            "pageup" | "page_up" => self.button("CHANNELUP").await?,
            "pagedown" | "page_down" => self.button("CHANNELDOWN").await?,
            "volume_up" | "volumeup" => self.button("VOLUMEUP").await?,
            "volume_down" | "volumedown" => self.button("VOLUMEDOWN").await?,
            "mute" | "volume_mute" => self.button("MUTE").await?,
            "play" => self.button("PLAY").await?,
            "pause" => self.button("PAUSE").await?,
            "stop" => self.button("STOP").await?,
            "rewind" => self.button("REWIND").await?,
            "fastforward" => self.button("FASTFORWARD").await?,
            "menu" | "settings" => self.button("MENU").await?,
            "info" => self.button("INFO").await?,
            other if other.chars().count() == 1 => {
                self.type_text(raw_key).await?;
            }
            other => bail!("Unsupported webOS key: {other}"),
        }
        Ok(())
    }

    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        let pending = self.drag.take();
        if pending.is_some() && !matches!(kind, "computer.move" | "computer.release") {
            let _ = self.release_drag().await;
            bail!("Interrupted webOS drag");
        }
        match kind {
            "computer.move" => {
                let target = self.cursor.target(cmd, SCREEN)?;
                self.move_pointer(target, pending.is_some()).await?;
                self.drag = pending;
            }
            "computer.click" => {
                let button = cmd["button"].as_str().unwrap_or("left");
                if button == "right" {
                    self.button("BACK").await?;
                    return Ok(());
                }
                ensure!(button == "left", "Unsupported webOS mouse button: {button}");
                let target = self.cursor.target(cmd, SCREEN)?;
                self.move_pointer(target, false).await?;
                sleep(Duration::from_millis(60)).await;
                let count = cmd["count"].as_u64().unwrap_or(1).clamp(1, 3);
                for i in 0..count {
                    if i > 0 {
                        sleep(Duration::from_millis(80)).await;
                    }
                    self.client.pointer_send("type:click\n\n").await?;
                }
            }
            "computer.drag" => {
                let start = self.cursor.target(&cmd["from"], SCREEN)?;
                let target = cmd.get("to").unwrap_or(cmd);
                if target.get("x").is_some() || target.get("y").is_some() {
                    let end = start.target(target, SCREEN)?;
                    self.move_pointer(start, false).await?;
                    let res = self.move_pointer(end, true).await;
                    let rel = self.release_drag().await;
                    res?;
                    rel?;
                } else {
                    self.move_pointer(start, false).await?;
                    self.client
                        .pointer_send("type:move\ndx:0\ndy:0\ndown:1\n\n")
                        .await?;
                    self.drag_button_down = true;
                    self.drag = Some(start);
                }
            }
            "computer.release" => {
                if pending.is_some() || self.drag_button_down {
                    self.release_drag().await?;
                }
            }
            "computer.scroll" => {
                if cmd.get("x").is_some() || cmd.get("y").is_some() {
                    let target = self.cursor.target(cmd, SCREEN)?;
                    self.move_pointer(target, false).await?;
                }
                let (dx, dy) = keys::scroll(cmd);
                let frame = format!("type:scroll\ndx:{}\ndy:{}\n\n", dx * 2, dy * 3);
                self.client.pointer_send(&frame).await?;
            }
            "computer.hotkey" => {
                let keys_arr = cmd["keys"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_ascii_lowercase)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let key = cmd["name"]
                    .as_str()
                    .or_else(|| cmd["key"].as_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                if key == "spotlight" || keys_arr.iter().any(|k| k == "spotlight") {
                    self.button("HOME").await?;
                } else if keys_arr.iter().any(|k| k == "shift") && key == "tab" {
                    self.button("LEFT").await?;
                } else if keys_arr
                    .iter()
                    .any(|k| matches!(k.as_str(), "alt" | "cmd" | "super"))
                    && matches!(key.as_str(), "left" | "arrowleft")
                {
                    self.button("BACK").await?;
                } else if !key.is_empty() {
                    self.press_key(&key).await?;
                } else if let Some(last) = keys_arr.last() {
                    self.press_key(last).await?;
                } else {
                    bail!("Empty webOS hotkey");
                }
            }
            "computer.press" if cmd["key"].is_string() && cmd["character"].is_null() => {
                let raw = cmd["key"].as_str().unwrap_or_default();
                self.press_key(raw).await?;
            }
            "computer.text" | "computer.press" => {
                let text = cmd["text"]
                    .as_str()
                    .or_else(|| cmd["character"].as_str())
                    .context("Missing webOS text")?;
                self.type_text(text).await?;
            }
            _ => bail!("Unsupported webOS command: {kind}"),
        }
        Ok(())
    }
}

fn sanitize_toast_message(raw: &str) -> Option<String> {
    let mut clean = String::new();
    for word in raw.split_whitespace() {
        let filtered: String = word.chars().filter(|c| !c.is_control()).collect();
        if filtered.is_empty() {
            continue;
        }
        if !clean.is_empty() {
            clean.push(' ');
        }
        clean.push_str(&filtered);
    }
    if clean.is_empty() {
        return None;
    }
    if clean.chars().count() > TOAST_MAX_CHARS {
        let truncated: String = clean.chars().take(TOAST_MAX_CHARS - 1).collect();
        Some(format!("{truncated}…"))
    } else {
        Some(clean)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Body, routing::get};
    use clap::Parser;
    use std::{net::SocketAddr, sync::atomic::AtomicUsize};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[test]
    fn normalizes_hosts_and_urls() {
        assert_eq!(normalize_ws_url("192.168.0.67"), "wss://192.168.0.67:3001");
        assert_eq!(
            normalize_ws_url("192.168.0.67:3000"),
            "ws://192.168.0.67:3000"
        );
        assert_eq!(
            normalize_ws_url("192.168.0.67:3001"),
            "wss://192.168.0.67:3001"
        );
        assert_eq!(
            normalize_ws_url("ws://127.0.0.1:4567/"),
            "ws://127.0.0.1:4567"
        );
        assert_eq!(
            normalize_ws_url("wss://tv.local:3001"),
            "wss://tv.local:3001"
        );
    }

    #[test]
    fn config_precedence_cli_then_env_then_config() {
        let mut opts = Options::parse_from(["freefall", "--mode", "webos"]);
        opts.loaded_config.webos_url = Some("192.168.0.50".into());
        opts.loaded_config.webos_key = Some("cfg-key".into());
        opts.loaded_config.webos_mjpeg_url = Some("http://192.168.0.50:8080/mjpeg".into());

        let from_cfg = WebosConfig::resolve(&opts, |_| None, None, None);
        assert_eq!(from_cfg.url.as_deref(), Some("wss://192.168.0.50:3001"));
        assert_eq!(from_cfg.client_key.as_deref(), Some("cfg-key"));
        assert_eq!(
            from_cfg.mjpeg_url.as_deref(),
            Some("http://192.168.0.50:8080/mjpeg")
        );
        assert!(from_cfg.toasts);

        let from_env = WebosConfig::resolve(
            &opts,
            |k| match k {
                "FREEFALL_WEBOS_URL" => Some("192.168.0.60:3000".into()),
                "FREEFALL_WEBOS_KEY" => Some("env-key".into()),
                "FREEFALL_WEBOS_MJPEG_URL" => Some("off".into()),
                _ => None,
            },
            None,
            None,
        );
        assert_eq!(from_env.url.as_deref(), Some("ws://192.168.0.60:3000"));
        assert_eq!(from_env.client_key.as_deref(), Some("env-key"));
        assert_eq!(from_env.mjpeg_url, None);

        opts.webos_url = Some("192.168.0.67".into());
        opts.webos_key = Some("cli-key".into());
        let from_cli = WebosConfig::resolve(&opts, |_| Some("ignored".into()), None, None);
        assert_eq!(from_cli.url.as_deref(), Some("wss://192.168.0.67:3001"));
        assert_eq!(from_cli.client_key.as_deref(), Some("cli-key"));
    }

    #[test]
    fn migrates_legacy_keys_json_to_state_dir_and_supports_forget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state_dir = dir.path().join("state");
        let cfg_dir = dir.path().join("config");
        std::fs::create_dir_all(cfg_dir.join("freefall"))?;
        std::fs::write(
            cfg_dir.join("freefall/webos-keys.json"),
            r#"{"192.168.0.67": "legacy-key-999"}"#,
        )?;

        let loaded = load_paired_tvs_in(Some(&state_dir), Some(&cfg_dir));
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].address, "192.168.0.67");
        assert_eq!(loaded[0].client_key, "legacy-key-999");
        assert!(paired_tvs_path(&state_dir).exists());

        assert!(forget_paired_tv_in(&state_dir, &loaded[0].id)?);
        let after = load_paired_tvs_in(Some(&state_dir), Some(&cfg_dir));
        assert!(after.is_empty());
        Ok(())
    }

    #[test]
    fn cert_pin_verifier_rejects_mismatched_fingerprint() {
        let cert_a = CertificateDer::from(vec![1u8, 2, 3, 4]);
        let cert_b = CertificateDer::from(vec![5u8, 6, 7, 8]);
        let fp_a = cert_sha256_hex(&cert_a);
        let observed = Arc::new(Mutex::new(None));
        let verifier = PinningLanTvCertVerifier {
            pinned_sha256: Arc::new(Mutex::new(Some(fp_a.clone()))),
            observed_sha256: observed.clone(),
        };
        let name = ServerName::try_from("localhost").unwrap();
        assert!(
            verifier
                .verify_server_cert(&cert_a, &[], &name, &[], UnixTime::now())
                .is_ok()
        );
        assert_eq!(observed.lock().unwrap().as_deref(), Some(fp_a.as_str()));
        let err = verifier
            .verify_server_cert(&cert_b, &[], &name, &[], UnixTime::now())
            .unwrap_err();
        assert!(err.to_string().contains("certificate changed"));

        // First-sight pinning locks the observed fingerprint for subsequent handshakes.
        let shared_pin = Arc::new(Mutex::new(None));
        let first_sight = PinningLanTvCertVerifier {
            pinned_sha256: shared_pin.clone(),
            observed_sha256: Arc::new(Mutex::new(None)),
        };
        assert!(
            first_sight
                .verify_server_cert(&cert_a, &[], &name, &[], UnixTime::now())
                .is_ok()
        );
        assert_eq!(shared_pin.lock().unwrap().as_deref(), Some(fp_a.as_str()));
        assert!(
            first_sight
                .verify_server_cert(&cert_b, &[], &name, &[], UnixTime::now())
                .is_err()
        );
    }

    #[test]
    fn sub_url_and_upnp_validation_enforces_host_and_scheme() {
        let ip = "wss://192.168.1.50:3001";
        let named = "wss://lgwebostv.local:3001";
        for (candidate, origin, allowed) in [
            ("https://192.168.1.50:3001/shot.jpg", ip, true),
            ("https://192.168.1.50:3001/shot.jpg", named, true),
            ("http://192.168.1.50:3000/shot.jpg", ip, false),
            (
                "http://192.168.1.50:3000/shot.jpg",
                "ws://192.168.1.50:3000",
                true,
            ),
            ("https://192.168.1.99:3001/shot.jpg", ip, false),
            ("https://evil.example/shot.jpg", ip, false),
            ("https://evil.example/shot.jpg", named, false),
        ] {
            assert_eq!(
                validate_tv_sub_url(candidate, origin, "https", "http", "screenshot").is_ok(),
                allowed,
                "{candidate} from {origin}"
            );
        }
        for (location, allowed) in [
            ("http://192.168.1.50:1234/desc.xml", true),
            ("http://192.168.1.99:1234/desc.xml", false),
            ("https://192.168.1.50:1234/desc.xml", false),
        ] {
            assert_eq!(
                validate_upnp_location(location, "192.168.1.50").is_some(),
                allowed
            );
        }
    }

    #[test]
    fn pointer_step_plan_reaches_targets_within_tolerance() {
        for &(dx, dy) in &[(0, 0), (58, 116), (480, 270), (-300, 125), (1900, 1060)] {
            let (steps, mx, my) = plan_pointer_steps(dx, dy);
            assert!((mx - dx).abs() <= 2, "dx={dx} moved={mx} steps={steps:?}");
            assert!((my - dy).abs() <= 2, "dy={dy} moved={my} steps={steps:?}");
        }
    }

    #[tokio::test]
    async fn end_to_end_ssap_capture_input_and_background_toasts_against_mock_tv() -> Result<()> {
        let img = image::RgbImage::from_pixel(32, 18, image::Rgb([40, 120, 200]));
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut jpeg), ImageFormat::Jpeg)?;

        let http_listener = TcpListener::bind("127.0.0.1:0").await?;
        let http_addr: SocketAddr = http_listener.local_addr()?;
        let jpeg_arc = Arc::new(jpeg);
        let app = Router::new().route(
            "/capture.jpg",
            get({
                let jpeg_arc = jpeg_arc.clone();
                move || {
                    let bytes = (*jpeg_arc).clone();
                    async move { bytes }
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(http_listener, app).await;
        });

        let pointer_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ptr_listener = TcpListener::bind("127.0.0.1:0").await?;
        let ptr_addr: SocketAddr = ptr_listener.local_addr()?;
        let ptr_events_srv = pointer_events.clone();
        tokio::spawn(async move {
            if let Ok((stream, _)) = ptr_listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    ptr_events_srv.lock().unwrap().push(txt.to_string());
                }
            }
        });

        let ssap_requests: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let ssap_listener = TcpListener::bind("127.0.0.1:0").await?;
        let ssap_addr: SocketAddr = ssap_listener.local_addr()?;
        let ssap_reqs_srv = ssap_requests.clone();
        let shot_url = format!("http://{http_addr}/capture.jpg");
        let ptr_url = format!("ws://{ptr_addr}");
        tokio::spawn(async move {
            if let Ok((stream, _)) = ssap_listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let msg: Value = serde_json::from_str(&txt).unwrap();
                    let id = msg["id"].as_str().unwrap_or("0").to_owned();
                    match msg["type"].as_str().unwrap_or("") {
                        "register" => {
                            let resp = json!({
                                "type": "registered",
                                "id": id,
                                "payload": { "client-key": "mock-key-1234" }
                            });
                            let _ = ws.send(Message::Text(resp.to_string().into())).await;
                        }
                        "request" => {
                            let uri = msg["uri"].as_str().unwrap_or("").to_owned();
                            ssap_reqs_srv
                                .lock()
                                .unwrap()
                                .push((uri.clone(), msg["payload"].clone()));
                            let payload = match uri.as_str() {
                                "ssap://tv/executeOneShot" => {
                                    json!({ "returnValue": true, "imageUri": shot_url })
                                }
                                "ssap://com.webos.service.networkinput/getPointerInputSocket" => {
                                    json!({ "returnValue": true, "socketPath": ptr_url })
                                }
                                _ => json!({ "returnValue": true }),
                            };
                            let resp = json!({
                                "type": "response",
                                "id": id,
                                "payload": payload
                            });
                            let _ = ws.send(Message::Text(resp.to_string().into())).await;
                        }
                        _ => {}
                    }
                }
            }
        });

        let dir = tempfile::tempdir()?;
        let cfg = WebosConfig {
            url: Some(format!("ws://{ssap_addr}")),
            client_key: None,
            cert_sha256: None,
            tv_id: Some("uuid-test".into()),
            tv_name: Some("LG Mock".into()),
            mjpeg_url: None,
            toasts: true,
            state_dir: Some(dir.path().to_path_buf()),
            legacy_config_dir: None,
        };
        let client = WebosClient::new(cfg);
        let dims = Arc::new(std::sync::RwLock::new((0, 0)));
        let capture = WebosCapture::new(client.clone(), None, SCREEN, dims, None);
        let mut input = Webos::new(client);

        let frame = capture.frame(None, FrameEncoding::Jpeg).await?;
        let VideoFrame::Jpeg(bytes) = frame else {
            bail!("expected JPEG frame");
        };
        let decoded = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg)?;
        assert_eq!(decoded.width(), SCREEN.width);
        assert_eq!(decoded.height(), SCREEN.height);

        let stored = load_paired_tvs_in(Some(dir.path()), None);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].client_key, "mock-key-1234");

        input
            .execute("computer.click", &json!({ "x": 480, "y": 270 }))
            .await?;
        input
            .execute("computer.press", &json!({ "key": "home" }))
            .await?;
        input
            .execute("computer.hotkey", &json!({ "name": "spotlight" }))
            .await?;
        input
            .execute("computer.text", &json!({ "text": "hello\n" }))
            .await?;
        input
            .execute("computer.scroll", &json!({ "dy": -80 }))
            .await?;
        input.spawn_toast("Freefall:   hello\nfrom TV!");
        // Immediate duplicate should be deduped.
        input.spawn_toast("Freefall: hello from TV!");
        sleep(Duration::from_millis(120)).await;

        let ptr_log = pointer_events.lock().unwrap().clone();
        assert!(ptr_log.iter().any(|m| m == "type:click\n\n"));
        let homes = ptr_log
            .iter()
            .filter(|m| *m == "type:button\nname:HOME\n\n");
        assert_eq!(homes.count(), 2);
        assert!(ptr_log.iter().any(|m| m.starts_with("type:scroll\n")));

        let req_log = ssap_requests.lock().unwrap().clone();
        assert!(req_log.iter().any(|(u, p)| {
            u == "ssap://com.webos.service.ime/insertText" && p["text"] == "hello"
        }));
        assert!(
            req_log
                .iter()
                .any(|(u, _)| u == "ssap://com.webos.service.ime/sendEnterKey")
        );
        let toasts: Vec<_> = req_log
            .iter()
            .filter(|(u, _)| u == "ssap://system.notifications/createToast")
            .collect();
        assert_eq!(toasts.len(), 1);
        assert_eq!(toasts[0].1["message"], "Freefall: hello from TV!");
        Ok(())
    }

    #[tokio::test]
    async fn insert_text_is_not_retried_after_dropped_connection() -> Result<()> {
        let insert_count = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let count_srv = insert_count.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let count_srv = count_srv.clone();
                tokio::spawn(async move {
                    if let Ok(mut ws) = accept_async(stream).await {
                        while let Some(Ok(Message::Text(txt))) = ws.next().await {
                            let msg: Value = serde_json::from_str(&txt).unwrap();
                            let id = msg["id"].as_str().unwrap_or("0").to_owned();
                            if msg["type"] == "register" {
                                let _ = ws
                                    .send(Message::Text(
                                        json!({"type":"registered","id":id,"payload":{"client-key":"k"}})
                                            .to_string()
                                            .into(),
                                    ))
                                    .await;
                            } else if msg["uri"] == "ssap://com.webos.service.ime/insertText" {
                                count_srv.fetch_add(1, Ordering::SeqCst);
                                // Drop connection after receiving insertText without replying.
                                let _ = ws.close(None).await;
                                break;
                            }
                        }
                    }
                });
            }
        });

        let cfg = WebosConfig {
            url: Some(format!("ws://{addr}")),
            client_key: Some("k".into()),
            cert_sha256: None,
            tv_id: None,
            tv_name: None,
            mjpeg_url: None,
            toasts: false,
            state_dir: None,
            legacy_config_dir: None,
        };
        let mut input = Webos::new(WebosClient::new(cfg));
        let err = input
            .execute("computer.text", &json!({ "text": "once only" }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("insertText"));
        assert_eq!(insert_count.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn delete_characters_and_send_enter_key_and_return_value_false_propagate_errors()
    -> Result<()> {
        let ptr_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ptr_listener = TcpListener::bind("127.0.0.1:0").await?;
        let ptr_addr = ptr_listener.local_addr()?;
        let ptr_srv = ptr_events.clone();
        tokio::spawn(async move {
            if let Ok((stream, _)) = ptr_listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    ptr_srv.lock().unwrap().push(txt.to_string());
                }
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let ptr_url = format!("ws://{ptr_addr}");
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let msg: Value = serde_json::from_str(&txt).unwrap();
                    let id = msg["id"].as_str().unwrap_or("0").to_owned();
                    if msg["type"] == "register" {
                        let _ = ws
                            .send(Message::Text(
                                json!({"type":"registered","id":id,"payload":{"client-key":"k"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    } else if msg["type"] == "request" {
                        let uri = msg["uri"].as_str().unwrap_or("");
                        let payload = match uri {
                            "ssap://com.webos.service.networkinput/getPointerInputSocket" => {
                                json!({"returnValue": true, "socketPath": ptr_url})
                            }
                            "ssap://com.webos.service.ime/insertText" => {
                                json!({"returnValue": true})
                            }
                            _ => json!({"returnValue": false, "errorText": "IME not active"}),
                        };
                        let _ = ws
                            .send(Message::Text(
                                json!({"type":"response","id":id,"payload":payload})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        let cfg = WebosConfig {
            url: Some(format!("ws://{addr}")),
            client_key: Some("k".into()),
            cert_sha256: None,
            tv_id: None,
            tv_name: None,
            mjpeg_url: None,
            toasts: false,
            state_dir: None,
            legacy_config_dir: None,
        };
        let mut input = Webos::new(WebosClient::new(cfg));

        // Backspace must fail instead of falling back to BACK.
        assert!(
            input
                .execute("computer.press", &json!({ "key": "backspace" }))
                .await
                .is_err()
        );
        // Trailing newline sendEnterKey error must propagate.
        assert!(
            input
                .execute("computer.text", &json!({ "text": "abc\n" }))
                .await
                .is_err()
        );
        sleep(Duration::from_millis(50)).await;
        assert!(
            ptr_events.lock().unwrap().is_empty(),
            "failed deleteCharacters must never press BACK"
        );
        Ok(())
    }

    #[tokio::test]
    async fn drag_cancel_and_interrupted_drag_send_pointer_up() -> Result<()> {
        let ptr_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ptr_listener = TcpListener::bind("127.0.0.1:0").await?;
        let ptr_addr = ptr_listener.local_addr()?;
        let ptr_srv = ptr_events.clone();
        tokio::spawn(async move {
            if let Ok((stream, _)) = ptr_listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    ptr_srv.lock().unwrap().push(txt.to_string());
                }
            }
        });

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let ptr_url = format!("ws://{ptr_addr}");
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let msg: Value = serde_json::from_str(&txt).unwrap();
                    let id = msg["id"].as_str().unwrap_or("0").to_owned();
                    if msg["type"] == "register" {
                        let _ = ws
                            .send(Message::Text(
                                json!({"type":"registered","id":id,"payload":{"client-key":"k"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    } else if msg["uri"]
                        == "ssap://com.webos.service.networkinput/getPointerInputSocket"
                    {
                        let _ = ws
                            .send(Message::Text(
                                json!({"type":"response","id":id,"payload":{"returnValue":true,"socketPath":ptr_url}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        let cfg = WebosConfig {
            url: Some(format!("ws://{addr}")),
            client_key: Some("k".into()),
            cert_sha256: None,
            tv_id: None,
            tv_name: None,
            mjpeg_url: None,
            toasts: false,
            state_dir: None,
            legacy_config_dir: None,
        };
        let mut input = Webos::new(WebosClient::new(cfg));

        // 1) Start a drag, then cancel_drag (sync): must queue down:0.
        input
            .execute("computer.drag", &json!({ "from": { "x": 100, "y": 100 } }))
            .await?;
        input
            .execute("computer.move", &json!({ "x": 200, "y": 100 }))
            .await?;
        input.cancel_drag();
        sleep(Duration::from_millis(60)).await;
        assert_eq!(
            ptr_events.lock().unwrap().last().map(String::as_str),
            Some("type:move\ndx:0\ndy:0\ndown:0\n\n")
        );

        // 2) Start a drag, then interrupt with a click: must release down:0 before returning Err.
        ptr_events.lock().unwrap().clear();
        input
            .execute("computer.drag", &json!({ "from": { "x": 100, "y": 100 } }))
            .await?;
        assert!(
            input
                .execute("computer.click", &json!({ "x": 300, "y": 300 }))
                .await
                .is_err()
        );
        sleep(Duration::from_millis(60)).await;
        assert_eq!(
            ptr_events.lock().unwrap().last().map(String::as_str),
            Some("type:move\ndx:0\ndy:0\ndown:0\n\n")
        );
        Ok(())
    }

    #[tokio::test]
    async fn client_and_mjpeg_tasks_shut_down_cleanly_on_drop() -> Result<()> {
        let (ssap_closed_tx, ssap_closed_rx) = oneshot::channel::<()>();
        let (ptr_closed_tx, ptr_closed_rx) = oneshot::channel::<()>();
        let (mjpeg_closed_tx, mjpeg_closed_rx) = oneshot::channel::<()>();

        let ptr_listener = TcpListener::bind("127.0.0.1:0").await?;
        let ptr_addr = ptr_listener.local_addr()?;
        tokio::spawn(async move {
            if let Ok((stream, _)) = ptr_listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(msg)) = ws.next().await {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                }
                let _ = ptr_closed_tx.send(());
            }
        });

        let ssap_listener = TcpListener::bind("127.0.0.1:0").await?;
        let ssap_addr = ssap_listener.local_addr()?;
        let ptr_url = format!("ws://{ptr_addr}");
        tokio::spawn(async move {
            if let Ok((stream, _)) = ssap_listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(txt) = msg {
                        let parsed: Value = serde_json::from_str(&txt).unwrap();
                        let id = parsed["id"].as_str().unwrap_or("0").to_owned();
                        if parsed["type"] == "register" {
                            let _ = ws
                                .send(Message::Text(
                                    json!({"type":"registered","id":id,"payload":{"client-key":"k"}})
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                        } else if parsed["uri"]
                            == "ssap://com.webos.service.networkinput/getPointerInputSocket"
                        {
                            let _ = ws
                                .send(Message::Text(
                                    json!({"type":"response","id":id,"payload":{"returnValue":true,"socketPath":ptr_url}})
                                        .to_string()
                                        .into(),
                                ))
                                .await;
                        }
                    } else if matches!(msg, Message::Close(_)) {
                        break;
                    }
                }
                let _ = ssap_closed_tx.send(());
            }
        });

        // Streaming MJPEG endpoint that stays open until the client drops the connection.
        let mjpeg_listener = TcpListener::bind("127.0.0.1:0").await?;
        let mjpeg_addr = mjpeg_listener.local_addr()?;
        let closed_slot = Arc::new(Mutex::new(Some(mjpeg_closed_tx)));
        let app = Router::new().route(
            "/mjpeg",
            get({
                let closed_slot = closed_slot.clone();
                move || {
                    let closed_slot = closed_slot.clone();
                    async move {
                        let (tx, rx) = mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(4);
                        tokio::spawn(async move {
                            let img = image::RgbImage::from_pixel(16, 16, image::Rgb([10, 20, 30]));
                            let mut jpeg = Vec::new();
                            let _ = image::DynamicImage::ImageRgb8(img)
                                .write_to(&mut std::io::Cursor::new(&mut jpeg), ImageFormat::Jpeg);
                            let mut part = format!(
                                "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                                jpeg.len()
                            )
                            .into_bytes();
                            part.extend_from_slice(&jpeg);
                            part.extend_from_slice(b"\r\n");
                            loop {
                                if tx.send(Ok(bytes::Bytes::from(part.clone()))).await.is_err() {
                                    break;
                                }
                                sleep(Duration::from_millis(20)).await;
                            }
                            if let Some(done) = closed_slot.lock().unwrap().take() {
                                let _ = done.send(());
                            }
                        });
                        let stream = async_stream_body(rx);
                        Body::from_stream(stream)
                    }
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(mjpeg_listener, app).await;
        });

        let cfg = WebosConfig {
            url: Some(format!("ws://{ssap_addr}")),
            client_key: Some("k".into()),
            cert_sha256: None,
            tv_id: None,
            tv_name: None,
            mjpeg_url: Some(format!("http://{mjpeg_addr}/mjpeg")),
            toasts: false,
            state_dir: None,
            legacy_config_dir: None,
        };
        let client = WebosClient::new(cfg);
        let dims = Arc::new(std::sync::RwLock::new((0, 0)));
        let capture = WebosCapture::new(
            client.clone(),
            Some(format!("http://{mjpeg_addr}/mjpeg")),
            SCREEN,
            dims,
            None,
        );
        let mut input = Webos::new(client.clone());

        // Open SSAP, pointer socket, and MJPEG stream.
        let _ = capture.frame(None, FrameEncoding::Jpeg).await?;
        input
            .execute("computer.press", &json!({ "key": "home" }))
            .await?;

        // Drop all handles: every background socket/stream must terminate promptly.
        drop(input);
        drop(capture);
        drop(client);

        timeout(Duration::from_secs(2), ssap_closed_rx)
            .await
            .context("SSAP socket did not close on drop")??;
        timeout(Duration::from_secs(2), ptr_closed_rx)
            .await
            .context("Pointer socket did not close on drop")??;
        timeout(Duration::from_secs(2), mjpeg_closed_rx)
            .await
            .context("MJPEG reader did not close on drop")??;
        Ok(())
    }

    struct ReceiverStream(mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>);

    impl futures_util::Stream for ReceiverStream {
        type Item = Result<bytes::Bytes, std::io::Error>;
        fn poll_next(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }

    fn async_stream_body(
        rx: mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>,
    ) -> ReceiverStream {
        ReceiverStream(rx)
    }

    #[tokio::test]
    async fn pair_tv_reports_progress_and_supports_cancel() -> Result<()> {
        // 1) Progress -> Paired flow against mock TV.
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let msg: Value = serde_json::from_str(&txt).unwrap();
                    let id = msg["id"].as_str().unwrap_or("0").to_owned();
                    if msg["type"] == "register" {
                        let _ = ws
                            .send(Message::Text(
                                json!({"type":"response","id":id,"payload":{"pairingType":"PROMPT","returnValue":true}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                        sleep(Duration::from_millis(60)).await;
                        let _ = ws
                            .send(Message::Text(
                                json!({"type":"registered","id":id,"payload":{"client-key":"paired-key-1"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    } else if msg["uri"] == "ssap://system/getSystemInfo" {
                        let _ = ws
                            .send(Message::Text(
                                json!({"type":"response","id":id,"payload":{"returnValue":true,"modelName":"OLED77G5WUA"}})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        let dir = tempfile::tempdir()?;
        let events: Arc<Mutex<Vec<PairProgress>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_cb = events.clone();
        let target = DiscoveredTv {
            id: "uuid-g5".into(),
            name: "LG TV (127.0.0.1)".into(),
            address: "127.0.0.1".into(),
            url: format!("ws://{addr}"),
        };
        let paired = pair_tv(
            target,
            Some(dir.path().to_path_buf()),
            CancellationToken::new(),
            move |p| ev_cb.lock().unwrap().push(p),
        )
        .await?;
        assert_eq!(paired.name, "LG OLED77G5WUA");
        assert_eq!(paired.client_key, "paired-key-1");
        let log = events.lock().unwrap().clone();
        assert!(matches!(log.first(), Some(PairProgress::Connecting)));
        assert!(
            log.iter()
                .any(|p| matches!(p, PairProgress::WaitingForAccept { .. }))
        );
        assert!(matches!(log.last(), Some(PairProgress::Paired(_))));

        // 2) Cancel while waiting for TV accept.
        let listener2 = TcpListener::bind("127.0.0.1:0").await?;
        let addr2 = listener2.local_addr()?;
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener2.accept().await
                && let Ok(mut ws) = accept_async(stream).await
                && let Some(Ok(Message::Text(txt))) = ws.next().await
            {
                let msg: Value = serde_json::from_str(&txt).unwrap();
                let id = msg["id"].as_str().unwrap_or("0").to_owned();
                let _ = ws
                    .send(Message::Text(
                        json!({"type":"response","id":id,"payload":{"pairingType":"PROMPT","returnValue":true}})
                            .to_string()
                            .into(),
                    ))
                    .await;
                sleep(Duration::from_secs(10)).await;
            }
        });
        let cancel = CancellationToken::new();
        let cancel_trigger = cancel.clone();
        let target2 = DiscoveredTv {
            id: "uuid-cancel".into(),
            name: "LG Cancel".into(),
            address: "127.0.0.1".into(),
            url: format!("ws://{addr2}"),
        };
        let err = pair_tv(target2, None, cancel, move |p| {
            if matches!(p, PairProgress::WaitingForAccept { .. }) {
                cancel_trigger.cancel();
            }
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("canceled"));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "connects to a live LG webOS TV on the local network"]
    async fn live_tv_capture_smoke() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--mode", "webos"]);
        let cfg = WebosConfig::from_options(&opts);
        let client = WebosClient::new(cfg);
        let dims = Arc::new(std::sync::RwLock::new((0, 0)));
        let capture = WebosCapture::new(client, None, SCREEN, dims, None);
        let t0 = Instant::now();
        let frame = capture.frame(None, FrameEncoding::Jpeg).await?;
        let elapsed = t0.elapsed();
        let VideoFrame::Jpeg(bytes) = frame else {
            bail!("expected JPEG frame from live TV");
        };
        let decoded = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg)?;
        println!(
            "[WEBOS LIVE] Captured {}x{} JPEG ({} bytes) in {:?}",
            decoded.width(),
            decoded.height(),
            bytes.len(),
            elapsed
        );
        assert_eq!(decoded.width(), SCREEN.width);
        assert_eq!(decoded.height(), SCREEN.height);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "exercises live Rust discovery, TLS pinning, click, drag, scroll, and IME typing on a real LG webOS TV"]
    async fn live_tv_input_and_capture_e2e() -> Result<()> {
        let cancel = CancellationToken::new();
        let discovered = discover_tvs(cancel.clone()).await?;
        println!("[LIVE] Discovered TVs: {discovered:?}");
        ensure!(!discovered.is_empty(), "No LG TV discovered via SSDP");

        // Determine local LAN IP toward the TV so the TV browser can reach our local test page.
        let tv_ip = &discovered[0].address;
        let probe_sock = UdpSocket::bind("0.0.0.0:0").await?;
        probe_sock.connect(format!("{tv_ip}:3001")).await?;
        let local_ip = probe_sock.local_addr()?.ip();

        let browser_events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_srv = browser_events.clone();
        let html = r#"<!doctype html><html><body style="background:#112;color:#0f0;margin:0;height:200vh">
<input id="box" style="position:fixed;left:30%;top:30%;width:40%;height:20%;font-size:32px" />
<script>
  const send = (s) => fetch('/ev?m=' + encodeURIComponent(s));
  send('init=' + innerWidth + 'x' + innerHeight + '_dpr=' + devicePixelRatio);
  window.addEventListener('click', e => send('click=' + e.screenX + ',' + e.screenY));
  window.addEventListener('wheel', e => send('wheel=' + e.deltaX + ',' + e.deltaY));
  const box = document.getElementById('box');
  box.addEventListener('focus', () => send('focus'));
  box.addEventListener('input', () => send('input=' + box.value));
  box.addEventListener('keydown', e => send('kd=' + e.key));
</script></body></html>"#;

        let listener = TcpListener::bind("0.0.0.0:0").await?;
        let port = listener.local_addr()?.port();
        let app = Router::new()
            .route("/", get(move || async move { axum::response::Html(html) }))
            .route(
                "/ev",
                get({
                    let ev_srv = ev_srv.clone();
                    move |axum::extract::Query(params): axum::extract::Query<
                        HashMap<String, String>,
                    >| {
                        let ev_srv = ev_srv.clone();
                        async move {
                            if let Some(m) = params.get("m") {
                                println!("[LIVE BROWSER] {m}");
                                ev_srv.lock().unwrap().push(m.clone());
                            }
                            "ok"
                        }
                    }
                }),
            );
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let opts = Options::parse_from(["freefall", "--mode", "webos"]);
        let cfg = WebosConfig::from_options(&opts);
        let client = WebosClient::new(cfg);
        let dims = Arc::new(std::sync::RwLock::new((0, 0)));
        let capture = WebosCapture::new(client.clone(), None, SCREEN, dims, None);
        let mut input = Webos::new(client.clone());

        // 1. Open test page on TV browser.
        let page_url = format!("http://{local_ip}:{port}/");
        let _ = client
            .request_once("ssap://system.launcher/open", json!({ "target": page_url }))
            .await?;
        sleep(Duration::from_millis(3000)).await;

        // 2. Capture live frame in Rust.
        let frame = capture.frame(None, FrameEncoding::Jpeg).await?;
        let VideoFrame::Jpeg(bytes) = frame else {
            bail!("expected JPEG");
        };
        println!("[LIVE] Captured {} bytes from browser page", bytes.len());

        // 3. Click accuracy test at (480, 270) -> expected ~(960, 540) and (240, 360) -> ~(480, 720).
        input
            .execute("computer.click", &json!({ "x": 480, "y": 270 }))
            .await?;
        sleep(Duration::from_millis(250)).await;
        input
            .execute("computer.click", &json!({ "x": 240, "y": 360 }))
            .await?;
        sleep(Duration::from_millis(250)).await;

        // 4. Scroll down test (negative dy -> positive browser deltaY).
        input
            .execute("computer.scroll", &json!({ "dy": -80 }))
            .await?;
        sleep(Duration::from_millis(250)).await;

        // 5. Drag test (from 300,300 to 500,300 -> must release down:0 cleanly).
        input
            .execute(
                "computer.drag",
                &json!({ "from": { "x": 300, "y": 300 }, "to": { "x": 500, "y": 300 } }),
            )
            .await?;
        sleep(Duration::from_millis(250)).await;

        // 6. Click input box at center (480, 220) -> ~(960, 440), type via IME, backspace, and enter.
        input
            .execute("computer.click", &json!({ "x": 480, "y": 220 }))
            .await?;
        sleep(Duration::from_millis(900)).await;
        input
            .execute("computer.text", &json!({ "text": "freefall tvx" }))
            .await?;
        sleep(Duration::from_millis(300)).await;
        input
            .execute("computer.press", &json!({ "key": "backspace" }))
            .await?;
        sleep(Duration::from_millis(300)).await;
        input
            .execute("computer.text", &json!({ "text": "\n" }))
            .await?;
        sleep(Duration::from_millis(400)).await;

        // 7. Restore HDMI2 cleanly.
        let _ = client
            .request_once(
                "ssap://system.launcher/launch",
                json!({ "id": "com.webos.app.hdmi2" }),
            )
            .await;
        srv.abort();

        let log = browser_events.lock().unwrap().clone();
        println!("[LIVE] All browser events: {log:?}");
        let clicks: Vec<(i32, i32)> = log
            .iter()
            .filter_map(|s| s.strip_prefix("click="))
            .filter_map(|xy| {
                let (x, y) = xy.split_once(',')?;
                Some((x.parse().ok()?, y.parse().ok()?))
            })
            .collect();
        assert!(
            clicks.len() >= 2,
            "expected at least 2 clicks, got {clicks:?}"
        );
        // First click target (480, 270) -> (960, 540) in 1920x1080 space.
        assert!(
            (clicks[0].0 - 960).abs() <= 40 && (clicks[0].1 - 540).abs() <= 40,
            "click 1 off target: {:?} vs (960, 540)",
            clicks[0]
        );
        // Second click target (240, 360) -> (480, 720) in 1920x1080 space.
        assert!(
            (clicks[1].0 - 480).abs() <= 40 && (clicks[1].1 - 720).abs() <= 40,
            "click 2 off target: {:?} vs (480, 720)",
            clicks[1]
        );
        assert!(
            log.iter().any(|s| s.starts_with("wheel=")),
            "expected wheel event, got {log:?}"
        );
        assert!(
            log.iter().any(|s| s == "input=freefall tv"),
            "expected typed+backspaced text 'freefall tv', got {log:?}"
        );
        assert!(
            log.iter().any(|s| s == "kd=Enter"),
            "expected Enter key from sendEnterKey, got {log:?}"
        );
        Ok(())
    }
}
