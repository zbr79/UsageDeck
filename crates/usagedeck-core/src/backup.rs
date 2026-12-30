//! Local backups of everything UsageDeck stores, and the way back.
//!
//! One backup is one plain folder in `%LOCALAPPDATA%\UsageDeck Backups`, outside the data folder
//! and the install folder, so neither an update nor an uninstall touches it:
//!
//! ```text
//! 2026-12-30_14-05-12_v2.16.13\
//!   manifest.json   what this is, plus size and SHA-256 of every file
//!   data\...        a copy of %APPDATA%\com.usagedeck.app
//!   keys.dpapi      saved API keys, sealed by Windows for this user on this PC (when there are any)
//! ```
//!
//! A backup is written to a `.partial-*` folder, read back and checked against its manifest, and
//! only then renamed into place, so a listed backup is always a complete one.
//!
//! A restore never runs next to live writers. Settings leaves a request ([`request_restore`]) and
//! restarts the app; the next start applies it ([`take_restore_request`], [`restore`]) before
//! anything else opens the data folder.

use crate::providers::log_id;
use crate::store::{write_file_atomic, KeyVault, ACCOUNTS_FILE, CURSOR_API_KEY_USER};
use crate::updater::hold::HOLD_FILE;
use crate::updater::release::Version;
use crate::win::os_crypt::{dpapi_protect, dpapi_unprotect, volatile_zeroize};
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, TimeDelta};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Folder under `%LOCALAPPDATA%`. Not inside `com.usagedeck.app`, which uninstalling can delete.
pub const BACKUP_FOLDER: &str = "UsageDeck Backups";
/// Version of the app that last ran on this data. Never copied back by a restore.
pub const LAST_VERSION_FILE: &str = "last-version.txt";
/// Automatic backups kept, newest first (see [`way_back`] for what is kept on top of these).
pub const KEEP_AUTOMATIC: usize = 10;
/// Minor versions (2.16, 2.17, ...) whose newest backup is kept.
const KEEP_MINORS: usize = 12;

const MANIFEST_FILE: &str = "manifest.json";
const DATA_FOLDER: &str = "data";
const KEYS_FILE: &str = "keys.dpapi";
const REQUEST_FILE: &str = "restore-request.json";
const PARTIAL_PREFIX: &str = ".partial-";
/// Manifest layout this version writes, and the newest one it can read.
const FORMAT: u64 = 1;
/// A `.partial-*` folder this old is from a crashed attempt, not from one still running.
const STALE_PARTIAL_SECS: u64 = 60 * 60;
/// How long ago the version handing over may have made its backup for it to count as this start's.
const HANDOVER_MINUTES: i64 = 15;

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("file error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// A copy did not match its manifest, or a backup on disk is damaged.
    #[error("backup is damaged: {0}")]
    Damaged(String),
    #[error("no such backup: {0}")]
    NotFound(String),
    #[error("credential store error: {0}")]
    Vault(String),
    /// Whoever wanted this backup stopped waiting for it, see [`create_unless`].
    #[error("the backup was cancelled")]
    Cancelled,
    /// A restore failed and so did putting the previous state back. The data folder is a mix of
    /// both; the previous state is complete in the backup `undo`.
    #[error("{why}. The data from before is saved in the backup {undo}")]
    HalfRestored { undo: String, why: String },
}

/// Why a backup was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trigger {
    /// First start of a version, before it changes anything.
    VersionChange,
    /// Right before the running version hands over to an update's installer.
    BeforeUpdate,
    /// The state a restore is about to replace, so the restore can be undone.
    BeforeRestore,
    /// "Back up now". Never deleted automatically.
    Manual,
}

/// What to write into a new backup's manifest.
#[derive(Debug, Clone)]
pub struct BackupRequest<'a> {
    pub trigger: Trigger,
    /// Version that last wrote the data (`last-version.txt`); `None` when it was never recorded.
    pub data_version: Option<&'a str>,
    /// Version making the backup.
    pub app_version: &'a str,
    /// Version being moved to, when this is about an update.
    pub to_version: Option<&'a str>,
}

/// A complete backup on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Backup {
    /// Folder name, unique in the backup folder.
    pub id: String,
    pub path: PathBuf,
    pub created: DateTime<Local>,
    pub trigger: Trigger,
    pub data_version: Option<String>,
    pub app_version: String,
    pub to_version: Option<String>,
    /// Files under `data\`.
    pub files: usize,
    pub bytes: u64,
    /// Keys sealed in `keys.dpapi`.
    pub keys: usize,
    /// Keys that exist but could not be read when the backup was made.
    pub keys_unreadable: usize,
    /// The account list was damaged, so nobody knows which accounts had a key: theirs are not in
    /// this backup, and not counted in `keys_unreadable` either.
    pub accounts_damaged: bool,
}

/// What a restore did.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreReport {
    pub restored: Backup,
    /// The state that was replaced; restoring it undoes this restore.
    pub undo: Backup,
    pub keys_restored: usize,
    /// Keys in the backup that this Windows user could not open or save.
    pub keys_failed: usize,
}

/// Default backup folder: `%LOCALAPPDATA%\UsageDeck Backups`.
pub fn default_backup_root() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join(BACKUP_FOLDER))
}

/// True when `data_dir` holds anything worth backing up (more than `last-version.txt` and
/// leftover temp files). A folder that is there but cannot be read counts as data.
pub fn has_data(data_dir: &Path) -> bool {
    match walk(data_dir) {
        Ok(files) => files.iter().any(|f| !same_file(f, LAST_VERSION_FILE)),
        Err(_) => true,
    }
}

/// Copy the whole data folder and the saved API keys into a new, verified backup, then [`prune`].
/// A key that cannot be read is counted in `keys_unreadable`, it does not fail the backup.
pub fn create(
    data_dir: &Path,
    root: &Path,
    vault: &dyn KeyVault,
    request: &BackupRequest<'_>,
) -> Result<Backup, BackupError> {
    create_with(data_dir, root, vault, request, &Plan::default())
}

/// Like [`create`], but gives up and leaves nothing behind once `cancelled` is set. Whoever sets it
/// goes on to change the data, so a backup finished after that would hold a mix of old and new.
pub fn create_unless(
    cancelled: &AtomicBool,
    data_dir: &Path,
    root: &Path,
    vault: &dyn KeyVault,
    request: &BackupRequest<'_>,
) -> Result<Backup, BackupError> {
    let plan = Plan {
        cancelled: Some(cancelled),
        ..Plan::default()
    };
    create_with(data_dir, root, vault, request, &plan)
}

/// Complete backups, newest first. Unreadable folders are skipped and logged.
pub fn list(root: &Path) -> Vec<Backup> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                log::warn!("backups: the backup folder cannot be read: {e}");
            }
            return Vec::new();
        }
    };
    let mut backups = Vec::new();
    for entry in entries.flatten() {
        let is_folder = entry.file_type().is_ok_and(|t| t.is_dir());
        let Some(id) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !is_folder || !starts_with_time(&id) {
            continue;
        }
        match load(root, &id) {
            Ok(backup) => backups.push(backup),
            Err(e) => log::warn!("backups: {id} skipped: {e}"),
        }
    }
    backups.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| b.id.cmp(&a.id)));
    backups
}

/// Re-read every file of a backup and compare it with the manifest.
pub fn verify(backup: &Backup) -> Result<(), BackupError> {
    check(&backup.path).map(|_| ())
}

/// Delete old automatic backups. Kept: every manual one, the newest [`KEEP_AUTOMATIC`] automatic
/// ones, and every [`way_back`]. Returns how many were deleted.
pub fn prune(root: &Path) -> usize {
    prune_except(root, &[])
}

/// Ids of the backups that stay however many came after them, so that no version is out of reach:
/// - per major version, the one with the highest `data_version` (a clock that was wrong when it
///   was made does not matter);
/// - per major version, the newest one made for the move to a higher major version (the user may
///   have gone back since and kept the newer data, which then counts as the older version's);
/// - the newest one of each minor version, for the [`KEEP_MINORS`] minor versions seen last.
///
/// An undo backup is never offered as the way back, so it cannot stand in for one.
pub fn way_back(newest_first: &[Backup]) -> HashSet<&str> {
    let mut keep = HashSet::new();
    let mut majors: HashMap<Option<u64>, &Backup> = HashMap::new();
    let mut moved_up = HashSet::new();
    let mut minors = HashSet::new();
    for backup in newest_first {
        if backup.trigger == Trigger::BeforeRestore {
            continue;
        }
        let version = data_version_of(backup);
        let highest = majors.entry(version.map(|v| v.major)).or_insert(backup);
        if version > data_version_of(highest) {
            *highest = backup;
        }
        let Some(v) = version else { continue };
        let to = version_in(backup.to_version.as_deref());
        let moves_up = to.is_some_and(|to| to.major > v.major) && moved_up.insert(v.major);
        let of_minor = minors.len() < KEEP_MINORS && minors.insert((v.major, v.minor));
        if moves_up || of_minor {
            keep.insert(backup.id.as_str());
        }
    }
    keep.extend(majors.into_values().map(|b| b.id.as_str()));
    keep
}

/// Whether a start of `current` must make a backup first: the version changed since the last
/// start, or no backup made by or for `current` exists yet (an earlier attempt failed). False
/// without data, and false when the version handing over made one for this very update moments ago
/// and nothing changed since.
pub fn needs_startup_backup(
    data_dir: &Path,
    backups: &[Backup],
    vault: &dyn KeyVault,
    data_version: Option<&str>,
    current: &str,
    now: DateTime<Local>,
) -> bool {
    let current = clean_version(current);
    let data_version = data_version.and_then(clean_version);
    let handed_over = backups.iter().any(|b| {
        let age = now.signed_duration_since(b.created);
        b.trigger == Trigger::BeforeUpdate
            && b.to_version.as_deref().and_then(clean_version) == current
            && b.data_version.as_deref().and_then(clean_version) == data_version
            && age >= TimeDelta::zero()
            && age <= TimeDelta::minutes(HANDOVER_MINUTES)
            && still_holds(b, data_dir, vault)
    });
    let changed = data_version != current;
    let made_for_current = backups.iter().any(|b| {
        clean_version(&b.app_version) == current
            || (b.trigger == Trigger::BeforeUpdate
                && b.to_version.as_deref().and_then(clean_version) == current)
    });
    !handed_over && (changed || !made_for_current) && has_data(data_dir)
}

/// Whether the data folder and the saved keys are exactly what `backup` holds. When that cannot be
/// told for sure: no.
fn still_holds(backup: &Backup, data_dir: &Path, vault: &dyn KeyVault) -> bool {
    let (Ok(manifest), Ok(files)) = (read_manifest(&backup.path), walk(data_dir)) else {
        return false;
    };
    let same_files = files.len() == manifest.files.len()
        && manifest
            .files
            .iter()
            .all(|f| read_entry(data_dir, f).is_ok());
    if !same_files || manifest.keys_unreadable > 0 || manifest.accounts_damaged {
        return false;
    }
    let (Some(saved), Some(mut users)) = (
        open_keys(&backup.path, &manifest),
        account_users(&backup.path.join(DATA_FOLDER)),
    ) else {
        return false;
    };
    users.insert(CURSOR_API_KEY_USER.to_string());
    users.iter().all(|user| {
        let then = saved.iter().find(|k| k.user == *user).map(|k| &k.key);
        let now = vault.get_checked(user).map(|key| key.map(Secret));
        now.is_ok_and(|now| now.as_ref().filter(|key| !key.0.is_empty()) == then)
    })
}

/// The backup to offer after going back from a newer version: the newest one whose data was last
/// written by `current` or an older version (a missing `data_version` counts as older).
/// [`Trigger::BeforeRestore`] backups are not offered.
pub fn best_for_downgrade(backups: &[Backup], current: Version) -> Option<&Backup> {
    backups
        .iter()
        .filter(|b| b.trigger != Trigger::BeforeRestore)
        .filter(|b| data_version_of(b).is_none_or(|v| v <= current))
        .min_by_key(|b| std::cmp::Reverse(b.created))
}

/// Put `id` back: verify it, back up the current state ([`Trigger::BeforeRestore`]), replace the
/// data files and keys. Files and keys the backup does not have are removed (they are in the undo
/// backup; a key that is not in there stays, and so do all when the backup could not read some).
/// `last-version.txt` and `update-hold.json` are left alone. If replacing fails halfway, the state
/// from before is put back and the error returned; only [`BackupError::HalfRestored`] means that
/// the data was changed.
pub fn restore(
    data_dir: &Path,
    root: &Path,
    vault: &dyn KeyVault,
    id: &str,
    app_version: &str,
) -> Result<RestoreReport, BackupError> {
    restore_with(data_dir, root, vault, id, app_version, dpapi_protect)
}

