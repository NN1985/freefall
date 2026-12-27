//! Profile controls share the existing Account tab, OAuth prompts and status.
use super::*;
use crate::usage::{Failure, Usage};
use auth::AccountEdit;
use futures_util::{StreamExt, stream};

const MAX_CONCURRENT_CHECKS: usize = 2;

#[derive(Debug, Default)]
pub(super) struct Editor {
    name: Option<String>,
    confirming: bool,
    error: Option<String>,
    pub pending: bool,
}

impl Editor {
    pub fn editing(&self) -> bool {
        self.pending || self.confirming || self.name.is_some()
    }
}

impl BarState {
    pub(super) fn accounts_changed(&mut self, result: Result<auth::Accounts, String>) {
        self.account_editor.pending = false;
        match result {
            Ok(accounts) => {
                let previous = &self.base_opts.accounts.current;
                if accounts.current == *previous {
                    // A recheck may have picked up a different sign-in.
                    self.profile_usage.forget(previous.as_ref());
                }
                self.profile_usage.retain(&accounts);
                if accounts.current != *previous {
                    self.diagnostics = DiagnosticsState::default();
                    self.usage = usage::Meter::default();
                    self.sign_in = SignInUiState::Idle;
                    self.status_line.clear();
                    self.status_tone = Tone::Info;
                }
                self.base_opts.accounts = accounts;
                self.account_editor = Editor::default();
                self.auth_status = AuthStatus::Unknown;
            }
            Err(error) => {
                self.account_editor.error = Some(error);
                self.account_editor.confirming = false;
            }
        }
    }
}

impl BarApp {
    pub(super) fn account_selector(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let idle = !self.state.is_active()
            && !self.state.sign_in.is_in_progress()
            && !self.state.diagnostics.running
            && !self.state.account_editor.pending;
        let accounts = &self.state.base_opts.accounts;
        let editor = &mut self.state.account_editor;
        let mut action = None;
        let mut focus_name = false;
        ui.add_enabled_ui(idle, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Profile").size(12.).color(p.muted));
                let mut selected = accounts.current.clone();
                egui::ComboBox::from_id_salt("account_profile")
                    .width(190.)
                    .height(150.)
                    .truncate()
                    .selected_text(accounts.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut selected, None, "Default");
                        for profile in &accounts.profiles {
                            ui.selectable_value(
                                &mut selected,
                                Some(profile.clone()),
                                &profile.name,
                            );
                        }
                    })
                    .response
                    .on_hover_text("Use this profile for future connections and wake starts");
                if selected != accounts.current {
                    action = Some(AccountEdit::Select(selected));
                }
                if editor.name.is_none() && !editor.confirming {
                    if action_button(
                        ui,
                        p,
                        "+ Add account",
                        p.secondary_tint(),
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        focus_name = true;
                        editor.name = Some(String::new());
                        editor.error = None;
                    }
                    if accounts.current.is_some()
                        && button(
                            ui,
                            "Remove",
                            p.ghost_tint(),
                            Lead::None,
                            true,
                            ButtonSpec::CHIP,
                        )
                        .clicked()
                    {
                        editor.confirming = true;
                        editor.error = None;
                    }
                }
            });

            if editor.confirming {
                ui.label(
                    RichText::new(format!(
                        "Remove “{}” and its saved sign-in from this device?",
                        accounts.label()
                    ))
                    .color(p.amber)
                    .size(12.),
                );
            }
            if editor.name.is_some() || editor.confirming {
                ui.horizontal_wrapped(|ui| {
                    if let Some(name) = &mut editor.name {
                        let input = ui.add(
                            TextEdit::singleline(name)
                                .hint_text("Profile name, e.g. Work")
                                .char_limit(40)
                                .desired_width(210.),
                        );
                        if focus_name {
                            input.request_focus();
                        }
                        let submitted =
                            input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        let create = action_button(
                            ui,
                            p,
                            "Create",
                            p.primary_tint(),
                            !name.trim().is_empty(),
                            ButtonSpec::CHIP,
                        );
                        if (submitted || create.clicked()) && !name.trim().is_empty() {
                            action = Some(AccountEdit::Add(name.clone()));
                        }
                    } else if button(
                        ui,
                        "Remove and use Default",
                        p.warning_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        action = Some(AccountEdit::RemoveCurrent);
                    }
                    if button(
                        ui,
                        "Cancel",
                        p.ghost_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        *editor = Editor::default();
                    }
                });
            }
        });
        if let Some(error) = &editor.error {
            ui.label(RichText::new(error).size(12.).color(p.red_text));
        }
        if let Some(edit) = action {
            editor.pending = true;
            self.dispatch(BarAction::EditAccount(edit));
        }
        ui.add_space(4.0);
    }
}

