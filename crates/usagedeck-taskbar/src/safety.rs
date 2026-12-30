//! Startup safety: backup before a new version touches the data, restore requests, and what
//! happens after going back to an older version. Also the actions behind Settings > Backups.
//!
//! The startup step runs after the single-instance lock is taken and before anything else opens
//! the data folder. It must never keep UsageDeck from starting or updating: a bug here would
//! leave every user on a version that can no longer replace itself. So a backup runs on its own
//! thread with a time limit, panics are caught, and every failure ends in a normal start.
//!
//! The decisions are in [`startup`], which only talks to a [`Host`]; the tests run it against a
//! recording fake and never touch real data.

use crate::updater::{parse_current_version, UpdaterHandle};
use chrono::{DateTime, Duration as Age, Local};
use std::fmt;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};
use usagedeck_core::backup::{
    self, Backup, BackupError, BackupRequest, RestoreReport, Trigger, LAST_VERSION_FILE,
};
use usagedeck_core::default_data_dir;
use usagedeck_core::store::{write_file_atomic, CredentialVault};
use usagedeck_core::updater::hold::{self, UpdateHold};
use usagedeck_core::updater::release::Version;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    MB_YESNO, MESSAGEBOX_STYLE,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A backup normally takes well under a second. Past this limit the app moves on without it.
const BACKUP_LIMIT: Duration = Duration::from_secs(60);

/// An update that keeps failing is tried again every few minutes. One backup per this many hours
/// is enough for that; more would push out the older ones. The new version makes its own on its
/// first start anyway.
const UPDATE_BACKUP_REUSE_HOURS: i64 = 24;

const BACKUP_FAILED: &str =
    "Your data could not be backed up. You can try again in Settings > General > Backups.";
const RESTORE_FAILED: &str = "UsageDeck could not put your data back. Nothing was changed: your \
     data is as it was before you tried.\n\nYou can try again in Settings > General > Backups.";
const RESTORE_UNFINISHED: &str =
    "UsageDeck could not finish putting your data back.\n\nIf something \
     looks wrong, open Settings > General > Backups and restore the newest backup.";
const NO_FOLDERS: &str = "Windows did not say where UsageDeck's data folder is";

// ---- Actions behind Settings > General ---------------------------------------------------------

/// "Back up now". Blocking (file copies); call it off the UI thread.
pub fn back_up_now() -> Result<Backup, BackupError> {
    let (dir, root) = folders()
        .ok_or_else(|| BackupError::Io(io::Error::new(io::ErrorKind::NotFound, NO_FOLDERS)))?;
    let data_version = read_last_version(&dir);
    let made = backup::create(
        &dir,
        &root,
        &CredentialVault,
        &BackupRequest {
            trigger: Trigger::Manual,
            data_version: data_version.as_deref(),
            app_version: VERSION,
            to_version: None,
        },
    );
    match &made {
        Ok(b) => log::info!("backup {} made on request ({} files)", b.id, b.files),
        Err(e) => log::warn!("backup on request failed: {}", describe(e)),
    }
    made
}

/// Ask for `id` to be restored, start a new UsageDeck that waits for this one to exit, and quit.
/// Call on the UI thread. On `Err` nothing was started and the app keeps running.
pub fn restore_and_restart(id: &str) -> Result<(), String> {
    let root = backup::default_backup_root().ok_or(NO_FOLDERS)?;
    // An installer started now would stop both this process and the one about to be started.
    let updater = updater();
    if updater.as_ref().is_some_and(|u| !u.block_installs()) {
        return Err("An update is being installed right now. Try again afterwards.".into());
    }
    let result = hand_over(
        || backup::request_restore(&root, id).map_err(|e| describe(&e)),
        start_successor,
        || {
            let _ = backup::take_restore_request(&root);
        },
        crate::window::post_quit_app,
    );
    match (&result, updater) {
        (Ok(()), _) => log::info!("restarting to restore backup {id}"),
        (Err(e), updater) => {
            log::warn!("could not restart to restore backup {id}: {e}");
            if let Some(u) = updater {
                u.unblock_installs();
            }
        }
    }
    result
}

/// The hold keeping this app on its version, or `None` when updates install by themselves.
/// Cheap: reads a value cached in this process, never the disk.
pub fn update_hold() -> Option<UpdateHold> {
    lock(&HOLD).clone()
}

/// The "Update automatically" switch. Saves the choice and applies it to the running updater.
pub fn set_automatic_updates(on: bool) -> Result<(), String> {
    let dir = default_data_dir().ok_or(NO_FOLDERS)?;
    let next = hold_after_switch(on, update_hold());
    save_hold(&dir, next.as_ref()).map_err(|e| format!("Could not save this setting: {e}"))?;
    log::info!(
        "automatic updates turned {} in Settings",
        if on { "on" } else { "off" }
    );
    *lock(&HOLD) = next;
    if let Some(updater) = updater() {
        updater.hold_changed();
    }
    Ok(())
}

// ---- Startup and update hooks ------------------------------------------------------------------

/// Give the actions above the running updater. Call once, right after starting it.
pub fn attach_updater(handle: UpdaterHandle) {
    *lock(&UPDATER) = Some(handle);
}

/// What the rest of the start needs to know about the safety step.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Startup {
    /// Something to tell the user once the taskbar strip is up.
    pub notice: Option<String>,
    /// This start follows going back to an older version, so it is not a finished update.
    pub went_back: bool,
    /// Whether `last-version.txt` may now name this version. Not in a demo, and not when the
    /// pause could not be saved or the file could not be read: the next start then has to look at
    /// the change again.
    pub record_version: bool,
}

/// The safety step of a start. The caller holds the [`InstanceLock`] and has not opened the data
/// folder yet. Always returns, so the app always starts.
pub fn run_startup(demo: bool) -> Startup {
    let Some(mut host) = RealHost::new() else {
        log::warn!("no backup at startup: {NO_FOLDERS}");
        *lock(&HOLD) = default_data_dir().and_then(|dir| hold::read(&dir));
        return Startup {
            record_version: !demo,
            ..Startup::default()
        };
    };
    catch_unwind(AssertUnwindSafe(|| startup(&mut host, VERSION, demo))).unwrap_or_else(|_| {
        log::error!("the startup safety step crashed; starting without it");
        Startup::default()
    })
}

