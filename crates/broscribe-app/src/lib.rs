//! The BroScribe desktop app (design §4, plan M3). A library so the view
//! models are testable with GPUI's `TestAppContext`; `main.rs` wires the
//! native platform.

// The catalogue keys are crate-private so that `dead_code` finds unused ones. No other crate uses
// the public items that take a key.
#![allow(private_interfaces)]
// clippy.toml bans calls the shipped app must not make. Tests may make them.
#![cfg_attr(test, allow(clippy::disallowed_methods, clippy::disallowed_types))]

// Only gpui-component's own keys. BroScribe uses the typed app catalog in i18n.
rust_i18n::i18n!("locales/widgets");

pub mod daemon;
pub mod dictation;
pub mod entry;
pub mod generation;
pub mod i18n;
pub mod jobs;
pub mod launch;
pub mod learning;
pub mod menu;
pub(crate) mod model_catalog;
pub mod notify;
pub mod readers;
pub mod state;
#[cfg(test)]
pub(crate) mod test_support;
pub mod ui;
pub mod ui_state;
pub mod views;
pub mod watch;
