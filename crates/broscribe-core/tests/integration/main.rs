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
    proptest::test_runner::Config {
        cases: broscribe_core::test_support::proptest_cases(default_cases, long_cases),
        ..Default::default()
    }
}
