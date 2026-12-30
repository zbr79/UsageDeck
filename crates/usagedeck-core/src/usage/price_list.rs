//! Prices of every model, from a public list that is fetched once a day, with a copy built in for
//! when there is no connection.
//!
//! The list is LiteLLM's (MIT licence). [`public`] boils it down to the models the tracked tools can
//! run and checks it, [`refresh`] fetches it and keeps it in `model-prices.json`, [`names`] turns
//! model ids into names. Newest list first, then the built-in copy
//! (`assets/model-prices.json`, made by `scripts/update-model-prices.ps1`).
//!
//! There is no hand-written price: every Claude row of ours was compared with Anthropic's own
//! figures and with the list, and the list was right each time. A test keeps those figures and
//! fails when the built-in copy is refreshed with something else.

mod names;
pub mod public;
mod refresh;
#[cfg(test)]
mod tests;

pub use names::display_name;
pub use refresh::{start, use_saved};

use super::Speed;
use crate::pricing::{Price, Tokens};
use crate::view::ProviderKind;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, RwLock};

const BUILT_IN: &str = include_str!("../../assets/model-prices.json");
/// The layout of [`PriceFile`]. A saved file of another one is ignored and fetched again.
const FORMAT: u32 = 1;
/// Dollars per million tokens. The dearest model so far takes 600.
const MAX_PRICE: f64 = 2_000.0;
/// Longer than any model id.
const MAX_ID_LEN: usize = 100;

// ---- what is kept of a model -------------------------------------------------------------------

/// A model's prices.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    pub price: Price,
    /// The price of [`Speed::Fast`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<Price>,
    /// Long-prompt prices, shortest prompt first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub long: Vec<Long>,
}

/// What a request pays for all of its tokens when its prompt is longer than `over` tokens.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Long {
    pub over: u64,
    pub price: Price,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast: Option<Price>,
}

impl Row {
    fn tier(&self, prompt_tokens: u64) -> u8 {
        self.long.iter().filter(|l| prompt_tokens > l.over).count() as u8
    }

    /// A list can have fewer steps than the one a tier was stored with: the last step counts then.
    /// Where no fast price is known the normal one is used; it is the least the request cost.
    fn price(&self, speed: Speed, tier: u8) -> Price {
        let step = usize::from(tier).min(self.long.len());
        let (price, fast) = match step.checked_sub(1) {
            Some(i) => (self.long[i].price, self.long[i].fast),
            None => (self.price, self.fast),
        };
        match speed {
            Speed::Standard => price,
            Speed::Fast => fast.unwrap_or(price),
        }
    }

    fn prices(&self) -> impl Iterator<Item = &Price> {
        let long = self.long.iter();
        [Some(&self.price), self.fast.as_ref()]
            .into_iter()
            .chain(long.flat_map(|l| [Some(&l.price), l.fast.as_ref()]))
            .flatten()
    }

    fn is_sane(&self) -> bool {
        self.prices()
            .all(|p| <[f64; 5]>::from(*p).into_iter().all(is_sane))
            && self.long.is_sorted_by(|a, b| a.over < b.over)
            && self.long.len() < usize::from(u8::MAX)
    }
}

fn is_sane(dollars: f64) -> bool {
    dollars.is_finite() && (0.0..=MAX_PRICE).contains(&dollars)
}

/// The built-in copy and `model-prices.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PriceFile {
    pub source: String,
    pub format: u32,
    /// When the list was downloaded, ms epoch.
    pub fetched: i64,
    /// When it was last known to be the newest one, ms epoch.
    pub checked: i64,
    /// GitHub's version mark of the list, to ask only for a newer one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// How many models the list itself had. `models` can hold more: those it dropped since.
    pub listed: usize,
    /// By id, with the shelf in front for what a gateway charges: "gpt-5.6-sol",
    /// "opencode/gpt-5.6-sol".
    pub models: BTreeMap<String, Row>,
}

impl PriceFile {
    /// None for anything that is not a complete file with believable prices.
    fn parse(text: &[u8]) -> Option<Self> {
        let file: Self = serde_json::from_slice(text).ok()?;
        let fine = file.format == FORMAT && file.models.values().all(Row::is_sane);
        fine.then_some(file)
    }

