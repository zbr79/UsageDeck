//! Names of models, made from their ids by rule, so that a new model has a decent one at once.

use super::{bare_bedrock, shelf_of_vendor, undated};

/// How the makers write their families. An id of another family keeps its id: it says more than a
/// made-up name.
const FAMILIES: [(&str, &str); 19] = [
    ("gemini", "Gemini"),
    ("gemma", "Gemma"),
    ("grok", "Grok"),
    ("deepseek", "DeepSeek"),
    ("kimi", "Kimi"),
    ("minimax", "MiniMax"),
    ("qwen", "Qwen"),
    ("mistral", "Mistral"),
    ("ministral", "Ministral"),
    ("codestral", "Codestral"),
    ("devstral", "Devstral"),
    ("magistral", "Magistral"),
    ("composer", "Composer"),
    ("muse", "Muse"),
    ("mimo", "MiMo"),
    ("nemotron", "Nemotron"),
    ("llama", "Llama"),
    ("mai", "MAI"),
    ("step", "Step"),
];

/// "claude-opus-5-6-20261101" -> "Opus 5.6"; "gpt-5.6-sol" -> "GPT-5.6 Sol". An id of an unknown
/// shape comes back unchanged.
pub fn display_name(model: &str) -> String {
    name_of(model.trim()).unwrap_or_else(|| model.to_string())
}

fn name_of(model: &str) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    let id = lower.split('[').next()?;
    let id = match id.rsplit_once('/') {
        Some((vendors, id)) if vendors.split('/').all(|v| shelf_of_vendor(v).is_some()) => id,
        Some(_) => return None,
        None => id,
    };
    let id = bare_bedrock(id);
    let id = undated(&id);
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'.';
    if id.is_empty() || !id.bytes().all(plain) || id.split('-').any(str::is_empty) {
        return None;
    }
    let words = join_version(id);
    let (first, rest) = words.split_first()?;
    match first.as_str() {
        "claude" => claude(rest),
        // "gpt-4o": the makers' own small letter; "gpt-oss-120b"; "gpt-audio"
        "gpt" | "glm" => {
            let (version, words) = rest.split_first()?;
            let maker = first.to_ascii_uppercase();
            Some(if version.starts_with(|c: char| c.is_ascii_digit()) {
                with_rest(format!("{maker}-{version}"), words)
            } else if version == "oss" {
                with_rest(format!("{maker}-OSS"), words)
            } else {
                with_rest(maker, rest)
            })
        }
        // "o3", "o4-mini"
        o if o.len() == 2 && o.starts_with('o') && o.as_bytes()[1].is_ascii_digit() => {
            Some(with_rest(o.to_string(), rest))
        }
        _ => {
            let (family, name) = FAMILIES
                .iter()
                .find(|(family, _)| first.starts_with(family))?;
            // "qwen3.8-max" has its version in the first word
            let version = &first[family.len()..];
            let is_version = version.bytes().all(|b| b.is_ascii_digit() || b == b'.');
            is_version.then(|| with_rest(format!("{name}{version}"), rest))
        }
    }
}

/// "opus-5-6", "opus-5.6", and the older "4.6-opus" and "3-5-sonnet".
fn claude(words: &[String]) -> Option<String> {
    let is_version = |w: &String| w.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let is_family = |w: &String| w.bytes().all(|b| b.is_ascii_lowercase());
    match words {
        [family, version, rest @ ..] | [version, family, rest @ ..]
            if is_family(family) && is_version(version) =>
        {
            Some(with_rest(format!("{} {version}", titled(family)), rest))
        }
        // "claude-mythos-preview"
        [family, rest @ ..] if is_family(family) && !rest.is_empty() => {
            Some(with_rest(titled(family), rest))
        }
        _ => None,
    }
}

