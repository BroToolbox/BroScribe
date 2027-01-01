//! Extractive answers use only complete original segments inside the requested
//! window. Resolve their IDs against the same snapshot in the caller.
use std::collections::{BTreeSet, HashSet};

use crate::{Error, Result, names::fold_search_text, schema::Meeting, transcript};

pub struct Answer {
    pub from: f64,
    pub to: f64,
    pub included: usize,
    pub excluded: usize,
    pub matches: usize,
    pub quotes: Vec<Quote>,
}

pub struct Quote {
    pub segment_id: u32,
    pub context: bool,
}

fn time(input: &str) -> Option<f64> {
    let mut total = 0.;
    let mut parts = input.trim().split(':').enumerate().peekable();
    while let Some((i, part)) = parts.next() {
        if i >= 3
            || !part
                .bytes()
                .all(|c| c.is_ascii_digit() || (c == b'.' && parts.peek().is_none()))
        {
            return None;
        }
        let value = part.parse::<f64>().ok()?;
        if i > 0 && value >= 60. {
            return None;
        }
        total = total * 60. + value;
    }
    total.is_finite().then_some(total)
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    // Drop elisions only at an apostrophe. A standalone C or D can name a plan.
    const QUOTE: [char; 2] = ['\'', '’'];
    text.split(|c: char| !c.is_alphanumeric() && !QUOTE.contains(&c))
        .map(|w| w.trim_matches(QUOTE))
        .flat_map(|w| {
            let word = match w.split_once(QUOTE) {
                Some(("c" | "d" | "j" | "l" | "m" | "n" | "qu" | "s" | "t", rest)) => rest,
                Some((stem, "d" | "ll" | "m" | "re" | "s" | "t" | "ve")) => stem,
                _ => w,
            };
            word.split(QUOTE)
        })
        .filter(|w| !w.is_empty())
}

const PT_QUESTION: &str =
    "quem quando como que qual quais onde porque quanto quantos quanta quantas";
const FILLER: &str = "who what which where when how why did does do is are was were will has have had can could would should be been being we they i it you your he she our there a an the to of for on in at and about with by from this that these those
    foi de da das do dos o os as e para em um uma na nas nos ao aos por com sobre dito pelo pela pelos pelas esta estao sao ser vai vamos tem ter
    qui quand comment quel quelle quels quelles pourquoi ou est le la les un une des du pour sur et avec dans ce en au aux il elle se sont nous vous";

