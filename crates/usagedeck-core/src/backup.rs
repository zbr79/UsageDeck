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

use crate::store::KeyVault;
use crate::updater::release::Version;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Folder under `%LOCALAPPDATA%`. Not inside `com.usagedeck.app`, which uninstalling can delete.
pub const BACKUP_FOLDER: &str = "UsageDeck Backups";
/// Version of the app that last ran on this data. Never copied back by a restore.
pub const LAST_VERSION_FILE: &str = "last-version.txt";
/// Automatic backups kept, newest first (see [`prune`] for what is kept on top of these).
pub const KEEP_AUTOMATIC: usize = 10;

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
/// leftover temp files).
pub fn has_data(data_dir: &Path) -> bool {
    let _ = data_dir;
    false
}

/// Copy the whole data folder and the saved API keys into a new, verified backup, then [`prune`].
/// A key that cannot be read is counted in `keys_unreadable`, it does not fail the backup.
pub fn create(
    data_dir: &Path,
    root: &Path,
    vault: &dyn KeyVault,
    request: &BackupRequest<'_>,
) -> Result<Backup, BackupError> {
    let _ = (data_dir, root, vault, request);
    Err(BackupError::Damaged("not built yet".into()))
}

/// Complete backups, newest first. Unreadable folders are skipped and logged.
pub fn list(root: &Path) -> Vec<Backup> {
    let _ = root;
    Vec::new()
}

/// Re-read every file of a backup and compare it with the manifest.
pub fn verify(backup: &Backup) -> Result<(), BackupError> {
    let _ = backup;
    Err(BackupError::Damaged("not built yet".into()))
}

/// Delete old automatic backups. Kept: every manual one, the newest [`KEEP_AUTOMATIC`] automatic
/// ones, and the newest one per major `data_version`, so the way back from a big release never
/// ages out. Returns how many were deleted.
pub fn prune(root: &Path) -> usize {
    let _ = root;
    0
}

/// Whether a start of `current` must make a backup first: the version changed since the last
/// start, or no backup made by `current` exists yet (an earlier attempt failed). False without
/// data, and false when the version handing over already made one for this very update moments ago.
pub fn needs_startup_backup(
    data_dir: &Path,
    backups: &[Backup],
    data_version: Option<&str>,
    current: &str,
    now: DateTime<Local>,
) -> bool {
    let _ = (data_dir, backups, data_version, current, now);
    false
}

/// The backup to offer after going back from a newer version: the newest one whose data was last
/// written by `current` or an older version (a missing `data_version` counts as older).
/// [`Trigger::BeforeRestore`] backups are not offered.
pub fn best_for_downgrade(backups: &[Backup], current: Version) -> Option<&Backup> {
    let _ = (backups, current);
    None
}

/// Put `id` back: verify it, back up the current state ([`Trigger::BeforeRestore`]), replace the
/// data files and keys. Files the backup does not have are removed (they are in the undo backup).
/// `last-version.txt` and `update-hold.json` are left alone. If replacing fails halfway, the state
/// from before is put back and the error returned.
pub fn restore(
    data_dir: &Path,
    root: &Path,
    vault: &dyn KeyVault,
    id: &str,
    app_version: &str,
) -> Result<RestoreReport, BackupError> {
    let _ = (data_dir, root, vault, app_version);
    Err(BackupError::NotFound(id.into()))
}

/// Ask the next start to restore `id`.
pub fn request_restore(root: &Path, id: &str) -> Result<(), BackupError> {
    let _ = root;
    Err(BackupError::NotFound(id.into()))
}

/// The requested backup id, if any. The request is gone afterwards, whatever happens next, so a
/// failing restore can never loop.
pub fn take_restore_request(root: &Path) -> Option<String> {
    let _ = root;
    None
}
