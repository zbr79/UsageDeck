//! Pure-Rust background auto-updater.
//!
//! Checks for new releases 5 s after start and every 3 min thereafter using a two-stage flow:
//! 1. **Zero-API-quota tag probe:** sends `HEAD https://github.com/zbr79/UsageDeck/releases/latest`
//!    without following redirects and parses the `Location` tag. This consumes zero GitHub REST
//!    API rate-limit quota (unlike `api.github.com`, where even `304 Not Modified` decrements the
//!    60 req/hr unauthenticated limit). When the running version is already up to date (or the
//!    newest installer is already verified on disk), the check finishes immediately with 0 API
//!    calls.
//! 2. **Verified metadata & download:** only when a newer version is published (or if the web
//!    probe is unavailable), queries `api.github.com` once for `UsageDeck-Setup.exe`'s exact byte
//!    size and SHA-256 digest, verifies the downloaded bytes with
//!    `usagedeck_core::updater::{release, status}`, writes atomically to `%TEMP%`, and launches it
//!    silently with `/S /R /UPDATE` before exiting so the installer can replace the executable and
//!    relaunch UsageDeck automatically.
//!
//! Safety rules (parity with v1):
//! - Debug and Cargo-target builds never run background checks or auto-install themselves
//!   (manual `check_now` still works).
//! - Auto-install waits while `pause_auto_install` is `true` (e.g., while the Settings dialog is
//!   open) and proceeds once it clears.
//! - While updates are on hold (the user went back to this version, or switched updates off) there
//!   are no background checks and nothing installs by itself. A manual check still finds and
//!   downloads an update, and an explicit click on Install installs it.
//! - The user's data is backed up before the installer starts. A backup that fails never stops the
//!   update.

use chrono::{Local, TimeZone};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::{self, UnboundedSender};
use usagedeck_core::updater::hold::UpdateHold;
use usagedeck_core::updater::release::{
    is_newer, parse_release, parse_release_tag_from_location, verify, Release, UpdateError, Version,
};
use usagedeck_core::updater::status::{decide_auto_install, save_diag_report, Machine, Outcome};

pub use usagedeck_core::updater::status::{AutoInstall, Phase, Trigger, UpdateStatus};

pub const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/zbr79/UsageDeck/releases/latest";
pub const LATEST_RELEASE_WEB_URL: &str = "https://github.com/zbr79/UsageDeck/releases/latest";

/// GitHub's API rejects requests without a User-Agent.
const USER_AGENT: &str = "UsageDeck-updater";

const FIRST_CHECK: Duration = Duration::from_secs(5);
const CHECK_INTERVAL: Duration = Duration::from_secs(3 * 60);
const API_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const AUTO_INSTALL_POLL: Duration = Duration::from_secs(1);
const MIN_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60);
const DEFAULT_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(15 * 60);
const MAX_RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(65 * 60);

/// Silent NSIS flags: `/S` silent mode (closes running UsageDeck without prompting), `/R`
/// relaunches the app after install, `/UPDATE` preserves API keys and the Run entry.
pub const INSTALLER_ARGS: [&str; 3] = ["/S", "/R", "/UPDATE"];

/// Callback invoked whenever [`UpdateStatus`] changes.
pub type StatusCallback = Arc<dyn Fn(&UpdateStatus) + Send + Sync>;

/// Callback invoked whenever a new update starts downloading (both background and manual checks).
pub type UpdateStartingCallback = Arc<dyn Fn(&str) + Send + Sync>;

/// Callback invoked to exit the application once the verified installer has been spawned.
/// Defaults to `std::process::exit(0)` when not provided.
pub type ExitCallback = Arc<dyn Fn() + Send + Sync>;

/// Reads the hold on automatic updates. Asked every second, so it must be cheap.
pub type HoldSource = Arc<dyn Fn() -> Option<UpdateHold> + Send + Sync>;

/// Callback that backs up the user's data before the installer of the given version starts. Runs
/// off the UI thread and may block for a moment.
pub type BeforeInstallCallback = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;

/// Starts a verified installer; replaced in tests.
type InstallerLauncher = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

/// Configuration for [`start_updater_with_options`].
pub struct UpdaterOptions {
    pub current_version: String,
    pub dev_build: bool,
    /// Shared flag set to `true` while Settings is open so auto-install does not close it.
    pub pause_auto_install: Arc<AtomicBool>,
    pub on_status_change: Option<StatusCallback>,
    pub on_update_starting: Option<UpdateStartingCallback>,
    pub on_exit_for_update: Option<ExitCallback>,
    pub hold: HoldSource,
    /// `None` makes no backup, so nothing but the app itself touches the real data folder.
    pub before_install: Option<BeforeInstallCallback>,
}

impl Default for UpdaterOptions {
    fn default() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            dev_build: crate::autostart::is_dev_build(),
            pause_auto_install: Arc::new(AtomicBool::new(false)),
            on_status_change: None,
            on_update_starting: None,
            on_exit_for_update: None,
            hold: Arc::new(crate::safety::update_hold),
            before_install: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdaterCmd {
    RunCheck { manual: bool },
    PollAutoInstall,
    HoldChanged,
    Stop,
}

/// The installer to run, taken when the install was decided.
#[derive(Debug, Clone)]
struct InstallJob {
    version: String,
    installer: PathBuf,
}

struct UpdaterInner {
    machine: Mutex<Machine>,
    auto_install: Mutex<Option<AutoInstall>>,
    last_etag: Mutex<Option<String>>,
    api_backoff_until: Mutex<Option<Instant>>,
    pause_auto_install: Arc<AtomicBool>,
    installing: AtomicBool,
    /// Install was clicked while an automatic install was under way.
    clicked: AtomicBool,
    current_version: Version,
    dev_build: bool,
    cmd_tx: UnboundedSender<UpdaterCmd>,
    on_status_change: Option<StatusCallback>,
    on_update_starting: Option<UpdateStartingCallback>,
    on_exit_for_update: Option<ExitCallback>,
    hold: HoldSource,
    before_install: Option<BeforeInstallCallback>,
    launch_installer: InstallerLauncher,
}

fn launch_installer(installer: &Path) -> std::io::Result<()> {
    std::process::Command::new(installer)
        .args(INSTALLER_ARGS)
        .spawn()
        .map(drop)
}

impl UpdaterInner {
    fn lock_machine(&self) -> MutexGuard<'_, Machine> {
        self.machine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn status(&self) -> UpdateStatus {
        self.lock_machine().status().clone()
    }