    /// JSON with one model per line, so that a refresh of the built-in copy can be read as a diff.
    pub fn to_text(&self) -> serde_json::Result<String> {
        let mut head = self.clone();
        head.models.clear();
        let head = serde_json::to_string_pretty(&head)?;
        let head = head.strip_suffix("{}\n}").unwrap_or(&head);
        let mut rows = Vec::with_capacity(self.models.len());
        for (id, row) in &self.models {
            rows.push(format!(
                "    {}: {}",
                serde_json::to_string(id)?,
                serde_json::to_string(row)?
            ));
        }
        Ok(format!("{head}{{\n{}\n  }}\n}}\n", rows.join(",\n")))
    }
}

// ---- shelves -----------------------------------------------------------------------------------

/// Whose price it is: the maker's own, or that of a gateway which sells many makers' models.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shelf {
    Maker,
    OpenCode,
    OpenCodeGo,
    Copilot,
}

impl Shelf {
    /// The order they are searched in after the one that was asked for.
    const ALL: [Self; 4] = [Self::Maker, Self::OpenCode, Self::OpenCodeGo, Self::Copilot];

    /// In front of the ids in [`PriceFile::models`].
    const fn prefix(self) -> &'static str {
        match self {
            Self::Maker => "",
            Self::OpenCode => "opencode/",
            Self::OpenCodeGo => "opencode-go/",
            Self::Copilot => "copilot/",
        }
    }

    fn of_key(key: &str) -> (Self, &str) {
        Self::ALL[1..]
            .iter()
            .find_map(|s| Some((*s, key.strip_prefix(s.prefix())?)))
            .unwrap_or((Self::Maker, key))
    }
}

/// What tools write in front of a model id. Anything else (a local server, an unknown reseller) is
/// not priced: the same name does not cost the same there.
fn shelf_of_vendor(vendor: &str) -> Option<Shelf> {
    let vendor = vendor
        .trim_end_matches("-cn")
        .trim_end_matches("-coding-plan");
    Some(match vendor {
        "opencode" => Shelf::OpenCode,
        "opencode-go" | "opencode_go" => Shelf::OpenCodeGo,
        "github-copilot" | "github_copilot" | "copilot" => Shelf::Copilot,
        "anthropic"
        | "openai"
        | "xai"
        | "x-ai"
        | "google"
        | "gemini"
        | "models"
        | "deepseek"
        | "moonshot"
        | "moonshotai"
        | "kimi"
        | "kimi-for-coding"
        | "zai"
        | "z-ai"
        | "zai-org"
        | "zhipuai"
        | "minimax"
        | "qwen"
        | "alibaba"
        | "dashscope"
        | "mistral"
        | "mistralai"
        | "openrouter"
        | "vercel"
        | "azure"
        | "vertex"
        | "vertex_ai"
        | "google-vertex"
        | "google-vertex-anthropic"
        | "bedrock"
        | "amazon-bedrock"
        | "cursor"
        | "codex"
        | "chatgpt"
        | "antigravity" => Shelf::Maker,
        _ => return None,
    })
}

// ---- spellings ---------------------------------------------------------------------------------

/// Drop a trailing release date: `-20261001`, `@20261001` or `-2026-10-01`.
fn undated(id: &str) -> &str {
    let digits = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_digit());
    if let Some((head, date)) = id.rsplit_once(['-', '@']) {
        if digits(date, 8) && date.starts_with("20") {
            return head;
        }
    }
    let mut parts = id.rsplitn(4, '-');
    if let (Some(d), Some(m), Some(y), Some(head)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    {
        if digits(d, 2) && digits(m, 2) && digits(y, 4) && y.starts_with("20") {
            return head;
        }
    }
    id
}

/// The one spelling all others are compared in: no release date, and dashes for dots, because
/// Copilot and Cursor write "claude-opus-5.5" where Anthropic writes "claude-opus-5-5".
fn canonical(id: &str) -> String {
    undated(id).replace('.', "-")
}

/// Cursor's older "claude-4-6-opus" as "claude-opus-4-6".
fn family_first(canonical: &str) -> Option<String> {
    let parts: Vec<&str> = canonical.strip_prefix("claude-")?.split('-').collect();
    let version = |s: &&str| s.len() <= 2 && s.bytes().all(|b| b.is_ascii_digit());
    match parts[..] {
        [major, family] if version(&major) => Some(format!("claude-{family}-{major}")),
        [major, minor, family] if version(&major) && version(&minor) => {
            Some(format!("claude-{family}-{major}-{minor}"))
        }
        _ => None,
    }
}

