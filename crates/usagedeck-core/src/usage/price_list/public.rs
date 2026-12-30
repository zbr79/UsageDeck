//! LiteLLM's public price list, boiled down to the models the tracked tools can run, and the
//! checks it has to pass. The list is edited by many people and arrives from the internet, so a
//! strange price drops that model, and a strange list is not used at all.

use super::{
    bare_bedrock, canonical, is_sane, undated, Long, PriceFile, Row, Shelf, FORMAT, MAX_ID_LEN,
};
use crate::pricing::Price;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

pub const URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const SOURCE: &str = "Prices in dollars per million tokens, taken from LiteLLM's \
    model_prices_and_context_window.json (https://github.com/BerriAI/litellm, MIT License, \
    Copyright (c) 2023 Berri AI)";

/// LiteLLM's names of the sellers that are kept. The makers come first, then hosts that also sell
/// other makers' models, each only adding what the ones before it do not have. The gateways have a
/// shelf of their own.
const SELLERS: [(&str, Shelf); 16] = [
    ("anthropic", Shelf::Maker),
    ("openai", Shelf::Maker),
    ("xai", Shelf::Maker),
    ("gemini", Shelf::Maker),
    ("deepseek", Shelf::Maker),
    ("moonshot", Shelf::Maker),
    ("zai", Shelf::Maker),
    ("minimax", Shelf::Maker),
    ("mistral", Shelf::Maker),
    ("dashscope", Shelf::Maker),
    ("vertex_ai-language-models", Shelf::Maker),
    // Claude models that Anthropic itself no longer sells, for older logs
    ("bedrock_converse", Shelf::Maker),
    ("bedrock", Shelf::Maker),
    ("opencode", Shelf::OpenCode),
    ("opencode_go", Shelf::OpenCodeGo),
    ("github_copilot", Shelf::Copilot),
];
/// Without these the list is not the one we know.
const MUST_HAVE: [&str; 4] = ["claude-", "gpt-", "gemini-", "grok-"];
const MIN_MODELS: usize = 150;
const MAX_MODELS: usize = 3_000;

// ---- the list as published ---------------------------------------------------------------------

/// Dollars per token, as far as the list gives them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Rates {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write_5m: Option<f64>,
    cache_write_1h: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Entry {
    seller: String,
    mode: String,
    /// Prompt size the rates start above (0: every prompt) -> normal and priority rates.
    rates: BTreeMap<u64, (Rates, Rates)>,
    /// How many times the normal price the fast mode costs.
    fast_times: Option<f64>,
}

impl Entry {
    /// Take a price such as `cache_read_input_token_cost_above_272k_tokens_priority`. Prices for
    /// what the tools do not do or report (batches, flex, audio, 12-hour caches) are left out.
    fn set(&mut self, key: &str, value: f64) {
        let field = |r: &'static str| key.strip_prefix(r);
        let (rest, pick): (&str, fn(&mut Rates) -> &mut Option<f64>) =
            if let Some(rest) = field("input_cost_per_token") {
                (rest, |r| &mut r.input)
            } else if let Some(rest) = field("output_cost_per_token") {
                (rest, |r| &mut r.output)
            } else if let Some(rest) = field("cache_read_input_token_cost") {
                (rest, |r| &mut r.cache_read)
            } else if let Some(rest) = field("cache_creation_input_token_cost_above_1hr") {
                (rest, |r| &mut r.cache_write_1h)
            } else if let Some(rest) = field("cache_creation_input_token_cost") {
                (rest, |r| &mut r.cache_write_5m)
            } else {
                return;
            };
        let (rest, priority) = match rest.strip_suffix("_priority") {
            Some(rest) => (rest, true),
            None => (rest, false),
        };
        let over = if rest.is_empty() {
            0
        } else {
            let thousands = rest
                .strip_prefix("_above_")
                .and_then(|r| r.strip_suffix("k_tokens"))
                .and_then(|n| n.parse::<u32>().ok());
            match thousands {
                Some(n) if n > 0 => u64::from(n) * 1_000,
                _ => return,
            }
        };
        let (normal, fast) = self.rates.entry(over).or_default();
        *pick(if priority { fast } else { normal }) = Some(value);
    }