    /// Persist a redacted updater snapshot for Copy Diagnostics without holding nested locks.
    fn record_diagnostics(&self) {
        let status = self.status();
        let status_block = status.report(format_local_ms);
        let auto_line = self.auto_install_report();
        let backoff_line = self
            .api_backoff_remaining(Instant::now())
            .map(|wait| {
                format!(
                    "\nAPI backoff: ~{} min remaining",
                    wait.as_secs().div_ceil(60).max(1)
                )
            })
            .unwrap_or_default();
        save_diag_report(format!("{status_block}\n{auto_line}{backoff_line}"));
    }

    /// Apply `change` to the state machine and notify `on_status_change` (outside the lock)
    /// whenever the serialized [`UpdateStatus`] changed.
    fn update<T>(&self, change: impl FnOnce(&mut Machine) -> T) -> T {
        let (result, changed) = {
            let mut machine = self.lock_machine();
            let before = machine.status().clone();
            let result = change(&mut machine);
            let after = machine.status().clone();
            let changed = (after != before).then_some(after);
            (result, changed)
        };
        if changed.is_some() {
            self.record_diagnostics();
        }
        if let (Some(status), Some(cb)) = (changed.as_ref(), self.on_status_change.as_ref()) {
            cb(status);
        }
        result
    }

    /// Record the auto-install watcher's latest decision, logging when it changes.
    fn decided(&self, decision: &AutoInstall) {
        let changed = {
            let mut last = self
                .auto_install
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if last.as_ref() != Some(decision) {
                log::info!("auto-install: {decision}");
                *last = Some(decision.clone());
                true
            } else {
                false
            }
        };
        if changed {
            self.record_diagnostics();
        }
    }

    fn auto_install_report(&self) -> String {
        let last = self
            .auto_install
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match &*last {
            Some(decision) => format!("Auto-install: {decision}"),
            None => "Auto-install: not decided yet".into(),
        }
    }

    fn api_backoff_remaining(&self, now: Instant) -> Option<Duration> {
        let mut slot = self
            .api_backoff_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match *slot {
            Some(until) if until > now => Some(until.duration_since(now)),
            Some(_) => {
                *slot = None;
                None
            }
            None => None,
        }
    }

    fn record_api_backoff(&self, wait: Duration, now: Instant) {
        let clamped = wait.clamp(MIN_RATE_LIMIT_BACKOFF, MAX_RATE_LIMIT_BACKOFF);
        let mut slot = self
            .api_backoff_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(now + clamped);
    }

