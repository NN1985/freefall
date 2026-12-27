//! On-demand Skydive usage for the selected profile, with optional reminders.
use super::*;
use crate::usage::{Failure, Usage};
use auth::AuthSource;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const INTERVAL: Duration = Duration::from_secs(60);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(15 * 60);
const NOTICE_DURATION: Duration = Duration::from_secs(15);
/// The service recomputes reset times, so the same window can shift slightly.
const RESET_DRIFT_SECS: u64 = 5 * 60;
/// Corrections smaller than this do not re-arm a threshold already announced.
const REARM_MARGIN: u8 = 5;

fn threshold(used: u8) -> u8 {
    [100, 95, 80, 50]
        .into_iter()
        .find(|level| used >= *level)
        .unwrap_or(0)
}

#[derive(Debug)]
struct Announced {
    slot: &'static str,
    label: &'static str,
    reset_at: Option<u64>,
    level: u8,
}

/// Thresholds already announced. Kept apart from the last reading so that a
/// reconnect or a response missing a window does not announce them again.
#[derive(Debug, Default)]
struct Reminders {
    windows: Vec<Announced>,
    reached: bool,
}

impl Reminders {
    /// Record a reading and report whether it crossed a new threshold.
    fn observe(&mut self, usage: &Usage) -> bool {
        let mut crossed = usage.reached && !self.reached;
        self.reached = usage.reached;
        for window in &usage.windows {
            let level = threshold(window.used);
            let mut announced = 0;
            if let Some(i) = self.windows.iter().position(|w| w.slot == window.slot) {
                let old = self.windows.swap_remove(i);
                let same_reset = old
                    .reset_at
                    .zip(window.reset_at)
                    .is_none_or(|(old, new)| old.abs_diff(new) <= RESET_DRIFT_SECS);
                if old.label == window.label && same_reset {
                    announced = if window.used + REARM_MARGIN < old.level {
                        level
                    } else {
                        old.level
                    };
                }
            }
            crossed |= level > announced;
            self.windows.push(Announced {
                slot: window.slot,
                label: window.label,
                reset_at: window.reset_at,
                level: level.max(announced),
            });
        }
        crossed
    }
}

#[derive(Debug, PartialEq)]
struct Identity(AuthSource, Option<String>, Option<String>);

#[derive(Default, Debug)]
pub(super) struct Meter {
    identity: Option<Identity>,
    pending: Option<Uuid>,
    last: Option<(Instant, Usage)>,
    failure: Option<Failure>,
    failures: u32,
    next: Option<Instant>,
    reminders: Reminders,
    /// Waiting to be shown; the bar may be hidden or showing something urgent.
    notice: bool,
    notice_until: Option<Instant>,
}

impl Meter {
    fn request(&mut self) -> Option<BarAction> {
        if self.pending.is_some() {
            return None;
        }
        let id = Uuid::new_v4();
        self.pending = Some(id);
        Some(BarAction::RefreshUsage(id))
    }

    /// Returns a reminder to log when `remind` is set and a threshold was crossed.
    pub(super) fn finish(
        &mut self,
        id: Uuid,
        result: Result<Usage, Failure>,
        remind: bool,
        now: Instant,
    ) -> Option<String> {
        if self.pending != Some(id) {
            return None;
        }
        self.pending = None;
        match result {
            Ok(usage) => {
                self.failure = None;
                self.failures = 0;
                self.next = Some(now + INTERVAL);
                let crossed = remind && self.reminders.observe(&usage);
                let text = crossed.then(|| format!("Skydive usage: {usage}"));
                self.last = Some((now, usage));
                if crossed {
                    self.notice = true;
                    self.notice_until = None;
                }
                text
            }
            Err(failure) => {
                self.failure = Some(failure);
                self.failures += 1;
                let delay = INTERVAL * (1 << self.failures.min(4));
                self.next = Some(now + delay.min(MAX_RETRY_DELAY));
                None
            }
        }
    }

    /// Discard readings that belong to a different sign-in.
    pub(super) fn identify(&mut self, status: &AuthStatus) {
        let identity = match status {
            AuthStatus::Unknown => return,
            AuthStatus::SignedOut { .. } => None,
            AuthStatus::SignedIn(s) => Some(Identity(
                s.source.clone(),
                s.account_id.clone(),
                s.email.clone(),
            )),
        };
        if identity.is_none() || (self.identity.is_some() && self.identity != identity) {
            *self = Self::default();
        }
        self.identity = identity;
    }

    /// Check at the next opportunity instead of waiting out the interval or a retry delay.
    pub(super) fn check_soon(&mut self) {
        self.next = None;
        self.failures = 0;
    }

    pub(super) fn dismiss_notice(&mut self) {
        self.notice = false;
        self.notice_until = None;
    }

    pub(super) fn notice(&mut self, ui: &mut egui::Ui, p: &Palette, now: Instant) {
        if !self.notice {
            return;
        }
        let until = *self.notice_until.get_or_insert(now + NOTICE_DURATION);
        let Some((_, usage)) = self.last.as_ref().filter(|_| until > now) else {
            self.dismiss_notice();
            return;
        };
        ui.ctx().request_repaint_after(until - now);
        ui.label(
            RichText::new(format!("Skydive usage: {usage}"))
                .size(12.)
                .color(p.amber),
        );
    }