    /// Alibaba's models come with a list of prompt ranges instead.
    fn set_ranges(&mut self, ranges: &Value) {
        for range in ranges.as_array().into_iter().flatten() {
            let from = range["range"][0].as_f64().unwrap_or(-1.0);
            let Some(prices) = range.as_object().filter(|_| from >= 0.0) else {
                continue;
            };
            let mut one = Self::default();
            for (key, value) in prices {
                if let Some(value) = value.as_f64() {
                    one.set(key, value);
                }
            }
            if let Some(rates) = one.rates.remove(&0) {
                self.rates.entry(from as u64).or_insert(rates);
            }
        }
    }
}

struct Entries;

/// Reads the entries one by one: the whole list as a tree would take many times its 7 MB.
impl<'de> Visitor<'de> for Entries {
    type Value = Vec<(String, Entry)>;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a list of models")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut out = Vec::new();
        while let Some(id) = map.next_key::<String>()? {
            let entry: Entry = map.next_value()?;
            if SELLERS.iter().any(|(s, _)| *s == entry.seller) {
                out.push((id, entry));
            }
        }
        Ok(out)
    }
}

impl<'de> Deserialize<'de> for Entry {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(OneEntry)
    }
}

/// One model. Anything that is not an object gives an entry without a seller, which is left out.
struct OneEntry;

impl<'de> Visitor<'de> for OneEntry {
    type Value = Entry;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a model")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entry, A::Error> {
        let mut entry = Entry::default();
        while let Some(key) = map.next_key::<String>()? {
            let wanted = key.contains("_cost")
                || matches!(
                    key.as_str(),
                    "litellm_provider" | "mode" | "provider_specific_entry" | "tiered_pricing"
                );
            if !wanted {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            let value: Value = map.next_value()?;
            match (key.as_str(), &value) {
                ("litellm_provider", Value::String(s)) => entry.seller.clone_from(s),
                ("mode", Value::String(s)) => entry.mode.clone_from(s),
                ("provider_specific_entry", v) => entry.fast_times = v["fast"].as_f64(),
                ("tiered_pricing", v) => entry.set_ranges(v),
                (key, Value::Number(n)) => {
                    if let Some(n) = n.as_f64() {
                        entry.set(key, n);
                    }
                }
                _ => {}
            }
        }
        Ok(entry)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Entry, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Entry::default())
    }

    fn visit_str<E>(self, _: &str) -> Result<Entry, E> {
        Ok(Entry::default())
    }
    fn visit_f64<E>(self, _: f64) -> Result<Entry, E> {
        Ok(Entry::default())
    }
    fn visit_u64<E>(self, _: u64) -> Result<Entry, E> {
        Ok(Entry::default())
    }
    fn visit_i64<E>(self, _: i64) -> Result<Entry, E> {
        Ok(Entry::default())
    }
    fn visit_bool<E>(self, _: bool) -> Result<Entry, E> {
        Ok(Entry::default())
    }
    fn visit_unit<E>(self) -> Result<Entry, E> {
        Ok(Entry::default())
    }
}

// ---- one model ---------------------------------------------------------------------------------

/// A price nobody can mean: negative or far too high.
#[derive(Debug, PartialEq)]
struct Absurd;