/// The backup made right before an update's installer starts. Blocking, with a time limit.
pub fn back_up_before_update(to_version: &str) -> Result<(), String> {
    let (dir, root) = folders().ok_or(NO_FOLDERS)?;
    let to_version = to_version.to_string();
    with_time_limit(BACKUP_LIMIT, move |cancelled| {
        let existing = backup::list(&root);
        if let Some(b) = recent_update_backup(&existing, VERSION, &to_version, Local::now()) {
            log::info!("backup {} was already made for this update", b.id);
            return Ok(());
        }
        let data_version = read_last_version(&dir);
        let request = BackupRequest {
            trigger: Trigger::BeforeUpdate,
            data_version: data_version.as_deref(),
            app_version: VERSION,
            to_version: Some(&to_version),
        };
        backup::create_unless(cancelled, &dir, &root, &CredentialVault, &request)
            .map(|b| log::info!("backup {} made before updating to {to_version}", b.id))
            .map_err(|e| describe(&e))
    })?
}

/// `--restore-backup`. Holding the lock is what keeps a running UsageDeck away from the data.
pub fn restore_now(lock: &InstanceLock, id: &str) -> Result<RestoreReport, String> {
    if !lock.is_certain() {
        return Err("could not check whether UsageDeck is running".into());
    }
    let mut host = RealHost::new().ok_or(NO_FOLDERS)?;
    restore_outside_start(&mut host, id, VERSION)
}

// ---- Startup decision --------------------------------------------------------------------------

/// What the startup step reads and does.
trait Host {
    /// An error when it is recorded but cannot be read right now.
    fn last_version(&self) -> io::Result<Option<String>>;
    fn record_version(&mut self);
    fn hold(&self) -> Option<UpdateHold>;
    /// `None` clears it. False when it could not be saved.
    fn set_hold(&mut self, hold: Option<&UpdateHold>) -> bool;
    fn take_restore_request(&mut self) -> Option<String>;
    fn backups(&self) -> Vec<Backup>;
    fn needs_backup(&self, backups: &[Backup], data_version: Option<&str>) -> bool;
    fn back_up(
        &mut self,
        data_version: Option<&str>,
        to_version: Option<&str>,
    ) -> Result<Backup, String>;
    fn best_for_downgrade(&self, backups: &[Backup], current: Version) -> Option<Backup>;
    fn restore(&mut self, id: &str) -> Result<RestoreReport, RestoreFailure>;
    /// A Yes/No question. Waits for the answer.
    fn ask(&mut self, text: &str) -> bool;
    /// A message with an OK button. Waits until it is closed.
    fn tell(&mut self, text: &str);
}

#[derive(Debug, Clone, PartialEq)]
enum RestoreFailure {
    /// The restore reported an error, which means the data is as it was.
    Refused(String),
    /// It stopped halfway, or panicked, so the data may be a mix of old and new.
    Unfinished(String),
}

impl From<&BackupError> for RestoreFailure {
    fn from(e: &BackupError) -> Self {
        match e {
            BackupError::HalfRestored { .. } => Self::Unfinished(describe(e)),
            _ => Self::Refused(describe(e)),
        }
    }
}

impl fmt::Display for RestoreFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) | Self::Unfinished(why) => f.write_str(why),
        }
    }
}

fn startup(host: &mut dyn Host, current: &str, demo: bool) -> Startup {
    if demo {
        // Read only, for the updater and Settings. A demo must not hide a version change.
        let _ = host.hold();
        return Startup::default();
    }
    let (previous, known) = match host.last_version() {
        Ok(previous) => (previous, true),
        Err(e) => {
            log::warn!("{LAST_VERSION_FILE} cannot be read, so the next start looks again: {e}");
            (None, false)
        }
    };
    let newer = went_back_from(previous.as_deref(), current);
    // First of all, so that a kill at any later point cannot lose the pause.
    let hold_saved = settle_hold(host, newer, current);
    let mut start = Startup {
        notice: None,
        went_back: newer.is_some(),
        record_version: hold_saved && known,
    };

    if let Some(id) = host.take_restore_request() {
        if let Some(report) = try_restore(host, &id) {
            if start.record_version {
                host.record_version();
            }
            start.notice = Some(restored_text(&report));
            return start;
        }
    }

    let mut notices: Vec<String> = Vec::new();
    let changed = previous.as_deref() != Some(current);
    let existing = host.backups();
    if host.needs_backup(&existing, previous.as_deref()) {
        match host.back_up(previous.as_deref(), changed.then_some(current)) {
            Ok(b) => log::info!("backup {} made before this start ({} files)", b.id, b.files),
            Err(e) => {
                log::warn!("backup before this start failed, starting anyway: {e}");
                notices.push(BACKUP_FAILED.into());
            }
        }
    }

    if let (Some(from), Some(now)) = (newer, parse_current_version(current)) {
        // Listed again: making a backup can also delete old ones.
        let offer = host.best_for_downgrade(&host.backups(), now);
        match offer {
            None => notices.push(paused_text(current)),
            Some(offer) => {
                if host.ask(&downgrade_question(from, current, &offer)) {
                    if let Some(report) = try_restore(host, &offer.id) {
                        if start.record_version {
                            host.record_version();
                        }
                        notices.push(restored_text(&report));
                    }
                } else {
                    log::info!("the user kept the data of {from}");
                }
            }
        }
    }
    start.notice = (!notices.is_empty()).then(|| notices.join("\n"));
    start
}

/// `None` when it did not work, which the user has then been told.
fn try_restore(host: &mut dyn Host, id: &str) -> Option<RestoreReport> {
    match host.restore(id) {
        Ok(report) => {
            log::info!(
                "backup {id} restored ({} keys, {} keys failed); undo with {}",
                report.keys_restored,
                report.keys_failed,
                report.undo.id
            );
            Some(report)
        }
        Err(e) => {
            log::error!("restoring backup {id} failed: {e}");
            host.tell(match e {
                RestoreFailure::Refused(_) => RESTORE_FAILED,
                RestoreFailure::Unfinished(_) => RESTORE_UNFINISHED,
            });
            None
        }
    }
}

fn restore_outside_start(
    host: &mut dyn Host,
    id: &str,
    current: &str,
) -> Result<RestoreReport, String> {
    let report = host.restore(id).map_err(|e| e.to_string())?;
    // A request still waiting would replace what was just put back.
    let _ = host.take_restore_request();
    let previous = host.last_version();
    let known = previous.is_ok();
    let newer = went_back_from(previous.ok().flatten().as_deref(), current);
    if settle_hold(host, newer, current) && known {
        host.record_version();
    }
    Ok(report)
}

