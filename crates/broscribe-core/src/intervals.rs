//! One index of time intervals, for many range questions over one list.

use crate::schema::Segment;

/// Intervals `(start, end, value)` by start (equal starts keep their order)
/// with the latest end so far, so the ones at a range are found by binary
/// search instead of a scan per question.
pub struct IntervalIndex<T> {
    items: Vec<(f64, f64, T)>,
    latest_end: Vec<f64>,
}

impl<T> IntervalIndex<T> {
    pub fn new(mut items: Vec<(f64, f64, T)>) -> Self {
        // A start that is not a number goes last, whatever its sign: before the
        // others it would break the binary search.
        items.sort_by(|a, b| {
            let nan_last = a.0.is_nan().cmp(&b.0.is_nan());
            nan_last.then_with(|| a.0.total_cmp(&b.0))
        });
        let mut latest = f64::NEG_INFINITY;
        let latest_end = items
            .iter()
            .map(|(_, end, _)| {
                latest = latest.max(*end);
                latest
            })
            .collect();
        Self { items, latest_end }
    }

    /// Items that overlap or only touch the range: `start <= to` and
    /// `end >= from`, by start.
    pub fn touching(&self, from: f64, to: f64) -> impl Iterator<Item = &(f64, f64, T)> + Clone {
        let hi = self.items.partition_point(|(start, _, _)| *start <= to);
        let lo = self.latest_end[..hi].partition_point(|&end| end < from);
        self.items[lo..hi]
            .iter()
            .filter(move |(_, end, _)| *end >= from)
    }
}

impl IntervalIndex<usize> {
    /// The positions of `segments`, every track together. A time that is not
    /// a number leaves its side open, so a damaged segment is offered to the
    /// caller's own test and never hides the others.
    pub(crate) fn of_segments(segments: &[Segment]) -> Self {
        let or = |time: f64, open: f64| if time.is_nan() { open } else { time };
        let item = |(i, s): (usize, &Segment)| {
            (or(s.start, f64::NEG_INFINITY), or(s.end, f64::INFINITY), i)
        };
        Self::new(segments.iter().enumerate().map(item).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_that_are_not_a_number_hide_no_interval() {
        let damaged = (-f64::NAN, 1.0, 0);
        let index = IntervalIndex::new(vec![damaged, damaged, (2.0, 4.0, 2)]);
        let found: Vec<i32> = index.touching(2.0, 4.0).map(|item| item.2).collect();
        assert_eq!(found, [2]);
    }

    #[test]
    fn touching_finds_what_a_scan_finds_among_damaged_times() {
        // Whole numbers, so ends often touch; lengths -1 and 0, a long segment
        // that spans later ones, and some times that are not a number.
        let mut seed = 7u64;
        let mut below = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            ((seed >> 33) % n) as f64
        };
        let mut times = vec![(3.0, 90.0)];
        times.extend((1..80).map(|i| {
            let start = below(100);
            let end = start + below(6) - 1.0;
            match i % 20 {
                0 => (f64::NAN, end),
                5 => (-f64::NAN, end),
                10 => (start, f64::NAN),
                15 => (start, -f64::NAN),
                _ => (start, end),
            }
        }));
        let segments: Vec<Segment> = (0..)
            .zip(&times)
            .map(|(id, &(start, end))| Segment {
                id,
                track: "t0".into(),
                speaker: None,
                start,
                end,
                text: String::new(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            })
            .collect();
        let index = IntervalIndex::of_segments(&segments);
        for _ in 0..500 {
            let from = below(105) - 2.0;
            let to = from + below(8);
            let mut found: Vec<usize> = index.touching(from, to).map(|item| item.2).collect();
            found.sort_unstable();
            let at = |&i: &usize| {
                let (start, end) = times[i];
                (start.is_nan() || start <= to) && (end.is_nan() || end >= from)
            };
            assert_eq!(found, (0..times.len()).filter(at).collect::<Vec<_>>());
        }
    }
}