/// The full price from what the list gives. None: it says too little, or it says free of a model
/// that is not clearly a free one.
///
/// What is missing follows from `base`, the normal price of the same model, and else from what a
/// token costs without a cache: no discount is known. A cache price of zero counts as missing too:
/// it means that keeping the tokens is free, not that reading the prompt was.
fn price_from(rates: &Rates, base: Option<&Price>, id: &str) -> Result<Option<Price>, Absurd> {
    let million = |dollars: f64| {
        let v = (dollars * 1e12).round() / 1e6;
        if is_sane(v) {
            Ok(v)
        } else {
            Err(Absurd)
        }
    };
    let given = |v: Option<f64>| v.map(million).transpose();
    let (input, output) = (given(rates.input)?, given(rates.output)?);
    let read = given(rates.cache_read)?.filter(|v| *v > 0.0);
    let write_5m = given(rates.cache_write_5m)?.filter(|v| *v > 0.0);
    let write_1h = given(rates.cache_write_1h)?.filter(|v| *v > 0.0);
    let (Some(input), Some(output)) = (input, output.or(base.map(|b| b.output))) else {
        return Ok(None);
    };
    if input == 0.0 && output == 0.0 && is_free_id(id) {
        return Ok(Some(Price::from([0.0; 5])));
    }
    if input == 0.0 || output == 0.0 {
        return Ok(None);
    }
    let like_base = |of: fn(&Price) -> f64| {
        base.filter(|b| b.input > 0.0)
            .map(|b| (input * of(b) / b.input * 1e6).round() / 1e6)
    };
    let cache_write_5m = write_5m
        .or(like_base(|b| b.cache_write_5m))
        .unwrap_or(input);
    Ok(Some(Price {
        input,
        output,
        cache_read: read.or(like_base(|b| b.cache_read)).unwrap_or(input),
        cache_write_5m,
        cache_write_1h: write_1h.or(like_base(|b| b.cache_write_1h)).unwrap_or(
            // Anthropic charges twice the input price for every model; gateways' rows leave it out
            if id.starts_with("claude-") {
                input * 2.0
            } else {
                cache_write_5m
            },
        ),
    }))
}

fn is_free_id(id: &str) -> bool {
    id.ends_with("-free") || id.ends_with(":free")
}

fn row_from(entry: &Entry, id: &str) -> Result<Option<Row>, Absurd> {
    let Some((normal, priority)) = entry.rates.get(&0) else {
        return Ok(None);
    };
    let Some(price) = price_from(normal, None, id)? else {
        return Ok(None);
    };
    let times = entry.fast_times.filter(|t| (1.0..=20.0).contains(t));
    let fast_of = |price: &Price, priority: &Rates| match times {
        Some(times) => {
            let scaled = <[f64; 5]>::from(*price).map(|v| (v * times * 1e6).round() / 1e6);
            Ok(Some(Price::from(scaled)))
        }
        None => price_from(priority, Some(price), id),
    };
    let mut row = Row {
        fast: fast_of(&price, priority)?,
        price,
        long: Vec::new(),
    };
    for (&over, (normal, priority)) in entry.rates.range(1..) {
        if let Some(price) = price_from(normal, Some(&row.price), id)? {
            row.long.push(Long {
                over,
                price,
                fast: fast_of(&price, priority)?,
            });
        }
    }
    if row.is_sane() {
        Ok(Some(row))
    } else {
        Err(Absurd)
    }
}

/// Whether everything a gateway's entry says is what the maker's own row says too.
fn agrees(entry: &Entry, maker: &Row, id: &str) -> bool {
    let Ok(Some(row)) = row_from(entry, id) else {
        return false;
    };
    let same = |rates: &Rates, a: &Price, b: &Price| {
        let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
        let given = |v: Option<f64>| v.is_some_and(|v| v > 0.0);
        near(a.input, b.input)
            && near(a.output, b.output)
            && (!given(rates.cache_read) || near(a.cache_read, b.cache_read))
            && (!given(rates.cache_write_5m) || near(a.cache_write_5m, b.cache_write_5m))
            && (!given(rates.cache_write_1h) || near(a.cache_write_1h, b.cache_write_1h))
    };
    let steps_agree = row.long.iter().all(|l| {
        let rates = entry.rates.get(&l.over).map(|r| r.0).unwrap_or_default();
        let mut of_maker = maker.long.iter();
        of_maker.any(|m| m.over == l.over && same(&rates, &l.price, &m.price))
    });
    same(&entry.rates[&0].0, &row.price, &maker.price) && steps_agree
}

// ---- the whole list ----------------------------------------------------------------------------

