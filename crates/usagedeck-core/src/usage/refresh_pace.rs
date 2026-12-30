//! How often to ask each provider: more often while its meter climbs quickly.

use crate::view::ProviderKind;
use std::time::Duration;

/// How long a provider's reading stays good right now. `base` is the provider's normal time, which
/// is also the longest this ever returns.
pub fn ttl(_provider: ProviderKind, base: Duration) -> Duration {
    base
}
