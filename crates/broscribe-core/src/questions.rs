//! Extractive answers use only complete original segments inside the requested
//! window. Resolve their IDs against the same snapshot in the caller.
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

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
    text.split("-t-") // French inversion, as in "a-t-on".
        .flat_map(|part| part.split(|c: char| !c.is_alphanumeric() && !QUOTE.contains(&c)))
        .map(|w| w.trim_matches(QUOTE))
        .flat_map(|w| {
            // Handle "C's" and "O'Brien's" before French elisions.
            let w = match w.rsplit_once(QUOTE) {
                Some((stem, "d" | "ll" | "m" | "re" | "s" | "t" | "ve")) => stem,
                _ => w,
            };
            let word = match w.split_once(QUOTE) {
                Some(("c" | "d" | "j" | "l" | "m" | "n" | "qu" | "s" | "t", rest)) => rest,
                _ => w,
            };
            word.split(QUOTE)
        })
        .filter(|w| !w.is_empty())
}

const EN_QUESTION: &str = "who what which where when how why did does is are was were will has have had can could would should";
const REPLY_VERBS: &str = "say says said saying vote votes voted voting
    answer answers answered answering reply replies replied replying";
const FILLER: &str = "do be been being we they i it you your he she our there a an the to of for on in at and about with by from this that these those me us my his her him their them
    quem quando como que qual quais onde porque quanto quantos quanta quantas foi de da das do dos o os as e para em um uma na nas nos ao aos por com sobre dito pelo pela pelos pelas esta estao ser vai vamos tem ter voce voces eu ele ela eles elas gente isso
    qui quand comment quel quelle quels quelles pourquoi ou est le la les un une des du pour sur et avec dans ce en au aux il elle se sont nous vous je tu ils elles";

