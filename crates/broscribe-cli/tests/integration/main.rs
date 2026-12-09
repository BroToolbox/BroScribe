//! Consolidated process-safe integration tests for `broscribe-cli`.
//!
//! Grouping independent suites into one test binary avoids repeatedly
//! linking the static ML runtimes (sherpa-onnx, whisper.cpp) on every suite.
//! Suites that send signals to their own process (`interrupt_notice`) or
//! mutate process-global working directory (`recording_cli`) stay separate.

mod agents;
mod cli;
mod config_cli;
mod diagnostics;
mod engine_state_machine;
mod live_progress;
mod mcp;
mod mcp_binary;
mod parity;
mod search_stdin;
mod templates_stdin;
