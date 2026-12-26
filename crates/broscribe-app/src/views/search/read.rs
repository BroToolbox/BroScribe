//! Read bounded result pages off the UI thread. The CLI owns embedding
//! consent and the decision to fall back to keyword search.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_core::index::{
    CURSOR_MISMATCH, CURSOR_STALE, CatalogCursor, CatalogPage, CursorRequest, GeneratedHit,
    INVALID_CURSOR, Index, IndexDatabase, MAX_PAGE_SIZE, MeetingHit, PageCursor, PersonSearchHit,
    SearchMode, SearchQuery,
};
use broscribe_core::{Error, Library, MeetingId, SpeakerId};
use chrono::{DateTime, FixedOffset};
use serde::Deserialize;

use crate::i18n::{self, Key, Locale};
use crate::jobs::{ChildKind, CliRunner, core_user_text_in};
use crate::ui::format::voice_words_in;
use crate::views::library::pages::{SearchCause, transcript_command};

pub(super) const PAGE_SIZE: usize = 50;
const STALE_RESTARTS: usize = 2;

#[derive(Clone, Default)]
enum PageAfter<T> {
    #[default]
    First,
    After(T),
    Done,
}

impl<T> From<Option<T>> for PageAfter<T> {
    fn from(cursor: Option<T>) -> Self {
        cursor.map_or(Self::Done, Self::After)
    }
}

#[derive(Clone, Default)]
pub(super) struct Cursors {
    meetings: PageAfter<PageCursor>,
    people: PageAfter<CatalogCursor>,
    tags: PageAfter<CatalogCursor>,
    generated: PageAfter<CatalogCursor>,
    moments: PageAfter<String>,
}

impl Cursors {
    pub fn has_more(&self, include_moments: bool) -> bool {
        !matches!(self.meetings, PageAfter::Done)
            || !matches!(self.people, PageAfter::Done)
            || !matches!(self.tags, PageAfter::Done)
            || !matches!(self.generated, PageAfter::Done)
            || (include_moments && !matches!(self.moments, PageAfter::Done))
    }

