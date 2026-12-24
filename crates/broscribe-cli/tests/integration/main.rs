//! Consolidated integration tests for `broscribe-cli`.
//!
//! Grouping all suites into one test binary avoids repeatedly linking the
//! static ML runtimes (sherpa-onnx, whisper.cpp) on every suite. Tests that
//! send signals to their own process (`live_progress`) or mutate process-global
//! working directory (`recording_cli`) isolate those steps in `current_exe()`
//! child invocations.

mod agents;
mod cli;
mod config_cli;
mod diagnostics;
mod engine_state_machine;
mod live_progress;
mod mcp;
mod mcp_binary;
mod parity;
mod recording_cli;
mod search_stdin;
mod templates_stdin;
mod translation;
