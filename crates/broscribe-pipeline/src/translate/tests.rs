use std::sync::Mutex;
use std::sync::atomic::Ordering;

use broscribe_core::config::AutoEnrich;
use broscribe_core::index::Index;
use broscribe_core::queue::{JobState, kind_label};
use broscribe_core::schema::{
    Bookmark, Meeting, Note, Segment, Source, Speaker, TranscriptTranslation,
};
use broscribe_core::{SpeakerId, schema};
use broscribe_models::llm::{Completion, FakeLlm};
use serde_json::json;

use super::*;
use crate::enrich::tests::consented_http;
use crate::reprocess::{ReprocessJobInput, reserve_in};
use crate::testutil::Fixture;
use broscribe_platform::fakes::wait_for_queued_writer;

fn sid(n: u32) -> SpeakerId {
    SpeakerId::new(n).unwrap()
}

fn seg(id: u32, speaker: Option<u32>, start: f64, text: &str) -> Segment {
    Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id,
        track: "t0".into(),
        speaker: speaker.map(sid),
        start,
        end: start + 4.0,
        text: text.into(),
        words: vec![schema::Word {
            text: "synthetic".into(),
            start,
            end: start + 1.0,
        }],
    }
}

/// A meeting with a title, a note, a bookmark and three invented lines (two
/// consecutive ones by the same speaker).
fn add_meeting(fx: &Fixture, segments: Vec<Segment>) -> MeetingId {
    let id = fx.lib.new_meeting_id().unwrap();
    let mut m = Meeting::new(id.clone(), Source::Import, schema::now());
    m.title = Some("Quarterly zebra review".into());
    m.duration_s = 600.0;
    m.speakers = vec![Speaker::new(sid(1), "t0"), Speaker::new(sid(2), "t0")];
    m.notes.push(Note {
        at_s: 3.0,
        text: "secret-note-text".into(),
    });
    m.bookmarks.push(Bookmark {
        at_s: 4.0,
        label: Some("secret-bookmark".into()),
    });
    m.segments = segments;
    fx.lib
        .write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::open(tx.root())?.upsert_meeting(tx, &m)
        })
        .unwrap();
    id
}

fn basic(fx: &Fixture) -> MeetingId {
    add_meeting(
        fx,
        vec![
            seg(0, Some(1), 0.0, "Let's ship the beta on Friday."),
            seg(1, Some(1), 5.0, "After the review."),
            seg(2, Some(2), 10.0, "I will write the notes.\nSecond line."),
            seg(3, None, 20.0, "   "),
        ],
    )
}

fn dest() -> Destination {
    Destination {
        provider: "fake".into(),
        label: "Fake".into(),
        model: None,
        confirmation: "approved".into(),
    }
}

/// A fake provider that answers every request with "<lang>:<text>" per
/// requested id, read from the prompt's `[id] S#: text` lines.
struct Echo {
    inner: FakeLlm,
}

impl Echo {
    fn new() -> Self {
        Self {
            inner: FakeLlm::new("fake"),
        }
    }
}

fn reply_for(prompt: &str) -> Value {
    let body = prompt
        .split("<segments>\n")
        .nth(1)
        .and_then(|b| b.split("</segments>").next())
        .unwrap_or_default();
    let segments: Vec<Value> = body
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix('[')?;
            let (id, rest) = rest.split_once("] ")?;
            let (_, text) = rest.split_once(": ")?;
            Some(json!({"id": id.parse::<u32>().ok()?, "text": format!("es:{text}")}))
        })
        .collect();
    json!({ "segments": segments })
}

impl LlmProvider for Echo {
    fn id(&self) -> &str {
        "fake"
    }
    fn model(&self) -> Option<&str> {
        None
    }
    fn complete_json(&self, prompt: &str, schema: &Value, timeout: Duration) -> Result<Completion> {
        self.inner.push_reply(reply_for(prompt));
        self.inner.complete_json(prompt, schema, timeout)
    }
}

fn enqueue(fx: &Fixture, id: &MeetingId, lang: &str) -> Result<JobId> {
    fx.lib
        .write(|tx| enqueue_translate_request(tx, id, lang, &dest()))
}

/// Claims `job` and runs a translation as the worker would.
fn run_job(
    fx: &Fixture,
    job: &JobId,
    provider: &dyn LlmProvider,
) -> (Result<TranslateOutcome>, LeaseHandle) {
    let queue = Queue::open(fx.lib.root()).unwrap();
    let lease = queue.claim(&fx.lib, job, &fx.probe).unwrap().unwrap();
    let input = parse_job_input(&lease.claimed_job().input).unwrap();
    let out = translate_published(
        &fx.env(),
        &[provider],
        &input,
        DEFAULT_TIMEOUT,
        Some(&lease),
        None,
    );
    (out, lease)
}

fn reprocess_input(id: &MeetingId, asr_only: bool) -> ReprocessJobInput {
    ReprocessJobInput {
        meeting_id: id.clone(),
        profile: None,
        speech_profile: None,
        search_confirmation: None,
        asr_only,
        language: None,
        interactive: false,
    }
}

#[test]
fn a_translation_sends_only_segment_ids_speaker_labels_and_text() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let llm = Echo::new();
    let (out, _lease) = run_job(&fx, &job, &llm);
    let out = out.unwrap();
    assert_eq!((out.chunks, out.segments, out.lang.as_str()), (1, 3, "es"));
    let prompts = llm.inner.prompts();
    assert_eq!(prompts.len(), 1);
    let prompt = &prompts[0];
    // Segment lines, not merged speech turns, with S# labels only.
    assert!(prompt.contains("[0] S1: Let's ship the beta on Friday.\n"));
    assert!(prompt.contains("[1] S1: After the review.\n"));
    assert!(prompt.contains("[2] S2: I will write the notes. Second line.\n"));
    assert!(!prompt.contains("[3]"), "blank segments are not sent");
    for private in ["zebra", "secret-note-text", "secret-bookmark", "00:00:"] {
        assert!(
            !prompt.contains(private),
            "{private} leaked into the prompt"
        );
    }
    assert!(prompt.contains("BCP-47 tag es"));
}

