//! "Stay on this version": automatic updates off until the user turns them on again.
//!
//! Kept in its own file rather than in `settings.json`, because restoring a backup replaces
//! `settings.json` and must not switch updates back on.

use crate::backup::retry_busy;
use crate::store::write_file_atomic;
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
    let hold = match retry_busy(|| std::fs::read(data_dir.join(HOLD_FILE))) {
        Ok(text) => serde_json::from_slice(&text).ok(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => None,
    };
    if hold.is_none() {
        log::warn!("{HOLD_FILE} cannot be read; automatic updates stay off");
    }
    Some(hold.unwrap_or(UpdateHold {
        went_back_from: None,
    }))
}

pub fn set(data_dir: &Path, hold: &UpdateHold) -> io::Result<()> {
    write_file_atomic(&data_dir.join(HOLD_FILE), &serde_json::to_vec_pretty(hold)?)
}

/// Turn automatic updates back on.
pub fn clear(data_dir: &Path) -> io::Result<()> {
    match retry_busy(|| std::fs::remove_file(data_dir.join(HOLD_FILE))) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hold_is_set_read_and_cleared() {
        let dir = std::env::temp_dir().join(format!("usagedeck-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(read(&dir), None);
        clear(&dir).unwrap();

        for went_back_from in [Some("3.0.0".to_string()), None] {
            let hold = UpdateHold { went_back_from };
            set(&dir, &hold).unwrap();
            assert_eq!(read(&dir), Some(hold));
        }
        clear(&dir).unwrap();
        assert_eq!(read(&dir), None);
        clear(&dir).unwrap();

        // damaged, but someone did switch updates off
        let unknown = UpdateHold {
            went_back_from: None,
        };
        for text in ["", "{\"wentBackFr", "null", "[]", "{\"wentBackFrom\":3}"] {
            std::fs::write(dir.join(HOLD_FILE), text).unwrap();
            assert_eq!(read(&dir), Some(unknown.clone()), "{text:?}");
        }
        std::fs::write(dir.join(HOLD_FILE), "{}").unwrap();
        assert_eq!(read(&dir), Some(unknown));
        let _ = std::fs::remove_dir_all(dir);
    }
}