type Reading = Result<Usage, Failure>;

/// Report every profile's usage without changing the saved selection. Canceling
/// starts no further checks but still waits for those underway.
pub(super) async fn check_usage<F>(
    accounts: &auth::Accounts,
    cancel: &CancellationToken,
    fetch: impl Fn(auth::Accounts) -> F,
    mut report: impl FnMut(Option<auth::Profile>, Reading),
) where
    F: Future<Output = Reading>,
{
    let checks = accounts
        .each_profile()
        .take_while(|_| !cancel.is_cancelled())
        .map(|account| {
            let profile = account.current.clone();
            let reading = fetch(account);
            async move { (profile, reading.await) }
        });
    let mut results = stream::iter(checks).buffer_unordered(MAX_CONCURRENT_CHECKS);
    while let Some((profile, reading)) = results.next().await {
        report(profile, reading);
    }
}

#[derive(Debug)]
struct Row {
    profile: Option<auth::Profile>,
    /// `None` while the check is running.
    reading: Option<(Reading, Instant)>,
}

/// Latest usage check, keyed by profile so it survives switching between them.
#[derive(Debug, Default)]
pub(super) struct ProfileUsage {
    id: uuid::Uuid,
    rows: Vec<Row>,
}

impl ProfileUsage {
    fn checking(&self) -> bool {
        self.rows.iter().any(|row| row.reading.is_none())
    }

    fn start(&mut self, accounts: &auth::Accounts) -> BarAction {
        self.id = uuid::Uuid::new_v4();
        self.rows = accounts
            .each_profile()
            .map(|account| Row {
                profile: account.current,
                reading: None,
            })
            .collect();
        BarAction::CheckProfileUsage {
            id: self.id,
            accounts: accounts.clone(),
        }
    }

    pub(super) fn finish(
        &mut self,
        id: uuid::Uuid,
        profile: Option<&auth::Profile>,
        reading: Reading,
    ) {
        if self.id == id
            && let Some(row) = self
                .rows
                .iter_mut()
                .find(|row| row.profile.as_ref() == profile)
        {
            row.reading = Some((reading, Instant::now()));
        }
    }

    /// Drop a profile whose sign-in changed, along with any check still running for it.
    pub(super) fn forget(&mut self, profile: Option<&auth::Profile>) {
        self.rows.retain(|row| row.profile.as_ref() != profile);
    }

    fn retain(&mut self, accounts: &auth::Accounts) {
        self.rows.retain(|row| {
            row.profile
                .as_ref()
                .is_none_or(|p| accounts.profiles.contains(p))
        });
    }
}