    fn details(&self, ui: &mut egui::Ui, p: &Palette) {
        if let Some(failure) = self.failure {
            ui.label(RichText::new(failure.to_string()).size(12.).color(p.amber));
        }
        let Some((checked, usage)) = &self.last else {
            return;
        };
        ui.ctx().request_repaint_after(Duration::from_secs(30));
        let mut summary = format!(
            "{} {}",
            if self.failure.is_some() {
                "Last known usage, checked"
            } else {
                "Checked"
            },
            age_label(checked.elapsed())
        );
        if let Some(credits) = usage.credits {
            summary.push_str(&format!(" · Credits {credits:.2}"));
        }
        ui.label(RichText::new(summary).size(12.).color(p.muted));
        if let Some(warning) = usage.warning() {
            ui.label(RichText::new(warning).size(12.).color(p.amber));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        for window in &usage.windows {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(window.label).size(12.).strong());
                ui.add(egui::ProgressBar::new(f32::from(window.used) / 100.0).desired_width(110.0));
                let mut text = format!("{}% used", window.used);
                if let Some(reset_at) = window.reset_at {
                    text.push_str(" · ");
                    text.push_str(&reset_label(reset_at.saturating_sub(now)));
                }
                ui.label(RichText::new(text).size(12.).color(p.muted));
            });
        }
    }
}

pub(super) fn age_label(age: Duration) -> String {
    match age.as_secs() / 60 {
        0 => "just now".into(),
        minutes @ 1..60 => format!("{minutes} min ago"),
        minutes => format!("{} h ago", minutes / 60),
    }
}

fn reset_label(seconds: u64) -> String {
    match seconds.div_ceil(60) {
        0 => "reset due".into(),
        minutes @ 1..60 => format!("resets in {minutes} min"),
        minutes @ 60..1440 => format!("resets in {} h {} min", minutes / 60, minutes % 60),
        minutes => format!("resets in {} d {} h", minutes / 1440, minutes % 1440 / 60),
    }
}

impl BarState {
    pub(super) fn usage_reminders_active(&self) -> bool {
        self.connection == ConnectionState::Connected
            && self.base_opts.loaded_config.usage_reminders == Some(true)
    }
}

impl BarApp {
    pub(super) fn poll_usage(&mut self, ctx: &egui::Context) {
        if !self.state.usage_reminders_active() || self.state.usage.pending.is_some() {
            return;
        }
        let now = Instant::now();
        if let Some(next) = self.state.usage.next.filter(|t| *t > now) {
            ctx.request_repaint_after(next - now);
        } else if let Some(action) = self.state.usage.request() {
            self.dispatch(action);
        }
    }

