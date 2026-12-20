//! webrtc-rs peer connection setup, event forwarding and sample tracks.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use freefall::ice::{IceState, IceTracker};
use rtc::data_channel::RTCDataChannelInit;
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS};
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RtpCodecKind,
};
use rtc::rtp_transceiver::{PayloadType, RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use serde_json::{Value, json};
use tokio::sync::{OnceCell, mpsc, watch};
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
    RTCIceConnectionState, RTCIceGatheringState, RTCPeerConnectionState, Registry, SettingEngine,
    register_default_interceptors,
};
use webrtc::rtp_transceiver::RtpSender;

pub type Peer = Arc<dyn PeerConnection>;

/// Every local interface. TCP listeners let the agent dial remote passive ICE-TCP candidates.
pub const ANY_ADDRS: [&str; 2] = ["0.0.0.0:0", "[::]:0"];

pub fn opus() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_OPUS.into(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
        rtcp_feedback: vec![],
    }
}

pub fn h264() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: MIME_TYPE_H264.into(),
        clock_rate: 90_000,
        channels: 0,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .into(),
        rtcp_feedback: vec![],
    }
}

/// The command channel behind `transport.dcid = 0`.
pub fn command_channel() -> RTCDataChannelInit {
    RTCDataChannelInit {
        negotiated: Some(0),
        ordered: true,
        ..Default::default()
    }
}

pub async fn build(
    settings: SettingEngine,
    handler: Arc<dyn PeerConnectionEventHandler>,
    udp: &[&str],
    tcp: &[&str],
) -> Result<Peer> {
    let mut media = MediaEngine::default();
    for (kind, payload_type, rtp_codec) in [
        (RtpCodecKind::Audio, 111, opus()),
        (RtpCodecKind::Video, 102, h264()),
    ] {
        media.register_codec(
            RTCRtpCodecParameters {
                rtp_codec,
                payload_type,
            },
            kind,
        )?;
    }
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let owned =
        |addrs: &[&str]| -> Vec<String> { addrs.iter().map(|addr| (*addr).to_owned()).collect() };
    let pc = PeerConnectionBuilder::new()
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_setting_engine(settings)
        .with_handler(handler)
        .with_udp_addrs(owned(udp))
        .with_tcp_addrs(owned(tcp))
        .build()
        .await?;
    Ok(Arc::new(pc))
}

pub fn map_ice_state(state: RTCIceConnectionState) -> Option<IceState> {
    match state {
        RTCIceConnectionState::New => Some(IceState::New),
        RTCIceConnectionState::Checking => Some(IceState::Checking),
        RTCIceConnectionState::Connected => Some(IceState::Connected),
        RTCIceConnectionState::Completed => Some(IceState::Completed),
        RTCIceConnectionState::Disconnected => Some(IceState::Disconnected),
        RTCIceConnectionState::Failed => Some(IceState::Failed),
        RTCIceConnectionState::Closed => Some(IceState::Closed),
        _ => None,
    }
}

pub fn ice_state_events(tracker: &mut IceTracker, state: IceState) -> Vec<Value> {
    let mut events = vec![json!({"kind":"ice_state", "state":state.as_str()})];
    if let Some(diagnostic) = tracker.update_state(state) {
        events.push(json!({"kind":"log", "message":diagnostic}));
    }
    events
}

type Emit = Box<dyn Fn(Value) + Send + Sync>;

/// Forwards peer events to the parent, but only once the offer line has been written.
pub struct Events {
    emit: Emit,
    offer_sent: AtomicBool,
    ice: Mutex<IceTracker>,
    state: watch::Sender<RTCPeerConnectionState>,
    gathering: watch::Sender<RTCIceGatheringState>,
    tracks: mpsc::UnboundedSender<Arc<dyn TrackRemote>>,
}

impl Events {
    pub fn new(
        emit: impl Fn(Value) + Send + Sync + 'static,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<Arc<dyn TrackRemote>>) {
        let (tracks, rx) = mpsc::unbounded_channel();
        let events = Self {
            emit: Box::new(emit),
            offer_sent: AtomicBool::new(false),
            ice: Mutex::default(),
            state: watch::Sender::new(RTCPeerConnectionState::New),
            gathering: watch::Sender::new(RTCIceGatheringState::New),
            tracks,
        };
        (Arc::new(events), rx)
    }

