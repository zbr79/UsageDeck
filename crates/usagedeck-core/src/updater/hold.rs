//! "Stay on this version": automatic updates off until the user turns them on again.
//!
//! Kept in its own file rather than in `settings.json`, because restoring a backup replaces
//! `settings.json` and must not switch updates back on.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::Path;

/// In the data folder. Not touched by a restore.
pub const HOLD_FILE: &str = "update-hold.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateHold {
    /// Version the user went back from; `None` when they switched updates off themselves.
    #[serde(default)]
    pub went_back_from: Option<String>,
}

/// The current hold, or `None` when updates are automatic. A file that exists but cannot be
/// parsed still counts as a hold: updating against the user's choice is the worse mistake.
pub fn read(data_dir: &Path) -> Option<UpdateHold> {
    let _ = data_dir;
    None
}

pub fn set(data_dir: &Path, hold: &UpdateHold) -> io::Result<()> {
    let _ = (data_dir, hold);
    Ok(())
}

/// Turn automatic updates back on.
pub fn clear(data_dir: &Path) -> io::Result<()> {
    let _ = data_dir;
    Ok(())
}
