use super::*;
use std::time::Instant;

fn standard(provider: ProviderKind, model: &str) -> Option<Price> {
    price_for(provider, model, Speed::Standard, 1_000)
}

fn claude(model: &str) -> Option<Price> {
    standard(ProviderKind::Claude, model)
}

/// The prices of `[input, output, cache read]`.
fn main_three(p: Option<Price>) -> Option<(f64, f64, f64)> {
    p.map(|p| (p.input, p.output, p.cache_read))
}

#[test]
fn the_built_in_copy_is_sound() {
    let file = PriceFile::parse(BUILT_IN.as_bytes()).expect("the built-in copy can be read");
    assert!(file.listed > 300, "{}", file.listed);
    assert!(file.source.contains("LiteLLM") && file.source.contains("MIT"));
    assert!(BUILT_IN.len() < 200_000, "{} bytes", BUILT_IN.len());
    assert_eq!(file.to_text().unwrap(), BUILT_IN);
}

#[test]
fn makers_and_gateways_each_have_their_price() {
    use ProviderKind::*;
    let price = |provider, model| main_three(standard(provider, model));
    assert_eq!(price(Codex, "gpt-5.6-sol"), Some((5.0, 30.0, 0.5)));
    assert_eq!(price(Copilot, "gpt-5.6-sol"), Some((4.0, 20.0, 0.4)));
    assert_eq!(price(OpenCode, "opencode/gpt-5"), Some((1.07, 8.5, 0.107)));
    assert_eq!(price(OpenCode, "openai/gpt-5"), Some((1.25, 10.0, 0.125)));
    assert_eq!(price(Grok, "grok-4.7"), Some((2.0, 6.0, 0.5)));
    assert_eq!(
        price(Antigravity, "gemini-3.8-flash"),
        Some((0.75, 3.75, 0.075))
    );
    // only the gateway sells it
    assert_eq!(
        price(Codex, "gpt-5.3-codex-spark"),
        Some((1.75, 14.0, 0.175))
    );
}

#[test]
fn other_spellings_find_the_same_model() {
    use ProviderKind::*;
    for (provider, spelled, listed) in [
        (Claude, "claude-opus-5-5-20260901", "claude-opus-5-5"),
        (Claude, "claude-opus-5-5[1m]", "claude-opus-5-5"),
        (Claude, "claude-opus-4-1", "claude-opus-4-1-20250805"),
        (Copilot, "claude-opus-5.5", "claude-opus-5-5"),
        (Cursor, "claude-4.6-opus-high-thinking", "claude-opus-4-6"),
        (Cursor, "claude-opus-5-5-thinking-xhigh", "claude-opus-5-5"),
        (Cursor, "claude-sonnet-5.5-max", "claude-sonnet-5-5"),
        (Cursor, "Claude-Opus-5-5", "claude-opus-5-5"),
        (Codex, "gpt-5.5-2026-04-23", "gpt-5.5"),
        (Cursor, "gpt-5.5-extra-high", "gpt-5.5"),
        (Cursor, "gpt-5.1-codex-max-high", "gpt-5.1-codex-max"),
        (OpenCode, "openai/gpt-5.5", "gpt-5.5"),
        (OpenCode, "openrouter/openai/gpt-5.5", "gpt-5.5"),
        (OpenCode, "xai/grok-4.7", "grok-4.7"),
        (OpenCode, "zai-coding-plan/glm-5.4", "glm-5.4"),
        (OpenCode, "moonshotai/kimi-k3", "kimi-k3"),
        (
            Antigravity,
            "models/gemini-3.1-pro-high",
            "gemini-3.1-pro-preview",
        ),
        (
            OpenCode,
            "amazon-bedrock/us.anthropic.claude-opus-4-1-20250805-v1:0",
            "claude-opus-4-1-20250805",
        ),
    ] {
        let expected = standard(Claude, listed);
        assert!(expected.is_some(), "{listed} is listed");
        assert_eq!(standard(provider, spelled), expected, "{spelled}");
    }
}

#[test]
fn an_unknown_model_never_gets_another_ones_price() {
    for model in [
        "",
        "<synthetic>",
        "auto",
        "claude",
        "claude-opus",
        "claude-opus-5-9",
        "claude-opus-9",
        "claude-opus-4-10",
        "gpt-5.7",
        "gpt-5.7-high",
        "gpt-5.66",
        "gpt-5.6-new",
        "gpt-55",
        "gpt",
        "grok-4.8",
        "gemini-3.9-flash",
        // names, not effort levels
        "kimi-k3-thinking",
        "gpt-6-codex-max",
        "grok-4.7-fast",
        // the same name elsewhere costs something else, or nothing
        "ollama/gpt-oss-120b",
        "lmstudio/gpt-5.5",
        "my-proxy/openai/gpt-5.5",
        "/",
        "-high",
        "[1m]",
    ] {
        for provider in super::super::STACK_ORDER {
            assert_eq!(standard(provider, model), None, "{provider:?} {model:?}");
        }
    }
    assert_eq!(claude(&"x".repeat(100_000)), None);
}

