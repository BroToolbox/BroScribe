//! BroScribe core: the library file schema, layout and files, the
//! single-writer lock, configuration, retention policy, the `meeting.md`
//! renderer and the one transcript projection every front end reads.

pub mod activity;
pub mod agents;
pub mod audio;
pub mod calendar;
pub mod cleanup;
pub mod config;
pub mod confirmation;
pub mod detected_apps;
pub mod dictation;
pub mod dictation_config;
pub mod display_units;
pub mod error;
pub mod export;
pub mod follow_up;
pub mod fsutil;
pub mod identity;
pub mod ids;
pub mod import_files;
pub mod index;
pub mod intervals;
pub mod learning;
pub mod ledger;
pub mod library;
pub mod lifecycle;
pub mod live_identity;
pub mod lock;
pub mod maintenance;
pub mod manual_actions;
pub mod model_languages;
pub mod names;
pub mod ops;
pub mod passages;
pub mod paths;
pub mod process;
pub mod provider_address;
pub mod publication;
pub mod questions;
pub mod queue;
pub mod render;
pub mod retention;
pub mod schema;
pub mod secret;
pub mod summary_sources;
pub mod templates;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod transcript;
pub mod translation;
pub mod uninstall;

pub use error::{Error, Result};
pub use ids::{MeetingId, PersonId, SpeakerId};
pub use library::{Library, WriteTx};

/// Acquires `mutex`, recovering the inner value if a prior holder panicked.
pub fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Case folding for name, alias, e-mail, tag, and speaker-text matching.
pub fn fold(s: &str) -> String {
    s.trim().to_lowercase()
}

/// Maximum byte length of a single cached HTTP `ETag` / validator header value.
pub const MAX_HTTP_VALIDATOR_BYTES: usize = 512;

fn is_opaque_http_etag(value: &str) -> bool {
    value.len() >= 2
        && value.starts_with('"')
        && value.ends_with('"')
        && value[1..value.len() - 1]
            .bytes()
            .all(|b| b == 0x21 || (0x23..=0x7e).contains(&b))
}

/// Validates RFC 9110 §8.8.3 entity-tag syntax (`"..."` or `W/"..."`, ASCII
/// `etagc` bytes `0x21` / `0x23..=0x7e`, allowing empty `""` / `W/""`),
/// `<= 512` bytes, never `*`.
pub fn is_valid_http_etag(etag: &str) -> bool {
    etag.len() <= MAX_HTTP_VALIDATOR_BYTES
        && is_opaque_http_etag(etag.strip_prefix("W/").unwrap_or(etag))
}

/// Validates a strong RFC 9110 §8.8.3 entity-tag (`"..."`, never weak `W/`).
pub fn is_strong_http_etag(etag: &str) -> bool {
    etag.len() <= MAX_HTTP_VALIDATOR_BYTES && is_opaque_http_etag(etag)
}
