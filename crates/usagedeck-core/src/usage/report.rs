//! What the Usage page shows, worked out from the ledger.

use crate::pricing::Tokens;
use crate::view::ProviderKind;
use chrono::NaiveDate;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Range {
    /// The last 24 hours, by the hour.
    Day,
    /// The last 7 days, today included, by the day.
    Week,
    #[default]
    Month,
    Quarter,
    /// The last 52 weeks, by the week.
    Year,
}

impl Range {
    pub const ALL: [Range; 5] = [
        Range::Day,
        Range::Week,
        Range::Month,
        Range::Quarter,
        Range::Year,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Day => "24 hours",
            Self::Week => "7 days",
            Self::Month => "30 days",
            Self::Quarter => "90 days",
            Self::Year => "1 year",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Metric {
    #[default]
    Cost,
    Tokens,
}

/// Dollars by kind of token. The parts add up to the total.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CostParts {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
    /// Dollars a tool reported as one sum.
    pub unsplit: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sums {
    /// What the tokens would cost at API prices, or what the tool reported.
    pub usd: f64,
    pub parts: CostParts,
    /// What reading from the cache saved against sending the same input again.
    pub cache_saved_usd: f64,
    pub tokens: Tokens,
    /// The thinking part of `tokens.output`.
    pub reasoning: u64,
    pub replies: u64,
    /// Distinct sessions in the whole span. Never the sum of smaller spans.
    pub sessions: u64,
    /// Tokens of models without a known price: counted in `tokens`, missing from `usd`.
    pub unpriced_tokens: u64,
}

impl Sums {
    pub fn total_tokens(&self) -> u64 {
        self.tokens.prompt() + self.tokens.output
    }

    pub fn value(&self, metric: Metric) -> f64 {
        match metric {
            Metric::Cost => self.usd,
            Metric::Tokens => self.total_tokens() as f64,
        }
    }
}

/// One column of the chart and one row of the "Day" table.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    /// Start, ms epoch.
    pub start: i64,
    /// Short axis label: "14:00", "16 Dec".
    pub label: String,
    /// Tooltip and table label: "Tue 16 Dec", "Week of 15 Dec".
    pub long_label: String,
    pub total: Sums,
    /// In [`super::STACK_ORDER`]; only tools with usage in this slot.
    pub providers: Vec<(ProviderKind, Sums)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderSums {
    pub provider: ProviderKind,
    pub sums: Sums,
    /// Turned off by the reader of the page. Its numbers are here, and left out everywhere else.
    pub hidden: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelSums {
    pub provider: ProviderKind,
    /// Model id as the tool wrote it, without a release date.
    pub model: String,
    /// "Opus 5.6", "GPT-5.6 Sol"; the id itself when there is no nicer name.
    pub name: String,
    pub sums: Sums,
    /// No known price: show "No price yet", never $0.
    pub unpriced: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectSums {
    /// None: the tool does not say which folder it worked in.
    pub key: Option<u64>,
    pub name: String,
    pub sums: Sums,
    /// Tools used in it, largest first.
    pub providers: Vec<ProviderKind>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DayCell {
    pub date: NaiveDate,
    pub usd: f64,
    pub tokens: u64,
    pub replies: u64,
}

/// The calendar and the week pattern. Covers the last 53 weeks whatever the range.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Activity {
    /// One per day, oldest first, no gaps, ending today. Starts on a Monday.
    pub days: Vec<DayCell>,
    /// First day anything is known about.
    pub since: Option<NaiveDate>,
    pub active_days: u32,
    /// Days in a row with usage up to today; today itself may still be empty.
    pub streak: u32,
    pub longest_streak: u32,
    /// `[weekday from Monday][hour of day]`, local time, over the chosen range.
    pub hours: Vec<[DayPart; 24]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DayPart {
    pub usd: f64,
    pub tokens: u64,
}

/// A figure worth a tile above the details.
#[derive(Clone, Debug, PartialEq)]
pub struct Highlight {
    /// "Busiest day"
    pub label: String,
    /// "$38.10"
    pub value: String,
    /// "Tue 16 Dec"
    pub note: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SourceState {
    /// Read up to date at this time (ms epoch).
    Read(i64),
    /// The first read of a long history: this many files of so many.
    FirstRead { done: usize, of: usize },
    /// The tool's folder is not on this PC.
    NotFound,
    /// Some of its files could not be read.
    Partly { at: i64, unreadable: usize },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SourceStatus {
    pub provider: ProviderKind,
    pub label: &'static str,
    pub state: SourceState,
    pub files: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageReport {
    pub range: Range,
    pub now_ms: i64,
    /// Every visible tool together.
    pub total: Sums,
    /// The same span just before. None when the record does not reach back that far.
    pub previous: Option<Sums>,
    /// Oldest first, empty slots included.
    pub slots: Vec<Slot>,
    /// Tools with usage in the range, in [`super::STACK_ORDER`], hidden ones included.
    pub providers: Vec<ProviderSums>,
    /// Largest cost first.
    pub models: Vec<ModelSums>,
    /// Largest cost first.
    pub projects: Vec<ProjectSums>,
    pub activity: Activity,
    pub sources: Vec<SourceStatus>,
    /// True until every tool's logs were read once: numbers are still growing.
    pub first_read: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportQuery {
    pub range: Range,
    /// Tools left out of every number except their own row.
    pub hidden: Vec<ProviderKind>,
}
