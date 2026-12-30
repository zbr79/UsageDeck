//! GitHub Copilot usage per signed-in GitHub account.
//!
//! The sign-in belongs to the Copilot CLI, or else to the GitHub CLI, whose sign-in the Copilot
//! CLI falls back to as well. Both are only ever read here, never refreshed or changed.

use super::antigravity::decode_credential_blob;
use super::codex::real_sign_ins;
use super::util::{string_or_null, to_iso};
use super::{
    collect_accounts, parse_reply, CachedProvider, FetchError, LiveAccount, ProviderError,
};
use crate::view::ProviderKind;
use crate::Core;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use windows::core::PCWSTR;
use windows::Win32::Security::Credentials::{
    CredEnumerateW, CredFree, CREDENTIALW, CRED_TYPE_GENERIC,
};

const USAGE_URL: &str = "https://api.github.com/copilot_internal/user";
/// GitHub refuses requests without a user agent.
const USER_AGENT: &str = concat!("UsageDeck/", env!("CARGO_PKG_VERSION"));
const SECTION: &str = "copilot";

// ---- JSON shapes ----------------------------------------------------------------------------

/// One monthly allowance that can run out.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CopilotQuota {
    pub used_percent: f64,
    /// Requests used and included this month, when GitHub says how many.
    pub used: Option<f64>,
    pub included: Option<f64>,
    /// Requests past the allowance go on, billed separately.
    pub overage_permitted: bool,
    pub overage_count: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CopilotUsage {
    pub login: Option<String>,
    /// Display name: `Free`, `Pro`, `Pro+`, `Business`, ...
    pub plan: Option<String>,
    /// Premium requests (or credits), the allowance of every paid plan.
    pub premium: Option<CopilotQuota>,
    /// The premium allowance counts credits spent on tokens rather than requests.
    pub billed_in_credits: bool,
    /// Chat requests, limited on Copilot Free only.
    pub chat: Option<CopilotQuota>,
    pub reset_at: Option<String>,
}

/// A JSON number, or a number written as a string.
fn number(value: &Value) -> Option<f64> {
    match value {
        Value::String(s) => s.trim().parse().ok(),
        _ => value.as_f64(),
    }
    .filter(|n: &f64| n.is_finite())
}

/// `None` when the plan does not limit this quota or does not include it: neither can run out.
fn parse_quota(raw: &Value) -> Option<CopilotQuota> {
    if raw["unlimited"] == Value::Bool(true) {
        return None;
    }
    let included = number(&raw["entitlement"]);
    if included.is_some_and(|n| n <= 0.0) {
        return None;
    }
    let remaining = number(&raw["quota_remaining"]).or_else(|| number(&raw["remaining"]));
    let remaining_percent =
        number(&raw["percent_remaining"]).or_else(|| Some(remaining? / included? * 100.0))?;
    Some(CopilotQuota {
        used_percent: (100.0 - remaining_percent).clamp(0.0, 100.0),
        used: included.zip(remaining).map(|(i, r)| (i - r).clamp(0.0, i)),
        included,
        overage_permitted: raw["overage_permitted"] == Value::Bool(true),
        overage_count: number(&raw["overage_count"]).unwrap_or(0.0).max(0.0),
    })
}

/// Plan names as GitHub's own editor integration shows them.
fn plan_name(sku: Option<&str>, plan: Option<&str>) -> Option<String> {
    match sku {
        Some("free_limited_copilot") => return Some("Free".into()),
        Some("free_educational_quota") => return Some("Student".into()),
        _ => {}
    }
    Some(match plan? {
        "individual" => "Pro".into(),
        "individual_edu" => "Student".into(),
        "individual_pro" => "Pro+".into(),
        "individual_max" => "Max".into(),
        "business" => "Business".into(),
        "enterprise" => "Enterprise".into(),
        other => other.replace('_', " "),
    })
}

/// The first reset time still ahead of `now_ms`, from the account's dates, then the quotas' own.
fn parse_reset(raw: &Value, now_ms: i64) -> Option<String> {
    let snapshots = &raw["quota_snapshots"];
    [
        &raw["quota_reset_date_utc"],
        &raw["quota_reset_date"],
        &raw["limited_user_reset_date"],
        &snapshots["premium_interactions"]["quota_reset_at"],
        &snapshots["chat"]["quota_reset_at"],
    ]
    .into_iter()
    .filter_map(|v| match v.as_str() {
        // a bare `2027-01-01`
        Some(day) if day.len() == 10 => to_iso(&Value::String(format!("{day}T00:00:00Z"))),
        _ => to_iso(v),
    })
    .find(|iso| {
        chrono::DateTime::parse_from_rfc3339(iso).is_ok_and(|t| t.timestamp_millis() > now_ms)
    })
}