#[test]
fn the_translation_is_stored_beside_an_unchanged_transcript() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let before = fx.lib.load_meeting(&id).unwrap();
    #[cfg(debug_assertions)]
    broscribe_core::library::reset_read_counters();
    let job = enqueue(&fx, &id, "PT-br").unwrap();
    #[cfg(debug_assertions)]
    assert_eq!(broscribe_core::library::transcript_reads().1, 0);
    let queue = Queue::open(fx.lib.root()).unwrap();
    let queued = queue.get(&job).unwrap();
    assert_eq!(queued.key, format!("{id}/pt-BR"));
    assert_eq!(queued.input["lang"], "pt-BR");
    assert_eq!(queued.input["provider"], "fake");
    assert_eq!(
        queued.input["source_fingerprint"],
        source_fingerprint(&before)
    );
    assert!(queued.input.get("transcript_revision").is_none());
    assert!(queued.generation_run.is_some());
    assert_eq!(kind_label(KIND, &queued.input), "Translating to pt-BR");

    let (out, lease) = run_job(&fx, &job, &Echo::new());
    out.unwrap();
    lease.release(&fx.lib).unwrap();
    assert!(Index::health(fx.lib.root()).unwrap().is_current());
    let after = fx.lib.load_meeting(&id).unwrap();
    let t = &after.translations["pt-BR"];
    assert_eq!(t.target_lang, "pt-BR");
    assert_eq!(t.provider, "fake");
    assert_eq!(t.source_fingerprint, source_fingerprint(&before));
    assert_eq!(
        t.segments
            .iter()
            .map(|s| (s.segment_id, s.text.as_str()))
            .collect::<Vec<_>>(),
        [
            (0, "es:Let's ship the beta on Friday."),
            (1, "es:After the review."),
            (2, "es:I will write the notes. Second line."),
        ]
    );
    assert_eq!(
        t.segments[2].source_text_sha256,
        sha256_hex(before.segments[2].text.as_bytes())
    );
    let lookup = broscribe_core::translation::Lookup::new(t);
    assert_eq!(
        lookup.text(&after.segments[0]),
        Some("es:Let's ship the beta on Friday.")
    );
    // Only the translation and its publication receipt changed.
    let mut expected = after.clone();
    expected.translations.clear();
    expected.published_generation_runs = before.published_generation_runs.clone();
    expected.updated_at = before.updated_at;
    assert_eq!(expected, before);
    assert_eq!(
        after.published_generation_runs.get(job.as_str()),
        queued.generation_run.as_ref()
    );
    assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
}

#[test]
fn requests_are_bounded_and_oversized_segments_are_reassembled() {
    let fx = Fixture::new();
    // 130 short lines: more than one request by count and by characters.
    let mut segments: Vec<Segment> = (0..130)
        .map(|n| {
            seg(
                n,
                Some(1 + n % 2),
                f64::from(n),
                &format!("line {n} {}", "w".repeat(60)),
            )
        })
        .collect();
    // One segment of ~9,000 characters made of words, one with no spaces.
    let words: Vec<String> = (0..1_800).map(|n| format!("w{n:04}")).collect();
    segments.push(seg(130, Some(1), 200.0, &words.join(" ")));
    segments.push(seg(131, Some(2), 210.0, &"字".repeat(8_000)));
    let id = add_meeting(&fx, segments);
    let meeting = fx.lib.load_meeting(&id).unwrap();
    let job = enqueue(&fx, &id, "en").unwrap();
    let llm = Echo::new();
    let (out, _lease) = run_job(&fx, &job, &llm);
    let out = out.unwrap();
    let prompts = llm.inner.prompts();
    assert_eq!(prompts.len(), out.chunks);
    assert!(out.chunks > 4, "{}", out.chunks);
    for p in &prompts {
        let body = p.split("<segments>\n").nth(1).unwrap();
        let lines = body.lines().filter(|l| l.starts_with('[')).count();
        assert!(lines <= CHUNK_MAX_SEGMENTS, "{lines} lines in one request");
        assert!(
            body.chars().count() <= CHUNK_SOURCE_CHARS + CHUNK_MAX_SEGMENTS * 12,
            "request too large"
        );
    }
    // The oversized segments came back whole and in order.
    let stored = &fx.lib.load_meeting(&id).unwrap().translations["en"];
    let find = |id| stored.segments.iter().find(|s| s.segment_id == id).unwrap();
    // The echo prefixes every piece; pieces were joined at their spaces.
    assert_eq!(
        find(130).text.replace(" es:", " "),
        format!("es:{}", words.join(" "))
    );
    assert_eq!(find(131).text.matches('字').count(), 8_000);
    assert_eq!(stored.segments.len(), meeting.segments.len());
}

#[test]
fn translating_again_sends_only_the_lines_that_changed() {
    /// Asked for the first of `models`. Its replies report them in turn, then
    /// the last one; "" is none.
    struct Reporting<'a>(Echo, &'a [&'a str]);
    impl LlmProvider for Reporting<'_> {
        fn id(&self) -> &str {
            "fake"
        }
        fn model(&self) -> Option<&str> {
            Some(self.1[0]).filter(|m| !m.is_empty())
        }
        fn complete_json(&self, prompt: &str, schema: &Value, t: Duration) -> Result<Completion> {
            let mut out = self.0.complete_json(prompt, schema, t)?;
            let reply = self.0.inner.calls().min(self.1.len()) - 1;
            out.reported_model = Some(self.1[reply].into()).filter(|m: &String| !m.is_empty());
            Ok(out)
        }
    }
    let fx = Fixture::new();
    let line =
        |i: u32| format!("Synthetic line {i} about the plan, the budget and the next steps.");
    let id = add_meeting(
        &fx,
        (0..500)
            .map(|i| seg(i, Some(1), f64::from(i) * 5.0, &line(i)))
            .collect(),
    );
    // Corrects `lines`, then translates at `server`. Every line is current
    // afterwards. Returns what was sent and saved.
    let correct = |lines: std::ops::Range<usize>, server: &str, models: &[&str]| {
        let mut m = fx.lib.load_meeting(&id).unwrap();
        for s in &mut m.segments[lines] {
            s.text.push_str(" Corrected.");
        }
        fx.lib.write(|tx| tx.save_meeting(&m)).unwrap();
        let dest = Destination {
            confirmation: server.into(),
            ..dest()
        };
        let job = fx
            .lib
            .write(|tx| enqueue_translate_request(tx, &id, "es", &dest));
        let llm = Reporting(Echo::new(), models);
        let (out, lease) = run_job(&fx, &job.unwrap(), &llm);
        lease.release(&fx.lib).unwrap();
        assert_eq!(out.unwrap().segments, 500);
        let saved = fx.lib.load_meeting(&id).unwrap();
        let view = broscribe_core::translation::View::new(&saved, "es").unwrap();
        assert_eq!(view.stale_lines(), 0);
        (llm.0.inner.prompts(), saved.translations["es"].clone())
    };
    let (sent, first) = correct(0..0, "server-a", &["m1"]);
    assert_eq!(sent.len(), 13);

    let (sent, second) = correct(250..251, "server-a", &["m1"]);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].matches("] S1: ").count(), 1);
    assert!(sent[0].contains(&format!("[250] S1: {} Corrected.\n", line(250))));
    assert!(second.segments[250].text.ends_with(" Corrected."));
    assert_eq!(second.segments[..250], first.segments[..250]);
    assert_eq!(second.segments[251..], first.segments[251..]);

    // Nothing changed: the user wants a fresh translation of everything.
    assert_eq!(correct(0..0, "server-a", &["m1"]).0.len(), 13);
    // The same provider at another address: nothing is kept.
    assert_eq!(correct(9..10, "server-b", &["m1"]).0.len(), 13);
    // Another model answers: its credit must hold for every line.
    let (sent, saved) = correct(9..10, "server-b", &["m2"]);
    assert_eq!((sent.len(), saved.model.as_deref()), (1 + 13, Some("m2")));
    // Only the second reply comes from another model: the rest is sent too,
    // and lines from two models are not kept the next time.
    let (sent, saved) = correct(0..41, "server-b", &["m2", "m3"]);
    assert_eq!((sent.len(), saved.destination), (2 + 12, None));
    assert_eq!(correct(9..10, "server-b", &["m3"]).0.len(), 13);
    assert_eq!(correct(9..10, "server-b", &["m3"]).0.len(), 1);
    // A reply that names no model may come from another one than asked for.
    let (sent, saved) = correct(0..41, "server-b", &["m3", ""]);
    assert_eq!((sent.len(), saved.destination), (2 + 12, None));
    // No reply ever names one, and none was asked for: nothing differs.
    assert_eq!(correct(9..10, "server-b", &[""]).0.len(), 13);
    assert_eq!(correct(9..10, "server-b", &[""]).0.len(), 1);
}

