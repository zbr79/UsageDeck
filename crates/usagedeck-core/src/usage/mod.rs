//! Usage analytics: a long-term record of what every AI tool on this PC used, and the reports the
//! Usage page draws from it.
//!
//! [`sources`] read each tool's own local logs, usage fields only: no prompt or reply content is
//! kept, stored or logged. [`ledger`] stores the counts and outlives the logs (Claude Code deletes
//! its own after 30 days). [`report`] turns them into what the page shows. [`limits`] keeps the
//! percentages the providers report, which is all there is for tools without local logs.
//!
//! The plan and the shared rules: `docs/plans/usage-analytics.md`.

pub mod ledger;
pub mod limits;
pub mod price_list;
pub mod refresh_pace;
pub mod report;
pub mod sample;
pub mod sources;

use crate::pricing::Tokens;
use crate::view::ProviderKind;

/// The order tools are stacked and listed in, bottom first. Fixed: a tool keeps its place and its
/// colour whatever else is shown, and neighbours in this order stay distinguishable to colour-blind
/// people.
pub const STACK_ORDER: [ProviderKind; 7] = [
    ProviderKind::Codex,
    ProviderKind::Claude,
    ProviderKind::Cursor,
    ProviderKind::Copilot,
    ProviderKind::OpenCode,
    ProviderKind::Antigravity,
    ProviderKind::Grok,
];

/// The speed a request was billed at. `Fast` is Claude's fast mode and OpenAI's priority tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Speed {
    #[default]
    Standard,
    Fast,
}

/// The project folder a reply belongs to, with work trees counted as their repository.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Project {
    /// Hash of the folder's full path. The path itself is never stored.
    pub key: u64,
    /// The folder's own name, e.g. "usage-api".
    pub name: String,
}

/// One reply read from a tool's log: usage fields only.
#[derive(Clone, Debug, PartialEq)]
pub struct UsageRecord {
    /// ms epoch
    pub t: i64,
    pub provider: ProviderKind,
    /// The model id as the tool wrote it.
    pub model: String,
    /// The id to look up in the price list, when it differs from `model`.
    pub price_model: Option<String>,
    pub project: Option<Project>,
    /// Hash of the tool's session id.
    pub session: Option<u64>,
    /// `output` includes thinking; `input` excludes everything read from or written to a cache.
    pub tokens: Tokens,
    /// The thinking part of `tokens.output`.
    pub reasoning: u64,
    pub speed: Speed,
    /// Dollars the tool itself reported for this reply. Wins over the price list.
    pub reported_usd: Option<f64>,
    /// Identifies the reply. A key seen again is not counted again: the largest count of each kind
    /// of token wins, because some tools write a reply several times while it is still growing.
    pub key: Option<u64>,
}

/// A stable 64-bit hash (first 8 bytes of SHA-256) for session, project and reply keys.
pub fn stable_hash(parts: &[&str]) -> u64 {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    let d = h.finalize();
    u64::from_le_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]])
}
