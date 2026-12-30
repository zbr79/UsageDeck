//! What the updater is doing, as Settings → About → Updates renders it, and how each step
//! of a check changes it. No I/O here, so the tests run on any platform.
//!
//! Only a check the user asked for shows its progress and result. A background check shows
//! nothing until it has a verified installer: its "up to date" and its failures leave `Idle`.

use super::hold::UpdateHold;
use serde::Serialize;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static LAST_DIAG_REPORT: OnceLock<Mutex<Option<String>>> = OnceLock::new();

/// Save the latest formatted updater diagnostics block so Copy Diagnostics can include it.
pub fn save_diag_report(report: String) {
    let lock = LAST_DIAG_REPORT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = Some(report);
    }
}

/// Read the latest formatted updater diagnostics block, if the updater has started.
pub fn last_diag_report() -> Option<String> {
    LAST_DIAG_REPORT
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|guard| guard.clone())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum Phase {
    /// Nothing to show: no check yet, or the last one ran in the background and found nothing.
    Idle,
    /// A check the user asked for is running.
    Checking,
    /// A check the user asked for is downloading this version's installer.
    Downloading { version: String },
    /// The user's check found nothing newer than the running app.
    UpToDate,
    /// The user's check, or the start of the installer, failed.
    Failed { message: String },
    /// A verified installer for `version` is on disk.
    Ready {
        version: String,
        #[serde(skip)]
        installer: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    #[serde(flatten)]
    pub phase: Phase,
    /// When the last check finished, whatever it found (ms since the Unix epoch).
    pub last_checked: Option<u64>,
    pub current_version: String,
    /// What the last finished check was and found, also when it showed nothing (diagnostics).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_check: Option<LastCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Trigger {
    Background,
    Manual,
}

/// The last finished check, kept whether or not it showed anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LastCheck {
    pub trigger: Trigger,
    /// "up to date", "update 1.5.0 downloaded" or "failed: <why>"
    pub result: String,
    /// the newest release GitHub named, when it answered
    pub latest_version: Option<String>,
}

impl UpdateStatus {
    /// The updater part of the diagnostics report. `time` formats ms since the epoch.
    pub fn report(&self, time: impl Fn(u64) -> String) -> String {
        let shown = match &self.phase {
            Phase::Idle => "none (idle)".to_string(),
            Phase::Checking => "Checking for updates".into(),
            Phase::Downloading { version } => format!("Downloading {version}"),
            Phase::UpToDate => "You're up to date".into(),
            Phase::Failed { message } => format!("Couldn't check for updates ({message})"),
            Phase::Ready { version, .. } => format!("Update {version} is ready"),
        };
        let last = match (&self.last_check, self.last_checked) {
            (Some(check), Some(at)) => {
                let trigger = match check.trigger {
                    Trigger::Manual => "manual",
                    Trigger::Background => "background",
                };
                let latest = check.latest_version.as_deref().unwrap_or("not learned");
                format!(
                    "{} ({trigger}) -> {}; latest release seen: {latest}",
                    time(at),
                    check.result
                )
            }
            _ => "none since UsageDeck started".into(),
        };
        format!(
            "Running version: {}\nLast check: {last}\nStatus: {shown}",
            self.current_version
        )
    }
}

/// How a check ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Ready { version: String, installer: PathBuf },
    UpToDate,
    Failed(String),
}

/// The status plus the check in progress, if any. One check runs at a time, so a tray click
/// during a background check neither downloads twice nor starts a second request.
#[derive(Debug)]
pub struct Machine {
    status: UpdateStatus,
    running: Option<Trigger>,
    /// the newest release the running check was told about
    latest_seen: Option<String>,
}

impl Machine {
    pub fn new(current_version: String) -> Self {
        Self {
            status: UpdateStatus {
                phase: Phase::Idle,
                last_checked: None,
                current_version,
                last_check: None,
            },
            running: None,
            latest_seen: None,
        }
    }

    pub fn status(&self) -> &UpdateStatus {
        &self.status
    }

    /// A check is asked for. Returns true when the caller should run it; false when one is
    /// already running, in which case a manual request makes that check report as manual.
    pub fn begin(&mut self, trigger: Trigger) -> bool {
        if trigger == Trigger::Manual {
            // The update is already here: keep offering it rather than a spinner; the check
            // still runs, quietly, in case a newer release came out since.
            if !matches!(self.status.phase, Phase::Ready { .. }) {
                self.status.phase = Phase::Checking;
            }
        }
        match self.running {
            Some(_) => {
                if trigger == Trigger::Manual {
                    self.running = Some(Trigger::Manual);
                }
                false
            }
            None => {
                self.running = Some(trigger);
                true
            }
        }
    }