/// `id` without its last word when that only says how hard the model thinks or how fast it answers,
/// and whether it was the word for fast. The same words can be part of a name ("gpt-5.1-codex-max",
/// "kimi-k2-thinking", "grok-code-fast"), so the doubtful ones count for some makers only.
fn without_effort(id: &str) -> Option<(&str, bool)> {
    const EFFORTS: [&str; 7] = [
        "-none",
        "-minimal",
        "-low",
        "-medium",
        "-extra-high",
        "-xhigh",
        "-high",
    ];
    if let Some(rest) = EFFORTS.iter().find_map(|e| id.strip_suffix(e)) {
        return Some((rest, false));
    }
    let claude = id.starts_with("claude-");
    let gpt = id.starts_with("gpt-");
    if let Some(rest) = id.strip_suffix("-thinking") {
        return (claude || gpt || id.starts_with("gemini-")).then_some((rest, false));
    }
    if let Some(rest) = id.strip_suffix("-max") {
        return (claude || gpt && !rest.ends_with("-codex")).then_some((rest, false));
    }
    let rest = id.strip_suffix("-fast")?;
    (claude || gpt).then_some((rest, true))
}

/// A model as a tool wrote it, split into the shelf its prefix names and the bare id in lower case.
fn split_model(model: &str) -> Option<(Option<Shelf>, String)> {
    let model = model.trim();
    if model.is_empty() || model.len() > MAX_ID_LEN {
        return None;
    }
    let lower = model.to_ascii_lowercase();
    // "claude-opus-5-5[1m]" is the same model with a larger window
    let lower = lower.split('[').next().unwrap_or_default();
    let mut shelf = None;
    let mut parts = lower.rsplit('/');
    let id = parts.next()?;
    for vendor in parts {
        // the first one is where it was bought: "openrouter/anthropic/..."
        shelf = Some(shelf_of_vendor(vendor)?);
    }
    Some((shelf, bare_bedrock(id).into_owned()))
}

/// Amazon's "us.anthropic.claude-opus-4-1-20250805-v1:0" as "claude-opus-4-1-20250805".
fn bare_bedrock(id: &str) -> Cow<'_, str> {
    let Some((region, claude)) = id.split_once("anthropic.") else {
        return Cow::Borrowed(id);
    };
    if !(region.is_empty() || region.ends_with('.')) {
        return Cow::Borrowed(id);
    }
    let bare = claude.split(':').next().unwrap_or(claude);
    let bare = match bare.rsplit_once("-v") {
        Some((head, v)) if v.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => bare,
    };
    Cow::Owned(bare.replace('@', "-"))
}

// ---- lookup ------------------------------------------------------------------------------------

/// The prices in use, indexed.
struct List {
    rows: Vec<Row>,
    /// Per shelf: every id as listed, and in its canonical spelling where that is unambiguous.
    index: [HashMap<String, usize>; 4],
}

impl List {
    /// The rows of `file`, and those of `older` it does not have.
    fn new(file: &PriceFile, older: &PriceFile) -> Self {
        let mut rows = Vec::new();
        let mut index: [HashMap<String, usize>; 4] = Default::default();
        let extra = older
            .models
            .iter()
            .filter(|(key, _)| !file.models.contains_key(*key));
        let mut other_spellings: HashMap<(usize, String), Vec<(bool, usize)>> = HashMap::new();
        for (key, row) in file.models.iter().chain(extra) {
            let (shelf, id) = Shelf::of_key(key);
            let at = rows.len();
            rows.push(row.clone());
            index[shelf as usize].insert(id.to_string(), at);
            let dated = undated(id).len() != id.len();
            other_spellings
                .entry((shelf as usize, canonical(id)))
                .or_default()
                .push((dated, at));
        }
        for ((shelf, id), found) in other_spellings {
            // an id without a date is the one meant; several dates count only at one price
            let undated: Vec<usize> = found.iter().filter(|f| !f.0).map(|f| f.1).collect();
            let of: Vec<usize> = if undated.is_empty() {
                found.iter().map(|f| f.1).collect()
            } else {
                undated
            };
            if of.iter().all(|&at| rows[at] == rows[of[0]]) {
                index[shelf].entry(id).or_insert(of[0]);
            }
        }
        // Some lists sell the fast mode as a model of its own.
        for shelf in &index {
            for (id, &at) in shelf {
                let normal = id
                    .strip_suffix("-fast")
                    .and_then(|id| index[Shelf::Maker as usize].get(id));
                if let Some(&normal) = normal.filter(|&&n| rows[n].fast.is_none()) {
                    rows[normal].fast = Some(rows[at].price);
                }
            }
        }
        Self { rows, index }
    }

