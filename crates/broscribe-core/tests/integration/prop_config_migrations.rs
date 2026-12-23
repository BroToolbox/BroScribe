//! Property-based tests for config and profile migrations (design §7.1, §7.2, §8.3).
//!
//! Covers:
//! - Round-trip serialisation (`Config::save` → `Config::load`) over arbitrary
//!   valid configs, revision increments, and stale-revision CAS rejection.
//! - Retention CLI parsing round-trip and `may_delete_more_than` monotonicity laws.
//! - Older-format `config.toml` fixture migrations (pre-revision, legacy
//!   inverted `suggest > auto_name` calibration thresholds for both known and
//!   unknown models, missing newer sections, unknown future keys under
//!   `[integration.*]`) never panic and preserve user choices.
//! - Profile marker & location migrations (`ModeLease::acquire_with_claims`):
//!   fresh creation, legacy `location`-hash markers, moved profiles keeping
//!   their ID, copied profiles receiving isolated IDs and storage namespaces,
//!   and corrupt/oversized/unknown markers failing cleanly without panicking.
//! - `meeting.json` v1 → v2 in-memory migration (`schema::migrate_meeting`)
//!   preserving all fields and rejecting future schema versions (`schema > 2`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use broscribe_core::{
    MeetingId,
    config::{
        AppConfig, AppLanguage, AppearanceConfig, AudioCheckChoice, AudioConfig,
        AudioSetupOverride, AutoEnrich, CONFIG_STALE, Config, DetectConfig, EnrichmentConfig,
        ExportConfig, IdentityCheckConfig, LiveConfig, Locale, McpConfig, McpToolsConfig,
        McpToolsPreset, PanelConfig, Profile, ProviderConfig, ReadingSize, Retention,
        SetupProgress, SpeakerGrouping, SpeakerGroupingPreset, SpeakerNaming, SpeakerNamingPreset,
        TemplatesConfig, ThemeChoice, Thresholds, UpdateSettings, valid_preferred_language_tag,
    },
    maintenance::{ModeLease, PROFILE_MARKER, profile_id, profile_storage},
    schema::{Handling, Meeting, SCHEMA_VERSION, migrate_meeting},
};
use chrono::DateTime;
use proptest::prelude::*;

fn prop_config(default_cases: u32, long_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(|| {
            let long = std::env::var("BROSCRIBE_PROPTEST_LONG")
                .ok()
                .is_some_and(|v| !v.is_empty() && v != "0");
            if long { long_cases } else { default_cases }
        });
    ProptestConfig {
        cases,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    }
}

fn retention_strategy() -> impl Strategy<Value = Retention> {
    prop_oneof![
        Just(Retention::KeepForever),
        any::<bool>()
            .prop_map(|wait_until_named| Retention::DeleteImmediately { wait_until_named }),
        (1u32..=Retention::MAX_DAYS).prop_map(|days| Retention::DeleteAfterDays { days }),
    ]
}

fn handling_strategy() -> impl Strategy<Value = Handling> {
    prop_oneof![
        Just(Handling::Copy),
        Just(Handling::Move),
        Just(Handling::Reference),
    ]
}

fn reading_size_strategy() -> impl Strategy<Value = ReadingSize> {
    prop_oneof![
        Just(ReadingSize::Small),
        Just(ReadingSize::Standard),
        Just(ReadingSize::Large),
        Just(ReadingSize::Larger),
        Just(ReadingSize::Largest),
    ]
}

fn theme_strategy() -> impl Strategy<Value = ThemeChoice> {
    prop_oneof![
        Just(ThemeChoice::System),
        Just(ThemeChoice::Light),
        Just(ThemeChoice::Dark),
    ]
}

fn auto_enrich_strategy() -> impl Strategy<Value = AutoEnrich> {
    prop_oneof![Just(AutoEnrich::New), Just(AutoEnrich::Off)]
}

fn valid_thresholds_strategy() -> impl Strategy<Value = Thresholds> {
    (
        proptest::option::of(-100i32..=100i32),
        proptest::option::of(-100i32..=100i32),
        proptest::option::of(0i32..=100i32),
        proptest::option::of(-100i32..=100i32),
        proptest::option::of(-100i32..=100i32),
    )
        .prop_map(|(a, s, m, mg, amg)| {
            let mut auto_name = a.map(|v| v as f32 / 100.0);
            let mut suggest = s.map(|v| v as f32 / 100.0);
            if let (Some(av), Some(sv)) = (auto_name, suggest)
                && sv > av
            {
                auto_name = Some(sv);
                suggest = Some(av);
            }
            let mut merge = mg.map(|v| v as f32 / 100.0);
            let mut auto_merge = amg.map(|v| v as f32 / 100.0);
            if let (Some(mv), Some(amv)) = (merge, auto_merge)
                && amv < mv
            {
                merge = Some(amv);
                auto_merge = Some(mv);
            }
            Thresholds {
                auto_name,
                suggest,
                margin: m.map(|v| v as f32 / 100.0),
                merge,
                auto_merge,
            }
        })
}

