use super::*;
use serde_json::json;

const NOW: i64 = 1_800_000_000_000;

fn per_token(input: f64, output: f64) -> Value {
    json!({
        "litellm_provider": "openai", "mode": "chat",
        "input_cost_per_token": input / 1e6, "output_cost_per_token": output / 1e6,
    })
}

fn from(seller: &str, mut entry: Value) -> Value {
    entry["litellm_provider"] = json!(seller);
    entry
}

/// A list of believable size with `extra` in it.
fn list(extra: &[(&str, Value)]) -> serde_json::Map<String, Value> {
    let mut all = serde_json::Map::new();
    all.insert("sample_spec".into(), json!({"mode": "one of: chat, ..."}));
    for i in 0..60 {
        for (seller, id) in [
            ("anthropic", format!("claude-test-{i}x")),
            ("openai", format!("gpt-test-{i}x")),
            ("gemini", format!("gemini/gemini-test-{i}x")),
            ("xai", format!("xai/grok-test-{i}x")),
        ] {
            all.insert(id, from(seller, per_token(2.0, 10.0)));
        }
    }
    for (id, entry) in extra {
        all.insert((*id).to_string(), entry.clone());
    }
    all
}

fn nothing() -> PriceFile {
    PriceFile {
        source: String::new(),
        format: FORMAT,
        fetched: 0,
        checked: 0,
        etag: None,
        listed: 0,
        models: BTreeMap::new(),
    }
}

fn boil(list: &serde_json::Map<String, Value>, last: &PriceFile) -> Result<PriceFile, String> {
    let text = serde_json::to_vec(list).unwrap();
    boil_down(&text, last, Some("\"tag\"".into()), NOW)
}

/// The row a list with only `entry` added gives for `id`.
fn row(id: &str, entry: Value) -> Option<Row> {
    let file = boil(&list(&[(id, entry)]), &nothing()).unwrap();
    file.models.get(id).cloned()
}

fn price(values: [f64; 5]) -> Price {
    Price::from(values)
}

#[test]
fn a_good_list_becomes_a_small_file_that_reads_back() {
    let file = boil(&list(&[("gpt-7", per_token(1.0, 6.0))]), &nothing()).unwrap();
    assert_eq!(file.listed, 241);
    assert_eq!((file.fetched, file.checked), (NOW, NOW));
    assert_eq!(file.etag.as_deref(), Some("\"tag\""));
    assert_eq!(
        file.models["gpt-7"].price,
        price([1.0, 6.0, 1.0, 1.0, 1.0]),
        "without a cache price a cached token costs what any other does"
    );
    let text = file.to_text().unwrap();
    assert_eq!(PriceFile::parse(text.as_bytes()).as_ref(), Some(&file));
    assert_eq!(
        text.lines().filter(|l| l.contains("gpt-7")).count(),
        1,
        "one line per model"
    );
}

#[test]
fn every_kind_of_price_is_read() {
    let entry = json!({
        "litellm_provider": "openai", "mode": "responses",
        "input_cost_per_token": 5e-6,
        "input_cost_per_token_above_272k_tokens": 1e-5,
        "input_cost_per_token_above_272k_tokens_priority": 2e-5,
        "input_cost_per_token_batches": 2.5e-6,
        "input_cost_per_token_flex": 2.5e-6,
        "input_cost_per_token_priority": 1e-5,
        "output_cost_per_token": 3e-5,
        "output_cost_per_token_above_272k_tokens": 4.5e-5,
        "output_cost_per_token_above_272k_tokens_priority": 9e-5,
        "output_cost_per_token_priority": 6e-5,
        "cache_read_input_token_cost": 5e-7,
        "cache_read_input_token_cost_above_272k_tokens": 1e-6,
        "cache_read_input_token_cost_priority": 1e-6,
        "cache_creation_input_token_cost": 6.25e-6,
        "cache_creation_input_token_cost_above_1hr": 1e-5,
        "cache_creation_input_token_cost_above_12hr": 9e-5,
        "output_cost_per_token_batches": "not a number",
        "supports_vision": true,
    });
    let row = row("gpt-7", entry).unwrap();
    assert_eq!(row.price, price([5.0, 30.0, 0.5, 6.25, 10.0]));
    // what a step or the fast price leaves out goes up as much as the input price
    assert_eq!(row.fast, Some(price([10.0, 60.0, 1.0, 12.5, 20.0])));
    assert_eq!(
        row.long,
        [Long {
            over: 272_000,
            price: price([10.0, 45.0, 1.0, 12.5, 20.0]),
            fast: Some(price([20.0, 90.0, 2.0, 25.0, 40.0])),
        }]
    );
}