#[test]
fn lines_with_one_id_are_refused_before_anything_is_sent() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let (out, lease) = run_job(&fx, &job, &Echo::new());
    out.unwrap();
    lease.release(&fx.lib).unwrap();
    let mut meeting = fx.lib.load_meeting(&id).unwrap();
    meeting.segments.push(seg(1, Some(2), 30.0, "No."));
    fx.lib.write(|tx| tx.save_meeting(&meeting)).unwrap();

    let job = enqueue(&fx, &id, "es").unwrap();
    let llm = Echo::new();
    let (out, _lease) = run_job(&fx, &job, &llm);
    assert_eq!(out.unwrap_err().code(), "invalid_input");
    assert_eq!(llm.inner.calls(), 0);
    let after = fx.lib.load_meeting(&id).unwrap();
    assert_eq!(after.translations, meeting.translations);
}

#[test]
fn a_single_server_on_the_network_gets_four_requests_at_a_time() {
    /// Holds each reply until four requests ran together, or the deadline.
    struct Remote {
        deadline: std::time::Instant,
        running: Mutex<(usize, usize)>,
    }
    impl LlmProvider for Remote {
        fn id(&self) -> &str {
            "fake"
        }
        fn model(&self) -> Option<&str> {
            None
        }
        fn is_remote_server(&self) -> bool {
            true
        }
        fn complete_json(&self, prompt: &str, _: &Value, _: Duration) -> Result<Completion> {
            {
                let mut running = self.running.lock().unwrap();
                running.0 += 1;
                running.1 = running.1.max(running.0);
            }
            while self.running.lock().unwrap().1 < 4 && std::time::Instant::now() < self.deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.running.lock().unwrap().0 -= 1;
            Ok(Completion {
                value: reply_for(prompt),
                reported_model: None,
            })
        }
    }
    // The worker runs the app's translations with an empty config in `env`.
    let fx = Fixture::new();
    assert!(fx.config.providers.is_empty());
    // One line cut into pieces, then ordinary ones.
    let long = "word ".repeat(CHUNK_SOURCE_CHARS / 2);
    let mut segments = vec![seg(0, Some(1), 0.0, long.trim())];
    segments.extend((1..200).map(|i| seg(i, Some(1), f64::from(i) * 5.0, &format!("Line {i}."))));
    let id = add_meeting(&fx, segments);
    let job = enqueue(&fx, &id, "es").unwrap();
    let llm = Remote {
        deadline: std::time::Instant::now() + Duration::from_secs(10),
        running: Mutex::default(),
    };
    let (out, _lease) = run_job(&fx, &job, &llm);
    assert_eq!(out.unwrap().chunks, 8);
    assert_eq!(*llm.running.lock().unwrap(), (0, 4));
    // A list with a fallback, a local server and an agent CLI: one at a time.
    assert_eq!(rest_of(&[&llm, &llm]), Some(0));
    assert_eq!(rest_of(&[&Echo::new()]), Some(0));
    let saved = &fx.lib.load_meeting(&id).unwrap().translations["es"].segments;
    assert_eq!(saved.len(), 200);
    assert_eq!(saved[0].text.replace("es:", ""), long.trim());
    for line in &saved[1..] {
        assert_eq!(line.text, format!("es:Line {}.", line.segment_id));
    }
}

#[test]
fn split_translation_is_joined_in_the_target_language() {
    let fx = Fixture::new();
    let id = add_meeting(
        &fx,
        vec![seg(0, None, 0.0, &"字".repeat(CHUNK_SOURCE_CHARS + 1))],
    );
    for (lang, first, second, expected) in [
        (
            "en",
            "The review is over.",
            "We can leave.",
            "The review is over. We can leave.",
        ),
        (
            "zh-Hant",
            "評審結束了。",
            "我們可以離開。",
            "評審結束了。我們可以離開。",
        ),
    ] {
        let job = enqueue(&fx, &id, lang).unwrap();
        let llm = FakeLlm::new("fake");
        for text in [first, second] {
            llm.push_reply(json!({"segments": [{"id": 0, "text": text}]}));
        }
        let (out, _lease) = run_job(&fx, &job, &llm);
        assert_eq!(out.unwrap().chunks, 2);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(meeting.translations[lang].segments[0].text, expected);
    }
}

#[test]
fn splitting_is_deterministic_and_lossless() {
    let text = "alpha beta gamma delta epsilon zeta eta theta";
    let pieces = split_text(text, 12);
    assert!(pieces.iter().all(|p| p.chars().count() <= 12));
    assert_eq!(pieces.join(" "), text);
    assert_eq!(pieces, split_text(text, 12));
    let long = "x".repeat(25);
    let pieces = split_text(&long, 10);
    assert_eq!(
        pieces.iter().map(|p| p.len()).collect::<Vec<_>>(),
        [10, 10, 5]
    );
    assert_eq!(pieces.concat(), long);
    assert_eq!(split_text("short", 10), ["short"]);
    // A space exactly at the limit.
    assert_eq!(split_text("0123456789 abc", 10), ["0123456789", "abc"]);
}

