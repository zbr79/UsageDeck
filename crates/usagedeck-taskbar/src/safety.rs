//! Startup safety: backup before a new version touches the data, restore requests, and what
//! happens after going back to an older version. Also the actions behind Settings > Backups.

use usagedeck_core::backup::{Backup, BackupError};
use usagedeck_core::updater::hold::UpdateHold;

/// "Back up now". Blocking (file copies); call it off the UI thread.
pub fn back_up_now() -> Result<Backup, BackupError> {
    Err(BackupError::Damaged("not built yet".into()))
}

/// Ask for `id` to be restored, start a new UsageDeck that waits for this one to exit, and quit.
/// Call on the UI thread. On `Err` nothing was started and the app keeps running.
pub fn restore_and_restart(id: &str) -> Result<(), String> {
    let _ = id;
    Err("not built yet".into())
}

/// The hold keeping this app on its version, or `None` when updates install by themselves.
/// Cheap: reads a value cached in this process, never the disk.
pub fn update_hold() -> Option<UpdateHold> {
    None
}

/// The "Update automatically" switch. Saves the choice and applies it to the running updater.
pub fn set_automatic_updates(on: bool) -> Result<(), String> {
    let _ = on;
    Err("not built yet".into())
}
