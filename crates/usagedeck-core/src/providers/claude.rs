//! Claude usage per signed-in account (Claude desktop token, then Claude Code token).
//! Port of lib/claude.ts and app/api/claude/route.ts.
//!
//! Credentials belong to Claude Code / Claude desktop. This module only ever reads them:
//! refreshing would rotate the refresh token out from under the owning app and log it out.
//!
//! Fixed against the old code: the identity (email) comes from the same app as the token. A
//! Claude desktop token is filed under Claude Code's email only when both apps are signed into
//! the same account (desktop `lastKnownAccountUuid` == `~/.claude.json` `oauthAccount.accountUuid`),
//! or when Claude Code was signed into that account earlier (`claude-identities.json` remembers
//! each account id Claude Code has shown with its email).
//!
//! Over that local guess, the live token is filed under the account its `oauth/profile` reply
//! names, with that reply's plan, and nameless "Claude desktop" rows are dropped.

use super::claude_resets::{self, AtWallRead, ClaudeResets};
use super::{
    collect_accounts, CachedProvider, FetchError, LiveAccount, ProviderError, TrackedAccount,
};
use crate::history::{
    append as append_history, Reading, WindowReading, FIVE_HOUR, HISTORY_FILE, WEEKLY,
};
use crate::win::os_crypt::{app_key, unseal};
use crate::Core;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// The same reply with the banked resets (`cedar_ember`), as Claude Code asks for it.
const USAGE_WITH_RESETS_URL: &str = "https://api.anthropic.com/api/oauth/usage?cedar_ember=1";
/// The read Claude Code makes at a limit, the only one that reports the weekly 5-hour reset.
const USAGE_AT_LIMIT_URL: &str = "https://api.anthropic.com/api/oauth/usage?at_wall=1&skip_spend=1";
/// Claude Code's own User-Agent; the reset programs are offered only to it.
const USER_AGENT: &str = "claude-cli/2.1.293 (external, cli)";
const SECTION: &str = "claude";
const PROVIDER: &str = "claude";
/// Account id -> email, learned from `~/.claude.json` whenever Claude Code is signed in.
const IDENTITIES_FILE: &str = "claude-identities.json";

/// This endpoint rate-limits hard: a good value is reused for 60 s, a failure for 120 s.
static CACHE: LazyLock<CachedProvider<ClaudeUsage>> = LazyLock::new(|| {
    CachedProvider::new(
        SECTION,
        Duration::from_secs(60),
        Some(Duration::from_secs(120)),
    )
});

/// Invalidate Claude's in-memory TTL cache so an explicit Refresh now fetches live data.
pub fn clear_cache() {
    CACHE.invalidate(None);
}

// ---- JSON shapes (lib/types.ts) -------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeWindow {
    pub percent: Option<f64>,
    pub resets_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeUsage {
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub signed_in: bool,
    pub subscribed: bool,
    pub subscription_type: Option<String>,
    pub plan_name: Option<String>,
    pub five_hour: ClaudeWindow,
    pub weekly: ClaudeWindow,
    pub weekly_opus: Option<ClaudeWindow>,
    pub weekly_sonnet: Option<ClaudeWindow>,
    /// The weekly limits of single models (`limits[].kind == "weekly_scoped"`), in reply order.
    #[serde(default)]
    pub weekly_scoped: Vec<ClaudeScopedWindow>,
    /// Resets in hand (`ClaudeResets::total`), for the card's badge. None when none are listed.
    pub reset_credits: Option<i64>,
    #[serde(default)]
    pub resets: Option<ClaudeResets>,
    pub billing_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub org_uuid: Option<String>,
}

/// A weekly limit of its own for one model, e.g. Fable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeScopedWindow {
    /// The model's display name, else its id, else "Model".
    pub label: String,
    pub percent: Option<f64>,
    pub resets_at: Option<String>,
    /// The model's use in percentage points of the overall weekly bar
    /// (`weekly_scoped_shares[].used_percent_of_weekly`). Not a share of the weekly use: the reply
    /// that showed Fable at 23% of an allowance of 50% of weekly said 12 (23 x 50 / 100 = 11.5).
    pub share_pct_of_weekly: Option<f64>,
    /// How much of the weekly limit the model may use, in percent of weekly.
    pub allowance_pct_of_weekly: Option<f64>,
}

// ---- the usage reply ------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum ResetValue {
    Seconds(f64),
    Text(String),
}

#[derive(Clone, Debug, Deserialize)]
struct WindowReply {
    utilization: Option<f64>,
    percent: Option<f64>,
    resets_at: Option<ResetValue>,
    #[serde(rename = "resetsAt")]
    resets_at_camel: Option<ResetValue>,
}

/// The `oauth/usage` reply. A window of the wrong type, or a reply holding neither the 5-hour
/// nor the weekly window, is `SchemaChanged` (never an all-null success).
#[derive(Clone, Debug, Deserialize)]
pub struct UsageReply {
    five_hour: Option<WindowReply>,
    seven_day: Option<WindowReply>,
    seven_day_opus: Option<WindowReply>,
    seven_day_sonnet: Option<WindowReply>,
    #[serde(flatten)]
    rest: Map<String, Value>,
}

pub fn parse_usage_reply(bytes: &[u8]) -> Result<UsageReply, ProviderError> {
    let value: Value = super::parse_reply(bytes)?;
    let has_window = value
        .as_object()
        .is_some_and(|o| o.contains_key("five_hour") || o.contains_key("seven_day"));
    if !has_window {
        log::warn!("claude usage reply holds no usage window");
        return Err(ProviderError::SchemaChanged);
    }
    serde_json::from_value(value).map_err(|e| {
        log::warn!("claude usage reply did not match its type: {e}");
        ProviderError::SchemaChanged
    })
}

