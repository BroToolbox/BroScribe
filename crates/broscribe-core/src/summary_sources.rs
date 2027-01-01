//! Links between a generated item and the spoken turns cited by the provider.
//! The links verify which lines were cited, not whether the claim is true.
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::ops;
use crate::schema::{Action, Decision, FingerprintKey, Meeting, SegmentFingerprint};

/// Separate namespaces: identical decision and action text may give the same ID.
/// Never store another copy of a transcript or trust a position in the file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Citations {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub decisions: BTreeMap<String, Vec<SegmentFingerprint>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actions: BTreeMap<String, Vec<SegmentFingerprint>>,
}

impl Citations {
    pub fn is_empty(&self) -> bool {
        self.decisions.is_empty() && self.actions.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "segment_ids", rename_all = "snake_case")]
pub enum SourceState {
    Current(Vec<u32>),
    Stale,
    Unavailable,
}

/// Resolve once per meeting snapshot. Even when the summary's text revision
/// still matches, the track or exact time of a cited line might have changed.
pub struct SummarySources<'a> {
    citations: Option<&'a Citations>,
    stale: bool,
    segments: HashMap<FingerprintKey, Option<u32>>,
}

impl<'a> SummarySources<'a> {
    pub fn resolve(meeting: &'a Meeting) -> Self {
        let citations = meeting.enrichment.as_ref().map(|e| &e.sources);
        let stale = ops::enrichment_is_stale(meeting);
        let mut segments = HashMap::new();
        if !stale && citations.is_some_and(|c| !c.is_empty()) {
            let mut ids = HashSet::new();
            for s in &meeting.segments {
                if !ids.insert(s.id) {
                    // An ID-based jump would be ambiguous.
                    segments.clear();
                    break;
                }
                segments
                    .entry(ops::segment_fingerprint(s).key())
                    .and_modify(|v| *v = None)
                    .or_insert(Some(s.id));
            }
        }
        Self {
            citations,
            stale,
            segments,
        }
    }

    pub fn is_stale(&self) -> bool {
        self.stale
    }

    pub fn decision(&self, decision: &Decision) -> SourceState {
        self.lookup(self.citations.and_then(|c| c.decisions.get(&decision.id)))
    }

    pub fn action(&self, action: &Action) -> SourceState {
        if action.stale {
            return SourceState::Stale;
        }
        self.lookup(self.citations.and_then(|c| c.actions.get(&action.id)))
    }

    fn lookup(&self, sources: Option<&Vec<SegmentFingerprint>>) -> SourceState {
        let Some(sources) = sources.filter(|s| !s.is_empty()) else {
            return SourceState::Unavailable;
        };
        if self.stale {
            return SourceState::Stale;
        }
        // A reversal can require multiple turns. Never present a partial set.
        sources
            .iter()
            .map(|s| self.segments.get(&s.key()).copied().flatten())
            .collect::<Option<Vec<_>>>()
            .map_or(SourceState::Stale, SourceState::Current)
    }
}