/// The version that last ran here, when it is newer than `current`.
fn went_back_from(previous: Option<&str>, current: &str) -> Option<Version> {
    let previous = parse_current_version(previous?)?;
    (previous > parse_current_version(current)?).then_some(previous)
}

/// Bring the saved hold in line with this start. False when a new pause could not be saved.
fn settle_hold(host: &mut dyn Host, newer: Option<Version>, current: &str) -> bool {
    let before = host.hold();
    let after = next_hold(before.clone(), newer, parse_current_version(current));
    if after == before {
        return true;
    }
    match &after {
        Some(_) => log::info!("went back to {current}: automatic updates are paused"),
        None => log::info!("moved up to {current}: automatic updates are on again"),
    }
    // A pause that could not be removed is simply looked at again by the next start.
    host.set_hold(after.as_ref()) || after.is_none()
}

/// The hold after starting `current`, where `newer` is the version the user just went back from.
fn next_hold(
    hold: Option<UpdateHold>,
    newer: Option<Version>,
    current: Option<Version>,
) -> Option<UpdateHold> {
    let Some(hold) = hold else {
        return newer.map(paused_at);
    };
    // Switched off by the user: only they switch it back on.
    let Some(left) = hold.went_back_from.as_deref() else {
        return Some(hold);
    };
    match (parse_current_version(left), newer, current) {
        // Going back twice: the pause lasts until the highest version left behind is reached.
        (left, Some(newer), _) => Some(paused_at(left.map_or(newer, |l| l.max(newer)))),
        (Some(left), None, Some(current)) if current >= left => None,
        _ => Some(hold),
    }
}

fn paused_at(version: Version) -> UpdateHold {
    UpdateHold {
        went_back_from: Some(version.to_string()),
    }
}

fn hold_after_switch(on: bool, hold: Option<UpdateHold>) -> Option<UpdateHold> {
    if on {
        return None;
    }
    Some(hold.unwrap_or(UpdateHold {
        went_back_from: None,
    }))
}

/// Whether the newest backup was made for this same version change and no data changed since.
/// That is the case when an earlier start was ended at its question; another copy each time would
/// in the end push out the very backup the question offers.
fn already_backed_up(
    backups: &[Backup],
    data_version: Option<&str>,
    current: &str,
    last_change: Option<SystemTime>,
) -> bool {
    let (Some(newest), Some(last_change)) = (backups.first(), last_change) else {
        return false;
    };
    newest.trigger == Trigger::VersionChange
        && newest.data_version.as_deref() == data_version
        && newest.to_version.as_deref() == Some(current)
        && last_change <= SystemTime::from(newest.created)
}

fn recent_update_backup<'a>(
    backups: &'a [Backup],
    app_version: &str,
    to_version: &str,
    now: DateTime<Local>,
) -> Option<&'a Backup> {
    backups.iter().find(|b| {
        let age = now.signed_duration_since(b.created);
        b.trigger == Trigger::BeforeUpdate
            && b.app_version == app_version
            && b.to_version.as_deref() == Some(to_version)
            && age >= Age::zero()
            && age < Age::hours(UPDATE_BACKUP_REUSE_HOURS)
    })
}

// ---- Texts -------------------------------------------------------------------------------------

/// "30 Dec 2026, 14:05"
fn when(at: DateTime<Local>) -> String {
    at.format("%-d %b %Y, %H:%M").to_string()
}

fn downgrade_question(from: Version, current: &str, offer: &Backup) -> String {
    format!(
        "You went back from UsageDeck {from} to {current}, so automatic updates are paused.\n\n\
         Put your data back to how it was on {}, before the newer version ran?\n\n\
         Your current data is backed up first, so you can undo this in Settings.",
        when(offer.created)
    )
}

fn paused_text(current: &str) -> String {
    format!("You went back to UsageDeck {current}, so automatic updates are paused.")
}

fn restored_text(report: &RestoreReport) -> String {
    let done = format!(
        "Your data is back to how it was on {}.",
        when(report.restored.created)
    );
    match report.keys_failed {
        0 => done,
        1 => format!("{done} 1 API key could not be put back. Enter it again in Settings."),
        n => format!("{done} {n} API keys could not be put back. Enter them again in Settings."),
    }
}

/// An error for the log or a message. The credential store's own text is left out, because it can
/// name the account.
pub fn describe(e: &BackupError) -> String {
    match e {
        BackupError::Vault(_) => "credential store error".into(),
        other => other.to_string(),
    }
}

// ---- The real host -----------------------------------------------------------------------------

static HOLD: Mutex<Option<UpdateHold>> = Mutex::new(None);
static UPDATER: Mutex<Option<UpdaterHandle>> = Mutex::new(None);

fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn updater() -> Option<UpdaterHandle> {
    lock(&UPDATER).clone()
}

/// The data folder and the backup folder.
fn folders() -> Option<(PathBuf, PathBuf)> {
    Some((default_data_dir()?, backup::default_backup_root()?))
}

/// The version in `last-version.txt`, if it names one.
pub fn read_last_version(data_dir: &Path) -> Option<String> {
    last_version(data_dir).ok().flatten()
}

/// Like [`read_last_version`], but an error when the file is there and cannot be read: that is not
/// the same as a version that was never recorded.
fn last_version(data_dir: &Path) -> io::Result<Option<String>> {
    let file = data_dir.join(LAST_VERSION_FILE);
    let text = match backup::retry_busy(|| std::fs::read(&file)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        // Anything that is not text names no version either.
        read => String::from_utf8(read?).unwrap_or_default(),
    };
    let version = text.trim_start_matches('\u{feff}').trim();
    Ok((!version.is_empty()).then(|| version.to_string()))
}

/// Write `last-version.txt`, also when it is marked read-only: left as it is, it would make every
/// start look like the first one of this version, and each make a backup.
pub fn write_last_version(data_dir: &Path, version: &str) -> io::Result<()> {
    let file = data_dir.join(LAST_VERSION_FILE);
    if let Ok(meta) = std::fs::metadata(&file) {
        let mut permissions = meta.permissions();
        if permissions.readonly() {
            // Only the attribute; on Windows this gives nobody any rights.
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(&file, permissions);
        }
    }
    write_file_atomic(&file, version.as_bytes())
}

fn save_hold(data_dir: &Path, hold: Option<&UpdateHold>) -> io::Result<()> {
    match hold {
        Some(hold) => hold::set(data_dir, hold),
        None => hold::clear(data_dir),
    }
}