    fn clear_api_backoff(&self) {
        *self
            .api_backoff_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    fn auto_install_decision(&self) -> AutoInstall {
        let ready = self.lock_machine().ready_version().map(str::to_string);
        let hold = (self.hold)();
        let paused = self.pause_auto_install.load(Ordering::Acquire);
        decide_auto_install(ready.as_deref(), hold.as_ref(), paused, self.dev_build)
    }

    fn poll_auto_install(&self) {
        let decision = self.auto_install_decision();
        self.decided(&decision);
        if matches!(decision, AutoInstall::Install { .. }) {
            // Only a click from here on is about this install, not one that a restart blocked.
            self.clicked.store(false, Ordering::SeqCst);
            if let Ok(Some(job)) = self.claim_install() {
                // On success the app exits; a failure is already recorded on the state machine.
                let _ = self.run_install(&job, true);
            }
        }
    }

    /// Take the ready update for installing. `Ok(None)` when an install is already under way.
    fn claim_install(&self) -> Result<Option<InstallJob>, String> {
        let job = {
            let machine = self.lock_machine();
            match (machine.ready_version(), machine.installer()) {
                (Some(version), Some(installer)) => InstallJob {
                    version: version.to_string(),
                    installer: installer.to_path_buf(),
                },
                _ => return Err("no update is ready to install".into()),
            }
        };
        Ok(self.block_installs().then_some(job))
    }

    /// False when an install is already under way.
    fn block_installs(&self) -> bool {
        self.installing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    fn unblock_installs(&self) {
        self.installing.store(false, Ordering::SeqCst);
    }

    /// Back up, start the installer and exit. Blocks for the backup, so never on the UI thread.
    /// Takes no lock while the backup runs.
    fn run_install(&self, job: &InstallJob, automatic: bool) -> Result<(), String> {
        if let Some(back_up) = &self.before_install {
            if let Err(e) = back_up(&job.version) {
                log::warn!(
                    "backup before updating to {} failed, updating anyway: {e}",
                    job.version
                );
            }
        }
        // Settings may have been opened, or updates paused, while the backup ran.
        if automatic && !matches!(self.auto_install_decision(), AutoInstall::Install { .. }) {
            self.unblock_installs();
            // Unless Install was clicked there in the meantime. That click either finds the install
            // free again and does it itself, or is seen here.
            if !(self.clicked.swap(false, Ordering::SeqCst) && self.block_installs()) {
                return Ok(());
            }
        }
        let installer = &job.installer;
        if let Err(e) = (self.launch_installer)(installer) {
            self.unblock_installs();
            log::warn!("could not start {}: {e}", installer.display());
            let message = format!("Could not start the installer: {e}");
            self.update(|m| m.install_failed(message.clone()));
            return Err(message);
        }
        log::info!("started {}, exiting for the update", installer.display());
        if let Some(exit_cb) = &self.on_exit_for_update {
            exit_cb();
        } else {
            std::process::exit(0);
        }
        Ok(())
    }

    /// Updates were paused or switched back on: refresh what the diagnostics and Settings say.
    fn show_hold_change(&self) {
        self.record_diagnostics();
        if let Some(cb) = &self.on_status_change {
            cb(&self.status());
        }
    }

    /// Whether a background check may start now. Never while updates are on hold.
    fn begin_background_check(&self) -> bool {
        if self.dev_build {
            return false;
        }
        if (self.hold)().is_some() {
            log::debug!("background update check skipped: updates are paused");
            return false;
        }
        let begun = self.update(|m| m.begin(Trigger::Background));
        if !begun {
            log::info!("update check already in progress");
        }
        begun
    }

    fn etag_for_check(&self, manual: bool) -> Option<String> {
        if manual || self.lock_machine().ready_version().is_some() {
            return None;
        }
        self.last_etag
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn ready_cache_for_check(&self, manual: bool) -> Option<(Version, PathBuf)> {
        if manual {
            return None;
        }
        let m = self.lock_machine();
        let version = m.ready_version()?.parse::<Version>().ok()?;
        let path = m.installer()?.to_path_buf();
        path.is_file().then_some((version, path))
    }

    fn apply_check_reply(&self, reply: Result<CheckReply, UpdateError>) -> bool {
        let mut ready = false;
        let outcome = match reply {
            Ok(CheckReply::Ready { version, installer }) => {
                // Never cache the ETag of a newer release while still running an older version:
                // otherwise a subsequent 304 Not Modified would look "up to date" and wipe Ready.
                *self
                    .last_etag
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                log::info!("update {version} downloaded to {}", installer.display());
                ready = true;
                Outcome::Ready {
                    version: version.to_string(),
                    installer,
                }
            }
            Ok(CheckReply::AlreadyReady { version, installer }) => {
                log::debug!(
                    "update check: {version} is already verified and ready at {}",
                    installer.display()
                );
                ready = true;
                Outcome::Ready {
                    version: version.to_string(),
                    installer,
                }
            }
            Ok(CheckReply::UpToDate { etag }) => {
                if let Some(tag) = etag {
                    *self
                        .last_etag
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(tag);
                }
                log::info!(
                    "update check: {} is the latest version",
                    self.current_version
                );
                Outcome::UpToDate
            }
            Ok(CheckReply::NotModified) => {
                // If an installer is already Ready on disk, preserve it rather than wiping to Idle.
                let existing = {
                    let m = self.lock_machine();
                    match (m.ready_version(), m.installer()) {
                        (Some(v), Some(p)) => Some((v.to_string(), p.to_path_buf())),
                        _ => None,
                    }
                };
                if let Some((version, installer)) = existing {
                    ready = true;
                    Outcome::Ready { version, installer }
                } else {
                    log::debug!(
                        "update check: 304 Not Modified ({} is up to date)",
                        self.current_version
                    );
                    Outcome::UpToDate
                }
            }
            Err(e) => {
                log::warn!("update check failed: {e}");
                Outcome::Failed(e.to_string())
            }
        };
        self.update(|m| m.finish(outcome, now_ms()));
        ready
    }
}

/// Cloneable handle to the running background updater.
#[derive(Clone)]
pub struct UpdaterHandle {
    inner: Arc<UpdaterInner>,
}

impl fmt::Debug for UpdaterHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdaterHandle")
            .field("current_version", &self.inner.current_version)
            .field("dev_build", &self.inner.dev_build)
            .field(
                "pause_auto_install",
                &self.inner.pause_auto_install.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl UpdaterHandle {
    /// Trigger an immediate manual update check.
    ///
    /// Transitions to [`Phase::Checking`] (unless an update is already [`Phase::Ready`]) before
    /// returning so UI callers can render immediate feedback without waiting for a callback.
    pub fn check_now(&self) -> UpdateStatus {
        log::info!("manual update check requested");
        if self.inner.update(|m| m.begin(Trigger::Manual)) {
            if self
                .inner
                .cmd_tx
                .send(UpdaterCmd::RunCheck { manual: true })
                .is_err()
            {
                log::warn!("updater background thread is not running");
                self.inner.update(|m| {
                    m.finish(
                        Outcome::Failed("updater background task is not running".into()),
                        now_ms(),
                    )
                });
            }
        } else {
            log::info!("update check already in progress: it now reports as this manual check");
        }
        self.inner.status()
    }

    /// Version string of a downloaded, verified update waiting to install, if any.
    pub fn ready_version(&self) -> Option<String> {
        self.inner
            .lock_machine()
            .ready_version()
            .map(str::to_string)
    }

    /// Install the downloaded update because the user clicked Install, also while updates are on
    /// hold. Returns at once: the backup, the installer start and the exit happen on another
    /// thread. `Err` when no update is ready. An installer that does not start is looked at again
    /// with a manual check, which downloads it anew if the file is gone or damaged.
    pub fn install_now(&self) -> Result<(), String> {
        let mut job = self.inner.claim_install()?;
        if job.is_none() {
            // An automatic install can still back out, so it has to know. It may just have done so.
            self.inner.clicked.store(true, Ordering::SeqCst);
            job = self.inner.claim_install()?;
        }
        let Some(job) = job else {
            return Ok(());
        };
        log::info!("installing {} on request", job.version);
        let handle = self.clone();
        let install = move || {
            if let Err(e) = handle.inner.run_install(&job, false) {
                log::warn!("install on request failed: {e}");
                let _ = handle.check_now();
            }
        };
        let started = std::thread::Builder::new()
            .name("usagedeck-install".into())
            .spawn(install);
        if let Err(e) = started {
            self.inner.unblock_installs();
            return Err(format!("could not start a thread: {e}"));
        }
        Ok(())
    }

    /// Keep any installer from starting, because this process is about to restart itself. False
    /// when an install is already under way.
    pub fn block_installs(&self) -> bool {
        self.inner.block_installs()
    }

    /// Undo [`Self::block_installs`].
    pub fn unblock_installs(&self) {
        self.inner.unblock_installs();
    }

    /// The hold changed. Once it is lifted, this checks for updates right away.
    pub fn hold_changed(&self) {
        let _ = self.inner.cmd_tx.send(UpdaterCmd::HoldChanged);
    }

    /// Pause or resume automatic installation (set `true` while Settings is open).
    /// When unpausing (`true` → `false`), wakes the auto-installer immediately so any
    /// waiting update installs without delay.
    pub fn set_pause_auto_install(&self, paused: bool) {
        let prev = self.inner.pause_auto_install.swap(paused, Ordering::AcqRel);
        if prev && !paused {
            let _ = self.inner.cmd_tx.send(UpdaterCmd::PollAutoInstall);
        }
    }

    /// Stop the background updater thread cleanly.
    pub fn stop(&self) {
        let _ = self.inner.cmd_tx.send(UpdaterCmd::Stop);
    }
}

/// Start the background updater with custom options (pause flag, callbacks, or explicit version).
pub fn start_updater_with_options(options: UpdaterOptions) -> UpdaterHandle {
    let parsed_version = parse_current_version(&options.current_version).unwrap_or_else(|| {
        log::warn!(
            "could not parse current version {:?}, falling back to package version",
            options.current_version
        );
        package_version()
    });
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<UpdaterCmd>();
    let inner = Arc::new(UpdaterInner {
        machine: Mutex::new(Machine::new(options.current_version)),
        auto_install: Mutex::new(None),
        last_etag: Mutex::new(None),
        api_backoff_until: Mutex::new(None),
        pause_auto_install: options.pause_auto_install,
        installing: AtomicBool::new(false),
        clicked: AtomicBool::new(false),
        current_version: parsed_version,
        dev_build: options.dev_build,
        cmd_tx,
        on_status_change: options.on_status_change,
        on_update_starting: options.on_update_starting,
        on_exit_for_update: options.on_exit_for_update,
        hold: options.hold,
        before_install: options.before_install,
        launch_installer: Arc::new(launch_installer),
    });
    inner.record_diagnostics();

    let thread_inner = Arc::clone(&inner);
    let _ = std::thread::Builder::new()
        .name("usagedeck-updater".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("failed to build updater tokio runtime: {e}");
                    return;
                }
            };
            rt.block_on(async move {
                let bg_task = if thread_inner.dev_build {
                    log::info!("background update checks off (dev build)");
                    None
                } else {
                    let bg_inner = Arc::clone(&thread_inner);
                    Some(tokio::spawn(async move {
                        tokio::time::sleep(FIRST_CHECK).await;
                        loop {
                            if bg_inner.begin_background_check() {
                                run_check(&bg_inner, false).await;
                            }
                            tokio::time::sleep(CHECK_INTERVAL).await;
                        }
                    }))
                };

                let auto_inner = Arc::clone(&thread_inner);
                let auto_task = tokio::spawn(async move {
                    loop {
                        auto_inner.poll_auto_install();
                        tokio::time::sleep(AUTO_INSTALL_POLL).await;
                    }
                });

                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        UpdaterCmd::RunCheck { manual } => {
                            let check_inner = Arc::clone(&thread_inner);
                            tokio::spawn(async move {
                                run_check(&check_inner, manual).await;
                            });
                        }
                        UpdaterCmd::PollAutoInstall => {
                            thread_inner.poll_auto_install();
                        }
                        UpdaterCmd::HoldChanged => {
                            thread_inner.show_hold_change();
                            thread_inner.poll_auto_install();
                            if thread_inner.begin_background_check() {
                                let check_inner = Arc::clone(&thread_inner);
                                tokio::spawn(async move {
                                    run_check(&check_inner, false).await;
                                });
                            }
                        }
                        UpdaterCmd::Stop => break,
                    }
                }

                if let Some(task) = bg_task {
                    task.abort();
                }
                auto_task.abort();
            });
        });

