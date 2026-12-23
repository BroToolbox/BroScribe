//! The coding agents BroScribe knows, embedded from `agents.toml` and read by
//! the CLI and the app.

use std::sync::OnceLock;

const AGENTS_TOML: &str = include_str!("agents.toml");

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    agent: Vec<AgentSpec>,
}

/// One `[[agent]]` of `agents.toml`.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub binaries: Vec<String>,
    #[serde(default)]
    pub dirs: Vec<String>,
    /// Global skill folder, relative to the home folder.
    pub skill: String,
    /// `mcp add` argv after the binary; `{cli}` is the CLI's path.
    pub mcp_add: Option<Vec<String>>,
    pub mcp_remove: Option<Vec<String>>,
}

/// The agents BroScribe knows, in report order.
pub fn registry() -> &'static [AgentSpec] {
    static REGISTRY: OnceLock<Vec<AgentSpec>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        // Embedded and checked by the CLI's `the_agent_registry_is_valid`.
        toml::from_str::<Registry>(AGENTS_TOML)
            .map(|r| r.agent)
            .unwrap_or_default()
    })
}
