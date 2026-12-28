//! The default devices PipeWire's `default` metadata names.

/// Revisions remember a change even if the old input or output is restored
/// in the same batch. Provider IDs track which metadata global owns
/// each default when multiple globals share the `default` name.
#[derive(Clone, Default)]
pub(crate) struct DefaultNodes {
    pub sink: Option<String>,
    pub sink_revision: u64,
    pub source: Option<String>,
    pub source_revision: u64,
    sink_provider: Option<u32>,
    source_provider: Option<u32>,
}

impl DefaultNodes {
    /// Applies one metadata property from global `provider`. The defaults
    /// belong to subject 0, where no key clears that provider's entries.
    pub(crate) fn set(
        &mut self,
        provider: u32,
        subject: u32,
        key: Option<&str>,
        value: Option<&str>,
    ) {
        if subject != 0 {
            return;
        }
        match key {
            Some("default.audio.sink") => self.set_sink(provider, node_name(value)),
            Some("default.audio.source") => self.set_source(provider, node_name(value)),
            Some(_) => {}
            None => self.remove_provider(provider),
        }
    }

    pub(crate) fn remove_provider(&mut self, provider: u32) {
        self.set_sink(provider, None);
        self.set_source(provider, None);
    }

    fn set_source(&mut self, provider: u32, source: Option<String>) {
        if assign(
            &mut self.source,
            &mut self.source_provider,
            provider,
            source,
        ) {
            self.source_revision = self.source_revision.wrapping_add(1);
        }
    }

    fn set_sink(&mut self, provider: u32, sink: Option<String>) {
        if assign(&mut self.sink, &mut self.sink_provider, provider, sink) {
            self.sink_revision = self.sink_revision.wrapping_add(1);
        }
    }
}

fn assign(
    slot: &mut Option<String>,
    owner: &mut Option<u32>,
    provider: u32,
    value: Option<String>,
) -> bool {
    if value.is_none() && *owner != Some(provider) {
        return false;
    }
    *owner = value.as_ref().map(|_| provider);
    let changed = *slot != value;
    *slot = value;
    changed
}

/// The node a `default.audio.*` value names (`{"name": "…"}`).
fn node_name(value: Option<&str>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(value?).ok()?;
    Some(value.get("name")?.as_str()?.to_owned())
}

/// Multiple channels may link the same source to the new recording stream.
/// A session manager can restore a different route for this process alone.
pub(crate) fn confirms_source(
    expected: u32,
    mut new_streams: impl Iterator<Item = u32>,
    links: &std::collections::HashMap<u32, (u32, u32)>,
) -> bool {
    let Some(stream) = new_streams.next() else {
        return false;
    };
    let mut inputs = links
        .values()
        .filter_map(|&(source, target)| (target == stream).then_some(source));
    new_streams.next().is_none()
        && inputs.next() == Some(expected)
        && inputs.all(|id| id == expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_new_stream_must_receive_only_the_expected_microphone() {
        let mut links =
            std::collections::HashMap::from([(1, (10, 30)), (2, (10, 30)), (3, (20, 40))]);
        let confirmed = |streams: &[u32]| confirms_source(10, streams.iter().copied(), &links);
        assert!(confirmed(&[30]));
        assert!(!confirmed(&[40])); // Restored route to another microphone.
        assert!(!confirmed(&[50])); // No link.
        assert!(!confirmed(&[]));
        assert!(!confirmed(&[30, 40]));
        links.insert(4, (20, 30));
        assert!(!confirms_source(10, [30].into_iter(), &links));
    }

    #[test]
    fn only_the_global_subject_names_or_clears_the_defaults() {
        let (sink, source) = (Some("default.audio.sink"), Some("default.audio.source"));
        let mut nodes = DefaultNodes::default();
        nodes.set(1, 0, sink, Some(r#"{"name":"speakers"}"#));
        nodes.set(1, 0, source, Some(r#"{"name":"usb-mic"}"#));
        // A stream's own entries, and a key that is not a default.
        nodes.set(1, 37, source, Some(r#"{"name":"other"}"#));
        nodes.set(1, 37, sink, None);
        nodes.set(1, 37, None, None);
        nodes.set(1, 0, Some("default.configured.audio.sink"), None);
        assert_eq!(nodes.source.as_deref(), Some("usb-mic"));
        assert_eq!(
            (nodes.sink.as_deref(), nodes.sink_revision),
            (Some("speakers"), 1)
        );
        // A transient switch during microphone startup invalidates the check.
        let before = nodes.source_revision;
        nodes.set(1, 0, source, Some(r#"{"name":"other"}"#));
        nodes.set(1, 0, source, Some(r#"{"name":"usb-mic"}"#));
        assert_eq!(nodes.source_revision, before + 2);
        // Values that name nothing, and a switch away and back.
        nodes.set(1, 0, source, Some("not json"));
        assert_eq!(nodes.source, None);
        nodes.set(1, 0, None, None);
        nodes.set(1, 0, sink, Some(r#"{"name":"speakers"}"#));
        assert_eq!(
            (nodes.sink.as_deref(), nodes.sink_revision),
            (Some("speakers"), 3)
        );
    }

    #[test]
    fn removing_a_metadata_provider_clears_its_defaults_even_after_another_registers() {
        let (sink, source) = (Some("default.audio.sink"), Some("default.audio.source"));
        let mut nodes = DefaultNodes::default();

        // Provider A publishes the defaults; provider B appears under the same
        // name with no sink. Removing A must still clear A's sink and bump revision.
        nodes.set(10, 0, sink, Some(r#"{"name":"speakers"}"#));
        nodes.set(10, 0, source, Some(r#"{"name":"usb-mic"}"#));
        nodes.set(20, 0, Some("default.configured.audio.sink"), None);
        nodes.remove_provider(10);
        assert_eq!(nodes.sink, None);
        assert_eq!(nodes.source, None);
        assert_eq!(nodes.sink_revision, 2);
        assert_eq!(nodes.source_revision, 2);

        // If B takes over the default sink before A leaves, removing A keeps B's sink.
        nodes.set(10, 0, sink, Some(r#"{"name":"speakers"}"#));
        nodes.set(20, 0, sink, Some(r#"{"name":"headphones"}"#));
        nodes.remove_provider(10);
        assert_eq!(nodes.sink.as_deref(), Some("headphones"));
        assert_eq!(nodes.sink_revision, 4);
    }
}