#[test]
fn a_transcript_edited_after_the_request_is_stale_before_anything_is_sent() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    fx.lib
        .write(|tx| {
            tx.update_meeting(&id, |m| {
                m.segments[0].text = "Edited after the request.".into();
                Ok(())
            })
            .map(|_| ())
        })
        .unwrap();
    let llm = Echo::new();
    let (out, _lease) = run_job(&fx, &job, &llm);
    assert_eq!(out.unwrap_err().code(), "stale_transcript");
    assert_eq!(llm.inner.calls(), 0);
    assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());
}

type Edit = Box<dyn FnOnce(&mut Meeting) + Send>;

/// Edits a segment while the provider works.
struct Editing<'a> {
    fx: &'a Fixture,
    id: MeetingId,
    inner: Echo,
    edit: Mutex<Option<Edit>>,
}

impl LlmProvider for Editing<'_> {
    fn id(&self) -> &str {
        "fake"
    }
    fn model(&self) -> Option<&str> {
        None
    }
    fn complete_json(&self, prompt: &str, schema: &Value, timeout: Duration) -> Result<Completion> {
        if let Some(edit) = self.edit.lock().unwrap().take() {
            self.fx
                .lib
                .write(|tx| {
                    tx.update_meeting(&self.id, |m| {
                        edit(m);
                        Ok(())
                    })
                    .map(|_| ())
                })
                .unwrap();
        }
        self.inner.complete_json(prompt, schema, timeout)
    }
}

#[test]
fn a_transcript_replaced_during_inference_publishes_nothing_and_ends_the_job() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let provider = Editing {
        fx: &fx,
        id: id.clone(),
        inner: Echo::new(),
        edit: Mutex::new(Some(Box::new(|m| {
            m.segments[1].text = "Reprocessed.".into()
        }))),
    };
    let (out, lease) = run_job(&fx, &job, &provider);
    // Caught by the dispatch gate's snapshot or by the publication's own
    // fingerprint: either way it is `stale_transcript`, and nothing is stored.
    let error = out.unwrap_err();
    assert_eq!(error.code(), "stale_transcript");
    assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());
    lease.fail_terminal(&fx.lib, error.to_string()).unwrap();
    lease.release(&fx.lib).unwrap();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let failed = queue.get(&job).unwrap();
    assert_eq!(failed.state, JobState::Failed);
    assert!(!failed.claimable_state(), "stale jobs are never retried");
}

#[test]
fn publication_refuses_a_fingerprint_that_no_longer_matches() {
    // The window the dispatch gate cannot see: the transcript changes after
    // the last provider reply and before the commit.
    struct EditAfterReply<'a>(Editing<'a>);
    impl LlmProvider for EditAfterReply<'_> {
        fn id(&self) -> &str {
            "fake"
        }
        fn model(&self) -> Option<&str> {
            None
        }
        fn complete_json(
            &self,
            prompt: &str,
            schema: &Value,
            timeout: Duration,
        ) -> Result<Completion> {
            let reply = self.0.inner.complete_json(prompt, schema, timeout);
            if let Some(edit) = self.0.edit.lock().unwrap().take() {
                self.0
                    .fx
                    .lib
                    .write(|tx| {
                        tx.update_meeting(&self.0.id, |m| {
                            edit(m);
                            Ok(())
                        })
                        .map(|_| ())
                    })
                    .unwrap();
            }
            reply
        }
    }
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let provider = EditAfterReply(Editing {
        fx: &fx,
        id: id.clone(),
        inner: Echo::new(),
        edit: Mutex::new(Some(Box::new(|m| m.segments[0].end += 1.0))),
    });
    let (out, _lease) = run_job(&fx, &job, &provider);
    assert_eq!(out.unwrap_err().code(), "stale_transcript");
    assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());
}

#[test]
fn a_translation_finished_before_reprocessing_survives_reservation_until_publication() {
    for asr_only in [false, true] {
        let fx = Fixture::new();
        let id = basic(&fx);
        let job = enqueue(&fx, &id, "es").unwrap();
        let (out, lease) = run_job(&fx, &job, &Echo::new());
        out.unwrap();
        lease.release(&fx.lib).unwrap();
        assert_eq!(fx.lib.load_meeting(&id).unwrap().translations.len(), 1);
        fx.lib
            .write(|tx| reserve_in(tx, &reprocess_input(&id, asr_only)))
            .unwrap();
        assert_eq!(
            fx.lib.load_meeting(&id).unwrap().translations.len(),
            1,
            "asr_only={asr_only}: valid translations survive until publication"
        );
    }
}

#[test]
fn a_translation_still_running_when_reprocessing_reserves_publishes_nothing() {
    for asr_only in [false, true] {
        let fx = Fixture::new();
        let id = basic(&fx);
        let queued = enqueue(&fx, &id, "es").unwrap();
        let running = enqueue(&fx, &id, "fr").unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let lease = queue.claim(&fx.lib, &running, &fx.probe).unwrap().unwrap();
        let input = parse_job_input(&lease.claimed_job().input).unwrap();
        fx.lib
            .write(|tx| reserve_in(tx, &reprocess_input(&id, asr_only)))
            .unwrap();
        for job in [&queued, &running] {
            let j = queue.get(job).unwrap();
            assert_eq!(j.state, JobState::Failed, "asr_only={asr_only}");
            assert_eq!(
                j.error.as_deref(),
                Some(broscribe_core::queue::GENERATION_CANCELLED)
            );
            assert!(!j.claimable_state());
        }
        // The running one finishes its provider work, but its lease is gone.
        let out = translate_published(
            &fx.env(),
            &[&Echo::new()],
            &input,
            DEFAULT_TIMEOUT,
            Some(&lease),
            None,
        );
        assert_eq!(out.unwrap_err().code(), "lease_lost");
        assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());
    }
}

#[test]
fn no_translation_is_requested_while_reprocessing_is_pending() {
    let fx = Fixture::new();
    let id = basic(&fx);
    fx.lib
        .write(|tx| reserve_in(tx, &reprocess_input(&id, false)))
        .unwrap();
    assert_eq!(
        enqueue(&fx, &id, "es").unwrap_err().code(),
        "library_busy",
        "the transcript is about to be replaced"
    );
}

#[cfg(debug_assertions)]
#[test]
fn failed_translation_cancellation_leaves_reprocess_unqueued() {
    let fx = Fixture::new();
    let id = basic(&fx);
    enqueue(&fx, &id, "es").unwrap();
    let queue = Queue::open(fx.lib.root()).unwrap();

    // Fail the translation cancellation's durable write, even if the
    // cancellation itself was already visible after rename.
    broscribe_core::fsutil::fail_next_dir_sync_for(Some("job.json"));
    let input = reprocess_input(&id, false);
    let result = fx.lib.write(|tx| reserve_in(tx, &input));
    assert_eq!(result.unwrap_err().code(), "io");
    assert!(queue.list(REPROCESS_KIND).unwrap().is_empty());

    let reprocess = fx.lib.write(|tx| reserve_in(tx, &input)).unwrap();
    assert_eq!(queue.get(&reprocess).unwrap().state, JobState::Queued);
}

