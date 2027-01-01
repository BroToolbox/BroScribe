//! The replies an LLM must return (plan M2 §2, §9.5, §10.2, §10.11; design
//! §8.4): the enrichment's and a template's JSON schemas, serde types and
//! the explicit checks that the schema cannot express (speaker references
//! that exist in the meeting, timestamps inside the meeting, dates). Prose
//! may name speakers only as `{{S#}}` placeholders and corrected lines'
//! people as the `{{P#}}` labels the prompt sent; those labels are names,
//! never speaker IDs.

use broscribe_core::SpeakerId;
use broscribe_core::names::is_name_control;
use broscribe_core::render::is_line_label;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::chain::Verdict;
use super::json::check_schema;

/// Limits that keep a runaway reply out of `meeting.json`.
const MAX_ITEMS: usize = 200;
const MAX_LABELS: usize = 50;
const MAX_TEXT: usize = 2_000;
const MAX_SUMMARY: usize = 20_000;
const MAX_LABEL: usize = 100;
/// Longest title a reply may suggest, in characters.
const MAX_TITLE: usize = 80;
/// Longest template reply (`markdown`), in characters.
pub const MAX_TEMPLATE_MARKDOWN: usize = 50_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyStatus {
    Open,
    Done,
    Dropped,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyDecision {
    pub text: String,
    pub at_s: f64,
    /// Spoken turn numbers local to this summary request. No inferred times.
    #[serde(default)]
    pub sources: Vec<u32>,
    pub by_speaker: Option<String>,
    pub by_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyAction {
    pub text: String,
    pub at_s: f64,
    /// Spoken turn numbers local to this summary request. No inferred times.
    #[serde(default)]
    pub sources: Vec<u32>,
    pub owner_speaker: Option<String>,
    pub owner_name: Option<String>,
    /// `YYYY-MM-DD`.
    pub due: Option<String>,
    pub status: ReplyStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrichmentReply {
    /// A name for the meeting, `None` unless it can be shown as written.
    pub title: Option<String>,
    pub summary: String,
    pub topics: Vec<String>,
    pub keywords: Vec<String>,
    pub tags: Vec<String>,
    pub decisions: Vec<ReplyDecision>,
    pub actions: Vec<ReplyAction>,
}

/// What the reply is checked against.
#[derive(Clone, Copy, Debug)]
pub struct ReplyContext<'a> {
    /// Speakers of the meeting (or of the chunk's meeting).
    pub speakers: &'a [SpeakerId],
    /// Line labels (`P1`, …) the prompt used for corrected lines: valid only
    /// as `{{P#}}` placeholders and as `by_name` / `owner_name`.
    pub line_labels: &'a [String],
    /// Meeting length; `at_s` must fall inside it (1 s tolerance).
    pub duration_s: f64,
}

fn nullable(ty: &str) -> Value {
    json!({"type": [ty, "null"]})
}

/// JSON schema of [`EnrichmentReply`], strict-mode compatible (every
/// property required, no extra properties, `null` for absent values).
pub fn enrichment_schema() -> Value {
    let labels = json!({
        "type": "array",
        "maxItems": MAX_LABELS,
        "items": {"type": "string", "minLength": 1, "maxLength": MAX_LABEL}
    });
    let text = json!({"type": "string", "minLength": 1, "maxLength": MAX_TEXT});
    let at = json!({"type": "number", "minimum": 0});
    let sources = json!({"type": "array", "maxItems": 4,
        "items": {"type": "integer", "minimum": 1, "maximum": u32::MAX}});
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["title", "summary", "topics", "keywords", "tags", "decisions", "actions"],
        "properties": {
            // Without its length limit: an unusable title is dropped, never a
            // reason to refuse the reply and ask again.
            "title": nullable("string"),
            "summary": {"type": "string", "maxLength": MAX_SUMMARY},
            "topics": labels,
            "keywords": labels,
            "tags": labels,
            "decisions": {
                "type": "array",
                "maxItems": MAX_ITEMS,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["text", "at_s", "sources", "by_speaker", "by_name"],
                    "properties": {
                        "text": text,
                        "at_s": at,
                        "sources": sources,
                        "by_speaker": nullable("string"),
                        "by_name": nullable("string"),
                    }
                }
            },
            "actions": {
                "type": "array",
                "maxItems": MAX_ITEMS,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["text", "at_s", "sources", "owner_speaker", "owner_name", "due", "status"],
                    "properties": {
                        "text": text,
                        "at_s": at,
                        "sources": sources,
                        "owner_speaker": nullable("string"),
                        "owner_name": nullable("string"),
                        "due": nullable("string"),
                        "status": {"type": "string", "enum": ["open", "done", "dropped"]},
                    }
                }
            }
        }
    })
}

