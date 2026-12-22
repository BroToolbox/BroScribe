//! Caption revision tracking, independent of the AX transport; name
//! normalisation lives in [`broscribe_core::names`].
use crate::CaptionEvent;
pub use broscribe_core::names::{folded_name, normalize_name};
use broscribe_core::schema::{sha256_bytes, sha256_hex};
use std::collections::{HashMap, HashSet};

enum CaptionEntry {
    Visible {
        event: CaptionEvent,
        /// Pre-folded speaker name so id-less matching never recomputes Unicode
        /// NFKC folding O(V^2) times per poll.
        folded_speaker: String,
    },
    /// Compact fixed-size record after an `app:` caption scrolls off screen:
    /// frees plaintext immediately while preserving monotonic revisions,
    /// original `start_s`, and exact reattachment deduplication.
    Offscreen {
        start_s: f64,
        revision: u64,
        content_digest: [u8; 32],
    },
}

fn caption_content_digest(speaker_name: &str, is_self: bool, text: &str) -> [u8; 32] {
    let mut buf = Vec::with_capacity(8 + speaker_name.len() + 1 + 8 + text.len());
    buf.extend_from_slice(&(speaker_name.len() as u64).to_le_bytes());
    buf.extend_from_slice(speaker_name.as_bytes());
    buf.push(u8::from(is_self));
    buf.extend_from_slice(&(text.len() as u64).to_le_bytes());
    buf.extend_from_slice(text.as_bytes());
    sha256_bytes(&buf)
}

fn rolling_revision(old: &str, new: &str) -> bool {
    if new.starts_with(old) || old.starts_with(new) {
        return true;
    }
    let old: Vec<_> = old.split_whitespace().collect();
    let new: Vec<_> = new.split_whitespace().collect();
    (2..=old.len().min(new.len())).any(|n| old[old.len() - n..] == new[..n])
}