pub fn ask(meeting: &Meeting, from: &str, to: &str, question: &str) -> Result<Answer> {
    let (from, to) = time(from)
        .zip(time(to))
        .filter(|(a, b)| a < b)
        .ok_or_else(|| {
            Error::InvalidInput("Choose an increasing interval in seconds or HH:MM:SS.".into())
        })?;
    let question = question.trim();
    if question.is_empty() || question.len() > 1024 {
        return Err(Error::InvalidInput(
            "Enter a question of at most 1024 bytes.".into(),
        ));
    }
    let folded = fold_search_text(question);
    let mut terms: HashSet<_> = words(&folded).collect();
    // Portuguese "no contrato" is a preposition, English "who said no?" a negation.
    for w in PT_QUESTION.split_whitespace() {
        if terms.remove(w) {
            terms.remove("no");
        }
    }
    for w in FILLER.split_whitespace() {
        terms.remove(w);
    }
    let mut ids = HashSet::new();
    if meeting.segments.iter().any(|s| !ids.insert(s.id)) {
        return Err(Error::InvalidInput(
            "Ambiguous transcript segment IDs.".into(),
        ));
    }
    let order = transcript::order(meeting);
    let at = |i: usize| &meeting.segments[order[i]];
    let inside = |i| {
        let s = at(i);
        from <= s.start && s.start < s.end && s.end <= to
    };
    let mut included = 0;
    let mut ranked = Vec::new();
    for i in (0..order.len()).filter(|&i| inside(i)) {
        included += 1;
        let text = fold_search_text(&at(i).text);
        let score = words(&text)
            .filter(|w| terms.contains(w))
            .collect::<HashSet<_>>()
            .len();
        if score > 0 {
            ranked.push((score, i));
        }
    }
    // Prefer more distinct terms, then later turns. Restore chronology and
    // retain the immediate reply, even if it just says "No, Monday".
    ranked.sort_unstable();
    let hits: BTreeSet<_> = ranked.iter().rev().take(5).map(|&(_, i)| i).collect();
    let mut selected = hits.clone();
    for &i in &hits {
        if i + 1 < order.len() && inside(i + 1) && at(i + 1).start <= at(i).end + 5. {
            selected.insert(i + 1);
        }
    }
    Ok(Answer {
        from,
        to,
        included,
        excluded: order.len() - included,
        matches: ranked.len(),
        quotes: selected
            .into_iter()
            .map(|i| Quote {
                segment_id: at(i).id,
                context: !hits.contains(&i),
            })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::tests::sample_meeting;

    #[test]
    fn common_words_and_contractions_cannot_crowd_out_the_only_answer() {
        let mut m = sample_meeting();
        m.segments.resize(6, m.segments[0].clone());
        for (i, s) in m.segments.iter_mut().enumerate() {
            s.id = i as u32 + 1;
            s.start = i as f64 * 8.;
            s.end = s.start + 1.;
        }
        for (query, answer, noise, matches) in [
            ("What's the budget?", "Budget approved.", "It's fine.", 1),
            (
                "When will the budget be approved?",
                "Budget on Friday.",
                "It'll be quick.",
                1,
            ),
            (
                "Qual vai ser o prazo no contrato?",
                "Prazo até sexta.",
                "Vai ser no site.",
                1,
            ),
            (
                "Quel est le délai et le coût au lancement ?",
                "Délai fixé.",
                "C’est lundi et mardi au bureau.",
                1,
            ),
            ("Who said no?", "No, Monday.", "They're on time.", 1),
            (
                "What about C++?",
                "We'll use C++ for the compiler.",
                "C'est lundi.",
                1,
            ),
            ("Plano C?", "Plano C", "Plano B", 6),
        ] {
            for (i, s) in m.segments.iter_mut().enumerate() {
                s.text = if i == 0 { answer } else { noise }.into();
            }
            let a = ask(&m, "0", "50", query).unwrap();
            assert_eq!(a.quotes.first().map(|q| q.segment_id), Some(1), "{query}");
            assert_eq!(a.matches, matches, "{query}");
        }
    }

    #[test]
    fn only_complete_segments_can_match_or_supply_a_reply() {
        let mut m = sample_meeting();
        m.segments = [
            (9., 11., "Ship yesterday"),
            (10., 12., "Ship Friday?"),
            (12., 14., "No, Monday."),
            (13., 15., "Ship Tuesday."),
            (14., 16., "Ship Wednesday."),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (start, end, text))| {
            let mut s = m.segments[0].clone();
            s.id = i as u32 + 1;
            s.start = start;
            s.end = end;
            s.text = text.into();
            s
        })
        .rev()
        .collect();
        let a = ask(&m, "0:10", "00:00:14", "When will we SHIP?").unwrap();
        assert_eq!((a.included, a.excluded, a.matches), (2, 3, 1));
        assert_eq!(
            a.quotes
                .iter()
                .map(|q| (q.segment_id, q.context))
                .collect::<Vec<_>>(),
            [(2, false), (3, true)]
        );
        assert_eq!(ask(&m, "10", "13.9", "ship").unwrap().quotes.len(), 1);
        for query in ["yesterday", "Tuesday", "Wednesday", "Who?"] {
            assert!(ask(&m, "10", "14", query).unwrap().quotes.is_empty());
        }
        for interval in [
            ("0", "0"),
            ("10", "5"),
            ("0", "NaN"),
            ("", "15"),
            ("01:60", "180"),
        ] {
            assert!(ask(&m, interval.0, interval.1, "ship").is_err());
        }
        m.segments[0].id = 2;
        assert!(ask(&m, "10", "14", "ship").is_err());
    }
}