/// When a data file last changed, not counting the two files the startup step itself writes.
/// `None` when that cannot be told.
fn last_data_change(dir: &Path) -> Option<SystemTime> {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if folder == dir && (name == LAST_VERSION_FILE || name == hold::HOLD_FILE) {
                continue;
            }
            if entry.file_type().ok()?.is_dir() {
                folders.push(entry.path());
            } else {
                newest = newest.max(entry.metadata().ok()?.modified().ok()?);
            }
        }
    }
    Some(newest)
}

/// Run `work` on its own thread and stop waiting after `limit`. The flag it is given is then set,
/// before the caller goes on: a backup must not be finished once the app is changing the data.
fn with_time_limit<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&cancelled);
    std::thread::Builder::new()
        .name("usagedeck-backup".into())
        .spawn(move || {
            let _ = tx.send(work(&flag));
        })
        .map_err(|e| format!("could not start a thread: {e}"))?;
    rx.recv_timeout(limit).map_err(|e| match e {
        mpsc::RecvTimeoutError::Timeout => {
            cancelled.store(true, Ordering::SeqCst);
            format!("not done after {} s", limit.as_secs())
        }
        mpsc::RecvTimeoutError::Disconnected => "it crashed".into(),
    })
}

struct RealHost {
    data_dir: PathBuf,
    root: PathBuf,
}

impl RealHost {
    fn new() -> Option<Self> {
        let (data_dir, root) = folders()?;
        Some(Self { data_dir, root })
    }
}

impl Host for RealHost {
    fn last_version(&self) -> io::Result<Option<String>> {
        last_version(&self.data_dir)
    }

    fn record_version(&mut self) {
        if let Err(e) = write_last_version(&self.data_dir, VERSION) {
            log::warn!("could not write {LAST_VERSION_FILE}: {e}");
        }
    }

    fn hold(&self) -> Option<UpdateHold> {
        let saved = hold::read(&self.data_dir);
        *lock(&HOLD) = saved.clone();
        saved
    }

    fn set_hold(&mut self, hold: Option<&UpdateHold>) -> bool {
        // In effect for this run even when it cannot be saved.
        *lock(&HOLD) = hold.cloned();
        match save_hold(&self.data_dir, hold) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("could not save whether updates are paused: {e}");
                false
            }
        }
    }

    fn take_restore_request(&mut self) -> Option<String> {
        backup::take_restore_request(&self.root)
    }

    fn backups(&self) -> Vec<Backup> {
        backup::list(&self.root)
    }

    fn needs_backup(&self, backups: &[Backup], data_version: Option<&str>) -> bool {
        let (dir, list) = (self.data_dir.clone(), backups.to_vec());
        let from = data_version.map(str::to_string);
        // This can mean reading all data and keys. If that takes too long, a backup is due.
        let needed = with_time_limit(BACKUP_LIMIT, move |_| {
            let (vault, now) = (&CredentialVault, Local::now());
            backup::needs_startup_backup(&dir, &list, vault, from.as_deref(), VERSION, now)
        });
        needed.unwrap_or(true)
            && !already_backed_up(
                backups,
                data_version,
                VERSION,
                last_data_change(&self.data_dir),
            )
    }

    fn back_up(
        &mut self,
        data_version: Option<&str>,
        to_version: Option<&str>,
    ) -> Result<Backup, String> {
        let (dir, root) = (self.data_dir.clone(), self.root.clone());
        let data_version = data_version.map(str::to_string);
        let to_version = to_version.map(str::to_string);
        with_time_limit(BACKUP_LIMIT, move |cancelled| {
            let request = BackupRequest {
                trigger: Trigger::VersionChange,
                data_version: data_version.as_deref(),
                app_version: VERSION,
                to_version: to_version.as_deref(),
            };
            backup::create_unless(cancelled, &dir, &root, &CredentialVault, &request)
                .map_err(|e| describe(&e))
        })?
    }

    fn best_for_downgrade(&self, backups: &[Backup], current: Version) -> Option<Backup> {
        backup::best_for_downgrade(backups, current).cloned()
    }

    fn restore(&mut self, id: &str) -> Result<RestoreReport, RestoreFailure> {
        // No time limit: starting the app on half-restored data would be worse than waiting.
        catch_unwind(AssertUnwindSafe(|| {
            backup::restore(&self.data_dir, &self.root, &CredentialVault, id, VERSION)
        }))
        .map_err(|_| RestoreFailure::Unfinished("the restore crashed".into()))?
        .map_err(|e| RestoreFailure::from(&e))
    }

    fn ask(&mut self, text: &str) -> bool {
        message_box(text, MB_YESNO | MB_ICONQUESTION)
    }

    fn tell(&mut self, text: &str) {
        message_box(text, MB_OK | MB_ICONWARNING);
    }
}

/// Show a message box in front of other windows. True when it was answered with Yes.
fn message_box(text: &str, style: MESSAGEBOX_STYLE) -> bool {
    let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: both strings are NUL-terminated UTF-16 that outlive the call.
    let answer = unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            w!("UsageDeck"),
            style | MB_SETFOREGROUND | MB_TOPMOST,
        )
    };
    answer == IDYES
}

// ---- One instance at a time --------------------------------------------------------------------

/// Held by the one UsageDeck that may use the data folder, until it is dropped.
pub struct InstanceLock(Option<HANDLE>);

impl InstanceLock {
    /// `None` when another UsageDeck is running.
    pub fn acquire() -> Option<Self> {
        // SAFETY: creates a named local mutex; the handle is closed once, here or on drop.
        unsafe {
            match CreateMutexW(None, true, w!("Local\\UsageDeckTaskbarSingleton")) {
                Ok(handle) if GetLastError() == ERROR_ALREADY_EXISTS => {
                    let _ = CloseHandle(handle);
                    None
                }
                Ok(handle) => Some(Self(Some(handle))),
                // It exists but belongs to a UsageDeck started as administrator.
                Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => None,
                Err(e) => {
                    log::warn!("could not create the single-instance lock: {e}");
                    Some(Self(None))
                }
            }
        }
    }

