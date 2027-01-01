//! Skydive allowance reported by the account usage endpoint. A trial can have its
//! own allowance, separate from ordinary Codex usage.
use crate::auth::{self, Accounts, Credentials};
use reqwest::StatusCode;
use serde_json::Value;
use std::{fmt, time::Duration};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage?source=skydive";

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Window {
    pub used: u8,
    pub label: &'static str,
    /// Position in the response, stable even when `label` is not.
    pub slot: &'static str,
    /// Unix time in seconds.
    pub reset_at: Option<u64>,
    pub renews: bool,
}

impl Window {
    fn parse(data: &Value, slot: &'static str) -> Option<Self> {
        let used = data["used_percent"].as_f64().filter(|used| *used >= 0.0)?;
        let label = if data["is_trial"].as_bool() == Some(true) {
            "Trial"
        } else {
            match data["limit_window_seconds"].as_u64() {
                Some(18_000) => "5 hours",
                Some(604_800) => "Weekly",
                _ => slot,
            }
        };
        Some(Self {
            used: used.min(100.0).floor() as u8,
            label,
            slot,
            reset_at: data["reset_at"].as_u64(),
            renews: data["will_reset"] != false,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Usage {
    pub windows: Vec<Window>,
    pub reached: bool,
    denied: bool,
    pub credits: Option<f64>,
}

impl Usage {
    pub(crate) fn parse(data: &Value) -> Option<Self> {
        let limits = data
            .get("skydive_rate_limit")
            .filter(|limits| !limits.is_null())
            .unwrap_or(&data["rate_limit"]);
        let windows: Vec<_> = [
            ("primary_window", "Primary"),
            ("secondary_window", "Secondary"),
        ]
        .into_iter()
        .filter_map(|(key, slot)| Window::parse(&limits[key], slot))
        .collect();
        // A Plus trial can report 99% and allowed=true after it is exhausted.
        // Only honor the banner when it names the same reset as a trial window.
        let banner = &data["rate_limit_upsell"];
        let trial_reached = banner["banner_type"] == "plus_rate_limit_reached"
            && banner["reset_at"].as_u64().is_some_and(|reset| {
                ["primary_window", "secondary_window"].iter().any(|&key| {
                    limits[key]["is_trial"] == true
                        && limits[key]["reset_at"].as_u64() == Some(reset)
                })
            });
        let reached = limits["limit_reached"] == true || trial_reached;
        let denied = limits["allowed"].as_bool() == Some(false);
        let balance = &data["credits"]["balance"];
        let credits = balance
            .as_f64()
            .or_else(|| balance.as_str()?.trim().parse().ok())
            .filter(|credits| credits.is_finite() && *credits >= 0.0);
        (reached || denied || !windows.is_empty()).then_some(Self {
            windows,
            reached,
            denied,
            credits,
        })
    }

    pub(crate) fn warning(&self) -> Option<&'static str> {
        if self.reached {
            Some("Limit reached")
        } else if self.denied {
            Some("Usage endpoint reports allowed=false")
        } else {
            None
        }
    }
}

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for Window { used, label, .. } in &self.windows {
            write!(f, "{separator}{label} {used}% used")?;
            separator = " · ";
        }
        if let Some(warning) = self.warning() {
            write!(f, "{separator}{warning}")?;
        }
        Ok(())
    }
}

/// Carries no response body or auth error, which could identify the account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    SignIn,
    Forbidden,
    RateLimited,
    Request,
    NotReported,
}

impl Failure {
    fn from_status(status: StatusCode) -> Option<Self> {
        match status {
            status if status.is_success() => None,
            StatusCode::UNAUTHORIZED => Some(Self::SignIn),
            StatusCode::FORBIDDEN => Some(Self::Forbidden),
            StatusCode::TOO_MANY_REQUESTS => Some(Self::RateLimited),
            _ => Some(Self::Request),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SignIn => "Sign-in unavailable",
            Self::Forbidden => "Usage check forbidden (HTTP 403)",
            Self::RateLimited => "Too many requests, try again later",
            Self::Request => "Check failed",
            Self::NotReported => "No usage reported",
        })
    }
}