/// The words of an id, with a version that is spelled with dashes put back together:
/// "claude-opus-5-6" -> claude, opus, 5.6; "deepseek-v4-1" -> deepseek, v4.1. Numbers of three
/// digits and more are no versions.
fn join_version(id: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let is_small = |w: &str| w.len() <= 2 && w.bytes().all(|b| b.is_ascii_digit());
    for word in id.split('-') {
        match words.last_mut() {
            Some(last) if is_small(word) && is_small(last.strip_prefix('v').unwrap_or(last)) => {
                last.push('.');
                last.push_str(word);
            }
            _ => words.push(word.to_string()),
        }
    }
    words
}

fn with_rest(mut name: String, rest: &[String]) -> String {
    for word in rest {
        name.push(' ');
        name.push_str(&titled(word));
    }
    name
}

/// "sol" -> "Sol"; "k3.1" -> "K3.1"; "120b" -> "120B".
fn titled(word: &str) -> String {
    if word.bytes().any(|b| b.is_ascii_digit()) {
        return word.to_ascii_uppercase();
    }
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::display_name;

    #[test]
    fn known_shapes_get_a_name() {
        for (id, name) in [
            ("claude-opus-5-6-20261101", "Opus 5.6"),
            ("claude-opus-5.6", "Opus 5.6"),
            ("claude-opus-5-5[1m]", "Opus 5.5"),
            ("claude-haiku-6", "Haiku 6"),
            ("claude-sonnet-4-20250514", "Sonnet 4"),
            ("claude-3-5-sonnet-20241022", "Sonnet 3.5"),
            ("claude-4.6-opus-high-thinking", "Opus 4.6 High Thinking"),
            ("claude-opus-4.8-fast", "Opus 4.8 Fast"),
            ("claude-mythos-preview", "Mythos Preview"),
            ("us.anthropic.claude-opus-4-1-20250805-v1:0", "Opus 4.1"),
            ("gpt-5.6-sol", "GPT-5.6 Sol"),
            ("gpt-5.3-codex", "GPT-5.3 Codex"),
            ("gpt-5.1-codex-max", "GPT-5.1 Codex Max"),
            ("gpt-5.5-2026-04-23", "GPT-5.5"),
            ("gpt-4o-mini", "GPT-4o Mini"),
            ("gpt-oss-120b", "GPT-OSS 120B"),
            ("gpt-audio-1.5", "GPT Audio 1.5"),
            ("o3", "o3"),
            ("o4-mini", "o4 Mini"),
            ("gemini-3.8-flash", "Gemini 3.8 Flash"),
            ("gemini-4-argon", "Gemini 4 Argon"),
            ("gemini-helium", "Gemini Helium"),
            ("models/gemini-3.1-pro-preview", "Gemini 3.1 Pro Preview"),
            ("grok-4.7", "Grok 4.7"),
            ("xai/grok-code-fast-1", "Grok Code Fast 1"),
            ("deepseek-v4.1-flash", "DeepSeek V4.1 Flash"),
            ("deepseek-v4-1-flash", "DeepSeek V4.1 Flash"),
            ("glm-5.4", "GLM-5.4"),
            ("opencode/glm-5.3-fast", "GLM-5.3 Fast"),
            ("moonshotai/kimi-k3.1-pro", "Kimi K3.1 Pro"),
            ("MiniMax-M3", "MiniMax M3"),
            ("qwen3.8-max", "Qwen3.8 Max"),
            ("mistral-large-4", "Mistral Large 4"),
            ("composer-2-fast", "Composer 2 Fast"),
            ("mai-code-2-flash", "MAI Code 2 Flash"),
        ] {
            assert_eq!(display_name(id), name, "{id}");
        }
    }

    #[test]
    fn unknown_shapes_come_back_unchanged() {
        for id in [
            "",
            "<synthetic>",
            "auto",
            "default",
            "claude-opus",
            "claude",
            "gpt",
            "big-pickle",
            "MODEL_PLACEHOLDER_M12",
            "lmstudio/qwen3-30b",
            "gpt--5",
            "opencode/hy4-free",
            "steps-to-take",
            "Ein Modell",
        ] {
            assert_eq!(display_name(id), id, "{id}");
        }
    }
}