fn question_labels(question: &str) -> HashMap<String, HashSet<String>> {
    let mut labels: HashMap<_, HashSet<_>> = HashMap::new();
    let mut query = words(question).peekable();
    while let Some(name) = query.next() {
        let prefix = fold_search_text(name);
        if !matches!(prefix.as_str(), "plan" | "plano" | "option" | "opcao") {
            continue;
        }
        // Keep the prefix across a list such as "Plan A/B" or "Plano A ou B".
        while let Some(letter) =
            query.next_if(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic())
        {
            let joined = query
                .next_if(|w| {
                    matches!(
                        fold_search_text(w).as_str(),
                        "or" | "and" | "vs" | "versus" | "ou" | "e" | "et"
                    )
                })
                .is_some();
            // "plan a launch", "plano e prazo" and "the plan I sent"
            // use an article, conjunction or pronoun. Retain explicit "Plan I".
            if !joined
                && query.peek().is_some()
                && (matches!(letter, "a" | "e" | "i" | "o")
                    || (letter == "I" && matches!(name, "plan" | "option")))
            {
                break;
            }
            labels
                .entry(prefix.clone())
                .or_default()
                .insert(letter.to_ascii_lowercase());
        }
    }
    labels
}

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
    let labels = question_labels(question);
    let folded = fold_search_text(question);
    let mut terms = HashSet::new();
    let mut previous = "";
    let mut asks_for_reply = false;
    for word in words(&folded) {
        // A vote or a spoken answer needs the literal reply. A question
        // about "no budget" can be answered without repeating "no".
        asks_for_reply |= word == "yes"
            || word == "no" && REPLY_VERBS.split_whitespace().any(|verb| verb == previous)
            || previous == "no" && matches!(word, "vote" | "votes");
        // Skip the verb in "quais são", but keep the name in "em São Paulo".
        let verb = word == "sao"
            && matches!(
                previous,
                "quais" | "quem" | "como" | "que" | "quando" | "onde" | "quantos" | "quantas"
            );
        if !verb {
            terms.insert(word);
        }
        previous = word;
    }
    asks_for_reply |= previous == "no";
    if !asks_for_reply {
        // A standalone "No." cannot establish the topic "no budget".
        terms.remove("no");
    }
    for w in EN_QUESTION
        .split_whitespace()
        .chain(FILLER.split_whitespace())
    {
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
    let mut frequency = HashMap::new();
    let mut ranked = Vec::new();
    for i in (0..order.len()).filter(|&i| inside(i)) {
        included += 1;
        let text = fold_search_text(&at(i).text);
        let mut matched = HashSet::new();
        let mut label_match = labels.is_empty();
        let mut previous = "";
        for word in words(&text) {
            if let Some(&term) = terms.get(word) {
                matched.insert(term);
            }
            // A loose article in "a change to Plan B" cannot answer "Plan A?".
            if !label_match && word.len() == 1 {
                label_match = labels
                    .get(previous)
                    .is_some_and(|letters| letters.contains(word));
            }
            previous = word;
        }
        // Measure rarity across all complete segments, even other plans or votes.
        for &word in &matched {
            *frequency.entry(word).or_insert(0usize) += 1;
        }
        if !matched.is_empty()
            && label_match
            && (!asks_for_reply || matched.contains("no") || matched.contains("yes"))
        {
            ranked.push((matched, i));
        }
    }
    // Break equal scores by the rarest matched term within the interval.
    // A word repeated in a single segment counts just once.
    ranked.sort_by_cached_key(|(matched, i)| {
        let rarest = matched.iter().map(|w| frequency[w]).min();
        (matched.len(), Reverse(rarest), *i)
    });
    // Restore chronology and retain short replies such as "No, Monday".
    let hits: BTreeSet<_> = ranked.iter().rev().take(5).map(|(_, i)| *i).collect();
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
                "Quais são os riscos?",
                "Riscos de atraso.",
                "São dez horas.",
                1,
            ),
            ("São Paulo?", "Em São Paulo.", "Paulo chegou.", 6),
            (
                "O prazo no contrato mudou?",
                "Prazo até sexta.",
                "Vai ser no site.",
                1,
            ),
            ("O que você disse do custo?", "Custo fixo.", "Você viu?", 1),
            (
                "Quel est le délai et le coût au lancement ?",
                "Délai fixé.",
                "C’est lundi et mardi au bureau.",
                1,
            ),
            ("Who said no?", "No, Monday.", "I said yes.", 1),
            (
                "Did anyone answer no to the budget question?",
                "No.",
                "Yes, the budget passed.",
                1,
            ),
            ("Anyone voted no?", "I voted no.", "I voted yes.", 1),
            ("Anyone voted no?", "No.", "I voted yes.", 1),
            ("Any no votes?", "No votes.", "Yes votes.", 1),
            ("Who voted yes?", "Yes.", "I voted no.", 1),
            ("Was the vote yes or no?", "No.", "We held a vote.", 1),
            (
                "What about C++?",
                "We'll use C++ for the compiler.",
                "C'est lundi.",
                1,
            ),
            ("Why is there no budget?", "Budget frozen.", "No, next.", 1),
            ("What was the plan I'd sent?", "The plan.", "Next.", 1),
            ("Plan A?", "Plan A.", "A change to Plan B.", 1),
            ("Plan A or B?", "Plan B.", "Plan C.", 1),
            ("Option A/B?", "Option B.", "Option C.", 1),
            ("Plano A?", "O plano a.", "A opção A e o plano B.", 1),
            ("Opção A?", "A opcao a.", "O plano A e a opção B.", 1),
            ("Plan C's status?", "Plan C", "Plan B", 1),
            ("A plan a team can use?", "A team.", "A date.", 1),
            ("Release budget?", "Budget", "Release", 6),
        ] {
            for (i, s) in m.segments.iter_mut().enumerate() {
                s.text = if i == 0 { answer } else { noise }.into();
            }
            let a = ask(&m, "0", "50", query).unwrap();
            assert_eq!(a.quotes.first().map(|q| q.segment_id), Some(1), "{query}");
            assert_eq!(a.matches, matches, "{query}");
            if matches == 1 {
                assert!(
                    ask(&m, "8", "50", query).unwrap().quotes.is_empty(),
                    "{query}"
                );
            }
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
