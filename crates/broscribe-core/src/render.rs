//! Markdown files: rendered `meeting.md` and `person.md` (frontmatter + notes).

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::schema::{
    ActionStatus, Handling, Meeting, ModelsUsed, Person, RecordingState, RetentionOverride, Source,
    TemplateResult,
};
use crate::{Error, PersonId, Result, SpeakerId};

/// People by ID, for naming speakers when rendering.
#[derive(Clone, Debug, Default)]
pub struct PeopleLookup {
    people: HashMap<PersonId, Person>,
}

impl PeopleLookup {
    pub fn new(people: impl IntoIterator<Item = Person>) -> Self {
        Self {
            people: people.into_iter().map(|p| (p.id.clone(), p)).collect(),
        }
    }

    pub fn get(&self, id: &PersonId) -> Option<&Person> {
        self.people.get(id)
    }

    /// The loaded profiles, in no order.
    pub fn iter(&self) -> impl Iterator<Item = &Person> {
        self.people.values()
    }

    /// The person's name; "Me" for the self person without a name.
    pub fn display_name(&self, id: &PersonId) -> Option<&str> {
        let p = self.people.get(id)?;
        if !p.name.trim().is_empty() {
            Some(p.name.as_str())
        } else if p.is_self {
            Some("Me")
        } else {
            None
        }
    }
}

/// Name shown for a speaker: its effective speaker's (a grouped member
/// shows as its group's kept speaker) named person, else
/// [`unnamed_speaker_label`].
pub fn speaker_label(
    meeting: &Meeting,
    speaker: Option<SpeakerId>,
    people: &PeopleLookup,
) -> String {
    speaker_label_as(meeting, speaker, people, NameStyle::Raw)
}

/// Render a speaker reference with the vocabulary and escaping of its output format.
pub fn speaker_label_as(
    meeting: &Meeting,
    speaker: Option<SpeakerId>,
    people: &PeopleLookup,
    style: NameStyle,
) -> String {
    if !meeting.import_kind.is_meeting() {
        return String::new();
    }
    let Some(id) = speaker else {
        return "Unknown".to_owned();
    };
    let id = crate::ops::effective_speaker(meeting, id);
    meeting
        .speaker(id)
        .and_then(|s| s.named_person())
        .and_then(|p| people.display_name(p))
        .map_or_else(
            || {
                if matches!(style, NameStyle::Json | NameStyle::JsonMarkdown) {
                    machine_unnamed_speaker_label(Some(id), is_unnamed_microphone(meeting, id))
                } else if style == NameStyle::Token {
                    voice_token(&id.number().to_string(), is_unnamed_microphone(meeting, id))
                } else {
                    unnamed_speaker_label(meeting, id)
                }
            },
            |name| style.apply(name),
        )
}

pub(crate) fn machine_unnamed_speaker_label(id: Option<SpeakerId>, microphone: bool) -> String {
    if microphone {
        "Unknown (mic)".to_owned()
    } else {
        id.map_or_else(
            || "Unknown".to_owned(),
            |id| format!("Speaker {}", id.number()),
        )
    }
}

/// Display name of a numbered voice before it has a person's name.
pub fn voice_label(number: u32) -> String {
    unnamed_voice_label(Some(number), false)
}

fn unnamed_voice_label(number: Option<u32>, microphone: bool) -> String {
    let mut label = number.map_or_else(|| "Unknown".to_owned(), |number| format!("Voice {number}"));
    if microphone {
        label.push_str(" (mic)");
    }
    label
}

/// Display the numbered source of an unnamed microphone label in human-readable text.
/// Keep the underlying label available for indexed data and machine output.
pub fn display_speaker_label(label: &str, unnamed: Option<SpeakerId>, style: NameStyle) -> String {
    match unnamed {
        Some(id) if label == "Unknown (mic)" => unnamed_voice_label(Some(id.number()), true),
        _ => style.apply(label),
    }
}

/// Around a [`voice_token`]. Private use: a letter for the full-text index, but
/// of no word anyone types.
pub(crate) const VOICE_MARK: char = '\u{E000}';

/// Voice `number` without a name as the index stores it: one word that belongs
/// to no language. [`VoiceWords`] writes it for the reader.
pub(crate) fn voice_token(number: &str, microphone: bool) -> String {
    let kind = if microphone { "m" } else { "" };
    format!("{VOICE_MARK}{kind}{number}{VOICE_MARK}")
}

/// How the reader's language writes a voice without a name; `{number}` stands
/// for its number.
#[derive(Clone, Debug)]
pub struct VoiceWords {
    pub voice: String,
    pub microphone: String,
}

impl Default for VoiceWords {
    fn default() -> Self {
        Self {
            voice: "Voice {number}".into(),
            microphone: "Unknown (mic)".into(),
        }
    }
}

impl VoiceWords {
    /// `text` with each [`voice_token`] in these words.
    pub(crate) fn expand(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some((before, after)) = rest.split_once(VOICE_MARK) {
            out.push_str(before);
            let voice = after.split_once(VOICE_MARK).and_then(|(token, tail)| {
                let (words, number) = match token.strip_prefix('m') {
                    Some(number) => (&self.microphone, number),
                    None => (&self.voice, token),
                };
                number.parse::<u32>().ok()?;
                Some((words.replace("{number}", number), tail))
            });
            rest = match voice {
                Some((label, tail)) => {
                    out.push_str(&label);
                    tail
                }
                // The user's own text can hold the character.
                None => {
                    out.push(VOICE_MARK);
                    after
                }
            };
        }
        out.push_str(rest);
        out
    }
}

/// Label of shown speaker `id` when it has no named person: `Unknown (mic)`
/// for the paired microphone track outside room setups (`hybrid_room`,
/// `in_person`), else `Voice N`.
pub fn unnamed_speaker_label(meeting: &Meeting, id: SpeakerId) -> String {
    if is_unnamed_microphone(meeting, id) {
        unnamed_voice_label(None, true)
    } else {
        voice_label(id.number())
    }
}

/// Whether to include the microphone qualifier when displaying an unnamed voice.
pub fn is_unnamed_microphone(meeting: &Meeting, id: SpeakerId) -> bool {
    meeting.speaker(id).is_some_and(|s| s.track == "mic")
        && !matches!(meeting.setup.as_deref(), Some("hybrid_room" | "in_person"))
}

/// How a name (a person's, a speaker label, a provider-written owner) is
/// written into rendered output. Names may predate validation (imported or
/// legacy records), so every rendered form neutralises what could break
/// out of its place; the stored records and transcript text are never
/// rewritten.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameStyle {
    /// Unescaped display names for the app's plain fields and the index.
    Raw,
    /// Raw names with the stable machine-format speaker fallbacks.
    Json,
    /// Raw names, and a [`voice_token`] for a voice without one.
    Token,
    /// Escape names in Markdown embedded in a JSON export.
    JsonMarkdown,
    /// One line: every [`crate::names::is_name_control`] character becomes
    /// a space, then the name is trimmed. Plain-text output.
    Plain,
    /// [`NameStyle::Plain`], with Markdown punctuation backslash-escaped so
    /// a name can never open a heading, list, quote, link, HTML or
    /// emphasis: Markdown output.
    Markdown,
}

impl NameStyle {
    pub fn apply(self, name: &str) -> String {
        match self {
            Self::Raw | Self::Json | Self::Token => name.to_owned(),
            Self::Plain => plain_name(name),
            Self::Markdown | Self::JsonMarkdown => markdown_name(&plain_name(name)),
        }
    }
}