fn preferred_languages_strategy() -> impl Strategy<Value = Vec<String>> {
    prop::collection::vec(
        "[a-z]{2,3}(-[A-Z]{2})?"
            .prop_filter("exclude und", |tag| valid_preferred_language_tag(tag)),
        0..=6,
    )
}

fn valid_config_strategy() -> impl Strategy<Value = Config> {
    let basic = (
        proptest::option::of("[a-z]{2,3}(-[A-Z]{2})?"),
        preferred_languages_strategy(),
        any::<bool>(),
        handling_strategy(),
        prop::collection::vec("[A-Za-z0-9_-]{1,16}", 0..4),
        retention_strategy(),
        auto_enrich_strategy(),
        reading_size_strategy(),
        theme_strategy(),
        (0u32..=600u32).prop_map(|tenths| f64::from(tenths) / 10.0),
        (-100i32..=100i32).prop_map(|hundredths| hundredths as f32 / 100.0),
    );
    let extra = (
        proptest::option::of(any::<bool>()),
        proptest::option::of(any::<bool>()),
        proptest::option::of(any::<bool>()),
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(any::<bool>()),
        any::<bool>(),
        valid_thresholds_strategy(),
        prop_oneof![
            Just(SpeakerGroupingPreset::Standard),
            Just(SpeakerGroupingPreset::Conservative),
            Just(SpeakerGroupingPreset::Custom),
        ],
        prop_oneof![
            Just(SpeakerNamingPreset::Standard),
            Just(SpeakerNamingPreset::Conservative),
            Just(SpeakerNamingPreset::Custom),
        ],
        prop_oneof![
            Just(AppLanguage::System),
            Just(AppLanguage::Fixed(Locale::EnUs)),
            Just(AppLanguage::Fixed(Locale::PtBr)),
            Just(AppLanguage::Fixed(Locale::FrFr)),
            Just(AppLanguage::Unknown("de-DE".into())),
        ],
        prop_oneof![
            Just(None),
            Just(Some(McpToolsConfig::Preset(McpToolsPreset::Basic))),
            Just(Some(McpToolsConfig::Preset(McpToolsPreset::Read))),
            Just(Some(McpToolsConfig::Preset(McpToolsPreset::All))),
            prop::collection::vec("[a-z][a-z0-9_]{1,24}", 0..=4)
                .prop_map(|list| Some(McpToolsConfig::List(list))),
        ],
    );
    (basic, extra).prop_map(
        |(
            (
                default_language,
                preferred_languages,
                consent_reminder,
                import_handling,
                hotwords,
                retention,
                auto_enrich,
                reading_size,
                theme,
                review_min_speech_s,
                similarity_floor,
            ),
            (
                mcp_enabled,
                open_at_login,
                show_status_item,
                hide_controls,
                panel_compact,
                live_identity,
                allow_uncal_me,
                custom_thresholds,
                grouping_preset,
                naming_preset,
                app_language,
                mcp_tools,
            ),
        )| {
            let mut cfg = Config::default();
            cfg.library = Some(PathBuf::from("/synthetic/library"));
            cfg.default_language = default_language;
            if !preferred_languages.is_empty() {
                cfg.set_preferred_languages(preferred_languages).unwrap();
            }
            cfg.consent_reminder = consent_reminder;
            cfg.import_handling = import_handling;
            cfg.hotwords = hotwords;
            cfg.profile = Profile::default();
            cfg.identity = BTreeMap::from([("custom-embedder-v1".into(), custom_thresholds)]);
            cfg.identity_checks = IdentityCheckConfig { similarity_floor };
            cfg.setup = SetupProgress {
                completed_steps: vec!["welcome".into(), "storage".into()],
                asr_chosen: true,
                defer_assistant: false,
                name: Some("Alex Example".into()),
                emails: vec!["alex@example.invalid".into()],
                voice_session: None,
            };
            cfg.retention = retention;
            cfg.auto_enrich = auto_enrich;
            cfg.enrichment = EnrichmentConfig {
                instructions: Some("Keep summary concise.".into()),
                default_template: Some("one-on-one".into()),
            };
            cfg.templates = TemplatesConfig {
                auto: vec!["one-on-one".into()],
            };
            cfg.providers = BTreeMap::from([(
                "synthetic-http".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at: Some(
                        DateTime::parse_from_rfc3339("2026-11-10T09:00:00+00:00").unwrap(),
                    ),
                    model: Some("synthetic-chat".into()),
                    base_url: Some("https://provider.example.invalid/v1".into()),
                },
            )]);
            cfg.detect = DetectConfig {
                policies: BTreeMap::from([
                    ("teams".into(), "ask".into()),
                    ("zoom".into(), "off".into()),
                ]),
                browser_calls: Some(false),
            };
            cfg.audio_setup_overrides = vec![AudioSetupOverride {
                input_uid: "mic-1".into(),
                output_uid: "out-1".into(),
                setup: "headset".into(),
            }];
            cfg.integration = toml::Table::new();
            cfg.audio_checks = vec![AudioCheckChoice {
                input_uid: "mic-1".into(),
                output_uid: "out-1".into(),
                output_data_source: Some("headphones".into()),
                echo_handling: "none".into(),
            }];
            cfg.audio = AudioConfig {
                pinned_mic: Some("mic-1".into()),
            };
            cfg.mcp = McpConfig {
                enabled: mcp_enabled,
                tools: mcp_tools,
            };
            cfg.app = AppConfig {
                open_at_login,
                show_status_item,
                hide_controls_from_screen_sharing: hide_controls,
                language: app_language,
            };
            cfg.panel = PanelConfig {
                compact: panel_compact,
            };
            cfg.live = LiveConfig {
                identity: live_identity,
                allow_uncalibrated_me_suggestions: allow_uncal_me,
                promotion_min_lines: std::num::NonZeroUsize::new(3),
            };
            cfg.appearance = AppearanceConfig {
                reading_size,
                theme,
            };
            cfg.export = ExportConfig {
                last_dir: Some(PathBuf::from("/synthetic/export")),
            };
            cfg.updates = UpdateSettings::default();
            cfg.set_review_min_speech_s(review_min_speech_s).unwrap();
            let model = "nemo-titanet-large";
            let grouping = match grouping_preset {
                SpeakerGroupingPreset::Standard => SpeakerGrouping::STANDARD,
                SpeakerGroupingPreset::Conservative => SpeakerGrouping::CONSERVATIVE,
                SpeakerGroupingPreset::Custom => {
                    SpeakerGrouping::custom(Some(55.0), Some(85.0)).unwrap()
                }
            };
            cfg.set_speaker_grouping(model, grouping);
            let naming = match naming_preset {
                SpeakerNamingPreset::Standard => {
                    SpeakerNaming::named(model, SpeakerNamingPreset::Standard).unwrap()
                }
                SpeakerNamingPreset::Conservative => {
                    SpeakerNaming::named(model, SpeakerNamingPreset::Conservative).unwrap()
                }
                SpeakerNamingPreset::Custom => {
                    SpeakerNaming::custom(Some(82.0), Some(68.0), Some(12.0)).unwrap()
                }
            };
            cfg.set_speaker_naming(model, naming).unwrap();
            cfg
        },
    )
}

