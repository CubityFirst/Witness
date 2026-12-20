//! Settings → Updates (updates.tsx, map-ui-settings §2): a pure renderer of
//! the app-owned `UpdateFlow` (`cx.shell.update`), so a check or an install
//! keeps going when the user leaves Settings or hides the window. Buttons
//! push `UiCmd::{CheckUpdate, InstallUpdate}`; `logic()` runs them.
//!
//! Unlike updates.tsx, the phase does not reset to Idle on every mount: the
//! flow is app-owned and preloaded from `core.pending_update()`, so the
//! Install button shows as soon as the startup check has found a release.

use super::{button, note, progress_bar, row, section, title, toggle, Slot};
use crate::model::{UpdateFlow, UpdatePhase};
use crate::ui::widgets::{self, BadgeKind};
use crate::ui::{UiCmd, UiCtx};
use eframe::egui;

/// What the version row's trailing widget is.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    /// Primary "Install {version} & restart".
    Install(String),
    /// The busy badge while downloading / verifying.
    Progress(String),
    /// "Check for updates" ("Checking…", disabled, while checking).
    Check { checking: bool },
}

#[derive(Debug, Default)]
pub struct UpdatesSection {}

impl UpdatesSection {
    pub fn new() -> Self {
        UpdatesSection {}
    }

    pub fn show(&mut self, ui: &mut egui::Ui, cx: &mut UiCtx) {
        let fake = debug_update_flow();
        let flow = fake.as_ref().unwrap_or(&cx.shell.update);
        let label = version_label(env!("CARGO_PKG_VERSION"), &flow.phase);
        let action = action(flow);
        let notes = release_notes(&flow.phase).map(str::to_owned);
        let prerelease = prerelease_note(&flow.phase);
        let fraction = install_fraction(flow);
        // The release being installed came from the current channel; a switch
        // now could leave its re-check waiting behind a failed install.
        let installing = matches!(flow.phase, UpdatePhase::Installing(_));
        let mut check = cx.settings.current().check_for_updates;
        let mut prereleases = cx.settings.current().update_prereleases;

        let (clicked, check_changed, prereleases_changed) = section(ui, "Updates", |ui| {
            let clicked = row(
                ui,
                "update-version",
                Slot::Fit,
                |ui| {
                    let id = title(ui, &label);
                    if let Some(prerelease) = &prerelease {
                        note(ui, prerelease);
                    }
                    // Plain text, like the `<p>` (no markdown rendering).
                    if let Some(notes) = &notes {
                        note(ui, notes);
                    }
                    if let Some(fraction) = fraction {
                        progress_bar(ui, fraction);
                    }
                    id
                },
                |ui, _| match &action {
                    Action::Install(version) => {
                        widgets::btn_primary(ui, format!("Install {version} & restart")).clicked()
                    }
                    Action::Progress(text) => {
                        widgets::badge(ui, BadgeKind::Busy, text);
                        false
                    }
                    Action::Check { checking } => {
                        let text = if *checking {
                            "Checking…"
                        } else {
                            "Check for updates"
                        };
                        button(ui, !checking, text).clicked()
                    }
                },
            );
            widgets::group_divider(ui);
            let check_changed = toggle(
                ui,
                true,
                &mut check,
                "Check for updates at startup",
                "Looks for a new version shortly after launch. No meeting data is sent.",
            )
            .changed();
            widgets::group_divider(ui);
            let prereleases_changed = toggle(
                ui,
                !installing,
                &mut prereleases,
                "Include prereleases",
                "Also offers test builds before they become a full release. They may have more bugs.",
            )
            .changed();
            (clicked, check_changed, prereleases_changed)
        });

        if clicked {
            cx.cmds.push(match action {
                Action::Install(_) => UiCmd::InstallUpdate,
                _ => UiCmd::CheckUpdate,
            });
        }
        if check_changed {
            let mut next = cx.settings.current().clone();
            next.check_for_updates = check;
            cx.settings.save(next, cx.tasks);
        }
        if prereleases_changed {
            let mut next = cx.settings.current().clone();
            next.update_prereleases = prereleases;
            cx.settings.save(next, cx.tasks);
            // Checks the switched channel once the setting is saved.
            cx.shell.update.channel_changed();
        }
    }
}

/// Debug builds only, for passive snapshots: `WITNESS_DEBUG_UPDATE=prerelease`
/// shows a prerelease on offer (`=release` a full release). Rendered only;
/// the real update state is untouched and Install still acts on it.
#[cfg(debug_assertions)]
fn debug_update_flow() -> Option<UpdateFlow> {
    let prerelease = match std::env::var("WITNESS_DEBUG_UPDATE").as_deref() {
        Ok("prerelease") => true,
        Ok("release") => false,
        _ => return None,
    };
    let mut flow = UpdateFlow::default();
    flow.phase = UpdatePhase::Available(witness_core::service::UpdateInfo {
        current_version: env!("CARGO_PKG_VERSION").into(),
        version: "9.9.9".into(),
        notes: Some("See the release page for what changed.".into()),
        date: None,
        prerelease,
    });
    Some(flow)
}

#[cfg(not(debug_assertions))]
fn debug_update_flow() -> Option<UpdateFlow> {
    None
}

/// Says that the release on offer is a prerelease.
fn prerelease_note(phase: &UpdatePhase) -> Option<String> {
    match phase {
        UpdatePhase::Available(info) | UpdatePhase::Installing(info) if info.prerelease => {
            Some(format!("{} is a prerelease, a test build.", info.version))
        }
        _ => None,
    }
}