#[test]
fn an_interactive_claim_cannot_take_a_replacement_run() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let queue = Queue::open(fx.lib.root()).unwrap();
    let job = fx
        .lib
        .write(|tx| {
            let (lang, input) = request_input(tx, &id, "es", &dest(), true)?;
            queue.restart_finished(tx, KIND, &translate_job_key(&id, &lang), input)
        })
        .unwrap();
    let original = queue.get(&job).unwrap().generation_run.unwrap();
    fx.lib
        .write(|tx| queue.cancel_generation(tx, &job, &original))
        .unwrap();
    let mut other = dest();
    other.provider = "replacement".into();
    let replacement = fx
        .lib
        .write(|tx| enqueue_translate_request(tx, &id, "es", &other))
        .unwrap();
    assert_eq!(replacement, job);
    let record = queue.get(&job).unwrap();
    let cancelled = AtomicBool::new(true);
    let attempt: Result<Option<()>> = claim_and_run(
        &fx.env(),
        &job,
        Some(&original),
        KIND,
        "translation",
        &cancelled,
        |_| panic!("the old caller must not run a replacement"),
    );
    assert_eq!(attempt.unwrap_err().code(), "generation_changed");
    assert_eq!(queue.get(&job).unwrap(), record);

    let worker = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
    let result: Option<()> = claim_and_run(
        &fx.env(),
        &job,
        record.generation_run.as_deref(),
        KIND,
        "translation",
        &cancelled,
        |_| panic!("the worker already owns this run"),
    )
    .unwrap();
    assert!(result.is_none());
    worker.release(&fx.lib).unwrap();
}

#[test]
fn interactive_caller_recognizes_worker_completion_before_and_after_cleanup() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let queue = Queue::open(fx.lib.root()).unwrap();
    let job = enqueue(&fx, &id, "fr").unwrap();
    let reserved = queue.get(&job).unwrap();
    let resume = || {
        run_reserved(&fx.env(), &reserved, &AtomicBool::new(false), |_| {
            panic!("the worker already translated this run")
        })
    };
    let (result, lease) = run_job(&fx, &job, &Echo::new());
    let mut out = result.unwrap();
    lease.release(&fx.lib).unwrap();
    // The interactive caller made no provider requests of its own.
    out.attempts.clear();
    out.chunks = 0;
    let expected = InteractiveTranslate::Ran(out);
    assert_eq!(resume().unwrap(), expected);
    fx.lib
        .write(|tx| queue.remove_finished(tx, KIND, &fx.probe))
        .unwrap();
    assert!(matches!(queue.get(&job), Err(Error::NotFound(_))));
    assert_eq!(resume().unwrap(), expected);

    // A replacement may reuse the same job ID, language and provider.
    let (result, lease) = run_job(&fx, &enqueue(&fx, &id, "fr").unwrap(), &Echo::new());
    result.unwrap();
    lease.release(&fx.lib).unwrap();
    assert_eq!(resume().unwrap_err().code(), "generation_changed");
    fx.lib
        .write(|tx| queue.remove_finished(tx, KIND, &fx.probe))
        .unwrap();
    assert_eq!(resume().unwrap_err().code(), "not_found");
}

#[test]
fn cancelling_before_and_after_publication() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let queue = Queue::open(fx.lib.root()).unwrap();

    // Before: the cancelled job's lease is fenced; nothing is published.
    let job = enqueue(&fx, &id, "es").unwrap();
    let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
    let run = lease.claimed_job().generation_run.clone().unwrap();
    let input = parse_job_input(&lease.claimed_job().input).unwrap();
    fx.lib
        .write(|tx| queue.cancel_generation(tx, &job, &run))
        .unwrap();
    let out = translate_published(
        &fx.env(),
        &[&Echo::new()],
        &input,
        DEFAULT_TIMEOUT,
        Some(&lease),
        None,
    );
    assert_eq!(out.unwrap_err().code(), "lease_lost");
    assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());

    // After: the receipt in the meeting makes the cancel a no-op error.
    let job = enqueue(&fx, &id, "fr").unwrap();
    let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
    let run = lease.claimed_job().generation_run.clone().unwrap();
    let input = parse_job_input(&lease.claimed_job().input).unwrap();
    translate_published(
        &fx.env(),
        &[&Echo::new()],
        &input,
        DEFAULT_TIMEOUT,
        Some(&lease),
        None,
    )
    .unwrap();
    let err = fx
        .lib
        .write(|tx| queue.cancel_generation(tx, &job, &run))
        .unwrap_err();
    assert_eq!(err.code(), "generation_finished");
    assert!(
        fx.lib
            .load_meeting(&id)
            .unwrap()
            .translations
            .contains_key("fr")
    );
}

#[test]
fn interruption_while_waiting_to_publish_keeps_the_previous_translation() {
    use broscribe_core::lock::{LibraryLock, LockGuard};
    use std::sync::mpsc::{self, Sender};

    struct HoldAfterReply<'a> {
        root: &'a Path,
        held: Sender<LockGuard>,
        inner: Echo,
    }

    impl LlmProvider for HoldAfterReply<'_> {
        fn id(&self) -> &str {
            "fake"
        }

        fn model(&self) -> Option<&str> {
            None
        }

        fn complete_json(
            &self,
            prompt: &str,
            schema: &Value,
            timeout: Duration,
        ) -> Result<Completion> {
            let reply = self.inner.complete_json(prompt, schema, timeout)?;
            self.held
                .send(LibraryLock::acquire(self.root, LibraryLock::DEFAULT_WAIT)?)
                .unwrap();
            Ok(reply)
        }
    }

    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let (out, lease) = run_job(&fx, &job, &Echo::new());
    out.unwrap();
    lease.release(&fx.lib).unwrap();
    let before = fx.lib.load_meeting(&id).unwrap();

    let job = enqueue(&fx, &id, "es").unwrap();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
    let input = parse_job_input(&lease.claimed_job().input).unwrap();
    let cancelled = &AtomicBool::new(false);
    let (sender, receiver) = mpsc::channel();
    let root = fx.lib.root();
    let provider = HoldAfterReply {
        root,
        held: sender,
        inner: Echo::new(),
    };
    let result = std::thread::scope(|scope| {
        scope.spawn(move || {
            let held = receiver.recv_timeout(Duration::from_secs(3)).unwrap();
            wait_for_queued_writer(root);
            cancelled.store(true, Ordering::SeqCst);
            drop(held);
        });
        translate_published(
            &fx.env(),
            &[&provider],
            &input,
            DEFAULT_TIMEOUT,
            Some(&lease),
            Some(cancelled),
        )
    });
    assert_eq!(result.unwrap_err().code(), "interrupted");
    assert_eq!(fx.lib.load_meeting(&id).unwrap(), before);
    lease.release(&fx.lib).unwrap();
}