    /// GitHub named `version` as the newest release.
    pub fn saw_release(&mut self, version: String) {
        self.latest_seen = Some(version);
    }

    /// The running check starts downloading `version` (no cached copy verified).
    pub fn downloading(&mut self, version: String) {
        if self.running == Some(Trigger::Manual) && self.status.phase == Phase::Checking {
            self.status.phase = Phase::Downloading { version };
        }
    }

    /// The running check ended at `now_ms`.
    pub fn finish(&mut self, outcome: Outcome, now_ms: u64) {
        let trigger = self.running.take().unwrap_or(Trigger::Background);
        let manual = trigger == Trigger::Manual;
        self.status.last_checked = Some(now_ms);
        self.status.last_check = Some(LastCheck {
            trigger,
            result: match &outcome {
                Outcome::Ready { version, .. } => format!("update {version} downloaded"),
                Outcome::UpToDate => "up to date".into(),
                Outcome::Failed(why) => format!("failed: {why}"),
            },
            latest_version: self.latest_seen.take(),
        });
        let phase = &mut self.status.phase;
        *phase = match outcome {
            Outcome::Ready { version, installer } => Phase::Ready { version, installer },
            Outcome::UpToDate if manual => Phase::UpToDate,
            // The installer already on disk stays good when GitHub cannot be reached.
            Outcome::Failed(_) if matches!(phase, Phase::Ready { .. }) => return,
            Outcome::Failed(message) if manual => Phase::Failed { message },
            Outcome::UpToDate | Outcome::Failed(_) => Phase::Idle,
        };
    }

    /// The verified installer to run, when an update is ready.
    pub fn installer(&self) -> Option<&Path> {
        match &self.status.phase {
            Phase::Ready { installer, .. } => Some(installer),
            _ => None,
        }
    }

    /// The version whose verified installer is on disk, when an update is ready.
    pub fn ready_version(&self) -> Option<&str> {
        match &self.status.phase {
            Phase::Ready { version, .. } => Some(version),
            _ => None,
        }
    }

    /// The installer could not be started.
    pub fn install_failed(&mut self, message: String) {
        self.status.phase = Phase::Failed { message };
    }
}

/// What the auto-install watcher decided on its last look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoInstall {
    /// Automatic updates are paused; only a click on Install installs.
    Held {
        /// Version the user went back from; `None` when they switched updates off themselves.
        went_back_from: Option<String>,
    },
    /// A development or cargo-target build never replaces itself.
    DevBuild,
    NothingReady,
    /// The settings window is open: the restart would close it under the user.
    WaitingForSettings {
        version: String,
    },
    Install {
        version: String,
    },
}

impl fmt::Display for AutoInstall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Held {
                went_back_from: Some(version),
            } => write!(f, "paused since going back from {version}"),
            Self::Held {
                went_back_from: None,
            } => f.write_str("paused, automatic updates are switched off"),
            Self::DevBuild => f.write_str("never in a development build"),
            Self::NothingReady => f.write_str("no update ready"),
            Self::WaitingForSettings { version } => {
                write!(
                    f,
                    "waiting for the settings window to close to install {version}"
                )
            }
            Self::Install { version } => write!(f, "installing {version}"),
        }
    }
}