#[test]
fn fast_as_a_factor_and_prices_by_prompt_range() {
    let mut claude = from("anthropic", per_token(4.0, 20.0));
    claude["cache_read_input_token_cost"] = json!(2e-7);
    claude["provider_specific_entry"] = json!({"fast": 2.0, "us": 1.1});
    let claude = row("claude-new-9", claude).unwrap();
    assert_eq!(claude.fast.unwrap(), price([8.0, 40.0, 0.4, 8.0, 16.0]));

    let qwen = json!({
        "litellm_provider": "dashscope", "mode": "chat",
        "tiered_pricing": [
            {"range": [0, 32000.0], "input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6},
            {"range": [32000.0, 1e6], "input_cost_per_token": 2e-6, "output_cost_per_token": 9e-6},
        ],
    });
    let file = boil(&list(&[("dashscope/qwen9", qwen)]), &nothing()).unwrap();
    let qwen = &file.models["qwen9"];
    assert_eq!(qwen.price.input, 1.0);
    assert_eq!(
        (qwen.long[0].over, qwen.long[0].price.output),
        (32_000, 9.0)
    );
}

#[test]
fn free_counts_only_for_a_model_that_is_called_free() {
    let free = |seller| from(seller, per_token(0.0, 0.0));
    let file = boil(
        &list(&[
            ("gpt-7-surprise", free("openai")),
            ("opencode/big-pickle", free("opencode")),
            ("opencode/hy4-free", free("opencode")),
            ("gpt-7-half", per_token(1.0, 0.0)),
        ]),
        &nothing(),
    )
    .unwrap();
    assert!(!file.models.contains_key("gpt-7-surprise"));
    assert!(!file.models.contains_key("opencode/big-pickle"));
    assert!(!file.models.contains_key("gpt-7-half"));
    assert_eq!(file.models["opencode/hy4-free"].price, price([0.0; 5]));
}

#[test]
fn one_absurd_price_drops_only_that_model() {
    for bad in [-1.0, 5_000.0, 1e300] {
        let file = boil(&list(&[("gpt-7", per_token(bad, 6.0))]), &nothing()).unwrap();
        assert!(!file.models.contains_key("gpt-7"), "{bad}");
        assert_eq!(file.listed, 240);
    }
    // in any of its prices
    let mut entry = per_token(1.0, 6.0);
    entry["input_cost_per_token_above_200k_tokens"] = json!(-2e-6);
    assert_eq!(row("gpt-7", entry), None);
    // and what is not a price at all is not a model
    for odd in [
        json!(null),
        json!(7),
        json!([1, 2]),
        json!("text"),
        json!({}),
    ] {
        assert_eq!(row("gpt-7", odd), None);
    }
}

#[test]
fn a_list_that_cannot_be_right_is_refused_as_a_whole() {
    let good = list(&[]);
    let last = boil(&good, &nothing()).unwrap();
    let text = serde_json::to_vec(&good).unwrap();

    // cut off, garbage, something else, something after it
    for cut in [0, 1, text.len() / 2, text.len() - 1] {
        assert!(boil_down(&text[..cut], &last, None, NOW).is_err(), "{cut}");
    }
    for garbage in [
        &b"<!DOCTYPE html><html>"[..],
        b"\x00\xff\x13",
        b"[]",
        b"null",
        b"{}",
        b"\"text\"",
    ] {
        assert!(boil_down(garbage, &last, None, NOW).is_err());
    }
    let twice = [&text[..], &text[..]].concat();
    assert!(boil_down(&twice, &last, None, NOW).is_err());

    // many absurd prices
    let mut negative = good.clone();
    for entry in negative.values_mut().step_by(5) {
        entry["input_cost_per_token"] = json!(-1e-6);
    }
    assert!(boil(&negative, &last).is_err());

    // a whole maker gone
    let mut no_grok = good.clone();
    no_grok.retain(|id, _| !id.contains("grok"));
    assert!(boil(&no_grok, &last).unwrap_err().contains("grok"));

    // much smaller than before
    let mut big = list(&[]);
    for i in 0..400 {
        big.insert(format!("gpt-more-{i}x"), per_token(1.0, 2.0));
    }
    let big = boil(&big, &nothing()).unwrap();
    assert!(boil(&good, &big).is_err());
    assert!(boil(&good, &last).is_ok(), "the same size is fine");

    // prices per thousand instead of per token
    let mut other_unit = good.clone();
    for entry in other_unit.values_mut() {
        entry["input_cost_per_token"] = json!(3e-5);
    }
    assert!(boil(&other_unit, &last).unwrap_err().contains("tenfold"));
}

#[test]
fn deeply_nested_input_is_an_error_and_not_a_crash() {
    let text = format!("{{\"a\":{}", "[".repeat(200_000));
    assert!(boil_down(text.as_bytes(), &nothing(), None, NOW).is_err());
}

#[test]
fn a_model_that_is_no_longer_listed_keeps_its_last_price() {
    let last = boil(&list(&[("gpt-7", per_token(1.0, 6.0))]), &nothing()).unwrap();
    let next = boil(&list(&[]), &last).unwrap();
    assert_eq!(next.models["gpt-7"], last.models["gpt-7"]);
    assert_eq!(next.listed, 240, "but it does not count as listed");
}

#[test]
fn the_maker_wins_and_gateways_keep_what_they_charge() {
    let mut maker = per_token(5.0, 30.0);
    maker["cache_read_input_token_cost"] = json!(5e-7);
    maker["input_cost_per_token_priority"] = json!(1e-5);
    maker["output_cost_per_token_priority"] = json!(6e-5);
    let file = boil(
        &list(&[
            // before the maker's own entry, and with another price
            ("dashscope/glm-9", from("dashscope", per_token(9.0, 9.0))),
            ("zai/glm-9", from("zai", per_token(1.4, 4.4))),
            ("gpt-7", maker),
            // says less than the maker, but nothing else
            (
                "github_copilot/gpt-7",
                from("github_copilot", per_token(5.0, 30.0)),
            ),
            ("opencode/gpt-7", from("opencode", per_token(4.0, 20.0))),
        ]),
        &nothing(),
    )
    .unwrap();
    assert_eq!(file.models["glm-9"].price.input, 1.4);
    assert_eq!(file.models["copilot/gpt-7"], file.models["gpt-7"]);
    assert_eq!(file.models["opencode/gpt-7"].price.input, 4.0);
    assert_eq!(file.models["opencode/gpt-7"].fast, None);
}

#[test]
fn only_text_models_of_the_kept_sellers_with_plain_ids_are_kept() {
    let mut image = per_token(1.0, 6.0);
    image["mode"] = json!("image_generation");
    let long_id = format!("gpt-{}", "9".repeat(200));
    let file = boil(
        &list(&[
            ("gpt-image-7", image),
            ("ft:gpt-7", per_token(1.0, 6.0)),
            ("azure/gpt-7", from("azure", per_token(1.0, 6.0))),
            ("gpt 7\n", per_token(1.0, 6.0)),
            (long_id.as_str(), per_token(1.0, 6.0)),
            (
                "bedrock/us-gov-west-1/anthropic.claude-old-20250219-v1:0",
                from("bedrock", per_token(3.6, 18.0)),
            ),
            (
                "anthropic.claude-old-20250219-v1:0",
                from("bedrock_converse", per_token(3.0, 15.0)),
            ),
        ]),
        &nothing(),
    )
    .unwrap();
    assert_eq!(file.listed, 241);
    let old = &file.models["claude-old-20250219"];
    assert_eq!(old.price, price([3.0, 15.0, 3.0, 3.0, 6.0]));
}
