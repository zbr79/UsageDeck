use super::*;
use flate2::{write::GzEncoder, Compression};
use std::io::Write;

const NOW: i64 = 1_800_000_000_000;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("usagedeck-prices-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn checks_come_daily_and_sooner_for_a_new_model() {
    let plan = |checked, failed| Schedule {
        started: NOW,
        checked,
        failed,
        jitter: HOUR,
    };
    let due = |plan: Schedule, missing| plan.next(NOW, missing) - NOW;

    // a start: a minute later, unless the last check is recent
    assert_eq!(due(plan(0, None), false), MINUTE);
    assert_eq!(due(plan(NOW - 30 * HOUR, None), false), MINUTE);
    assert_eq!(due(plan(NOW - 2 * HOUR, None), false), 4 * HOUR);
    assert_eq!(due(plan(NOW - 2 * HOUR, None), true), 4 * HOUR);

    // running: once a day and an hour, or six hours after the last check for a new model
    let running = Schedule {
        started: NOW - 50 * HOUR,
        ..plan(NOW - HOUR, None)
    };
    assert_eq!(due(running, false), 24 * HOUR);
    assert_eq!(due(running, true), 5 * HOUR);

    // failures: longer each time, and a new model does not shorten that
    let after = |times| due(plan(0, Some((NOW, times))), true);
    let jitter = HOUR / 20;
    assert_eq!(after(1), 10 * MINUTE + jitter);
    assert_eq!(after(2), 30 * MINUTE + jitter);
    assert_eq!(after(5), 24 * HOUR + jitter);
    assert_eq!(after(500), 24 * HOUR + jitter);

    // a clock that was set back a year
    assert_eq!(due(plan(NOW + 365 * 24 * HOUR, None), false), MINUTE);
}

#[test]
fn only_what_can_be_a_new_model_is_a_reason_to_check() {
    for model in ["<synthetic-9>", "auto", "default", "", &"9".repeat(500)] {
        missing(model);
    }
    missing("claude-reason-41");
    let asked_for = lock_missing().new.clone();
    assert!(asked_for.contains("claude-reason-41"));
    assert!(!asked_for.contains("auto") && !asked_for.contains("<synthetic-9>"));

    // checked, and the list does not have it: no reason any more
    missing_checked(HashSet::from(["claude-reason-41".to_string()]));
    missing("claude-reason-41");
    assert!(!lock_missing().new.contains("claude-reason-41"));
}

#[test]
fn a_reply_that_unpacks_to_too_much_is_refused() {
    let zip = |text: &[u8]| {
        let mut z = GzEncoder::new(Vec::new(), Compression::best());
        z.write_all(text).unwrap();
        z.finish().unwrap()
    };
    assert_eq!(unzip(&zip(b"{\"a\":1}"), 100).unwrap(), b"{\"a\":1}");
    assert_eq!(unzip(&zip(&[b'x'; 100]), 100).unwrap().len(), 100);
    assert!(unzip(&zip(&[b'x'; 101]), 100).is_err());
    assert!(unzip(&zip(&vec![0; 1 << 20]), 1000).is_err());
    assert!(unzip(b"not gzip at all", 100).is_err());
    let cut = zip(&(0..=255).cycle().take(5_000).collect::<Vec<u8>>());
    assert!(unzip(&cut[..cut.len() / 2], 10_000).is_err());
}

#[test]
fn the_saved_list_is_used_only_while_it_is_newer_than_the_built_in_one() {
    let dir = temp_dir("saved");
    let built_in = built_in();
    assert_eq!(&newest(&dir), built_in, "nothing saved yet");

    let row = built_in.models["claude-opus-5-5"].clone();
    let mut saved = built_in.clone();
    saved.fetched += 1;
    saved.models.insert("claude-gone-1".into(), row);
    save(&dir, &saved);
    assert_eq!(load(&dir).as_ref(), Some(&saved));
    assert_eq!(newest(&dir), saved);

    // an update of the app brought a newer one; what only the old one has is kept
    saved.fetched = built_in.fetched - 1;
    saved.models.get_mut("gpt-5.5").unwrap().price.input = 1.0;
    save(&dir, &saved);
    let list = newest(&dir);
    assert_eq!(list.fetched, built_in.fetched);
    assert_eq!(list.models["gpt-5.5"], built_in.models["gpt-5.5"]);
    assert!(list.models.contains_key("claude-gone-1"));

    // a broken file is as good as none
    for broken in [&b""[..], b"{", b"\0\0\0\0", b"{\"format\":1}"] {
        std::fs::write(dir.join(PRICES_FILE), broken).unwrap();
        assert_eq!(&newest(&dir), built_in);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The real request, twice: the second one has to be answered with "not modified".
///
/// `USAGEDECK_TEST_CA` can name a PEM file with the certificate of a proxy in between.
#[test]
#[ignore = "needs the internet"]
fn the_public_list_can_be_fetched() {
    let client = || {
        let client = crate::hardened_http();
        match std::env::var_os("USAGEDECK_TEST_CA") {
            Some(pem) => reqwest::Certificate::from_pem_bundle(&std::fs::read(pem).unwrap())
                .unwrap()
                .into_iter()
                .fold(client, |c, cert| c.add_root_certificate(cert)),
            None => client,
        }
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let first = rt.block_on(fetch(client(), built_in())).unwrap().unwrap();
    println!(
        "{} models, {} bytes to keep, etag {:?}",
        first.listed,
        first.to_text().unwrap().len(),
        first.etag
    );
    assert!(first.etag.is_some());
    let same = rt.block_on(fetch(client(), &first)).unwrap();
    assert!(same.is_none(), "not modified");
}