    /// False when Windows could not create the lock, so another UsageDeck may be running.
    fn is_certain(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            // SAFETY: `handle` came from `CreateMutexW` and is closed only here.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

/// Leave the restore request, start the UsageDeck that will apply it, then quit this one.
fn hand_over(
    request: impl FnOnce() -> Result<(), String>,
    start: impl FnOnce() -> io::Result<()>,
    cancel_request: impl FnOnce(),
    quit: impl FnOnce(),
) -> Result<(), String> {
    request().map_err(|e| format!("Could not restore this backup: {e}"))?;
    if let Err(e) = start() {
        // Otherwise the next normal start would restore it out of the blue.
        cancel_request();
        return Err(format!("Could not restart UsageDeck: {e}"));
    }
    quit();
    Ok(())
}

fn start_successor() -> io::Result<()> {
    std::process::Command::new(std::env::current_exe()?)
        .args(["--after-exit", &std::process::id().to_string()])
        .spawn()
        .map(drop)
}

/// Wait for the UsageDeck that started this one to exit, but no longer than `limit`. Returns
/// false when it is still there.
pub fn wait_for_exit(pid: u32, limit: Duration) -> bool {
    if pid == std::process::id() {
        return true;
    }
    let ms = u32::try_from(limit.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: a process handle opened only for waiting, closed right after.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return true; // already gone
        };
        let result = WaitForSingleObject(process, ms);
        let _ = CloseHandle(process);
        result == WAIT_OBJECT_0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::cell::RefCell;
    use usagedeck_core::store::{KeyVault, StoreError};

    const NOW: &str = "2.17.0";

    fn at(hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, 30, hour, minute, 0)
            .unwrap()
    }

    fn backup(id: &str, trigger: Trigger, data: Option<&str>, to: Option<&str>) -> Backup {
        Backup {
            id: id.into(),
            path: PathBuf::from(id),
            created: at(14, 5),
            trigger,
            data_version: data.map(str::to_string),
            app_version: NOW.into(),
            to_version: to.map(str::to_string),
            files: 3,
            bytes: 100,
            keys: 1,
            keys_unreadable: 0,
            accounts_damaged: false,
        }
    }

    fn held(from: Option<&str>) -> Option<UpdateHold> {
        Some(UpdateHold {
            went_back_from: from.map(str::to_string),
        })
    }

    /// Records every write and question in order. `last_version` is the file's content.
    struct Fake {
        last_version: Option<String>,
        /// Whether something else has that file open just now.
        last_version_locked: bool,
        hold: Option<UpdateHold>,
        hold_can_be_saved: bool,
        request: Option<String>,
        needs_backup: bool,
        backup_works: bool,
        offer: Option<Backup>,
        restore: Result<usize, RestoreFailure>,
        answer: bool,
        events: Vec<String>,
        /// Panics at the question, like a kill while the box is open.
        killed_at_question: bool,
    }

    impl Fake {
        fn after(previous: Option<&str>) -> Self {
            Self {
                last_version: previous.map(str::to_string),
                last_version_locked: false,
                hold: None,
                hold_can_be_saved: true,
                request: None,
                needs_backup: previous.is_some_and(|p| p != NOW),
                backup_works: true,
                offer: None,
                restore: Ok(0),
                answer: false,
                events: Vec::new(),
                killed_at_question: false,
            }
        }

        fn run(&mut self) -> Startup {
            startup(self, NOW, false)
        }
    }

    impl Host for Fake {
        fn last_version(&self) -> io::Result<Option<String>> {
            if self.last_version_locked {
                return Err(io::Error::from_raw_os_error(32));
            }
            Ok(self.last_version.clone())
        }
        fn record_version(&mut self) {
            self.events.push("record version".into());
            self.last_version = Some(NOW.into());
        }
        fn hold(&self) -> Option<UpdateHold> {
            self.hold.clone()
        }
        fn set_hold(&mut self, hold: Option<&UpdateHold>) -> bool {
            self.events.push(match hold {
                Some(h) => format!("hold {}", h.went_back_from.as_deref().unwrap_or("by user")),
                None => "clear hold".into(),
            });
            if self.hold_can_be_saved {
                self.hold = hold.cloned();
            }
            self.hold_can_be_saved
        }
        fn take_restore_request(&mut self) -> Option<String> {
            self.request.take()
        }
        fn backups(&self) -> Vec<Backup> {
            Vec::new()
        }
        fn needs_backup(&self, _: &[Backup], _: Option<&str>) -> bool {
            self.needs_backup
        }
        fn back_up(&mut self, data: Option<&str>, to: Option<&str>) -> Result<Backup, String> {
            self.events.push(format!("backup of {data:?} for {to:?}"));
            if self.backup_works {
                Ok(backup("new", Trigger::VersionChange, data, to))
            } else {
                Err("disk full".into())
            }
        }
        fn best_for_downgrade(&self, _: &[Backup], _: Version) -> Option<Backup> {
            self.offer.clone()
        }
        fn restore(&mut self, id: &str) -> Result<RestoreReport, RestoreFailure> {
            self.events.push(format!("restore {id}"));
            self.restore.clone().map(|keys_failed| RestoreReport {
                restored: backup(id, Trigger::VersionChange, Some("2.16.13"), Some(NOW)),
                undo: backup("undo", Trigger::BeforeRestore, Some("3.0.0"), None),
                keys_restored: 1,
                keys_failed,
            })
        }
        fn ask(&mut self, text: &str) -> bool {
            self.events.push("ask".into());
            assert!(!self.killed_at_question, "killed");
            assert!(text.contains("from UsageDeck 3.0.0 to 2.17.0"), "{text}");
            assert!(text.contains("on 30 Dec 2026, 14:05, before"), "{text}");
            self.answer
        }
        fn tell(&mut self, text: &str) {
            self.events.push(format!("tell {}", &text[..45]));
        }
    }

    fn old_backup() -> Option<Backup> {
        Some(backup(
            "old",
            Trigger::VersionChange,
            Some("2.16.13"),
            Some(NOW),
        ))
    }

    #[test]
    fn only_an_untouched_folder_is_called_unchanged() {
        let half = BackupError::HalfRestored {
            undo: "2026-12-30_14-05-12_v3.0.0".into(),
            why: "settings.json: access denied".into(),
        };
        assert!(matches!(
            RestoreFailure::from(&half),
            RestoreFailure::Unfinished(why) if why.contains("2026-12-30_14-05-12_v3.0.0")
        ));
        let untouched = BackupError::Damaged("settings.json was changed".into());
        assert!(matches!(
            RestoreFailure::from(&untouched),
            RestoreFailure::Refused(_)
        ));
    }

    #[test]
    fn each_kind_of_start_does_exactly_what_it_should() {
        struct Case {
            name: &'static str,
            host: Fake,
            events: &'static [&'static str],
            notice: Option<&'static str>,
            went_back: bool,
            hold: Option<UpdateHold>,
        }
        const PAUSED: &str = "You went back to UsageDeck 2.17.0, so automatic updates are paused.";
        const BACK: &str = "Your data is back to how it was on 30 Dec 2026, 14:05.";
        let cases = [
            Case {
                name: "fresh install",
                host: Fake::after(None),
                events: &[],
                notice: None,
                went_back: false,
                hold: None,
            },
            Case {
                name: "same version",
                host: Fake::after(Some(NOW)),
                events: &[],
                notice: None,
                went_back: false,
                hold: None,
            },
            Case {
                name: "same version, first backup still missing",
                host: Fake {
                    needs_backup: true,
                    ..Fake::after(Some(NOW))
                },
                events: &["backup of Some(\"2.17.0\") for None"],
                notice: None,
                went_back: false,
                hold: None,
            },
            Case {
                name: "upgrade",
                host: Fake::after(Some("2.16.13")),
                events: &["backup of Some(\"2.16.13\") for Some(\"2.17.0\")"],
                notice: None,
                went_back: false,
                hold: None,
            },
            Case {
                name: "upgrade from before last-version.txt",
                host: Fake {
                    needs_backup: true,
                    ..Fake::after(None)
                },
                events: &["backup of None for Some(\"2.17.0\")"],
                notice: None,
                went_back: false,
                hold: None,
            },
            Case {
                name: "failing backup",
                host: Fake {
                    backup_works: false,
                    ..Fake::after(Some("2.16.13"))
                },
                events: &["backup of Some(\"2.16.13\") for Some(\"2.17.0\")"],
                notice: Some(BACKUP_FAILED),
                went_back: false,
                hold: None,
            },
            Case {
                name: "downgrade, nothing to offer",
                host: Fake::after(Some("3.0.0")),
                events: &[
                    "hold 3.0.0",
                    "backup of Some(\"3.0.0\") for Some(\"2.17.0\")",
                ],
                notice: Some(PAUSED),
                went_back: true,
                hold: held(Some("3.0.0")),
            },
            Case {
                name: "downgrade, answered No",
                host: Fake {
                    offer: old_backup(),
                    ..Fake::after(Some("3.0.0"))
                },
                events: &[
                    "hold 3.0.0",
                    "backup of Some(\"3.0.0\") for Some(\"2.17.0\")",
                    "ask",
                ],
                notice: None,
                went_back: true,
                hold: held(Some("3.0.0")),
            },
            Case {
                name: "downgrade, answered Yes",
                host: Fake {
                    offer: old_backup(),
                    answer: true,
                    ..Fake::after(Some("v3.0.0-beta.2"))
                },
                events: &[
                    "hold 3.0.0",
                    "backup of Some(\"v3.0.0-beta.2\") for Some(\"2.17.0\")",
                    "ask",
                    "restore old",
                    "record version",
                ],
                notice: Some(BACK),
                went_back: true,
                hold: held(Some("3.0.0")),
            },
            Case {
                name: "downgrade, the restore fails",
                host: Fake {
                    offer: old_backup(),
                    answer: true,
                    restore: Err(RestoreFailure::Refused("damaged".into())),
                    ..Fake::after(Some("3.0.0"))
                },
                events: &[
                    "hold 3.0.0",
                    "backup of Some(\"3.0.0\") for Some(\"2.17.0\")",
                    "ask",
                    "restore old",
                    "tell UsageDeck could not put your data back. Nothi",
                ],
                notice: None,
                went_back: true,
                hold: held(Some("3.0.0")),
            },
            Case {
                name: "pending restore",
                host: Fake {
                    request: Some("wanted".into()),
                    ..Fake::after(Some(NOW))
                },
                events: &["restore wanted", "record version"],
                notice: Some(BACK),
                went_back: false,
                hold: None,
            },
            Case {
                name: "pending restore fails: a normal start, with its backup",
                host: Fake {
                    request: Some("wanted".into()),
                    restore: Err(RestoreFailure::Unfinished("half".into())),
                    ..Fake::after(Some("2.16.13"))
                },
                events: &[
                    "restore wanted",
                    "tell UsageDeck could not finish putting your data ",
                    "backup of Some(\"2.16.13\") for Some(\"2.17.0\")",
                ],
                notice: None,
                went_back: false,
                hold: None,
            },
            Case {
                name: "pending restore on the way back still pauses updates",
                host: Fake {
                    request: Some("wanted".into()),
                    ..Fake::after(Some("3.0.0"))
                },
                events: &["hold 3.0.0", "restore wanted", "record version"],
                notice: Some(BACK),
                went_back: true,
                hold: held(Some("3.0.0")),
            },
        ];
        for mut case in cases {
            let start = case.host.run();
            assert_eq!(case.host.events, case.events, "{}", case.name);
            assert_eq!(start.notice.as_deref(), case.notice, "{}", case.name);
            assert_eq!(start.went_back, case.went_back, "{}", case.name);
            assert!(start.record_version, "{}", case.name);
            assert_eq!(case.host.hold, case.hold, "{}", case.name);
            assert_eq!(case.host.request, None, "{}: taken", case.name);
        }
    }