    UpdaterHandle { inner }
}

/// Parse the running app's version (`"2.0.0"`, `"v2.0.0"`, or `"2.0.0-alpha.1"`) into a
/// numeric [`Version`] by stripping any leading `v` and any `-prerelease` / `+build` suffix.
pub fn parse_current_version(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    let bare = trimmed.strip_prefix('v').unwrap_or(trimmed);
    let core = bare.split(['-', '+']).next()?;
    core.parse::<Version>().ok()
}

fn package_version() -> Version {
    Version {
        major: env!("CARGO_PKG_VERSION_MAJOR").parse().unwrap_or(0),
        minor: env!("CARGO_PKG_VERSION_MINOR").parse().unwrap_or(0),
        patch: env!("CARGO_PKG_VERSION_PATCH").parse().unwrap_or(0),
    }
}

/// Destination path in `%TEMP%` for a verified release installer.
pub fn installer_path_for(version: Version) -> PathBuf {
    installer_path_in(&std::env::temp_dir(), version)
}

/// Destination path in `dir` for a verified release installer.
pub fn installer_path_in(dir: &Path, version: Version) -> PathBuf {
    dir.join(format!("UsageDeck-{version}-setup.exe"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn format_local_ms(ms: u64) -> String {
    match Local.timestamp_millis_opt(ms as i64).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S %:z").to_string(),
        None => format!("{ms}ms"),
    }
}

/// Inspect a non-success response from `api.github.com` and, if it indicates primary or secondary
/// rate limiting (`429`, or `403` with `x-ratelimit-remaining: 0` or `retry-after`), return how
/// long background checks should wait before calling the API again.
fn detect_rate_limit_backoff(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    now_secs: u64,
) -> Option<Duration> {
    let retry_after_secs = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());

    let remaining_zero = headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim() == "0");

    let is_rate_limited = status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (status == reqwest::StatusCode::FORBIDDEN
            && (remaining_zero || retry_after_secs.is_some()));

    if !is_rate_limited {
        return None;
    }

    let raw_secs = if let Some(secs) = retry_after_secs {
        secs
    } else if let Some(reset_epoch) = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
    {
        // Add a small buffer past GitHub's reset second so the next request lands cleanly.
        reset_epoch.saturating_sub(now_secs).saturating_add(5)
    } else {
        DEFAULT_RATE_LIMIT_BACKOFF.as_secs()
    };

    let clamped = raw_secs.clamp(
        MIN_RATE_LIMIT_BACKOFF.as_secs(),
        MAX_RATE_LIMIT_BACKOFF.as_secs(),
    );
    Some(Duration::from_secs(clamped))
}

fn format_rate_limit_message(wait: Duration) -> String {
    let mins = wait.as_secs().div_ceil(60).max(1);
    format!("GitHub API rate limit reached (resets in ~{mins} min)")
}

enum CheckReply {
    NotModified,
    UpToDate {
        etag: Option<String>,
    },
    AlreadyReady {
        version: Version,
        installer: PathBuf,
    },
    Ready {
        version: Version,
        installer: PathBuf,
    },
}

/// Zero-API-quota stage-1 probe: `HEAD https://github.com/zbr79/UsageDeck/releases/latest`
/// without following redirects. Returns the published latest [`Version`] from the `Location`
/// header if available, or `None` to fall back to `api.github.com`.
async fn probe_latest_version_web() -> Option<Version> {
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .timeout(API_TIMEOUT)
        .build()
        .ok()?;
    let resp = client.head(LATEST_RELEASE_WEB_URL).send().await.ok()?;
    if !resp.status().is_redirection() {
        log::debug!(
            "web latest-release probe returned {} instead of redirect",
            resp.status()
        );
        return None;
    }
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())?;
    let parsed = parse_release_tag_from_location(location);
    if parsed.is_none() {
        log::debug!("web latest-release redirect had non-release location: {location}");
    }
    parsed
}