    fn done() -> Self {
        Self {
            meetings: PageAfter::Done,
            people: PageAfter::Done,
            tags: PageAfter::Done,
            generated: PageAfter::Done,
            moments: PageAfter::Done,
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct Moment {
    pub meeting_id: MeetingId,
    pub meeting_title: Option<String>,
    pub started_at: DateTime<FixedOffset>,
    pub segment_id: u32,
    pub speaker_id: Option<SpeakerId>,
    pub speaker_name: String,
    pub speaker_display_name: Option<String>,
    pub start: f64,
    pub snippet: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum MatchMode {
    Hybrid,
    Semantic,
    /// The user asked for keywords only.
    KeywordsOnly,
    /// Why the search couldn't use meaning.
    Keyword(Key),
}

impl MatchMode {
    fn from_reply(mode: SearchMode, note: Option<&str>) -> Self {
        match mode {
            SearchMode::Hybrid => Self::Hybrid,
            SearchMode::Semantic => Self::Semantic,
            SearchMode::Keyword if note.is_none() => Self::KeywordsOnly,
            SearchMode::Keyword => Self::Keyword(match note {
                Some(note) if note.contains("no text vectors yet") => Key::SearchNeedsIndex,
                Some(
                    "keyword search only: semantic search is unavailable (semantic search is turned off)",
                ) => Key::SearchDisabled,
                Some(note) if note.contains("model is configured") => Key::SearchDisabled,
                Some(note) if note.contains("is not enabled; enable it") => Key::SearchNeedsConsent,
                Some(note) if note.contains("model missing") || note.contains("not installed") => {
                    Key::SearchNeedsDownload
                }
                Some(note) if note.contains("could not embed the query") => Key::SearchModelFailed,
                _ => Key::SearchUnavailable,
            }),
        }
    }
}

#[derive(Deserialize)]
struct TranscriptPage {
    mode: SearchMode,
    note: Option<String>,
    results: Vec<Moment>,
    next_cursor: Option<String>,
}

pub(super) struct Batch {
    pub meetings: Vec<MeetingHit>,
    pub people: Vec<PersonSearchHit>,
    pub tags: Vec<(String, u32)>,
    pub generated: Vec<GeneratedHit>,
    pub moments: Vec<Moment>,
    pub mode: Option<MatchMode>,
    pub transcript_error: Option<SearchCause>,
    /// The index can miss a text ([`Index::generated_incomplete`]).
    pub incomplete: bool,
    pub cursors: Cursors,
    pub replace: bool,
}

impl Batch {
    fn new(cursors: Cursors, replace: bool) -> Self {
        Self {
            meetings: Vec::new(),
            people: Vec::new(),
            tags: Vec::new(),
            generated: Vec::new(),
            moments: Vec::new(),
            mode: None,
            transcript_error: None,
            incomplete: false,
            cursors,
            replace,
        }
    }

    fn is_empty(&self) -> bool {
        self.meetings.is_empty()
            && self.people.is_empty()
            && self.tags.is_empty()
            && self.generated.is_empty()
            && self.moments.is_empty()
    }
}

pub(super) enum ReadError {
    Stale,
    Cancelled,
    Failed(IndexFailure),
}

pub(super) enum IndexFailure {
    Core(Error),
    Message(Key),
}

impl IndexFailure {
    pub(super) fn user_text_in(&self, locale: Locale) -> String {
        match self {
            Self::Core(error) => core_user_text_in(locale, error),
            Self::Message(key) => i18n::t_in(locale, *key).to_owned(),
        }
    }
}

fn index_error(error: Error) -> ReadError {
    if is_cursor_error(error.code()) {
        ReadError::Stale
    } else {
        ReadError::Failed(IndexFailure::Core(error))
    }
}

fn is_cursor_error(code: &str) -> bool {
    matches!(code, CURSOR_STALE | CURSOR_MISMATCH | INVALID_CURSOR)
}

#[derive(Clone)]
pub(super) struct Read {
    pub query: String,
    pub cursors: Cursors,
    pub replace: bool,
    /// Pages of every list but Moments to read, and Moments to read.
    pub pages: usize,
    pub moments: usize,
    /// What the presented list already holds of each: a continuation whose
    /// cursor went stale reads these again too.
    pub listed_pages: usize,
    pub listed_moments: usize,
    pub keywords_only: bool,
    pub locale: Locale,
    pub cancel: Arc<AtomicBool>,
}

impl Read {
    pub fn run(mut self, lib: &Library, cli: &CliRunner) -> Result<Batch, ReadError> {
        self.check_cancelled()?;
        let index = match Index::open_readonly(lib.root()) {
            Ok(index) => index.with_voice_words(voice_words_in(self.locale)),
            Err(error @ Error::NotFound(_)) => {
                let database = self.check_index_health(lib)?;
                if database == IndexDatabase::NotNeeded {
                    return Ok(Batch::new(Cursors::done(), true));
                }
                return Err(index_error(error));
            }
            Err(error) => return Err(index_error(error)),
        };
        for _ in 0..=STALE_RESTARTS {
            match self.collect(&index, cli) {
                Ok(mut batch) => {
                    batch.incomplete = index.generated_incomplete().map_err(index_error)?;
                    // An index with pending repairs can still serve matches.
                    // Check its health before calling a complete read empty.
                    if batch.is_empty() {
                        self.check_index_health(lib)?;
                    }
                    return Ok(batch);
                }
                Err(ReadError::Stale) => {
                    self.cursors = Cursors::default();
                    if !self.replace {
                        self.replace = true;
                        self.pages += self.listed_pages;
                        self.moments = (self.moments + self.listed_moments).max(PAGE_SIZE);
                    }
                }
                result => return result,
            }
        }
        Err(ReadError::Failed(IndexFailure::Message(
            Key::SearchLibraryChanged,
        )))
    }

    fn check_index_health(&self, lib: &Library) -> Result<IndexDatabase, ReadError> {
        let health = Index::health_for(lib).map_err(index_error)?;
        self.check_cancelled()?;
        if health.meetings_and_people_current() {
            return Ok(health.database);
        }
        let reason = match health.database {
            IndexDatabase::Missing => Key::SearchIndexMissing,
            _ => Key::SearchIndexRepair,
        };
        Err(ReadError::Failed(IndexFailure::Message(reason)))
    }

    /// Every list but Moments, to show while the transcripts are searched.
    /// [`Self::run`] reads them again and reports what fails.
    pub fn local(&self, lib: &Library) -> Option<Batch> {
        let index = Index::open_readonly(lib.root()).ok()?;
        let index = index.with_voice_words(voice_words_in(self.locale));
        self.local_lists(&index, &self.search_query()).ok()
    }

    fn search_query(&self) -> SearchQuery {
        SearchQuery {
            text: Some(self.query.clone()),
            prefix: true,
            ..SearchQuery::default()
        }
    }

    fn local_lists(&self, index: &Index, query: &SearchQuery) -> Result<Batch, ReadError> {
        let mut batch = Batch::new(self.cursors.clone(), self.replace);
        batch.people = self.catalog_pages(&mut batch.cursors.people, self.pages, |after| {
            index.search_people_page(&self.query, PAGE_SIZE, after)
        })?;
        batch.tags = self.catalog_pages(&mut batch.cursors.tags, self.pages, |after| {
            index.search_tags_page(&self.query, PAGE_SIZE, after)
        })?;
        batch.generated =
            self.catalog_pages(&mut batch.cursors.generated, self.pages, |after| {
                index.search_generated_page(&self.query, PAGE_SIZE, after)
            })?;
        for _ in 0..self.pages {
            self.check_cancelled()?;
            let after = match &batch.cursors.meetings {
                PageAfter::Done => break,
                PageAfter::First => None,
                PageAfter::After(cursor) => Some(cursor.clone()),
            };
            let page = index
                .search_meetings_page(
                    query,
                    &CursorRequest {
                        page_size: PAGE_SIZE,
                        after,
                        anchor: None,
                    },
                )
                .map_err(index_error)?;
            batch.meetings.extend(page.items);
            batch.cursors.meetings = page.next_cursor.into();
        }
        Ok(batch)
    }

    fn collect(&self, index: &Index, cli: &CliRunner) -> Result<Batch, ReadError> {
        let query = self.search_query();
        let mut batch = self.local_lists(index, &query)?;
        let mut left = self.moments;
        while left > 0 {
            self.check_cancelled()?;
            let after = match &batch.cursors.moments {
                PageAfter::Done => break,
                PageAfter::First => None,
                PageAfter::After(cursor) => Some(cursor.as_str()),
            };
            // Each page is a process: read as many rows as one may return.
            let size = left.min(MAX_PAGE_SIZE);
            left -= size;
            let reply = match self.transcript_page(cli, &query, size, after) {
                Ok(reply) => reply,
                Err(SearchCause::Command(error)) if error.code == "cancelled" => {
                    return Err(ReadError::Cancelled);
                }
                Err(SearchCause::Command(error)) if is_cursor_error(&error.code) => {
                    return Err(ReadError::Stale);
                }
                Err(error) => {
                    batch.transcript_error = Some(error);
                    break;
                }
            };
            batch.mode = Some(MatchMode::from_reply(reply.mode, reply.note.as_deref()));
            batch.moments.extend(reply.results);
            batch.cursors.moments = reply.next_cursor.into();
        }
        self.check_cancelled()?;
        Ok(batch)
    }

    fn catalog_pages<T>(
        &self,
        cursor: &mut PageAfter<CatalogCursor>,
        count: usize,
        mut read_page: impl FnMut(Option<&CatalogCursor>) -> broscribe_core::Result<CatalogPage<T>>,
    ) -> Result<Vec<T>, ReadError> {
        let mut results = Vec::new();
        for _ in 0..count {
            self.check_cancelled()?;
            let after = match cursor {
                PageAfter::Done => break,
                PageAfter::First => None,
                PageAfter::After(cursor) => Some(&*cursor),
            };
            let page = read_page(after).map_err(index_error)?;
            results.extend(page.items);
            *cursor = page.next_cursor.into();
        }
        Ok(results)
    }

    fn transcript_page(
        &self,
        cli: &CliRunner,
        query: &SearchQuery,
        size: usize,
        after: Option<&str>,
    ) -> Result<TranscriptPage, SearchCause> {
        let (args, stdin) = transcript_command(query, self.keywords_only, size, after);
        let value = cli
            .run_blocking_cancellable_stdin(&args, ChildKind::Command, stdin, self.cancel.clone())
            .map_err(SearchCause::Command)?;
        serde_json::from_value(value).map_err(|_| SearchCause::Label(Key::LibrarySearchUnreadable))
    }

    fn check_cancelled(&self) -> Result<(), ReadError> {
        if self.cancel.load(Ordering::SeqCst) {
            Err(ReadError::Cancelled)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::PersonId;
    use broscribe_core::schema::{Meeting, Person, Source, now};
    use std::collections::HashSet;

    #[test]
    fn an_empty_search_requires_a_current_index() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("library")).unwrap();
        let cli = crate::test_support::fake_runner(library.root().into(), |_, _| {
            Ok(serde_json::json!({"mode": "keyword", "results": []}))
        });
        let read = |cursors, replace| {
            Read {
                query: "orbit".into(),
                cursors,
                replace,
                pages: 1,
                moments: PAGE_SIZE,
                listed_pages: 0,
                listed_moments: 0,
                keywords_only: false,
                locale: Locale::EnUs,
                cancel: Arc::new(AtomicBool::new(false)),
            }
            .run(&library, &cli)
        };
        let first = || read(Cursors::default(), true);
        assert!(first().is_ok_and(|batch| batch.is_empty()));

        let meeting = Meeting::new(MeetingId::random(), Source::Import, now());
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let healthy = first().ok().unwrap();
        assert!(healthy.is_empty() && healthy.transcript_error.is_none());

        // An interrupted manual action edit cannot affect meeting or people matches.
        let pending = library.root().join(".index/pending.json");
        std::fs::write(&pending, r#"{"manual_actions":true}"#).unwrap();
        assert!(first().is_ok_and(|batch| batch.is_empty()));
        std::fs::remove_file(pending).unwrap();

        let mut changed = meeting;
        changed.title = Some("Orbit planning".into());
        library.write(|tx| tx.save_meeting(&changed)).unwrap();
        assert!(matches!(
            first(),
            Err(ReadError::Failed(IndexFailure::Message(
                Key::SearchIndexRepair
            )))
        ));
        assert!(matches!(
            read(healthy.cursors, false),
            Err(ReadError::Failed(IndexFailure::Message(
                Key::SearchIndexRepair
            )))
        ));

        let index = Index::path(library.root());
        std::fs::remove_file(&index).unwrap();
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = index.as_os_str().to_os_string();
            sidecar.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(sidecar));
        }
        assert!(matches!(
            first(),
            Err(ReadError::Failed(IndexFailure::Message(
                Key::SearchIndexMissing
            )))
        ));
        assert!(library.load_meeting(&changed.id).is_ok());
    }

    /// Search knows the words of a voice without a name apart from the
    /// catalogues: what each language writes must be found.
    #[test]
    fn each_language_finds_a_voice_by_the_words_it_writes() {
        use broscribe_core::index::GeneratedKind;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("library")).unwrap();
        let mut meeting = Meeting::new(MeetingId::random(), Source::Import, now());
        for (number, track) in [(2, "system"), (4, "mic")] {
            let voice = SpeakerId::new(number).unwrap();
            let speaker = broscribe_core::schema::Speaker::new(voice, track);
            meeting.speakers.push(speaker);
        }
        meeting.enrichment = Some(
            serde_json::from_value(serde_json::json!({
                "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                "summary": "{{S2}} met {{S4}}"
            }))
            .unwrap(),
        );
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        for locale in Locale::ALL {
            let words = voice_words_in(locale);
            let voice = words.voice.replace("{number}", "2");
            let numbered = words.voice.replace("{number}", "4");
            let numbered = i18n::fmt_in(locale, Key::MeetingVoiceMic, &[("voice", &numbered)]);
            let written = format!("{voice} met {}", words.microphone);
            let index = Index::open_readonly(library.root()).unwrap();
            let index = index.with_voice_words(words.clone());
            for query in [&voice, &words.microphone, &numbered, &written] {
                let hits = index
                    .search_generated(&[GeneratedKind::Summary], query, false, None)
                    .unwrap();
                assert_eq!(hits.len(), 1, "{query}");
                assert_eq!(hits[0].snippet.replace("**", ""), written);
            }
        }
    }

    #[test]
    fn reruns_stale_meeting_pages_at_the_requested_depth() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("library")).unwrap();
        let add = |number| {
            let id = MeetingId::parse(&format!("m-{number:06x}")).unwrap();
            let mut meeting = Meeting::new(id, Source::Import, now());
            meeting.title = Some("Orbit review".into());
            broscribe_core::ops::with_index(&library, |tx, index| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        };
        for number in 0..=PAGE_SIZE {
            add(number);
        }
        let cli = crate::test_support::runner(dir.path().join("no-cli"), library.root().into());
        let read = |cursors, listed_pages, replace| Read {
            query: "orbit".into(),
            cursors,
            replace,
            pages: 1,
            moments: PAGE_SIZE,
            listed_pages,
            listed_moments: 0,
            keywords_only: false,
            locale: Locale::EnUs,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let first = read(Cursors::default(), 0, true)
            .run(&library, &cli)
            .ok()
            .unwrap();
        assert_eq!(first.meetings.len(), PAGE_SIZE);
        assert!(first.transcript_error.is_some());
        add(PAGE_SIZE + 1);
        let second = read(first.cursors, 1, false)
            .run(&library, &cli)
            .ok()
            .unwrap();
        assert!(second.replace);
        let meetings: HashSet<_> = second.meetings.iter().map(|hit| &hit.meeting_id).collect();
        assert_eq!(meetings.len(), second.meetings.len());
        assert_eq!(meetings.len(), PAGE_SIZE + 2);
    }

    #[test]
    fn catalog_pages_continue_without_transcripts_and_check_cancellation_between_pages() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("library")).unwrap();
        let mut meeting = Meeting::new(MeetingId::random(), Source::Import, now());
        meeting.tags = (0..=PAGE_SIZE).map(|n| format!("Orbit {n:03}")).collect();
        for n in 0..=PAGE_SIZE {
            let result = serde_json::json!({
                "template_id": format!("t{n:03}"), "template_name": "Recap",
                "instructions_sha256": "00", "provider": "agent-a",
                "created_at": "2026-11-15T00:00:00Z", "markdown": "Orbit budget"
            });
            meeting.set_template_result(serde_json::from_value(result).unwrap());
        }
        broscribe_core::ops::with_index(&library, |tx, index| {
            for n in 0..=PAGE_SIZE {
                let person = Person::new(PersonId::random(), format!("Orbit {n:03}"));
                tx.save_person(&person)?;
                index.upsert_person(tx, &person)?;
            }
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let cli = crate::test_support::fake_runner(library.root().into(), |_, _| {
            Ok(serde_json::json!({"unexpected": "/synthetic/private/path"}))
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let read = |cursors, replace, moments| Read {
            query: "orbit".into(),
            cursors,
            replace,
            pages: 1,
            moments,
            listed_pages: 0,
            listed_moments: 0,
            keywords_only: false,
            locale: Locale::EnUs,
            cancel: cancel.clone(),
        };
        let first = read(Cursors::default(), true, PAGE_SIZE)
            .run(&library, &cli)
            .ok()
            .unwrap();
        assert_eq!(first.people.len(), PAGE_SIZE);
        assert_eq!(first.tags.len(), PAGE_SIZE);
        assert_eq!(first.generated.len(), PAGE_SIZE);
        let failure = first.transcript_error.unwrap();
        for locale in [Locale::EnUs, Locale::FrFr, Locale::PtBr] {
            assert_eq!(
                failure.user_text_in(locale),
                i18n::t_in(locale, Key::LibrarySearchUnreadable)
            );
        }
        assert!(first.cursors.has_more(false));
        let next = read(first.cursors, false, 0)
            .run(&library, &cli)
            .ok()
            .unwrap();
        assert!(!next.replace);
        assert_eq!(next.people[0].name, format!("Orbit {PAGE_SIZE:03}"));
        assert_eq!(next.tags, [(format!("Orbit {PAGE_SIZE:03}"), 1)]);
        let last = format!("t{PAGE_SIZE:03}");
        assert_eq!(next.generated.len(), 1);
        assert_eq!(next.generated[0].template_id, Some(last));
        assert!(!next.cursors.has_more(false));

        let index = Index::open_readonly(library.root()).unwrap();
        for page_people in [true, false] {
            cancel.store(false, Ordering::SeqCst);
            let mut calls = 0;
            let stopped = read(Cursors::default(), true, PAGE_SIZE).catalog_pages(
                &mut PageAfter::First,
                2,
                |after| {
                    let next_cursor = if page_people {
                        index
                            .search_people_page("orbit", PAGE_SIZE, after)?
                            .next_cursor
                    } else {
                        index
                            .search_tags_page("orbit", PAGE_SIZE, after)?
                            .next_cursor
                    };
                    assert!(next_cursor.is_some());
                    calls += 1;
                    cancel.store(true, Ordering::SeqCst);
                    Ok(CatalogPage {
                        items: vec![()],
                        next_cursor,
                    })
                },
            );
            assert!(matches!(stopped, Err(ReadError::Cancelled)));
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn transcript_fallback_reasons_are_safe() {
        for (reason, key) in [
            (
                "semantic search is unavailable (semantic search is turned off)",
                Key::SearchDisabled,
            ),
            (
                "no text vectors yet (run `broscribe index rebuild`)",
                Key::SearchNeedsIndex,
            ),
            (
                "semantic search is unavailable (provider example is not enabled; enable it and accept its consent text first)",
                Key::SearchNeedsConsent,
            ),
            (
                "semantic search is unavailable (model missing: /private/data)",
                Key::SearchNeedsDownload,
            ),
            (
                "the text model could not embed the query (/private/data)",
                Key::SearchModelFailed,
            ),
            (
                "unexpected service response (/private/data)",
                Key::SearchUnavailable,
            ),
        ] {
            let note = format!("keyword search only: {reason}");
            assert_eq!(
                MatchMode::from_reply(SearchMode::Keyword, Some(&note)),
                MatchMode::Keyword(key)
            );
        }
    }
}