    #[test]
    fn a_demo_touches_nothing_and_leaves_the_version_change_for_the_next_start() {
        let mut host = Fake {
            offer: old_backup(),
            request: Some("wanted".into()),
            ..Fake::after(Some("3.0.0"))
        };
        let start = startup(&mut host, NOW, true);
        assert_eq!(start, Startup::default());
        assert!(!start.record_version);
        assert!(host.events.is_empty());
        assert_eq!(host.request.as_deref(), Some("wanted"));
    }

    #[test]
    fn a_kill_at_the_question_keeps_the_pause_and_asks_again() {
        let mut host = Fake {
            offer: old_backup(),
            answer: true,
            killed_at_question: true,
            ..Fake::after(Some("3.0.0"))
        };
        assert!(catch_unwind(AssertUnwindSafe(|| host.run())).is_err());
        assert_eq!(host.hold, held(Some("3.0.0")), "saved before asking");
        assert_eq!(host.last_version.as_deref(), Some("3.0.0"));

        host.killed_at_question = false;
        host.events.clear();
        host.run();
        assert!(host.events.contains(&"ask".to_string()));
        assert_eq!(host.last_version.as_deref(), Some(NOW));

        // Asked once per downgrade.
        host.needs_backup = false;
        host.events.clear();
        assert_eq!(host.run().notice, None);
        assert!(host.events.is_empty());
        assert_eq!(host.hold, held(Some("3.0.0")));
    }

