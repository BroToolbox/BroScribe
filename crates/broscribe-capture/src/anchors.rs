//! Live-clock placement of closed journal chunks (plan D): where each
//! durable chunk lies in recording time at the live preview's 16 kHz, and
//! the journal position (chunk, frame) of a live sample.
//!
//! The rule is the live ASR feed's own: the capture preview sends each
//! closed chunk as one frame starting at `round(recording_s(host start) ·
//! 16 kHz)` ([`live_start_sample`]) holding the chunk resampled whole
//! ([`live_len`] samples). The live-speakers worker reads and places chunks
//! the same way and the daemon anchors decisions with the same placements,
//! so an ASR word time, a diarized span and a decision's journal anchor all
//! name the same journal frame (up to one sample of rounding). The final
//! timeline then maps those journal frames itself (skew included).

use broscribe_core::live_identity::{JournalPoint, LIVE_SAMPLE_RATE};

use crate::journal::{SessionManifest, Track};

/// Where one closed chunk lies on the live clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub seq: u64,
    pub segment: u32,
    /// Live sample of the chunk's first frame.
    pub start: u64,
    /// Live samples it spans.
    pub len: u64,
    /// Frames in the chunk file (device rate).
    pub frames: u64,
    pub rate: u32,
}

impl Placement {
    pub fn end(&self) -> u64 {
        self.start + self.len
    }
}

/// The live sample a preview frame starting at recording time
/// `recording_s` starts at.
pub fn live_start_sample(recording_s: f64) -> u64 {
    (recording_s * f64::from(LIVE_SAMPLE_RATE)).round() as u64
}

/// Live samples `frames` at `rate` resample to (the whole-buffer
/// resampler's output length).
pub fn live_len(frames: u64, rate: u32) -> u64 {
    let step = f64::from(rate.max(1)) / f64::from(LIVE_SAMPLE_RATE);
    (frames as f64 / step).round() as u64
}

/// The closed chunks of `track`, in journal order: a chunk is durable only
/// once it has a frame count, and every later chunk of the track is still
/// open, so the list stops at the first open one.
pub fn placements(manifest: &SessionManifest, track: Track) -> Vec<Placement> {
    let journal = manifest.track(track);
    let time_map = manifest.time_map();
    let mut out: Vec<Placement> = Vec::with_capacity(journal.chunks.len());
    for chunk in &journal.chunks {
        let Some(frames) = chunk.frames else {
            break;
        };
        let Some(rate) = journal
            .segments
            .get(chunk.segment as usize)
            .filter(|s| s.index == chunk.segment)
            .or_else(|| journal.segments.iter().find(|s| s.index == chunk.segment))
            .map(|s| s.sample_rate)
            .filter(|r| *r > 0)
        else {
            continue;
        };
        out.push(Placement {
            seq: chunk.seq,
            segment: chunk.segment,
            start: live_start_sample(time_map.recording_s(chunk.host_start_ns)),
            len: live_len(frames, rate),
            frames,
            rate,
        });
    }
    out
}

/// Indexed placements with prefix-max end times for exact `O(log N)`
/// [`Self::journal_point`] queries even across arbitrarily long gaps or
/// nested/overlapping intervals.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlacementIndex {
    placements: Vec<Placement>,
    prefix_max_end: Vec<u64>,
}

impl PlacementIndex {
    pub fn from_placements(placements: Vec<Placement>) -> Self {
        let mut prefix_max_end = Vec::with_capacity(placements.len());
        let mut max_end = 0u64;
        for p in &placements {
            max_end = max_end.max(p.end());
            prefix_max_end.push(max_end);
        }
        Self {
            placements,
            prefix_max_end,
        }
    }

    pub fn placements(&self) -> &[Placement] {
        &self.placements
    }

    pub fn push(&mut self, p: Placement) {
        let max_end = self
            .prefix_max_end
            .last()
            .copied()
            .unwrap_or(0)
            .max(p.end());
        self.placements.push(p);
        self.prefix_max_end.push(max_end);
    }

