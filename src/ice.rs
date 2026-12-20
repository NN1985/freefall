//! Failure-only WebRTC ICE diagnostics and remote SDP candidate inspection.

use std::fmt;

/// Summary of transport candidates advertised in a remote SDP answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemoteCandidates {
    pub has_udp: bool,
    pub has_tcp_passive: bool,
    pub has_tcp_active: bool,
}

impl RemoteCandidates {
    /// Parse `a=candidate:` lines from a remote SDP description.
    ///
    /// Follows RFC 5245 / RFC 6544 field positions so `"tcp"` in foundations or
    /// unrelated extension attributes never causes false positives.
    pub fn parse_sdp(sdp: &str) -> Self {
        let mut parsed = Self::default();
        for raw_line in sdp.split(['\r', '\n']) {
            let Some(rest) = raw_line.trim().strip_prefix("a=candidate:") else {
                continue;
            };
            let tokens: Vec<&str> = rest.split_ascii_whitespace().collect();
            // RFC 5245 §15.1:
            // foundation component transport priority address port "typ" cand-type [key val]...
            if tokens.len() < 8 || !tokens[6].eq_ignore_ascii_case("typ") {
                continue;
            }
            let transport = tokens[2];
            if transport.eq_ignore_ascii_case("udp") {
                parsed.has_udp = true;
            } else if transport.eq_ignore_ascii_case("tcp") {
                for [key, value] in tokens[8..].as_chunks::<2>().0 {
                    if key.eq_ignore_ascii_case("tcptype") {
                        if value.eq_ignore_ascii_case("passive") {
                            parsed.has_tcp_passive = true;
                        } else if value.eq_ignore_ascii_case("active") {
                            parsed.has_tcp_active = true;
                        }
                    }
                }
            }
        }
        parsed
    }
}

/// Transport-agnostic WebRTC ICE connection state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IceState {
    #[default]
    New,
    Checking,
    Connected,
    Completed,
    Disconnected,
    Failed,
    Closed,
}

impl IceState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Checking => "checking",
            Self::Connected => "connected",
            Self::Completed => "completed",
            Self::Disconnected => "disconnected",
            Self::Failed => "failed",
            Self::Closed => "closed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        if raw.eq_ignore_ascii_case("new") {
            Some(Self::New)
        } else if raw.eq_ignore_ascii_case("checking") {
            Some(Self::Checking)
        } else if raw.eq_ignore_ascii_case("connected") {
            Some(Self::Connected)
        } else if raw.eq_ignore_ascii_case("completed") {
            Some(Self::Completed)
        } else if raw.eq_ignore_ascii_case("disconnected") {
            Some(Self::Disconnected)
        } else if raw.eq_ignore_ascii_case("failed") {
            Some(Self::Failed)
        } else if raw.eq_ignore_ascii_case("closed") {
            Some(Self::Closed)
        } else {
            None
        }
    }
}

impl fmt::Display for IceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Tracks the latest ICE connection state and remote SDP candidates to produce
/// concise diagnostics strictly on ICE failure, disconnect, or startup timeout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IceTracker {
    state: IceState,
    ever_connected: bool,
    remote_sdp_seen: bool,
    remote: RemoteCandidates,
    http_proxy: bool,
}

impl IceTracker {
    /// ICE-TCP runs through a local HTTP CONNECT proxy, so direct-connection hints do not apply.
    pub fn set_http_proxy(&mut self) {
        self.http_proxy = true;
    }

    pub fn record_remote_sdp(&mut self, sdp: &str) {
        self.remote = RemoteCandidates::parse_sdp(sdp);
        self.remote_sdp_seen = true;
    }

    pub const fn state(&self) -> IceState {
        self.state
    }

    pub const fn remote(&self) -> RemoteCandidates {
        self.remote
    }

    pub const fn has_remote_sdp(&self) -> bool {
        self.remote_sdp_seen
    }

    pub const fn ever_connected(&self) -> bool {
        self.ever_connected
    }

    /// Record a new ICE state silently without producing a log line.
    pub fn record_state(&mut self, state: IceState) {
        self.state = state;
        if matches!(state, IceState::Connected | IceState::Completed) {
            self.ever_connected = true;
        }
    }

    /// Update ICE state and return a failure-only diagnostic log line when ICE
    /// transitions to `Failed` or `Disconnected`. Healthy transitions and clean
    /// `Closed` always return `None`.
    pub fn update_state(&mut self, state: IceState) -> Option<String> {
        self.record_state(state);
        match state {
            IceState::New
            | IceState::Checking
            | IceState::Connected
            | IceState::Completed
            | IceState::Closed => None,
            IceState::Disconnected => Some("[RTC] ICE disconnected".to_owned()),
            IceState::Failed => Some(match self.failure_detail() {
                Some(detail) => format!("[RTC] ICE failed ({detail})"),
                None => "[RTC] ICE failed".to_owned(),
            }),
        }
    }

