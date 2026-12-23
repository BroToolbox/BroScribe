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
        // Embedded and checked by `the_agent_registry_is_valid`.
        toml::from_str::<Registry>(AGENTS_TOML)
            .map(|r| r.agent)
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_registry_is_valid() {
        // A file that does not parse would leave `registry` empty.
        let agents = toml::from_str::<Registry>(AGENTS_TOML).unwrap().agent;
        let ids: Vec<&str> = agents.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "claude", "codex", "gemini", "agy", "cursor", "copilot", "opencode", "windsurf"
            ]
        );
        for s in &agents {
            assert!(!s.name.is_empty(), "{}", s.id);
            assert!(
                !s.binaries.is_empty() || !s.dirs.is_empty(),
                "{}: no way to detect it",
                s.id
            );
            assert!(s.skill.ends_with("/skills/broscribe"), "{}", s.id);
            assert!(
                !s.skill.starts_with('/') && !s.skill.contains(".."),
                "{}",
                s.id
            );
            assert_eq!(s.mcp_add.is_some(), s.mcp_remove.is_some(), "{}", s.id);
            if let Some(add) = &s.mcp_add {
                assert_eq!(add.iter().filter(|a| *a == "{cli}").count(), 1, "{}", s.id);
                assert!(!s.binaries.is_empty(), "{}: MCP needs a binary", s.id);
            }
        }
    }
}