#[test]
fn the_user_can_cancel_a_queued_translation_and_edits_are_never_blocked_by_one() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    // One reservation per (meeting, language); another language is separate.
    assert_eq!(enqueue(&fx, &id, "es").unwrap_err().code(), "library_busy");
    enqueue(&fx, &id, "de").unwrap();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let meeting = fx.lib.load_meeting(&id).unwrap();
    queue.check_meeting_idle(&meeting).unwrap();
    let run = queue.get(&job).unwrap().generation_run.unwrap();
    fx.lib
        .write(|tx| queue.cancel_generation(tx, &job, &run))
        .unwrap();
    assert_eq!(
        queue.get(&job).unwrap().error.as_deref(),
        Some(broscribe_core::queue::GENERATION_CANCELLED)
    );
    assert!(crate::worker::WORKER_KINDS.contains(&KIND));
}

#[test]
fn invalid_languages_and_empty_transcripts_are_refused_at_the_request() {
    let fx = Fixture::new();
    let id = basic(&fx);
    for bad in ["", "-h", "--to", "pt_BR", "klingon-"] {
        assert_eq!(
            enqueue(&fx, &id, bad).unwrap_err().code(),
            "invalid_input",
            "{bad:?}"
        );
    }
    let empty = add_meeting(&fx, vec![seg(0, Some(1), 0.0, "  ")]);
    assert_eq!(
        enqueue(&fx, &empty, "es").unwrap_err().code(),
        "invalid_input"
    );
    assert!(
        Queue::open(fx.lib.root())
            .unwrap()
            .list(KIND)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn the_default_provider_is_resolved_once_and_pinned() {
    let registry = ProviderRegistry::builtin().unwrap();
    let mut config = Config::default();
    assert!(resolve_destination_for(&config, &registry, None).is_err());
    config
        .providers
        .insert("openai-http".into(), consented_http());
    config.auto_enrich = AutoEnrich::Off;
    let dest = resolve_destination_for(&config, &registry, None).unwrap();
    assert_eq!(dest.provider, "openai-http");
    assert_eq!(dest.model.as_deref(), Some("synthetic-model"));
    assert!(dest.label.contains("127.0.0.1"), "{}", dest.label);
    assert!(!dest.confirmation.is_empty());
    // The confirmation binds this provider alone.
    let (_, only) = llm_confirmation(&config, &registry, Some("openai-http")).unwrap();
    assert_eq!(dest.confirmation, only);
}

#[test]
fn a_queued_job_checks_consent_when_it_starts() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let secrets = broscribe_platform::fakes::FakeSecretStore::default();
    let meeting = fx.lib.load_meeting(&id).unwrap();
    let input = |confirmation: Option<&str>| {
        json!({
            "meeting_id": id, "lang": "es", "provider": "openai-http",
            "source_fingerprint": source_fingerprint(&meeting),
            "provider_confirmation": confirmation,
        })
    };
    // No provider is enabled: nothing is sent or stored.
    let err =
        run_translate_job(&fx.env(), &input(Some("x")), &fx.input, &secrets, None).unwrap_err();
    assert_eq!(err.code(), "consent_required");
    let mut config = Config::default();
    config
        .providers
        .insert("openai-http".into(), consented_http());
    config.save(&fx.input).unwrap();
    // A job without a confirmed destination, or with a changed one, is a
    // terminal `consent_required`.
    for confirmation in [None, Some("stale-destination")] {
        let err = run_translate_job(&fx.env(), &input(confirmation), &fx.input, &secrets, None)
            .unwrap_err();
        assert_eq!(err.code(), "consent_required", "{confirmation:?}");
    }
    assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());
    for bad in [
        json!({"meeting_id": id, "lang": "pt_BR", "provider": "p", "source_fingerprint": "x"}),
        json!({"meeting_id": id, "lang": "pt-br", "provider": "p", "source_fingerprint": "x"}),
        json!({"meeting_id": id, "lang": "es", "provider": "p", "source_fingerprint": ""}),
        json!({"meeting_id": id, "lang": "es", "source_fingerprint": "x"}),
    ] {
        assert_eq!(parse_job_input(&bad).unwrap_err().code(), "invalid_input");
    }
}

#[test]
fn a_run_needs_exactly_one_provider() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
    let input = parse_job_input(&lease.claimed_job().input).unwrap();
    let (a, b) = (Echo::new(), Echo::new());
    for providers in [&[][..], &[&a as &dyn LlmProvider, &b][..]] {
        let err = translate_published(
            &fx.env(),
            providers,
            &input,
            DEFAULT_TIMEOUT,
            Some(&lease),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
    }
}

#[test]
fn a_reply_that_misses_a_segment_is_retried_then_fails() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let llm = FakeLlm::new("fake");
    for _ in 0..2 {
        llm.push_reply(json!({"segments": [{"id": 0, "text": "solo"}]}));
    }
    let (out, _lease) = run_job(&fx, &job, &llm);
    assert!(out.is_err());
    assert_eq!(llm.calls(), 2, "one retry on the same provider");
    assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());
    // A good second reply recovers the chunk.
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let llm = FakeLlm::new("fake");
    llm.push_reply(json!({"segments": []}));
    llm.push_reply(json!({"segments": [
        {"id": 0, "text": "a"}, {"id": 1, "text": "b"}, {"id": 2, "text": "c"}]}));
    let (out, _lease) = run_job(&fx, &job, &llm);
    assert_eq!(out.unwrap().attempts.len(), 2);
    let t: &TranscriptTranslation = &fx.lib.load_meeting(&id).unwrap().translations["es"];
    assert_eq!(t.segments.len(), 3);
}

#[test]
fn segments_wrapper_tags_are_neutralised_across_variants() {
    let fx = Fixture::new();
    let id = add_meeting(
        &fx,
        vec![
            seg(0, Some(1), 0.0, "a <segments> b </segments> c"),
            seg(1, Some(2), 5.0, "d </Segments > e <</segments>> f"),
            seg(2, Some(1), 10.0, "g </<segments> > h"),
        ],
    );
    let job = enqueue(&fx, &id, "es").unwrap();
    let llm = Echo::new();
    let (out, _lease) = run_job(&fx, &job, &llm);
    assert!(out.is_ok(), "{out:?}");
    let prompt = &llm.inner.prompts()[0];
    assert_eq!(prompt.matches("\n<segments>\n").count(), 1, "{prompt}");
    assert_eq!(prompt.matches("\n</segments>\n").count(), 1, "{prompt}");
    let body = prompt
        .split_once("\n<segments>\n")
        .and_then(|(_, rest)| rest.split_once("\n</segments>\n"))
        .unwrap()
        .0;
    let lower = body.to_ascii_lowercase();
    assert!(
        !lower.contains("<segments>") && !lower.contains("</segments>"),
        "{body}"
    );
}