/// Ask the next start to restore `id`. Fails when `id` is not a complete, undamaged backup, so
/// the user hears about it before the app restarts.
pub fn request_restore(root: &Path, id: &str) -> Result<(), BackupError> {
    let backup = find(root, id)?;
    verify(&backup)?;
    let request = RestoreRequest { id: backup.id };
    write_file_atomic(&root.join(REQUEST_FILE), &serde_json::to_vec(&request)?)?;
    Ok(())
}

/// The requested backup id, if any. The request is gone afterwards, whatever happens next, so a
/// failing restore can never loop.
pub fn take_restore_request(root: &Path) -> Option<String> {
    let file = root.join(REQUEST_FILE);
    let text = match read_if_there(&file) {
        Ok(None) => return None,
        Ok(Some(text)) => Some(text),
        Err(e) => {
            log::warn!("restore request: cannot be read: {e}");
            None
        }
    };
    // Whoever deletes the file owns the request. If it cannot be deleted, not restoring is the
    // smaller harm: honouring it would restore again at every start.
    if let Err(e) = retry_busy(|| std::fs::remove_file(&file)) {
        if e.kind() != io::ErrorKind::NotFound {
            log::warn!("restore request: ignored, it cannot be deleted: {e}");
            let _ = std::fs::write(&file, b"");
        }
        return None;
    }
    let id = requested_id(&text?);
    if id.is_none() {
        log::warn!("restore request: ignored, it does not name a backup");
    }
    id
}

#[derive(Serialize, Deserialize)]
struct RestoreRequest {
    id: String,
}

fn requested_id(text: &[u8]) -> Option<String> {
    let request: RestoreRequest = serde_json::from_slice(text).ok()?;
    Some(request.id).filter(|id| is_plain_id(id))
}

// ---- manifest -------------------------------------------------------------------------------

/// One file of a backup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    /// Relative, with `/`.
    path: String,
    size: u64,
    sha256: String,
}

impl Entry {
    fn of(path: &str, bytes: &[u8]) -> Self {
        Self {
            path: path.to_string(),
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    format: u64,
    created: DateTime<FixedOffset>,
    trigger: Trigger,
    #[serde(default)]
    data_version: Option<String>,
    app_version: String,
    #[serde(default)]
    to_version: Option<String>,
    /// Everything under `data\`.
    files: Vec<Entry>,
    #[serde(default)]
    keys: usize,
    #[serde(default)]
    keys_unreadable: usize,
    /// Vault users that were looked up and had no key, as [`user_hash`]: a restore deletes a key
    /// they have by then.
    #[serde(default)]
    keys_absent: Vec<String>,
    #[serde(default)]
    accounts_damaged: bool,
    /// `keys.dpapi`, when there are any keys.
    #[serde(default)]
    keys_file: Option<Entry>,
}

impl Manifest {
    /// Folder name of this backup, before a `-2` for a second one in the same second.
    fn base_id(&self) -> String {
        let time = self.created.format(ID_TIME);
        match self.data_version.as_deref().and_then(clean_version) {
            Some(version) => format!("{time}_v{version}"),
            None => format!("{time}_unknown"),
        }
    }

    /// Whether a folder called `id` is this backup under the name it was given. A renamed folder
    /// or a "- Copy" is the user's own business: neither offered nor ever pruned.
    fn is_named(&self, id: &str) -> bool {
        let base = self.base_id();
        id == base
            || id
                .strip_prefix(&base)
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }

    fn describe(&self, root: &Path, id: String) -> Backup {
        Backup {
            path: root.join(&id),
            id,
            created: self.created.with_timezone(&Local),
            trigger: self.trigger,
            data_version: self.data_version.clone(),
            app_version: self.app_version.clone(),
            to_version: self.to_version.clone(),
            files: self.files.len(),
            bytes: self.files.iter().fold(0, |n, f| n.saturating_add(f.size)),
            keys: self.keys,
            keys_unreadable: self.keys_unreadable,
            accounts_damaged: self.accounts_damaged,
        }
    }

    /// The files a restore writes: all but the two that must never come back.
    fn restorable(&self) -> impl Iterator<Item = &Entry> {
        self.files
            .iter()
            .filter(|f| !same_file(&f.path, LAST_VERSION_FILE) && !same_file(&f.path, HOLD_FILE))
    }
}

const ID_TIME: &str = "%Y-%m-%d_%H-%M-%S";

/// The manifest in `folder`, with every path in it checked: it is a file on disk, so it is not
/// trusted to stay inside `data\`.
fn read_manifest(folder: &Path) -> Result<Manifest, BackupError> {
    let damaged = |why: String| Err(BackupError::Damaged(why));
    let Some(text) = read_if_there(&folder.join(MANIFEST_FILE))? else {
        return damaged(format!("{MANIFEST_FILE} is missing"));
    };
    let value: Value = serde_json::from_slice(&text)?;
    match value["format"].as_u64() {
        Some(FORMAT) => {}
        Some(n) if n > FORMAT => {
            return damaged(format!("made by a newer UsageDeck (format {n})"));
        }
        _ => return damaged(format!("{MANIFEST_FILE} has no known format")),
    }
    let manifest: Manifest = serde_json::from_value(value)?;
    let mut seen = HashSet::new();
    for file in &manifest.files {
        if !is_plain_path(&file.path) {
            return damaged(format!("{:?} is not a path inside a backup", file.path));
        }
        if !seen.insert(file.path.to_lowercase()) {
            return damaged(format!("{} is listed twice", file.path));
        }
    }
    let keys_file_fits = match &manifest.keys_file {
        Some(file) => file.path == KEYS_FILE && manifest.keys > 0,
        None => manifest.keys == 0,
    };
    if !keys_file_fits {
        return damaged(format!("{MANIFEST_FILE} is not clear about the keys"));
    }
    Ok(manifest)
}

/// Compare every file in `folder` with its manifest, and return the manifest.
fn check(folder: &Path) -> Result<Manifest, BackupError> {
    let manifest = read_manifest(folder)?;
    let data = folder.join(DATA_FOLDER);
    for file in &manifest.files {
        read_entry(&data, file)?;
    }
    if let Some(file) = &manifest.keys_file {
        read_entry(folder, file)?;
    }
    Ok(manifest)
}

/// The bytes of `entry` below `folder`, but only if they are the ones the manifest promises.
fn read_entry(folder: &Path, entry: &Entry) -> Result<Vec<u8>, BackupError> {
    let path = &entry.path;
    let Some(bytes) = read_if_there(&native(folder, path)).map_err(|e| with_context(path, e))?
    else {
        return Err(BackupError::Damaged(format!("{path} is missing")));
    };
    if bytes.len() as u64 != entry.size {
        return Err(BackupError::Damaged(format!(
            "{path} has {} bytes, expected {}",
            bytes.len(),
            entry.size
        )));
    }
    if sha256_hex(&bytes) != entry.sha256 {
        return Err(BackupError::Damaged(format!("{path} was changed")));
    }
    Ok(bytes)
}

/// The backup in the folder `id`. `id` can come from a file, so it is checked first.
fn find(root: &Path, id: &str) -> Result<Backup, BackupError> {
    let is_folder = is_plain_id(id)
        && std::fs::symlink_metadata(root.join(id)).is_ok_and(|m| m.file_type().is_dir());
    if !is_folder {
        let shown = id.chars().filter(|c| !c.is_control()).take(80).collect();
        return Err(BackupError::NotFound(shown));
    }
    load(root, id)
}

fn load(root: &Path, id: &str) -> Result<Backup, BackupError> {
    let manifest = read_manifest(&root.join(id))?;
    if !manifest.is_named(id) {
        return Err(BackupError::NotFound(format!(
            "{id} (the folder was renamed or copied)"
        )));
    }
    Ok(manifest.describe(root, id.to_string()))
}

// ---- making a backup ------------------------------------------------------------------------

type Seal = fn(&[u8]) -> Option<Vec<u8>>;

/// What [`create`] leaves at its defaults.
struct Plan<'a> {
    now: DateTime<Local>,
    seal: Seal,
    /// Vault users to save besides the ones `accounts.json` names.
    extra_users: &'a [String],
    /// A backup that must survive the pruning afterwards.
    keep: Option<&'a str>,
    /// See [`create_unless`].
    cancelled: Option<&'a AtomicBool>,
}

impl Plan<'_> {
    fn check_cancelled(&self) -> Result<(), BackupError> {
        match self.cancelled {
            Some(flag) if flag.load(Ordering::SeqCst) => Err(BackupError::Cancelled),
            _ => Ok(()),
        }
    }
}

impl Default for Plan<'_> {
    fn default() -> Self {
        Self {
            now: Local::now(),
            seal: dpapi_protect,
            extra_users: &[],
            keep: None,
            cancelled: None,
        }
    }
}

fn create_with(
    data_dir: &Path,
    root: &Path,
    vault: &dyn KeyVault,
    request: &BackupRequest<'_>,
    plan: &Plan<'_>,
) -> Result<Backup, BackupError> {
    std::fs::create_dir_all(root)?;
    remove_stale_partials(root);
    let partial = root.join(partial_name(unix_secs()));
    let made = fill(&partial, data_dir, vault, request, plan)
        .and_then(|manifest| Ok((publish(root, &partial, &manifest, plan)?, manifest)));
    let (id, manifest) = match made {
        Ok(made) => made,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&partial);
            return Err(e);
        }
    };
    let backup = manifest.describe(root, id);
    log::info!(
        "backup {}: {} files, {} bytes, {} keys ({} unreadable{})",
        backup.id,
        backup.files,
        backup.bytes,
        backup.keys,
        backup.keys_unreadable,
        if backup.accounts_damaged {
            ", those of the accounts could not be looked up"
        } else {
            ""
        }
    );
    // The new one is named too: with a clock that was once ahead it need not be the newest.
    let keep: Vec<&str> = plan.keep.into_iter().chain([backup.id.as_str()]).collect();
    prune_except(root, &keep);
    Ok(backup)
}

/// Write a whole backup into `partial`, then read it back from disk and check it.
fn fill(
    partial: &Path,
    data_dir: &Path,
    vault: &dyn KeyVault,
    request: &BackupRequest<'_>,
    plan: &Plan<'_>,
) -> Result<Manifest, BackupError> {
    let data = partial.join(DATA_FOLDER);
    std::fs::create_dir_all(&data)?;
    let mut files: BTreeMap<String, Entry> = BTreeMap::new();
    // Look again after copying: a file renamed in the meantime (a corrupt one set aside, say) is
    // gone under its old name and only turns up in the next pass.
    for _ in 0..3 {
        let mut copied = false;
        for path in walk(data_dir)? {
            plan.check_cancelled()?;
            let name = path.to_lowercase();
            if files.contains_key(&name) {
                continue;
            }
            let read = read_if_there(&native(data_dir, &path));
            if let Some(bytes) = read.map_err(|e| with_context(&path, e))? {
                write_new(&native(&data, &path), &bytes).map_err(|e| with_context(&path, e))?;
                files.insert(name, Entry::of(&path, &bytes));
                copied = true;
            }
        }
        if !copied {
            break;
        }
    }
    let accounts = account_users(&data);
    let accounts_damaged = accounts.is_none();
    if accounts_damaged {
        log::warn!("backup: {ACCOUNTS_FILE} is damaged, its keys cannot be looked up");
    }
    let mut users = accounts.unwrap_or_default();
    users.insert(CURSOR_API_KEY_USER.to_string());
    users.extend(plan.extra_users.iter().cloned());
    let keys = save_keys(partial, &users, vault, plan.seal);
    let manifest = Manifest {
        format: FORMAT,
        created: plan.now.fixed_offset(),
        trigger: request.trigger,
        data_version: request.data_version.and_then(clean_version),
        app_version: clean_version(request.app_version).unwrap_or_default(),
        to_version: request.to_version.and_then(clean_version),
        files: files.into_values().collect(),
        keys: keys.saved,
        keys_unreadable: keys.unreadable,
        keys_absent: keys.absent,
        accounts_damaged,
        keys_file: keys.file,
    };
    write_new(
        &partial.join(MANIFEST_FILE),
        &serde_json::to_vec_pretty(&manifest)?,
    )?;
    if check(partial)? != manifest {
        return Err(BackupError::Damaged(format!(
            "{MANIFEST_FILE} did not read back as written"
        )));
    }
    Ok(manifest)
}

