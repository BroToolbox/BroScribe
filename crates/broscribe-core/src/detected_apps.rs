//! Display names from the meeting detection registry.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use serde::Deserialize;

/// The registry is also read by the detector. Keep the names in its data file.
const BUILTIN_RULES: &str = include_str!("../../broscribe-detect/src/detect.toml");

#[derive(Deserialize)]
struct Registry {
    #[serde(default)]
    apps: Vec<App>,
}

#[derive(Deserialize)]
struct App {
    id: String,
    name: String,
}

fn builtin_names() -> &'static BTreeMap<String, String> {
    static BUILTIN: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    BUILTIN.get_or_init(|| {
        let builtin: Registry = toml::from_str(BUILTIN_RULES).expect("built-in detector names");
        builtin
            .apps
            .into_iter()
            .map(|app| (app.id.to_ascii_lowercase(), app.name))
            .collect()
    })
}

pub fn names(data_dir: &Path) -> BTreeMap<String, String> {
    let mut map = builtin_names().clone();
    if let Some(overrides) = std::fs::read_to_string(data_dir.join("detect.toml"))
        .ok()
        .and_then(|text| toml::from_str::<Registry>(&text).ok())
    {
        for app in overrides.apps {
            map.insert(app.id.to_ascii_lowercase(), app.name);
        }
    }
    map
}