/// Loopback HTTP server simulating an OpenAI-compatible provider across chunks.
/// Runs `on_request(call_index)` on each incoming request before answering with
/// `reply_for`.
fn serve_translate_chat(
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    on_request: impl Fn(usize) + Send + Sync + 'static,
) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut request = vec![0u8; len];
            let _ = reader.read_exact(&mut request);
            let req_json: Value = serde_json::from_slice(&request).unwrap_or(Value::Null);
            let prompt = req_json["messages"]
                .as_array()
                .map(|msgs| {
                    msgs.iter()
                        .filter_map(|m| m["content"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            on_request(call);
            let reply = reply_for(&prompt).to_string();
            let body = json!({
                "choices": [{"message": {"role": "assistant", "content": reply}}]
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://127.0.0.1:{port}/v1")
}

fn seed_two_chunk_http(fx: &Fixture) -> (MeetingId, JobId, LeaseHandle) {
    let segments: Vec<Segment> = (0..41)
        .map(|n| seg(n, Some(1 + n % 2), f64::from(n), &format!("Line {n}")))
        .collect();
    let id = add_meeting(fx, segments);
    let registry = ProviderRegistry::builtin().unwrap();
    let dest = resolve_destination_for(&Config::load(&fx.input).unwrap(), &registry, None).unwrap();
    let job = fx
        .lib
        .write(|tx| enqueue_translate_request(tx, &id, "es", &dest))
        .unwrap();
    let lease = Queue::open(fx.lib.root())
        .unwrap()
        .claim(&fx.lib, &job, &fx.probe)
        .unwrap()
        .unwrap();
    (id, job, lease)
}

#[test]
fn loopback_http_allows_metadata_edits_and_blocks_consent_or_segment_changes() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn run_rejected(fx: &Fixture) -> (MeetingId, Error) {
        let (id, _job, lease) = seed_two_chunk_http(fx);
        let secrets = broscribe_platform::fakes::FakeSecretStore::default();
        let err = run_translate_job(
            &fx.env(),
            &lease.claimed_job().input,
            &fx.input,
            &secrets,
            Some(&lease),
        )
        .unwrap_err();
        lease.release(&fx.lib).unwrap();
        (id, err)
    }

    // 1. Metadata edits (notes, bookmarks, speaker names) after enqueue and between chunks succeed.
    {
        let fx = Fixture::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let lib_for_hook = fx.lib.clone();
        let mut cfg = Config::default();
        let mut pc = consented_http();
        pc.base_url = Some(serve_translate_chat(calls.clone(), move |call| {
            if call == 0 {
                // Mid-run bookmark & speaker rename between chunk 0 and chunk 1.
                let mid = lib_for_hook.list_meeting_ids().unwrap().pop().unwrap();
                lib_for_hook
                    .write(|tx| {
                        tx.update_meeting(&mid, |m| {
                            m.bookmarks.push(Bookmark {
                                at_s: 2.0,
                                label: Some("Added mid-translation".into()),
                            });
                            m.title = Some("Renamed mid-translation".into());
                            Ok(())
                        })
                        .map(|_| ())
                    })
                    .unwrap();
            }
        }));
        cfg.providers.insert("openai-http".into(), pc);
        cfg.save(&fx.input).unwrap();
        let (id, _job, lease) = seed_two_chunk_http(&fx);
        // Enqueue-time note edit before worker starts.
        fx.lib
            .write(|tx| {
                tx.update_meeting(&id, |m| {
                    m.notes.push(Note {
                        at_s: 1.0,
                        text: "Note added after enqueue".into(),
                    });
                    Ok(())
                })
                .map(|_| ())
            })
            .unwrap();
        let secrets = broscribe_platform::fakes::FakeSecretStore::default();
        let out = run_translate_job(
            &fx.env(),
            &lease.claimed_job().input,
            &fx.input,
            &secrets,
            Some(&lease),
        )
        .unwrap();
        lease.release(&fx.lib).unwrap();
        assert_eq!(out.chunks, 2);
        assert_eq!(out.segments, 41);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            fx.lib.load_meeting(&id).unwrap().translations["es"]
                .segments
                .len(),
            41
        );
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
    }

    // 2. Consent/model change after chunk 1 aborts before chunk 2 is sent.
    {
        let fx = Fixture::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let data_dir = fx.input.clone();
        let mut cfg = Config::default();
        let mut pc = consented_http();
        pc.base_url = Some(serve_translate_chat(calls.clone(), move |call| {
            if call == 0 {
                Config::update(&data_dir, |c| {
                    c.providers.get_mut("openai-http").unwrap().model =
                        Some("changed-model".into());
                    Ok(())
                })
                .unwrap();
            }
        }));
        cfg.providers.insert("openai-http".into(), pc);
        cfg.save(&fx.input).unwrap();
        let (id, err) = run_rejected(&fx);
        assert_eq!(err.code(), "consent_required");
        assert!(
            matches!(
                err,
                Error::ConsentRequired(ref msg)
                    if msg == broscribe_core::publication::PROVIDER_APPROVAL_CHANGED
            ),
            "{err}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());
    }

    // 3. Segment edit after chunk 1 aborts before chunk 2 with stale translation message.
    {
        let fx = Fixture::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let lib_for_hook = fx.lib.clone();
        let mut cfg = Config::default();
        let mut pc = consented_http();
        pc.base_url = Some(serve_translate_chat(calls.clone(), move |call| {
            if call == 0 {
                let mid = lib_for_hook.list_meeting_ids().unwrap().pop().unwrap();
                lib_for_hook
                    .write(|tx| {
                        tx.update_meeting(&mid, |m| {
                            m.segments[0].text = "Edited between chunks".into();
                            Ok(())
                        })
                        .map(|_| ())
                    })
                    .unwrap();
            }
        }));
        cfg.providers.insert("openai-http".into(), pc);
        cfg.save(&fx.input).unwrap();
        let (id, err) = run_rejected(&fx);
        assert_eq!(err.code(), "stale_transcript");
        assert_eq!(
            err.to_string(),
            broscribe_core::publication::TRANSLATION_TRANSCRIPT_CHANGED
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(fx.lib.load_meeting(&id).unwrap().translations.is_empty());
    }
}

#[test]
fn retry_after_reprocessing_cannot_complete_a_removed_translation() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let run = queue.get(&job).unwrap().generation_run.unwrap();
    // Publication wrote the receipt before the index failure. Reprocessing
    // then replaced the transcript and removed the language entry.
    fx.lib
        .write(|tx| {
            tx.update_meeting(&id, |meeting| {
                meeting
                    .published_generation_runs
                    .insert(job.to_string(), run);
                meeting.translations.clear();
                Ok(())
            })
        })
        .unwrap();
    let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
    let err = run_translate_job(
        &fx.env(),
        &lease.claimed_job().input,
        &fx.input,
        &broscribe_platform::fakes::FakeSecretStore::default(),
        Some(&lease),
    )
    .unwrap_err();
    assert_eq!(err.code(), "stale_transcript");
    lease.fail_terminal(&fx.lib, err.to_string()).unwrap();
    lease.release(&fx.lib).unwrap();
    assert_eq!(queue.get(&job).unwrap().state, JobState::Failed);
    let activity = broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
    let row = activity
        .items
        .iter()
        .find(|row| row.id == job.as_str())
        .unwrap();
    assert!(
        row.actions
            .iter()
            .all(|action| action.verb != broscribe_core::activity::ActivityVerb::Retry)
    );
}

#[test]
fn published_translation_completes_index_repair_on_retry_without_re_calling_provider() {
    let fx = Fixture::new();
    let id = basic(&fx);
    let job = enqueue(&fx, &id, "es").unwrap();
    let queue = Queue::open(fx.lib.root()).unwrap();
    let queued = queue.get(&job).unwrap();
    let expected_run = queued.generation_run.clone().unwrap();

    // Back up the valid SQLite index (including WAL/SHM files) and corrupt
    // its header while keeping `broscribe.sqlite` a regular file, so canonical
    // `save_meeting` lands in `meeting.json` while `Index::open` fails during
    // `publish`.
    let index_path = Index::path(fx.lib.root());
    let index_files: Vec<_> = [
        "broscribe.sqlite",
        "broscribe.sqlite-wal",
        "broscribe.sqlite-shm",
    ]
    .into_iter()
    .map(|name| {
        let p = index_path.with_file_name(name);
        let bytes = std::fs::read(&p).ok();
        (p, bytes)
    })
    .collect();
    for (p, _) in &index_files[1..] {
        let _ = std::fs::remove_file(p);
    }
    std::fs::write(&index_path, b"not-a-sqlite-db").unwrap();

    let llm = Echo::new();
    let (out1, lease1) = run_job(&fx, &job, &llm);
    assert!(out1.is_err());
    assert_eq!(llm.inner.prompts().len(), 1);
    lease1
        .fail(&fx.lib, "simulated index update failure")
        .unwrap();
    lease1.release(&fx.lib).unwrap();

    let after_fail = fx.lib.load_meeting(&id).unwrap();
    assert!(after_fail.translations.contains_key("es"));
    assert_eq!(
        after_fail.published_generation_runs.get(job.as_str()),
        Some(&expected_run)
    );
    assert_eq!(queue.get(&job).unwrap().state, JobState::Failed);

    // Restore the index (behind the newly saved translation, still listed in
    // `.index/pending.json`) and claim the failed retryable job immediately.
    // Both provider settings files are unreadable. The retry still repairs
    // the index locally and finishes without calling a provider.
    for (p, bytes) in &index_files {
        match bytes {
            Some(data) => std::fs::write(p, data).unwrap(),
            None => {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    assert!(!Index::health(fx.lib.root()).unwrap().is_current());
    std::fs::write(fx.input.join("config.toml"), b"[").unwrap();
    std::fs::write(fx.input.join("models.toml"), b"[").unwrap();
    let secrets = broscribe_platform::fakes::FakeSecretStore::default();
    let lease2 = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
    let inp2 = parse_job_input(&lease2.claimed_job().input).unwrap();
    #[cfg(debug_assertions)]
    broscribe_core::library::reset_read_counters();
    let out2 = run_translate_job(
        &fx.env(),
        &lease2.claimed_job().input,
        &fx.input,
        &secrets,
        Some(&lease2),
    )
    .unwrap();
    #[cfg(debug_assertions)]
    assert_eq!(broscribe_core::library::transcript_reads().1, 0);
    lease2.release(&fx.lib).unwrap();

    assert_eq!(out2.chunks, 0);
    assert_eq!(out2.segments, 3);
    assert_eq!(out2.provider, inp2.provider);
    assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
    assert!(Index::health(fx.lib.root()).unwrap().is_current());
}

#[test]
fn truncated_translation_reply_preserves_second_try_while_content_filter_stays_permanent() {
    struct TruncateOnce {
        failed_once: std::sync::atomic::AtomicBool,
        calls: std::sync::atomic::AtomicUsize,
        permanent_filter: bool,
    }
    impl LlmProvider for TruncateOnce {
        fn id(&self) -> &str {
            "fake"
        }
        fn model(&self) -> Option<&str> {
            None
        }
        fn complete_json(&self, prompt: &str, _schema: &Value, _t: Duration) -> Result<Completion> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.permanent_filter {
                return Err(Error::Inference(format!(
                    "fake: {}",
                    broscribe_models::llm::ABNORMAL_FINISH_MARKER
                )));
            }
            if !self.failed_once.swap(true, Ordering::SeqCst) {
                return Err(broscribe_models::llm::truncated_reply_error("fake"));
            }
            Ok(Completion {
                value: reply_for(prompt),
                reported_model: None,
            })
        }
    }

    let fx = Fixture::new();
    let id = basic(&fx);

    // 1. A truncated reply on a translation request gets its second attempt and succeeds.
    let job = enqueue(&fx, &id, "es").unwrap();
    let llm = TruncateOnce {
        failed_once: std::sync::atomic::AtomicBool::new(false),
        calls: std::sync::atomic::AtomicUsize::new(0),
        permanent_filter: false,
    };
    let (res, lease) = run_job(&fx, &job, &llm);
    let out = res.unwrap();
    lease.release(&fx.lib).unwrap();
    assert_eq!(llm.calls.load(Ordering::SeqCst), 2);
    assert_eq!(out.segments, 3);
    assert!(
        fx.lib
            .load_meeting(&id)
            .unwrap()
            .translations
            .contains_key("es")
    );

    // 2. Abnormal/filtered completion remains permanent (1 call, nothing published).
    let job2 = enqueue(&fx, &id, "fr").unwrap();
    let filtered = TruncateOnce {
        failed_once: std::sync::atomic::AtomicBool::new(false),
        calls: std::sync::atomic::AtomicUsize::new(0),
        permanent_filter: true,
    };
    let (res2, lease2) = run_job(&fx, &job2, &filtered);
    assert!(res2.is_err());
    lease2.release(&fx.lib).unwrap();
    assert_eq!(filtered.calls.load(Ordering::SeqCst), 1);
    assert!(
        !fx.lib
            .load_meeting(&id)
            .unwrap()
            .translations
            .contains_key("fr")
    );
}