#[test]
fn long_prompts_pay_the_step_they_are_over() {
    let price = |tokens| {
        let p = price_for(
            ProviderKind::Codex,
            "gpt-5.6-terra",
            Speed::Standard,
            tokens,
        );
        p.unwrap().input
    };
    assert_eq!((price(272_000), price(272_001)), (2.0, 4.0));

    let tokens = |input| Tokens {
        input,
        ..Tokens::default()
    };
    let tier = |model, input| tier_for(ProviderKind::OpenCode, model, &tokens(input));
    assert_eq!(tier("gpt-5.6-terra", 272_000), 0);
    assert_eq!(tier("gpt-5.6-terra", 272_001), 1);
    assert_eq!(tier("claude-opus-5-5", 900_000), 0);
    assert_eq!(tier("gpt-5.7", 900_000), 0, "unknown models have no steps");
    let steps = [10_000, 40_000, 200_000, 300_000].map(|n| tier("qwen3-coder-plus", n));
    assert_eq!(steps, [0, 1, 2, 3]);

    let of_tier = |tier| {
        let p = price_of_tier(
            ProviderKind::OpenCode,
            "qwen3-coder-plus",
            Speed::Standard,
            tier,
        );
        p.unwrap().input
    };
    assert_eq!([0, 1, 2, 3].map(of_tier), [1.0, 1.8, 3.0, 6.0]);
    assert_eq!(of_tier(200), 6.0, "a list with fewer steps than before");
}

#[test]
fn the_fast_price_counts_for_the_speed_and_for_the_name() {
    let fast = |provider, model| price_for(provider, model, Speed::Fast, 1_000).map(|p| p.input);
    assert_eq!(fast(ProviderKind::Codex, "gpt-5.6-terra"), Some(4.0));
    assert_eq!(fast(ProviderKind::Claude, "claude-opus-5-5"), Some(8.0));
    // Copilot sells this one under a name of its own
    assert_eq!(fast(ProviderKind::Claude, "claude-opus-4-8"), Some(10.0));
    // none known: the normal price is the least it cost
    assert_eq!(fast(ProviderKind::Claude, "claude-opus-4-6"), Some(5.0));

    let named = |model| claude(model).map(|p| p.input);
    assert_eq!(named("claude-opus-5-5-fast"), Some(8.0));
    assert_eq!(named("claude-opus-5-5-high-fast"), Some(8.0));
    assert_eq!(named("claude-opus-4-8-fast"), Some(10.0));
    assert_eq!(named("gpt-5.5-fast"), Some(12.5));
}

#[test]
fn free_models_are_free_and_not_unknown() {
    let price = standard(ProviderKind::OpenCode, "opencode/deepseek-v4.1-flash-free");
    assert_eq!(price, Some(Price::from([0.0; 5])));
    assert_eq!(
        standard(ProviderKind::OpenCode, "opencode/big-pickle"),
        None
    );
}

#[test]
fn a_newer_list_counts_at_once_and_keeps_the_built_in_models() {
    // other tests use the list too: only a model of no other test is added
    let dir = std::env::temp_dir().join("usagedeck-no-prices-here");
    use_saved(&dir);
    assert_eq!(claude("claude-newest-77"), None);
    let mut file = built_in().clone();
    file.models = BTreeMap::from([(
        "claude-newest-77".to_string(),
        Row {
            price: Price::from([1.0, 2.0, 3.0, 4.0, 5.0]),
            fast: None,
            long: Vec::new(),
        },
    )]);
    put_to_use(&file);
    assert_eq!(claude("claude-newest-77").unwrap().cache_write_1h, 5.0);
    assert_eq!(claude("claude-opus-5-5").unwrap().input, 4.0);
}

#[test]
fn a_file_with_a_wrong_price_or_layout_is_not_used() {
    let text = built_in().to_text().unwrap();
    assert!(PriceFile::parse(text.as_bytes()).is_some());
    for (from, to) in [
        ("[5.0,30.0,", "[-5.0,30.0,"),
        ("[5.0,30.0,", "[5000000.0,30.0,"),
        ("[5.0,30.0,", "[null,30.0,"),
        ("\"format\": 1", "\"format\": 2"),
        ("\"models\"", "\"modles\""),
    ] {
        assert!(text.contains(from), "{from}");
        let bad = text.replacen(from, to, 1);
        assert_eq!(PriceFile::parse(bad.as_bytes()), None, "{to}");
    }
    assert_eq!(PriceFile::parse(&text.as_bytes()[..text.len() / 2]), None);
    assert_eq!(PriceFile::parse(b""), None);
}

#[test]
#[ignore = "a measurement: run with --ignored --nocapture, best in a release build"]
fn how_long_a_lookup_takes() {
    for (provider, model) in [
        (ProviderKind::Claude, "claude-opus-5-5"),
        (ProviderKind::Codex, "gpt-5.6-sol"),
        (ProviderKind::Cursor, "claude-4.6-opus-high-thinking"),
        (ProviderKind::Cursor, "composer-9-unknown"),
    ] {
        let start = Instant::now();
        for _ in 0..100_000 {
            std::hint::black_box(standard(provider, std::hint::black_box(model)));
        }
        println!("{model}: {:?} each", start.elapsed() / 100_000);
    }
}
