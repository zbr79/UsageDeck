//! Cursor keeps no usage on the PC. The events its card already downloads (this billing cycle's,
//! one per request) are turned into records here; nothing is asked for a second time.

use super::db;
use crate::providers::cursor_usage::UsageEvent;
use crate::usage::{stable_hash, Speed, UsageRecord};
use crate::view::ProviderKind;
use std::collections::HashMap;

/// The records of one account's events. `account` is Cursor's user id. It only goes into the hash
/// that tells the records apart, so two accounts with the same request at the same time stay two.
///
/// The whole cycle comes again with every download, so an event must have the same key each time:
/// its time and model, and its place among different events that share both.
pub(crate) fn records(account: &str, events: &[UsageEvent]) -> Vec<UsageRecord> {
    let mut same_moment: HashMap<(i64, &str), Vec<&UsageEvent>> = HashMap::new();
    let mut records = Vec::new();
    for event in events {
        let model = event.model.as_deref().unwrap_or("unknown");
        let Some(t) = event.time_ms.filter(|t| db::plausible_time(*t)) else {
            continue;
        };
        // what the card does not count either
        if event.is_errored() || model.len() > db::MAX_MODEL_LEN {
            continue;
        }
        let tokens = event
            .tokens
            .filter(db::plausible_tokens)
            .unwrap_or_default();
        // What the plan was charged, else what Cursor says the tokens are worth. A 0 is left out
        // of the reply, so it cannot be told from "not known".
        let cents = [event.charged_cents, event.tokens_cents]
            .into_iter()
            .find(|c| *c > 0.0);
        if tokens.is_empty() && cents.is_none() {
            continue;
        }
        let others = same_moment.entry((t, model)).or_default();
        if others.contains(&event) {
            continue; // an event that arrived during the download moved this one to the next page
        }
        let place = others.len();
        others.push(event);

        // Cursor sells the fast mode of these as a model; elsewhere "-fast" is part of the name
        let fast =
            model.ends_with("-fast") && ["claude-", "gpt-"].iter().any(|m| model.starts_with(m));
        records.push(UsageRecord {
            t,
            provider: ProviderKind::Cursor,
            model: model.to_string(),
            price_model: model.strip_prefix("cursor-").map(str::to_string),
            project: None,
            session: None,
            tokens,
            reasoning: 0,
            speed: if fast { Speed::Fast } else { Speed::Standard },
            reported_usd: cents.map(|c| c / 100.0),
            key: Some(stable_hash(&[
                "cursor",
                account,
                &t.to_string(),
                model,
                &place.to_string(),
            ])),
        });
    }
    records
}