#[derive(Clone, Debug)]
pub struct RawCaption {
    pub id: Option<String>,
    pub speaker_name: String,
    pub text: String,
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Caption revision state for one observation epoch (one reader start, until
/// pause, stop or reader restart). Revisions are monotonic per caption for the
/// tracker's whole life: an id that scrolls away and comes back continues its
/// chain. Emitted ids are namespaced by a fresh epoch, so a later tracker in
/// the same recording (resume, accessory restart) never reuses an id whose
/// revision counter it cannot know; alignment then treats both epochs' views
/// of one utterance as votes on the same ASR span, newest observation first.
pub struct CaptionTracker {
    /// Last emitted state per internal key; `seen:` sequence keys are pruned
    /// once scrolled off screen, while off-screen `app:` keys compact
    /// immediately to fixed-size metadata so plaintext is freed without
    /// breaking monotonic revisions on reattachment.
    latest: HashMap<String, CaptionEntry>,
    visible: Vec<String>,
    sequence: u64,
    epoch: String,
}

impl Default for CaptionTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl CaptionTracker {
    pub fn new() -> Self {
        Self::with_epoch(new_epoch())
    }

    fn with_epoch(epoch: String) -> Self {
        Self {
            latest: HashMap::new(),
            visible: Vec::new(),
            sequence: 0,
            epoch,
        }
    }

    /// One visible caption snapshot. No app id: reuse a visible utterance only
    /// for an exact or rolling-prefix update; first-seen time and a sequence
    /// disambiguate repeated identical utterances in later snapshots.
    /// `folded_self_labels` are already [`folded_name`]s (the engine folds
    /// them once per alias change, not per line).
    pub fn update(
        &mut self,
        raw: Vec<RawCaption>,
        observed_s: f64,
        folded_self_labels: &[String],
    ) -> Vec<CaptionEvent> {
        let mut visible: Vec<String> = Vec::with_capacity(raw.len());
        let mut visible_set: HashSet<String> = HashSet::with_capacity(raw.len());
        let mut changed = Vec::new();
        for line in raw {
            let text = collapse_whitespace(&line.text);
            let name = normalize_name(&line.speaker_name);
            if text.is_empty() || name.is_empty() {
                continue;
            }
            let folded = folded_name(&name);
            // A duplicated app id within one snapshot cannot name two lines;
            // the repeat is tracked by content like an id-less line.
            let app_key = line
                .id
                .filter(|id| !id.is_empty())
                .map(|id| format!("app:{id}"))
                .filter(|key| !visible_set.contains(key));
            let key = app_key.unwrap_or_else(|| {
                let existing = self.visible.iter().find(|key| {
                    if visible_set.contains(*key) {
                        return false;
                    }
                    matches!(
                        self.latest.get(*key),
                        Some(CaptionEntry::Visible { event, folded_speaker })
                            if folded_speaker == &folded
                                && (event.text == text || rolling_revision(&event.text, &text))
                    )
                });
                existing.cloned().unwrap_or_else(|| {
                    self.sequence += 1;
                    format!("seen:{folded}:{}:{}", observed_s.floor(), self.sequence)
                })
            });
            visible_set.insert(key.clone());
            visible.push(key.clone());
            let is_self = folded_self_labels.contains(&folded);
            let (caption_id, revision, start_s) = match self.latest.get(&key) {
                Some(CaptionEntry::Visible { event: old, .. }) => {
                    if old.text == text && old.speaker_name == name && old.is_self == is_self {
                        continue;
                    }
                    (old.caption_id.clone(), old.revision + 1, old.start_s)
                }
                Some(CaptionEntry::Offscreen {
                    start_s,
                    revision,
                    content_digest,
                }) => {
                    let caption_id = sha256_hex(format!("{}:{key}", self.epoch).as_bytes());
                    if caption_content_digest(&name, is_self, &text) == *content_digest {
                        self.latest.insert(
                            key,
                            CaptionEntry::Visible {
                                event: CaptionEvent {
                                    caption_id,
                                    revision: *revision,
                                    speaker_name: name,
                                    is_self,
                                    text,
                                    observed_s,
                                    start_s: *start_s,
                                    end_s: observed_s,
                                },
                                folded_speaker: folded,
                            },
                        );
                        continue;
                    }
                    (caption_id, *revision + 1, *start_s)
                }
                None => (
                    sha256_hex(format!("{}:{key}", self.epoch).as_bytes()),
                    1,
                    (observed_s - 2.0).max(0.0),
                ),
            };
            let event = CaptionEvent {
                caption_id,
                revision,
                speaker_name: name,
                is_self,
                text,
                observed_s,
                start_s,
                end_s: observed_s,
            };
            self.latest.insert(
                key,
                CaptionEntry::Visible {
                    event: event.clone(),
                    folded_speaker: folded,
                },
            );
            changed.push(event);
        }
        // Evict scrolled-off `seen:` keys immediately, and compact scrolled-off
        // `app:` keys to fixed-size metadata so caption plaintext is freed right away.
        for prev in &self.visible {
            if visible_set.contains(prev) {
                continue;
            }
            if prev.starts_with("seen:") {
                self.latest.remove(prev);
            } else if let Some(entry) = self.latest.get_mut(prev)
                && let CaptionEntry::Visible { event, .. } = entry
            {
                *entry = CaptionEntry::Offscreen {
                    start_s: event.start_s,
                    revision: event.revision,
                    content_digest: caption_content_digest(
                        &event.speaker_name,
                        event.is_self,
                        &event.text,
                    ),
                };
            }
        }
        self.visible = visible;
        changed
    }
}

/// Unique per tracker within this process and, through the process id and
/// clock, across app or accessory restarts within one recording.
fn new_epoch() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!(
        "{}:{nanos}:{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn raw(id: Option<&str>, name: &str, text: &str) -> RawCaption {
        RawCaption {
            id: id.map(str::to_owned),
            speaker_name: name.into(),
            text: text.into(),
        }
    }
    #[test]
    fn repeated_and_rolling_snapshots_are_one_revision_chain() {
        let mut t = CaptionTracker::default();
        let first = t.update(
            vec![raw(None, "Você", "hello world")],
            3.0,
            &[folded_name("Você")],
        );
        assert!(first[0].is_self);
        assert!(
            t.update(vec![raw(None, "Você", "hello world")], 4.0, &[])
                .len()
                == 1
        );
        let next = t.update(vec![raw(None, "Você", "hello world again")], 5.0, &[]);
        assert_eq!(first[0].caption_id, next[0].caption_id);
        assert_eq!(next[0].start_s, first[0].start_s);
        assert!(
            t.update(vec![raw(None, "Você", "hello world again")], 6.0, &[])
                .is_empty()
        );
        let rolled = t.update(vec![raw(None, "Você", "world again tomorrow")], 7.0, &[]);
        assert_eq!(rolled[0].caption_id, first[0].caption_id);
    }
    #[test]
    fn identical_words_without_ids_stay_with_their_speakers() {
        let mut tracker = CaptionTracker::default();
        let a = || raw(None, "Daria", "alpha beta gamma delta");
        let b = || raw(None, "Niko", "alpha beta gamma delta");
        let first = tracker.update(vec![a()], 3.0, &[]);
        let second = tracker.update(vec![a(), b()], 6.0, &[]);
        assert_ne!(first[0].caption_id, second[0].caption_id);
        assert!(tracker.update(vec![b()], 7.0, &[]).is_empty());
        let next = tracker.update(vec![a()], 8.0, &[]);
        assert_eq!(next[0].start_s, 6.);
        assert_eq!(next[0].revision, 1);
    }

    #[test]
    fn speaker_revision_replaces_same_app_caption() {
        let mut t = CaptionTracker::default();
        t.update(vec![raw(Some("line"), "Daria", "hello world")], 3.0, &[]);
        let revised = t.update(vec![raw(Some("line"), "Niko", "hello world")], 4.0, &[]);
        assert_eq!(revised[0].revision, 2);
        assert_eq!(revised[0].speaker_name, "Niko");
    }

    fn named(events: &[CaptionEvent]) -> Vec<String> {
        use crate::alignment::{AsrSpan, CaptionAligner, Setup, Track};
        let mut aligner = CaptionAligner::default();
        for event in events {
            aligner.ingest(event.clone());
        }
        let span = AsrSpan {
            id: "system:1".into(),
            speaker_id: broscribe_core::SpeakerId::new(1).unwrap(),
            track: Track::System,
            start_s: 0.0,
            end_s: 5.0,
            text: "alpha beta gamma delta".into(),
        };
        aligner
            .names(&[span], Setup::Headphones)
            .into_iter()
            .map(|n| n.name)
            .collect()
    }

    #[test]
    fn caption_that_disappears_and_returns_continues_its_revision_chain() {
        let mut t = CaptionTracker::default();
        let mut events = t.update(
            vec![raw(Some("line"), "Daria", "alpha beta gamma delta")],
            3.0,
            &[],
        );
        assert!(t.update(Vec::new(), 4.0, &[]).is_empty());
        // Scrolled back into view unchanged: nothing new to report.
        assert!(
            t.update(
                vec![raw(Some("line"), "Daria", "alpha beta gamma delta")],
                5.0,
                &[]
            )
            .is_empty()
        );
        let returned = t.update(
            vec![raw(Some("line"), "Niko", "alpha beta gamma delta")],
            6.0,
            &[],
        );
        assert_eq!(returned[0].caption_id, events[0].caption_id);
        assert_eq!(returned[0].revision, 2);
        assert_eq!(returned[0].start_s, events[0].start_s);
        events.extend(returned);
        assert_eq!(named(&events), ["Niko"]);
    }

    #[test]
    fn resumed_reader_never_reuses_an_earlier_epochs_caption_ids() {
        // Before pause.
        let mut before = CaptionTracker::default();
        let mut events = before.update(
            vec![
                raw(Some("line"), "Daria", "alpha beta gamma delta"),
                raw(None, "Daria", "zeta eta theta iota"),
            ],
            3.2,
            &[],
        );
        drop(before);
        // After resume the timeline continues from the pause point and the
        // app reuses its id; a fresh tracker starts every chain at 1.
        let mut after = CaptionTracker::default();
        let resumed = after.update(
            vec![
                raw(Some("line"), "Niko", "alpha beta gamma delta"),
                raw(None, "Daria", "kappa lambda mu nu"),
            ],
            3.7,
            &[],
        );
        for (old, new) in events.iter().zip(&resumed) {
            assert_ne!(old.caption_id, new.caption_id);
            assert_eq!(new.revision, 1);
        }
        events.extend(resumed);
        // The newer observation of the same utterance wins its ASR span.
        assert_eq!(named(&events), ["Niko"]);
    }

    #[test]
    fn offscreen_app_caption_compacts_immediately_and_preserves_monotonic_revision() {
        let mut t = CaptionTracker::default();
        let mut events = t.update(
            vec![raw(Some("target"), "Daria", "alpha beta gamma delta")],
            3.0,
            &[],
        );
        assert_eq!(events.len(), 1);
        let original_id = events[0].caption_id.clone();
        let original_start = events[0].start_s;

        // Scrolling off screen immediately compacts plaintext to `Offscreen`.
        assert!(t.update(Vec::new(), 5.0, &[]).is_empty());
        assert!(matches!(
            t.latest.get("app:target"),
            Some(CaptionEntry::Offscreen { revision: 1, .. })
        ));

        // Unchanged reattachment restores `Visible` without emitting a duplicate.
        assert!(
            t.update(
                vec![raw(Some("target"), "Daria", "alpha beta gamma delta")],
                6.0,
                &[],
            )
            .is_empty()
        );
        assert!(matches!(
            t.latest.get("app:target"),
            Some(CaptionEntry::Visible { .. })
        ));

        // Compact again, then reattach with a corrected speaker.
        assert!(t.update(Vec::new(), 7.0, &[]).is_empty());
        let corrected = t.update(
            vec![raw(Some("target"), "Niko", "alpha beta gamma delta")],
            8.0,
            &[],
        );
        assert_eq!(corrected.len(), 1);
        assert_eq!(corrected[0].caption_id, original_id);
        assert_eq!(corrected[0].revision, 2);
        assert_eq!(corrected[0].start_s, original_start);
        assert_eq!(corrected[0].speaker_name, "Niko");
        events.extend(corrected);
        assert_eq!(named(&events), ["Niko"]);
    }
}