/// Give a finished backup its real name. Windows refuses to rename a folder while anything (a
/// virus scanner, usually) has a file in it open, so this waits a little longer than usual.
fn publish(
    root: &Path,
    partial: &Path,
    manifest: &Manifest,
    plan: &Plan<'_>,
) -> Result<String, BackupError> {
    let base = manifest.base_id();
    let taken = |id: &str| std::fs::symlink_metadata(root.join(id)).is_ok();
    let mut attempt: u64 = 0;
    loop {
        let id = std::iter::once(base.clone())
            .chain((2..).map(|n: u32| format!("{base}-{n}")))
            .find(|id| !taken(id))
            .unwrap_or_else(|| base.clone());
        // Everything was read before this, so what gets a name is from before any cancelling.
        plan.check_cancelled()?;
        match std::fs::rename(partial, root.join(&id)) {
            Ok(()) => return Ok(id),
            Err(e) if attempt >= 10 || !(is_busy(&e) || taken(&id)) => return Err(e.into()),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(50 * attempt));
            }
        }
    }
}

fn prune_except(root: &Path, keep: &[&str]) -> usize {
    // A backup made between the request and the restart must not cost the user the one they chose.
    let requested = read_if_there(&root.join(REQUEST_FILE)).ok().flatten();
    let requested = requested.and_then(|text| requested_id(&text));
    let mut automatic = list(root);
    automatic.retain(|b| b.trigger != Trigger::Manual);
    let way_back = way_back(&automatic);
    let mut deleted = 0;
    for backup in automatic.iter().skip(KEEP_AUTOMATIC) {
        let id = backup.id.as_str();
        if way_back.contains(id) || keep.contains(&id) || requested.as_deref() == Some(id) {
            continue;
        }
        match discard(root, backup) {
            Ok(()) => {
                log::info!("backup {}: deleted, newer ones exist", backup.id);
                deleted += 1;
            }
            Err(e) => log::warn!("backup {}: could not be deleted: {e}", backup.id),
        }
    }
    deleted
}

/// Delete a backup. Renamed first, so one that is only half deleted is never listed; what is left
/// of it goes with the stale partial folders.
fn discard(root: &Path, backup: &Backup) -> io::Result<()> {
    let away = root.join(partial_name(unix_secs()));
    retry_busy(|| std::fs::rename(&backup.path, &away))?;
    if let Err(e) = std::fs::remove_dir_all(&away) {
        log::info!("backup {}: leftovers will be deleted later: {e}", backup.id);
    }
    Ok(())
}

fn partial_name(secs: u64) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{PARTIAL_PREFIX}{secs}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn remove_stale_partials(root: &Path) {
    let now = unix_secs();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let started = name
            .to_str()
            .and_then(|n| n.strip_prefix(PARTIAL_PREFIX))
            .and_then(|rest| rest.split('-').next())
            .and_then(|secs| secs.parse::<u64>().ok());
        let stale = started.is_some_and(|s| now.saturating_sub(s) > STALE_PARTIAL_SECS);
        if stale && entry.file_type().is_ok_and(|t| t.is_dir()) {
            if let Err(e) = std::fs::remove_dir_all(entry.path()) {
                log::warn!("backups: an unfinished backup could not be deleted: {e}");
            }
        }
    }
}

// ---- keys -----------------------------------------------------------------------------------

/// A key in memory: cannot be printed, and wiped when dropped.
#[derive(PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
struct Secret(String);

impl Drop for Secret {
    fn drop(&mut self) {
        volatile_zeroize(&mut std::mem::take(&mut self.0).into_bytes());
    }
}

#[derive(Serialize, Deserialize)]
struct SavedKey {
    user: String,
    key: Secret,
}

/// What became of the keys while making a backup.
#[derive(Default)]
struct KeysOutcome {
    saved: usize,
    unreadable: usize,
    /// [`user_hash`] of everyone without a key.
    absent: Vec<String>,
    file: Option<Entry>,
}

/// The vault users of the accounts listed in the folder `data`. `None` when the list is damaged.
fn account_users(data: &Path) -> Option<BTreeSet<String>> {
    // Not `store::read_json`, which moves a damaged file aside.
    let text = match read_if_there(&data.join(ACCOUNTS_FILE)) {
        Ok(Some(text)) => text,
        Ok(None) => return Some(BTreeSet::new()),
        Err(_) => return None,
    };
    let text = text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&text);
    let Ok(Value::Array(rows)) = serde_json::from_slice(text) else {
        return None;
    };
    let emails = rows.iter().filter_map(|r| r.get("email")?.as_str());
    Some(emails.map(str::to_lowercase).collect())
}

/// Stands for a vault user in the manifest, which names no account.
fn user_hash(user: &str) -> String {
    sha256_hex(user.as_bytes())
}

/// Seal the keys of `users` into `folder`. Whatever goes wrong here only costs the keys, never
/// the backup of the files.
fn save_keys(
    folder: &Path,
    users: &BTreeSet<String>,
    vault: &dyn KeyVault,
    seal: Seal,
) -> KeysOutcome {
    let mut keys = Vec::new();
    let mut unreadable = 0;
    let mut absent = Vec::new();
    for user in users {
        match vault.get_checked(user) {
            Ok(Some(key)) if !key.is_empty() => keys.push(SavedKey {
                user: user.clone(),
                key: Secret(key),
            }),
            Ok(_) => absent.push(user_hash(user)),
            // The error text stays out of the log: nothing promises that it is free of secrets.
            Err(_) => {
                log::warn!("backup: the key of [{}] cannot be read", log_id(user));
                unreadable += 1;
            }
        }
    }
    if keys.is_empty() {
        return KeysOutcome {
            unreadable,
            absent,
            ..Default::default()
        };
    }
    let path = folder.join(KEYS_FILE);
    let file = seal_keys(&keys, seal).and_then(|sealed| {
        let written = write_new(&path, &sealed).and_then(|()| std::fs::read(&path));
        written
            .is_ok_and(|on_disk| on_disk == sealed)
            .then(|| Entry::of(KEYS_FILE, &sealed))
    });
    if file.is_none() {
        log::warn!("backup: {} keys could not be sealed", keys.len());
        let _ = std::fs::remove_file(&path);
        return KeysOutcome {
            unreadable: unreadable + keys.len(),
            absent,
            ..Default::default()
        };
    }
    KeysOutcome {
        saved: keys.len(),
        unreadable,
        absent,
        file,
    }
}

/// One DPAPI blob with all keys, tried out before it is trusted.
fn seal_keys(keys: &[SavedKey], seal: Seal) -> Option<Vec<u8>> {
    // Room for every character escaped, so the buffer never moves and leaves a copy behind.
    let room: usize = keys
        .iter()
        .map(|k| 6 * (k.user.len() + k.key.0.len()) + 32)
        .sum();
    let mut plain = Vec::with_capacity(room + 32);
    let sealed = serde_json::to_writer(&mut plain, keys)
        .ok()
        .and_then(|()| seal(&plain))
        .filter(|sealed| {
            dpapi_unprotect(sealed).is_some_and(|mut opened| {
                let same = opened == plain;
                volatile_zeroize(&mut opened);
                same
            })
        });
    volatile_zeroize(&mut plain);
    sealed
}

/// The keys in a backup; `None` when there are some but this Windows user cannot open them. No
/// reason is given: a JSON error would quote what it stumbled over.
fn open_keys(folder: &Path, manifest: &Manifest) -> Option<Vec<SavedKey>> {
    let Some(file) = &manifest.keys_file else {
        return Some(Vec::new());
    };
    let mut plain = dpapi_unprotect(&read_entry(folder, file).ok()?)?;
    let keys = serde_json::from_slice(&plain).ok();
    volatile_zeroize(&mut plain);
    keys
}

// ---- restoring ------------------------------------------------------------------------------

fn restore_with(
    data_dir: &Path,
    root: &Path,
    vault: &dyn KeyVault,
    id: &str,
    app_version: &str,
    seal: Seal,
) -> Result<RestoreReport, BackupError> {
    let restored = find(root, id)?;
    let target = check(&restored.path)?;
    refuse_links(data_dir, &target)?;
    let keys = open_keys(&restored.path, &target);

    // Every key about to be replaced goes into the undo backup, also when `accounts.json` no
    // longer names its account (a lost account list is a likely reason to restore).
    let users: Vec<String> = keys.iter().flatten().map(|k| k.user.clone()).collect();
    let data_version = read_if_there(&data_dir.join(LAST_VERSION_FILE))
        .ok()
        .flatten()
        .map(|text| String::from_utf8_lossy(&text).into_owned());
    let request = BackupRequest {
        trigger: Trigger::BeforeRestore,
        data_version: data_version.as_deref(),
        app_version,
        to_version: None,
    };
    let plan = Plan {
        seal,
        extra_users: &users,
        keep: Some(id),
        ..Default::default()
    };
    let undo = create_with(data_dir, root, vault, &request, &plan)?;
    let before = read_manifest(&undo.path)?;

    if let Err(e) = switch_files(data_dir, &restored.path, &target, &before, OnError::Stop) {
        log::warn!("restore of {id} failed, putting the previous state back: {e}");
        return Err(
            match switch_files(data_dir, &undo.path, &before, &target, OnError::GoOn) {
                Ok(()) => e,
                Err(second) => {
                    log::warn!("restore of {id}: the previous state is incomplete: {second}");
                    BackupError::HalfRestored {
                        undo: undo.id,
                        why: format!("{e}; putting the previous state back failed too: {second}"),
                    }
                }
            },
        );
    }

    let (keys_restored, keys_failed) = match keys {
        Some(keys) => {
            let saved = open_keys(&undo.path, &before).unwrap_or_default();
            let accounts = account_users(&restored.path.join(DATA_FOLDER));
            remove_keys(vault, &target, &keys, accounts.as_ref(), &saved);
            restore_keys(vault, &keys, &saved)
        }
        None => {
            log::warn!("restore of {id}: Windows would not open the saved keys");
            (0, target.keys)
        }
    };
    log::info!(
        "restored {id}: {} files, {keys_restored} keys ({keys_failed} failed); undo is {}",
        restored.files,
        undo.id
    );
    Ok(RestoreReport {
        restored,
        undo,
        keys_restored,
        keys_failed,
    })
}

#[derive(Clone, Copy, PartialEq)]
enum OnError {
    Stop,
    /// Do as much as possible, then return the first error.
    GoOn,
}

/// One thing done to one file: (data folder, `data\` of the backup, file).
type Step = fn(&Path, &Path, &Entry) -> Result<(), BackupError>;

/// Turn the data folder from the state `old` describes into the one in the backup folder `new`:
/// write what differs, then remove what only `old` has. Nothing outside those two lists is ever
/// touched, and everything on them is in a backup.
fn switch_files(
    data_dir: &Path,
    new_folder: &Path,
    new: &Manifest,
    old: &Manifest,
    on_error: OnError,
) -> Result<(), BackupError> {
    let source = new_folder.join(DATA_FOLDER);
    let wanted: HashSet<String> = new.files.iter().map(|f| f.path.to_lowercase()).collect();
    // `x` cannot be written while there is an `x\y`, nor the other way round: a version that
    // turned a file into a folder must not block the way back. Those go first.
    let (in_the_way, extra): (Vec<&Entry>, Vec<&Entry>) = old
        .restorable()
        .filter(|f| !wanted.contains(&f.path.to_lowercase()))
        .partition(|f| {
            let path = f.path.to_lowercase();
            wanted
                .iter()
                .any(|w| is_below(w, &path) || is_below(&path, w))
        });
    let steps = (in_the_way.into_iter().map(|f| (f, remove_file as Step)))
        .chain(new.restorable().map(|f| (f, put_file as Step)))
        .chain(extra.into_iter().map(|f| (f, remove_file as Step)))
        // Last, a look at the result as a whole.
        .chain(new.restorable().map(|f| (f, check_file as Step)));

    let mut result = Ok(());
    for (file, step) in steps {
        if let Err(e) = step(data_dir, &source, file) {
            if on_error == OnError::Stop {
                return Err(e);
            }
            result = result.and(Err(e));
        }
    }
    result
}

fn put_file(data_dir: &Path, source: &Path, file: &Entry) -> Result<(), BackupError> {
    let bytes = read_entry(source, file)?;
    let target = native(data_dir, &file.path);
    if read_if_there(&target).is_ok_and(|now| now.as_ref() == Some(&bytes)) {
        return Ok(());
    }
    write_file_atomic(&target, &bytes).map_err(|e| with_context(&file.path, e))?;
    Ok(())
}