fn valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let part = &s[r];
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let (Some(y), Some(m), Some(d)) = (num(0..4), num(5..7), num(8..10)) else {
        return false;
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&d)
}

/// Clears a speaker reference absent from the meeting (a line label is
/// never a speaker); returns whether it did.
fn clear_unknown(r: &mut Option<String>, ctx: &ReplyContext<'_>) -> bool {
    let known = r
        .as_deref()
        .map(|s| SpeakerId::parse(s.trim()).is_ok_and(|id| ctx.speakers.contains(&id)));
    match known {
        Some(false) => {
            *r = None;
            true
        }
        _ => false,
    }
}

/// Clears a name that is a line label the prompt did not send; returns
/// whether it did. Other names stay as written.
fn clear_unknown_label(name: &mut Option<String>, ctx: &ReplyContext<'_>) -> bool {
    let unknown = name
        .as_deref()
        .map(str::trim)
        .is_some_and(|n| is_line_label(n) && !ctx.line_labels.iter().any(|l| l == n));
    if unknown {
        *name = None;
    }
    unknown
}

/// Replaces `{{S#}}` placeholders of absent speakers and `{{P#}}` labels the
/// prompt did not send with plain `S#` / `P#` text (unresolved); returns how
/// many it replaced. Any other `{{…}}` stays as written.
fn clear_unknown_placeholders(text: &mut String, ctx: &ReplyContext<'_>) -> usize {
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    let mut replaced = 0;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        match tail.find("}}") {
            Some(end) => {
                let inner = tail[..end].trim();
                let whole = &rest[start..start + 2 + end + 2];
                match SpeakerId::parse(inner) {
                    Ok(id) if ctx.speakers.contains(&id) => out.push_str(whole),
                    Ok(id) => {
                        out.push_str(&id.to_string());
                        replaced += 1;
                    }
                    Err(_) if is_line_label(inner) => {
                        if ctx.line_labels.iter().any(|l| l == inner) {
                            out.push_str(whole);
                        } else {
                            out.push_str(inner);
                            replaced += 1;
                        }
                    }
                    // Not a speaker or line placeholder: keep as written.
                    Err(_) => out.push_str(whole),
                }
                rest = &tail[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    if replaced > 0 {
        *text = out;
    }
    replaced
}

/// Checks what a provider returned against the `schema` it was given. A
/// summary's title is extra: one left out or of another type is made `null`
/// first, so it never costs the summary or another request.
pub(super) fn check_reply(value: &mut Value, schema: &Value) -> Result<(), String> {
    if schema["properties"].get("title").is_some()
        && !value["title"].is_string()
        && let Some(reply) = value.as_object_mut()
    {
        reply.insert("title".into(), Value::Null);
    }
    // Older/non-strict providers may omit citations. A broken or partial
    // link must never cause another upload or leave a misleading subset.
    for field in ["decisions", "actions"] {
        if let Some(shape) = schema["properties"][field]["items"]["properties"].get("sources")
            && let Some(items) = value.get_mut(field).and_then(Value::as_array_mut)
        {
            for item in items {
                if let Some(object) = item.as_object_mut() {
                    let sources = object.entry("sources").or_insert(Value::Null);
                    if check_schema(sources, shape).is_err() {
                        *sources = json!([]);
                    }
                }
            }
        }
    }
    check_schema(value, schema)
}

/// Whether `text` contains internal model reasoning tags or control tokens
/// that must never be published in a summary or template document.
pub(crate) fn contains_internal_model_markup(text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "<think>",
        "</think>",
        "<thinking>",
        "</thinking>",
        "<thought>",
        "</thought>",
        "<reasoning>",
        "</reasoning>",
        "<scratchpad>",
        "</scratchpad>",
        "<|im_start|>",
        "<|im_end|>",
        "<|endoftext|>",
        "<|eot_id|>",
        "<|start_header_id|>",
        "<|end_header_id|>",
        "<|begin_of_text|>",
        "<|end_of_text|>",
    ];
    let lower = text.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// A suggested title that can be shown as written: one short line without
/// control characters, placeholders or the labels of this prompt (`S?` is a
/// speaker nobody could tell), which nothing would turn into names. Any other
/// is dropped without an issue.
fn usable_title(title: &str, ctx: &ReplyContext<'_>) -> Option<String> {
    let title = title.trim();
    let label = |word: &str| {
        let bare = word.trim_end_matches('?');
        (bare == "S" && word != bare)
            || ctx.line_labels.iter().any(|label| label == bare)
            || SpeakerId::parse(bare).is_ok_and(|id| ctx.speakers.contains(&id))
    };
    let usable = !title.is_empty()
        && title.chars().count() <= MAX_TITLE
        && !title.chars().any(is_name_control)
        && !contains_internal_model_markup(title)
        && !title.contains("{{")
        && !title
            .split(|c: char| !c.is_alphanumeric() && c != '?')
            .any(label);
    usable.then(|| title.to_owned())
}

/// Checks a schema-valid reply. Malformed replies (wrong shape, empty texts,
/// timestamps outside the meeting, invalid dates) are rejected; references to
/// speakers absent from the meeting (a line label used as a speaker counts
/// as one) and line labels the prompt did not send make the reply flawed:
/// retried once, then kept with those references cleared (plan M2 §10.11).
pub fn check_enrichment(value: &Value, ctx: &ReplyContext<'_>) -> Verdict<EnrichmentReply> {
    let mut reply: EnrichmentReply = match serde_json::from_value(value.clone()) {
        Ok(r) => r,
        Err(e) => {
            // serde messages can quote values: keep only the position.
            return Verdict::Reject(format!(
                "reply does not match the enrichment shape (line {}, column {})",
                e.line(),
                e.column()
            ));
        }
    };
    let max_at = ctx.duration_s.max(0.0) + 1.0;
    let at_ok = |at: f64| at.is_finite() && (0.0..=max_at).contains(&at);
    if contains_internal_model_markup(&reply.summary) {
        return Verdict::Reject("summary: contains internal model content".into());
    }
    for (i, d) in reply.decisions.iter().enumerate() {
        if d.text.trim().is_empty() {
            return Verdict::Reject(format!("decisions[{i}]: empty text"));
        }
        if contains_internal_model_markup(&d.text) {
            return Verdict::Reject(format!("decisions[{i}]: contains internal model content"));
        }
        if d.by_name
            .as_deref()
            .is_some_and(contains_internal_model_markup)
        {
            return Verdict::Reject(format!(
                "decisions[{i}].by_name: contains internal model content"
            ));
        }
        if !at_ok(d.at_s) {
            return Verdict::Reject(format!("decisions[{i}]: at_s outside the meeting"));
        }
    }
    for (i, a) in reply.actions.iter().enumerate() {
        if a.text.trim().is_empty() {
            return Verdict::Reject(format!("actions[{i}]: empty text"));
        }
        if contains_internal_model_markup(&a.text) {
            return Verdict::Reject(format!("actions[{i}]: contains internal model content"));
        }
        if a.owner_name
            .as_deref()
            .is_some_and(contains_internal_model_markup)
        {
            return Verdict::Reject(format!(
                "actions[{i}].owner_name: contains internal model content"
            ));
        }
        if !at_ok(a.at_s) {
            return Verdict::Reject(format!("actions[{i}]: at_s outside the meeting"));
        }
        if a.due.as_deref().is_some_and(|d| !valid_date(d)) {
            return Verdict::Reject(format!("actions[{i}]: due is not a YYYY-MM-DD date"));
        }
    }
    for (name, list) in [
        ("topics", &reply.topics),
        ("keywords", &reply.keywords),
        ("tags", &reply.tags),
    ] {
        if list.iter().any(|s| s.trim().is_empty()) {
            return Verdict::Reject(format!("{name}: empty entry"));
        }
        if list.iter().any(|s| contains_internal_model_markup(s)) {
            return Verdict::Reject(format!("{name}: contains internal model content"));
        }
    }

    reply.title = reply.title.and_then(|title| usable_title(&title, ctx));
    let mut issues = Vec::new();
    let n = clear_unknown_placeholders(&mut reply.summary, ctx);
    if n > 0 {
        issues.push(format!("summary: {n} unknown speaker placeholder(s)"));
    }
    for (i, d) in reply.decisions.iter_mut().enumerate() {
        if clear_unknown(&mut d.by_speaker, ctx) {
            issues.push(format!("decisions[{i}].by_speaker: unknown speaker"));
        }
        if clear_unknown_label(&mut d.by_name, ctx) {
            issues.push(format!("decisions[{i}].by_name: unknown line label"));
        }
        let n = clear_unknown_placeholders(&mut d.text, ctx);
        if n > 0 {
            issues.push(format!(
                "decisions[{i}].text: {n} unknown speaker placeholder(s)"
            ));
        }
    }
    for (i, a) in reply.actions.iter_mut().enumerate() {
        if clear_unknown(&mut a.owner_speaker, ctx) {
            issues.push(format!("actions[{i}].owner_speaker: unknown speaker"));
        }
        if clear_unknown_label(&mut a.owner_name, ctx) {
            issues.push(format!("actions[{i}].owner_name: unknown line label"));
        }
        let n = clear_unknown_placeholders(&mut a.text, ctx);
        if n > 0 {
            issues.push(format!(
                "actions[{i}].text: {n} unknown speaker placeholder(s)"
            ));
        }
    }
    if issues.is_empty() {
        Verdict::Accept(reply)
    } else {
        Verdict::Flawed {
            value: reply,
            issues,
        }
    }
}

/// A template reply: one Markdown document.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateReply {
    pub markdown: String,
}

/// JSON schema of [`TemplateReply`], strict-mode compatible.
pub fn template_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["markdown"],
        "properties": {
            "markdown": {"type": "string", "minLength": 1, "maxLength": MAX_TEMPLATE_MARKDOWN},
        }
    })
}