    #[test]
    fn a_pause_that_cannot_be_saved_is_noticed_again_by_the_next_start() {
        let mut host = Fake {
            offer: old_backup(),
            answer: true,
            hold_can_be_saved: false,
            ..Fake::after(Some("3.0.0"))
        };
        assert!(!host.run().record_version);
        assert_eq!(host.last_version.as_deref(), Some("3.0.0"));
    }

    #[test]
    fn a_version_that_cannot_be_read_is_not_overwritten_and_noticed_by_the_next_start() {
        for (request, first) in [
            (None, "backup of None for Some(\"2.17.0\")"),
            (Some("wanted".to_string()), "restore wanted"),
        ] {
            let mut host = Fake {
                last_version_locked: true,
                needs_backup: true,
                request,
                ..Fake::after(Some("3.0.0"))
            };
            assert!(!host.run().record_version);
            assert_eq!(host.events, [first]);

            host.last_version_locked = false;
            assert!(host.run().went_back);
            assert_eq!(host.hold, held(Some("3.0.0")));
        }

        let mut host = Fake {
            last_version_locked: true,
            ..Fake::after(Some("3.0.0"))
        };
        restore_outside_start(&mut host, "wanted", NOW).unwrap();
        assert_eq!(host.events, ["restore wanted"]);
    }

    #[test]
    fn failed_keys_are_mentioned_without_saying_whose() {
        let mut host = Fake {
            request: Some("wanted".into()),
            restore: Ok(1),
            ..Fake::after(Some(NOW))
        };
        assert_eq!(
            host.run().notice.as_deref(),
            Some(
                "Your data is back to how it was on 30 Dec 2026, 14:05. \
                 1 API key could not be put back. Enter it again in Settings."
            )
        );
        host.request = Some("wanted".into());
        host.restore = Ok(3);
        assert!(host.run().notice.unwrap().contains("3 API keys could not"));
        assert_eq!(
            describe(&BackupError::Vault("me@example.com".into())),
            "credential store error"
        );
    }

    #[test]
    fn a_restore_outside_a_start_pauses_updates_when_the_data_was_newer() {
        let mut host = Fake {
            request: Some("older request".into()),
            ..Fake::after(Some("3.0.0"))
        };
        let report = restore_outside_start(&mut host, "wanted", NOW).unwrap();
        assert_eq!(report.undo.id, "undo");
        assert_eq!(
            host.events,
            ["restore wanted", "hold 3.0.0", "record version"]
        );
        assert_eq!(host.request, None);

        let mut host = Fake {
            request: Some("older request".into()),
            restore: Err(RestoreFailure::Refused("damaged".into())),
            ..Fake::after(Some("3.0.0"))
        };
        assert_eq!(
            restore_outside_start(&mut host, "wanted", NOW),
            Err("damaged".into())
        );
        assert_eq!(host.events, ["restore wanted"]);
        assert!(host.request.is_some());
    }

    #[test]
    fn the_version_file_text_is_read_leniently() {
        let from = |text| went_back_from(Some(text), NOW).map(|v| v.to_string());
        assert_eq!(from("3.0.0").as_deref(), Some("3.0.0"));
        assert_eq!(from(" v2.17.1 ").as_deref(), Some("2.17.1"));
        assert_eq!(from("2.100.0-rc.1").as_deref(), Some("2.100.0"));
        assert_eq!(from("10.0.0+build.5").as_deref(), Some("10.0.0"));
        // The same numbers, an older version, or no version at all is not going back.
        for text in ["2.17.0", "v2.17.0-beta.1", "2.9.9", "", "3.0", "latest"] {
            assert_eq!(from(text), None, "{text:?}");
        }
        assert_eq!(went_back_from(None, NOW), None);
    }