fn remove_file(data_dir: &Path, _source: &Path, file: &Entry) -> Result<(), BackupError> {
    let target = native(data_dir, &file.path);
    if !std::fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
        return Ok(());
    }
    match retry_busy(|| std::fs::remove_file(&target)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(with_context(&file.path, e).into());
        }
        _ => {}
    }
    // Folders this emptied; `remove_dir` leaves any other alone.
    for folder in target.ancestors().skip(1) {
        if folder == data_dir || std::fs::remove_dir(folder).is_err() {
            break;
        }
    }
    Ok(())
}

fn check_file(data_dir: &Path, _source: &Path, file: &Entry) -> Result<(), BackupError> {
    read_entry(data_dir, file).map(|_| ())
}

/// A backup never contains links (what they point at is not this app's), so writing through or
/// over one would change something the undo backup cannot bring back.
fn refuse_links(data_dir: &Path, manifest: &Manifest) -> Result<(), BackupError> {
    for file in manifest.restorable() {
        let mut path = data_dir.to_path_buf();
        for part in file.path.split('/') {
            path.push(part);
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                let why = format!("{} is a link in the data folder", file.path);
                return Err(io::Error::other(why).into());
            }
        }
    }
    Ok(())
}

/// Put `keys` into the vault and return (restored, failed). A different key that `undo` does not
/// hold, or one that cannot be read, is not overwritten: it would be gone for good.
fn restore_keys(vault: &dyn KeyVault, keys: &[SavedKey], undo: &[SavedKey]) -> (usize, usize) {
    let mut restored = 0;
    for saved in keys {
        let current = vault.get_checked(&saved.user).map(|k| k.map(Secret));
        let done = match &current {
            Ok(Some(key)) if *key == saved.key => true,
            Ok(Some(key))
                if !key.0.is_empty()
                    && !undo.iter().any(|u| u.user == saved.user && u.key == *key) =>
            {
                false
            }
            Ok(_) => vault.set(&saved.user, &saved.key.0).is_ok(),
            Err(_) => false,
        };
        if done {
            restored += 1;
        } else {
            log::warn!(
                "restore: the key of [{}] was not saved",
                log_id(&saved.user)
            );
        }
    }
    (restored, keys.len() - restored)
}

/// Delete the keys that the state being restored did not have. `undo` is what the backup of the
/// replaced state really holds: only a key found there, with the very value it has now, is deleted,
/// so undoing the restore brings it back.
fn remove_keys(
    vault: &dyn KeyVault,
    target: &Manifest,
    keys: &[SavedKey],
    accounts: Option<&BTreeSet<String>>,
    undo: &[SavedKey],
) {
    if target.keys_unreadable > 0 {
        return;
    }
    for saved in undo {
        let user = &saved.user;
        // Without its account, a key was no part of that state. The Cursor key has no account.
        let no_account =
            user != CURSOR_API_KEY_USER && accounts.is_some_and(|listed| !listed.contains(user));
        let had_none = no_account || target.keys_absent.contains(&user_hash(user));
        if !had_none || keys.iter().any(|k| k.user == *user) {
            continue;
        }
        let current = vault.get_checked(user).map(|k| k.map(Secret));
        let in_undo = current.is_ok_and(|now| now.as_ref() == Some(&saved.key));
        if !in_undo || vault.delete(user).is_err() {
            log::warn!("restore: the key of [{}] was not deleted", log_id(user));
        }
    }
}

// ---- files, names and versions --------------------------------------------------------------