/// Checks a schema-valid template reply: blank Markdown is rejected;
/// `{{S#}}` of absent speakers and `{{P#}}` labels the prompt did not send
/// make it flawed (retried once, then kept with them cleared to plain
/// text), as for enrichment.
pub fn check_template(value: &Value, ctx: &ReplyContext<'_>) -> Verdict<TemplateReply> {
    let mut reply: TemplateReply = match serde_json::from_value(value.clone()) {
        Ok(r) => r,
        Err(e) => {
            return Verdict::Reject(format!(
                "reply does not match the template shape (line {}, column {})",
                e.line(),
                e.column()
            ));
        }
    };
    if reply.markdown.trim().is_empty() {
        return Verdict::Reject("markdown: empty".into());
    }
    if contains_internal_model_markup(&reply.markdown) {
        return Verdict::Reject("markdown: contains internal model content".into());
    }
    if reply.markdown.chars().count() > MAX_TEMPLATE_MARKDOWN {
        return Verdict::Reject("markdown: too long".into());
    }
    let n = clear_unknown_placeholders(&mut reply.markdown, ctx);
    if n == 0 {
        Verdict::Accept(reply)
    } else {
        Verdict::Flawed {
            value: reply,
            issues: vec![format!("markdown: {n} unknown speaker placeholder(s)")],
        }
    }
}

