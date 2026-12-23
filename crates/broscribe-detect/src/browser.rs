//! Calls in a browser, known only by a window title (design §9). They are
//! never detected: the agent tells the user, who starts the recording.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use broscribe_platform::{MicUser, WindowInfo};
use serde::Deserialize;

use crate::glob::glob_match;
use crate::rules::{DetectRules, bundle_matches};

/// Browsers by name, and window titles by the app whose call they name.
#[derive(Deserialize)]
struct Table {
    browsers: BTreeMap<String, Vec<String>>,
    services: BTreeMap<String, Vec<String>>,
}

static TABLE: LazyLock<Table> =
    LazyLock::new(|| toml::from_str(include_str!("browsers.toml")).expect("built-in browsers"));

fn name(bundle: &str) -> Option<&'static str> {
    let known = |ids: &[String]| ids.iter().any(|id| bundle_matches(id, bundle));
    let mut browsers = TABLE.browsers.iter();
    Some(browsers.find(|(_, ids)| known(ids))?.0)
}

/// The browser a microphone user stands for, unless a rule of the user's own claims it.
pub(crate) fn browser(rules: &DetectRules, user: &MicUser) -> Option<&'static str> {
    let apps = rules.apps();
    let claimed = |id: &str| (apps.iter()).any(|a| a.id != "meet" && a.matches_bundle(id));
    // The program as detection resolves it, then as the system names it.
    let resolved = rules.resolve_app_bundle(user);
    let ids = [resolved.as_deref(), user.bundle_id.as_deref()];
    let mut ids = ids.into_iter().flatten();
    if ids.clone().any(claimed) {
        return None;
    }
    ids.find_map(name)
}

/// The app, among the `wanted`, whose call the first window of `browser` names.
pub(crate) fn call(
    (browser, user): (&str, &MicUser),
    windows: &[WindowInfo],
    wanted: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    // Its windows by process; by program only when none has the process.
    let pids = [user.pid, user.responsible_pid.unwrap_or(user.pid)];
    let by_pid = windows.iter().any(|w| pids.contains(&w.pid));
    let own = windows.iter().filter(|w| match by_pid {
        true => pids.contains(&w.pid),
        false => w.bundle_id.as_deref().and_then(name) == Some(browser),
    });
    own.filter_map(|w| w.title.as_deref()).find_map(|title| {
        let named = |titles: &[String]| titles.iter().any(|p| glob_match(p, title));
        let mut services = TABLE.services.iter();
        let (app, _) = services.find(|(app, titles)| wanted(app) && named(titles))?;
        Some(app.as_str())
    })
}