/// The id as the seller writes it, or None for what is not a text model of theirs.
fn id_of<'a>(key: &'a str, entry: &Entry) -> Option<&'a str> {
    if !matches!(entry.mode.as_str(), "chat" | "responses") {
        return None;
    }
    let id = match key.split_once('/') {
        Some((seller, id)) if seller == entry.seller => id,
        Some(_) => return None,
        None => key,
    };
    // Amazon's worldwide price is Anthropic's; its regions cost more
    let amazon = entry.seller.starts_with("bedrock");
    let worldwide_claude = id.starts_with("anthropic.claude-") && id.contains("-20");
    let fine = !id.is_empty()
        && (!amazon || worldwide_claude)
        && id.len() <= MAX_ID_LEN
        && !id.starts_with("ft:")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:@".contains(&b));
    fine.then_some(id)
}

/// Boil the public list down. `last` is the file in use: a list much smaller than the one it came
/// from, or with wholly different prices, is refused, and models that are no longer listed keep
/// their last price, for the record of what was used back then.
pub fn boil_down(
    text: &[u8],
    last: &PriceFile,
    etag: Option<String>,
    now: i64,
) -> Result<PriceFile, String> {
    let mut json = serde_json::Deserializer::from_slice(text);
    let entries = json
        .deserialize_map(Entries)
        .and_then(|e| json.end().map(|()| e))
        .map_err(|e| format!("not a complete list ({:?})", e.classify()))?;

    let mut models: BTreeMap<String, Row> = BTreeMap::new();
    // canonical spelling -> key and seller of the maker's row
    let mut makers: HashMap<String, (String, usize)> = HashMap::new();
    let mut absurd = 0;
    for (rank, (seller, shelf)) in SELLERS.iter().enumerate() {
        for (key, entry) in entries.iter().filter(|(_, e)| e.seller == *seller) {
            let Some(id) = id_of(key, entry) else {
                continue;
            };
            let id = bare_bedrock(id).to_ascii_lowercase();
            let same_model = makers.get(&canonical(&id));
            if *shelf == Shelf::Maker && same_model.is_some_and(|(_, r)| *r < rank) {
                continue;
            }
            let row = match row_from(entry, &id) {
                Ok(Some(row)) => row,
                Ok(None) => continue,
                Err(Absurd) => {
                    absurd += 1;
                    continue;
                }
            };
            if *shelf == Shelf::Maker {
                let undated_too = undated(&id).len() == id.len();
                if undated_too || same_model.is_none() {
                    makers.insert(canonical(&id), (id.clone(), rank));
                }
                models.entry(id).or_insert(row);
                continue;
            }
            // The gateways' entries leave out long-prompt, fast and 1-hour prices. Where all they
            // do say is the maker's price, the maker's whole row is the better one.
            let maker = same_model.and_then(|(key, _)| models.get(key));
            let row = match maker {
                Some(maker) if agrees(entry, maker, &id) => maker.clone(),
                _ => row,
            };
            models.insert(format!("{}{id}", shelf.prefix()), row);
        }
    }

    let listed = models.len();
    if absurd > listed / 50 + 3 {
        return Err(format!("{absurd} models with absurd prices"));
    }
    if !(MIN_MODELS..=MAX_MODELS).contains(&listed) || listed < last.listed / 2 {
        return Err(format!("{listed} models, {} before", last.listed));
    }
    if let Some(missing) = MUST_HAVE
        .iter()
        .find(|p| !models.keys().any(|k| k.starts_with(**p)))
    {
        return Err(format!("no {missing} models"));
    }
    // Prices change, but not tenfold and not for many models at once: that is another unit.
    let (mut common, mut far_off) = (0, 0);
    for (key, row) in &models {
        if let Some(before) = last.models.get(key).filter(|b| b.price.input > 0.0) {
            common += 1;
            let ratio = row.price.input / before.price.input;
            far_off += usize::from(!(0.1..=10.0).contains(&ratio));
        }
    }
    if far_off > common / 10 {
        return Err(format!("{far_off} of {common} prices changed tenfold"));
    }

    for (key, row) in &last.models {
        if models.len() >= MAX_MODELS {
            break;
        }
        models.entry(key.clone()).or_insert_with(|| row.clone());
    }
    Ok(PriceFile {
        source: SOURCE.into(),
        format: FORMAT,
        fetched: now,
        checked: now,
        etag,
        listed,
        models,
    })
}

#[cfg(test)]
mod tests;