async fn run_check(inner: &UpdaterInner, manual: bool) {
    let current = inner.current_version;
    let cached_etag = inner.etag_for_check(manual);
    let ready_cache = inner.ready_cache_for_check(manual);
    // Background checks honor API rate-limit backoff; manual checks are allowed to retry right
    // away in case the user switched networks/VPNs.
    let api_backoff = if manual {
        None
    } else {
        inner.api_backoff_remaining(Instant::now())
    };
    let mut on_release = |version: Version| inner.update(|m| m.saw_release(version.to_string()));
    let on_download = |version: Version| {
        let ver = version.to_string();
        if let Some(cb) = &inner.on_update_starting {
            cb(&ver);
        }
        inner.update(|m| m.downloading(ver));
    };
    let on_rate_limited = |wait: Duration| {
        inner.record_api_backoff(wait, Instant::now());
        inner.record_diagnostics();
    };
    let on_api_ok = || inner.clear_api_backoff();

    let reply = check_latest(
        current,
        cached_etag.as_deref(),
        ready_cache,
        api_backoff,
        &mut on_release,
        on_download,
        on_rate_limited,
        on_api_ok,
    )
    .await;
    let ready = inner.apply_check_reply(reply);
    if ready {
        inner.poll_auto_install();
    }
}

#[allow(clippy::too_many_arguments)]
async fn check_latest(
    current: Version,
    cached_etag: Option<&str>,
    ready_cache: Option<(Version, PathBuf)>,
    api_backoff: Option<Duration>,
    on_release: &mut impl FnMut(Version),
    on_download: impl FnOnce(Version),
    on_rate_limited: impl FnOnce(Duration),
    on_api_ok: impl FnOnce(),
) -> Result<CheckReply, UpdateError> {
    // Stage 1: zero-API-quota HEAD redirect probe on github.com.
    let web_version = probe_latest_version_web().await;
    if let Some(latest) = web_version {
        on_release(latest);
        if !is_newer(current, latest) {
            return Ok(CheckReply::UpToDate { etag: None });
        }
        if let Some((ready_ver, installer)) = ready_cache {
            if ready_ver == latest && installer.is_file() {
                return Ok(CheckReply::AlreadyReady {
                    version: ready_ver,
                    installer,
                });
            }
        }
        log::info!(
            "update check (web): newer release v{latest} detected (running v{current}); fetching verified metadata"
        );
    }

    // Stage 2: hit api.github.com only when a newer release exists (or web probe was unavailable).
    if let Some(wait) = api_backoff {
        log::debug!(
            "skipping GitHub API update check while rate-limit backoff active (~{}s remaining)",
            wait.as_secs()
        );
        return Err(UpdateError::RateLimited(format_rate_limit_message(wait)));
    }

    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
        .timeout(DOWNLOAD_TIMEOUT)
        .build()?;
    let mut req = client
        .get(LATEST_RELEASE_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        // Dedicated timeout for the metadata call; the client's 10 min limit is for the download.
        .timeout(API_TIMEOUT);
    // Only send If-None-Match when falling back without a web-probe version; if Stage 1 already
    // proved a newer release exists, always fetch the full JSON with its SHA-256 digest.
    if web_version.is_none() {
        if let Some(etag) = cached_etag {
            req = req.header(reqwest::header::IF_NONE_MATCH, etag);
        }
    }
    let resp = req.send().await?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        on_api_ok();
        return Ok(CheckReply::NotModified);
    }
    if let Some(wait) = detect_rate_limit_backoff(resp.status(), resp.headers(), now_unix_secs()) {
        on_rate_limited(wait);
        return Err(UpdateError::RateLimited(format_rate_limit_message(wait)));
    }
    let resp = resp.error_for_status()?;
    on_api_ok();
    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = resp.text().await?;
    let release = parse_release(&body)?;
    on_release(release.version);
    if !is_newer(current, release.version) {
        return Ok(CheckReply::UpToDate { etag });
    }
    let path = installer_path_for(release.version);
    // Reuse an already-downloaded installer only if it still passes size + SHA-256 verification.
    let cached = has_verified_cache(&path, &release);
    if !cached {
        on_download(release.version);
        download(&client, &release, &path).await?;
    }
    Ok(CheckReply::Ready {
        version: release.version,
        installer: path,
    })
}

fn has_verified_cache(path: &Path, release: &Release) -> bool {
    std::fs::read(path).is_ok_and(|bytes| verify(&bytes, release).is_ok())
}

