//! An opt-in local index over saved selections. Kept apart from transcript
//! search, including its database, embeddings, snippets and pagination.

use super::{Excerpt, authorized_recording, checked_profile, read_document, with_selected_text};
use crate::cleanup::{self, VISUAL_CONTEXT};
use crate::ledger::Mark;
use crate::names::fold_search_text;
use crate::{Error, MeetingId, Result, WriteTx, lifecycle, schema};
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::hash::BuildHasher;
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::Arc;

/// Build for an explicitly requested screen search and drop when it ends.
/// Rebuild to include new or changed selections. Old postings can only point
/// to the exact version originally indexed.
pub struct ScreenIndex {
    sources: Vec<Arc<Source>>,
    postings: HashMap<u64, Vec<usize>>,
}

struct Source {
    library: Arc<Path>,
    meeting: MeetingId,
    mark: Mark,
    started_at: DateTime<FixedOffset>,
    expires_at: DateTime<FixedOffset>,
}

/// A location, never a cached preview. Resolve again before displaying,
/// navigating or using a delayed result. Drop on denial or error.
#[derive(Clone)]
pub struct ScreenHit {
    source: Arc<Source>,
    id: NonZeroU64,
}

/// Local link for a note or task draft. It carries neither a transcript
/// position nor a copy of the excerpt. A link alone never authorizes a read.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScreenReference {
    pub(super) meeting_id: MeetingId,
    excerpt_id: NonZeroU64,
    stamp: String,
}

impl ScreenReference {
    fn new(root: &Path, meeting: &MeetingId, id: NonZeroU64, mark: &Mark) -> Result<Self> {
        // Bind the chosen cue to the full selection (including profile,
        // capture, revision and expiry) without exporting a filesystem path.
        let stamp = schema::sha256_json(&(
            "screen-reference-v1",
            root.as_os_str().as_encoded_bytes(),
            meeting,
            id,
            mark,
        ))
        .map_err(|_| Error::Internal("Could not identify the screen excerpt.".into()))?;
        Ok(Self {
            meeting_id: meeting.clone(),
            excerpt_id: id,
            stamp,
        })
    }

    /// Resolve again for every preview, confirmation or jump. Even a valid
    /// replacement selection may reuse the same excerpt ID and revision.
    pub fn with_excerpt<T>(
        &self,
        tx: &WriteTx<'_>,
        read: impl FnOnce(&MeetingId, &Excerpt, DateTime<FixedOffset>) -> T,
    ) -> Result<Option<T>> {
        Ok(self
            .resolve(tx)?
            .map(|(_, cue, end)| read(&self.meeting_id, &cue, end)))
    }

    pub(super) fn resolve(
        &self,
        tx: &WriteTx<'_>,
    ) -> Result<Option<(super::Recording, Excerpt, DateTime<FixedOffset>)>> {
        let id = &self.meeting_id;
        let Some(recording) = missing_is_stale(authorized_recording(tx, id))? else {
            return Ok(None);
        };
        let Some((doc, mark)) = read_document(tx, id, &recording, None)? else {
            return Ok(None);
        };
        if Self::new(tx.root(), id, self.excerpt_id, &mark)? != *self {
            return Ok(None);
        }
        Ok(doc
            .excerpts
            .into_iter()
            .find(|cue| cue.id == self.excerpt_id)
            .filter(|_| doc.expires_at > schema::now())
            .map(|cue| (recording, cue, doc.expires_at)))
    }
}

impl ScreenHit {
    pub fn reference(&self) -> Result<ScreenReference> {
        let source = &self.source;
        ScreenReference::new(&source.library, &source.meeting, self.id, &source.mark)
    }

    /// Borrow the current excerpt and its original recording position even
    /// after audio removal. The deadline bounds any on-screen preview.
    pub fn with_excerpt<T>(
        &self,
        tx: &WriteTx<'_>,
        use_excerpt: impl FnOnce(&MeetingId, &Excerpt, DateTime<FixedOffset>) -> T,
    ) -> Result<Option<T>> {
        let source = &self.source;
        if tx.root() != source.library.as_ref() {
            return Ok(None);
        }
        missing_is_stale(with_selected_text(
            tx,
            &source.meeting,
            &source.mark,
            |cues, end| {
                cues.iter()
                    .find(|cue| cue.id == self.id)
                    .map(|cue| use_excerpt(&source.meeting, cue, end))
            },
        ))
        .map(Option::flatten)
    }
}