fn iso(d: DateTime<Utc>) -> String {
    d.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn window_of(w: Option<&WindowReply>) -> ClaudeWindow {
    let Some(w) = w else {
        return ClaudeWindow {
            percent: None,
            resets_at: None,
        };
    };
    let resets_at = match w.resets_at.as_ref().or(w.resets_at_camel.as_ref()) {
        Some(ResetValue::Seconds(s)) => {
            DateTime::from_timestamp_millis((s * 1000.0) as i64).map(iso)
        }
        Some(ResetValue::Text(t)) => DateTime::parse_from_rfc3339(t.trim())
            .ok()
            .map(|d| iso(d.with_timezone(&Utc))),
        None => None,
    };
    ClaudeWindow {
        percent: w.utilization.or(w.percent),
        resets_at,
    }
}

/// Every `weekly_scoped` entry of the reply's `limits`, with its `weekly_scoped_shares` entry
/// (matched by `limit_index`, an index into `limits`). Read leniently from the untyped rest of
/// the reply: an entry of an unknown shape is skipped, never a failed reply.
fn scoped_limits_of(rest: &Map<String, Value>) -> Vec<ClaudeScopedWindow> {
    let Some(limits) = rest.get("limits").and_then(Value::as_array) else {
        return Vec::new();
    };
    let shares = rest
        .get("weekly_scoped_shares")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let share_of = |index: usize, key: &str| {
        shares
            .iter()
            .find(|s| s.get("limit_index").and_then(Value::as_u64) == Some(index as u64))
            .and_then(|s| s.get(key))
            .and_then(Value::as_f64)
    };
    limits
        .iter()
        .enumerate()
        .filter(|(_, l)| l.get("kind").and_then(Value::as_str) == Some("weekly_scoped"))
        .filter_map(|(index, l)| {
            let window = window_of(Some(
                &serde_json::from_value::<WindowReply>(l.clone()).ok()?,
            ));
            let model = l.pointer("/scope/model");
            let name = |k: &str| {
                model
                    .and_then(|m| m.get(k))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            Some(ClaudeScopedWindow {
                label: name("display_name")
                    .or_else(|| name("id"))
                    .unwrap_or("Model")
                    .to_string(),
                percent: window.percent,
                resets_at: window.resets_at,
                share_pct_of_weekly: share_of(index, "used_percent_of_weekly"),
                allowance_pct_of_weekly: share_of(index, "allowance_percent_of_weekly"),
            })
        })
        .collect()
}

// ---- local sign-ins -------------------------------------------------------------------------

#[derive(Clone, PartialEq)]
pub struct ClaudeToken {
    pub token: String,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub expires_at: Option<i64>,
    pub expired: bool,
}

impl std::fmt::Debug for ClaudeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeToken")
            .field("token", &"<redacted>")
            .field("subscription_type", &self.subscription_type)
            .field("rate_limit_tier", &self.rate_limit_tier)
            .field("expires_at", &self.expires_at)
            .field("expired", &self.expired)
            .finish()
    }
}

fn is_expired(expires_at: Option<i64>) -> bool {
    expires_at.is_some_and(|t| t <= Utc::now().timestamp_millis())
}

fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

/// Pick the best token: live Claude Code > any live > expired ones (an expired token still tells
/// us the plan, just not the usage).
pub fn pick_token(entries: &Value) -> Option<ClaudeToken> {
    let mut candidates: Vec<(u8, ClaudeToken)> = Vec::new();
    for (name, entry) in entries.as_object()? {
        let Some(token) = entry
            .get("token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        let expires_at = entry
            .get("expiresAt")
            .and_then(Value::as_f64)
            .map(|t| t as i64);
        let expired = is_expired(expires_at);
        let rank = if expired { 2 } else { 0 } + if name.contains("claude_code") { 0 } else { 1 };
        candidates.push((
            rank,
            ClaudeToken {
                token: token.to_string(),
                subscription_type: str_of(entry.get("subscriptionType")),
                rate_limit_tier: str_of(entry.get("rateLimitTier")),
                expires_at,
                expired,
            },
        ));
    }
    candidates.sort_by_key(|(rank, _)| *rank); // stable, like Array.sort
    candidates.into_iter().next().map(|(_, t)| t)
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn desktop_config_dirs() -> Vec<PathBuf> {
    desktop_config_dirs_in(
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
        std::env::var_os("APPDATA").map(PathBuf::from),
    )
}

/// Claude desktop config dirs, newest location first: each folder under
/// %LOCALAPPDATA%\Claude-Data (where Claude keeps its data since 2026-11), the MSIX package's
/// virtualised Roaming dir, then %APPDATA%\Claude. The older two can hold a long-expired sign-in
/// left behind by the move, so they must come last: the first dir with a token wins.
fn desktop_config_dirs_in(local: Option<PathBuf>, roaming: Option<PathBuf>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(local) = local {
        if let Ok(entries) = std::fs::read_dir(local.join("Claude-Data")) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    dirs.push(entry.path());
                }
            }
        }
        if let Ok(entries) = std::fs::read_dir(local.join("Packages")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if entry.file_type().is_ok_and(|t| t.is_dir()) && name.starts_with("claude_") {
                    dirs.push(
                        entry
                            .path()
                            .join("LocalCache")
                            .join("Roaming")
                            .join("Claude"),
                    );
                }
            }
        }
    }
    if let Some(roaming) = roaming {
        dirs.push(roaming.join("Claude"));
    }
    dirs
}

/// Claude desktop's token and the account it was signed into (`lastKnownAccountUuid`).
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopToken {
    pub token: ClaudeToken,
    pub account_uuid: Option<String>,
}

fn read_desktop_token() -> Option<DesktopToken> {
    for dir in desktop_config_dirs() {
        let Some(config) = read_json(&dir.join("config.json")) else {
            continue;
        };
        let sealed = config
            .get("oauth:tokenCacheV2")
            .or_else(|| config.get("oauth:tokenCache"));
        if !sealed.is_some_and(Value::is_string) {
            continue;
        }
        let Some(key) = app_key(&dir.join("Local State")) else {
            continue;
        };
        let Some(raw) = unseal(&key, sealed) else {
            continue;
        };
        let Ok(entries) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(token) = pick_token(&entries) {
            return Some(DesktopToken {
                token,
                account_uuid: str_of(config.get("lastKnownAccountUuid")),
            });
        }
    }
    None
}

fn read_cli_token() -> Option<ClaudeToken> {
    let creds = read_json(&home().join(".claude").join(".credentials.json"))?;
    let oauth = creds.get("claudeAiOauth")?;
    let token = oauth.get("accessToken")?.as_str()?.to_string();
    let expires_at = oauth
        .get("expiresAt")
        .and_then(Value::as_f64)
        .map(|t| t as i64);
    Some(ClaudeToken {
        token,
        subscription_type: str_of(oauth.get("subscriptionType")),
        rate_limit_tier: str_of(oauth.get("rateLimitTier")),
        expires_at,
        expired: is_expired(expires_at),
    })
}

/// The Claude Code account (`~/.claude.json` `oauthAccount`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeAccount {
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub billing_type: Option<String>,
    pub organization_type: Option<String>,
    pub seat_tier: Option<String>,
    pub org_uuid: Option<String>,
    pub account_uuid: Option<String>,
    /// The plan's rate-limit tier as Claude Code last fetched it from the profile; fresher than
    /// the tier saved with a token, which is fixed at sign-in and misses a later plan change.
    pub rate_limit_tier: Option<String>,
}

pub fn account_of(claude_json: &Value) -> ClaudeAccount {
    let o = claude_json.get("oauthAccount");
    let get = |k: &str| str_of(o.and_then(|o| o.get(k)));
    ClaudeAccount {
        email: get("emailAddress"),
        display_name: get("displayName"),
        billing_type: get("billingType"),
        organization_type: get("organizationType"),
        seat_tier: get("seatTier"),
        org_uuid: get("organizationUuid"),
        account_uuid: get("accountUuid"),
        rate_limit_tier: get("organizationRateLimitTier").or_else(|| get("userRateLimitTier")),
    }
}