pub fn parse_copilot_usage(bytes: &[u8], now_ms: i64) -> Result<CopilotUsage, ProviderError> {
    let raw: Value = parse_reply(bytes)?;
    let snapshots = &raw["quota_snapshots"];
    let (left, total) = (&raw["limited_user_quotas"], &raw["monthly_quotas"]);
    if !snapshots.is_object() && !left.is_object() && !raw["copilot_plan"].is_string() {
        log::warn!("copilot reply has no plan and no quotas");
        return Err(ProviderError::SchemaChanged);
    }
    // Copilot Free reports what is left of each allowance next to its monthly size.
    let free_chat = || {
        parse_quota(&serde_json::json!({
            "entitlement": total["chat"],
            "remaining": left["chat"],
        }))
    };
    Ok(CopilotUsage {
        login: string_or_null(&raw["login"]),
        plan: plan_name(
            raw["access_type_sku"].as_str(),
            raw["copilot_plan"].as_str().filter(|p| !p.is_empty()),
        ),
        premium: parse_quota(&snapshots["premium_interactions"]),
        billed_in_credits: raw["token_based_billing"] == Value::Bool(true),
        chat: parse_quota(&snapshots["chat"]).or_else(free_chat),
        reset_at: parse_reset(&raw, now_ms),
    })
}

/// Map one HTTP reply. GitHub answers 404 to a sign-in that may not see Copilot, and 403 both to
/// a refused one and to a rate limit, which only the headers tell apart (`rate_limited`).
fn classify_reply(
    status: u16,
    rate_limited: bool,
    bytes: &[u8],
    now_ms: i64,
) -> Result<CopilotUsage, ProviderError> {
    match status {
        429 => Err(ProviderError::RateLimited),
        403 if rate_limited => Err(ProviderError::RateLimited),
        401 | 403 | 404 => Err(ProviderError::AuthRejected),
        s if !(200..300).contains(&s) => Err(ProviderError::Http(s)),
        _ => parse_copilot_usage(bytes, now_ms),
    }
}

// ---- sign-ins -------------------------------------------------------------------------------

/// A github.com sign-in kept by another app. No `Debug`: it holds the token.
#[derive(Clone, PartialEq)]
struct SignIn {
    login: Option<String>,
    token: String,
}

/// Only something that can be a GitHub token is ever sent to GitHub.
fn sign_in(login: Option<&str>, token: &str) -> Option<SignIn> {
    let token = token.trim();
    let plausible = (20..=1024).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    plausible.then(|| SignIn {
        login: login
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string),
        token: token.to_string(),
    })
}

/// The login in the Copilot CLI's `https://github.com:<login>` account key. Other hosts (GitHub
/// Enterprise) answer on their own API address and are left out.
fn github_com_login(account: &str) -> Option<&str> {
    account
        .strip_prefix("https://github.com:")
        .filter(|login| !login.is_empty())
}

/// Copilot CLI: one Credential Manager entry per account, or `copilot_tokens` in its config file
/// when it could not use Credential Manager. `credentials` are `(target name, secret)` pairs.
fn copilot_cli_sign_ins(credentials: &[(String, String)], config: Option<&str>) -> Vec<SignIn> {
    let mut found: Vec<SignIn> = credentials
        .iter()
        .filter_map(|(target, secret)| {
            let login = github_com_login(target.strip_prefix("copilot-cli/")?)?;
            sign_in(Some(login), secret)
        })
        .collect();
    let config = config.and_then(|text| {
        // the CLI heads the file with `//` comment lines
        let json: String = text
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect();
        serde_json::from_str::<Value>(&json).ok()
    });
    let tokens = config
        .as_ref()
        .and_then(|c| c.get("copilot_tokens").or_else(|| c.get("copilotTokens")))
        .and_then(Value::as_object);
    for (account, token) in tokens.into_iter().flatten() {
        let new = github_com_login(account)
            .zip(token.as_str())
            .and_then(|(login, token)| sign_in(Some(login), token));
        if let Some(new) = new.filter(|n| !found.iter().any(|f| f.login == n.login)) {
            found.push(new);
        }
    }
    found
}