/// Install the ready update as soon as it is downloaded, except while the settings window is open
/// (the restart would close it; it offers "Update available" instead); then once it closes.
/// Never while updates are on hold, whether or not one is ready.
pub fn decide_auto_install(
    ready: Option<&str>,
    hold: Option<&UpdateHold>,
    settings_open: bool,
    dev_build: bool,
) -> AutoInstall {
    if let Some(hold) = hold {
        return AutoInstall::Held {
            went_back_from: hold.went_back_from.clone(),
        };
    }
    if dev_build {
        return AutoInstall::DevBuild;
    }
    let Some(version) = ready else {
        return AutoInstall::NothingReady;
    };
    let version = version.to_string();
    if settings_open {
        AutoInstall::WaitingForSettings { version }
    } else {
        AutoInstall::Install { version }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn machine() -> Machine {
        Machine::new("1.4.0".into())
    }

    fn ready(version: &str) -> Outcome {
        Outcome::Ready {
            version: version.into(),
            installer: PathBuf::from(format!("C:/Temp/UsageDeck-{version}-setup.exe")),
        }
    }

    fn check(m: &mut Machine, trigger: Trigger, outcome: Outcome) {
        assert!(m.begin(trigger), "no check was running");
        m.finish(outcome, 1_000);
    }

    #[test]
    fn serializes_for_the_frontend_without_the_installer_path() {
        let mut m = machine();
        assert_eq!(
            serde_json::to_value(m.status()).unwrap(),
            json!({ "state": "idle", "lastChecked": null, "currentVersion": "1.4.0" })
        );
        check(&mut m, Trigger::Background, ready("1.5.0"));
        assert_eq!(
            serde_json::to_value(m.status()).unwrap(),
            json!({
                "state": "ready",
                "version": "1.5.0",
                "lastChecked": 1000,
                "currentVersion": "1.4.0",
                "lastCheck": {
                    "trigger": "background",
                    "result": "update 1.5.0 downloaded",
                    "latestVersion": null
                }
            })
        );
        m.install_failed("access denied".into());
        assert_eq!(
            serde_json::to_value(m.status()).unwrap()["state"],
            json!("failed")
        );
        let mut m = machine();
        m.begin(Trigger::Manual);
        m.downloading("1.5.0".into());
        assert_eq!(
            serde_json::to_value(m.status()).unwrap(),
            json!({
                "state": "downloading",
                "version": "1.5.0",
                "lastChecked": null,
                "currentVersion": "1.4.0"
            })
        );
        m.finish(Outcome::UpToDate, 5);
        assert_eq!(
            serde_json::to_value(m.status()).unwrap()["state"],
            json!("upToDate")
        );
    }

    #[test]
    fn background_checks_stay_silent_unless_an_update_is_ready() {
        let mut m = machine();
        assert!(m.begin(Trigger::Background));
        assert_eq!(
            m.status().phase,
            Phase::Idle,
            "no spinner for a background check"
        );
        m.downloading("1.5.0".into());
        assert_eq!(m.status().phase, Phase::Idle, "no download progress either");
        m.finish(Outcome::UpToDate, 10);
        assert_eq!(m.status().phase, Phase::Idle);
        assert_eq!(m.status().last_checked, Some(10));

        check(
            &mut m,
            Trigger::Background,
            Outcome::Failed("offline".into()),
        );
        assert_eq!(m.status().phase, Phase::Idle);
        assert_eq!(m.status().last_checked, Some(1_000));
    }

    #[test]
    fn manual_checks_show_progress_and_every_result() {
        let mut m = machine();
        assert!(m.begin(Trigger::Manual));
        assert_eq!(m.status().phase, Phase::Checking);
        m.downloading("1.5.0".into());
        assert_eq!(
            m.status().phase,
            Phase::Downloading {
                version: "1.5.0".into()
            }
        );
        m.finish(ready("1.5.0"), 1);
        assert!(matches!(&m.status().phase, Phase::Ready { version, .. } if version == "1.5.0"));

        let mut m = machine();
        check(&mut m, Trigger::Manual, Outcome::UpToDate);
        assert_eq!(m.status().phase, Phase::UpToDate);
        check(&mut m, Trigger::Manual, Outcome::Failed("offline".into()));
        assert_eq!(
            m.status().phase,
            Phase::Failed {
                message: "offline".into()
            }
        );
        // the next background check clears a result the user has seen
        check(&mut m, Trigger::Background, Outcome::UpToDate);
        assert_eq!(m.status().phase, Phase::Idle);
    }

    #[test]
    fn one_check_at_a_time_and_a_click_during_a_background_check_makes_it_manual() {
        let mut m = machine();
        assert!(m.begin(Trigger::Background));
        assert!(!m.begin(Trigger::Background));
        assert!(!m.begin(Trigger::Manual), "the running check is reused");
        assert_eq!(
            m.status().phase,
            Phase::Checking,
            "the click shows feedback"
        );
        m.finish(Outcome::UpToDate, 2);
        assert_eq!(
            m.status().phase,
            Phase::UpToDate,
            "reported as the user's check"
        );
        assert!(m.begin(Trigger::Background), "free again once finished");
    }

    #[test]
    fn a_manual_check_keeps_offering_a_ready_update() {
        let mut m = machine();
        check(&mut m, Trigger::Background, ready("1.5.0"));
        assert!(m.begin(Trigger::Manual));
        assert!(
            matches!(&m.status().phase, Phase::Ready { version, .. } if version == "1.5.0"),
            "asking again keeps the ready update, not a spinner"
        );
        m.finish(ready("1.5.1"), 3);
        assert!(matches!(&m.status().phase, Phase::Ready { version, .. } if version == "1.5.1"));
    }

    #[test]
    fn a_failed_check_keeps_an_installer_that_is_already_verified() {
        for trigger in [Trigger::Background, Trigger::Manual] {
            let mut m = machine();
            check(&mut m, Trigger::Background, ready("1.5.0"));
            check(&mut m, trigger, Outcome::Failed("offline".into()));
            assert_eq!(
                m.installer(),
                Some(Path::new("C:/Temp/UsageDeck-1.5.0-setup.exe")),
                "{trigger:?}"
            );
        }
    }

    #[test]
    fn install_is_only_possible_when_ready() {
        let mut m = machine();
        assert_eq!(m.installer(), None);
        check(&mut m, Trigger::Manual, Outcome::UpToDate);
        assert_eq!(m.installer(), None);
        check(&mut m, Trigger::Background, ready("1.5.0"));
        assert!(m.installer().is_some());
        m.install_failed("access denied".into());
        assert_eq!(m.installer(), None);
    }

    #[test]
    fn auto_install_runs_at_once_unless_settings_is_open() {
        let ready = Some("1.5.3");
        assert_eq!(
            decide_auto_install(ready, None, false, false),
            AutoInstall::Install {
                version: "1.5.3".into()
            }
        );
        assert_eq!(
            decide_auto_install(ready, None, true, false),
            AutoInstall::WaitingForSettings {
                version: "1.5.3".into()
            }
        );
    }

    #[test]
    fn auto_install_never_runs_without_an_update_or_in_a_dev_build() {
        assert_eq!(
            decide_auto_install(None, None, false, false),
            AutoInstall::NothingReady
        );
        assert_eq!(
            decide_auto_install(Some("1.5.3"), None, false, true),
            AutoInstall::DevBuild
        );
    }

    #[test]
    fn auto_install_stops_once_the_update_is_no_longer_ready() {
        let mut m = machine();
        assert_eq!(m.ready_version(), None);
        check(&mut m, Trigger::Background, ready("1.5.3"));
        assert_eq!(m.ready_version(), Some("1.5.3"));
        // a failed start of the installer is not retried until a check finds the update again
        m.install_failed("access denied".into());
        assert_eq!(m.ready_version(), None);
        assert_eq!(
            decide_auto_install(m.ready_version(), None, false, false),
            AutoInstall::NothingReady
        );
        check(&mut m, Trigger::Background, ready("1.5.3"));
        assert_eq!(m.ready_version(), Some("1.5.3"));
    }

    #[test]
    fn auto_install_decisions_read_as_log_lines() {
        let v = || "1.5.3".to_string();
        assert_eq!(
            AutoInstall::WaitingForSettings { version: v() }.to_string(),
            "waiting for the settings window to close to install 1.5.3"
        );
        assert_eq!(
            AutoInstall::Install { version: v() }.to_string(),
            "installing 1.5.3"
        );
        assert_eq!(AutoInstall::NothingReady.to_string(), "no update ready");
        assert_eq!(
            AutoInstall::Held {
                went_back_from: Some("3.0.0".into())
            }
            .to_string(),
            "paused since going back from 3.0.0"
        );
        assert_eq!(
            AutoInstall::Held {
                went_back_from: None
            }
            .to_string(),
            "paused, automatic updates are switched off"
        );
    }

    #[test]
    fn a_hold_stops_every_automatic_install() {
        for went_back_from in [None, Some("3.0.0".to_string())] {
            let hold = UpdateHold {
                went_back_from: went_back_from.clone(),
            };
            for ready in [None, Some("3.0.0")] {
                for (settings_open, dev_build) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    assert_eq!(
                        decide_auto_install(ready, Some(&hold), settings_open, dev_build),
                        AutoInstall::Held {
                            went_back_from: went_back_from.clone()
                        },
                        "ready={ready:?} settings_open={settings_open} dev_build={dev_build}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_last_check_is_recorded_even_when_nothing_was_shown() {
        let mut m = machine();
        let time = |ms: u64| format!("t{ms}");
        assert_eq!(
            m.status().report(time),
            "Running version: 1.4.0\nLast check: none since UsageDeck started\nStatus: none (idle)"
        );

        assert!(m.begin(Trigger::Background));
        m.saw_release("1.4.0".into());
        m.finish(Outcome::UpToDate, 7);
        assert_eq!(m.status().phase, Phase::Idle);
        assert_eq!(
            m.status().report(time),
            "Running version: 1.4.0\nLast check: t7 (background) -> up to date; latest release seen: 1.4.0\nStatus: none (idle)"
        );

        check(&mut m, Trigger::Manual, Outcome::Failed("HTTP 403".into()));
        assert_eq!(
            m.status().report(time),
            "Running version: 1.4.0\nLast check: t1000 (manual) -> failed: HTTP 403; latest release seen: not learned\nStatus: Couldn't check for updates (HTTP 403)"
        );

        // a failed check keeps the ready update, and the record still says it failed
        check(&mut m, Trigger::Background, ready("1.5.0"));
        check(
            &mut m,
            Trigger::Background,
            Outcome::Failed("offline".into()),
        );
        assert_eq!(
            m.status().report(time),
            "Running version: 1.4.0\nLast check: t1000 (background) -> failed: offline; latest release seen: not learned\nStatus: Update 1.5.0 is ready"
        );
    }
}