/// The account a token belongs to, from the `oauth/profile` reply. None when the reply names no
/// account. This is the only identity that always matches the token: on this PC
/// (2026-10-28) `~/.claude.json` named one account while `.credentials.json` held another's token.
pub fn profile_account_of(reply: &Value) -> Option<ClaudeAccount> {
    let a = reply.get("account")?;
    let o = reply.get("organization");
    let get = |k: &str| str_of(o.and_then(|o| o.get(k))).filter(|s| !s.is_empty());
    let email = str_of(a.get("email")).filter(|s| !s.trim().is_empty())?;
    Some(ClaudeAccount {
        email: Some(email),
        display_name: str_of(a.get("display_name")).or_else(|| str_of(a.get("full_name"))),
        billing_type: get("billing_type"),
        organization_type: get("organization_type"),
        seat_tier: get("seat_tier"),
        org_uuid: get("uuid"),
        account_uuid: str_of(a.get("uuid")),
        rate_limit_tier: get("rate_limit_tier"),
    })
}

fn read_cli_account() -> ClaudeAccount {
    read_json(&home().join(".claude.json"))
        .map(|v| account_of(&v))
        .unwrap_or_default()
}

pub fn plan_name_of(
    subscription_type: Option<&str>,
    organization_type: Option<&str>,
    rate_limit_tier: Option<&str>,
) -> Option<String> {
    let raw = [subscription_type, organization_type, rate_limit_tier]
        .into_iter()
        .flatten()
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if raw.is_empty() {
        return None;
    }
    // Claude renamed its plans: Max 20x is now Ultra, Max 5x is now Max. The local tier names may
    // still say max_20x / max_5x, so "20x" must be checked before "max".
    let named = [
        ("ultra", "Ultra"),
        ("20x", "Ultra"),
        ("max", "Max"),
        ("pro", "Pro"),
        ("free", "Free"),
        ("team", "Team"),
        ("enterprise", "Enterprise"),
    ];
    for (needle, name) in named {
        if raw.contains(needle) {
            return Some(name.to_string());
        }
    }
    subscription_type.or(organization_type).map(str::to_string)
}

pub fn build_usage(
    account: &ClaudeAccount,
    token: Option<&ClaudeToken>,
    reply: Option<&UsageReply>,
) -> ClaudeUsage {
    let subscription_type = token.and_then(|t| t.subscription_type.clone());
    let resets = reply.and_then(|r| claude_resets::resets_of(&r.rest, Utc::now()));
    let rate_limit_tier = account
        .rate_limit_tier
        .clone()
        .or_else(|| token.and_then(|t| t.rate_limit_tier.clone()));
    ClaudeUsage {
        email: account.email.clone(),
        display_name: account.display_name.clone(),
        signed_in: token.is_some(),
        subscribed: subscription_type.is_some()
            || account.billing_type.as_deref().is_some_and(|b| b != "none")
            || account.seat_tier.is_some(),
        plan_name: plan_name_of(
            subscription_type.as_deref(),
            account.organization_type.as_deref(),
            rate_limit_tier.as_deref(),
        ),
        subscription_type,
        five_hour: window_of(reply.and_then(|r| r.five_hour.as_ref())),
        weekly: window_of(reply.and_then(|r| r.seven_day.as_ref())),
        weekly_opus: reply
            .and_then(|r| r.seven_day_opus.as_ref())
            .map(|w| window_of(Some(w))),
        weekly_sonnet: reply
            .and_then(|r| r.seven_day_sonnet.as_ref())
            .map(|w| window_of(Some(w))),
        weekly_scoped: reply.map_or_else(Vec::new, |r| scoped_limits_of(&r.rest)),
        reset_credits: resets.as_ref().map(ClaudeResets::total),
        resets,
        billing_type: account.billing_type.clone(),
        rate_limit_tier,
        org_uuid: account.org_uuid.clone(),
    }
}

/// The account Claude is signed into now. Claude keeps only that one token.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveClaude {
    pub id: String,
    pub label: Option<String>,
    /// The identity of the app whose token is used (empty when it is unknown).
    pub account: ClaudeAccount,
    pub token: Option<ClaudeToken>,
}

/// Account ids (trimmed, lower case) and the email Claude Code showed for each.
pub type Identities = BTreeMap<String, String>;

fn uuid_key(uuid: &str) -> String {
    uuid.trim().to_lowercase()
}

/// The id a Claude desktop sign-in gets when its email is unknown.
fn desktop_id(uuid: &str) -> String {
    format!("desktop-{}", uuid_key(uuid))
}