/// `key: value` pairs directly under `github.com:` in the GitHub CLI's `hosts.yml`.
fn gh_host_value(hosts_yml: &str, key: &str) -> Option<String> {
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut host = hosts_yml
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .skip_while(|l| l.trim_end() != "github.com:")
        .skip(1)
        .take_while(|l| indent(l) > 0)
        .peekable();
    let level = indent(host.peek()?);
    host.filter(|l| indent(l) == level).find_map(|l| {
        let (name, value) = l.trim().split_once(':')?;
        let value = value.trim().trim_matches(['"', '\'']);
        (name == key && !value.is_empty()).then(|| value.to_string())
    })
}

/// GitHub CLI: its active github.com account, in Credential Manager or in `hosts.yml`.
fn gh_sign_in(credentials: &[(String, String)], hosts_yml: Option<&str>) -> Option<SignIn> {
    let from_hosts = |key: &str| hosts_yml.and_then(|text| gh_host_value(text, key));
    let token = credentials
        .iter()
        .find(|(target, _)| target == "gh:github.com:")
        .map(|(_, secret)| secret.clone())
        .or_else(|| from_hosts("oauth_token"))?;
    sign_in(from_hosts("user").as_deref(), &token)
}

/// Read this user's generic credentials whose target name starts with `prefix`.
fn stored_credentials(prefix: &str) -> Vec<(String, String)> {
    let filter = crate::win::uninstall::wide(&format!("{prefix}*"));
    let mut count = 0u32;
    let mut list: *mut *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `filter` is NUL-terminated; on success `list` is freed with `CredFree` below.
    let listed =
        unsafe { CredEnumerateW(PCWSTR(filter.as_ptr()), None, &mut count, &mut list).is_ok() };
    if !listed || list.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // SAFETY: `CredEnumerateW` returned `count` pointers to credentials that live until `CredFree`.
    for &entry in unsafe { std::slice::from_raw_parts(list, count as usize) } {
        // SAFETY: as above; a null entry is skipped.
        let Some(cred) = (unsafe { entry.as_ref() }) else {
            continue;
        };
        if cred.Type != CRED_TYPE_GENERIC || cred.CredentialBlob.is_null() {
            continue;
        }
        // SAFETY: `TargetName` is NUL-terminated and the blob holds `CredentialBlobSize` bytes.
        let (target, blob) = unsafe {
            (
                cred.TargetName.to_string(),
                std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize),
            )
        };
        if let (Ok(target), Some(secret)) = (target, decode_credential_blob(blob)) {
            out.push((target, secret));
        }
    }
    // SAFETY: `list` was allocated by `CredEnumerateW` and is not used after this.
    unsafe { CredFree(list.cast()) };
    out
}

/// A directory named by an environment variable.
fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn copilot_config_file() -> Option<PathBuf> {
    let dir = env_dir("COPILOT_HOME").or_else(|| Some(env_dir("USERPROFILE")?.join(".copilot")))?;
    Some(dir.join("config.json"))
}

fn gh_hosts_file() -> Option<PathBuf> {
    let dir = env_dir("GH_CONFIG_DIR")
        .or_else(|| Some(env_dir("XDG_CONFIG_HOME")?.join("gh")))
        .or_else(|| Some(env_dir("APPDATA")?.join("GitHub CLI")))?;
    Some(dir.join("hosts.yml"))
}

fn sign_ins() -> Vec<SignIn> {
    if !real_sign_ins() {
        return Vec::new();
    }
    let read = |file: Option<PathBuf>| std::fs::read_to_string::<&Path>(file?.as_ref()).ok();
    let found = copilot_cli_sign_ins(
        &stored_credentials("copilot-cli/"),
        read(copilot_config_file()).as_deref(),
    );
    if !found.is_empty() {
        return found;
    }
    gh_sign_in(
        &stored_credentials("gh:github.com:"),
        read(gh_hosts_file()).as_deref(),
    )
    .into_iter()
    .collect()
}

// ---- fetch ----------------------------------------------------------------------------------

static CACHE: LazyLock<CachedProvider<CopilotUsage>> = LazyLock::new(|| {
    CachedProvider::new(SECTION, Duration::from_secs(60), None).metered(ProviderKind::Copilot)
});

/// Invalidate Copilot's in-memory TTL cache so an explicit Refresh now fetches live data.
pub fn clear_cache() {
    CACHE.invalidate(None);
}