    pub(super) fn usage_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Skydive usage");
            let pending = self.state.usage.pending.is_some();
            if button(
                ui,
                if pending { "Checking…" } else { "Refresh" },
                p.ghost_tint(),
                Lead::None,
                !pending,
                ButtonSpec::CHIP,
            )
            .clicked()
                && let Some(action) = self.state.usage.request()
            {
                self.dispatch(action);
            }
            if toggle_chip(
                ui,
                p,
                &mut self.state.settings.usage_reminders,
                "Usage reminders",
                true,
                false,
            )
            .on_hover_text(
                "Check about once a minute while connected. Reminders never pause the session or change billing.",
            )
            .clicked()
            {
                self.save_settings_now(ui.ctx());
            }
        });
        self.state.usage.details(ui, p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn usage(used: u8, reset_at: u64) -> Usage {
        Usage::parse(&json!({"rate_limit": {"primary_window": {
            "used_percent": used, "reset_at": reset_at, "is_trial": true,
        }}}))
        .unwrap()
    }

    fn signed_in(account_id: &str, needs_refresh: bool) -> AuthStatus {
        AuthStatus::SignedIn(auth::AccountSummary {
            source: AuthSource::FreefallAuth("auth.json".into()),
            email: None,
            plan: None,
            account_id: Some(account_id.into()),
            can_sign_out: true,
            needs_refresh,
            expired: false,
        })
    }

    fn reminding_state() -> BarState {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        state.base_opts.loaded_config.usage_reminders = Some(true);
        state.connection = ConnectionState::Connected;
        state.apply_bar_event(BarEvent::AuthStatus(signed_in("one", false)));
        state
    }

    fn check(state: &mut BarState, result: Result<Usage, Failure>) {
        let Some(BarAction::RefreshUsage(id)) = state.usage.request() else {
            panic!("a check is already pending")
        };
        state.apply_bar_event(BarEvent::Usage(id, result));
    }

    #[test]
    fn reminders_fire_once_per_threshold_and_reset() {
        let mut reminders = Reminders::default();
        for (used, reset, expected) in [
            (0, 10_000, false),
            (49, 10_000, false),
            (50, 10_000, true),
            (63, 10_001, false),
            (80, 9_999, true),
            // Small corrections and drifting reset times are the same window.
            (79, 10_002, false),
            (80, 10_060, false),
            (96, 10_060, true),
            (100, 10_060, true),
            (100, 10_061, false),
            // Falling usage re-arms without announcing the lower threshold.
            (60, 10_061, false),
            (81, 10_061, true),
            (81, 28_061, true),
        ] {
            assert_eq!(
                reminders.observe(&usage(used, reset)),
                expected,
                "{used}% resetting at {reset}"
            );
        }
        let reached = Usage::parse(&json!({"rate_limit": {"limit_reached": true}})).unwrap();
        assert!(reminders.observe(&reached));
        assert!(!reminders.observe(&reached));
        // The window was missing from the last two responses.
        assert!(!reminders.observe(&usage(81, 28_061)));
    }

    #[test]
    fn manual_checks_never_remind_while_reminders_are_off() {
        let mut state = reminding_state();
        state.base_opts.loaded_config.usage_reminders = None;
        let logged = state.logs.len();
        check(&mut state, Ok(usage(96, 1)));
        assert!(state.usage.last.is_some());
        assert!(!state.usage.notice);

        let cfg = ConfigFile {
            usage_reminders: Some(true),
            ..state.base_opts.loaded_config.clone()
        };
        state.apply_saved_config(&cfg);
        assert_eq!(state.usage.next, None);
        assert_eq!(state.logs.len(), logged);
        check(&mut state, Ok(usage(96, 1)));
        assert!(state.usage.notice);
        assert_eq!(
            state.logs.back().unwrap().text,
            "Skydive usage: Trial 96% used"
        );
    }

    #[test]
    fn readings_and_reminders_survive_reconnecting_and_rechecking_the_same_sign_in() {
        let mut state = reminding_state();
        check(&mut state, Ok(usage(85, 1)));
        assert!(state.usage.notice);

        state.on_session_disconnected(true);
        assert!(!state.usage.notice);
        let accounts = state.base_opts.accounts.clone();
        state.apply_bar_event(BarEvent::AccountsChanged(Ok(accounts)));
        state.apply_bar_event(BarEvent::AccountsChanged(Err("busy".into())));
        state.apply_bar_event(BarEvent::AuthStatus(signed_in("one", true)));
        assert!(state.usage.last.is_some());

        check(&mut state, Ok(usage(85, 1)));
        assert!(!state.usage.notice);
    }

    #[test]
    fn a_late_response_cannot_repopulate_usage_after_an_account_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let work = auth::Accounts::default().edit_at(
            &dir.path().join("auth.json"),
            auth::AccountEdit::Add("Work".into()),
        )?;
        for change in [
            BarEvent::AccountsChanged(Ok(work)),
            BarEvent::AuthStatus(signed_in("two", false)),
            BarEvent::AuthStatus(AuthStatus::SignedOut { reason: None }),
        ] {
            let mut state = reminding_state();
            check(&mut state, Ok(usage(10, 1)));
            let Some(BarAction::RefreshUsage(stale)) = state.usage.request() else {
                panic!()
            };
            assert!(state.usage.request().is_none());
            state.apply_bar_event(change);
            assert!(state.usage.last.is_none());
            state.apply_bar_event(BarEvent::Usage(stale, Ok(usage(100, 1))));
            assert!(state.usage.last.is_none());
            assert!(!state.usage.notice);
        }
        Ok(())
    }

    #[test]
    fn failures_keep_the_last_reading_and_back_off() {
        let mut meter = Meter::default();
        let now = Instant::now();
        let mut finish = |result| {
            let Some(BarAction::RefreshUsage(id)) = meter.request() else {
                panic!()
            };
            meter.finish(id, result, true, now);
            assert!(meter.last.is_some());
            (meter.failure, (meter.next.unwrap() - now).as_secs() / 60)
        };
        assert_eq!(finish(Ok(usage(1, 1))), (None, 1));
        for minutes in [2, 4, 8, 15, 15] {
            assert_eq!(
                finish(Err(Failure::RateLimited)),
                (Some(Failure::RateLimited), minutes)
            );
        }
        assert_eq!(finish(Ok(usage(1, 1))), (None, 1));
    }

    #[test]
    fn a_notice_waits_until_it_is_shown() {
        let mut meter = Meter {
            last: Some((Instant::now(), usage(80, 1))),
            notice: true,
            ..Meter::default()
        };
        let palette = Palette::for_theme(BarTheme::Light);
        let ctx = egui::Context::default();
        let shown = Instant::now() + Duration::from_secs(600);
        for (after, visible) in [(0, true), (14, true), (15, false)] {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                meter.notice(ui, &palette, shown + Duration::from_secs(after));
            });
            output.textures_delta.clear();
            assert_eq!(meter.notice, visible);
        }
    }

    #[test]
    fn reset_times_use_readable_units() {
        for (seconds, label) in [
            (0, "reset due"),
            (1, "resets in 1 min"),
            (3_600, "resets in 1 h 0 min"),
            (6 * 86_400 + 7_200, "resets in 6 d 2 h"),
        ] {
            assert_eq!(reset_label(seconds), label);
        }
    }
}