async fn download(
    client: &reqwest::Client,
    release: &Release,
    path: &Path,
) -> Result<(), UpdateError> {
    let bytes = client
        .get(&release.asset_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    write_verified_installer(&bytes, release, path)
}

/// Verify `bytes` against `release` (exact size + SHA-256) and write atomically via `.part`.
fn write_verified_installer(
    bytes: &[u8],
    release: &Release,
    path: &Path,
) -> Result<(), UpdateError> {
    verify(bytes, release)?;
    let partial = path.with_extension("part");
    if let Err(e) = std::fs::write(&partial, bytes) {
        let _ = std::fs::remove_file(&partial);
        return Err(UpdateError::Io(e));
    }
    if let Err(e) = std::fs::rename(&partial, path) {
        let _ = std::fs::remove_file(&partial);
        return Err(UpdateError::Io(e));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
    use reqwest::StatusCode;
    use sha2::{Digest, Sha256};

    fn v(major: u64, minor: u64, patch: u64) -> Version {
        Version {
            major,
            minor,
            patch,
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "usagedeck-updater-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_inner(
        dev_build: bool,
        pause_auto_install: Arc<AtomicBool>,
        on_status_change: Option<StatusCallback>,
    ) -> (UpdaterInner, mpsc::UnboundedReceiver<UpdaterCmd>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let inner = UpdaterInner {
            machine: Mutex::new(Machine::new("2.0.0".into())),
            auto_install: Mutex::new(None),
            last_etag: Mutex::new(None),
            api_backoff_until: Mutex::new(None),
            pause_auto_install,
            installing: AtomicBool::new(false),
            clicked: AtomicBool::new(false),
            current_version: v(2, 0, 0),
            dev_build,
            cmd_tx,
            on_status_change,
            on_update_starting: None,
            on_exit_for_update: Some(Arc::new(|| {})),
            hold: Arc::new(|| None),
            before_install: None,
            launch_installer: Arc::new(|_| Err(std::io::Error::other("no installer in tests"))),
        };
        (inner, cmd_rx)
    }

    type Events = Arc<Mutex<Vec<String>>>;
    type Hold = Arc<Mutex<Option<UpdateHold>>>;

    /// An installed (not a dev) build with 3.0.0 downloaded, a hold the test can change, and a
    /// record of what an install does, in order.
    fn ready_inner(
        backup: Result<(), String>,
        launch_works: bool,
    ) -> (
        UpdaterInner,
        mpsc::UnboundedReceiver<UpdaterCmd>,
        Hold,
        Events,
    ) {
        let (mut inner, rx) = test_inner(false, Arc::new(AtomicBool::new(false)), None);
        let events: Events = Arc::default();
        let hold: Hold = Arc::default();
        let source = Arc::clone(&hold);
        inner.hold = Arc::new(move || source.lock().unwrap().clone());
        let log = Arc::clone(&events);
        inner.before_install = Some(Arc::new(move |version| {
            log.lock().unwrap().push(format!("backup for {version}"));
            backup.clone()
        }));
        let log = Arc::clone(&events);
        inner.launch_installer = Arc::new(move |path| {
            log.lock()
                .unwrap()
                .push(format!("start {}", path.display()));
            if launch_works {
                Ok(())
            } else {
                Err(std::io::Error::other("blocked"))
            }
        });
        let log = Arc::clone(&events);
        inner.on_exit_for_update = Some(Arc::new(move || {
            log.lock().unwrap().push("exit".into());
        }));
        assert!(inner.update(|m| m.begin(Trigger::Background)));
        inner.update(|m| {
            m.finish(
                Outcome::Ready {
                    version: "3.0.0".into(),
                    installer: PathBuf::from("setup.exe"),
                },
                500,
            )
        });
        (inner, rx, hold, events)
    }

    fn held(went_back_from: Option<&str>) -> Option<UpdateHold> {
        Some(UpdateHold {
            went_back_from: went_back_from.map(str::to_string),
        })
    }

    /// Wait for the install thread to have done `count` things.
    fn wait_for(events: &Events, count: usize) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let seen = events.lock().unwrap().clone();
            if seen.len() >= count || Instant::now() > deadline {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn an_update_backs_up_first_and_goes_ahead_when_that_fails() {
        for backup in [Ok(()), Err("disk full".to_string())] {
            let (inner, _rx, _hold, events) = ready_inner(backup, true);
            inner.poll_auto_install();
            assert_eq!(
                *events.lock().unwrap(),
                ["backup for 3.0.0", "start setup.exe", "exit"]
            );
            // The installer is on its way: another look must not start a second one.
            inner.poll_auto_install();
            assert_eq!(events.lock().unwrap().len(), 3);
        }
    }

    #[test]
    fn a_failed_installer_start_is_reported_and_can_be_retried() {
        let (inner, _rx, _hold, events) = ready_inner(Ok(()), false);
        inner.poll_auto_install();
        assert_eq!(
            *events.lock().unwrap(),
            ["backup for 3.0.0", "start setup.exe"]
        );
        assert!(matches!(inner.status().phase, Phase::Failed { .. }));
        assert!(inner.block_installs(), "free again for the next try");
    }

    #[test]
    fn a_hold_stops_background_checks_and_installs_until_it_is_lifted() {
        for from in [None, Some("3.0.0")] {
            let (inner, _rx, hold, events) = ready_inner(Ok(()), true);
            *hold.lock().unwrap() = held(from);
            assert!(!inner.begin_background_check());
            inner.poll_auto_install();
            assert!(events.lock().unwrap().is_empty());
            assert!(matches!(inner.status().phase, Phase::Ready { .. }));
            assert!(inner
                .auto_install_report()
                .starts_with("Auto-install: paused"));

            *hold.lock().unwrap() = None;
            assert!(inner.begin_background_check());
            inner.poll_auto_install();
            assert_eq!(events.lock().unwrap().len(), 3);
        }
    }

    #[test]
    fn dev_builds_never_check_in_the_background() {
        let (inner, _rx) = test_inner(true, Arc::new(AtomicBool::new(false)), None);
        assert!(!inner.begin_background_check());
    }

    #[test]
    fn a_manual_check_while_held_downloads_but_leaves_installing_to_a_click() {
        let (inner, _rx, hold, events) = ready_inner(Ok(()), true);
        *hold.lock().unwrap() = held(Some("3.0.0"));
        assert!(inner.update(|m| m.begin(Trigger::Manual)));
        assert!(inner.apply_check_reply(Ok(CheckReply::Ready {
            version: v(3, 0, 0),
            installer: PathBuf::from("setup.exe"),
        })));
        inner.poll_auto_install();
        assert!(events.lock().unwrap().is_empty());

        let handle = UpdaterHandle {
            inner: Arc::new(inner),
        };
        handle.install_now().unwrap();
        assert_eq!(
            wait_for(&events, 3),
            ["backup for 3.0.0", "start setup.exe", "exit"]
        );
    }

    #[test]
    fn an_automatic_install_stops_when_updates_are_paused_during_the_backup() {
        let (mut inner, _rx, hold, events) = ready_inner(Ok(()), true);
        inner.before_install = Some(Arc::new(move |_| {
            *hold.lock().unwrap() = held(None);
            Ok(())
        }));
        inner.poll_auto_install();
        assert!(events.lock().unwrap().is_empty());
        assert!(matches!(inner.status().phase, Phase::Ready { .. }));
        assert!(inner.block_installs(), "a later click can still install");
    }

    /// A [`ready_inner`] whose user does `action` while the backup of the first install runs.
    fn ready_with_user(
        action: impl Fn(&UpdaterHandle) + Send + Sync + 'static,
    ) -> (UpdaterHandle, mpsc::UnboundedReceiver<UpdaterCmd>, Events) {
        let (mut inner, rx, _hold, events) = ready_inner(Ok(()), true);
        let user: Arc<Mutex<Option<UpdaterHandle>>> = Arc::default();
        let slot = Arc::clone(&user);
        inner.before_install = Some(Arc::new(move |_| {
            if let Some(handle) = slot.lock().unwrap().take() {
                action(&handle);
            }
            Ok(())
        }));
        let handle = UpdaterHandle {
            inner: Arc::new(inner),
        };
        *user.lock().unwrap() = Some(handle.clone());
        (handle, rx, events)
    }

    #[test]
    fn a_click_during_an_automatic_install_that_backs_out_still_installs() {
        let (handle, _rx, events) = ready_with_user(|handle| {
            handle.set_pause_auto_install(true);
            handle.install_now().unwrap();
        });
        handle.inner.poll_auto_install();
        assert_eq!(wait_for(&events, 2), ["start setup.exe", "exit"]);
        assert!(!handle.block_installs(), "one installer, not two");
    }

    #[test]
    fn a_click_that_a_restart_blocked_is_not_remembered() {
        let (handle, _rx, events) = ready_with_user(|handle| handle.set_pause_auto_install(true));
        // The restart did not work out, so the app runs on.
        assert!(handle.block_installs());
        handle.install_now().unwrap();
        handle.unblock_installs();

        handle.inner.poll_auto_install();
        assert!(events.lock().unwrap().is_empty(), "Settings is open");
        assert!(matches!(handle.inner.status().phase, Phase::Ready { .. }));
        handle.install_now().unwrap();
        assert_eq!(wait_for(&events, 2), ["start setup.exe", "exit"]);
    }

    #[test]
    fn a_click_whose_installer_does_not_start_checks_again() {
        let (inner, mut rx, _hold, events) = ready_inner(Ok(()), false);
        let handle = UpdaterHandle {
            inner: Arc::new(inner),
        };
        handle.install_now().unwrap();
        assert_eq!(wait_for(&events, 2).len(), 2);
        assert_eq!(
            rx.blocking_recv(),
            Some(UpdaterCmd::RunCheck { manual: true })
        );
    }

    #[test]
    fn nothing_installs_while_a_restart_is_being_prepared() {
        let (inner, _rx, _hold, events) = ready_inner(Ok(()), true);
        let handle = UpdaterHandle {
            inner: Arc::new(inner),
        };
        assert!(handle.block_installs());
        assert!(!handle.block_installs());
        handle.inner.poll_auto_install();
        handle.install_now().unwrap();
        assert!(events.lock().unwrap().is_empty());
        handle.unblock_installs();
        handle.inner.poll_auto_install();
        assert_eq!(events.lock().unwrap().len(), 3);
    }

    #[test]
    fn lifting_the_hold_wakes_the_running_updater() {
        let (inner, mut rx, _hold, _events) = ready_inner(Ok(()), true);
        let handle = UpdaterHandle {
            inner: Arc::new(inner),
        };
        handle.hold_changed();
        assert_eq!(rx.try_recv().ok(), Some(UpdaterCmd::HoldChanged));
    }

    #[test]
    fn parses_release_and_prerelease_current_versions() {
        assert_eq!(parse_current_version("2.0.0"), Some(v(2, 0, 0)));
        assert_eq!(parse_current_version("v1.5.15"), Some(v(1, 5, 15)));
        assert_eq!(parse_current_version("2.0.0-alpha.1"), Some(v(2, 0, 0)));
        assert_eq!(parse_current_version("v2.1.3+build.9"), Some(v(2, 1, 3)));
        assert_eq!(parse_current_version("not-a-version"), None);
        assert_eq!(parse_current_version("1.2"), None);
    }

    #[test]
    fn installer_path_uses_versioned_setup_name() {
        let p = installer_path_in(Path::new("/tmp"), v(2, 1, 0));
        assert_eq!(p, PathBuf::from("/tmp/UsageDeck-2.1.0-setup.exe"));
    }

    #[test]
    fn write_verified_installer_validates_digest_and_populates_cache() {
        let dir = temp_dir("verify");
        let bytes = b"fake-installer-payload-bytes";
        let release = Release {
            version: v(2, 1, 0),
            asset_url: "https://example.invalid/UsageDeck-Setup.exe".into(),
            size: bytes.len() as u64,
            sha256: Sha256::digest(bytes).into(),
        };
        let path = installer_path_in(&dir, release.version);

        // Corrupted payload must fail and leave no file behind.
        assert!(
            write_verified_installer(b"corrupted-installer-payload!", &release, &path).is_err()
        );
        assert!(!path.exists());
        assert!(!has_verified_cache(&path, &release));

        // Valid payload writes atomically and passes subsequent cache verification.
        write_verified_installer(bytes, &release, &path).unwrap();
        assert!(path.is_file());
        assert!(!path.with_extension("part").exists());
        assert!(has_verified_cache(&path, &release));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_callback_fires_only_on_actual_change_and_allows_reentrant_reads() {
        let events: Arc<Mutex<Vec<Phase>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let pause = Arc::new(AtomicBool::new(false));
        let (inner, _rx) = test_inner(
            true,
            pause,
            Some(Arc::new(move |status| {
                events_cb.lock().unwrap().push(status.phase.clone());
            })),
        );

        assert!(inner.update(|m| m.begin(Trigger::Background)));
        // Background begin stays Idle -> no callback fired.
        assert!(events.lock().unwrap().is_empty());

        // Manual begin while background check is running upgrades phase to Checking.
        assert!(!inner.update(|m| m.begin(Trigger::Manual)));
        assert_eq!(*events.lock().unwrap(), vec![Phase::Checking]);

        inner.update(|m| m.finish(Outcome::UpToDate, 100));
        assert_eq!(
            *events.lock().unwrap(),
            vec![Phase::Checking, Phase::UpToDate]
        );
    }

    #[test]
    fn pause_auto_install_blocks_auto_install_and_records_decision() {
        let pause = Arc::new(AtomicBool::new(true));
        let (inner, _rx) = test_inner(false, Arc::clone(&pause), None);
        assert!(inner.update(|m| m.begin(Trigger::Background)));
        inner.update(|m| {
            m.finish(
                Outcome::Ready {
                    version: "2.1.0".into(),
                    installer: PathBuf::from("nonexistent-installer.exe"),
                },
                500,
            )
        });

        inner.poll_auto_install();
        assert_eq!(
            inner.auto_install_report(),
            "Auto-install: waiting for the settings window to close to install 2.1.0"
        );
        // Installer was NOT invoked while paused; phase remains Ready.
        assert!(matches!(inner.status().phase, Phase::Ready { .. }));
    }

    #[test]
    fn dev_build_never_auto_installs() {
        let pause = Arc::new(AtomicBool::new(false));
        let (inner, _rx) = test_inner(true, pause, None);
        assert!(inner.update(|m| m.begin(Trigger::Manual)));
        inner.update(|m| {
            m.finish(
                Outcome::Ready {
                    version: "2.1.0".into(),
                    installer: PathBuf::from("nonexistent-installer.exe"),
                },
                500,
            )
        });

        inner.poll_auto_install();
        assert_eq!(
            inner.auto_install_report(),
            "Auto-install: never in a development build"
        );
        assert!(matches!(inner.status().phase, Phase::Ready { .. }));
    }

    #[test]
    fn install_now_fails_cleanly_when_nothing_is_ready() {
        let pause = Arc::new(AtomicBool::new(false));
        let (inner, _rx) = test_inner(false, pause, None);
        let handle = UpdaterHandle {
            inner: Arc::new(inner),
        };
        assert!(handle.install_now().is_err());
        assert!(handle.block_installs(), "nothing is left claimed");
    }

    #[test]
    fn ready_update_never_caches_etag_or_gets_wiped_by_304() {
        let pause = Arc::new(AtomicBool::new(true));
        let (inner, mut rx) = test_inner(false, Arc::clone(&pause), None);

        // First check sees current version -> caches ETag.
        assert!(inner.update(|m| m.begin(Trigger::Background)));
        assert!(!inner.apply_check_reply(Ok(CheckReply::UpToDate {
            etag: Some("W/\"etag-v200\"".into()),
        })));
        assert_eq!(
            inner.etag_for_check(false).as_deref(),
            Some("W/\"etag-v200\"")
        );
        // Manual check bypasses ETag.
        assert_eq!(inner.etag_for_check(true), None);

        // Next check discovers v2.1.0 -> Ready, clears ETag so subsequent checks never 304 to UpToDate.
        assert!(inner.update(|m| m.begin(Trigger::Background)));
        assert!(inner.apply_check_reply(Ok(CheckReply::Ready {
            version: v(2, 1, 0),
            installer: PathBuf::from("C:/Temp/UsageDeck-2.1.0-setup.exe"),
        })));
        assert_eq!(inner.etag_for_check(false), None);
        assert!(matches!(
            inner.status().phase,
            Phase::Ready { ref version, .. } if version == "2.1.0"
        ));

        // Even if a 304 NotModified arrives while Ready, Ready MUST be preserved.
        assert!(inner.update(|m| m.begin(Trigger::Background)));
        assert!(inner.apply_check_reply(Ok(CheckReply::NotModified)));
        assert!(matches!(
            inner.status().phase,
            Phase::Ready { ref version, .. } if version == "2.1.0"
        ));

        // AlreadyReady (from Stage 1 web probe while Settings is open) preserves Ready cleanly.
        assert!(inner.update(|m| m.begin(Trigger::Background)));
        assert!(inner.apply_check_reply(Ok(CheckReply::AlreadyReady {
            version: v(2, 1, 0),
            installer: PathBuf::from("C:/Temp/UsageDeck-2.1.0-setup.exe"),
        })));
        assert!(matches!(
            inner.status().phase,
            Phase::Ready { ref version, .. } if version == "2.1.0"
        ));

        // Unpausing auto-install immediately dispatches PollAutoInstall.
        let handle = UpdaterHandle {
            inner: Arc::new(inner),
        };
        handle.set_pause_auto_install(false);
        assert_eq!(rx.try_recv().ok(), Some(UpdaterCmd::PollAutoInstall));
    }

    #[test]
    fn detects_github_rate_limit_headers_and_clamps_backoff() {
        let now = 1_700_000_000u64;

        // Primary 403 rate limit with x-ratelimit-remaining: 0 and reset 20 min away.
        let mut h = HeaderMap::new();
        h.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        h.insert(
            "x-ratelimit-reset",
            HeaderValue::from_str(&(now + 1200).to_string()).unwrap(),
        );
        let wait = detect_rate_limit_backoff(StatusCode::FORBIDDEN, &h, now).unwrap();
        assert_eq!(wait, Duration::from_secs(1205));
        assert_eq!(
            format_rate_limit_message(wait),
            "GitHub API rate limit reached (resets in ~21 min)"
        );

        // Past reset (clock skew) clamps up to 60s minimum.
        let mut h_past = HeaderMap::new();
        h_past.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        h_past.insert(
            "x-ratelimit-reset",
            HeaderValue::from_str(&(now - 10).to_string()).unwrap(),
        );
        assert_eq!(
            detect_rate_limit_backoff(StatusCode::FORBIDDEN, &h_past, now),
            Some(MIN_RATE_LIMIT_BACKOFF)
        );

        // Absurdly distant reset clamps down to MAX_RATE_LIMIT_BACKOFF (65 min).
        let mut h_far = HeaderMap::new();
        h_far.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        h_far.insert(
            "x-ratelimit-reset",
            HeaderValue::from_str(&(now + 99_999).to_string()).unwrap(),
        );
        assert_eq!(
            detect_rate_limit_backoff(StatusCode::FORBIDDEN, &h_far, now),
            Some(MAX_RATE_LIMIT_BACKOFF)
        );

        // Secondary 429 rate limit with Retry-After.
        let mut h_429 = HeaderMap::new();
        h_429.insert(RETRY_AFTER, HeaderValue::from_static("180"));
        assert_eq!(
            detect_rate_limit_backoff(StatusCode::TOO_MANY_REQUESTS, &h_429, now),
            Some(Duration::from_secs(180))
        );

        // 429 with no headers uses default backoff.
        assert_eq!(
            detect_rate_limit_backoff(StatusCode::TOO_MANY_REQUESTS, &HeaderMap::new(), now),
            Some(DEFAULT_RATE_LIMIT_BACKOFF)
        );

        // Non-rate-limit 403 (remaining > 0, no Retry-After) and 404 return None.
        let mut h_other_403 = HeaderMap::new();
        h_other_403.insert("x-ratelimit-remaining", HeaderValue::from_static("45"));
        assert_eq!(
            detect_rate_limit_backoff(StatusCode::FORBIDDEN, &h_other_403, now),
            None
        );
        assert_eq!(
            detect_rate_limit_backoff(StatusCode::NOT_FOUND, &HeaderMap::new(), now),
            None
        );
    }

    #[test]
    fn api_backoff_tracks_remaining_time_and_clears_on_expiry_or_success() {
        let pause = Arc::new(AtomicBool::new(false));
        let (inner, _rx) = test_inner(false, pause, None);
        let t0 = Instant::now();

        assert_eq!(inner.api_backoff_remaining(t0), None);
        inner.record_api_backoff(Duration::from_secs(300), t0);
        assert_eq!(
            inner.api_backoff_remaining(t0 + Duration::from_secs(60)),
            Some(Duration::from_secs(240))
        );
        // After expiry, clears automatically.
        assert_eq!(
            inner.api_backoff_remaining(t0 + Duration::from_secs(301)),
            None
        );

        // Explicit clear (on API success) drops active backoff immediately.
        inner.record_api_backoff(Duration::from_secs(300), t0);
        inner.clear_api_backoff();
        assert_eq!(inner.api_backoff_remaining(t0), None);
    }
}