    #[test]
    fn last_version_reads_what_was_written_and_ignores_an_empty_file() {
        let dir = std::env::temp_dir().join(format!("usagedeck-safety-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read_last_version(&dir), None);
        assert_eq!(last_data_change(&dir), None);
        write_last_version(&dir, "2.17.0").unwrap();
        assert_eq!(read_last_version(&dir).as_deref(), Some("2.17.0"));
        std::fs::write(dir.join(LAST_VERSION_FILE), "\u{feff}3.0.0\r\n").unwrap();
        assert_eq!(read_last_version(&dir).as_deref(), Some("3.0.0"));
        std::fs::write(dir.join(LAST_VERSION_FILE), "\n").unwrap();
        assert_eq!(read_last_version(&dir), None);
        // Not text: as good as never recorded, so it is replaced.
        std::fs::write(dir.join(LAST_VERSION_FILE), b"\xff\xfe3").unwrap();
        assert_eq!(last_version(&dir).unwrap(), None);

        // The files of this step do not count as changed data; anything else does, at any depth.
        std::fs::write(dir.join(hold::HOLD_FILE), "{}").unwrap();
        assert_eq!(last_data_change(&dir), Some(SystemTime::UNIX_EPOCH));
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("a.json"), "{}").unwrap();
        assert!(last_data_change(&dir).unwrap() > SystemTime::UNIX_EPOCH);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_or_read_only_version_file_is_not_mistaken_for_a_missing_one() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("usagedeck-locked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(LAST_VERSION_FILE);
        std::fs::write(&file, "3.0.0").unwrap();
        let open_alone = || {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).share_mode(0).open(&file).unwrap()
        };

        let held = open_alone();
        let letting_go = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        assert_eq!(last_version(&dir).unwrap().as_deref(), Some("3.0.0"));
        letting_go.join().unwrap();

        let held = open_alone();
        assert!(last_version(&dir).is_err(), "there, but nobody can say");
        drop(held);

        let mut permissions = std::fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&file, permissions).unwrap();
        write_last_version(&dir, NOW).unwrap();
        assert_eq!(read_last_version(&dir).as_deref(), Some(NOW));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pause_ends_when_the_version_left_behind_is_reached_and_the_users_own_never() {
        let v = |s: &str| parse_current_version(s);
        let next = |hold, newer: Option<&str>, current: &str| {
            next_hold(hold, newer.and_then(v), v(current))
        };
        // Going back starts one; restarting keeps it.
        assert_eq!(next(None, Some("3.0.0"), NOW), held(Some("3.0.0")));
        assert_eq!(next(held(Some("3.0.0")), None, NOW), held(Some("3.0.0")));
        // Moving up, but not all the way.
        assert_eq!(
            next(held(Some("3.0.0")), None, "2.18.0"),
            held(Some("3.0.0"))
        );
        assert_eq!(next(held(Some("3.0.0")), None, "3.0.0"), None);
        assert_eq!(next(held(Some("3.0.0")), None, "3.1.0"), None);
        // Going back again keeps the highest version left behind.
        assert_eq!(
            next(held(Some("3.0.0")), Some("2.18.0"), NOW),
            held(Some("3.0.0"))
        );
        assert_eq!(
            next(held(Some("2.18.0")), Some("3.0.0"), NOW),
            held(Some("3.0.0"))
        );
        // Switched off by the user: outlives every version change.
        for newer in [None, Some("3.0.0")] {
            assert_eq!(next(held(None), newer, NOW), held(None));
            assert_eq!(next(held(None), newer, "9.0.0"), held(None));
        }
        // Unreadable: when in doubt, stay.
        assert_eq!(next(held(Some("??")), None, "9.0.0"), held(Some("??")));
        assert_eq!(next(None, None, NOW), None);
    }

    #[test]
    fn the_switch_keeps_what_the_user_went_back_from() {
        assert_eq!(hold_after_switch(false, None), held(None));
        assert_eq!(
            hold_after_switch(false, held(Some("3.0.0"))),
            held(Some("3.0.0"))
        );
        assert_eq!(hold_after_switch(true, held(Some("3.0.0"))), None);
        assert_eq!(hold_after_switch(true, held(None)), None);
    }

    #[test]
    fn an_unanswered_question_does_not_pile_up_backups() {
        let made = backup("b", Trigger::VersionChange, Some("3.0.0"), Some(NOW));
        let before = Some(SystemTime::from(at(14, 4)));
        let after = Some(SystemTime::from(at(14, 6)));
        let check = |list: &[Backup], change| already_backed_up(list, Some("3.0.0"), NOW, change);
        assert!(check(std::slice::from_ref(&made), before));
        assert!(!check(std::slice::from_ref(&made), after), "data changed");
        assert!(!check(std::slice::from_ref(&made), None), "cannot tell");
        assert!(!check(&[], before));
        // Something else happened in between, or it was about another version.
        let other = backup("c", Trigger::Manual, Some("3.0.0"), None);
        assert!(!check(&[other, made.clone()], before));
        assert!(!already_backed_up(&[made], Some("3.1.0"), NOW, before));
    }

    #[test]
    fn an_update_that_keeps_failing_does_not_pile_up_backups() {
        let made = [backup(
            "b",
            Trigger::BeforeUpdate,
            Some(NOW),
            Some("2.18.0"),
        )];
        let find = |to, now| recent_update_backup(&made, NOW, to, now).is_some();
        assert!(find("2.18.0", at(14, 8)));
        assert!(!find("2.19.0", at(14, 8)), "another update");
        assert!(
            !find("2.18.0", at(14, 5) + Age::hours(24)),
            "a day later the data has moved on"
        );
        assert!(!find("2.18.0", at(14, 0)), "the clock was set back");
    }

    #[test]
    fn slow_or_crashing_work_does_not_hold_up_the_start() {
        assert_eq!(with_time_limit(Duration::from_secs(10), |_| 7), Ok(7));
        let (tx, rx) = mpsc::channel::<()>();
        let stuck = with_time_limit(Duration::from_millis(30), move |_| {
            let _ = rx.recv();
        });
        assert!(stuck.unwrap_err().starts_with("not done after"));
        drop(tx);
        let crashed: Result<(), String> =
            with_time_limit(Duration::from_secs(10), |_| panic!("test panic"));
        assert_eq!(crashed, Err("it crashed".into()));
    }

    /// A credential store that does not answer until it is told to.
    struct StuckVault(Mutex<mpsc::Receiver<()>>);

    impl KeyVault for StuckVault {
        fn get(&self, _: &str) -> Option<String> {
            let _ = lock(&self.0).recv();
            None
        }
        fn set(&self, _: &str, _: &str) -> Result<(), StoreError> {
            unreachable!()
        }
        fn delete(&self, _: &str) -> Result<(), StoreError> {
            unreachable!()
        }
    }

    #[test]
    fn a_backup_nobody_waits_for_any_more_is_not_finished_later() {
        let base = std::env::temp_dir().join(format!("usagedeck-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (dir, root) = (base.join("data"), base.join("backups"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), "{}").unwrap();

        let (answer, stuck) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let backups = root.clone();
        let late = with_time_limit(Duration::from_millis(100), move |cancelled| {
            let request = BackupRequest {
                trigger: Trigger::VersionChange,
                data_version: Some("2.16.13"),
                app_version: NOW,
                to_version: Some(NOW),
            };
            let vault = StuckVault(Mutex::new(stuck));
            let made = backup::create_unless(cancelled, &dir, &backups, &vault, &request);
            let _ = done.send(made.is_err());
        });
        assert!(late.is_err());
        drop(answer);
        assert_eq!(finished.recv_timeout(Duration::from_secs(10)), Ok(true));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn handing_over_undoes_the_request_when_the_new_process_does_not_start() {
        let run = |request: Result<(), String>, start_works: bool| {
            let events = RefCell::new(Vec::new());
            let result = hand_over(
                || {
                    events.borrow_mut().push("request");
                    request
                },
                || {
                    events.borrow_mut().push("start");
                    if start_works {
                        Ok(())
                    } else {
                        Err(io::Error::other("blocked"))
                    }
                },
                || events.borrow_mut().push("cancel"),
                || events.borrow_mut().push("quit"),
            );
            (result, events.into_inner())
        };
        assert_eq!(
            run(Ok(()), true),
            (Ok(()), vec!["request", "start", "quit"])
        );
        assert_eq!(
            run(Ok(()), false),
            (
                Err("Could not restart UsageDeck: blocked".into()),
                vec!["request", "start", "cancel"]
            )
        );
        assert_eq!(
            run(Err("no such backup: x".into()), true),
            (
                Err("Could not restore this backup: no such backup: x".into()),
                vec!["request"]
            )
        );
    }

    #[test]
    fn waiting_for_a_process_ends_with_it_or_with_the_limit() {
        // Our own id would never end; one that does not exist already has.
        assert!(wait_for_exit(std::process::id(), Duration::from_secs(60)));
        assert!(wait_for_exit(u32::MAX - 7, Duration::from_secs(60)));

        let mut child = std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert!(!wait_for_exit(child.id(), Duration::from_millis(50)));
        child.kill().unwrap();
        assert!(wait_for_exit(child.id(), Duration::from_secs(10)));
        let _ = child.wait();
    }
}