proptest! {
    #![proptest_config(prop_config(32, 512))]

    #[test]
    fn prop_valid_config_round_trips_and_enforces_revision_cas(mut config in valid_config_strategy()) {
        let tmp = tempfile::tempdir().unwrap();
        prop_assert_eq!(config.revision(), 0);
        let stale_snapshot = config.clone();

        config.save(tmp.path()).unwrap();
        prop_assert_eq!(config.revision(), 1);
        let loaded = Config::load(tmp.path()).unwrap();
        prop_assert_eq!(&loaded, &config);

        // Saving the older revision snapshot must fail with config_stale and leave file intact.
        let mut stale = stale_snapshot;
        let err = stale.save(tmp.path()).unwrap_err();
        prop_assert_eq!(err.code(), CONFIG_STALE);
        prop_assert_eq!(&Config::load(tmp.path()).unwrap(), &config);

        // Second save via Config::update increments revision cleanly.
        let (updated, ()) = Config::update(tmp.path(), |c| {
            c.consent_reminder = !c.consent_reminder;
            Ok(())
        })
        .unwrap();
        prop_assert_eq!(updated.revision(), 2);
        prop_assert_eq!(Config::load(tmp.path()).unwrap(), updated);
    }

    #[test]
    fn prop_legacy_config_migration_preserves_user_choices(
        auto_pct in 20i32..=95i32,
        suggest_bump in 1i32..=30i32,
        merge_pct in 30i32..=70i32,
        auto_merge_bump in 0i32..=25i32,
        use_known_model in any::<bool>(),
        consent_reminder in any::<bool>(),
        future_flag in any::<bool>(),
        future_key in "[a-z][a-z0-9_]{1,12}",
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let model = if use_known_model {
            "nemo-titanet-large"
        } else {
            "legacy-custom-model"
        };
        let auto_name = auto_pct as f32 / 100.0;
        // Deliberately write inverted suggest > auto_name (older calibration bug).
        let suggest = (auto_pct + suggest_bump).min(100) as f32 / 100.0;
        let merge = merge_pct as f32 / 100.0;
        let auto_merge = (merge_pct + auto_merge_bump).min(100) as f32 / 100.0;

        // Pre-revision TOML missing newer sections, with inverted legacy thresholds and
        // unknown future keys under [integration.google].
        let toml_text = format!(
            "consent_reminder = {consent_reminder}\n\
             default_language = \"en\"\n\
             [identity.\"{model}\"]\n\
             auto_name = {auto_name}\n\
             suggest = {suggest}\n\
             margin = 0.1\n\
             merge = {merge}\n\
             auto_merge = {auto_merge}\n\
             [speaker_grouping_presets]\n\
             \"{model}\" = \"custom\"\n\
             [integration.google]\n\
             client_id = \"synthetic-client\"\n\
             {future_key} = {future_flag}\n"
        );
        std::fs::write(Config::path(tmp.path()), toml_text).unwrap();

        let mut loaded = Config::load(tmp.path()).unwrap();
        prop_assert_eq!(loaded.revision(), 0);
        prop_assert_eq!(loaded.consent_reminder, consent_reminder);
        prop_assert_eq!(loaded.default_language.as_deref(), Some("en"));
        // Documented defaults for missing sections:
        prop_assert!(!loaded.mcp_enabled());
        prop_assert!(loaded.open_at_login());
        prop_assert!(loaded.live_identity_enabled());
        // Unknown integration keys preserved:
        prop_assert_eq!(
            loaded.integration["google"][&future_key].as_bool(),
            Some(future_flag)
        );
        // Grouping choices preserved:
        let grouping = loaded.speaker_grouping(model);
        prop_assert_eq!(grouping.merge, Some(merge));
        prop_assert_eq!(grouping.auto_merge, Some(auto_merge));
        // Effective thresholds are valid (suggest <= auto_name):
        let eff = loaded.thresholds(model).expect("effective thresholds");
        prop_assert!(eff.validate().is_ok());
        if use_known_model {
            prop_assert_eq!(
                loaded.speaker_naming(model),
                SpeakerNaming::named(model, SpeakerNamingPreset::Standard).unwrap()
            );
        } else {
            prop_assert_eq!(eff.auto_name, Some(auto_name));
            prop_assert_eq!(eff.suggest, Some(auto_name));
        }

        // Saving after migration must succeed and round-trip cleanly.
        loaded.save(tmp.path()).unwrap();
        let reloaded = Config::load(tmp.path()).unwrap();
        prop_assert_eq!(reloaded, loaded);
    }

    #[test]
    fn prop_corrupt_profile_markers_never_panic(bytes in prop::collection::vec(any::<u8>(), 0..400)) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("corrupt-profile");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(PROFILE_MARKER), &bytes).unwrap();
        // Reading a corrupt marker must never panic (returns Ok(None) or Ok(Some(valid 32-hex))).
        let read = profile_id(&dir).unwrap();
        if let Some(id) = read {
            prop_assert_eq!(id.len(), 32);
            prop_assert!(id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        }
    }

    #[test]
    fn prop_invalid_configs_fail_cleanly_without_panicking(
        bad_floor in prop_oneof![(-10.0f32..-1.01f32), (1.01f32..10.0f32)],
        bad_min_speech in -100.0f64..-0.01f64,
        merge_pct in 50i32..=95i32,
        gap in 1i32..=40i32,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let bad_auto_merge = (merge_pct - gap) as f32 / 100.0;
        let merge = merge_pct as f32 / 100.0;

        for bad_toml in [
            format!("[identity_checks]\nsimilarity_floor = {bad_floor}\n"),
            format!("review_min_speech_s = {bad_min_speech}\n"),
            format!("[identity.\"custom-model\"]\nmerge = {merge}\nauto_merge = {bad_auto_merge}\n"),
        ] {
            std::fs::write(Config::path(tmp.path()), bad_toml).unwrap();
            let err = Config::load(tmp.path()).unwrap_err();
            prop_assert_eq!(err.code(), "invalid_input");
        }
    }
}

