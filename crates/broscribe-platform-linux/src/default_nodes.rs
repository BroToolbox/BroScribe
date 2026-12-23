//! The default devices PipeWire's `default` metadata names.

/// Several metadata callbacks can run before a worker gets control again:
/// `sink_revision` remembers an output change even if the old output is
/// restored in the same batch.
#[derive(Clone, Default)]
pub(crate) struct DefaultNodes {
    pub sink: Option<String>,
    pub sink_revision: u64,
    pub source: Option<String>,
}

impl DefaultNodes {
    /// Applies one metadata property. The defaults belong to subject 0 (other
    /// subjects are single streams or devices), where no key clears them all.
    pub(crate) fn set(&mut self, subject: u32, key: Option<&str>, value: Option<&str>) {
        if subject != 0 {
            return;
        }
        match key {
            Some("default.audio.sink") => self.set_sink(node_name(value)),
            Some("default.audio.source") => self.source = node_name(value),
            Some(_) => {}
            None => self.clear(),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.set_sink(None);
        self.source = None;
    }

    fn set_sink(&mut self, sink: Option<String>) {
        if self.sink != sink {
            self.sink = sink;
            self.sink_revision = self.sink_revision.wrapping_add(1);
        }
    }
}

/// The node a `default.audio.*` value names (`{"name": "…"}`).
fn node_name(value: Option<&str>) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(value?).ok()?;
    Some(value.get("name")?.as_str()?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_global_subject_names_or_clears_the_defaults() {
        let (sink, source) = (Some("default.audio.sink"), Some("default.audio.source"));
        let mut nodes = DefaultNodes::default();
        nodes.set(0, sink, Some(r#"{"name":"speakers"}"#));
        nodes.set(0, source, Some(r#"{"name":"usb-mic"}"#));
        // A stream's own entries, and a key that is not a default.
        nodes.set(37, source, Some(r#"{"name":"other"}"#));
        nodes.set(37, sink, None);
        nodes.set(37, None, None);
        nodes.set(0, Some("default.configured.audio.sink"), None);
        assert_eq!(nodes.source.as_deref(), Some("usb-mic"));
        assert_eq!(
            (nodes.sink.as_deref(), nodes.sink_revision),
            (Some("speakers"), 1)
        );
        // Values that name nothing, and a switch away and back.
        nodes.set(0, source, Some("not json"));
        assert_eq!(nodes.source, None);
        nodes.set(0, None, None);
        nodes.set(0, sink, Some(r#"{"name":"speakers"}"#));
        assert_eq!(
            (nodes.sink.as_deref(), nodes.sink_revision),
            (Some("speakers"), 3)
        );
    }
}