    fn failure_detail(&self) -> Option<&'static str> {
        if self.ever_connected
            || !self.remote_sdp_seen
            || !matches!(self.state, IceState::Checking | IceState::Failed)
        {
            return None;
        }
        if self.http_proxy {
            return Some(
                "ICE-TCP through the RTC HTTP proxy did not complete; check that the proxy permits CONNECT to port 443",
            );
        }
        if self.remote.has_tcp_passive {
            if self.remote.has_udp {
                Some(
                    "remote offered UDP and passive TCP candidates, but neither path connected; if a proxy or firewall blocks direct connections, try --ui (Chromium transport)",
                )
            } else {
                Some(
                    "remote offered passive TCP candidates without UDP, but the TCP path did not connect; if a proxy or firewall blocks direct connections, try --ui (Chromium transport)",
                )
            }
        } else if !self.remote.has_udp {
            Some("remote SDP advertised no UDP candidates")
        } else {
            None
        }
    }

    /// Concise ICE context for startup timeouts or premature disconnects before
    /// `session.created`. Returns `None` if signaling never reached a remote SDP.
    pub fn startup_diagnostic(&self) -> Option<String> {
        if !self.remote_sdp_seen {
            return None;
        }
        Some(match self.failure_detail() {
            Some(detail) => format!("last ICE state: {}; {detail}", self.state),
            None => format!("last ICE state: {}", self.state),
        })
    }

    /// Append failure-only ICE context to a startup error message when remote SDP
    /// was received.
    pub fn format_startup_error(&self, base: &str) -> String {
        match self.startup_diagnostic() {
            Some(detail) => format!("{base} ({detail})"),
            None => base.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_crlf_case_insensitive_udp_and_passive_tcp_candidates() {
        let sdp = concat!(
            "v=0\r\n",
            "o=- 1 2 IN IP4 127.0.0.1\r\n",
            "s=tcp passive\r\n",
            "m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n",
            "a=candidate:1 1 UDP 2130706431 198.51.100.10 54321 typ host\r\n",
            "a=candidate:2 1 TCP 1518280447 198.51.100.10 443 typ srflx raddr 10.0.0.1 rport 443 generation 0 tcptype PASSIVE\r\n",
        );
        let parsed = RemoteCandidates::parse_sdp(sdp);
        assert_eq!(
            parsed,
            RemoteCandidates {
                has_udp: true,
                has_tcp_passive: true,
                has_tcp_active: false,
            }
        );
    }

    #[test]
    fn distinguishes_tcp_active_and_so_from_passive() {
        let sdp = concat!(
            "a=candidate:1 1 tcp 1518280447 198.51.100.10 9 typ host tcptype active\r\n",
            "a=candidate:2 1 TCP 1518280446 198.51.100.10 50000 typ host tcptype so\r\n",
            "a=candidate:3 1 tcp 1518280445 198.51.100.10 50001 typ host\r\n",
        );
        let parsed = RemoteCandidates::parse_sdp(sdp);
        assert_eq!(
            parsed,
            RemoteCandidates {
                has_udp: false,
                has_tcp_passive: false,
                has_tcp_active: true,
            }
        );
    }

    #[test]
    fn ignores_tcp_and_passive_outside_protocol_and_tcptype_fields() {
        let sdp = concat!(
            "a=candidate:tcp-passive 1 udp 2130706431 198.51.100.10 54321 typ host tcptype passive\r\n",
            "a=candidate:tcp42 1 UDP 2130706430 198.51.100.11 54322 typ host ufrag tcp network-id passive\r\n",
            "a=candidate:3 1 tcp 1518280447 198.51.100.12 9 typ host x-note tcptype passive\r\n",
            "a=candidate:short 1 tcp 123\r\n",
            "a=candidate:badtyp 1 tcp 1518280447 198.51.100.13 9 nottyp host tcptype passive\r\n",
        );
        let parsed = RemoteCandidates::parse_sdp(sdp);
        assert_eq!(
            parsed,
            RemoteCandidates {
                has_udp: true,
                has_tcp_passive: false,
                has_tcp_active: false,
            }
        );
    }

    #[test]
    fn distinguishes_tcp_only_vs_udp_and_tcp_answers() {
        let tcp_only =
            "a=candidate:1 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\n";
        let both = concat!(
            "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\n",
            "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\n",
        );

        assert_eq!(
            RemoteCandidates::parse_sdp(tcp_only),
            RemoteCandidates {
                has_udp: false,
                has_tcp_passive: true,
                has_tcp_active: false,
            }
        );
        assert_eq!(
            RemoteCandidates::parse_sdp(both),
            RemoteCandidates {
                has_udp: true,
                has_tcp_passive: true,
                has_tcp_active: false,
            }
        );
    }

    #[test]
    fn healthy_connection_emits_zero_ice_diagnostics() {
        let mut tracker = IceTracker::default();
        tracker.record_remote_sdp(concat!(
            "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
            "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
        ));

        for state in [
            IceState::New,
            IceState::Checking,
            IceState::Connected,
            IceState::Completed,
            IceState::Closed,
        ] {
            assert_eq!(
                tracker.update_state(state),
                None,
                "healthy state {state} must stay silent"
            );
        }
        assert!(tracker.ever_connected());
    }

    #[test]
    fn failure_and_timeout_surface_actionable_diagnostics() {
        let udp_and_tcp = concat!(
            "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
            "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
        );
        let tcp_only =
            "a=candidate:1 1 TCP 1518280447 198.51.100.10 443 typ host tcptype passive\r\n";
        let udp_only = "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n";

        // UDP + passive TCP stuck in Checking at startup timeout.
        let mut tracker = IceTracker::default();
        tracker.record_remote_sdp(udp_and_tcp);
        assert_eq!(tracker.update_state(IceState::Checking), None);
        let timeout_msg =
            tracker.format_startup_error("No session.created message within 8 seconds");
        assert!(timeout_msg.contains("last ICE state: checking"));
        assert!(timeout_msg.contains("UDP and passive TCP"));
        assert!(timeout_msg.contains("neither path connected"));
        assert!(timeout_msg.contains("--ui"));
        assert!(timeout_msg.contains("Chromium"));

        // Transitions to Failed -> failure diagnostic includes passive TCP hint.
        let failed = tracker
            .update_state(IceState::Failed)
            .expect("Failed must emit diagnostic");
        assert!(failed.starts_with("[RTC] ICE failed"));
        assert!(failed.contains("UDP and passive TCP"));
        assert!(failed.contains("--ui"));

        // Passive TCP-only answer stuck in Checking.
        let mut tcp_only_tracker = IceTracker::default();
        tcp_only_tracker.record_remote_sdp(tcp_only);
        assert_eq!(tcp_only_tracker.update_state(IceState::Checking), None);
        let tcp_only_msg = tcp_only_tracker.startup_diagnostic().unwrap();
        assert!(tcp_only_msg.contains("last ICE state: checking"));
        assert!(tcp_only_msg.contains("passive TCP candidates without UDP"));
        assert!(tcp_only_msg.contains("--ui"));

        // UDP-only answer -> reports last ICE state without a misleading TCP hint.
        let mut udp_tracker = IceTracker::default();
        udp_tracker.record_remote_sdp(udp_only);
        assert_eq!(udp_tracker.update_state(IceState::Checking), None);
        assert_eq!(
            udp_tracker.startup_diagnostic().as_deref(),
            Some("last ICE state: checking")
        );
        assert_eq!(
            udp_tracker.update_state(IceState::Failed).as_deref(),
            Some("[RTC] ICE failed")
        );

        // Once connected, later timeout or disconnect/failure must NOT blame UDP-only / TCP.
        let mut connected_tracker = IceTracker::default();
        connected_tracker.record_remote_sdp(udp_and_tcp);
        assert_eq!(connected_tracker.update_state(IceState::Checking), None);
        assert_eq!(connected_tracker.update_state(IceState::Connected), None);
        assert_eq!(
            connected_tracker.startup_diagnostic().as_deref(),
            Some("last ICE state: connected")
        );
        assert_eq!(
            connected_tracker
                .update_state(IceState::Disconnected)
                .as_deref(),
            Some("[RTC] ICE disconnected")
        );
        assert_eq!(
            connected_tracker.update_state(IceState::Failed).as_deref(),
            Some("[RTC] ICE failed")
        );

        // Through the HTTP proxy, the direct-connection hint would point the user the wrong way.
        let mut proxied = IceTracker::default();
        proxied.set_http_proxy();
        proxied.record_remote_sdp(tcp_only);
        assert_eq!(proxied.update_state(IceState::Checking), None);
        let proxied_msg = proxied.startup_diagnostic().unwrap();
        assert!(proxied_msg.contains("RTC HTTP proxy"));
        assert!(!proxied_msg.contains("--ui"));

        // Before remote SDP arrives, startup error stays untouched.
        let empty_tracker = IceTracker::default();
        assert_eq!(
            empty_tracker.format_startup_error("Timed out before the session started"),
            "Timed out before the session started"
        );
    }

    #[test]
    fn ice_state_round_trips_wire_strings() {
        for state in [
            IceState::New,
            IceState::Checking,
            IceState::Connected,
            IceState::Completed,
            IceState::Disconnected,
            IceState::Failed,
            IceState::Closed,
        ] {
            assert_eq!(IceState::parse(state.as_str()), Some(state));
            assert_eq!(
                IceState::parse(&state.as_str().to_ascii_uppercase()),
                Some(state)
            );
        }
        assert_eq!(IceState::parse("unspecified"), None);
        assert_eq!(IceState::parse(""), None);
    }
}
