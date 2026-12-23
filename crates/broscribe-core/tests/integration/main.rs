mod maintenance;
mod prop_config_migrations;
mod prop_formatting;
mod prop_index_consistency;
mod prop_people_voices;
mod prop_queue_scheduler;
mod prop_undo_history;

/// Runs `default_cases`, or `long_cases` when BROSCRIBE_PROPTEST_LONG is set to
/// anything but 0. PROPTEST_CASES overrides both.
fn prop_config(default_cases: u32, long_cases: u32) -> proptest::test_runner::Config {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            let long =
                std::env::var("BROSCRIBE_PROPTEST_LONG").is_ok_and(|v| !v.is_empty() && v != "0");
            if long { long_cases } else { default_cases }
        });
    proptest::test_runner::Config {
        cases,
        ..Default::default()
    }
}