pub fn identities_of(v: Option<&Value>) -> Identities {
    v.and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .filter_map(|(k, v)| {
                    let email = v.as_str()?.trim();
                    (!k.trim().is_empty() && !email.is_empty())
                        .then(|| (uuid_key(k), email.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Add Claude Code's current account to `known`; true when that changed it.
pub fn learn_identity(known: &mut Identities, account: &ClaudeAccount) -> bool {
    let (Some(uuid), Some(email)) = (&account.account_uuid, &account.email) else {
        return false;
    };
    let (uuid, email) = (uuid_key(uuid), email.trim().to_string());
    if uuid.is_empty() || email.is_empty() || known.get(&uuid) == Some(&email) {
        return false;
    }
    known.insert(uuid, email);
    true
}

/// Choose the token as the old code did (live desktop > live CLI > expired desktop > expired
/// CLI), then take the identity from the same app as that token. A desktop sign-in into another
/// account is filed under that account's email when Claude Code has shown it before (`known`).
pub fn resolve_live(
    cli_account: ClaudeAccount,
    desktop: Option<DesktopToken>,
    cli: Option<ClaudeToken>,
    known: &Identities,
) -> Option<LiveClaude> {
    let desktop_live = desktop.as_ref().is_some_and(|d| !d.token.expired);
    let cli_live = cli.as_ref().is_some_and(|t| !t.expired);
    let use_desktop = desktop_live || (desktop.is_some() && !cli_live);
    if use_desktop {
        let d = desktop.expect("checked above");
        let same_account = matches!(
            (&d.account_uuid, &cli_account.account_uuid),
            (Some(a), Some(b)) if a.trim().eq_ignore_ascii_case(b.trim())
        );
        if !same_account {
            let uuid = d.account_uuid.as_deref().map(uuid_key).unwrap_or_default();
            if let Some(email) = known.get(&uuid) {
                let account = ClaudeAccount {
                    email: Some(email.clone()),
                    account_uuid: Some(uuid),
                    ..ClaudeAccount::default()
                };
                return Some(live_with(account, Some(d.token)));
            }
            // Claude desktop is signed into an account we hold no email for: never borrow
            // Claude Code's identity for it.
            let id = if uuid.is_empty() {
                "claude-desktop".to_string()
            } else {
                desktop_id(&uuid)
            };
            return Some(LiveClaude {
                id,
                label: Some("Claude desktop".to_string()),
                account: ClaudeAccount::default(),
                token: Some(d.token),
            });
        }
        return Some(live_with(cli_account, Some(d.token)));
    }
    if cli.is_none() && cli_account.email.is_none() {
        return None;
    }
    Some(live_with(cli_account, cli))
}

fn live_with(account: ClaudeAccount, token: Option<ClaudeToken>) -> LiveClaude {
    let trimmed = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let label = trimmed(&account.email).or_else(|| trimmed(&account.display_name));
    let id = label
        .clone()
        .unwrap_or_else(|| "signed-in".to_string())
        .to_lowercase();
    LiveClaude {
        id,
        label,
        account,
        token,
    }
}

/// Learn `account` into `identities_file` (account id -> email).
fn save_identity(identities_file: &Path, account: &ClaudeAccount) {
    let mut known = identities_of(read_json(identities_file).as_ref());
    if learn_identity(&mut known, account) {
        if let Err(e) = crate::store::write_json_atomic(identities_file, &known) {
            log::warn!("could not save Claude identities: {e}");
        }
    }
}

/// The signed-in account as the local files tell it. Learns Claude Code's current account into
/// `identities_file`.
fn read_live_claude(identities_file: &Path) -> Option<LiveClaude> {
    let account = read_cli_account();
    save_identity(identities_file, &account);
    let known = identities_of(read_json(identities_file).as_ref());
    let desktop = read_desktop_token();
    let cli = if desktop.as_ref().is_some_and(|d| !d.token.expired) {
        None
    } else {
        read_cli_token()
    };
    resolve_live(account, desktop, cli, &known)
}

/// A row id that names no email: a Claude desktop sign-in whose account was unknown.
fn is_nameless_id(id: &str) -> bool {
    id == "claude-desktop" || id.starts_with("desktop-")
}

/// Remembered rows to drop: every nameless "Claude desktop" row except the live one. Such a row
/// can never be fetched again (Claude keeps one token) and duplicates the email row its account
/// gets the next time it is signed in.
pub fn nameless_rows(remembered: &[super::SeenAccount], live_id: Option<&str>) -> Vec<String> {
    remembered
        .iter()
        .filter(|s| is_nameless_id(&s.id) && Some(s.id.as_str()) != live_id)
        .map(|s| s.id.clone())
        .collect()
}

// ---- fetch ----------------------------------------------------------------------------------

async fn send(
    http: &reqwest::Client,
    token: &str,
    url: &str,
) -> Result<reqwest::Response, ProviderError> {
    http.get(url)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("anthropic-version", "2023-06-01")
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| {
            log::warn!("claude usage request failed: {}", e.without_url());
            ProviderError::Network
        })
}

/// The body of a 2xx reply. 401/403 -> AuthRejected, 429 -> RateLimited.
async fn body_of(resp: reqwest::Response) -> Result<Vec<u8>, ProviderError> {
    super::note_retry_after(&resp);
    match resp.status().as_u16() {
        401 | 403 => return Err(ProviderError::AuthRejected),
        429 => return Err(ProviderError::RateLimited),
        s if !(200..300).contains(&s) => return Err(ProviderError::Http(s)),
        _ => {}
    }
    Ok(resp
        .bytes()
        .await
        .map_err(|_| ProviderError::Network)?
        .to_vec())
}

/// GET the usage reply with its banked resets. A 400 or 403 to the reset query is asked once
/// more without it, so a refused query never costs the usage windows.
pub async fn fetch_reply(
    http: &reqwest::Client,
    token: &str,
) -> Result<(UsageReply, Vec<u8>), ProviderError> {
    let mut resp = send(http, token, USAGE_WITH_RESETS_URL).await?;
    if matches!(resp.status().as_u16(), 400 | 403) {
        log::info!(
            "claude usage refused the reset query ({}); asking without it",
            resp.status().as_u16()
        );
        resp = send(http, token, USAGE_URL).await?;
    }
    let bytes = body_of(resp).await?;
    Ok((parse_usage_reply(&bytes)?, bytes))
}

/// The read Claude Code makes at the 5-hour limit. Only its `juniper_tide` is used.
async fn fetch_at_limit(http: &reqwest::Client, token: &str) -> AtWallRead {
    let Ok(resp) = send(http, token, USAGE_AT_LIMIT_URL).await else {
        return AtWallRead::Failed;
    };
    body_of(resp)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<Map<String, Value>>(&b).ok())
        .map_or(AtWallRead::Failed, AtWallRead::Read)
}

/// When and what the last fetch's reset fields were, for the diagnostics report.
static LAST_RESETS: std::sync::Mutex<Option<(i64, String)>> = std::sync::Mutex::new(None);

pub fn last_resets_report() -> Option<(i64, String)> {
    LAST_RESETS.lock().ok().and_then(|r| r.clone())
}

pub const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

/// Profiles by hashed token; a plan or account change comes with a new token or within the hour.
static PROFILES: LazyLock<std::sync::Mutex<HashMap<String, (Instant, ClaudeAccount)>>> =
    LazyLock::new(Default::default);
const PROFILE_TTL: Duration = Duration::from_secs(60 * 60);

/// GET the account a token belongs to (cached per hashed token for an hour).
async fn fetch_profile(http: &reqwest::Client, token: &str) -> Option<ClaudeAccount> {
    let cache_key = super::log_id(token);
    let cached = {
        let m = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
        m.get(&cache_key)
            .filter(|(at, _)| at.elapsed() < PROFILE_TTL)
            .map(|(_, a)| a.clone())
    };
    if cached.is_some() {
        return cached;
    }
    let resp = http
        .get(PROFILE_URL)
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .header("anthropic-version", "2023-06-01")
        .header("User-Agent", "claude-cli/2.1.293")
        .header("Accept", "application/json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| log::warn!("claude profile request failed: {}", e.without_url()))
        .ok()?;
    if !resp.status().is_success() {
        log::warn!("claude profile request returned {}", resp.status().as_u16());
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    let account = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .as_ref()
        .and_then(profile_account_of);
    if account.is_none() {
        log::warn!("claude profile reply names no account");
    }
    let account = account?;
    {
        let mut m = PROFILES.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, (at, _)| at.elapsed() < PROFILE_TTL);
        m.insert(cache_key, (Instant::now(), account.clone()));
    }
    Some(account)
}

/// File the live token under the account Claude's profile reply names, with its current plan.
/// Keeps the local guess when the profile cannot be read.
async fn identify(http: &reqwest::Client, live: LiveClaude, identities_file: &Path) -> LiveClaude {
    let Some(token) = live.token.clone().filter(|t| !t.expired) else {
        return live;
    };
    let Some(account) = fetch_profile(http, &token.token).await else {
        return live;
    };
    let file = identities_file.to_path_buf();
    let learned = account.clone();
    let _ = tokio::task::spawn_blocking(move || save_identity(&file, &learned)).await;
    live_with(account, Some(token))
}

async fn fetch(
    http: reqwest::Client,
    live: LiveClaude,
) -> Result<ClaudeUsage, FetchError<ClaudeUsage>> {
    // Without live numbers, still show the account/plan we know locally; that partial snapshot
    // is never persisted as "last known usage".
    let fallback = build_usage(&live.account, live.token.as_ref(), None);
    let fail = |error| FetchError {
        error,
        fallback: Some(Box::new(fallback.clone())),
    };
    let Some(token) = live.token.as_ref() else {
        return Err(fail(ProviderError::MissingCredentials));
    };
    if token.expired {
        return Err(fail(ProviderError::AuthRejected));
    }
    let (mut reply, _) = fetch_reply(&http, &token.token).await.map_err(fail)?;
    let at_limit = window_of(reply.five_hour.as_ref())
        .percent
        .is_some_and(|p| p >= 100.0);
    let at_wall = if at_limit {
        fetch_at_limit(&http, &token.token).await
    } else {
        AtWallRead::NotAsked
    };
    let report = claude_resets::report(&reply.rest, &at_wall);
    if let Ok(mut last) = LAST_RESETS.lock() {
        *last = Some((Utc::now().timestamp_millis(), report));
    }
    if let AtWallRead::Read(wall) = at_wall {
        if let Some(juniper) = wall.get("juniper_tide") {
            reply.rest.insert("juniper_tide".into(), juniper.clone());
        }
    }
    Ok(build_usage(&live.account, Some(token), Some(&reply)))
}

/// The history reading of a fresh fetch: both windows' percentages and reset times, keyed by the
/// hashed account id. None when the reply carried no window percentage.
pub fn history_reading(account_id: &str, usage: &ClaudeUsage, now: i64) -> Option<Reading> {
    let mut w = BTreeMap::new();
    for (name, window) in [(FIVE_HOUR, &usage.five_hour), (WEEKLY, &usage.weekly)] {
        if let Some(pct) = window.percent {
            w.insert(
                name.to_string(),
                WindowReading {
                    pct,
                    resets_at: window.resets_at.clone(),
                },
            );
        }
    }
    (!w.is_empty()).then(|| Reading {
        t: now,
        p: PROVIDER.to_string(),
        a: super::log_id(account_id),
        w,
    })
}

/// Rows for the `accounts` array of the old route's JSON body (`TrackedAccount<ClaudeUsage>` each).
pub async fn accounts(core: &Core) -> Vec<Value> {
    let history_file = core.store.file(HISTORY_FILE);
    let identities_file = core.store.file(IDENTITIES_FILE);
    let local_file = identities_file.clone();
    let live = tokio::task::spawn_blocking(move || read_live_claude(&local_file))
        .await
        .unwrap_or_default();
    let live = match live {
        Some(live) => Some(identify(&core.http, live, &identities_file).await),
        None => None,
    };
    let stale = nameless_rows(
        &core.seen.remembered(PROVIDER),
        live.as_ref().map(|l| l.id.as_str()),
    );
    core.seen.forget(PROVIDER, &stale).await;
    let live_found = live.is_some();
    let rows: Vec<LiveAccount<'_, ClaudeUsage>> = live
        .into_iter()
        .map(|live| {
            let id = live.id.clone();
            let label = live.label.clone();
            let http = core.http.clone();
            let history_file = history_file.clone();
            LiveAccount {
                id: id.clone(),
                label,
                active: true,
                load: Box::pin(async move {
                    let account_id = id.clone();
                    CACHE
                        .get(&core.cache, &id, move |_| async move {
                            let result = fetch(http, live).await;
                            // only a fresh, live reply of the signed-in account is recorded
                            if let Ok(usage) = &result {
                                let now = Utc::now().timestamp_millis();
                                if let Some(r) = history_reading(&account_id, usage, now) {
                                    append_history(&history_file, &r, now);
                                }
                            }
                            result
                        })
                        .await
                }),
                label_from: None,
            }
        })
        .collect();
    let tracked: Vec<TrackedAccount<ClaudeUsage>> =
        collect_accounts(&core.seen, &core.cache, PROVIDER, SECTION, rows).await;
    if !live_found {
        super::record_provider_status(
            PROVIDER,
            "not found: no ~/.claude/.credentials.json or Claude Desktop sign-in",
            false,
        );
    } else {
        let (ok, summary) = super::summarize_tracked_rows(&tracked);
        super::record_provider_status(PROVIDER, summary, ok);
    }
    tracked
        .into_iter()
        .filter_map(|row| serde_json::to_value(row).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::UsageCache;
    use serde_json::json;

    const OK: &[u8] = include_bytes!("../../tests/fixtures/claude/ok.json");
    const INVALID: &[u8] = include_bytes!("../../tests/fixtures/claude/invalid.json");
    const FABLE: &[u8] = include_bytes!("../../tests/fixtures/claude/ok-fable.json");
    const NO_SCOPED: &[u8] = include_bytes!("../../tests/fixtures/claude/ok-no-scoped.json");
    const RESETS: &[u8] = include_bytes!("../../tests/fixtures/claude/ok-resets.json");

    fn token(name: &str) -> ClaudeToken {
        ClaudeToken {
            token: name.to_string(),
            subscription_type: Some("max".into()),
            rate_limit_tier: Some("default_claude_max_20x".into()),
            expires_at: None,
            expired: false,
        }
    }

    #[test]
    fn claude_token_debug_redacts_secret() {
        let formatted = format!("{:?}", token("sk-ant-oat01-super-secret-value"));
        assert!(!formatted.contains("sk-ant-oat01-super-secret-value"));
        assert!(formatted.contains("<redacted>"));
    }

    fn cli_account(uuid: &str) -> ClaudeAccount {
        account_of(&json!({ "oauthAccount": {
            "emailAddress": "cli@example.com", "displayName": "CLI", "billingType": "stripe_subscription",
            "organizationType": "claude_max", "organizationUuid": "org-1", "accountUuid": uuid } }))
    }

    #[test]
    fn desktop_dirs_look_in_claude_data_before_the_old_folders() {
        let base =
            std::env::temp_dir().join(format!("usagedeck-claude-dirs-{}", std::process::id()));
        let local = base.join("Local");
        let roaming = base.join("Roaming");
        let new_dir = local.join("Claude-Data").join("claude_abc");
        let package = local.join("Packages").join("Claude_abc");
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::create_dir_all(&package).unwrap();
        std::fs::create_dir_all(local.join("Packages").join("Other_abc")).unwrap();
        // Claude leaves a README next to the data folder: not a config dir.
        std::fs::write(local.join("Claude-Data").join("README.txt"), "x").unwrap();

        let dirs = desktop_config_dirs_in(Some(local.clone()), Some(roaming.clone()));
        let _ = std::fs::remove_dir_all(&base);

        assert_eq!(
            dirs,
            vec![
                new_dir,
                package.join("LocalCache").join("Roaming").join("Claude"),
                roaming.join("Claude"),
            ]
        );
    }

    #[test]
    fn ok_fixture_parses_to_expected_values() {
        let reply = parse_usage_reply(OK).expect("ok.json parses");
        let usage = build_usage(&cli_account("u1"), Some(&token("t")), Some(&reply));
        assert_eq!(usage.email.as_deref(), Some("cli@example.com"));
        assert_eq!(usage.plan_name.as_deref(), Some("Ultra"));
        assert!(usage.signed_in && usage.subscribed);
        assert_eq!(usage.five_hour.percent, Some(68.0));
        assert_eq!(
            usage.five_hour.resets_at.as_deref(),
            Some("2026-10-19T00:49:59.594Z")
        );
        assert_eq!(usage.weekly.percent, Some(47.0));
        assert_eq!(
            usage.weekly.resets_at.as_deref(),
            Some("2026-10-21T04:59:59.594Z")
        );
        // JSON field names are the old camelCase ones
        let v = serde_json::to_value(&usage).unwrap();
        for k in [
            "fiveHour",
            "weekly",
            "weeklyOpus",
            "weeklySonnet",
            "resetCredits",
            "planName",
            "orgUuid",
        ] {
            assert!(v.get(k).is_some(), "{k}");
        }
        assert_eq!(usage.weekly_opus, None);
        assert_eq!(usage.reset_credits, None);
        assert_eq!(v["fiveHour"]["resetsAt"], json!("2026-10-19T00:49:59.594Z"));
    }

    #[test]
    fn banked_resets_reach_the_card_by_type_and_their_total_feeds_the_badge() {
        let reply = parse_usage_reply(RESETS).expect("ok-resets.json parses");
        let usage = build_usage(&cli_account("u1"), Some(&token("t")), Some(&reply));
        let v = serde_json::to_value(&usage).unwrap();
        assert_eq!(v["resetCredits"], json!(2));
        assert_eq!(
            v["resets"],
            json!({
                "groups": [
                    { "kind": "full", "label": "Full reset", "count": 2, "earliestExpiry": "2099-12-03T00:00:00.000Z", "paused": false },
                    { "kind": "fiveHour", "label": "5-hour reset", "count": 1, "earliestExpiry": null, "paused": true },
                ],
                "weeklyFiveHourAvailable": null,
            })
        );
    }

    #[test]
    fn a_weekly_scoped_limit_is_its_models_own_window() {
        let usage = |bytes| {
            build_usage(
                &cli_account("u1"),
                Some(&token("t")),
                Some(&parse_usage_reply(bytes).unwrap()),
            )
        };
        let fable = ClaudeScopedWindow {
            label: "Fable".into(),
            percent: Some(23.0),
            resets_at: Some("2026-10-21T05:00:00.000Z".into()),
            share_pct_of_weekly: Some(12.0),
            allowance_pct_of_weekly: Some(50.0),
        };
        assert_eq!(usage(FABLE).weekly_scoped, vec![fable]);
        assert_eq!(usage(OK).weekly_scoped[0].label, "REDACTED");
        assert_eq!(usage(OK).weekly_scoped[0].share_pct_of_weekly, Some(0.0));
        assert_eq!(usage(NO_SCOPED).weekly_scoped, vec![]);
        // the legacy per-model windows are read as before
        assert_eq!(usage(FABLE).weekly_opus, None);
        assert_eq!(usage(FABLE).weekly.percent, Some(47.0));
        let v = serde_json::to_value(usage(FABLE)).unwrap();
        assert_eq!(
            v["weeklyScoped"],
            json!([{
                "label": "Fable",
                "percent": 23.0,
                "resetsAt": "2026-10-21T05:00:00.000Z",
                "sharePctOfWeekly": 12.0,
                "allowancePctOfWeekly": 50.0
            }])
        );
    }

    #[test]
    fn a_scoped_share_is_matched_by_its_index_into_limits_and_read_leniently() {
        let reply = json!({ "five_hour": { "utilization": 1 }, "limits": [
            { "kind": "weekly_all", "percent": 60 },
            { "kind": "weekly_scoped", "percent": 36, "scope": { "model": { "display_name": "Fable" } } },
            { "kind": "weekly_scoped", "percent": 4, "scope": { "model": { "display_name": "Other" } } }
        ], "weekly_scoped_shares": [
            { "limit_index": 0, "used_percent_of_weekly": 99 },
            { "limit_index": 1, "used_percent_of_weekly": 18, "allowance_percent_of_weekly": 50 },
            { "limit_index": 2, "used_percent_of_weekly": "lots" },
            "not an object"
        ] });
        let reply = parse_usage_reply(&serde_json::to_vec(&reply).unwrap()).unwrap();
        let scoped = build_usage(&cli_account("u1"), None, Some(&reply)).weekly_scoped;
        let shares: Vec<_> = scoped
            .iter()
            .map(|w| (w.share_pct_of_weekly, w.allowance_pct_of_weekly))
            .collect();
        assert_eq!(shares, vec![(Some(18.0), Some(50.0)), (None, None)]);
        // no shares at all, or of the wrong type, still reads the limits
        let mut bare = serde_json::to_value(&reply.rest).unwrap();
        bare["weekly_scoped_shares"] = json!({ "1": 18 });
        let rest: Map<String, Value> = serde_json::from_value(bare).unwrap();
        assert_eq!(scoped_limits_of(&rest)[0].share_pct_of_weekly, None);
        assert_eq!(scoped_limits_of(&rest)[0].percent, Some(36.0));
        // usage cached by 1.4.6 and 1.4.7 has no shares
        let cached: ClaudeScopedWindow =
            serde_json::from_value(json!({ "label": "Fable", "percent": 23, "resetsAt": null }))
                .unwrap();
        assert_eq!(cached.share_pct_of_weekly, None);
    }

    #[test]
    fn a_scoped_limit_is_named_by_its_model_name_then_id_and_odd_entries_are_skipped() {
        let reply = json!({ "five_hour": { "utilization": 1 }, "limits": [
            { "kind": "weekly_scoped", "percent": 5, "scope": { "model": { "id": "claude-x", "display_name": " " } } },
            { "kind": "weekly_scoped", "percent": 6, "scope": null },
            { "kind": "weekly_scoped", "percent": "lots" },
            { "kind": "session", "percent": 9 },
            "not an object"
        ] });
        let reply = parse_usage_reply(&serde_json::to_vec(&reply).unwrap()).unwrap();
        let scoped = build_usage(&cli_account("u1"), None, Some(&reply)).weekly_scoped;
        let labels: Vec<_> = scoped
            .iter()
            .map(|w| (w.label.as_str(), w.percent))
            .collect();
        assert_eq!(labels, vec![("claude-x", Some(5.0)), ("Model", Some(6.0))]);
        // usage cached before 1.4.6 has no scoped limits
        let mut old = serde_json::to_value(build_usage(&cli_account("u1"), None, None)).unwrap();
        old.as_object_mut().unwrap().remove("weeklyScoped");
        let old: ClaudeUsage = serde_json::from_value(old).unwrap();
        assert!(old.weekly_scoped.is_empty());
    }

    #[test]
    fn history_reading_is_hashed_and_skips_empty_windows() {
        let usage = build_usage(
            &cli_account("u-1"),
            None,
            Some(&parse_usage_reply(OK).unwrap()),
        );
        let r = history_reading("someone@example.com", &usage, 1).unwrap();
        assert_eq!(r.a, crate::providers::log_id("someone@example.com"));
        assert_eq!(r.w[FIVE_HOUR].pct, 68.0);
        assert!(r.w[FIVE_HOUR].resets_at.is_some());
        let text = serde_json::to_string(&r).unwrap();
        assert!(!text.contains('@') && !text.contains("example"));
        let empty = build_usage(&cli_account("u-1"), None, None);
        assert_eq!(history_reading("x", &empty, 1), None);
    }

    #[test]
    fn window_and_plan_helpers_match_the_old_code() {
        let w: WindowReply =
            serde_json::from_value(json!({ "percent": 5, "resetsAt": 1_760_000_000 })).unwrap();
        assert_eq!(
            window_of(Some(&w)),
            ClaudeWindow {
                percent: Some(5.0),
                resets_at: Some("2025-10-09T08:53:20.000Z".into())
            }
        );
        assert_eq!(
            plan_name_of(Some("pro"), None, None).as_deref(),
            Some("Pro")
        );
        assert_eq!(
            plan_name_of(None, Some("odd_org"), None).as_deref(),
            Some("odd_org")
        );
        assert_eq!(plan_name_of(None, None, None), None);
    }

    #[test]
    fn pick_token_prefers_live_claude_code() {
        let entries = json!({
            "other": { "token": "a", "expiresAt": 9_999_999_999_999i64 },
            "x:claude_code": { "token": "b", "expiresAt": 9_999_999_999_999i64 },
            "old:claude_code": { "token": "c", "expiresAt": 1 },
        });
        assert_eq!(pick_token(&entries).unwrap().token, "b");
        assert!(
            pick_token(&json!({ "only": { "token": "c", "expiresAt": 1 } }))
                .unwrap()
                .expired
        );
    }

    #[tokio::test]
    async fn invalid_fixture_is_schema_changed_and_keeps_last_good() {
        assert_eq!(
            parse_usage_reply(INVALID).err(),
            Some(ProviderError::SchemaChanged)
        );
        assert_eq!(
            parse_usage_reply(b"{}").err(),
            Some(ProviderError::SchemaChanged)
        );

        let dir = std::env::temp_dir().join(format!("usagedeck-claude-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = UsageCache::new(dir.join("usage-cache.json"));
        let provider: CachedProvider<ClaudeUsage> =
            CachedProvider::new(SECTION, Duration::from_secs(60), None);
        let account = cli_account("u1");
        let parse = |bytes: &'static [u8]| {
            let account = account.clone();
            move |_| async move {
                let reply = parse_usage_reply(bytes).map_err(FetchError::from)?;
                Ok(build_usage(&account, Some(&token("t")), Some(&reply)))
            }
        };
        let good = provider.get(&cache, "cli@example.com", parse(OK)).await;
        assert!(!good.stale);
        provider.invalidate(None);
        let bad = provider
            .get(&cache, "cli@example.com", parse(INVALID))
            .await;
        assert_eq!(bad.error, Some(ProviderError::SchemaChanged));
        assert!(bad.stale);
        assert_eq!(bad.usage, good.usage);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_token_is_not_filed_under_a_different_cli_email() {
        let desktop = DesktopToken {
            token: token("desktop"),
            account_uuid: Some("UUID-DESKTOP".into()),
        };
        let none = Identities::new();
        let live = resolve_live(
            cli_account("uuid-cli"),
            Some(desktop.clone()),
            Some(token("cli")),
            &none,
        )
        .unwrap();
        assert_eq!(live.token.as_ref().unwrap().token, "desktop");
        assert_eq!(live.id, "desktop-uuid-desktop");
        assert_eq!(live.label.as_deref(), Some("Claude desktop"));
        assert_eq!(live.account.email, None);
        let usage = build_usage(&live.account, live.token.as_ref(), None);
        assert_eq!(usage.email, None);
        assert_eq!(usage.org_uuid, None);

        // desktop without a known account: still not the CLI email
        let unknown = DesktopToken {
            account_uuid: None,
            ..desktop.clone()
        };
        assert_eq!(
            resolve_live(cli_account("uuid-cli"), Some(unknown), None, &none)
                .unwrap()
                .id,
            "claude-desktop"
        );

        // same account in both apps: the CLI email is right
        let same = resolve_live(
            cli_account("uuid-desktop"),
            Some(desktop.clone()),
            None,
            &none,
        )
        .unwrap();
        assert_eq!(same.id, "cli@example.com");
        assert_eq!(same.account.email.as_deref(), Some("cli@example.com"));

        // an expired desktop token with a live CLI token: the CLI token and its own email
        let expired = DesktopToken {
            token: ClaudeToken {
                expired: true,
                ..token("desktop")
            },
            ..desktop.clone()
        };
        let cli = resolve_live(
            cli_account("uuid-cli"),
            Some(expired),
            Some(token("cli")),
            &none,
        )
        .unwrap();
        assert_eq!(cli.token.unwrap().token, "cli");
        assert_eq!(cli.id, "cli@example.com");

        assert_eq!(
            resolve_live(ClaudeAccount::default(), None, None, &none),
            None
        );

        // Claude Code showed the desktop's account earlier: filed under that email, not "desktop"
        let mut known = Identities::new();
        let earlier = ClaudeAccount {
            email: Some("other@example.com".into()),
            account_uuid: Some("UUID-desktop ".into()),
            ..ClaudeAccount::default()
        };
        assert!(learn_identity(&mut known, &earlier));
        assert!(!learn_identity(&mut known, &earlier));
        let mapped = resolve_live(cli_account("uuid-cli"), Some(desktop), None, &known).unwrap();
        assert_eq!(mapped.id, "other@example.com");
        assert_eq!(mapped.label.as_deref(), Some("other@example.com"));
        assert_eq!(mapped.token.unwrap().token, "desktop");
        assert_eq!(
            identities_of(Some(&serde_json::to_value(&known).unwrap())),
            known
        );
    }

    #[test]
    fn plans_use_claudes_new_names() {
        let name = |sub, tier| plan_name_of(sub, None, tier);
        assert_eq!(
            name(Some("max"), Some("default_claude_max_20x")).as_deref(),
            Some("Ultra")
        );
        assert_eq!(
            name(Some("max"), Some("default_claude_max_5x")).as_deref(),
            Some("Max")
        );
        assert_eq!(name(Some("ultra"), None).as_deref(), Some("Ultra"));
        assert_eq!(name(Some("max"), None).as_deref(), Some("Max"));
    }

    #[test]
    fn plan_follows_claude_codes_profile_over_the_tier_saved_at_sign_in() {
        // the desktop token was saved on Max 5x; the plan is now Max 20x (2026-10-28 on this PC)
        let stale = ClaudeToken {
            rate_limit_tier: Some("default_claude_max_5x".into()),
            ..token("desktop")
        };
        let mut account = cli_account("u1");
        assert_eq!(
            build_usage(&account, Some(&stale), None)
                .plan_name
                .as_deref(),
            Some("Max")
        );
        account = account_of(&json!({ "oauthAccount": {
            "emailAddress": "cli@example.com", "organizationType": "claude_max",
            "accountUuid": "u1", "organizationRateLimitTier": "default_claude_max_20x" } }));
        let usage = build_usage(&account, Some(&stale), None);
        assert_eq!(usage.plan_name.as_deref(), Some("Ultra"));
        assert_eq!(
            usage.rate_limit_tier.as_deref(),
            Some("default_claude_max_20x")
        );
    }

    #[test]
    fn profile_reply_names_the_tokens_account_and_current_plan() {
        // shape of a real reply (2026-10-28), values replaced
        let reply = json!({
            "account": { "uuid": "acc-1", "full_name": "Full", "display_name": "Disp",
                "email": "w@example.com", "has_claude_max": true },
            "organization": { "uuid": "org-1", "organization_type": "claude_max",
                "billing_type": "stripe_subscription", "rate_limit_tier": "default_claude_max_20x",
                "seat_tier": null },
            "application": { "uuid": "app-1", "name": "Claude Code" }
        });
        let account = profile_account_of(&reply).unwrap();
        assert_eq!(account.email.as_deref(), Some("w@example.com"));
        assert_eq!(account.account_uuid.as_deref(), Some("acc-1"));
        assert_eq!(account.org_uuid.as_deref(), Some("org-1"));
        assert_eq!(account.seat_tier, None);
        // a token saved on Max 5x shows the plan the profile names
        let stale = ClaudeToken {
            rate_limit_tier: Some("default_claude_max_5x".into()),
            ..token("desktop")
        };
        let live = live_with(account, Some(stale));
        assert_eq!(live.id, "w@example.com");
        let usage = build_usage(&live.account, live.token.as_ref(), None);
        assert_eq!(usage.plan_name.as_deref(), Some("Ultra"));
        assert_eq!(usage.email.as_deref(), Some("w@example.com"));

        assert_eq!(
            profile_account_of(&json!({ "account": { "uuid": "a" } })),
            None
        );
        assert_eq!(profile_account_of(&json!({ "error": "x" })), None);
    }

    #[test]
    fn nameless_desktop_rows_are_dropped_except_the_live_one() {
        let seen = |id: &str| crate::providers::SeenAccount {
            id: id.into(),
            label: Some("Claude desktop".into()),
        };
        let remembered = [
            seen("a@example.com"),
            seen("desktop-189f"),
            seen("desktop-1eb9"),
            seen("claude-desktop"),
        ];
        assert_eq!(
            nameless_rows(&remembered, Some("a@example.com")),
            ["desktop-189f", "desktop-1eb9", "claude-desktop"]
        );
        assert_eq!(
            nameless_rows(&remembered, Some("desktop-1eb9")),
            ["desktop-189f", "claude-desktop"]
        );
        assert!(nameless_rows(&remembered[..1], None).is_empty());
    }

    /// Live check of the whole Claude list: USAGEDECK_LIVE_DIR is a scratch data folder holding
    /// a copy of `seen-accounts.json`. Prints each row's label, plan and 5-hour percent.
    #[tokio::test]
    #[ignore]
    async fn live_claude_rows() {
        let dir =
            PathBuf::from(std::env::var_os("USAGEDECK_LIVE_DIR").expect("USAGEDECK_LIVE_DIR"));
        let core = Core::new(crate::store::Store::new(
            dir,
            Box::new(crate::store::MemoryVault::default()),
        ));
        for row in accounts(&core).await {
            println!(
                "{} | active={} | plan={} | 5h={}",
                row["label"],
                row["active"],
                row["usage"]["planName"],
                row["usage"]["fiveHour"]["percent"]
            );
        }
    }

    /// Live check against the user's own sign-in. Prints only the parsed summary. Set
    /// USAGEDECK_FIXTURE_OUT to a scratch path to save the raw reply for redaction.
    #[tokio::test]
    #[ignore]
    async fn live_claude() {
        let file = std::env::temp_dir().join("usagedeck-live-claude-identities.json");
        let http = reqwest::Client::new();
        let local = read_live_claude(&file).expect("a local Claude sign-in");
        let live = identify(&http, local.clone(), &file).await;
        let token = live.token.clone().expect("a token");
        let _ = std::fs::remove_file(&file);
        // USAGEDECK_LIVE_SHOW_IDS=1 prints the row ids (emails) too
        let show = std::env::var_os("USAGEDECK_LIVE_SHOW_IDS").is_some();
        println!(
            "local guess: {} | profile: {} | token expired: {}",
            if show { local.id.as_str() } else { "(hidden)" },
            if show { live.id.as_str() } else { "(hidden)" },
            token.expired
        );
        let (reply, raw) = fetch_reply(&http, &token.token).await.expect("live reply");
        if let Some(out) = std::env::var_os("USAGEDECK_FIXTURE_OUT") {
            std::fs::write(out, raw).unwrap();
        }
        let u = build_usage(&live.account, Some(&token), Some(&reply));
        println!(
            "plan={:?} 5h={:?}% resets {:?} | weekly={:?}% resets {:?} | opus={:?} sonnet={:?} credits={:?}",
            u.plan_name, u.five_hour.percent, u.five_hour.resets_at, u.weekly.percent, u.weekly.resets_at,
            u.weekly_opus.map(|w| w.percent), u.weekly_sonnet.map(|w| w.percent), u.reset_credits
        );
    }
}