    /// Exact equivalent of [`journal_point`]: `O(log N + k)` via prefix-max-end
    /// pruning for typical non-overlapping or bounded-overlap chunk placements
    /// (`O(N)` worst case if one long interval spans many expired shorter ones).
    pub fn journal_point(&self, sample: u64) -> Option<JournalPoint> {
        let hi = self.placements.partition_point(|p| p.start <= sample);
        let mut end_match: Option<&Placement> = None;
        let mut found: Option<&Placement> = None;
        for i in (0..hi).rev() {
            if self.prefix_max_end[i] < sample {
                break;
            }
            let p = &self.placements[i];
            if p.start <= sample && sample < p.end() {
                found = Some(p);
                break;
            }
            if end_match.is_none() && p.end() == sample {
                end_match = Some(p);
            }
        }
        point_from_placement(found.or(end_match)?, sample)
    }
}

#[inline]
fn point_from_placement(p: &Placement, sample: u64) -> Option<JournalPoint> {
    let step = f64::from(p.rate) / f64::from(LIVE_SAMPLE_RATE);
    let frame = ((sample - p.start) as f64 * step).round() as u64;
    Some(JournalPoint {
        seq: p.seq,
        frame: frame.min(p.frames),
    })
}

/// The journal position of live sample `sample`: the latest placement that
/// holds it (host-time jitter can make neighbours overlap by a sample), or
/// whose end it is.
pub fn journal_point(placements: &[Placement], sample: u64) -> Option<JournalPoint> {
    // Placements from [`placements`] are ordered by monotonic recording start
    // time, so only entries with `start <= sample` can contain or end at
    // `sample`.
    let hi = placements.partition_point(|p| p.start <= sample);
    let mut end_match: Option<&Placement> = None;
    let mut found: Option<&Placement> = None;
    let mut prev_start = u64::MAX;
    for p in placements[..hi].iter().rev() {
        debug_assert!(p.start <= prev_start);
        prev_start = p.start;
        if p.start <= sample && sample < p.end() {
            found = Some(p);
            break;
        }
        if end_match.is_none() && p.end() == sample {
            end_match = Some(p);
        }
    }
    point_from_placement(found.or(end_match)?, sample)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{JournalWriter, SessionMeta, Track};

    #[test]
    fn record_live_placements_follow_closed_chunks_only() {
        let tmp = tempfile::tempdir().unwrap();
        let mut journal =
            JournalWriter::create(tmp.path(), "anchors", SessionMeta::default(), 1.0, 1).unwrap();
        journal
            .begin_segment(Track::System, 0, None, 48_000, 0)
            .unwrap();
        // 2.5 s at 48 kHz: two closed 1 s chunks and an open one.
        let block = vec![0.1f32; 48_000];
        journal.append(Track::System, 0, &block).unwrap();
        journal
            .append(Track::System, 1_000_000_000, &block)
            .unwrap();
        journal
            .append(Track::System, 2_000_000_000, &block[..24_000])
            .unwrap();
        let manifest = crate::journal::load_manifest(journal.dir()).unwrap();
        let placed = placements(&manifest, Track::System);
        assert!(placed.iter().all(|p| p.rate == 48_000));
        let closed = manifest
            .system
            .chunks
            .iter()
            .filter(|c| c.frames.is_some())
            .count();
        assert_eq!(placed.len(), closed);
        assert_eq!(placed[0].start, 0);
        assert_eq!(placed[0].len, 16_000);
        let point = journal_point(&placed, 20_000).unwrap();
        assert_eq!(
            point,
            JournalPoint {
                seq: placed[1].seq,
                frame: 12_000
            }
        );
        assert!(placements(&manifest, Track::Mic).is_empty());
    }

    #[test]
    fn placement_index_matches_linear_scan_on_gaps_and_nested_intervals() {
        let list = vec![
            Placement {
                seq: 0,
                segment: 0,
                start: 0,
                len: 1_000,
                frames: 3_000,
                rate: 48_000,
            },
            // Pathological nested interval inside seq 0.
            Placement {
                seq: 1,
                segment: 0,
                start: 100,
                len: 50,
                frames: 150,
                rate: 48_000,
            },
            // Regular chunk after a gap [1000..2000).
            Placement {
                seq: 2,
                segment: 0,
                start: 2_000,
                len: 500,
                frames: 1_500,
                rate: 48_000,
            },
        ];
        let index = PlacementIndex::from_placements(list.clone());
        for sample in [
            0, 99, 100, 149, 150, 500, 999, 1_000, 1_500, 2_000, 2_500, 3_000,
        ] {
            assert_eq!(
                index.journal_point(sample),
                journal_point(&list, sample),
                "sample={sample}"
            );
        }
    }
}