/// Longest translated text of one segment, in characters.
pub const MAX_TRANSLATION_SEGMENT: usize = 20_000;
/// Most segments of one translation reply.
pub const MAX_TRANSLATION_SEGMENTS: usize = 500;

/// One translated segment of a [`TranslationReply`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranslatedSegmentReply {
    pub id: u32,
    pub text: String,
}

/// A translation reply: the segments of one request, each by the ID the
/// prompt gave it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranslationReply {
    pub segments: Vec<TranslatedSegmentReply>,
}

/// JSON schema of [`TranslationReply`], strict-mode compatible.
pub fn translation_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["segments"],
        "properties": {
            "segments": {
                "type": "array",
                "maxItems": MAX_TRANSLATION_SEGMENTS,
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["id", "text"],
                    "properties": {
                        "id": {"type": "integer", "minimum": 0},
                        "text": {"type": "string", "maxLength": MAX_TRANSLATION_SEGMENT},
                    }
                }
            }
        }
    })
}

/// A segment a translation request asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranslationExpectation {
    pub id: u32,
    /// Whether the source text has content: its translation may not be empty.
    pub source_nonempty: bool,
}

/// Checks a schema-valid translation reply against what was asked: every
/// requested ID exactly once, none invented, and no blank translation of a
/// non-blank source. Any other reply is rejected (retried, then the run
/// fails) so a gap is never papered over. The kept reply lists the segments
/// in the order requested, texts trimmed.
pub fn check_translation(
    value: &Value,
    expected: &[TranslationExpectation],
) -> Verdict<TranslationReply> {
    let reply: TranslationReply = match serde_json::from_value(value.clone()) {
        Ok(r) => r,
        Err(e) => {
            return Verdict::Reject(format!(
                "reply does not match the translation shape (line {}, column {})",
                e.line(),
                e.column()
            ));
        }
    };
    let mut by_id = std::collections::HashMap::with_capacity(reply.segments.len());
    for segment in reply.segments {
        let id = segment.id;
        if !expected.iter().any(|e| e.id == id) {
            return Verdict::Reject(format!("segment {id}: not requested"));
        }
        if by_id.insert(id, segment.text).is_some() {
            return Verdict::Reject(format!("segment {id}: duplicated"));
        }
    }
    let mut segments = Vec::with_capacity(expected.len());
    for e in expected {
        let Some(text) = by_id.remove(&e.id) else {
            return Verdict::Reject(format!("segment {}: missing", e.id));
        };
        let text = text.trim().to_owned();
        if text.is_empty() && e.source_nonempty {
            return Verdict::Reject(format!("segment {}: empty", e.id));
        }
        if text.chars().count() > MAX_TRANSLATION_SEGMENT {
            return Verdict::Reject(format!("segment {}: too long", e.id));
        }
        segments.push(TranslatedSegmentReply { id: e.id, text });
    }
    Verdict::Accept(TranslationReply { segments })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speakers() -> Vec<SpeakerId> {
        vec![SpeakerId::new(1).unwrap(), SpeakerId::new(2).unwrap()]
    }

    fn sample() -> Value {
        json!({
            "title": "Release planning",
            "summary": "{{S1}} and {{S2}} planned the release.",
            "topics": ["release"],
            "keywords": ["launch"],
            "tags": ["planning"],
            "decisions": [{"text": "Ship on Friday", "at_s": 12.5, "sources": [1], "by_speaker": "S1", "by_name": null}],
            "actions": [{"text": "{{S2}} writes notes", "at_s": 30.0, "sources": [2], "owner_speaker": "S2",
                         "owner_name": null, "due": "2026-11-20", "status": "open"}]
        })
    }

    #[test]
    fn schema_accepts_sample_and_rejects_extras() {
        let schema = enrichment_schema();
        assert!(check_schema(&sample(), &schema).is_ok());
        let mut extra = sample();
        extra["mood"] = json!("x");
        assert!(check_schema(&extra, &schema).is_err());
        let mut bad = sample();
        bad["actions"][0]["status"] = json!("maybe");
        assert!(check_schema(&bad, &schema).is_err());
    }

    #[test]
    fn missing_or_malformed_citations_never_invent_an_anchor_or_cost_a_retry() {
        let mut v = sample();
        v["decisions"][0].as_object_mut().unwrap().remove("sources");
        v["actions"][0]["sources"] = json!([1, 0]);
        check_reply(&mut v, &enrichment_schema()).unwrap();
        assert_eq!(v["decisions"][0]["sources"], json!([]));
        assert_eq!(v["actions"][0]["sources"], json!([]));
    }

    #[test]
    fn accepts_valid_reply() {
        let s = speakers();
        let ctx = ReplyContext {
            speakers: &s,
            line_labels: &[],
            duration_s: 60.0,
        };
        let Verdict::Accept(r) = check_enrichment(&sample(), &ctx) else {
            panic!("expected accept");
        };
        assert_eq!(r.actions[0].status, ReplyStatus::Open);
        assert_eq!(r.summary, "{{S1}} and {{S2}} planned the release.");
        assert_eq!(r.title.as_deref(), Some("Release planning"));
    }

    /// An unusable title is dropped and the reply still accepted: a flawed or
    /// refused one would send the transcript again.
    #[test]
    fn an_unusable_title_is_dropped_without_asking_again() {
        let s = speakers();
        let ctx = ReplyContext {
            speakers: &s,
            line_labels: &["P1".into()],
            duration_s: 60.0,
        };
        let long = "x".repeat(MAX_TITLE + 1);
        for (title, kept) in [
            (json!("  S3 bucket move "), Some("S3 bucket move")),
            (json!("x".repeat(MAX_TITLE)), Some(&long[..MAX_TITLE])),
            (json!(long), None),
            (json!("Plan with {{S1}}"), None),
            (json!("S1, S2: planning"), None),
            (json!("P1 reviews the plan"), None),
            (json!("Planning with S?"), None),
            (json!("Who is S??"), None),
            (json!("Who is S2?"), None),
            (json!("Why AWS?"), Some("Why AWS?")),
            (json!(["Planning"]), None),
            (json!(7), None),
            (json!("Two\nlines"), None),
            (json!("Plan \u{202e}txet"), None),
            (json!("  "), None),
            (Value::Null, None),
        ] {
            let mut v = sample();
            v["title"] = title;
            check_reply(&mut v, &enrichment_schema()).unwrap();
            let Verdict::Accept(reply) = check_enrichment(&v, &ctx) else {
                panic!("asked again: {v}");
            };
            assert_eq!(reply.title.as_deref(), kept);
        }
        let mut none = sample();
        none.as_object_mut().unwrap().remove("title");
        check_reply(&mut none, &enrichment_schema()).unwrap();
        assert!(matches!(check_enrichment(&none, &ctx), Verdict::Accept(_)));
    }

    #[test]
    fn unknown_speakers_are_flawed_and_cleared() {
        let mut v = sample();
        v["decisions"][0]["by_speaker"] = json!("S7");
        v["actions"][0]["text"] = json!("{{S9}} writes notes for {{S1}}");
        v["summary"] = json!("{{S3}} spoke");
        let s = speakers();
        let ctx = ReplyContext {
            speakers: &s,
            line_labels: &[],
            duration_s: 60.0,
        };
        let Verdict::Flawed { value, issues } = check_enrichment(&v, &ctx) else {
            panic!("expected flawed");
        };
        assert_eq!(value.decisions[0].by_speaker, None);
        assert_eq!(value.actions[0].text, "S9 writes notes for {{S1}}");
        assert_eq!(value.summary, "S3 spoke");
        assert_eq!(issues.len(), 3);
    }

    #[test]
    fn rejects_bad_times_dates_and_shapes() {
        let s = speakers();
        let ctx = ReplyContext {
            speakers: &s,
            line_labels: &[],
            duration_s: 60.0,
        };
        let mut v = sample();
        v["decisions"][0]["at_s"] = json!(500.0);
        assert!(matches!(check_enrichment(&v, &ctx), Verdict::Reject(_)));
        let mut v = sample();
        v["actions"][0]["due"] = json!("2026-02-30");
        assert!(matches!(check_enrichment(&v, &ctx), Verdict::Reject(_)));
        let mut v = sample();
        v["actions"][0]["text"] = json!("  ");
        assert!(matches!(check_enrichment(&v, &ctx), Verdict::Reject(_)));
        assert!(matches!(
            check_enrichment(&json!({"summary": 1}), &ctx),
            Verdict::Reject(_)
        ));
    }

    #[test]
    fn line_labels_are_names_never_speakers() {
        let s = speakers();
        let labels = vec!["P1".to_owned()];
        let ctx = ReplyContext {
            speakers: &s,
            line_labels: &labels,
            duration_s: 60.0,
        };
        // Sent labels are kept as placeholders and as names.
        let mut v = sample();
        v["summary"] = json!("{{P1}} and {{S1}} agreed; {{X}} and {{ P1 }} stay.");
        v["decisions"][0]["by_speaker"] = Value::Null;
        v["decisions"][0]["by_name"] = json!("P1");
        let Verdict::Accept(r) = check_enrichment(&v, &ctx) else {
            panic!("expected accept");
        };
        assert_eq!(
            r.summary,
            "{{P1}} and {{S1}} agreed; {{X}} and {{ P1 }} stay."
        );
        assert_eq!(r.decisions[0].by_name.as_deref(), Some("P1"));

        // A label as a speaker, or a label the prompt never sent, is cleared.
        let mut v = sample();
        v["summary"] = json!("{{P2}} spoke with {{P1}}; {{Q1}} too.");
        v["decisions"][0]["by_speaker"] = json!("P1");
        v["actions"][0]["owner_speaker"] = Value::Null;
        v["actions"][0]["owner_name"] = json!("P3");
        let Verdict::Flawed { value, issues } = check_enrichment(&v, &ctx) else {
            panic!("expected flawed");
        };
        assert_eq!(value.summary, "P2 spoke with {{P1}}; {{Q1}} too.");
        assert_eq!(value.decisions[0].by_speaker, None);
        assert_eq!(value.actions[0].owner_name, None);
        assert_eq!(issues.len(), 3, "{issues:?}");
    }

    #[test]
    fn dates() {
        assert!(valid_date("2028-02-29"));
        assert!(!valid_date("2026-02-29"));
        assert!(!valid_date("2026-13-01"));
        assert!(!valid_date("26-01-01"));
        assert!(!valid_date("2026-1-011"));
    }

    #[test]
    fn template_replies_are_one_markdown_document() {
        let schema = template_schema();
        check_schema(&json!({"markdown": "# Notes\n{{S1}} spoke."}), &schema).unwrap();
        assert!(check_schema(&json!({"markdown": "x", "extra": 1}), &schema).is_err());
        assert!(check_schema(&json!({}), &schema).is_err());
        let labels = vec!["P1".to_owned()];
        let ctx = ReplyContext {
            speakers: &speakers(),
            line_labels: &labels,
            duration_s: 60.0,
        };
        assert!(matches!(
            check_template(&json!({"markdown": "{{S1}} and {{P1}}"}), &ctx),
            Verdict::Accept(_)
        ));
        match check_template(
            &json!({"markdown": "{{S9}} met {{P4}} and {{Other}}"}),
            &ctx,
        ) {
            Verdict::Flawed { value, issues } => {
                assert_eq!(value.markdown, "S9 met P4 and {{Other}}");
                assert_eq!(issues.len(), 1);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            check_template(&json!({"markdown": "   "}), &ctx),
            Verdict::Reject(_)
        ));
    }

    #[test]
    fn translation_replies_must_cover_exactly_the_requested_segments() {
        let ask = |ids: &[u32]| -> Vec<TranslationExpectation> {
            ids.iter()
                .map(|&id| TranslationExpectation {
                    id,
                    source_nonempty: true,
                })
                .collect()
        };
        let expected = ask(&[4, 5]);
        let schema = translation_schema();
        let ok = json!({"segments": [{"id": 5, "text": " dos "}, {"id": 4, "text": "uno"}]});
        check_schema(&ok, &schema).unwrap();
        let Verdict::Accept(r) = check_translation(&ok, &expected) else {
            panic!("expected accept");
        };
        assert_eq!(
            r.segments,
            vec![
                TranslatedSegmentReply {
                    id: 4,
                    text: "uno".into()
                },
                TranslatedSegmentReply {
                    id: 5,
                    text: "dos".into()
                },
            ]
        );
        for (why, bad) in [
            ("missing", json!({"segments": [{"id": 4, "text": "uno"}]})),
            (
                "duplicated",
                json!({"segments": [{"id": 4, "text": "a"}, {"id": 4, "text": "b"}, {"id": 5, "text": "c"}]}),
            ),
            (
                "not requested",
                json!({"segments": [{"id": 4, "text": "a"}, {"id": 5, "text": "b"}, {"id": 6, "text": "c"}]}),
            ),
            (
                "empty",
                json!({"segments": [{"id": 4, "text": "a"}, {"id": 5, "text": "  "}]}),
            ),
        ] {
            match check_translation(&bad, &expected) {
                Verdict::Reject(message) => assert!(message.contains(why), "{why}: {message}"),
                other => panic!("{why}: {other:?}"),
            }
        }
        assert!(matches!(
            check_translation(&json!({"segments": "x"}), &expected),
            Verdict::Reject(_)
        ));
        assert!(check_schema(&json!({"segments": [], "extra": 1}), &schema).is_err());
        // A blank source may stay blank.
        let blank = [TranslationExpectation {
            id: 1,
            source_nonempty: false,
        }];
        assert!(matches!(
            check_translation(&json!({"segments": [{"id": 1, "text": ""}]}), &blank),
            Verdict::Accept(_)
        ));
    }

    #[test]
    fn rejects_internal_model_markup_in_enrichment_and_template_replies() {
        let s = speakers();
        let ctx = ReplyContext {
            speakers: &s,
            line_labels: &[],
            duration_s: 60.0,
        };
        for leaked in [
            "<think>chain of thought</think>Final summary.",
            "Summary with </THINK> leaked.",
            "Decision <|im_end|> leaked.",
            "Action <reasoning>internal</reasoning>",
            "Note <|eot_id|> tail.",
        ] {
            let mut v = sample();
            v["summary"] = json!(leaked);
            match check_enrichment(&v, &ctx) {
                Verdict::Reject(why) => {
                    assert!(why.contains("internal model content"), "{why}");
                    assert!(!why.contains("chain of thought"), "{why}");
                }
                other => panic!("expected reject for {leaked:?}, got {other:?}"),
            }

            let mut v = sample();
            v["decisions"][0]["text"] = json!(leaked);
            assert!(matches!(check_enrichment(&v, &ctx), Verdict::Reject(_)));

            let mut v = sample();
            v["decisions"][0]["by_name"] = json!(leaked);
            assert!(matches!(check_enrichment(&v, &ctx), Verdict::Reject(_)));

            let mut v = sample();
            v["actions"][0]["text"] = json!(leaked);
            assert!(matches!(check_enrichment(&v, &ctx), Verdict::Reject(_)));

            let mut v = sample();
            v["actions"][0]["owner_name"] = json!(leaked);
            assert!(matches!(check_enrichment(&v, &ctx), Verdict::Reject(_)));

            let mut v = sample();
            v["topics"] = json!([leaked]);
            assert!(matches!(check_enrichment(&v, &ctx), Verdict::Reject(_)));

            match check_template(&json!({"markdown": leaked}), &ctx) {
                Verdict::Reject(why) => {
                    assert!(why.contains("internal model content"), "{why}");
                }
                other => panic!("expected template reject for {leaked:?}, got {other:?}"),
            }
        }

        // Internal markup in title is silently dropped rather than published.
        let mut v = sample();
        v["title"] = json!("<think>plan</think> Release");
        let Verdict::Accept(r) = check_enrichment(&v, &ctx) else {
            panic!("expected accept with dropped title");
        };
        assert_eq!(r.title, None);
    }
}