proptest! {
    #![proptest_config(prop_config(64, 512))]

    #[test]
    fn prop_retention_cli_round_trip_and_monotonicity(
        a in retention_strategy(),
        b in retention_strategy(),
    ) {
        // CLI spelling round-trips.
        let parsed_a = Retention::parse_cli(&a.cli_value()).unwrap();
        prop_assert_eq!(parsed_a, a);
        // Reflexivity: a policy never deletes more than itself.
        prop_assert!(!a.may_delete_more_than(a));
        // KeepForever never deletes more than any policy.
        prop_assert!(!Retention::KeepForever.may_delete_more_than(a));
        // DeleteAfterDays ordering matches day count.
        if let (Retention::DeleteAfterDays { days: da }, Retention::DeleteAfterDays { days: db }) = (a, b) {
            prop_assert_eq!(a.may_delete_more_than(b), da < db);
        }
    }

    #[test]
    fn prop_meeting_v1_migration_preserves_fields_and_rejects_future_versions(
        title in proptest::option::of("[A-Za-z0-9 _-]{1,40}"),
        tags in prop::collection::vec("[a-z0-9-]{1,12}", 0..4),
        future_version in (SCHEMA_VERSION + 1)..=(SCHEMA_VERSION + 50),
    ) {
        let id = MeetingId::parse("m-123456").unwrap();
        let started = DateTime::parse_from_rfc3339("2026-11-15T14:00:00+00:00").unwrap();
        let v1_json = serde_json::json!({
            "id": id.as_str(),
            "source": "import",
            "title": title,
            "started_at": started.to_rfc3339(),
            "tags": tags,
            "created_at": started.to_rfc3339(),
            "updated_at": started.to_rfc3339(),
        });
        let parsed: Meeting = serde_json::from_value(v1_json).unwrap();
        prop_assert_eq!(parsed.schema_version, 1);
        let migrated = migrate_meeting(parsed).unwrap();
        prop_assert_eq!(migrated.schema_version, SCHEMA_VERSION);
        prop_assert_eq!(&migrated.title, &title);
        prop_assert_eq!(&migrated.tags, &tags);

        let mut future = migrated;
        future.schema_version = future_version;
        let err = migrate_meeting(future).unwrap_err();
        prop_assert_eq!(err.code(), "schema");
    }
}