/// Fetch usage for the current profile in `accounts`.
///
/// Do not wrap this in a timeout or drop it early: resolving credentials may
/// rotate a refresh token, and stopping before it is saved loses the sign-in.
/// `cancel` only abandons the usage request. Each network step has its own timeout.
pub(crate) async fn fetch(
    accounts: &Accounts,
    cancel: &CancellationToken,
) -> Result<Usage, Failure> {
    request_after(auth::resolve_for(accounts), cancel, async |creds| {
        let response = creds
            .client()
            .map_err(|_| Failure::SignIn)?
            .get(USAGE_URL)
            .send()
            .await
            .map_err(|_| Failure::Request)?;
        if let Some(failure) = Failure::from_status(response.status()) {
            return Err(failure);
        }
        let data = response.json().await.map_err(|_| Failure::Request)?;
        Usage::parse(&data).ok_or(Failure::NotReported)
    })
    .await
}

async fn request_after(
    resolve: impl Future<Output = anyhow::Result<Credentials>>,
    cancel: &CancellationToken,
    request: impl AsyncFnOnce(Credentials) -> Result<Usage, Failure>,
) -> Result<Usage, Failure> {
    let creds = resolve.await.map_err(|_| Failure::SignIn)?;
    cancel
        .run_until_cancelled(request(creds))
        .await
        .unwrap_or(Err(Failure::Request))
}

