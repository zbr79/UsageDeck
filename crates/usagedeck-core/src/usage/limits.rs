//! The percentages each provider reported over time: one line per account and limit.

use crate::view::ProviderKind;

/// One limit of one account, e.g. Claude's weekly limit.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitHistory {
    pub provider: ProviderKind,
    /// Hashed account id, as in the history file.
    pub account: String,
    /// Nickname or masked name, as the strip shows it. Empty when the provider has one account.
    pub account_label: String,
    /// "fiveHour", "weekly", ...
    pub window: String,
    /// "5-hour", "Weekly", ...
    pub window_label: String,
    /// `(ms epoch, percent used)`, oldest first.
    pub points: Vec<(i64, f64)>,
    /// When the limit started over (ms epoch).
    pub resets: Vec<i64>,
    pub now_pct: Option<f64>,
    pub resets_at_ms: Option<i64>,
    /// Percent used at the next reset if it goes on like in the last hours. None without a clear
    /// direction.
    pub projected_pct: Option<f64>,
    /// How often it reached 100 % in the span.
    pub times_full: u32,
}