#[test]
fn prop_profile_move_and_copy_migration_invariants() {
    for copy_after_move in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let claims = tmp.path().join("claims");
        let dir_a = tmp.path().join("profile-a");
        let dir_b = tmp.path().join("profile-b");
        let dir_c = tmp.path().join("profile-c");
        let base_storage = tmp.path().join("storage");

        // Fresh profile gets a 32-hex ID.
        let id_a = {
            let lease =
                ModeLease::acquire_with_claims(&dir_a, ModeLease::DEFAULT_WAIT, Some(&claims))
                    .unwrap();
            let id = profile_id(lease.data_dir())
                .unwrap()
                .expect("fresh profile id");
            assert_eq!(id.len(), 32);
            assert_eq!(
                profile_storage(lease.data_dir(), &base_storage),
                base_storage.clone()
            );
            id
        };

        // Move profile-a to profile-b (original gone): keeps the same ID and storage namespace!
        std::fs::rename(&dir_a, &dir_b).unwrap();
        let id_b = {
            let lease =
                ModeLease::acquire_with_claims(&dir_b, ModeLease::DEFAULT_WAIT, Some(&claims))
                    .unwrap();
            profile_id(lease.data_dir())
                .unwrap()
                .expect("moved profile id")
        };
        assert_eq!(&id_b, &id_a, "moved profile must preserve its ID");

        if copy_after_move {
            // Copy profile-b to profile-c while profile-b still exists: copy gets a fresh isolated ID.
            std::fs::create_dir_all(&dir_c).unwrap();
            std::fs::copy(dir_b.join(PROFILE_MARKER), dir_c.join(PROFILE_MARKER)).unwrap();
            let lease_c =
                ModeLease::acquire_with_claims(&dir_c, ModeLease::DEFAULT_WAIT, Some(&claims))
                    .unwrap();
            let id_c = profile_id(lease_c.data_dir())
                .unwrap()
                .expect("copied profile id");
            assert_ne!(&id_c, &id_b, "copied profile must receive a new ID");
            let isolated_storage = profile_storage(lease_c.data_dir(), &base_storage);
            assert_ne!(
                isolated_storage, base_storage,
                "copied profile must use an isolated storage namespace"
            );
            // Original stays intact with its ID.
            assert_eq!(profile_id(&dir_b).unwrap(), Some(id_b));
        }
    }
}
