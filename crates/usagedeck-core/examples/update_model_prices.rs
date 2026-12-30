//! Boils LiteLLM's public price list down to the copy that is built into the app, with the same
//! code and the same checks the app uses for a fresh list. Run by `scripts/update-model-prices.ps1`:
//!
//! `cargo run -p usagedeck-core --example update_model_prices -- <downloaded list> <file to write>`

use std::time::{SystemTime, UNIX_EPOCH};
use usagedeck_core::usage::price_list::{built_in, public::boil_down};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let (Some(list), Some(out)) = (args.next(), args.next()) else {
        return Err("usage: update_model_prices <downloaded list> <file to write>".into());
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    let file = boil_down(&std::fs::read(list)?, built_in(), None, now)?;
    let text = file.to_text()?;
    std::fs::write(&out, &text)?;
    println!(
        "{} models in the list, {} kept in all, {} bytes",
        file.listed,
        file.models.len(),
        text.len()
    );
    Ok(())
}