    fn emit_after_offer(&self, event: Value) {
        if self.offer_sent.load(Ordering::Acquire) {
            (self.emit)(event);
        }
    }

    pub fn mark_offer_sent(&self) {
        self.offer_sent.store(true, Ordering::Release);
    }

    pub fn set_http_proxy(&self) {
        self.ice.lock().unwrap().set_http_proxy();
    }

    pub fn record_remote_sdp(&self, sdp: &str) {
        self.ice.lock().unwrap().record_remote_sdp(sdp);
    }

    pub fn connected(&self) -> bool {
        *self.state.borrow() == RTCPeerConnectionState::Connected
    }

    #[cfg(test)]
    pub async fn wait_connected(&self) {
        let mut state = self.state.subscribe();
        let _ = state
            .wait_for(|s| *s == RTCPeerConnectionState::Connected)
            .await;
    }

    pub async fn gathered(&self) {
        let mut state = self.gathering.subscribe();
        let _ = state
            .wait_for(|s| *s == RTCIceGatheringState::Complete)
            .await;
    }
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Events {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.gathering.send_replace(state);
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        let Some(state) = map_ice_state(state) else {
            return;
        };
        let events = ice_state_events(&mut self.ice.lock().unwrap(), state);
        for event in events {
            self.emit_after_offer(event);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        self.state.send_replace(state);
        self.emit_after_offer(json!({"kind":"log", "message":format!("[RTC] {state}")}));
        if state == RTCPeerConnectionState::Failed {
            self.emit_after_offer(json!({"kind":"dc_closed"}));
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let _ = self.tracks.send(track);
    }
}

/// A local track written with encoded samples on its own SSRC.
pub struct SampleTrack {
    ssrc: u32,
    track: Arc<TrackLocalStaticSample>,
    sender: Arc<dyn RtpSender>,
    payload_type: OnceCell<PayloadType>,
}

impl SampleTrack {
    pub async fn add(
        pc: &Peer,
        codec: RTCRtpCodec,
        id: &str,
        direction: RTCRtpTransceiverDirection,
    ) -> Result<Arc<Self>> {
        let kind = if codec.mime_type.starts_with("audio/") {
            RtpCodecKind::Audio
        } else {
            RtpCodecKind::Video
        };
        let stream = if id == "system-audio" {
            "freefall-system"
        } else {
            "freefall"
        };
        let ssrc = rand_ssrc();
        let track = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                stream.to_owned(),
                id.to_owned(),
                id.to_owned(),
                kind,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec,
                    ..Default::default()
                }],
            ),
        )?);
        let transceiver = pc
            .add_transceiver_from_track(
                Arc::clone(&track) as Arc<dyn TrackLocal>,
                Some(RTCRtpTransceiverInit {
                    direction,
                    streams: vec![],
                    send_encodings: vec![],
                }),
            )
            .await?;
        let sender = transceiver
            .sender()
            .await?
            .context("transceiver without a sender")?;
        Ok(Arc::new(Self {
            ssrc,
            track,
            sender,
            payload_type: OnceCell::new(),
        }))
    }

    #[cfg(test)]
    pub async fn id(&self) -> String {
        use webrtc::media_stream::Track;
        self.track.track_id().await
    }

    pub async fn write(&self, data: Bytes, duration: Duration) -> Result<()> {
        let payload_type = *self
            .payload_type
            .get_or_try_init(|| async {
                self.sender
                    .get_parameters()
                    .await?
                    .rtp_parameters
                    .codecs
                    .first()
                    .map(|codec| codec.payload_type)
                    .context("sender has no negotiated codec")
            })
            .await?;
        let sample = Sample {
            data,
            duration,
            ..Sample::new(Instant::now())
        };
        self.track
            .write_sample(self.ssrc, payload_type, &sample, &[])
            .await?;
        Ok(())
    }
}

fn rand_ssrc() -> u32 {
    let bytes = *uuid::Uuid::new_v4().as_bytes();
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}