async fn fetch_usage(http: &reqwest::Client, token: &str) -> Result<CopilotUsage, ProviderError> {
    let resp = http
        .get(USAGE_URL)
        .bearer_auth(token)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| {
            log::warn!("copilot request failed: {}", e.without_url());
            ProviderError::Network
        })?;
    super::note_retry_after(&resp);
    let status = resp.status().as_u16();
    let headers = resp.headers();
    let rate_limited = headers.contains_key(reqwest::header::RETRY_AFTER)
        || headers
            .get("x-ratelimit-remaining")
            .is_some_and(|v| v.as_bytes() == b"0");
    let bytes = resp.bytes().await.map_err(|_| ProviderError::Network)?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    classify_reply(status, rate_limited, &bytes, now_ms)
}

/// One `TrackedAccount<CopilotUsage>` row per account. Reads the GitHub sign-in, so callers must
/// check that the user turned Copilot on.
pub async fn accounts(core: &Core) -> Vec<Value> {
    let label_from: fn(&CopilotUsage) -> Option<String> = |u| u.login.clone();
    let live: Vec<LiveAccount<'_, CopilotUsage>> = sign_ins()
        .into_iter()
        .map(|SignIn { login, token }| {
            let id = login.as_deref().unwrap_or("signed-in").to_lowercase();
            let key = id.clone();
            LiveAccount {
                id,
                label: login,
                active: true,
                load: Box::pin(async move {
                    CACHE
                        .get(&core.cache, &key, |_| async move {
                            fetch_usage(&core.http, &token)
                                .await
                                .map_err(FetchError::from)
                        })
                        .await
                }),
                label_from: Some(label_from),
            }
        })
        .collect();
    let signed_in = !live.is_empty();
    let rows = collect_accounts(&core.seen, &core.cache, SECTION, SECTION, live).await;
    if signed_in {
        let (ok, summary) = super::summarize_tracked_rows(&rows);
        super::record_provider_status(SECTION, summary, ok);
    } else {
        super::record_provider_status(
            SECTION,
            "not found: no github.com sign-in from the Copilot CLI or the GitHub CLI",
            false,
        );
    }
    rows.into_iter()
        .filter_map(|row| serde_json::to_value(row).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/copilot/ok.json"
    ));
    const FREE: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/copilot/free.json"
    ));
    const INVALID: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/copilot/invalid.json"
    ));
    /// 2026-12-20T00:00:00Z
    const NOW: i64 = 1_797_724_800_000;
    const TOKEN: &str = "gho_0123456789abcdefABCDEF";

    fn creds(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(t, s)| (t.to_string(), s.to_string()))
            .collect()
    }

    fn logins(found: &[SignIn]) -> Vec<&str> {
        found.iter().filter_map(|s| s.login.as_deref()).collect()
    }

    #[test]
    fn paid_plan_shows_premium_requests_and_skips_unlimited_quotas() {
        let u = parse_copilot_usage(OK, NOW).unwrap();
        assert_eq!(u.login.as_deref(), Some("Octo-Dev"));
        assert_eq!(u.plan.as_deref(), Some("Pro+"));
        assert_eq!(
            u.premium,
            Some(CopilotQuota {
                used_percent: 27.5,
                used: Some(412.5),
                included: Some(1500.0),
                overage_permitted: true,
                overage_count: 0.0,
            })
        );
        assert_eq!(u.chat, None);
        assert!(!u.billed_in_credits);
        assert_eq!(u.reset_at.as_deref(), Some("2027-01-01T00:00:00.000Z"));
    }

    #[test]
    fn free_plan_shows_what_is_left_of_the_chat_allowance() {
        let u = parse_copilot_usage(FREE, NOW).unwrap();
        assert_eq!(u.plan.as_deref(), Some("Free"));
        assert_eq!(u.premium, None);
        let chat = u.chat.unwrap();
        assert!((chat.used_percent - 30.0).abs() < 1e-9);
        assert_eq!((chat.used, chat.included), (Some(15.0), Some(50.0)));
        assert_eq!(u.reset_at.as_deref(), Some("2027-01-15T00:00:00.000Z"));
    }

    #[test]
    fn quota_edge_cases() {
        let quota = |v: Value| parse_quota(&v);
        assert_eq!(quota(Value::Null), None);
        assert_eq!(
            quota(serde_json::json!({ "entitlement": 0, "percent_remaining": 0 })),
            None,
            "a quota the plan does not include is not a used-up one"
        );
        let over = quota(serde_json::json!({
            "entitlement": "300", "percent_remaining": -4.0, "remaining": -12, "overage_count": 12
        }))
        .unwrap();
        assert_eq!(over.used_percent, 100.0);
        assert_eq!(over.used, Some(300.0));
        assert_eq!(over.overage_count, 12.0);
        let no_percent = quota(serde_json::json!({ "entitlement": 200, "remaining": 50 })).unwrap();
        assert_eq!(no_percent.used_percent, 75.0);
    }

    #[test]
    fn a_reset_date_in_the_past_is_not_shown() {
        let after = 1_830_000_000_000; // 2027-12-28
        assert_eq!(parse_copilot_usage(OK, after).unwrap().reset_at, None);
        let raw = serde_json::json!({
            "quota_reset_date": "2026-12-01",
            "quota_snapshots": { "premium_interactions": { "quota_reset_at": 1_798_761_600 } }
        });
        assert_eq!(
            parse_reset(&raw, NOW).as_deref(),
            Some("2027-01-01T00:00:00.000Z")
        );
    }

    #[test]
    fn replies_map_to_their_errors() {
        let err = |status, limited| classify_reply(status, limited, OK, NOW).unwrap_err();
        assert_eq!(err(401, false), ProviderError::AuthRejected);
        assert_eq!(err(403, false), ProviderError::AuthRejected);
        assert_eq!(err(404, false), ProviderError::AuthRejected);
        assert_eq!(err(403, true), ProviderError::RateLimited);
        assert_eq!(err(429, false), ProviderError::RateLimited);
        assert_eq!(err(502, false), ProviderError::Http(502));
        assert!(classify_reply(200, true, OK, NOW).is_ok());
        assert_eq!(
            classify_reply(200, false, INVALID, NOW).unwrap_err(),
            ProviderError::SchemaChanged
        );
    }

    #[test]
    fn finds_every_copilot_cli_account_on_github_com() {
        let config = format!(
            "// written by the CLI\n{{ \"copilot_tokens\": {{ \
             \"https://github.com:octo\": \"{TOKEN}old\", \
             \"https://github.com:second\": \"{TOKEN}\", \
             \"https://ghe.example.com:octo\": \"{TOKEN}\" }} }}"
        );
        let found = copilot_cli_sign_ins(
            &creds(&[
                ("copilot-cli/https://github.com:octo", TOKEN),
                ("copilot-cli/https://ghe.example.com:work", TOKEN),
                ("copilot-cli-other/https://github.com:nope", TOKEN),
                ("copilot-cli/https://github.com:broken", "not a token"),
            ]),
            Some(&config),
        );
        assert_eq!(logins(&found), ["octo", "second"]);
        assert_eq!(found[0].token, TOKEN, "Credential Manager wins");
        assert!(copilot_cli_sign_ins(&[], Some("{ not json")).is_empty());
    }

    #[test]
    fn falls_back_to_the_active_github_cli_account() {
        let hosts = format!(
            "ghe.example.com:\n    user: work\n    oauth_token: {TOKEN}work\n\
             github.com:\n    users:\n        old:\n            oauth_token: {TOKEN}old\n\
             \x20   git_protocol: https\n    user: Octo\n    oauth_token: {TOKEN}\n"
        );
        let file = gh_sign_in(&[], Some(&hosts)).unwrap();
        assert_eq!(file.login.as_deref(), Some("Octo"));
        assert_eq!(file.token, TOKEN);

        let secret = format!("{TOKEN}vault");
        let vault = gh_sign_in(
            &creds(&[("gh:github.com:old", TOKEN), ("gh:github.com:", &secret)]),
            Some("github.com:\n    user: Octo\n"),
        )
        .unwrap();
        assert_eq!(vault.login.as_deref(), Some("Octo"));
        assert_eq!(vault.token, secret);

        assert!(gh_sign_in(&[], Some("ghe.example.com:\n    user: work\n")).is_none());
        assert!(gh_sign_in(&[], None).is_none());
    }

    #[test]
    fn unit_tests_never_read_real_sign_ins() {
        assert!(sign_ins().is_empty());
    }

    /// Run on a PC with a Copilot sign-in: `cargo test copilot_live -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn copilot_live() {
        super::super::codex::REAL_SIGN_INS.store(true, std::sync::atomic::Ordering::Relaxed);
        let found = sign_ins();
        println!("copilot live: {} sign-in(s)", found.len());
        for SignIn { token, .. } in found {
            match fetch_usage(&reqwest::Client::new(), &token).await {
                Ok(u) => println!(
                    "copilot live: plan={:?} premium={:?} chat={:?} reset={:?}",
                    u.plan, u.premium, u.chat, u.reset_at
                ),
                Err(e) => println!("copilot live: {e}"),
            }
        }
    }
}