/// Every file below `dir` a backup holds, relative with `/`: no links, no leftover temp files,
/// not the update hold. A folder that does not exist is empty.
fn walk(dir: &Path) -> io::Result<Vec<String>> {
    let mut files = Vec::new();
    let mut folders = vec![String::new()];
    while let Some(folder) = folders.pop() {
        let entries = match retry_busy(|| std::fs::read_dir(native(dir, &folder))) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(with_context(&format!("data folder {folder:?}"), e)),
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = entry.file_name();
            let path = match folder.as_str() {
                "" => name.to_string_lossy().into_owned(),
                _ => format!("{folder}/{}", name.to_string_lossy()),
            };
            // `is_symlink` covers junctions too. Files that merely live elsewhere on the disk
            // (deduplicated, compressed, in the cloud) read like any other and are copied.
            if kind.is_symlink() || name.to_str().is_none() || !is_plain_path(&path) {
                log::warn!("backup: {path:?} is not a regular file, left out");
            } else if kind.is_dir() {
                folders.push(path);
            } else if !path.to_ascii_lowercase().ends_with(".tmp") && !same_file(&path, HOLD_FILE) {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

/// `relative` (with `/`) below `dir`.
fn native(dir: &Path, relative: &str) -> PathBuf {
    let mut path = dir.to_path_buf();
    path.extend(relative.split('/').filter(|part| !part.is_empty()));
    path
}

/// File names compare like Windows compares them.
fn same_file(path: &str, name: &str) -> bool {
    path.eq_ignore_ascii_case(name)
}

/// Whether the relative path `path` is somewhere inside the folder `folder`.
fn is_below(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// A relative path that stays below the folder it is joined to.
fn is_plain_path(path: &str) -> bool {
    path.split('/').all(is_plain_name)
}

/// One folder or file name with no other meaning to Windows: not `..`, a drive, a stream, a
/// device, or a name it would silently trim into another one.
fn is_plain_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let is_device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|port| {
            stem.strip_prefix(port)
                .is_some_and(|n| n.chars().count() == 1 && n.chars().all(char::is_numeric))
        });
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
        && !is_device
}

/// A name a backup folder can have; [`load`] then checks that it is the right one.
fn is_plain_id(id: &str) -> bool {
    is_plain_name(id) && starts_with_time(id)
}

fn starts_with_time(id: &str) -> bool {
    id.get(..19)
        .is_some_and(|time| NaiveDateTime::parse_from_str(time, ID_TIME).is_ok())
}

/// A version as it may appear in a folder name and a manifest. It can come from a file on disk
/// that holds anything at all.
fn clean_version(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let bare = raw.strip_prefix(['v', 'V']).unwrap_or(raw);
    let clean: String = bare
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || ".-+".contains(*c))
        .take(32)
        .collect();
    let clean = clean.trim_matches('.');
    (!clean.is_empty()).then(|| clean.to_string())
}

/// The version that last wrote a backup's data.
fn data_version_of(backup: &Backup) -> Option<Version> {
    version_in(backup.data_version.as_deref())
}

/// A version from a manifest, without a pre-release suffix.
fn version_in(raw: Option<&str>) -> Option<Version> {
    let version = clean_version(raw?)?;
    version.split(['-', '+']).next()?.parse().ok()
}

/// The file's bytes, or `None` when it does not exist (any more).
fn read_if_there(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match retry_busy(|| std::fs::read(path)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Write a file that must not exist yet, all the way to the disk.
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Try again for a moment while something else has the file open, as `write_file_atomic` does.
pub fn retry_busy<T>(mut action: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut attempt: u64 = 0;
    loop {
        match action() {
            Err(e) if attempt < 5 && is_busy(&e) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(25 * attempt));
            }
            result => return result,
        }
    }
}

/// Access denied (5), sharing violation (32), lock violation (33).
fn is_busy(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

fn with_context(what: &str, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{read_json_untouched, MemoryVault, StoreError, SETTINGS_FILE};
    use crate::updater::hold;
    use serde_json::json;

    const KEY_A: &str = "oc_sk_000000000000_first-made-up-key";
    const KEY_CURSOR: &str = "key_made-up-cursor-\"quoted\"-key";

    /// A data folder, a backup folder and a vault, deleted when dropped.
    struct Fixture {
        base: PathBuf,
        data: PathBuf,
        root: PathBuf,
        vault: MemoryVault,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    impl Fixture {
        fn empty(tag: &str) -> Self {
            let base = std::env::temp_dir().join(format!(
                "usagedeck-backup-{tag}-{}-{}",
                std::process::id(),
                unix_secs()
            ));
            let _ = std::fs::remove_dir_all(&base);
            let data = base.join("com.usagedeck.app");
            std::fs::create_dir_all(&data).unwrap();
            Self {
                data,
                root: base.join(BACKUP_FOLDER),
                base,
                vault: MemoryVault::default(),
            }
        }

        /// Settings, two accounts (one with a key), a subfolder and a Cursor key.
        fn new(tag: &str) -> Self {
            let f = Self::empty(tag);
            f.write(SETTINGS_FILE, br#"{"theme":"dark"}"#);
            f.write(
                ACCOUNTS_FILE,
                br#"[{"email":"First@x.com"},{"email":"nokey@x.com"}]"#,
            );
            f.write("usage-history.jsonl", b"{\"t\":1}\n{\"t\":2}\n");
            f.write("sub/deeper/blob.bin", &[0, 159, 146, 150, 13, 10, 0]);
            f.write("sub/empty.txt", b"");
            f.write(LAST_VERSION_FILE, b"2.16.13");
            f.vault.set("first@x.com", KEY_A).unwrap();
            f.vault.set(CURSOR_API_KEY_USER, KEY_CURSOR).unwrap();
            f
        }

        fn write(&self, path: &str, bytes: &[u8]) {
            let file = native(&self.data, path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }

        fn create(&self, trigger: Trigger) -> Backup {
            create(&self.data, &self.root, &self.vault, &request(trigger)).unwrap()
        }

        /// A backup made at `now` of data last written by `data_version`.
        fn create_at(
            &self,
            trigger: Trigger,
            data_version: Option<&str>,
            to_version: Option<&str>,
            now: DateTime<Local>,
        ) -> Backup {
            let request = BackupRequest {
                trigger,
                data_version,
                app_version: data_version.unwrap_or("2.17.0"),
                to_version,
            };
            let plan = Plan {
                now,
                ..Default::default()
            };
            create_with(&self.data, &self.root, &self.vault, &request, &plan).unwrap()
        }

        fn restore(&self, id: &str) -> Result<RestoreReport, BackupError> {
            restore(&self.data, &self.root, &self.vault, id, "2.17.0")
        }

        fn data_files(&self) -> BTreeMap<String, Vec<u8>> {
            snapshot(&self.data)
        }

        fn ids(&self) -> Vec<String> {
            list(&self.root).into_iter().map(|b| b.id).collect()
        }

        /// Change the manifest of `backup` by hand.
        fn edit_manifest(&self, backup: &Backup, change: impl FnOnce(&mut Value)) {
            let file = backup.path.join(MANIFEST_FILE);
            let mut manifest = read_json_untouched(&file).unwrap();
            change(&mut manifest);
            std::fs::write(file, manifest.to_string()).unwrap();
        }
    }

    fn request(trigger: Trigger) -> BackupRequest<'static> {
        BackupRequest {
            trigger,
            data_version: Some("2.16.13"),
            app_version: "2.17.0",
            to_version: None,
        }
    }

    /// Every file below `dir`, nothing left out, unlike `walk`.
    fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut folders = vec![dir.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let name = path.strip_prefix(dir).unwrap().to_string_lossy();
                    files.insert(name.replace('\\', "/"), std::fs::read(&path).unwrap());
                }
            }
        }
        files
    }

    fn contains(bytes: &[u8], needle: &[u8]) -> bool {
        bytes.windows(needle.len()).any(|w| w == needle)
    }

    fn minutes_ago(minutes: i64) -> DateTime<Local> {
        Local::now() - TimeDelta::minutes(minutes)
    }

    fn v(text: &str) -> Version {
        text.parse().unwrap()
    }

    /// A vault that knows `users` but fails to read or write their keys.
    struct BrokenVault {
        inner: MemoryVault,
        reads: bool,
        writes: bool,
    }

    impl KeyVault for BrokenVault {
        fn get(&self, user: &str) -> Option<String> {
            self.inner.get(user)
        }
        fn get_checked(&self, user: &str) -> Result<Option<String>, StoreError> {
            if self.reads {
                Ok(self.inner.get(user))
            } else {
                Err(StoreError::Vault(format!("cannot read {KEY_A}")))
            }
        }
        fn set(&self, user: &str, key: &str) -> Result<(), StoreError> {
            if self.writes {
                self.inner.set(user, key)
            } else {
                Err(StoreError::Vault(format!("cannot write {key}")))
            }
        }
        fn delete(&self, user: &str) -> Result<(), StoreError> {
            self.inner.delete(user)
        }
    }

    // -- making backups --

    #[test]
    fn round_trip_is_byte_for_byte() {
        let f = Fixture::new("round-trip");
        let before = f.data_files();
        let backup = f.create(Trigger::Manual);

        assert_eq!(f.data_files(), before);
        assert_eq!(snapshot(&backup.path.join(DATA_FOLDER)), before);
        assert_eq!(list(&f.root), std::slice::from_ref(&backup));
        verify(&backup).unwrap();
        assert!(backup.id.ends_with("_v2.16.13"), "{}", backup.id);
        assert_eq!(backup.path, f.root.join(&backup.id));
        assert_eq!(backup.files, before.len());
        assert_eq!(
            backup.bytes,
            before.values().map(|b| b.len() as u64).sum::<u64>()
        );
        assert_eq!(backup.data_version.as_deref(), Some("2.16.13"));
        assert_eq!(backup.app_version, "2.17.0");

        f.write(SETTINGS_FILE, b"ruined");
        f.write("sub/deeper/blob.bin", b"ruined too");
        std::fs::remove_file(f.data.join("usage-history.jsonl")).unwrap();
        let report = f.restore(&backup.id).unwrap();
        assert_eq!(f.data_files(), before);
        assert_eq!(report.restored, backup);
        assert_eq!(report.undo.trigger, Trigger::BeforeRestore);
        assert_eq!(report.undo.data_version.as_deref(), Some("2.16.13"));
    }

    #[test]
    fn temp_files_and_the_hold_are_left_out() {
        let f = Fixture::new("left-out");
        f.write("settings.json.123.0000abcd0.tmp", b"half a file");
        hold::set(
            &f.data,
            &hold::UpdateHold {
                went_back_from: Some("3.0.0".into()),
            },
        )
        .unwrap();
        let backup = f.create(Trigger::Manual);
        let copied = snapshot(&backup.path.join(DATA_FOLDER));
        assert!(!copied.contains_key("settings.json.123.0000abcd0.tmp"));
        assert!(!copied.contains_key(hold::HOLD_FILE));
        assert!(copied.contains_key(LAST_VERSION_FILE));
    }

    #[test]
    fn links_are_neither_copied_nor_written_through() {
        use std::os::windows::fs::symlink_file;
        let f = Fixture::new("links");
        let backup = f.create(Trigger::Manual);
        let elsewhere = f.base.join("elsewhere.json");
        std::fs::write(&elsewhere, b"not ours").unwrap();
        let settings = f.data.join(SETTINGS_FILE);
        std::fs::remove_file(&settings).unwrap();
        // Needs a privilege, and Wine only pretends to do it.
        let linked = symlink_file(&elsewhere, &settings).is_ok()
            && std::fs::symlink_metadata(&settings).is_ok_and(|m| m.is_symlink());
        if !linked {
            return;
        }
        assert!(!walk(&f.data).unwrap().contains(&SETTINGS_FILE.to_string()));
        assert!(f.restore(&backup.id).is_err());
        assert_eq!(std::fs::read(&elsewhere).unwrap(), b"not ours");
        assert_eq!(f.ids().len(), 1, "refused before anything was done");
    }

    #[test]
    fn a_backup_leaves_the_data_folder_untouched_even_when_corrupt() {
        let f = Fixture::new("corrupt");
        f.write(ACCOUNTS_FILE, b"[{\"email\": \"first@x.com\"}, trunc");
        f.write(SETTINGS_FILE, b"");
        let before = f.data_files();
        let backup = f.create(Trigger::Manual);
        assert_eq!(f.data_files(), before);
        assert_eq!(snapshot(&backup.path.join(DATA_FOLDER)), before);
        assert_eq!(backup.keys, 1, "the Cursor key needs no account list");
        assert!(backup.accounts_damaged, "the other key is missing");
        assert_eq!(list(&f.root), [backup], "read back from the manifest");

        // without accounts there is nothing to miss
        std::fs::remove_file(f.data.join(ACCOUNTS_FILE)).unwrap();
        assert!(!f.create(Trigger::Manual).accounts_damaged);
    }

    #[test]
    fn an_account_list_saved_by_an_editor_still_gives_its_keys() {
        let f = Fixture::new("bom");
        f.write(
            ACCOUNTS_FILE,
            b"\xef\xbb\xbf[{\"email\":\"FIRST@x.com\"}, {}]",
        );
        assert_eq!(f.create(Trigger::Manual).keys, 2);
    }

    #[test]
    fn a_backup_next_to_live_writers_is_consistent() {
        let f = Fixture::new("live");
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let text = format!("{{\"n\":{n},\"pad\":\"{}\"}}", "x".repeat(n % 5000));
                    let _ = write_file_atomic(&f.data.join(SETTINGS_FILE), text.as_bytes());
                    let _ = std::fs::write(f.data.join("comes-and-goes.json"), &text);
                    let _ = std::fs::remove_file(f.data.join("comes-and-goes.json"));
                }
            });
            let made: Vec<_> = (0..8)
                .map(|_| create(&f.data, &f.root, &f.vault, &request(Trigger::Manual)))
                .collect();
            stop.store(true, Ordering::Relaxed);
            for backup in made {
                let backup = backup.unwrap();
                verify(&backup).unwrap();
                let settings = backup.path.join(DATA_FOLDER).join(SETTINGS_FILE);
                assert!(read_json_untouched(&settings).is_some());
            }
        });
    }

    #[test]
    fn an_empty_or_missing_data_folder_can_be_backed_up() {
        let f = Fixture::empty("nothing");
        assert_eq!(f.create(Trigger::Manual).files, 0);
        std::fs::remove_dir_all(&f.data).unwrap();
        let backup = f.create(Trigger::Manual);
        assert_eq!((backup.files, backup.keys), (0, 0));
        assert!(!backup.path.join(KEYS_FILE).exists());
        assert!(!f.data.exists());
    }

    #[test]
    fn two_backups_in_one_second_get_their_own_folders() {
        let f = Fixture::new("same-second");
        let now = Local::now();
        let ids: Vec<String> = (0..3)
            .map(|_| f.create_at(Trigger::Manual, Some("2.16.13"), None, now).id)
            .collect();
        let base = format!("{}_v2.16.13", now.format("%Y-%m-%d_%H-%M-%S"));
        assert_eq!(
            ids,
            [base.clone(), format!("{base}-2"), format!("{base}-3")]
        );
        assert_eq!(f.ids().len(), 3);
        for backup in list(&f.root) {
            verify(&backup).unwrap();
        }
    }

    #[test]
    fn a_failed_backup_leaves_nothing_behind() {
        let f = Fixture::new("failed");
        // a data "folder" that is a file cannot be listed
        let file = f.data.join(SETTINGS_FILE);
        assert!(create(&file, &f.root, &f.vault, &request(Trigger::Manual)).is_err());
        assert_eq!(std::fs::read_dir(&f.root).unwrap().count(), 0);
        assert_eq!(f.ids(), [""; 0]);
    }

    /// Notes whether it was asked for a key, and cancels the backup when it is.
    struct CancellingVault {
        cancelled: AtomicBool,
        asked: AtomicBool,
    }

    impl KeyVault for CancellingVault {
        fn get(&self, _: &str) -> Option<String> {
            self.asked.store(true, Ordering::SeqCst);
            self.cancelled.store(true, Ordering::SeqCst);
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
    fn a_cancelled_backup_is_never_listed_and_leaves_nothing_behind() {
        let f = Fixture::new("cancelled");
        // Before the first file, and after the last one: the keys are read once all are copied.
        for (at_once, asked) in [(true, false), (false, true)] {
            let vault = CancellingVault {
                cancelled: AtomicBool::new(at_once),
                asked: AtomicBool::new(false),
            };
            let request = request(Trigger::VersionChange);
            let made = create_unless(&vault.cancelled, &f.data, &f.root, &vault, &request);
            assert!(matches!(made, Err(BackupError::Cancelled)), "{made:?}");
            assert_eq!(vault.asked.load(Ordering::SeqCst), asked);
            assert_eq!(std::fs::read_dir(&f.root).unwrap().count(), 0);
        }
        let request = request(Trigger::VersionChange);
        let going = AtomicBool::new(false);
        let made = create_unless(&going, &f.data, &f.root, &f.vault, &request).unwrap();
        assert_eq!(list(&f.root), [made]);
    }

    #[test]
    fn only_stale_partial_folders_are_cleaned_up() {
        let f = Fixture::new("partials");
        let folder = |name: &str| {
            let path = f.root.join(name);
            std::fs::create_dir_all(path.join(DATA_FOLDER)).unwrap();
            path
        };
        let stale = folder(&partial_name(unix_secs() - 2 * STALE_PARTIAL_SECS));
        let running = folder(&partial_name(unix_secs() - 60));
        let other = folder(".partial-notes");
        f.create(Trigger::Manual);
        assert!(!stale.exists());
        assert!(running.exists());
        assert!(other.exists());
        assert_eq!(f.ids().len(), 1);
    }

    #[test]
    fn versions_from_disk_cannot_shape_the_folder_name() {
        let f = Fixture::new("version-names");
        for (raw, suffix) in [
            (Some("v2.17.0-alpha.1\r\n"), "_v2.17.0-alpha.1"),
            (Some(r"..\..\evil: 1?"), "_vevil1"),
            (Some(" \0 "), "_unknown"),
            (None, "_unknown"),
        ] {
            let backup = f.create_at(Trigger::Manual, raw, None, Local::now());
            assert!(backup.id.contains(suffix), "{raw:?} gave {}", backup.id);
            assert_eq!(backup.path.parent(), Some(f.root.as_path()));
            assert_eq!(find(&f.root, &backup.id).unwrap(), backup);
        }
        assert_eq!(clean_version(&"9".repeat(500)).unwrap().len(), 32);
    }

    // -- keys --

    #[test]
    fn keys_are_sealed_and_restored() {
        let f = Fixture::new("keys");
        let backup = f.create(Trigger::Manual);
        assert_eq!((backup.keys, backup.keys_unreadable), (2, 0));
        let manifest = std::fs::read(backup.path.join(MANIFEST_FILE)).unwrap();
        assert!(!contains(&manifest, b"@x.com"), "it names no account");
        for (name, bytes) in snapshot(&f.root) {
            for key in [KEY_A, KEY_CURSOR, "made-up"] {
                let wide: Vec<u8> = key.encode_utf16().flat_map(u16::to_le_bytes).collect();
                assert!(!contains(&bytes, key.as_bytes()), "{name}");
                assert!(!contains(&bytes, &wide), "{name}");
            }
        }

        f.vault.set("first@x.com", "sk-newer").unwrap();
        f.vault.delete(CURSOR_API_KEY_USER).unwrap();
        f.vault.set("other@x.com", "sk-other").unwrap();
        let report = f.restore(&backup.id).unwrap();
        assert_eq!((report.keys_restored, report.keys_failed), (2, 0));
        assert_eq!(f.vault.get("first@x.com").as_deref(), Some(KEY_A));
        assert_eq!(
            f.vault.get(CURSOR_API_KEY_USER).as_deref(),
            Some(KEY_CURSOR)
        );
        assert_eq!(f.vault.get("other@x.com").as_deref(), Some("sk-other"));

        // and back again
        f.restore(&report.undo.id).unwrap();
        assert_eq!(f.vault.get("first@x.com").as_deref(), Some("sk-newer"));
    }

    #[test]
    fn a_key_whose_account_list_is_gone_can_still_be_undone() {
        let f = Fixture::new("lost-list");
        let backup = f.create(Trigger::Manual);
        f.write(ACCOUNTS_FILE, b"[]");
        f.vault.set("first@x.com", "sk-newer").unwrap();
        let report = f.restore(&backup.id).unwrap();
        assert_eq!(f.vault.get("first@x.com").as_deref(), Some(KEY_A));
        f.restore(&report.undo.id).unwrap();
        assert_eq!(f.vault.get("first@x.com").as_deref(), Some("sk-newer"));
    }

    #[test]
    fn a_restore_also_deletes_the_keys_that_state_did_not_have() {
        let f = Fixture::new("fewer-keys");
        let first = |f: &Fixture| f.vault.get("first@x.com");
        let cursor = |f: &Fixture| f.vault.get(CURSOR_API_KEY_USER);
        let with_keys = f.create(Trigger::Manual);
        // Neither key, with an account list that is empty, gone, or too damaged to read.
        for accounts in [Some(&b"[]"[..]), None, Some(b"[{\"email\": \"first@x.com")] {
            f.vault.delete("first@x.com").unwrap();
            f.vault.delete(CURSOR_API_KEY_USER).unwrap();
            match accounts {
                Some(text) => f.write(ACCOUNTS_FILE, text),
                None => std::fs::remove_file(f.data.join(ACCOUNTS_FILE)).unwrap(),
            }
            let without = f.create(Trigger::Manual);
            let there = f.restore(&with_keys.id).unwrap();
            assert_eq!(first(&f).as_deref(), Some(KEY_A));
            assert_eq!(cursor(&f).as_deref(), Some(KEY_CURSOR));

            let back = f.restore(&there.undo.id).unwrap();
            assert_eq!((back.keys_restored, back.keys_failed), (0, 0));
            assert_eq!(
                (first(&f), cursor(&f)),
                (None, None),
                "{accounts:?}: undone"
            );
            f.restore(&back.undo.id).unwrap();
            assert_eq!(first(&f).as_deref(), Some(KEY_A), "and that undone too");
            assert_eq!(cursor(&f).as_deref(), Some(KEY_CURSOR));

            f.restore(&without.id).unwrap();
            assert_eq!(cursor(&f), None, "{accounts:?}");
            // Whether there was a key for an account nobody can name is not known.
            let known = accounts != Some(b"[{\"email\": \"first@x.com");
            assert_eq!(first(&f).is_none(), known, "{accounts:?}");
        }
    }

    #[test]
    fn a_key_added_with_its_account_goes_with_it_and_comes_back_with_the_undo() {
        let f = Fixture::new("later-account");
        let backup = f.create(Trigger::Manual);
        f.write(ACCOUNTS_FILE, br#"[{"email":"later@x.com"}]"#);
        f.vault.set("later@x.com", "sk-later").unwrap();
        f.vault.set("nokey@x.com", "sk-listed-then").unwrap();
        let report = f.restore(&backup.id).unwrap();
        assert_eq!(f.vault.get("later@x.com"), None);
        // The backup knows that this one had no key, but the undo backup did not look it up.
        assert!(f.vault.get("nokey@x.com").is_some());
        f.restore(&report.undo.id).unwrap();
        assert_eq!(f.vault.get("later@x.com").as_deref(), Some("sk-later"));
    }

    #[test]
    fn no_key_is_deleted_when_in_doubt() {
        let f = Fixture::new("doubt");
        f.vault.delete(CURSOR_API_KEY_USER).unwrap();
        let backup = f.create(Trigger::Manual);
        f.vault.set(CURSOR_API_KEY_USER, KEY_CURSOR).unwrap();
        let still_there = |why: &str| {
            let key = f.vault.get(CURSOR_API_KEY_USER);
            assert_eq!(key.as_deref(), Some(KEY_CURSOR), "{why}");
        };

        let seal: Seal = |_| None;
        restore_with(&f.data, &f.root, &f.vault, &backup.id, "2.17.0", seal).unwrap();
        still_there("the undo backup has no keys");

        f.edit_manifest(&backup, |m| m["keysUnreadable"] = json!(1));
        f.restore(&backup.id).unwrap();
        still_there("the backup could not read a key");

        f.edit_manifest(&backup, |m| {
            let m = m.as_object_mut().unwrap();
            m.insert("keysUnreadable".into(), json!(0));
            assert!(m.remove("keysAbsent").is_some());
            assert!(m.remove("accountsDamaged").is_some());
        });
        f.write(SETTINGS_FILE, b"later");
        f.restore(&backup.id).unwrap();
        still_there("a backup from before absent keys were noted");

        // Changed right after the undo backup was made.
        let target = read_manifest(&f.create(Trigger::Manual).path).unwrap();
        let undo = [SavedKey {
            user: CURSOR_API_KEY_USER.into(),
            key: Secret("key_older".into()),
        }];
        let target = Manifest {
            keys_absent: vec![user_hash(CURSOR_API_KEY_USER)],
            ..target
        };
        remove_keys(&f.vault, &target, &[], None, &undo);
        still_there("the undo backup has another value");
        assert_eq!(f.data_files()[SETTINGS_FILE], br#"{"theme":"dark"}"#);
    }

    #[test]
    fn a_failing_vault_does_not_fail_the_backup() {
        let f = Fixture::new("vault-fails");
        let vault = BrokenVault {
            inner: MemoryVault::default(),
            reads: false,
            writes: false,
        };
        let backup = create(&f.data, &f.root, &vault, &request(Trigger::Manual)).unwrap();
        assert_eq!((backup.keys, backup.keys_unreadable), (0, 3));
        assert_eq!(snapshot(&backup.path.join(DATA_FOLDER)), f.data_files());
        verify(&backup).unwrap();
    }

    #[test]
    fn keys_that_cannot_be_sealed_do_not_fail_the_backup() {
        let f = Fixture::new("seal-fails");
        for seal in [(|_| None) as Seal, |_| {
            Some(b"nothing Windows can open".to_vec())
        }] {
            let plan = Plan {
                seal,
                ..Default::default()
            };
            let request = request(Trigger::Manual);
            let backup = create_with(&f.data, &f.root, &f.vault, &request, &plan).unwrap();
            assert_eq!((backup.keys, backup.keys_unreadable), (0, 2));
            assert!(!backup.path.join(KEYS_FILE).exists());
            verify(&backup).unwrap();
        }
    }

    #[test]
    fn keys_that_cannot_be_saved_or_opened_are_counted() {
        let f = Fixture::new("keys-fail");
        let backup = f.create(Trigger::Manual);
        let vault = BrokenVault {
            inner: MemoryVault::default(),
            reads: true,
            writes: false,
        };
        f.write(SETTINGS_FILE, b"{}");
        let report = restore(&f.data, &f.root, &vault, &backup.id, "2.17.0").unwrap();
        assert_eq!((report.keys_restored, report.keys_failed), (0, 2));
        assert_eq!(
            f.data_files()[SETTINGS_FILE],
            br#"{"theme":"dark"}"#,
            "the files are restored all the same"
        );

        // sealed by another Windows user, as far as this one can tell
        let foreign = b"not a DPAPI blob";
        std::fs::write(backup.path.join(KEYS_FILE), foreign).unwrap();
        f.edit_manifest(&backup, |m| {
            m["keysFile"] = serde_json::to_value(Entry::of(KEYS_FILE, foreign)).unwrap();
        });
        let report = f.restore(&backup.id).unwrap();
        assert_eq!((report.keys_restored, report.keys_failed), (0, 2));
    }

    #[test]
    fn a_key_the_undo_backup_does_not_hold_is_not_overwritten() {
        let f = Fixture::new("undo-without-keys");
        let backup = f.create(Trigger::Manual);
        f.vault.set("first@x.com", "sk-newer").unwrap();
        f.vault.delete(CURSOR_API_KEY_USER).unwrap();
        let report =
            restore_with(&f.data, &f.root, &f.vault, &backup.id, "2.17.0", |_| None).unwrap();
        assert_eq!((report.keys_restored, report.keys_failed), (1, 1));
        assert_eq!(f.vault.get("first@x.com").as_deref(), Some("sk-newer"));
        assert!(f.vault.get(CURSOR_API_KEY_USER).is_some());
    }

    // -- damaged and hostile backups --

    #[test]
    fn a_damaged_backup_is_noticed_and_not_restored() {
        type Damage = fn(&Path);
        let cases: [(&str, Damage); 6] = [
            ("changed", |p| {
                std::fs::write(p.join(r"data\settings.json"), br#"{"theme":"dork"}"#).unwrap()
            }),
            ("truncated", |p| {
                std::fs::write(p.join(r"data\usage-history.jsonl"), b"{\"t\":1}\n").unwrap()
            }),
            ("missing", |p| {
                std::fs::remove_file(p.join(r"data\sub\deeper\blob.bin")).unwrap()
            }),
            ("keys changed", |p| {
                let mut blob = std::fs::read(p.join(KEYS_FILE)).unwrap();
                *blob.last_mut().unwrap() ^= 1;
                std::fs::write(p.join(KEYS_FILE), blob).unwrap()
            }),
            ("keys missing", |p| {
                std::fs::remove_file(p.join(KEYS_FILE)).unwrap()
            }),
            ("no manifest", |p| {
                std::fs::remove_file(p.join(MANIFEST_FILE)).unwrap()
            }),
        ];
        let f = Fixture::new("damaged");
        for (what, damage) in cases {
            let backup = f.create(Trigger::Manual);
            damage(&backup.path);
            f.write(SETTINGS_FILE, b"current");
            f.vault.set("first@x.com", "sk-current").unwrap();
            let before = f.data_files();
            let count = list(&f.root).len();

            assert!(verify(&backup).is_err(), "{what}");
            assert!(request_restore(&f.root, &backup.id).is_err(), "{what}");
            let result = f.restore(&backup.id);
            assert!(
                matches!(result, Err(BackupError::Damaged(_))),
                "{what}: {result:?}"
            );
            assert_eq!(f.data_files(), before, "{what}");
            assert_eq!(f.vault.get("first@x.com").as_deref(), Some("sk-current"));
            assert_eq!(list(&f.root).len(), count, "{what}: no undo backup made");

            std::fs::remove_dir_all(&backup.path).unwrap();
            f.write(SETTINGS_FILE, br#"{"theme":"dark"}"#);
            f.vault.set("first@x.com", KEY_A).unwrap();
        }
    }

    #[test]
    fn manifest_paths_cannot_leave_the_backup() {
        for bad in [
            "",
            "/etc/passwd",
            "../settings.json",
            "a/../../b",
            "a/./b",
            "a//b",
            "a/",
            r"..\settings.json",
            r"C:\Windows\win.ini",
            "C:/Windows/win.ini",
            "C:settings.json",
            r"\\server\share\x",
            "settings.json:stream",
            ".. /x",
            "x./y",
            "NUL",
            "sub/com1.txt",
            "bad\nname",
        ] {
            assert!(!is_plain_path(bad), "{bad:?}");
        }
        for good in ["settings.json", "a/b/c.txt", ".hidden", "é/console.log"] {
            assert!(is_plain_path(good), "{good:?}");
        }

        let f = Fixture::new("hostile");
        let before = f.data_files();
        let outside = f.base.join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        for bad in ["../../outside.txt", r"..\..\outside.txt", "SETTINGS.json"] {
            let backup = f.create(Trigger::Manual);
            f.edit_manifest(&backup, |m| {
                let entry = serde_json::to_value(Entry::of(bad, b"evil")).unwrap();
                m["files"].as_array_mut().unwrap().push(entry);
            });
            assert!(verify(&backup).is_err(), "{bad}");
            assert!(f.restore(&backup.id).is_err(), "{bad}");
            assert!(!f.ids().contains(&backup.id), "{bad}");
        }
        assert_eq!(f.data_files(), before);
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    #[test]
    fn ids_cannot_leave_the_backup_folder() {
        let f = Fixture::new("ids");
        let backup = f.create(Trigger::Manual);
        let absolute = backup.path.to_string_lossy().into_owned();
        // the same folder, reached in ways that are not its name
        let around = format!("../{BACKUP_FOLDER}/{}", backup.id);
        let trimmed = format!("{}.", backup.id);
        for bad in [
            "",
            ".",
            "..",
            "nope",
            "2026-12-30_14-05-12_v9.9.9",
            absolute.as_str(),
            around.as_str(),
            trimmed.as_str(),
        ] {
            let result = f.restore(bad);
            assert!(
                matches!(result, Err(BackupError::NotFound(_))),
                "{bad:?}: {result:?}"
            );
            assert!(request_restore(&f.root, bad).is_err(), "{bad:?}");
            assert_eq!(take_restore_request(&f.root), None, "{bad:?}");
        }
        assert_eq!(f.ids(), [backup.id]);
    }

    #[test]
    fn strays_and_newer_formats_are_not_listed_or_pruned() {
        let f = Fixture::new("strays");
        let backup = f.create(Trigger::VersionChange);
        let newer = f.create(Trigger::VersionChange);
        f.edit_manifest(&newer, |m| m["format"] = json!(2));
        // a copy and a renamed backup, with a perfectly good manifest
        let manifest = std::fs::read(backup.path.join(MANIFEST_FILE)).unwrap();
        let copy = format!("{} - Copy", backup.id);
        let renamed = format!("{}-keep", backup.id);
        let ancient = "0001-01-01_00-00-00_unknown";
        for name in [copy.as_str(), renamed.as_str(), "before the holidays"] {
            std::fs::create_dir_all(f.root.join(name)).unwrap();
            std::fs::write(f.root.join(name).join(MANIFEST_FILE), &manifest).unwrap();
        }
        for name in ["2026-01-01_00-00-00_v1.0.0", "notes", ancient] {
            std::fs::create_dir_all(f.root.join(name)).unwrap();
        }
        let mut old: Value = serde_json::from_slice(&manifest).unwrap();
        old["created"] = json!("0001-01-01T00:00:00+00:00");
        old["dataVersion"] = Value::Null;
        let file = f.root.join(ancient).join(MANIFEST_FILE);
        std::fs::write(file, old.to_string()).unwrap();
        std::fs::write(f.root.join("readme.txt"), b"mine").unwrap();
        std::fs::write(f.root.join("2026-01-01_00-00-00_v1.0.1"), b"a file").unwrap();

        assert_eq!(f.ids()[0], backup.id);
        for i in 0..KEEP_AUTOMATIC as i64 + 2 {
            f.create_at(Trigger::VersionChange, Some("2.16.13"), None, {
                Local::now() + TimeDelta::minutes(i + 1)
            });
        }
        assert!(!backup.path.exists(), "a real one does age out");
        for name in [
            newer.id.as_str(),
            &copy,
            &renamed,
            "before the holidays",
            "2026-01-01_00-00-00_v1.0.0",
            "notes",
            "readme.txt",
            "2026-01-01_00-00-00_v1.0.1",
        ] {
            assert!(f.root.join(name).exists(), "{name}");
        }
        assert!(list(&f.base.join("nowhere")).is_empty());
    }

    // -- restoring --

    #[test]
    fn restore_removes_newer_files_but_keeps_hold_and_last_version() {
        let f = Fixture::new("newer-files");
        let mut expected = f.data_files();
        let backup = f.create(Trigger::VersionChange);
        f.write("new-in-3.json", b"{}");
        f.write("v3/index/pages.bin", b"pages");
        f.write("other.0.tmp", b"half");
        f.write(LAST_VERSION_FILE, b"3.0.0");
        let hold = hold::UpdateHold {
            went_back_from: Some("3.0.0".into()),
        };
        hold::set(&f.data, &hold).unwrap();

        let report = f.restore(&backup.id).unwrap();
        let mut after = f.data_files();
        assert_eq!(hold::read(&f.data), Some(hold));
        assert!(after.remove(hold::HOLD_FILE).is_some());
        assert!(after.remove("other.0.tmp").is_some());
        expected.insert(LAST_VERSION_FILE.into(), b"3.0.0".to_vec());
        assert_eq!(after, expected);
        assert!(!f.data.join("v3").exists(), "no empty folders left");
        assert_eq!(report.undo.data_version.as_deref(), Some("3.0.0"));
        let undo = snapshot(&report.undo.path.join(DATA_FOLDER));
        assert_eq!(undo["v3/index/pages.bin"], b"pages");
    }

    #[test]
    fn a_restore_can_be_undone() {
        let f = Fixture::new("undo");
        let backup = f.create(Trigger::Manual);
        f.write(SETTINGS_FILE, b"later");
        f.write("sub/later.txt", b"later");
        std::fs::remove_dir_all(f.data.join(r"sub\deeper")).unwrap();
        let later = f.data_files();
        let first = f.restore(&backup.id).unwrap();
        assert_ne!(f.data_files(), later);
        let second = f.restore(&first.undo.id).unwrap();
        assert_eq!(f.data_files(), later);
        assert_eq!(second.restored, first.undo);
    }

    #[test]
    fn a_restore_works_without_a_data_folder() {
        let f = Fixture::new("no-folder");
        let backup = f.create(Trigger::Manual);
        let mut before = f.data_files();
        std::fs::remove_dir_all(&f.data).unwrap();
        let report = f.restore(&backup.id).unwrap();
        before.remove(LAST_VERSION_FILE);
        assert_eq!(f.data_files(), before);
        assert_eq!(report.undo.data_version, None);
    }

    #[test]
    fn a_restore_that_fails_halfway_puts_the_old_state_back() {
        use std::os::windows::fs::OpenOptionsExt;
        for case in ["folder in the way", "file held open"] {
            let f = Fixture::new("halfway");
            let last = f.data.join("usage-history.jsonl");
            f.write("a-first.json", b"old a");
            f.write("b", b"a file");
            f.write("gone-later.json", b"only in the backup");
            let backup = f.create(Trigger::Manual);

            // `a-first.json`, `b` and `gone-later.json` are written before the last file fails
            f.write("a-first.json", b"new a");
            std::fs::remove_file(f.data.join("b")).unwrap();
            f.write("b/inside.txt", b"a folder now");
            f.write("new.json", b"new");
            f.write("usage-history.jsonl", b"new history");
            std::fs::remove_file(f.data.join("gone-later.json")).unwrap();
            f.vault.set("first@x.com", "sk-current").unwrap();
            let held = if case == "file held open" {
                let mut readable = std::fs::OpenOptions::new();
                Some(readable.read(true).share_mode(1).open(&last).unwrap())
            } else {
                std::fs::remove_file(&last).unwrap();
                std::fs::create_dir(&last).unwrap();
                None
            };
            let before = f.data_files();

            let result = f.restore(&backup.id);
            assert!(
                matches!(result, Err(BackupError::Io(_))),
                "{case}: {result:?}"
            );
            assert_eq!(f.data_files(), before, "{case}");
            assert_eq!(last.is_dir(), held.is_none(), "{case}");
            assert_eq!(f.vault.get("first@x.com").as_deref(), Some("sk-current"));
            // the undo backup stays, in case this is not what the user hoped for
            assert_eq!(list(&f.root)[0].trigger, Trigger::BeforeRestore, "{case}");
        }
    }

    #[test]
    fn a_file_that_became_a_folder_or_the_reverse_can_be_restored() {
        let f = Fixture::new("layout");
        let backup = f.create(Trigger::Manual);
        std::fs::remove_file(f.data.join("usage-history.jsonl")).unwrap();
        f.write("usage-history.jsonl/2026/12.jsonl", b"by month");
        std::fs::remove_dir_all(f.data.join("sub")).unwrap();
        f.write("sub", b"a file now");
        let later = f.data_files();

        let report = f.restore(&backup.id).unwrap();
        assert_eq!(f.data_files(), snapshot(&backup.path.join(DATA_FOLDER)));
        f.restore(&report.undo.id).unwrap();
        assert_eq!(f.data_files(), later);
    }

    #[test]
    fn rolling_back_does_as_much_as_it_can() {
        let f = Fixture::new("roll-back");
        f.write("a.json", b"a");
        f.write("z.json", b"z");
        let undo = f.create(Trigger::BeforeRestore);
        let before = read_manifest(&undo.path).unwrap();
        for name in ["a.json", "m.json", "z.json"] {
            f.write(name, b"half restored");
        }
        std::fs::remove_file(undo.path.join(r"data\a.json")).unwrap();
        let mut target = before.clone();
        target.files.push(Entry::of("m.json", b"half restored"));
        let result = switch_files(&f.data, &undo.path, &before, &target, OnError::GoOn);
        assert!(result.is_err());
        let after = f.data_files();
        assert_eq!(after["z.json"], b"z");
        assert!(!after.contains_key("m.json"));
    }

    #[test]
    fn no_undo_backup_means_no_restore() {
        let f = Fixture::new("no-undo");
        let backup = f.create(Trigger::Manual);
        f.write(SETTINGS_FILE, b"current");
        // held open without sharing, so it cannot be copied
        use std::os::windows::fs::OpenOptionsExt;
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(f.data.join("usage-history.jsonl"))
            .unwrap();
        assert!(f.restore(&backup.id).is_err());
        drop(locked);
        assert_eq!(f.data_files()[SETTINGS_FILE], b"current");
        assert_eq!(f.ids(), [backup.id]);
        assert_eq!(std::fs::read_dir(&f.root).unwrap().count(), 1);
    }

    #[test]
    fn restoring_the_oldest_backup_does_not_prune_it() {
        let f = Fixture::new("oldest");
        let wanted = f.create_at(
            Trigger::VersionChange,
            Some("2.16.13"),
            None,
            minutes_ago(500),
        );
        f.write(SETTINGS_FILE, b"later");
        for i in 0..KEEP_AUTOMATIC as i64 - 1 {
            f.create_at(
                Trigger::VersionChange,
                Some("2.17.0"),
                None,
                minutes_ago(400 - i),
            );
        }
        f.restore(&wanted.id).unwrap();
        assert!(wanted.path.exists());
        assert_eq!(f.data_files()[SETTINGS_FILE], br#"{"theme":"dark"}"#);
    }

    // -- which backups to keep, make and offer --

    #[test]
    fn prune_keeps_manual_recent_and_one_per_major() {
        let f = Fixture::new("prune");
        let old_manual = f.create_at(Trigger::Manual, Some("1.0.0"), None, minutes_ago(9000));
        let old_1 = f.create_at(
            Trigger::VersionChange,
            Some("1.9.0"),
            None,
            minutes_ago(8001),
        );
        let last_1 = f.create_at(
            Trigger::BeforeUpdate,
            Some("1.9.9"),
            Some("2.0.0"),
            minutes_ago(8000),
        );
        // newer, but an undo is never offered, so it does not count as the way back to 1.x
        let undo_1 = f.create_at(
            Trigger::BeforeRestore,
            Some("1.9.9"),
            None,
            minutes_ago(7999),
        );
        let unknown = f.create_at(Trigger::VersionChange, None, None, minutes_ago(7998));
        let recent: Vec<Backup> = (0..KEEP_AUTOMATIC as i64)
            .map(|i| {
                f.create_at(
                    Trigger::VersionChange,
                    Some("2.17.0"),
                    None,
                    minutes_ago(1000 - i),
                )
            })
            .collect();
        for kept in recent.iter().chain([&old_manual, &last_1, &unknown]) {
            assert!(kept.path.exists(), "{}", kept.id);
            verify(kept).unwrap();
        }
        assert!(!old_1.path.exists());
        assert!(!undo_1.path.exists());
        assert_eq!(prune(&f.root), 0, "create already pruned");
        assert_eq!(f.ids().len(), KEEP_AUTOMATIC + 3);
    }

    /// Only what the decisions look at. `path` leads nowhere.
    fn described(id: &str, trigger: Trigger, data: Option<&str>, to: Option<&str>) -> Backup {
        Backup {
            id: id.to_string(),
            path: PathBuf::new(),
            created: Local::now(),
            trigger,
            data_version: data.map(str::to_string),
            app_version: data.unwrap_or("2.17.0").to_string(),
            to_version: to.map(str::to_string),
            files: 1,
            bytes: 1,
            keys: 0,
            keys_unreadable: 0,
            accounts_damaged: false,
        }
    }

    #[test]
    fn the_way_back_to_every_version_is_kept() {
        const UPDATE: Trigger = Trigger::BeforeUpdate;
        const CHANGE: Trigger = Trigger::VersionChange;
        const UNDO: Trigger = Trigger::BeforeRestore;
        type Row = (
            &'static str,
            Trigger,
            Option<&'static str>,
            Option<&'static str>,
        );
        // What, the backups from new to old, and the ids that have to stay.
        let cases: [(&str, &[Row], &[&str]); 7] = [
            ("nothing", &[], &[]),
            (
                "the newest of each minor version",
                &[
                    ("a", UPDATE, Some("2.17.1"), Some("2.17.2")),
                    ("b", UPDATE, Some("2.17.0"), Some("2.17.1")),
                    ("c", CHANGE, Some("v2.16.13-beta.1"), Some("2.17.0")),
                    ("d", UPDATE, Some("2.16.12"), Some("2.16.13")),
                ],
                &["a", "c"],
            ),
            (
                "the clock was behind when 3.0.0 came",
                &[
                    ("a", UPDATE, Some("3.0.0"), Some("3.0.1")),
                    ("b", UPDATE, Some("2.17.0"), Some("2.17.1")),
                    ("c", UPDATE, Some("2.17.0"), Some("2.17.1")),
                    ("d", UPDATE, Some("2.17.5"), Some("3.0.0")),
                ],
                &["a", "b", "d"],
            ),
            (
                "the clock was behind, and the version it moved to is not known",
                &[
                    ("a", UPDATE, Some("2.17.0"), Some("2.17.1")),
                    ("b", CHANGE, Some("2.17.5"), None),
                ],
                &["a", "b"],
            ),
            (
                "went back from 3.0.0 and kept its data",
                &[
                    ("a", UPDATE, Some("2.17.0"), Some("2.17.1")),
                    ("b", CHANGE, Some("3.0.0"), Some("2.17.0")),
                    ("c", UPDATE, Some("2.17.0"), Some("3.0.0")),
                    ("d", UPDATE, Some("2.17.0"), Some("3.0.0")),
                    ("e", UPDATE, Some("1.5.0"), Some("2.0.0")),
                    ("f", UPDATE, Some("1.5.0"), Some("2.0.0")),
                ],
                &["a", "b", "c", "e"],
            ),
            (
                "an undo backup is no way back",
                &[
                    ("a", UNDO, Some("2.17.0"), None),
                    ("b", CHANGE, Some("2.17.0"), Some("2.17.1")),
                    ("c", UNDO, Some("1.0.0"), None),
                ],
                &["b"],
            ),
            (
                "no version recorded",
                &[
                    ("a", CHANGE, None, Some("2.17.0")),
                    ("b", CHANGE, Some("latest"), Some("2.17.0")),
                    ("c", UPDATE, Some("2.17.0"), Some("latest")),
                ],
                &["a", "c"],
            ),
        ];
        for (what, rows, expected) in cases {
            let backups: Vec<Backup> = rows
                .iter()
                .map(|(id, trigger, data, to)| described(id, *trigger, *data, *to))
                .collect();
            let kept: BTreeSet<&str> = way_back(&backups).into_iter().collect();
            assert_eq!(kept, expected.iter().copied().collect(), "{what}");
        }

        // The number of minor versions has a limit; the oldest one here is also the last of 2.x.
        let versions = (0..20).rev().map(|n| format!("3.{n}.0"));
        let backups: Vec<Backup> = versions
            .chain(["2.17.0".to_string()])
            .map(|v| described(&v, UPDATE, Some(&v), None))
            .collect();
        let kept = way_back(&backups);
        assert_eq!(kept.len(), KEEP_MINORS + 1);
        assert!(kept.contains("3.8.0") && !kept.contains("3.7.0"));
        assert!(kept.contains("2.17.0"));
    }

    #[test]
    fn the_real_backup_from_before_a_big_release_outlives_ten_newer_ones() {
        let f = Fixture::new("big-release");
        let update = Trigger::BeforeUpdate;
        let real = f.create_at(update, Some("2.17.0"), Some("3.0.0"), minutes_ago(9000));
        // Went back and kept the data of 3.0.0: from here on it counts as that of 2.17.0.
        let change = Trigger::VersionChange;
        f.create_at(change, Some("3.0.0"), Some("2.17.0"), minutes_ago(8000));
        for i in 0..KEEP_AUTOMATIC as i64 + 2 {
            f.create_at(update, Some("2.17.0"), Some("2.17.1"), minutes_ago(500 - i));
        }
        assert!(f.ids().contains(&real.id));
        verify(&real).unwrap();
        assert_eq!(f.ids().len(), KEEP_AUTOMATIC + 2);
    }

    #[test]
    fn a_requested_backup_is_not_pruned_before_the_restart() {
        let f = Fixture::new("requested");
        let at = |minutes| {
            let made = minutes_ago(minutes);
            f.create_at(Trigger::VersionChange, Some("2.17.0"), None, made)
        };
        let wanted = at(1000);
        let other = at(999);
        request_restore(&f.root, &wanted.id).unwrap();
        for i in 0..KEEP_AUTOMATIC as i64 {
            at(500 - i);
        }
        assert!(wanted.path.exists());
        assert!(!other.path.exists());
        assert_eq!(take_restore_request(&f.root), Some(wanted.id));
        assert_eq!(prune(&f.root), 1);
        assert!(!wanted.path.exists());
    }

    #[test]
    fn a_new_backup_survives_a_clock_that_was_ahead() {
        let f = Fixture::new("clock");
        for i in 0..KEEP_AUTOMATIC as i64 + 1 {
            f.create_at(
                Trigger::VersionChange,
                Some("2.17.0"),
                None,
                minutes_ago(-1_000_000 - i),
            );
        }
        let backup = f.create_at(
            Trigger::BeforeUpdate,
            Some("2.17.0"),
            Some("2.17.1"),
            Local::now(),
        );
        verify(&backup).unwrap();
        assert!(f.ids().contains(&backup.id));
    }

    #[test]
    fn going_back_offers_the_newest_backup_the_older_version_can_read() {
        let f = Fixture::new("downgrade");
        let change = Trigger::VersionChange;
        let update = Trigger::BeforeUpdate;
        let first = f.create_at(change, Some("2.16.13"), None, minutes_ago(500));
        let to_3 = f.create_at(update, Some("2.17.0"), Some("3.0.0"), minutes_ago(400));
        f.create_at(change, Some("3.0.0"), None, minutes_ago(300));
        f.create_at(update, Some("3.0.0"), Some("3.0.1"), minutes_ago(200));
        // back on 2.17.0: its first start saves what 3.0.1 left, then a restore was undone
        f.create_at(change, Some("3.0.1"), None, minutes_ago(100));
        f.create_at(
            Trigger::BeforeRestore,
            Some("2.17.0"),
            None,
            minutes_ago(50),
        );
        let mut all = list(&f.root);
        assert_eq!(best_for_downgrade(&all, v("2.17.0")), Some(&to_3));
        assert_eq!(best_for_downgrade(&all, v("2.16.13")), Some(&first));
        assert_eq!(best_for_downgrade(&all, v("2.16.12")), None);
        assert_eq!(
            best_for_downgrade(&all, v("3.0.0"))
                .unwrap()
                .to_version
                .as_deref(),
            Some("3.0.1")
        );
        // the order of the list does not matter, a suffix is ignored, no version is older
        all.reverse();
        assert_eq!(
            best_for_downgrade(&all, v("2.17.0")).unwrap().id,
            to_3.id.as_str()
        );
        let alpha = f.create_at(change, Some("v2.17.0-alpha.1"), None, minutes_ago(40));
        assert_eq!(
            best_for_downgrade(&list(&f.root), v("2.17.0")),
            Some(&alpha)
        );
        let unknown = f.create_at(change, None, None, minutes_ago(30));
        assert_eq!(
            best_for_downgrade(&list(&f.root), v("1.0.0")),
            Some(&unknown)
        );
        assert_eq!(best_for_downgrade(&[], v("2.17.0")), None);
    }

    #[test]
    fn startup_backup_decisions() {
        let f = Fixture::new("startup");
        let now = Local::now();
        let handover = |to, minutes| {
            let made = now - TimeDelta::minutes(minutes);
            [f.create_at(Trigger::BeforeUpdate, Some("2.17.0"), Some(to), made)]
        };
        let own = [Backup {
            app_version: "3.0.0".into(),
            ..described("own", Trigger::VersionChange, Some("2.17.0"), None)
        }];
        let old = Some("2.17.0");
        let same = Some("3.0.0");
        for (what, backups, data_version, expected) in [
            ("first start of a version", &[][..], old, true),
            ("never recorded a version", &[], None, true),
            ("an earlier attempt failed", &[], same, true),
            ("an ordinary start", &own, same, false),
            ("written with a v", &own, Some("v3.0.0\n"), false),
            ("changed again", &own, old, true),
            ("handed over just now", &handover("3.0.0", 2), old, false),
            (
                "handed over at the limit",
                &handover("3.0.0", 15),
                old,
                false,
            ),
            (
                "handed over too long ago",
                &handover("3.0.0", 16),
                old,
                true,
            ),
            (
                "handed over in the future",
                &handover("3.0.0", -1),
                old,
                true,
            ),
            ("handed over to another", &handover("3.0.1", 2), old, true),
            (
                "the start after a handover",
                &handover("3.0.0", 600),
                same,
                false,
            ),
            (
                "handed over with other data",
                &handover("3.0.0", 2),
                Some("2.16.13"),
                true,
            ),
        ] {
            let needed =
                needs_startup_backup(&f.data, backups, &f.vault, data_version, "3.0.0", now);
            assert_eq!(needed, expected, "{what}");
        }

        // nothing to save
        let empty = Fixture::empty("startup-empty");
        let needed = || needs_startup_backup(&empty.data, &[], &empty.vault, None, "3.0.0", now);
        assert!(!needed());
        empty.write(LAST_VERSION_FILE, b"2.17.0");
        empty.write("settings.json.1.2.tmp", b"half");
        assert!(!has_data(&empty.data));
        assert!(!has_data(&empty.base.join("nowhere")));
        empty.write("sub/file.json", b"{}");
        assert!(has_data(&empty.data));
        assert!(needed());
    }

    #[test]
    fn a_handover_counts_only_while_nothing_changed_since() {
        type Change = fn(&Fixture);
        let harmless: [(&str, Change); 2] = [
            ("nothing", |_| {}),
            ("only what no backup holds", |f| {
                f.write(hold::HOLD_FILE, b"{}");
                f.write("settings.json.1.2.tmp", b"half");
            }),
        ];
        let changes: [(&str, Change); 9] = [
            ("a file, same length", |f| {
                f.write(SETTINGS_FILE, br#"{"theme":"dusk"}"#)
            }),
            ("a new file", |f| f.write("sub/new.json", b"")),
            ("a file is gone", |f| {
                std::fs::remove_file(f.data.join("sub").join("empty.txt")).unwrap()
            }),
            ("another account key", |f| {
                f.vault.set("first@x.com", "sk-newer").unwrap()
            }),
            ("a first account key", |f| {
                f.vault.set("nokey@x.com", "sk-first").unwrap()
            }),
            ("another Cursor key", |f| {
                f.vault.set(CURSOR_API_KEY_USER, "key_newer").unwrap()
            }),
            ("the Cursor key is gone", |f| {
                f.vault.delete(CURSOR_API_KEY_USER).unwrap()
            }),
            ("the backup is damaged", |f| {
                std::fs::remove_file(list(&f.root)[0].path.join(KEYS_FILE)).unwrap()
            }),
            ("the backup could not read a key", |f| {
                f.edit_manifest(&list(&f.root)[0], |m| m["keysUnreadable"] = json!(1))
            }),
        ];
        let rows = (harmless
            .into_iter()
            .map(|(what, change)| (what, change, false)))
        .chain(
            changes
                .into_iter()
                .map(|(what, change)| (what, change, true)),
        );
        for (what, change, expected) in rows {
            let f = Fixture::new("handover");
            let now = Local::now();
            let made = now - TimeDelta::minutes(14);
            f.create_at(Trigger::BeforeUpdate, Some("2.17.0"), Some("3.0.0"), made);
            change(&f);
            let old = Some("2.17.0");
            let needed = needs_startup_backup(&f.data, &list(&f.root), &f.vault, old, "3.0.0", now);
            assert_eq!(needed, expected, "{what}");
        }

        // Nobody can say whether the keys are still the same.
        let f = Fixture::new("handover-vault");
        let now = Local::now();
        f.create_at(Trigger::BeforeUpdate, Some("2.17.0"), Some("3.0.0"), now);
        let vault = BrokenVault {
            inner: MemoryVault::default(),
            reads: false,
            writes: false,
        };
        let backups = list(&f.root);
        assert!(needs_startup_backup(
            &f.data,
            &backups,
            &vault,
            Some("2.17.0"),
            "3.0.0",
            now
        ));
    }

    // -- the request between two starts --

    #[test]
    fn a_restore_request_is_taken_exactly_once() {
        let f = Fixture::new("request");
        assert_eq!(take_restore_request(&f.root), None);
        let backup = f.create(Trigger::Manual);
        request_restore(&f.root, &backup.id).unwrap();
        assert_eq!(f.ids().len(), 1, "the request is not a backup");
        assert_eq!(take_restore_request(&f.root), Some(backup.id));
        assert_eq!(take_restore_request(&f.root), None);

        for bad in [
            &b""[..],
            b"not json",
            b"{}",
            br#"{"id":"..\\..\\evil"}"#,
            br#"{"id":""}"#,
        ] {
            std::fs::write(f.root.join(REQUEST_FILE), bad).unwrap();
            assert_eq!(take_restore_request(&f.root), None);
            assert!(!f.root.join(REQUEST_FILE).exists());
        }
    }

    #[test]
    fn a_request_that_cannot_be_deleted_is_not_honoured() {
        use std::os::windows::fs::OpenOptionsExt;
        let f = Fixture::new("stuck-request");
        let backup = f.create(Trigger::Manual);
        request_restore(&f.root, &backup.id).unwrap();
        // readable by others, but not deletable
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(f.root.join(REQUEST_FILE))
            .unwrap();
        assert_eq!(take_restore_request(&f.root), None);
        drop(held);
    }
}
