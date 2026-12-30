//! The long-term record: one small SQLite file in the app data folder.

use super::report::{Highlight, Metric, ReportQuery, UsageReport};
use super::UsageRecord;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const LEDGER_FILE: &str = "usage-ledger.db";

pub struct Ledger {
    #[allow(dead_code)]
    file: PathBuf,
}

/// The one ledger of this process, for `dir` (the app data folder). The strip and the Settings
/// window share it.
pub fn shared(dir: &Path) -> Arc<Ledger> {
    Arc::new(Ledger {
        file: dir.join(LEDGER_FILE),
    })
}

/// Read every tool's logs now and then every minute, on one background thread for the life of the
/// app. Calling it again does nothing.
pub fn start(_ledger: &Arc<Ledger>) {}

impl Ledger {
    /// Add records that do not come from a log file (Cursor's usage events).
    pub fn add(&self, _records: Vec<UsageRecord>) {}

    /// Work out a report. Reads the ledger only, so it is quick enough for a click, but call it off
    /// the UI thread.
    pub fn report(&self, _query: &ReportQuery, _now_ms: i64) -> Option<UsageReport> {
        None
    }
}

/// Up to four figures worth a tile, most interesting first.
pub fn highlights(_report: &UsageReport, _metric: Metric) -> Vec<Highlight> {
    Vec::new()
}

/// The report as CSV: one row per day, tool, model and project.
pub fn csv(_ledger: &Ledger, _query: &ReportQuery, _now_ms: i64) -> Option<String> {
    None
}