/// Let a token refresh underway save its result before the runtime stops.
pub(crate) async fn finish_checks(cancel: &CancellationToken, checks: &mut JoinSet<()>) {
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(4), async {
        while checks.join_next().await.is_some() {}
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn plus_trial_exhaustion_can_precede_the_limit_flags() {
        let mut data = json!({
            "rate_limit": {
                "allowed": true, "limit_reached": false,
                "primary_window": {"used_percent": 99, "is_trial": true, "reset_at": 12345}
            }
        });
        let parse = |data: &Value| Usage::parse(data).unwrap();
        assert_eq!(parse(&data).warning(), None);
        data["rate_limit_upsell"] = json!({
            "banner_type": "plus_rate_limit_reached", "reset_at": 12345
        });
        assert_eq!(parse(&data).to_string(), "Trial 99% used · Limit reached");

        // A banner for the shared window must not override a separate allowance.
        data["skydive_rate_limit"] = json!({
            "primary_window": {"used_percent": 10, "is_trial": true, "reset_at": 54321}
        });
        assert_eq!(parse(&data).warning(), None);
        data["skydive_rate_limit"] = Value::Null;
        data["rate_limit"]["primary_window"]["is_trial"] = json!(false);
        assert_eq!(parse(&data).warning(), None);
        data["rate_limit"]["primary_window"]["is_trial"] = json!(true);
        data["rate_limit_upsell"]["reset_at"] = json!(54321);
        assert_eq!(parse(&data).warning(), None);
    }

    #[test]
    fn skydive_allowance_takes_precedence_over_shared_usage() {
        let usage = Usage::parse(&json!({
            "rate_limit": {"primary_window": {"used_percent": 91}, "limit_reached": true},
            "skydive_rate_limit": {
                "primary_window": {"used_percent": 0, "is_trial": true},
                "secondary_window": {"used_percent": 73.9, "limit_window_seconds": 604_800},
            },
        }))
        .unwrap();
        assert_eq!(usage.to_string(), "Trial 0% used · Weekly 73% used");
        // An allowance without readings must not borrow the shared numbers.
        assert_eq!(
            Usage::parse(&json!({
                "rate_limit": {"primary_window": {"used_percent": 91}},
                "skydive_rate_limit": {},
            })),
            None
        );
    }

    #[test]
    fn allowance_can_be_denied_without_exhausting_a_window() {
        let usage = Usage::parse(&json!({
            "rate_limit": {"allowed": true},
            "skydive_rate_limit": {
                "allowed": false, "limit_reached": false,
                "primary_window": {"used_percent": 6}
            }
        }))
        .unwrap();
        assert!(!usage.reached);
        assert_eq!(
            usage.to_string(),
            "Primary 6% used · Usage endpoint reports allowed=false"
        );
        let shared = Usage::parse(&json!({"rate_limit": {"allowed": false}})).unwrap();
        assert_eq!(shared.warning(), usage.warning());
        assert!(Usage::parse(&json!({"rate_limit": {"allowed": "false"}})).is_none());
        assert_eq!(
            Usage::parse(&json!({
                "rate_limit": {"allowed": false, "limit_reached": true}
            }))
            .unwrap()
            .to_string(),
            "Limit reached"
        );
    }

    #[test]
    fn missing_readings_are_not_zero_and_overage_is_exhausted() {
        let primary =
            |used| Usage::parse(&json!({"rate_limit": {"primary_window": {"used_percent": used}}}));
        for invalid in [json!(null), json!("12"), json!(-1)] {
            assert_eq!(primary(invalid), None);
        }
        assert_eq!(primary(json!(99.9)).unwrap().windows[0].used, 99);
        assert_eq!(primary(json!(103)).unwrap().windows[0].used, 100);
        assert_eq!(
            Usage::parse(&json!({"rate_limit": {"limit_reached": true}}))
                .unwrap()
                .to_string(),
            "Limit reached"
        );
    }

    #[test]
    fn http_failures_distinguish_sign_in_and_throttling() {
        for (status, failure) in [
            (200, None),
            (401, Some(Failure::SignIn)),
            (403, Some(Failure::Forbidden)),
            (429, Some(Failure::RateLimited)),
            (302, Some(Failure::Request)),
            (503, Some(Failure::Request)),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            assert_eq!(Failure::from_status(status), failure);
        }
    }

    #[test]
    fn credits_and_reset_times_are_optional() {
        let parse = |balance| {
            Usage::parse(&json!({
                "rate_limit": {"primary_window": {"used_percent": 1, "reset_at": 1_800_000_000_u64}},
                "credits": {"balance": balance},
            }))
            .unwrap()
        };
        assert_eq!(parse(json!("12.5")).credits, Some(12.5));
        assert_eq!(parse(json!(0)).credits, Some(0.0));
        for invalid in [json!(null), json!("NaN"), json!("n/a"), json!(-1)] {
            assert_eq!(parse(invalid).credits, None);
        }
        assert_eq!(parse(json!(0)).windows[0].reset_at, Some(1_800_000_000));
    }

    #[tokio::test(start_paused = true)]
    async fn closing_the_bar_waits_for_a_token_refresh_but_not_the_request() {
        let cancel = CancellationToken::new();
        let mut checks = JoinSet::new();
        let (saved_tx, saved) = tokio::sync::oneshot::channel();
        let child = cancel.clone();
        checks.spawn(async move {
            let refresh = async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                saved_tx.send(()).unwrap();
                Ok(Credentials::new("token", None, auth::AuthSource::Env))
            };
            let result = request_after(refresh, &child, async |_| std::future::pending().await);
            assert_eq!(result.await, Err(Failure::Request));
        });
        tokio::task::yield_now().await;
        let started = tokio::time::Instant::now();
        finish_checks(&cancel, &mut checks).await;
        assert_eq!(saved.await, Ok(()));
        assert!(checks.is_empty());
        assert_eq!(started.elapsed(), Duration::from_secs(2));

        checks.spawn(std::future::pending());
        finish_checks(&cancel, &mut checks).await;
        assert_eq!(started.elapsed(), Duration::from_secs(6));
    }
}