    /// The row of a model, and whether its id asks for the fast price.
    fn find(&self, provider: ProviderKind, model: &str) -> Option<(&Row, bool)> {
        let (shelf, id) = split_model(model)?;
        let first = shelf.unwrap_or(match provider {
            ProviderKind::Copilot => Shelf::Copilot,
            _ => Shelf::Maker,
        });
        let mut id = id.as_str();
        let mut fast = false;
        loop {
            if let Some(row) = self.find_spelling(first, id) {
                return Some((row, fast));
            }
            let (rest, was_fast) = without_effort(id)?;
            id = rest;
            fast |= was_fast;
        }
    }

    fn find_spelling(&self, first: Shelf, id: &str) -> Option<&Row> {
        let get = |id: &str| {
            let others = Shelf::ALL.into_iter().filter(|s| *s != first);
            std::iter::once(first)
                .chain(others)
                .find_map(|s| self.index[s as usize].get(id))
                .map(|&at| &self.rows[at])
        };
        if let Some(row) = get(id) {
            return Some(row);
        }
        let plain = canonical(id);
        get(&plain)
            .or_else(|| get(&family_first(&plain)?))
            // the same version before and after its release
            .or_else(|| get(&format!("{plain}-preview")))
            .or_else(|| get(plain.strip_suffix("-preview")?))
    }
}

static LIST: LazyLock<RwLock<List>> = LazyLock::new(|| {
    let built_in = built_in();
    RwLock::new(List::new(built_in, built_in))
});

/// The copy in the exe. Empty only if that file is broken, which a test rules out.
pub fn built_in() -> &'static PriceFile {
    static FILE: LazyLock<PriceFile> = LazyLock::new(|| {
        PriceFile::parse(BUILT_IN.as_bytes()).unwrap_or_else(|| PriceFile {
            source: String::new(),
            format: FORMAT,
            fetched: 0,
            checked: 0,
            etag: None,
            listed: 0,
            models: BTreeMap::new(),
        })
    });
    &FILE
}

fn with_list<T>(read: impl FnOnce(&List) -> T) -> T {
    read(&LIST.read().unwrap_or_else(|e| e.into_inner()))
}

/// Use `file` from now on. Every price asked for afterwards comes from it.
fn put_to_use(file: &PriceFile) {
    let list = List::new(file, built_in());
    *LIST.write().unwrap_or_else(|e| e.into_inner()) = list;
}

/// What one million tokens of a request cost. `prompt` picks the long-prompt price where a model
/// has one. None: no known price, which is never the same as free.
pub fn price_for(
    provider: ProviderKind,
    model: &str,
    speed: Speed,
    prompt_tokens: u64,
) -> Option<Price> {
    look_up(provider, model, speed, |row| row.tier(prompt_tokens))
}

/// The price tier of one request, small enough to keep beside its token counts: 0 is the normal
/// price, higher numbers are the model's long-prompt steps in rising order.
pub fn tier_for(provider: ProviderKind, model: &str, tokens: &Tokens) -> u8 {
    with_list(|list| {
        list.find(provider, model)
            .map_or(0, |(row, _)| row.tier(tokens.prompt()))
    })
}

/// The price of a tier from [`tier_for`].
pub fn price_of_tier(provider: ProviderKind, model: &str, speed: Speed, tier: u8) -> Option<Price> {
    look_up(provider, model, speed, |_| tier)
}

fn look_up(
    provider: ProviderKind,
    model: &str,
    speed: Speed,
    tier: impl FnOnce(&Row) -> u8,
) -> Option<Price> {
    let found = with_list(|list| {
        let (row, fast) = list.find(provider, model)?;
        let speed = if fast { Speed::Fast } else { speed };
        Some(row.price(speed, tier(row)))
    });
    if found.is_none() {
        refresh::missing(model);
    }
    found
}