/// The installer download's progress (0..1) once its size is known.
fn install_fraction(flow: &UpdateFlow) -> Option<f32> {
    if !matches!(flow.phase, UpdatePhase::Installing(_)) {
        return None;
    }
    let p = flow.progress.as_ref()?;
    let total = p.total.filter(|t| *t > 0)?;
    Some((p.downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32)
}

/// "Witness 0.3.0", plus " · up to date" after a check found nothing.
fn version_label(version: &str, phase: &UpdatePhase) -> String {
    let current = if matches!(phase, UpdatePhase::Current) {
        " · up to date"
    } else {
        ""
    };
    format!("Witness {version}{current}")
}

fn action(flow: &UpdateFlow) -> Action {
    match &flow.phase {
        UpdatePhase::Available(info) => Action::Install(info.version.clone()),
        UpdatePhase::Installing(_) => Action::Progress(flow.progress_text()),
        UpdatePhase::Checking => Action::Check { checking: true },
        UpdatePhase::Idle | UpdatePhase::Current => Action::Check { checking: false },
    }
}

/// The About category's summary: the version and the update state.
pub(super) fn summary(version: &str, flow: &UpdateFlow) -> String {
    match &flow.phase {
        UpdatePhase::Available(info) if info.prerelease => {
            format!("Witness {version} · {} prerelease available", info.version)
        }
        UpdatePhase::Available(info) => format!("Witness {version} · {} available", info.version),
        UpdatePhase::Installing(info) => format!("Installing Witness {}…", info.version),
        UpdatePhase::Checking => format!("Witness {version} · checking for updates…"),
        UpdatePhase::Current => format!("Witness {version} · up to date"),
        UpdatePhase::Idle => format!("Witness {version} · privacy, diagnostics"),
    }
}

/// The release notes while an update is available or installing.
fn release_notes(phase: &UpdatePhase) -> Option<&str> {
    match phase {
        UpdatePhase::Available(info) | UpdatePhase::Installing(info) => {
            info.notes.as_deref().filter(|n| !n.trim().is_empty())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use witness_core::events::UpdateProgress;
    use witness_core::service::UpdateInfo;

    fn info(notes: Option<&str>) -> UpdateInfo {
        UpdateInfo {
            current_version: "0.2.1".into(),
            version: "0.3.0".into(),
            notes: notes.map(String::from),
            date: Some("2026-10-05".into()),
            prerelease: false,
        }
    }

    #[test]
    fn version_row_follows_the_phase() {
        assert_eq!(version_label("0.3.0", &UpdatePhase::Idle), "Witness 0.3.0");
        assert_eq!(
            version_label("0.3.0", &UpdatePhase::Current),
            "Witness 0.3.0 · up to date"
        );

        let mut flow = UpdateFlow::default();
        assert_eq!(action(&flow), Action::Check { checking: false });
        flow.phase = UpdatePhase::Checking;
        assert_eq!(action(&flow), Action::Check { checking: true });
        flow.phase = UpdatePhase::Available(info(None));
        assert_eq!(action(&flow), Action::Install("0.3.0".into()));
        flow.phase = UpdatePhase::Installing(info(None));
        assert_eq!(action(&flow), Action::Progress("starting…".into()));
        flow.progress = Some(UpdateProgress {
            downloaded: 3_000_000,
            total: Some(12_000_000),
        });
        assert_eq!(action(&flow), Action::Progress("downloading 25%".into()));
        assert_eq!(install_fraction(&flow), Some(0.25));
        flow.phase = UpdatePhase::Available(info(None));
        assert_eq!(install_fraction(&flow), None, "only while installing");
    }

    #[test]
    fn notes_show_only_with_a_release() {
        assert_eq!(release_notes(&UpdatePhase::Current), None);
        assert_eq!(
            release_notes(&UpdatePhase::Available(info(Some("Fixes\n- a")))),
            Some("Fixes\n- a")
        );
        assert_eq!(
            release_notes(&UpdatePhase::Installing(info(Some("  ")))),
            None
        );
        assert_eq!(release_notes(&UpdatePhase::Available(info(None))), None);
    }

    #[test]
    fn summary_follows_the_phase() {
        let mut flow = UpdateFlow::default();
        assert_eq!(
            summary("0.3.0", &flow),
            "Witness 0.3.0 · privacy, diagnostics"
        );
        flow.phase = UpdatePhase::Current;
        assert_eq!(summary("0.3.0", &flow), "Witness 0.3.0 · up to date");
        flow.phase = UpdatePhase::Available(info(None));
        assert_eq!(summary("0.2.1", &flow), "Witness 0.2.1 · 0.3.0 available");
        flow.phase = UpdatePhase::Installing(info(None));
        assert_eq!(summary("0.2.1", &flow), "Installing Witness 0.3.0…");
    }

    #[test]
    fn prereleases_are_named_as_such() {
        let pre = UpdateInfo {
            prerelease: true,
            ..info(None)
        };
        assert_eq!(prerelease_note(&UpdatePhase::Available(info(None))), None);
        assert_eq!(
            prerelease_note(&UpdatePhase::Available(pre.clone())).as_deref(),
            Some("0.3.0 is a prerelease, a test build.")
        );
        assert!(prerelease_note(&UpdatePhase::Installing(pre.clone())).is_some());
        assert_eq!(prerelease_note(&UpdatePhase::Current), None);
        let mut flow = UpdateFlow::default();
        flow.phase = UpdatePhase::Available(pre);
        assert_eq!(
            summary("0.2.1", &flow),
            "Witness 0.2.1 · 0.3.0 prerelease available"
        );
    }
}