fn plain_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if crate::names::is_name_control(c) {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// `name` (one line) with inline Markdown punctuation escaped everywhere,
/// and what would start a block (list `-`/`+`/`1.`, setext `=`) escaped at
/// its start, since a placeholder may begin a line.
fn markdown_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 8);
    let digits = name.bytes().take_while(u8::is_ascii_digit).count();
    for (i, c) in name.char_indices() {
        let block_marker = (i == 0 && matches!(c, '-' | '+' | '='))
            || (i == digits && digits > 0 && matches!(c, '.' | ')'));
        if block_marker
            || matches!(
                c,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '#' | '|' | '~' | '&' | '!'
            )
        {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Whether `s` is an enrichment line label: `P` and a number without
/// leading zeros (`P1`, `P12`), as the prompt names corrected lines.
pub fn is_line_label(s: &str) -> bool {
    s.strip_prefix('P').is_some_and(|d| {
        !d.is_empty() && !d.starts_with('0') && d.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Name shown for a person reference of enrichment output: the person's
/// name, else `Unknown` (forgotten, unnamed or unknown).
fn person_name(person: Option<&PersonId>, people: &PeopleLookup) -> String {
    person
        .and_then(|p| people.display_name(p))
        .unwrap_or("Unknown")
        .to_owned()
}

/// Name shown for line label `label` through the generated content's own
/// `line_people`; `Unknown` when it has no entry (the person was forgotten).
fn line_label_name(
    line_people: &BTreeMap<String, PersonId>,
    label: &str,
    people: &PeopleLookup,
) -> String {
    person_name(line_people.get(label), people)
}

/// `text` with each `{{inner}}` that `f` maps replaced by its value; other
/// text (including unmapped braces) is kept verbatim.
pub fn map_placeholders(text: &str, mut f: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after
            .find("}}")
            .and_then(|end| f(&after[..end]).map(|r| (r, end)))
        {
            Some((r, end)) => {
                out.push_str(&r);
                rest = &after[end + 2..];
            }
            None => {
                out.push('{');
                rest = &rest[start + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Replaces placeholders in generated prose with current names: `{{S#}}`
/// with the speaker's ([`speaker_label`]), `{{P#}}` with the line person's
/// through `line_people` (the map of the enrichment or template result the
/// text belongs to: labels are per result, never per meeting), and
/// `{{<person ID>}}` (how the index stores resolved line references) with
/// that person's; anything else is kept verbatim. Used at render and index
/// time only: `meeting.json` keeps the placeholders. Names go in as stored
/// ([`NameStyle::Raw`]); see [`substitute_speakers_as`].
pub fn substitute_speakers(
    meeting: &Meeting,
    line_people: &BTreeMap<String, PersonId>,
    text: &str,
    people: &PeopleLookup,
) -> String {
    substitute_speakers_as(meeting, line_people, text, people, NameStyle::Raw)
}

/// [`substitute_speakers`] writing each substituted name in `style`; the
/// surrounding prose is kept verbatim.
pub fn substitute_speakers_as(
    meeting: &Meeting,
    line_people: &BTreeMap<String, PersonId>,
    text: &str,
    people: &PeopleLookup,
    style: NameStyle,
) -> String {
    map_placeholders(text, |inner| {
        let name = if let Ok(id) = SpeakerId::parse(inner) {
            return Some(speaker_label_as(meeting, Some(id), people, style));
        } else if is_line_label(inner) {
            line_label_name(line_people, inner, people)
        } else {
            person_name(Some(&PersonId::parse(inner).ok()?), people)
        };
        Some(style.apply(&name))
    })
}

/// Who a decision or action refers to: the speaker's name when it has a
/// speaker, else the provider's name, where a line label (`P1`) shows the
/// line person's name through `line_people` and placeholders are
/// substituted.
pub fn enrichment_who(
    meeting: &Meeting,
    line_people: &BTreeMap<String, PersonId>,
    speaker: Option<SpeakerId>,
    name: Option<&str>,
    people: &PeopleLookup,
) -> Option<String> {
    enrichment_who_as(meeting, line_people, speaker, name, people, NameStyle::Raw)
}

pub(crate) fn enrichment_who_as(
    meeting: &Meeting,
    line_people: &BTreeMap<String, PersonId>,
    speaker: Option<SpeakerId>,
    name: Option<&str>,
    people: &PeopleLookup,
    style: NameStyle,
) -> Option<String> {
    if let Some(id) = speaker {
        return Some(speaker_label_as(meeting, Some(id), people, style));
    }
    let name = name.map(str::trim).filter(|n| !n.is_empty())?;
    Some(if is_line_label(name) {
        style.apply(&line_label_name(line_people, name, people))
    } else {
        substitute_speakers_as(meeting, line_people, name, people, style)
    })
}

/// `hh:mm:ss`.
pub fn format_hms(seconds: f64) -> String {
    let t = seconds.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", t / 3600, (t / 60) % 60, t % 60)
}

/// `mm:ss` with unbounded minutes, as in the frontmatter language spans.
fn format_ms(seconds: f64) -> String {
    let t = seconds.max(0.0) as u64;
    format!("{:02}:{:02}", t / 60, t % 60)
}

#[derive(Serialize)]
struct MeetingFrontmatter<'a> {
    id: &'a str,
    source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    started: String,
    duration_min: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    languages: Vec<FmLanguage<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    participants: Vec<FmParticipant>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recording: Option<FmRecording<'a>>,
    models: &'a ModelsUsed,
    provenance: FmProvenance,
}

#[derive(Serialize)]
struct FmLanguage<'a> {
    lang: &'a str,
    from: String,
    to: String,
}

#[derive(Serialize)]
struct FmParticipant {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    talk_share: Option<f64>,
}

#[derive(Serialize)]
struct FmRecording<'a> {
    state: RecordingState,
    handling: Handling,
    path: String,
    sha256: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    retention_override: Option<RetentionOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delete_after: Option<String>,
}

/// Version of the `provenance` block of the `meeting.md` frontmatter this
/// build writes. Version 1 is complete: together with `recording.sha256` it
/// names every identity a library lookup matches a meeting by (the
/// recording's hash, its original multi-source content/mapping fingerprint
/// and its `source_id`), an absent field meaning the meeting has none.
/// `pending: true` instead marks a `meeting.md` that no longer vouches for
/// any identity, written before `meeting.json` changes one
/// ([`crate::WriteTx::save_meeting`]).
pub const MEETING_PROVENANCE_VERSION: u32 = 1;

/// The identities of a meeting beyond its recording's hash, so a lookup can
/// still tell whether a meeting whose `meeting.json` cannot be read may be
/// the one it seeks ([`parse_meeting_md_identity`]). Derived like the rest
/// of the frontmatter; the `source_id` is kept only as its SHA-256
/// ([`source_id_sha256`]), so no external ID is copied into the Markdown.
#[derive(Serialize)]
struct FmProvenance {
    version: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pending: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_id_sha256: Option<String>,
}

/// The SHA-256 (hex) the `meeting.md` frontmatter records for a meeting's
/// `source_id`.
pub fn source_id_sha256(source_id: &str) -> String {
    crate::schema::sha256_hex(source_id.as_bytes())
}

/// The identities a `meeting.md` frontmatter records
/// ([`parse_meeting_md_identity`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeetingMdIdentity {
    /// `recording.sha256`; `None`: the meeting had no recording. Every
    /// version of the frontmatter writes it.
    pub recording_sha256: Option<String>,
    /// The complete `provenance` block; `None` when an earlier build wrote
    /// the file without it, which proves nothing about the other
    /// identities.
    pub provenance: Option<MeetingMdProvenance>,
}

impl MeetingMdIdentity {
    /// What the complete `meeting.md` of `meeting` records.
    pub fn of(meeting: &Meeting) -> Self {
        Self {
            recording_sha256: meeting.recording.as_ref().map(|r| r.sha256.clone()),
            provenance: Some(MeetingMdProvenance {
                source_sha256: meeting
                    .recording
                    .as_ref()
                    .and_then(|r| r.source_sha256.clone()),
                source_id_sha256: meeting.source_id.as_deref().map(source_id_sha256),
            }),
        }
    }

    /// Whether everything this (older) record vouches for is still true of
    /// a meeting whose identity is `now`: the same recording hash and, when
    /// it has the block, the same provenance. A record without the block
    /// vouches for the recording hash alone.
    pub(crate) fn holds_for(&self, now: &Self) -> bool {
        self.recording_sha256 == now.recording_sha256
            && self
                .provenance
                .as_ref()
                .is_none_or(|p| now.provenance.as_ref() == Some(p))
    }
}

/// A complete `provenance` block: absent fields are identities the meeting
/// does not have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeetingMdProvenance {
    /// `recording.source_sha256`: the original multi-source content/mapping
    /// fingerprint, which differs from `recording_sha256` for an encoded copy.
    pub source_sha256: Option<String>,
    /// [`source_id_sha256`] of the meeting's `source_id`.
    pub source_id_sha256: Option<String>,
}

/// How much of a `meeting.md` [`read_meeting_md_identity`] may read: enough
/// for any real frontmatter, which comes first; one that does not close
/// within it proves nothing.
pub const MEETING_MD_IDENTITY_LIMIT: u64 = 1 << 20;

/// [`parse_meeting_md_identity`] of the `meeting.md` at `path`. Processes
/// only through the closing frontmatter line, at most
/// [`MEETING_MD_IDENTITY_LIMIT`] bytes; buffering may prefetch a body prefix.
/// `Err` when the file cannot be read (`NotFound` when there is none).
pub fn read_meeting_md_identity(
    path: &std::path::Path,
) -> std::io::Result<Option<MeetingMdIdentity>> {
    Ok(meeting_md_header_from(std::fs::File::open(path)?)?
        .filter(|header| !header.pending)
        .map(|header| header.identity))
}

/// Whether `path` holds BroScribe's own `pending` `meeting.md` for `id`
/// (written right before `meeting.json` when a save changes the meeting's
/// identity, such as promoting a provisional recording to final).
pub fn is_pending_meeting_md(
    path: &std::path::Path,
    id: &crate::MeetingId,
    started_at: chrono::DateTime<chrono::FixedOffset>,
) -> std::io::Result<bool> {
    Ok(meeting_md_header_from(std::fs::File::open(path)?)?
        .is_some_and(|header| header.pending && header.id == *id && header.started == started_at))
}

/// Hints for reporting retained playback copies after the canonical record is lost.
pub(crate) fn read_meeting_md_playback_key(
    path: &std::path::Path,
    id: &crate::MeetingId,
) -> std::io::Result<Option<(chrono::DateTime<chrono::FixedOffset>, String)>> {
    let header = meeting_md_header_from(std::fs::File::open(path)?)?;
    Ok(header
        .filter(|header| !header.pending && header.id == *id)
        .and_then(|header| Some((header.started, header.identity.recording_sha256?))))
}

struct MeetingMdHeader {
    id: crate::MeetingId,
    started: chrono::DateTime<chrono::FixedOffset>,
    pending: bool,
    identity: MeetingMdIdentity,
}

/// [`read_meeting_md_identity`] of what `source` holds: whole lines, at
/// most [`MEETING_MD_IDENTITY_LIMIT`] bytes, stopping after the first line
/// when it does not open a frontmatter, after the line that closes it, or
/// at a line cut short (end of file or of the limit).
fn meeting_md_header_from(source: impl std::io::Read) -> std::io::Result<Option<MeetingMdHeader>> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(source.take(MEETING_MD_IDENTITY_LIMIT));
    let mut head = Vec::new();
    loop {
        let start = head.len();
        reader.read_until(b'\n', &mut head)?;
        let line = &head[start..];
        let done = if start == 0 {
            line != b"---\n" && line != b"---\r\n"
        } else {
            line.trim_ascii_end() == b"---"
        };
        if done || !line.ends_with(b"\n") {
            break;
        }
    }
    Ok(parse_meeting_md_header(&head))
}

/// Reads back only the identities from the start of a `meeting.md` (`head`
/// may be cut short: frontmatter that does not close within it gives
/// `None`). Refusal-only evidence about a meeting whose `meeting.json`
/// cannot be read: it never yields a meeting, names or any other field, and
/// `None` proves nothing: no frontmatter, not a meeting's, invalid, a
/// `provenance` block of an unknown version, or one marked `pending` (an
/// identity change may have reached `meeting.json` but not this file, so
/// not even its recording hash still holds).
pub fn parse_meeting_md_identity(head: &[u8]) -> Option<MeetingMdIdentity> {
    parse_meeting_md_header(head)
        .filter(|header| !header.pending)
        .map(|header| header.identity)
}

fn parse_meeting_md_header(head: &[u8]) -> Option<MeetingMdHeader> {
    #[derive(Deserialize)]
    struct Read {
        id: crate::MeetingId,
        started: chrono::DateTime<chrono::FixedOffset>,
        #[serde(default)]
        recording: Option<ReadRecording>,
        #[serde(default)]
        provenance: Option<ReadProvenance>,
    }
    #[derive(Deserialize)]
    struct ReadRecording {
        sha256: String,
    }
    #[derive(Deserialize)]
    struct ReadProvenance {
        version: u32,
        #[serde(default)]
        pending: bool,
        #[serde(default)]
        source_sha256: Option<String>,
        #[serde(default)]
        source_id_sha256: Option<String>,
    }
    let rest = head
        .strip_prefix(b"---\n")
        .or_else(|| head.strip_prefix(b"---\r\n"))?;
    let mut end = None;
    let mut offset = 0;
    for line in rest.split_inclusive(|b| *b == b'\n') {
        if !line.ends_with(b"\n") {
            break;
        }
        if line.trim_ascii_end() == b"---" {
            end = Some(offset);
            break;
        }
        offset += line.len();
    }
    let yaml = std::str::from_utf8(&rest[..end?]).ok()?;
    let read: Read = serde_saphyr::from_str(yaml).ok()?;
    let (pending, provenance) = match read.provenance {
        None => (false, None),
        Some(p) if p.version != MEETING_PROVENANCE_VERSION => return None,
        Some(p) if p.pending => (true, None),
        Some(p) => (
            false,
            Some(MeetingMdProvenance {
                source_sha256: p.source_sha256,
                source_id_sha256: p.source_id_sha256,
            }),
        ),
    };
    Some(MeetingMdHeader {
        id: read.id,
        started: read.started,
        pending,
        identity: MeetingMdIdentity {
            recording_sha256: read.recording.map(|r| r.sha256),
            provenance,
        },
    })
}

fn to_yaml<T: Serialize>(value: &T) -> Result<String> {
    let mut yaml = serde_saphyr::to_string(value)
        .map_err(|e| Error::Internal(format!("rendering YAML: {e}")))?;
    if !yaml.ends_with('\n') {
        yaml.push('\n');
    }
    Ok(yaml)
}

/// Participants with their share of talk time: named people (shown speakers
/// merged by person; a group counts once with its total talk), then unnamed
/// shown speakers, then people only line corrections name, then roster
/// participants who were not heard.
fn participants(
    meeting: &Meeting,
    attribution: &[crate::ops::SegmentAttribution],
    people: &PeopleLookup,
) -> Vec<FmParticipant> {
    let total: f64 = meeting.speakers.iter().map(|s| s.talk_s).sum();
    let share = |t: f64| (total > 0.0).then(|| (t / total * 100.0).round() / 100.0);
    let talk = |s: &crate::schema::Speaker| crate::ops::effective_talk_s(meeting, s.id);
    let mut out: Vec<FmParticipant> = Vec::new();
    let mut by_person: Vec<(&PersonId, f64)> = Vec::new();
    for s in crate::ops::effective_speakers(meeting) {
        if let Some(p) = s.named_person() {
            match by_person.iter_mut().find(|(id, _)| *id == p) {
                Some((_, t)) => *t += talk(s),
                None => by_person.push((p, talk(s))),
            }
        }
    }
    for (pid, talk) in &by_person {
        let person = people.get(pid);
        out.push(FmParticipant {
            name: people.display_name(pid).unwrap_or(pid.as_str()).to_owned(),
            email: person.and_then(|p| p.emails.first().cloned()),
            talk_share: share(*talk),
        });
    }
    for s in crate::ops::effective_speakers(meeting).filter(|s| s.named_person().is_none()) {
        out.push(FmParticipant {
            name: unnamed_speaker_label(meeting, s.id),
            email: None,
            talk_share: share(talk(s)),
        });
    }
    for pid in attribution.iter().filter_map(|a| a.line_person()) {
        if by_person.iter().any(|(b, _)| *b == pid) {
            continue;
        }
        by_person.push((pid, 0.0));
        out.push(FmParticipant {
            name: people.display_name(pid).unwrap_or(pid.as_str()).to_owned(),
            email: people.get(pid).and_then(|p| p.emails.first().cloned()),
            talk_share: None,
        });
    }
    for p in &meeting.participants {
        if p.person_id
            .as_ref()
            .is_some_and(|id| by_person.iter().any(|(b, _)| *b == id))
        {
            continue;
        }
        let name = p
            .person_id
            .as_ref()
            .and_then(|id| people.display_name(id))
            .map(str::to_owned)
            .or_else(|| p.name.clone())
            .or_else(|| p.is_self.then(|| "Me".to_owned()))
            .or_else(|| p.email.clone());
        let Some(name) = name else { continue };
        if out.iter().any(|o| o.name == name) {
            continue;
        }
        out.push(FmParticipant {
            name,
            // The row holds only the address of an invitation.
            email: p.email.clone().or_else(|| {
                let person = people.get(p.person_id.as_ref()?)?;
                person.emails.first().cloned()
            }),
            talk_share: None,
        });
    }
    out
}

/// `meeting.md`: YAML frontmatter (design §11 "Meeting record"), the
/// enrichment sections (Summary, Decisions, Actions) when present, and a
/// `## Transcript` with one `[hh:mm:ss] Name: text` line per turn: a run of
/// segments with one shown speaker (a group counts once) and one
/// attribution (a line correction splits the run and names its person, see
/// `ops::effective_attribution`).
pub fn render_meeting_md(meeting: &Meeting, people: &PeopleLookup) -> Result<String> {
    render_meeting_md_as(meeting, people, false)
}

/// [`render_meeting_md`] with its `provenance` marked `pending`: written
/// over a `meeting.md` whose identity `meeting.json` is about to change, so
/// an interruption before the complete file replaces it leaves a file that
/// vouches for nothing ([`parse_meeting_md_identity`]).
pub(crate) fn render_pending_meeting_md(
    meeting: &Meeting,
    people: &PeopleLookup,
) -> Result<String> {
    render_meeting_md_as(meeting, people, true)
}

fn render_meeting_md_as(meeting: &Meeting, people: &PeopleLookup, pending: bool) -> Result<String> {
    let attribution = crate::ops::effective_attribution(meeting);
    let provenance = MeetingMdIdentity::of(meeting)
        .provenance
        .filter(|_| !pending)
        .unwrap_or(MeetingMdProvenance {
            source_sha256: None,
            source_id_sha256: None,
        });
    let fm = MeetingFrontmatter {
        id: meeting.id.as_str(),
        source: meeting.source,
        title: meeting.title.as_deref(),
        started: meeting.started_at.to_rfc3339(),
        duration_min: (meeting.duration_s / 60.0).round() as u64,
        languages: meeting
            .languages
            .iter()
            .map(|l| FmLanguage {
                lang: &l.lang,
                from: format_ms(l.from_s),
                to: format_ms(l.to_s),
            })
            .collect(),
        participants: participants(meeting, &attribution, people),
        tags: meeting.effective_tags(),
        recording: meeting.recording.as_ref().map(|r| FmRecording {
            state: r.state,
            handling: r.handling,
            path: r.path.display().to_string(),
            sha256: &r.sha256,
            retention_override: r.retention_override,
            delete_after: r.delete_after.map(|t| t.to_rfc3339()),
        }),
        models: &meeting.models,
        provenance: FmProvenance {
            version: MEETING_PROVENANCE_VERSION,
            pending,
            source_sha256: provenance.source_sha256,
            source_id_sha256: provenance.source_id_sha256,
        },
    };
    let mut out = String::from("---\n");
    out.push_str(&to_yaml(&fm)?);
    out.push_str("---\n\n");
    render_enrichment(&mut out, meeting, people);
    if !meeting.notes.is_empty() || !meeting.bookmarks.is_empty() {
        enum NoteEntry<'a> {
            Bookmark(Option<&'a str>),
            Note(&'a str),
        }
        out.push_str("## Notes\n\n");
        let mut entries: Vec<(f64, NoteEntry<'_>)> = meeting
            .bookmarks
            .iter()
            .map(|b| (b.at_s, NoteEntry::Bookmark(b.label.as_deref())))
            .chain(
                meeting
                    .notes
                    .iter()
                    .map(|n| (n.at_s, NoteEntry::Note(&n.text))),
            )
            .collect();
        entries.sort_by(|a, b| a.0.total_cmp(&b.0));
        for (at_s, entry) in entries {
            match entry {
                NoteEntry::Bookmark(Some(label)) => {
                    out.push_str(&format!("- [{}] Bookmark: {label}\n", format_hms(at_s)));
                }
                NoteEntry::Bookmark(None) => {
                    out.push_str(&format!("- [{}] Bookmark\n", format_hms(at_s)));
                }
                NoteEntry::Note(text) => {
                    out.push_str(&format!("- [{}] {text}\n", format_hms(at_s)));
                }
            }
        }
        out.push('\n');
    }
    if let Some(body) = &meeting.notes_body {
        out.push_str("## Saved notes\n\n");
        out.push_str(body);
        out.push_str("\n\n");
    }
    if !meeting.processing.missing_audio_gaps.is_empty() {
        out.push_str("## Missing audio\n\n");
        let recovery_available = meeting.processing.partial_rescue_token.is_some()
            && meeting
                .recording
                .as_ref()
                .is_none_or(|r| r.state != RecordingState::Deleted);
        if recovery_available {
            out.push_str(
                "This recording was saved without an unavailable audio segment. The original recording files were left on disk so full recovery can still run if the missing segment returns.\n\n",
            );
        } else {
            out.push_str(
                "This recording was saved without an unavailable audio segment. The missing segment is recorded below for reference.\n\n",
            );
        }
        for gap in &meeting.processing.missing_audio_gaps {
            let track = match gap.track {
                crate::schema::TrackRole::Mic => "Microphone",
                crate::schema::TrackRole::System => "System audio",
                crate::schema::TrackRole::Mixed => "Mixed audio",
                crate::schema::TrackRole::Participant => "Participant audio",
            };
            let place = if gap.at_end { " (end of track)" } else { "" };
            let span = match gap.known_min_duration_s {
                Some(min_s) => format!("at least {min_s:.1}s missing; total duration unknown"),
                None => "duration unknown".into(),
            };
            out.push_str(&format!(
                "- [{}] {track}{place}: {span}\n",
                format_hms(gap.at_s)
            ));
        }
        out.push('\n');
    }
    out.push_str("## Transcript\n\n");
    for turn in transcript_turns(meeting, &attribution, people) {
        if !meeting.import_kind.is_meeting() {
            out.push_str(&format!("[{}] {}\n", format_hms(turn.start), turn.text));
            continue;
        }
        out.push_str(&format!(
            "[{}] {}: {}\n",
            format_hms(turn.start),
            turn.display_name(NameStyle::Markdown),
            turn.text
        ));
    }
    Ok(out)
}

/// One transcript turn as shown: a run of segments with one shown speaker
/// and one attribution.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Turn {
    /// Seconds from the meeting start.
    pub start: f64,
    pub end: f64,
    /// The shown speaker (a grouped member shows as its group), if any.
    pub speaker: Option<SpeakerId>,
    /// The person a line correction attributes the turn to, else the shown
    /// speaker's named person (`None` on uncorrected overlapping speech).
    pub person_id: Option<PersonId>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub overlapping_speech: bool,
    pub name: String,
    pub text: String,
}

impl Turn {
    pub(crate) fn display_name(&self, style: NameStyle) -> String {
        let unnamed = self
            .speaker
            .filter(|_| self.person_id.is_none() && !self.overlapping_speech);
        let label = display_speaker_label(&self.name, unnamed, style);
        crate::transcript::display_label(
            &label,
            self.overlapping_speech && self.person_id.is_some(),
            NameStyle::Raw,
        )
    }
}

/// The transcript as turns in time order: consecutive non-empty segments
/// with one shown speaker (a group counts once) and one attribution merge;
/// a line correction splits the run and names its person. `attribution` is
/// `ops::effective_attribution(meeting)`.
pub fn transcript_turns(
    meeting: &Meeting,
    attribution: &[crate::ops::SegmentAttribution],
    people: &PeopleLookup,
) -> Vec<Turn> {
    transcript_turns_as(meeting, attribution, people, NameStyle::Raw)
}

pub(crate) fn transcript_turns_as(
    meeting: &Meeting,
    attribution: &[crate::ops::SegmentAttribution],
    people: &PeopleLookup,
    style: NameStyle,
) -> Vec<Turn> {
    let mut segments: Vec<_> = meeting
        .segments
        .iter()
        .zip(attribution)
        .filter(|(s, _)| !s.text.trim().is_empty())
        .collect();
    segments.sort_by(|a, b| crate::transcript::compare_segments(a.0, b.0));
    let shown = |s: &crate::schema::Segment| {
        s.speaker
            .map(|id| crate::ops::effective_speaker(meeting, id))
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < segments.len() {
        let (first, who) = segments[i];
        let mut text = first.text.trim().to_owned();
        let mut end = first.end;
        let mut j = i + 1;
        while meeting.import_kind.is_meeting()
            && j < segments.len()
            && shown(segments[j].0) == shown(first)
            && segments[j].1.line_person() == who.line_person()
            && segments[j].0.speech_overlap.is_empty() == first.speech_overlap.is_empty()
        {
            text.push(' ');
            text.push_str(segments[j].0.text.trim());
            end = end.max(segments[j].0.end);
            j += 1;
        }
        out.push(turn_for(meeting, first, who, people, style, text, end));
        i = j;
    }
    out
}

/// The turn `first` starts, with `text` and `end` covering its merged run.
pub(crate) fn turn_for(
    meeting: &Meeting,
    first: &crate::schema::Segment,
    who: &crate::ops::SegmentAttribution,
    people: &PeopleLookup,
    style: NameStyle,
    text: String,
    end: f64,
) -> Turn {
    let overlapping_speech = !first.speech_overlap.is_empty();
    let name = who
        .line_person()
        .and_then(|p| people.display_name(p))
        .map_or_else(
            || {
                if overlapping_speech {
                    crate::transcript::OVERLAP_LABEL.to_owned()
                } else {
                    // A line given to someone who cannot be read is not the speaker's.
                    let speaker = first.speaker.filter(|_| who.line_person().is_none());
                    speaker_label_as(meeting, speaker, people, style)
                }
            },
            |name| style.apply(name),
        );
    let speaker = first
        .speaker
        .map(|id| crate::ops::effective_speaker(meeting, id));
    let person_id = who.line_person().cloned().or_else(|| {
        (!crate::transcript::is_unattributed(overlapping_speech, who.line_person()))
            .then(|| {
                speaker
                    .and_then(|s| meeting.speaker(s))
                    .and_then(|s| s.named_person())
                    .cloned()
            })
            .flatten()
    });
    Turn {
        start: first.start,
        end,
        speaker,
        person_id,
        overlapping_speech,
        name,
        text,
    }
}

/// A template result's Markdown with its placeholders resolved through the
/// result's own `line_people` (never the enrichment's), names written as
/// [`NameStyle::Markdown`].
pub fn template_result_md(
    meeting: &Meeting,
    result: &TemplateResult,
    people: &PeopleLookup,
) -> String {
    substitute_speakers_as(
        meeting,
        &result.line_people,
        result.markdown.trim(),
        people,
        NameStyle::Markdown,
    )
}

/// `templates/<id>.md` beside `meeting.json`: a derived copy of one result
/// with a short header, regenerated on every save.
pub(crate) fn render_template_file_with_revisions(
    meeting: &Meeting,
    result: &TemplateResult,
    people: &PeopleLookup,
    window_rev: &str,
    attr_rev: &str,
) -> String {
    render_template_file_as_with_revisions(
        meeting,
        result,
        people,
        NameStyle::Markdown,
        window_rev,
        attr_rev,
    )
}

pub(crate) fn render_template_file_as_with_revisions(
    meeting: &Meeting,
    result: &TemplateResult,
    people: &PeopleLookup,
    style: NameStyle,
    window_rev: &str,
    attr_rev: &str,
) -> String {
    let mut out = format!("# {}\n\n", style.apply(result.template_name.trim()));
    if crate::ops::generated_is_stale(result, || window_rev, || attr_rev) {
        out.push_str("> This result predates changes to the transcript.\n\n");
    }
    out.push_str(&substitute_speakers_as(
        meeting,
        &result.line_people,
        result.markdown.trim(),
        people,
        style,
    ));
    out.push('\n');
    out
}

/// `## Summary`, `## Decisions` and `## Actions`, each only when non-empty.
fn render_enrichment(out: &mut String, meeting: &Meeting, people: &PeopleLookup) {
    let Some(e) = meeting.enrichment.as_ref() else {
        return;
    };
    let lp = &e.line_people;
    let sub = |t: &str| substitute_speakers_as(meeting, lp, t.trim(), people, NameStyle::Markdown);
    let who = |speaker, name: Option<&str>| {
        enrichment_who(meeting, lp, speaker, name, people).map(|n| NameStyle::Markdown.apply(&n))
    };
    // Derived like the index and the app: marked, or for another revision.
    let stale = crate::ops::enrichment_is_stale(meeting);
    if !e.summary.trim().is_empty() || stale {
        out.push_str("## Summary\n\n");
        if stale {
            out.push_str("> This summary predates changes to the transcript.\n\n");
        }
        if !e.summary.trim().is_empty() {
            out.push_str(&sub(&e.summary));
            out.push_str("\n\n");
        }
    }
    if !e.decisions.is_empty() {
        out.push_str("## Decisions\n\n");
        for d in &e.decisions {
            out.push_str(&format!("- [{}] {}", format_hms(d.at_s), sub(&d.text)));
            if let Some(name) = who(d.by_speaker, d.by_name.as_deref()) {
                out.push_str(&format!(" ({name})"));
            }
            out.push('\n');
        }
        out.push('\n');
    }
    if !e.actions.is_empty() {
        out.push_str("## Actions\n\n");
        for a in &e.actions {
            let text = sub(&a.text);
            match a.status {
                ActionStatus::Open => out.push_str(&format!("- [ ] {text}")),
                ActionStatus::Done => out.push_str(&format!("- [x] {text}")),
                ActionStatus::Dropped => out.push_str(&format!("- [ ] ~~{text}~~ (dropped)")),
            }
            let mut details = Vec::new();
            if let Some(name) = who(a.owner_speaker, a.owner_name.as_deref()) {
                details.push(name);
            }
            if let Some(due) = a.due {
                details.push(format!("due {due}"));
            }
            details.push(format_hms(a.at_s));
            if a.stale {
                details.push("no longer in the latest summary".to_owned());
            }
            out.push_str(&format!(" — {}\n", details.join(", ")));
        }
        out.push('\n');
    }
}

/// `person.md`: frontmatter, then the notes after one blank line.
pub fn render_person_md(person: &Person, notes: &str) -> Result<String> {
    let mut out = String::from("---\n");
    out.push_str(&to_yaml(person)?);
    out.push_str("---\n");
    if !notes.is_empty() {
        out.push('\n');
        out.push_str(notes);
    }
    Ok(out)
}

/// Inverse of [`render_person_md`]: the person and the notes body.
pub fn parse_person_md(text: &str) -> Result<(Person, String)> {
    let bad = |why: &str| Error::Schema(format!("person.md: {why}"));
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
        .ok_or_else(|| bad("missing frontmatter"))?;
    let mut offset = 0;
    let mut end = None;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            end = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let (yaml_end, body_start) = end.ok_or_else(|| bad("unterminated frontmatter"))?;
    let mut person: Person =
        serde_saphyr::from_str(&rest[..yaml_end]).map_err(|e| bad(&e.to_string()))?;
    person.company = person.company.filter(|s| !s.trim().is_empty());
    person.role = person.role.filter(|s| !s.trim().is_empty());
    let body = &rest[body_start..];
    let notes = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    Ok((person, notes.to_owned()))
}

#[cfg(test)]
fn decode_frontmatter(md: &str) -> serde_json::Value {
    let (yaml, _) = md
        .strip_prefix("---\n")
        .unwrap()
        .split_once("\n---\n")
        .unwrap();
    serde_saphyr::from_str(yaml).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::tests::sample_meeting;

    fn ana() -> Person {
        let mut p = Person::new(PersonId::parse("p-a1a1a1").unwrap(), "Ana Example");
        p.emails.push("ana@example.com".into());
        p
    }

    #[test]
    fn transcript_lines_merge_turns_and_name_speakers() {
        let md = render_meeting_md(&sample_meeting(), &PeopleLookup::new([ana()])).unwrap();
        assert!(md.starts_with("---\n"));
        let transcript = md.split("## Transcript\n\n").nth(1).unwrap();
        let lines: Vec<&str> = transcript.lines().collect();
        assert_eq!(
            lines,
            vec![
                "[00:00:01] Ana Example: Hello there. Shall we start?",
                "[01:01:01] Voice 2: Yes.",
            ]
        );
    }

    #[test]
    fn unknown_person_and_self_labels() {
        let mut m = sample_meeting();
        let md = render_meeting_md(&m, &PeopleLookup::default()).unwrap();
        assert!(md.contains("[00:00:01] Voice 1: Hello there."));

        let mut me = Person::new(PersonId::parse("p-a1a1a1").unwrap(), "");
        me.is_self = true;
        let md = render_meeting_md(&m, &PeopleLookup::new([me])).unwrap();
        assert!(md.contains("[00:00:01] Me: Hello there."));

        m.segments[2].speaker = None;
        let md = render_meeting_md(&m, &PeopleLookup::default()).unwrap();
        assert!(md.contains("[01:01:01] Unknown: Yes."));
    }

    #[test]
    fn frontmatter_is_valid_yaml() {
        let md = render_meeting_md(&sample_meeting(), &PeopleLookup::new([ana()])).unwrap();
        let v = decode_frontmatter(&md);
        assert_eq!(v["title"], "Roadmap review");
        assert_eq!(v["source"], "import");
        assert_eq!(v["participants"][0]["name"], "Ana Example");
        assert_eq!(v["recording"]["path"], "audio.m4a");
        assert_eq!(v["models"]["asr"], "parakeet-tdt-0.6b-v3");
        assert_eq!(v["id"], "m-7f3a2c");
        assert_eq!(v["duration_min"], 2);
        assert_eq!(v["participants"][0]["talk_share"], 0.6);
        assert_eq!(v["participants"][0]["email"], "ana@example.com");
        assert_eq!(v["participants"][1]["name"], "Voice 2");
        assert_eq!(v["languages"][0]["to"], "02:05");
    }

    #[test]
    fn frontmatter_provenance_reads_back_every_lookup_identity() {
        let mut m = sample_meeting();
        m.source_id = Some("calendar:ana@example.com/42".into());
        m.recording.as_mut().unwrap().source_sha256 = Some("cd".repeat(32));
        let md = render_meeting_md(&m, &PeopleLookup::new([ana()])).unwrap();
        // The external ID itself never reaches the Markdown.
        assert!(!md.contains("calendar:ana"), "{md}");
        let read = parse_meeting_md_identity(md.as_bytes()).unwrap();
        assert_eq!(
            read,
            MeetingMdIdentity {
                recording_sha256: Some("ab".repeat(32)),
                provenance: Some(MeetingMdProvenance {
                    source_sha256: Some("cd".repeat(32)),
                    source_id_sha256: Some(source_id_sha256("calendar:ana@example.com/42")),
                }),
            }
        );
        // A meeting without those identities says so: the block is still
        // there, complete, with nothing in it.
        let mut bare = sample_meeting();
        bare.recording = None;
        let md = render_meeting_md(&bare, &PeopleLookup::default()).unwrap();
        assert_eq!(
            parse_meeting_md_identity(md.as_bytes()).unwrap(),
            MeetingMdIdentity {
                recording_sha256: None,
                provenance: Some(MeetingMdProvenance {
                    source_sha256: None,
                    source_id_sha256: None,
                }),
            }
        );
    }

    #[test]
    fn frontmatter_without_complete_provenance_proves_nothing_more() {
        let md = render_meeting_md(&sample_meeting(), &PeopleLookup::new([ana()])).unwrap();
        let (head, body) = md.split_once("provenance:\n").unwrap();
        let after: String = body
            .lines()
            .skip_while(|l| l.starts_with(' '))
            .map(|l| format!("{l}\n"))
            .collect();
        // Written before the block existed: only the recording hash.
        let legacy = format!("{head}{after}");
        assert_eq!(
            parse_meeting_md_identity(legacy.as_bytes()).unwrap(),
            MeetingMdIdentity {
                recording_sha256: Some("ab".repeat(32)),
                provenance: None,
            }
        );
        // An unknown version vouches for nothing, not even the recording.
        let future = md.replace("version: 1\n", "version: 2\n");
        assert_eq!(future.matches("version: 2\n").count(), 1, "{future}");
        assert_eq!(parse_meeting_md_identity(future.as_bytes()), None);
        // Nor does a pending one, whatever else it still says.
        let mut m = sample_meeting();
        m.source_id = Some("x".into());
        let pending = render_pending_meeting_md(&m, &PeopleLookup::new([ana()])).unwrap();
        assert!(pending.contains("pending: true"), "{pending}");
        assert!(!pending.contains(&source_id_sha256("x")), "{pending}");
        assert_eq!(parse_meeting_md_identity(pending.as_bytes()), None);
        // The same transcript as the complete file.
        let complete = render_meeting_md(&m, &PeopleLookup::new([ana()])).unwrap();
        assert_eq!(
            pending.split_once("\n---\n").unwrap().1,
            complete.split_once("\n---\n").unwrap().1
        );
        // Cut short, damaged, or not a meeting's: no identity at all.
        let cut = &md.as_bytes()[..md.find("provenance:").unwrap()];
        assert_eq!(parse_meeting_md_identity(cut), None);
        assert_eq!(parse_meeting_md_identity(b"---\nid: [\n---\n"), None);
        let person = render_person_md(&ana(), "notes").unwrap();
        assert_eq!(parse_meeting_md_identity(person.as_bytes()), None);
        assert_eq!(parse_meeting_md_identity(b""), None);
    }

    /// Serves its bytes, then fails every further read.
    struct Only<'a>(&'a [u8]);

    impl std::io::Read for Only<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Err(std::io::Error::other("read past what was served"));
            }
            let n = buf.len().min(self.0.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    /// Reading a `meeting.md`'s identity stops at the line closing its
    /// frontmatter (nothing after it is read) and at
    /// [`MEETING_MD_IDENTITY_LIMIT`]: a frontmatter closing exactly at the
    /// limit counts, one closing a byte later proves nothing, and a
    /// transcript longer than the limit changes nothing.
    #[test]
    fn the_identity_read_stops_at_the_closing_line_within_the_limit() {
        let mut m = sample_meeting();
        m.source_id = Some("calendar:ana@example.com/42".into());
        let md = render_meeting_md(&m, &PeopleLookup::new([ana()])).unwrap();
        let expected = parse_meeting_md_identity(md.as_bytes()).unwrap();
        let close = md.find("\n---\n").unwrap() + "\n---\n".len();
        let (front, body) = md.split_at(close);
        assert!(body.contains("## Transcript"), "{body}");
        assert_eq!(
            meeting_md_header_from(Only(front.as_bytes()))
                .unwrap()
                .map(|header| header.identity),
            Some(expected.clone())
        );
        // Not a frontmatter: nothing past the first line is read.
        assert!(
            meeting_md_header_from(Only(b"# Notes\n"))
                .unwrap()
                .is_none()
        );

        let pending_dir = tempfile::tempdir().unwrap();
        let pending_path = pending_dir.path().join(crate::paths::MEETING_MD);
        let pending = render_pending_meeting_md(&m, &PeopleLookup::new([ana()])).unwrap();
        std::fs::write(&pending_path, &pending).unwrap();
        assert_eq!(read_meeting_md_identity(&pending_path).unwrap(), None);
        assert!(is_pending_meeting_md(&pending_path, &m.id, m.started_at).unwrap());
        let other_id = crate::MeetingId::parse("m-abcdef").unwrap();
        assert!(!is_pending_meeting_md(&pending_path, &other_id, m.started_at).unwrap());
        std::fs::write(&pending_path, &md).unwrap();
        assert!(!is_pending_meeting_md(&pending_path, &m.id, m.started_at).unwrap());
        std::fs::write(&pending_path, "# Unrelated\n").unwrap();
        assert!(!is_pending_meeting_md(&pending_path, &m.id, m.started_at).unwrap());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::paths::MEETING_MD);
        let limit = usize::try_from(MEETING_MD_IDENTITY_LIMIT).unwrap();
        let mut long = md.clone();
        while long.len() <= limit {
            long.push_str("[00:00:01] Ana Example: and one more thing\n");
        }
        std::fs::write(&path, &long).unwrap();
        assert_eq!(
            read_meeting_md_identity(&path).unwrap(),
            Some(expected.clone())
        );

        // A YAML comment line pads the frontmatter so its closing line ends
        // exactly at the limit, then one byte past it.
        let open = &front[..front.len() - "---\n".len()];
        let padded = |extra: usize| {
            let width = limit - open.len() - "---\n".len() + extra;
            format!("{open}{}\n---\n{body}", "#".repeat(width - 1))
        };
        let at_limit = padded(0);
        assert_eq!(at_limit.find("\n---\n").unwrap() + "\n---\n".len(), limit);
        std::fs::write(&path, &at_limit).unwrap();
        assert_eq!(
            read_meeting_md_identity(&path).unwrap(),
            Some(expected.clone())
        );
        let past = padded(1);
        assert_eq!(parse_meeting_md_identity(past.as_bytes()), Some(expected));
        std::fs::write(&path, &past).unwrap();
        assert_eq!(read_meeting_md_identity(&path).unwrap(), None);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            read_meeting_md_identity(&path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    fn enriched() -> Meeting {
        use crate::schema::{Action, Decision, Enrichment, StatusSource};
        let mut m = sample_meeting();
        let s = |n| Some(SpeakerId::new(n).unwrap());
        m.enrichment = Some(Enrichment {
            sources: Default::default(),
            provider: "claude-cli".into(),
            model: None,
            requested_model: None,
            model_reported: false,
            created_at: crate::schema::now(),
            stale: false,
            revision: crate::index::meeting_window_revision(&m),
            attribution_revision: String::new(),
            line_people: Default::default(),
            summary: "{{S1}} asked {{S2}} and {{S9}} about {{X}} {{S0}}.".into(),
            topics: vec![],
            keywords: vec![],
            tags: vec!["roadmap".into()],
            decisions: vec![Decision {
                id: "d1".into(),
                text: "Start now".into(),
                at_s: 3.0,
                by_speaker: s(1),
                by_name: Some("Someone".into()),
            }],
            actions: vec![
                Action {
                    id: "a1".into(),
                    text: "{{S2}} sends the notes".into(),
                    owner_speaker: s(2),
                    owner_name: None,
                    due: chrono::NaiveDate::from_ymd_opt(2026, 11, 20),
                    at_s: 3661.0,
                    status: ActionStatus::Open,
                    status_source: StatusSource::Llm,
                    status_updated_at: None,
                    original_owner: None,
                    due_user_set: false,
                    stale: false,
                },
                Action {
                    id: "a2".into(),
                    text: "Book a room".into(),
                    owner_speaker: None,
                    owner_name: Some("Bo".into()),
                    due: None,
                    at_s: 1.0,
                    status: ActionStatus::Done,
                    status_source: StatusSource::User,
                    status_updated_at: None,
                    original_owner: None,
                    due_user_set: false,
                    stale: true,
                },
            ],
            instructions: None,
            template_id: None,
            template_name: None,
        });
        m
    }

    #[test]
    fn enrichment_sections_resolve_speakers_at_render_time() {
        let m = enriched();
        let md = render_meeting_md(&m, &PeopleLookup::new([ana()])).unwrap();
        let body = md.split("\n---\n\n").nth(1).unwrap();
        let summary = body.find("## Summary").unwrap();
        let decisions = body.find("## Decisions").unwrap();
        let actions = body.find("## Actions").unwrap();
        let transcript = body.find("## Transcript").unwrap();
        assert!(summary < decisions && decisions < actions && actions < transcript);
        assert!(
            !body.contains("predates"),
            "a current enrichment is not stale"
        );
        assert!(
            body.contains("Ana Example asked Voice 2 and Voice 9 about {{X}} {{S0}}."),
            "{body}"
        );
        assert!(
            body.contains("- [00:00:03] Start now (Ana Example)\n"),
            "{body}"
        );
        assert!(
            body.contains("- [ ] Voice 2 sends the notes — Voice 2, due 2026-11-20, 01:01:01\n"),
            "{body}"
        );
        assert!(
            body.contains("- [x] Book a room — Bo, 00:00:01, no longer in the latest summary\n"),
            "{body}"
        );

        // Naming S2 later changes the rendering without touching the record.
        let mut named = m.clone();
        let s2 = named.speaker_mut(SpeakerId::new(2).unwrap()).unwrap();
        s2.person_id = Some(ana().id);
        s2.assignment = crate::schema::Assignment::Confirmed;
        let md = render_meeting_md(&named, &PeopleLookup::new([ana()])).unwrap();
        assert!(
            md.contains("Ana Example asked Ana Example and Voice 9 about {{X}} {{S0}}."),
            "{md}"
        );
        assert!(
            md.contains("- [ ] Ana Example sends the notes — Ana Example,"),
            "{md}"
        );
    }

    #[test]
    fn stale_summary_dropped_action_and_frontmatter() {
        let mut m = enriched();
        {
            let e = m.enrichment.as_mut().unwrap();
            e.stale = true;
            e.actions[0].status = ActionStatus::Dropped;
        }
        m.tags = vec!["planning".into()];
        m.tags_removed = vec!["ROADMAP".into()];
        let rec = m.recording.as_mut().unwrap();
        rec.delete_after =
            Some(chrono::DateTime::parse_from_rfc3339("2026-12-13T14:00:00-03:00").unwrap());
        rec.retention_override = Some(RetentionOverride::Keep);
        let md = render_meeting_md(&m, &PeopleLookup::default()).unwrap();
        assert!(
            md.contains("> This summary predates changes to the transcript.\n"),
            "{md}"
        );
        assert!(
            md.contains("- [ ] ~~Voice 2 sends the notes~~ (dropped) — "),
            "{md}"
        );
        let v = decode_frontmatter(&md);
        assert_eq!(v["tags"], serde_json::json!(["planning"]));
        assert_eq!(v["recording"]["delete_after"], "2026-12-13T14:00:00-03:00");
        assert_eq!(v["recording"]["retention_override"], "keep");

        // Without enrichment there are no extra sections.
        let md = render_meeting_md(&sample_meeting(), &PeopleLookup::default()).unwrap();
        assert!(!md.contains("## Summary") && !md.contains("## Actions"));
    }

    fn bo() -> Person {
        Person::new(PersonId::parse("p-b2b2b2").unwrap(), "Bo Example")
    }

    /// Segment 1 ("Shall we start?", said by S1 = Ana) corrected to Bo.
    fn corrected() -> Meeting {
        let mut m = sample_meeting();
        let f = crate::ops::segment_fingerprint(&m.segments[1]);
        m.utterance_people.push(crate::schema::UtterancePerson {
            track: f.track,
            start: f.start,
            end: f.end,
            text_sha256: f.text_sha256,
            person_id: bo().id,
            at: crate::schema::now(),
            live_decision: None,
        });
        m
    }

    #[test]
    fn line_corrections_split_turns_and_name_their_person() {
        let people = PeopleLookup::new([ana(), bo()]);
        let md = render_meeting_md(&corrected(), &people).unwrap();
        let transcript = md.split("## Transcript\n\n").nth(1).unwrap();
        let lines: Vec<&str> = transcript.lines().collect();
        assert_eq!(
            lines,
            vec![
                "[00:00:01] Ana Example: Hello there.",
                "[00:00:03] Bo Example: Shall we start?",
                "[01:01:01] Voice 2: Yes.",
            ]
        );
        // Without the person's profile, the line is still not the speaker's.
        let md = render_meeting_md(&corrected(), &PeopleLookup::new([ana()])).unwrap();
        assert!(md.contains("[00:00:03] Unknown: Shall we start?"), "{md}");
        // A correction whose text no longer matches applies nowhere.
        let mut changed = corrected();
        changed.segments[1].text = "Shall we begin?".into();
        let md = render_meeting_md(&changed, &people).unwrap();
        assert!(md.contains("[00:00:01] Ana Example: Hello there. Shall we begin?"));
    }

    #[test]
    fn line_labels_resolve_through_line_people() {
        let mut m = enriched();
        let e = m.enrichment.as_mut().unwrap();
        e.line_people.insert("P1".into(), bo().id);
        e.summary = "{{P1}} agreed; {{P2}} and {{S1}} left; {{p-b2b2b2}} too.".into();
        e.decisions[0].by_speaker = None;
        e.decisions[0].by_name = Some("P1".into());
        e.actions[1].owner_name = Some("P2".into());
        let people = PeopleLookup::new([ana(), bo()]);
        let md = render_meeting_md(&m, &people).unwrap();
        assert!(
            md.contains("Bo Example agreed; Unknown and Ana Example left; Bo Example too."),
            "{md}"
        );
        assert!(md.contains("- [00:00:03] Start now (Bo Example)\n"), "{md}");
        assert!(md.contains("- [x] Book a room — Unknown, 00:00:01"), "{md}");
        assert!(is_line_label("P12") && !is_line_label("P0") && !is_line_label("P"));
        assert!(!is_line_label("P1x") && !is_line_label("S1"));
    }

    #[test]
    fn person_md_round_trip() {
        let mut p = ana();
        p.aliases = vec!["Ana E.".into(), "yes".into()];
        p.is_self = true;
        for notes in ["", "Likes tea.\n\n- second line: with colon\n"] {
            let text = render_person_md(&p, notes).unwrap();
            let (back, back_notes) = parse_person_md(&text).unwrap();
            assert_eq!(back, p);
            assert_eq!(back_notes, notes);
        }
        assert!(parse_person_md("no frontmatter").is_err());
        assert!(parse_person_md("---\nid: p-000001\n").is_err());
    }
}

#[cfg(test)]
mod name_safety_tests {
    use super::*;
    use crate::export::{ExportFormat, actions_table, available_sections, render_export};
    use crate::schema::Assignment;
    use crate::schema::tests::sample_meeting;

    /// A name an older or imported record carries, never validated: it
    /// tries to open a heading, a list item and HTML.
    const FORGED: &str = "Ana\n## Decisions\n- [x] <b>forged</b>";
    /// [`FORGED`] as Markdown output writes it.
    const SHOWN: &str = r"Ana \#\# Decisions - \[x\] \<b\>forged\</b\>";

    fn legacy_people() -> PeopleLookup {
        PeopleLookup::new([Person::new(PersonId::parse("p-a1a1a1").unwrap(), FORGED)])
    }

    /// The sample meeting with an enrichment naming S1 (the legacy name).
    fn enriched() -> Meeting {
        use crate::schema::{Action, Decision, Enrichment, StatusSource};
        let mut m = sample_meeting();
        m.enrichment = Some(Enrichment {
            sources: Default::default(),
            provider: "claude-cli".into(),
            model: None,
            requested_model: None,
            model_reported: false,
            created_at: crate::schema::now(),
            stale: false,
            revision: crate::index::meeting_window_revision(&m),
            attribution_revision: String::new(),
            line_people: Default::default(),
            summary: "{{S1}} asked {{S2}}.".into(),
            topics: vec![],
            keywords: vec![],
            tags: vec![],
            decisions: vec![Decision {
                id: "d1".into(),
                text: "Start now".into(),
                at_s: 3.0,
                by_speaker: SpeakerId::new(1).ok(),
                by_name: None,
            }],
            actions: vec![Action {
                id: "a1".into(),
                text: "{{S1}} sends the notes".into(),
                owner_speaker: SpeakerId::new(1).ok(),
                owner_name: None,
                due: None,
                at_s: 3.0,
                status: ActionStatus::Open,
                status_source: StatusSource::Llm,
                status_updated_at: None,
                original_owner: None,
                due_user_set: false,
                stale: false,
            }],
            instructions: None,
            template_id: None,
            template_name: None,
        });
        m
    }

    fn headings(text: &str) -> Vec<&str> {
        text.lines().filter(|l| l.starts_with('#')).collect()
    }

    #[test]
    fn name_styles_neutralise_controls_and_markdown() {
        assert_eq!(NameStyle::Raw.apply(FORGED), FORGED);
        assert_eq!(
            NameStyle::Plain.apply(FORGED),
            "Ana ## Decisions - [x] <b>forged</b>"
        );
        assert_eq!(NameStyle::Markdown.apply(FORGED), SHOWN);
        // Bidirectional overrides and separators are controls too.
        assert_eq!(NameStyle::Plain.apply("A\u{202E}B\u{2028}C\t"), "A B C");
        // Block markers only matter where a line may start.
        assert_eq!(NameStyle::Markdown.apply("1. Bo"), r"1\. Bo");
        assert_eq!(NameStyle::Markdown.apply("12) Bo"), r"12\) Bo");
        assert_eq!(NameStyle::Markdown.apply("- Bo-Ana"), r"\- Bo-Ana");
        assert_eq!(NameStyle::Markdown.apply("=== Bo"), r"\=== Bo");
        assert_eq!(NameStyle::Markdown.apply("Ana E. & Co"), r"Ana E. \& Co");
        // Ordinary names are unchanged.
        assert_eq!(NameStyle::Markdown.apply("Ana Example"), "Ana Example");
    }

    #[test]
    fn legacy_names_cannot_forge_meeting_md_structure() {
        let m = enriched();
        let md = render_meeting_md(&m, &legacy_people()).unwrap();
        let body = md.split("\n---\n\n").nth(1).unwrap();
        assert_eq!(
            headings(body),
            ["## Summary", "## Decisions", "## Actions", "## Transcript"],
            "{body}"
        );
        assert!(
            body.contains(&format!(
                "[00:00:01] {SHOWN}: Hello there. Shall we start?\n"
            )),
            "{body}"
        );
        assert!(body.contains(&format!("{SHOWN} asked Voice 2.")), "{body}");
        assert!(
            body.contains(&format!("- [00:00:03] Start now ({SHOWN})\n")),
            "{body}"
        );
        assert!(
            body.contains(&format!(
                "- [ ] {SHOWN} sends the notes — {SHOWN}, 00:00:03\n"
            )),
            "{body}"
        );
        // The frontmatter is YAML: the name keeps its exact value there.
        let v = decode_frontmatter(&md);
        assert_eq!(v["participants"][0]["name"], FORGED);
    }

    #[test]
    fn template_results_escape_names_only() {
        let mut m = enriched();
        m.template_results.push(TemplateResult {
            template_id: "notes".into(),
            template_name: "Notes\n# Forged".into(),
            instructions_sha256: String::new(),
            provider: "agent-a".into(),
            model: None,
            requested_model: None,
            model_reported: false,
            created_at: crate::schema::now(),
            revision: crate::index::meeting_window_revision(&m),
            attribution_revision: String::new(),
            line_people: Default::default(),
            stale: false,
            markdown: "## Lead\n\n{{S1}} **owns** it.".into(),
        });
        let r = &m.template_results[0];
        let people = legacy_people();
        assert_eq!(
            template_result_md(&m, r, &people),
            format!("## Lead\n\n{SHOWN} **owns** it.")
        );
        let window_rev = crate::index::meeting_window_revision(&m);
        let attr_rev = crate::ops::attribution_revision(&m);
        let file = render_template_file_as_with_revisions(
            &m,
            r,
            &people,
            NameStyle::Markdown,
            &window_rev,
            &attr_rev,
        );
        assert_eq!(headings(&file), [r"# Notes \# Forged", "## Lead"]);
    }

    #[test]
    fn legacy_names_cannot_forge_export_structure() {
        let m = enriched();
        let people = legacy_people();
        let all = available_sections(&m);
        let md = render_export(&m, &people, &all, ExportFormat::Markdown, true).unwrap();
        assert_eq!(
            headings(&md.content),
            [
                "# Roadmap review",
                "## Summary",
                "## Decisions",
                "## Action items",
                "## Transcript"
            ],
            "{}",
            md.content
        );
        assert!(
            md.content
                .contains(&format!("[00:00:01] {SHOWN}: Hello there."))
        );
        assert!(
            md.content
                .contains(&format!("- [00:00:03] Start now ({SHOWN})\n"))
        );
        let one_line = "Ana ## Decisions - [x] <b>forged</b>";
        let txt = render_export(&m, &people, &all, ExportFormat::Text, true).unwrap();
        assert!(
            txt.content.contains(&format!(
                "[00:00:01] {one_line}: Hello there. Shall we start?\n"
            )),
            "{}",
            txt.content
        );
        assert!(
            !txt.content
                .lines()
                .any(|l| l == "## Decisions" || l == "- [x] <b>forged</b>")
        );
        // JSON carries the name as stored.
        let json = render_export(&m, &people, &all, ExportFormat::Json, true).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json.content).unwrap();
        assert_eq!(v["transcript"][0]["speaker"], FORGED);
        assert_eq!(v["decisions"]["items"][0]["by"], FORGED);
    }

    #[test]
    fn table_cells_escape_a_name_pipe_once() {
        let m = enriched();
        let people = PeopleLookup::new([Person::new(
            PersonId::parse("p-a1a1a1").unwrap(),
            "Bo | Ops",
        )]);
        let table = actions_table(&m, &people, true);
        assert!(
            table.contains(r"| Open | Bo \| Ops sends the notes | Bo \| Ops |  | 00:00:03 |"),
            "{table}"
        );
    }

    #[test]
    fn unnamed_mic_speakers_keep_their_label_everywhere() {
        let mut m = sample_meeting();
        let s2 = m.speaker_mut(SpeakerId::new(2).unwrap()).unwrap();
        s2.track = "mic".into();
        assert_eq!(s2.assignment, Assignment::None);
        let people = PeopleLookup::default();
        let md = render_meeting_md(&m, &people).unwrap();
        assert!(md.contains("[01:01:01] Voice 2 (mic): Yes."), "{md}");
        let v = decode_frontmatter(&md);
        assert_eq!(v["participants"][1]["name"], "Unknown (mic)");
        assert_eq!(
            unnamed_speaker_label(&m, SpeakerId::new(2).unwrap()),
            "Unknown (mic)"
        );
        // In a room the microphone hears everyone: a numbered speaker.
        m.setup = Some("in_person".into());
        assert_eq!(
            unnamed_speaker_label(&m, SpeakerId::new(2).unwrap()),
            "Voice 2"
        );
        let md = render_meeting_md(&m, &people).unwrap();
        assert!(md.contains("[01:01:01] Voice 2: Yes."), "{md}");
    }

    #[test]
    fn person_md_round_trips_yaml_like_crm_values_and_normalizes_blank_or_legacy() {
        let id = PersonId::parse("p-d4d4d4").unwrap();
        for (company, role) in [
            ("null", "true"),
            ("~", "123"),
            ("false", "yes"),
            ("  Quoted: Value  ", "Director"),
        ] {
            let mut person = Person::new(id.clone(), "Robin Synthetic");
            person.company = Some(company.into());
            person.role = Some(role.into());
            let rendered = render_person_md(&person, "Synthetic note").unwrap();
            let (parsed, notes) = parse_person_md(&rendered).unwrap();
            assert_eq!(parsed.company.as_deref(), Some(company));
            assert_eq!(parsed.role.as_deref(), Some(role));
            assert_eq!(notes, "Synthetic note");
        }

        let legacy = "---\nid: p-d4d4d4\nname: Robin Synthetic\nis_self: false\ncreated_at: 2026-11-18T12:00:00Z\n---\n";
        let (parsed_legacy, _) = parse_person_md(legacy).unwrap();
        assert_eq!(parsed_legacy.company, None);
        assert_eq!(parsed_legacy.role, None);

        let blank = "---\nid: p-d4d4d4\nname: Robin Synthetic\ncompany: \"\"\nrole: \"   \"\nis_self: false\ncreated_at: 2026-11-18T12:00:00Z\n---\n";
        let (parsed_blank, _) = parse_person_md(blank).unwrap();
        assert_eq!(parsed_blank.company, None);
        assert_eq!(parsed_blank.role, None);
    }

    #[test]
    fn uncorrected_overlapping_speech_clears_turn_and_json_export_person_id() {
        let ana = PersonId::parse("p-a1a1a1").unwrap();
        let bia = PersonId::parse("p-b2b2b2").unwrap();
        let mut m = sample_meeting();
        let s1 = m.speaker_mut(SpeakerId::new(1).unwrap()).unwrap();
        s1.assignment = Assignment::Confirmed;
        s1.person_id = Some(ana.clone());
        m.segments = vec![
            crate::schema::Segment {
                id: 0,
                track: "system".into(),
                speaker: Some(SpeakerId::new(1).unwrap()),
                start: 1.0,
                end: 2.0,
                text: "Uncorrected overlap.".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: vec![[1.0, 2.0]],
            },
            crate::schema::Segment {
                id: 1,
                track: "system".into(),
                speaker: Some(SpeakerId::new(1).unwrap()),
                start: 3.0,
                end: 4.0,
                text: "Corrected overlap.".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: vec![[3.0, 4.0]],
            },
            crate::schema::Segment {
                id: 2,
                track: "system".into(),
                speaker: Some(SpeakerId::new(1).unwrap()),
                start: 5.0,
                end: 6.0,
                text: "Clean turn.".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
        ];
        let fp1 = crate::ops::segment_fingerprint(&m.segments[1]);
        m.utterance_people.push(crate::schema::UtterancePerson {
            track: fp1.track,
            start: fp1.start,
            end: fp1.end,
            text_sha256: fp1.text_sha256,
            person_id: bia.clone(),
            at: m.created_at,
            live_decision: None,
        });
        let people = PeopleLookup::new(vec![
            Person::new(ana.clone(), "Ana Example"),
            Person::new(bia.clone(), "Bia Example"),
        ]);

        let attribution = crate::ops::effective_attribution(&m);
        let turns = transcript_turns_as(&m, &attribution, &people, NameStyle::Json);
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].name, crate::transcript::OVERLAP_LABEL);
        assert!(turns[0].overlapping_speech);
        assert_eq!(turns[0].person_id, None);
        assert_eq!(turns[1].name, "Bia Example");
        assert!(turns[1].overlapping_speech);
        assert_eq!(turns[1].person_id.as_ref(), Some(&bia));
        assert_eq!(turns[2].name, "Ana Example");
        assert!(!turns[2].overlapping_speech);
        assert_eq!(turns[2].person_id.as_ref(), Some(&ana));

        let exported = crate::export::render_export(
            &m,
            &people,
            &[crate::export::ExportSection::Transcript],
            crate::export::ExportFormat::Json,
            false,
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&exported.content).unwrap();
        let lines = value["transcript"].as_array().unwrap();
        assert_eq!(lines[0]["speaker"], crate::transcript::OVERLAP_LABEL);
        assert_eq!(lines[0]["overlapping_speech"], true);
        assert!(lines[0]["person_id"].is_null());
        assert_eq!(lines[1]["speaker"], "Bia Example");
        assert_eq!(lines[1]["overlapping_speech"], true);
        assert_eq!(lines[1]["person_id"], bia.as_str());
        assert_eq!(lines[2]["speaker"], "Ana Example");
        assert!(lines[2].get("overlapping_speech").is_none());
        assert_eq!(lines[2]["person_id"], ana.as_str());
    }
}
