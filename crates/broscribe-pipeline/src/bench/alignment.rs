//! Recover the minimum-edit word pairs without an N×M traceback matrix.
//! Among equal edit costs prefer the closest times. Speaker IDs never
//! influence the alignment. Each call covers exactly one track.

#[derive(Clone, Debug)]
pub(super) struct Token {
    pub text: String,
    pub start: f64,
    pub end: f64,
}

impl Token {
    pub fn new(text: &str, start: f64, end: f64) -> Self {
        // Retain internal punctuation (can't, we'll, 3.5, U.S., compound
        // names) in this English series. Historical WER is unchanged.
        let text = text
            .trim_matches(|c: char| !c.is_alphanumeric())
            .replace('’', "'")
            .to_lowercase();
        Self { text, start, end }
    }

    fn distance(&self, other: &Self) -> (usize, u64) {
        let delta = (self.start - other.start).abs() + (self.end - other.end).abs();
        (
            usize::from(self.text != other.text),
            (delta * 1e6).round() as u64,
        )
    }
}

/// Equal-cost words with different speakers provide no basis for choosing
/// an author by input order. The start-time difference alone lower-bounds
/// the timing cost, so search only the possible ties in this sorted track.
/// The lexical traceback remains unchanged, including any omissions.
pub(super) fn tied(
    tokens: &[Token],
    selected: usize,
    opposite: &Token,
    different_author: impl Fn(usize) -> bool,
) -> bool {
    // Whisper converts starts and durations separately to f32. Allow for
    // rounding of both boundaries over a 30 s window here only, never in
    // the primary alignment. Include the same slack in the search radius.
    const TOLERANCE_US: u64 = 8;
    let (edits, micros) = tokens[selected].distance(opposite);
    let radius = (micros as f64 + TOLERANCE_US as f64 + 1.0) / 1e6;
    let lo = tokens.partition_point(|t| t.start < opposite.start - radius);
    let hi = tokens.partition_point(|t| t.start <= opposite.start + radius);
    (lo..hi).any(|k| {
        let t = &tokens[k];
        k != selected
            && different_author(k)
            && t.start < opposite.end
            && opposite.start < t.end
            && {
                let (other_edits, other_micros) = t.distance(opposite);
                edits == other_edits && micros.abs_diff(other_micros) <= TOLERANCE_US
            }
    })
}

type Cost = (usize, u64);
fn add(a: Cost, b: Cost) -> Cost {
    (a.0 + b.0, a.1.saturating_add(b.1))
}

/// Costs against every prefix, or suffix when walking backwards.
fn row(r: &[Token], h: &[Token], reverse: bool) -> Vec<Cost> {
    let mut scores: Vec<_> = (0..=h.len()).map(|i| (i, 0)).collect();
    for i in 0..r.len() {
        let a = &r[if reverse { r.len() - 1 - i } else { i }];
        let mut diag = scores[0];
        scores[0].0 += 1;
        for j in 0..h.len() {
            let b = &h[if reverse { h.len() - 1 - j } else { j }];
            let sub = add(diag, a.distance(b));
            diag = scores[j + 1];
            scores[j + 1] = sub.min(add(diag.min(scores[j]), (1, 0)));
        }
    }
    scores
}

/// Hirschberg divide and conquer. A missing target index is an omission.
/// Unpaired hypothesis tokens are insertions.
pub(super) fn pairs(r: &[Token], h: &[Token]) -> Vec<Option<usize>> {
    let mut out = vec![None; r.len()];
    align(r, h, 0, &mut out);
    out
}

fn align(r: &[Token], h: &[Token], offset: usize, out: &mut [Option<usize>]) {
    if r.is_empty() || h.is_empty() {
        return;
    }
    if r.len() == 1 {
        out[0] = h
            .iter()
            .enumerate()
            .min_by_key(|(_, w)| r[0].distance(w))
            .map(|(i, _)| offset + i);
        return;
    }
    let half = r.len() / 2;
    let split = {
        let left = row(&r[..half], h, false);
        let right = row(&r[half..], h, true);
        (0..=h.len())
            .min_by_key(|&j| add(left[j], right[h.len() - j]))
            .unwrap()
    };
    align(&r[..half], &h[..split], offset, &mut out[..half]);
    align(&r[half..], &h[split..], offset + split, &mut out[half..]);
}