impl BarApp {
    pub(super) fn profile_usage_ui(&mut self, ui: &mut egui::Ui, p: &Palette) {
        if self.state.base_opts.accounts.profiles.is_empty() {
            return;
        }
        ui.add_space(4.0);
        let checking = self.state.profile_usage.checking();
        if button(
            ui,
            if checking { "Checking…" } else { "Check all profiles" },
            p.ghost_tint(),
            Lead::None,
            !checking,
            ButtonSpec::CHIP,
        )
        .on_hover_text(
            "Check Skydive usage once for Default and every named profile. Saved sign-ins may refresh.",
        )
        .clicked()
        {
            let action = self
                .state
                .profile_usage
                .start(&self.state.base_opts.accounts);
            self.dispatch(action);
        }
        for row in &self.state.profile_usage.rows {
            let name = row.profile.as_ref().map_or("Default", |p| &p.name);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(name).size(12.).strong());
                let (text, color) = match &row.reading {
                    None => ("Checking…".to_owned(), p.muted),
                    Some((Err(failure), _)) => (failure.to_string(), p.amber),
                    Some((Ok(usage), checked)) => {
                        ui.ctx().request_repaint_after(Duration::from_secs(30));
                        (
                            format!("{usage} · {}", usage::age_label(checked.elapsed())),
                            if usage.warning().is_some() {
                                p.amber
                            } else {
                                p.muted
                            },
                        )
                    }
                };
                ui.label(RichText::new(text).size(12.).color(color));
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn usage(used: u8) -> Usage {
        Usage::parse(&json!({"rate_limit": {"primary_window": {"used_percent": used}}})).unwrap()
    }

    fn accounts(path: &Path, names: &[&str]) -> Result<auth::Accounts> {
        names.iter().try_fold(auth::Accounts::default(), |a, name| {
            a.edit_at(path, AccountEdit::Add((*name).into()))
        })
    }

    #[tokio::test(start_paused = true)]
    async fn checks_each_profile_as_itself_with_bounded_concurrency() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("auth.json");
        let accounts = accounts(&path, &["Work", "Home", "Lab", "Spare"])?;
        let saved = std::fs::read(&path)?;
        let (running, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let mut seen = Vec::new();
        check_usage(
            &accounts,
            &CancellationToken::new(),
            |account| {
                let (running, peak) = (&running, &peak);
                async move {
                    peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    if account.label() == "Home" {
                        return Err(Failure::SignIn);
                    }
                    Ok(usage(account.label().len() as u8))
                }
            },
            |profile, reading| seen.push((profile.map(|p| p.name), reading)),
        )
        .await;
        seen.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            seen,
            [
                (None, Ok(usage(7))),
                (Some("Home".into()), Err(Failure::SignIn)),
                (Some("Lab".into()), Ok(usage(3))),
                (Some("Spare".into()), Ok(usage(5))),
                (Some("Work".into()), Ok(usage(4))),
            ]
        );
        assert_eq!(peak.into_inner(), MAX_CONCURRENT_CHECKS);
        assert_eq!(std::fs::read(&path)?, saved);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn canceling_finishes_running_checks_and_starts_no_more() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let accounts = accounts(&dir.path().join("auth.json"), &["Work", "Home", "Lab"])?;
        let cancel = CancellationToken::new();
        let finished = AtomicUsize::new(0);
        let check = check_usage(
            &accounts,
            &cancel,
            |_| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(usage(1))
            },
            |_, _| {},
        );
        tokio::join!(check, async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancel();
        });
        assert_eq!(finished.into_inner(), MAX_CONCURRENT_CHECKS);
        Ok(())
    }

    #[test]
    fn readings_follow_profiles_across_selection_removal_and_sign_out() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("auth.json");
        let accounts = accounts(&path, &["Work", "Home"])?;
        let [work, home] = &accounts.profiles[..] else {
            panic!("expected two profiles")
        };
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        state.base_opts.accounts = accounts.clone();
        let names = |state: &BarState| -> Vec<Option<String>> {
            let rows = &state.profile_usage.rows;
            rows.iter()
                .map(|r| r.profile.as_ref().map(|p| p.name.clone()))
                .collect()
        };
        let result = |id, profile: Option<&auth::Profile>, used| BarEvent::ProfileUsage {
            id,
            profile: profile.cloned(),
            reading: Ok(usage(used)),
        };

        state.profile_usage.start(&accounts);
        let stale = state.profile_usage.id;
        state.profile_usage.start(&accounts);
        let id = state.profile_usage.id;
        state.apply_bar_event(result(stale, None, 99));
        assert!(state.profile_usage.rows.iter().all(|r| r.reading.is_none()));
        state.apply_bar_event(result(id, Some(work), 40));

        // Switching keeps readings, and checks underway still land.
        let switched = accounts.edit_at(&path, AccountEdit::Select(Some(work.clone())))?;
        state.apply_bar_event(BarEvent::AccountsChanged(Ok(switched.clone())));
        state.apply_bar_event(result(id, None, 10));
        state.apply_bar_event(result(id, Some(home), 20));
        assert!(!state.profile_usage.checking());
        assert_eq!(names(&state).len(), 3);

        // Signing out discards only that profile, including a late result.
        state.sign_out();
        state.apply_bar_event(result(id, Some(work), 40));
        assert_eq!(names(&state), [None, Some("Home".into())]);

        // The driver reports the same selection after a recheck.
        state.profile_usage.start(&switched);
        state.apply_bar_event(BarEvent::AccountsChanged(Ok(switched.clone())));
        assert_eq!(names(&state), [None, Some("Home".into())]);

        let on_home = switched.edit_at(&path, AccountEdit::Select(Some(home.clone())))?;
        state.apply_bar_event(BarEvent::AccountsChanged(Ok(on_home.clone())));
        let removed = on_home.edit_at(&path, AccountEdit::RemoveCurrent)?;
        state.apply_bar_event(BarEvent::AccountsChanged(Ok(removed)));
        assert_eq!(names(&state), [None]);
        Ok(())
    }
}
