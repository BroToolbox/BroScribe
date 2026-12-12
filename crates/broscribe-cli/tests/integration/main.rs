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

/// Shared fake [`broscribe_cli::Deps`] rooted at `tmp` for in-process CLI tests.
pub(crate) fn fake_deps(tmp: &std::path::Path) -> broscribe_cli::Deps {
    use broscribe_models::fakes::FakeModelProvider;
    use broscribe_platform::DecoderChain;
    use broscribe_platform::fakes::{
        FakeAgentInstanceProbe, FakeAutostart, FakeBrowserLauncher, FakeMicCapture, FakePaths,
        FakeProcessProbe, FakeProcessTreeControl, FakeSecretStore, FakeTrustStore,
    };

    broscribe_cli::Deps {
        clock: broscribe_cli::system_clock(),
        paths: Box::new(FakePaths::new(tmp)),
        updates: broscribe_cli::UpdateDeps::with_transport(
            std::sync::Arc::new(broscribe_platform::update::FakeUpdatePlatform::new(
                tmp.join("install"),
                "synthetic-test-target",
            )),
            std::sync::Arc::new(broscribe_updates::FakeTransport::default()),
        ),
        models: Box::new(FakeModelProvider::default()),
        decoder: DecoderChain::default(),
        process: Box::new(FakeProcessProbe::new(std::process::id())),
        mic: Box::new(FakeMicCapture::new(16_000)),
        secrets: std::sync::Arc::new(FakeSecretStore::default()),
        browser: std::sync::Arc::new(FakeBrowserLauncher::default()),
        agent_instance: Box::new(FakeAgentInstanceProbe::default()),
        autostart: Box::new(FakeAutostart::default()),
        agents: broscribe_cli::AgentEnv::isolated(tmp),
        execution: broscribe_models::ExecutionContext::new(
            std::sync::Arc::new(FakeProcessTreeControl::default()),
            std::sync::Arc::new(FakeTrustStore::default()),
        ),
        daemon_stop_wait: None,
    }
}
