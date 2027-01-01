//! A summary can only cite turns visible to the call that produced it.
//! Notes, bookmarks, templates and instructions never issue turn numbers.
use super::{Chunk, EnrichmentReply, HashSet, Spanned};
use broscribe_core::{
    ops,
    schema::{Segment, SegmentFingerprint},
};

pub(super) type Turns<'a> = Vec<Vec<&'a Segment>>;

/// An invalid part of a citation makes the entire set unusable. Particularly
/// important for "agreed X" followed by "retracted X".
pub(super) fn cited_segments(turns: &Turns<'_>, ids: &[u32]) -> Option<Vec<SegmentFingerprint>> {
    if ids.is_empty() || ids.len() > 4 {
        return None;
    }
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let mut segments = Vec::new();
    for id in ids {
        let turn = turns.get(id.checked_sub(1)? as usize)?;
        segments.extend(turn.iter().map(|s| ops::segment_fingerprint(s)));
    }
    Some(segments)
}

pub(crate) trait Cited: Sized {
    fn check_chunk(&mut self, _chunk: &Chunk) {}
    fn check_merge(&mut self, _parts: &[Spanned<Self>]) {}
}

impl Cited for broscribe_models::llm::TemplateReply {}

impl Cited for EnrichmentReply {
    fn check_chunk(&mut self, chunk: &Chunk) {
        // The formatter folds all user whitespace and repeats the whole
        // prefix on split lines, so only it can introduce a line header.
        let allowed = chunk
            .text
            .lines()
            .filter_map(|line| {
                let (n, _) = line.strip_prefix('L')?.split_once(" [")?;
                n.parse::<u32>().ok()
            })
            .collect::<HashSet<_>>();
        for ids in self
            .decisions
            .iter_mut()
            .map(|d| &mut d.sources)
            .chain(self.actions.iter_mut().map(|a| &mut a.sources))
        {
            if !ids.iter().all(|i| allowed.contains(i)) {
                ids.clear();
            }
        }
    }

    fn check_merge(&mut self, parts: &[Spanned<Self>]) {
        let decisions: HashSet<_> = parts
            .iter()
            .flat_map(|p| &p.value.decisions)
            .flat_map(|d| &d.sources)
            .collect();
        let actions: HashSet<_> = parts
            .iter()
            .flat_map(|p| &p.value.actions)
            .flat_map(|a| &a.sources)
            .collect();
        for d in &mut self.decisions {
            if !d.sources.iter().all(|i| decisions.contains(i)) {
                d.sources.clear();
            }
        }
        for a in &mut self.actions {
            if !a.sources.iter().all(|i| actions.contains(i)) {
                a.sources.clear();
            }
        }
    }
}