impl ScreenIndex {
    /// Only completed meetings with verified files can contribute postings.
    /// Discover candidates by filename so an ordinary meeting costs no JSON read.
    pub fn rebuild(tx: &WriteTx<'_>) -> Result<Self> {
        let mut index = Self {
            sources: Vec::new(),
            postings: HashMap::new(),
        };
        if checked_profile(tx.library())?.is_none() {
            return Ok(index);
        }
        let library: Arc<Path> = tx.root().into();
        let mut candidates = BTreeSet::new();
        for dir in tx.library().list_meeting_folders()? {
            if let Some(id) = lifecycle::meeting_id_of_folder(&dir)
                && cleanup::regular_file(&dir.join(VISUAL_CONTEXT))?
            {
                candidates.insert(id);
            }
        }
        for meeting in candidates {
            let Some(recording) = missing_is_stale(authorized_recording(tx, &meeting))? else {
                continue;
            };
            let Some((doc, mark)) = read_document(tx, &meeting, &recording, None)? else {
                continue;
            };
            let slot = index.sources.len();
            index.sources.push(Arc::new(Source {
                library: library.clone(),
                meeting,
                mark,
                started_at: doc.started_at,
                expires_at: doc.expires_at,
            }));
            // One posting per word per file. Use the map's per-index seed so
            // we don't keep readable tokens. A collision only adds a candidate.
            for cue in doc.excerpts {
                for word in words(&fold_search_text(&cue.text)) {
                    let key = index.postings.hasher().hash_one(word);
                    let list = index.postings.entry(key).or_default();
                    if list.last() != Some(&slot) {
                        list.push(slot);
                    }
                }
            }
        }
        Ok(index)
    }

    /// Literal phrase, insensitive to case, accents and runs of whitespace.
    /// Keep punctuation in codes and require whole alphanumeric words. Start
    /// with the rarest word, then verify the phrase against live excerpts.
    /// Newest meeting first, then recording time and excerpt ID.
    pub fn search(&self, tx: &WriteTx<'_>, query: &str, limit: usize) -> Result<Vec<ScreenHit>> {
        let query = phrase(query);
        let candidates = words(&query)
            .map(|word| {
                let key = self.postings.hasher().hash_one(word);
                self.postings
                    .get(&key)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
            })
            .min_by_key(|list| list.len())
            .unwrap_or_default();
        let mut sources: Vec<_> = candidates.iter().map(|&slot| &self.sources[slot]).collect();
        sources.sort_by_key(|source| std::cmp::Reverse(source.started_at));
        let mut hits = Vec::new();
        for source in sources {
            if hits.len() == limit {
                break;
            }
            if tx.root() != source.library.as_ref() || source.expires_at <= schema::now() {
                continue;
            }
            missing_is_stale(with_selected_text(
                tx,
                &source.meeting,
                &source.mark,
                |cues, _| {
                    let mut matching: Vec<_> = cues
                        .iter()
                        .filter(|cue| matches_phrase(&phrase(&cue.text), &query))
                        .collect();
                    matching.sort_unstable_by_key(|cue| (cue.first_ms, cue.id));
                    for cue in matching.into_iter().take(limit - hits.len()) {
                        hits.push(ScreenHit {
                            source: source.clone(),
                            id: cue.id,
                        });
                    }
                },
            ))?;
        }
        let now = schema::now();
        hits.retain(|hit| hit.source.expires_at > now);
        Ok(hits)
    }
}

// A deleted meeting is expected in a stale index. Keep actual read failures
// distinguishable from a successful search with no results.
fn missing_is_stale<T>(result: Result<Option<T>>) -> Result<Option<T>> {
    match result {
        Err(Error::NotFound(_)) => Ok(None),
        other => other,
    }
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
}

fn phrase(text: &str) -> String {
    fold_search_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn matches_phrase(text: &str, query: &str) -> bool {
    text.char_indices().any(|(i, _)| {
        let Some(rest) = text[i..].strip_prefix(query) else {
            return false;
        };
        !(query.starts_with(char::is_alphanumeric) && text[..i].ends_with(char::is_alphanumeric)
            || query.ends_with(char::is_alphanumeric) && rest.starts_with(char::is_alphanumeric))
    })
}
