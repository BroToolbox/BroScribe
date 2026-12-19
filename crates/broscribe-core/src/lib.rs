//! BroScribe core: the library file schema, layout and files, the
//! single-writer lock, configuration, retention policy, the `meeting.md`
//! renderer and the one transcript projection every front end reads.

pub mod activity;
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
pub mod learning;
pub mod ledger;
pub mod library;
pub mod lifecycle;
pub mod live_identity;
pub mod lock;
pub mod maintenance;
pub mod manual_actions;
pub mod names;
pub mod ops;
pub mod paths;
pub mod process;
pub mod provider_address;
pub mod publication;
pub mod queue;
pub mod render;
pub mod retention;
pub mod schema;
pub mod secret;
pub mod templates;
pub mod transcript;
pub mod translation;

pub use error::{Error, Result};
pub use ids::{MeetingId, PersonId, SpeakerId};
pub use library::{Library, WriteTx};
