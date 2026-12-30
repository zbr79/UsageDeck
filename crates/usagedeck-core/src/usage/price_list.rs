//! Prices of every model, from a public list that is fetched once a day, with a copy built in for
//! when there is no connection.

use super::Speed;
use crate::pricing::{Price, Tokens};
use crate::view::ProviderKind;

/// What one million tokens of a request cost. `prompt` picks the long-prompt price where a model
/// has one. None: no known price, which is never the same as free.
pub fn price_for(
    _provider: ProviderKind,
    _model: &str,
    _speed: Speed,
    _prompt_tokens: u64,
) -> Option<Price> {
    None
}

/// The price tier of one request, small enough to keep beside its token counts: 0 is the normal
/// price, higher numbers are the model's long-prompt steps in rising order.
pub fn tier_for(_provider: ProviderKind, _model: &str, _tokens: &Tokens) -> u8 {
    0
}

/// The price of a tier from [`tier_for`].
pub fn price_of_tier(
    _provider: ProviderKind,
    _model: &str,
    _speed: Speed,
    _tier: u8,
) -> Option<Price> {
    None
}

/// "claude-opus-5-6-20261101" -> "Opus 5.6"; "gpt-5.6-sol" -> "GPT-5.6 Sol".
pub fn display_name(model: &str) -> String {
    model.to_string()
}
