//! Reply extraction from agent-CLI / HTTP output and a JSON Schema subset
//! check. Error messages name JSON paths and expectations only, never values
//! (they may hold transcript text).

use broscribe_core::Error;
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

const REASONING_PAIRS: &[(&str, &str)] = &[
    ("<think>", "</think>"),
    ("<thinking>", "</thinking>"),
    ("<thought>", "</thought>"),
    ("<reasoning>", "</reasoning>"),
    ("<scratchpad>", "</scratchpad>"),
];

const TRAILING_END_MARKERS: &[&str] = &[
    "<|im_end|>",
    "<|endoftext|>",
    "<|eot_id|>",
    "<|end_of_text|>",
];

/// Strips leading, properly closed internal reasoning blocks (e.g.
/// `<think>…</think>`). Returns `None` if an opening reasoning tag is never
/// closed.
fn strip_leading_closed_reasoning(text: &str) -> Option<&str> {
    let mut rest = text.trim();
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(&(open, close)) = REASONING_PAIRS
            .iter()
            .find(|&&(open, _)| lower.starts_with(open))
        else {
            break;
        };
        let mut depth = 1usize;
        let mut pos = open.len();
        while depth > 0 {
            let tail = &lower[pos..];
            let next_close = tail.find(close)?;
            let next_open = tail.find(open);
            if let Some(o) = next_open
                && o < next_close
            {
                depth += 1;
                pos += o + open.len();
            } else {
                depth -= 1;
                pos += next_close + close.len();
            }
        }
        rest = rest[pos..].trim_start();
    }
    Some(rest)
}

/// Strips leading, properly closed internal reasoning blocks and returns the
/// remaining text when no internal reasoning tags or control tokens remain.
/// Returns `None` if nothing remains after stripping or if any unclosed,
/// dangling, or trailing reasoning/control marker is present, preventing draft
/// JSON inside reasoning blocks from being extracted as a final reply.
fn strip_leading_reasoning_blocks(text: &str) -> Option<&str> {
    let rest = strip_leading_closed_reasoning(text)?;
    if rest.is_empty() || super::reply::contains_internal_model_markup(rest) {
        return None;
    }
    Some(rest)
}

/// Accepts one complete JSON object followed solely by trailing end-of-turn
/// model markers (e.g. `<|im_end|>`, `<|eot_id|>`), optionally after closed
/// leading reasoning blocks. Never accepts drafts inside reasoning tags,
/// unclosed tags, multiple JSON objects, embedded markup, or extra text.
fn parse_exact_object_with_trailing_end_marker(text: &str) -> Option<Value> {
    let rest = strip_leading_closed_reasoning(text)?;
    let mut candidate = rest.trim_end();
    let mut stripped_any = false;
    loop {
        let lower = candidate.to_ascii_lowercase();
        let Some(&marker) = TRAILING_END_MARKERS.iter().find(|&&m| lower.ends_with(m)) else {
            break;
        };
        candidate = candidate[..candidate.len() - marker.len()].trim_end();
        stripped_any = true;
    }
    if !stripped_any
        || candidate.is_empty()
        || super::reply::contains_internal_model_markup(candidate)
    {
        return None;
    }
    parse_unique_json(candidate).filter(Value::is_object)
}

fn placeholder_len(s: &str) -> Option<usize> {
    let rest = s.strip_prefix("{{")?;
    let rest = rest.strip_prefix('S').or_else(|| rest.strip_prefix('P'))?;
    let end = rest.find("}}")?;
    let id = &rest[..end];
    (!id.is_empty() && (matches!(id, "?" | "#") || id.bytes().all(|b| b.is_ascii_digit())))
        .then_some(end + 5)
}

fn tail_starts_structured_correction(tail: &str) -> bool {
    let mut offset = 0usize;
    while offset < tail.len() {
        let line_end = tail[offset..].find('\n').map_or(tail.len(), |i| offset + i);
        let line = &tail[offset..line_end];
        let trimmed = line.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        let rest = &tail[offset + (line.len() - trimmed.len())..];
        if trimmed.starts_with('[') {
            let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
            match stream.next() {
                Some(Ok(Value::Array(items))) => {
                    let line_rest = rest[stream.byte_offset()..]
                        .split('\n')
                        .next()
                        .unwrap_or("")
                        .trim();
                    if !items.is_empty()
                        && items.iter().all(Value::is_string)
                        && (line_rest.is_empty() || line_rest == ",")
                    {
                        return true;
                    }
                }
                Some(Err(_)) | None => {
                    let inner = rest[1..].trim_start();
                    if inner.is_empty() || inner.starts_with('"') {
                        return true;
                    }
                }
                Some(Ok(_)) => {}
            }
        } else if trimmed.starts_with('"') {
            let mut kstream = serde_json::Deserializer::from_str(rest).into_iter::<String>();
            if let Some(Ok(_)) = kstream.next() {
                let after_key = rest[kstream.byte_offset()..].trim_start();
                if let Some(after_colon) = after_key.strip_prefix(':') {
                    let val_rest = after_colon.trim_start();
                    let mut vstream =
                        serde_json::Deserializer::from_str(val_rest).into_iter::<Value>();
                    match vstream.next() {
                        Some(Ok(_)) => {
                            let line_rest = val_rest[vstream.byte_offset()..]
                                .split('\n')
                                .next()
                                .unwrap_or("")
                                .trim();
                            if matches!(line_rest, "" | ",")
                                || line_rest.starts_with('}')
                                || line_rest.strip_prefix(',').is_some_and(|next| {
                                    let next = next.trim_start();
                                    next.starts_with('"') || next.starts_with('}')
                                })
                            {
                                return true;
                            }
                        }
                        Some(Err(_)) | None => {
                            if val_rest.is_empty()
                                || val_rest.starts_with('"')
                                || val_rest.starts_with('{')
                                || val_rest.strip_prefix('[').is_some_and(|inner| {
                                    let inner = inner.trim_start();
                                    inner.is_empty()
                                        || inner.starts_with('"')
                                        || inner.starts_with('{')
                                })
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        offset = (line_end + 1).min(tail.len());
    }
    false
}

fn tail_starts_json_or_fence(tail: &str) -> bool {
    if tail.contains("```") || tail.contains("~~~") {
        return true;
    }
    if tail_starts_structured_correction(tail) {
        return true;
    }
    let bytes = tail.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if let Some(len) = placeholder_len(&tail[i..]) {
                i += len;
                continue;
            }
            return true;
        }
        i += 1;
    }
    false
}

/// Whether `prefix` leaves a JSON object/array container or JSON string open
/// (respecting complete top-level JSON string lines, valid ANSI CSI escape
/// sequences in non-string prefixes, and string literals/escapes inside
/// containers, without treating stray prose quotes as JSON strings).
fn has_open_json_container(prefix: &str) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for line in prefix.split('\n') {
        if depth == 0 && !in_string {
            let trimmed = line.trim();
            if trimmed.starts_with('"') && serde_json::from_str::<String>(trimmed).is_ok() {
                continue;
            }
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if in_string {
                if escape {
                    escape = false;
                } else if b == b'\\' {
                    escape = true;
                } else if b == b'"' {
                    in_string = false;
                }
                i += 1;
                continue;
            }
            if b == 0x1B && bytes.get(i + 1) == Some(&b'[') {
                let mut j = i + 2;
                while j < bytes.len() && (0x30..=0x3F).contains(&bytes[j]) {
                    j += 1;
                }
                while j < bytes.len() && (0x20..=0x2F).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len()
                    && (0x40..=0x7E).contains(&bytes[j])
                    && !matches!(bytes[j], b'{' | b'}' | b'[' | b']')
                {
                    i = j + 1;
                    continue;
                }
            }
            match b {
                b'"' if depth > 0 => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            i += 1;
        }
    }
    depth > 0 || in_string
}

fn parse_leading_object<T: for<'de> Deserialize<'de>>(s: &str) -> Option<(T, &str)> {
    let trimmed = s.trim_start();
    if !trimmed.starts_with('{') {
        return None;
    }
    let mut stream = serde_json::Deserializer::from_str(trimmed).into_iter::<T>();
    let val = stream.next()?.ok()?;
    Some((val, &trimmed[stream.byte_offset()..]))
}

fn strip_pure_closing_fence(tail: &str, ch: u8, min_len: usize) -> Option<&str> {
    let rest = tail.trim_start();
    let n = rest.bytes().take_while(|&b| b == ch).count();
    if n < min_len {
        return None;
    }
    let after = &rest[n..];
    let line_end = after.find('\n').unwrap_or(after.len());
    after[..line_end]
        .trim()
        .is_empty()
        .then_some(&after[line_end..])
}

fn is_valid_fence_info(info: &str) -> bool {
    info.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn find_fence_on_line(line: &str) -> Option<(usize, u8, usize)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        let b = bytes[i];
        if b == b'{' {
            if let Some(len) = placeholder_len(&line[i..]) {
                i += len;
                continue;
            }
            return None;
        }
        if matches!(b, b'`' | b'~') && bytes[i + 1] == b && bytes[i + 2] == b {
            let len = bytes[i..].iter().take_while(|&&c| c == b).count();
            return Some((i, b, len));
        }
        i += 1;
    }
    None
}

fn scan_fenced_json(t: &str) -> Option<Option<Value>> {
    let mut offset = 0usize;
    while offset < t.len() {
        let line_end = t[offset..].find('\n').map_or(t.len(), |i| offset + i);
        let line = &t[offset..line_end];
        let next_offset = (line_end + 1).min(t.len());
        if let Some((pos, ch, fence_len)) = find_fence_on_line(line) {
            let rest_of_line = &line[pos + fence_len..];
            let inline_body = rest_of_line.find('{').and_then(|brace| {
                is_valid_fence_info(rest_of_line[..brace].trim())
                    .then_some(&t[offset + pos + fence_len + brace..])
            });
            let multiline_body =
                is_valid_fence_info(rest_of_line.trim()).then_some(&t[next_offset..]);
            if let Some(body) = inline_body.or(multiline_body) {
                if has_open_json_container(&t[..offset + pos]) {
                    return Some(None);
                }
                if let Some((UniqueJson(val), after_obj)) = parse_leading_object::<UniqueJson>(body)
                {
                    let tail =
                        strip_pure_closing_fence(after_obj, ch, fence_len).unwrap_or(after_obj);
                    return Some((!tail_starts_json_or_fence(tail)).then_some(val));
                }
                if parse_leading_object::<Value>(body).is_some() {
                    return Some(None);
                }
                if inline_body.is_none() {
                    offset = next_offset;
                    while offset < t.len() {
                        let end = t[offset..].find('\n').map_or(t.len(), |i| offset + i);
                        let cl = t[offset..end].trim_start();
                        let cl_len = cl.bytes().take_while(|&b| b == ch).count();
                        offset = (end + 1).min(t.len());
                        if cl_len >= fence_len && cl[cl_len..].trim().is_empty() {
                            break;
                        }
                    }
                    continue;
                }
            }
        }
        offset = next_offset;
    }
    None
}

/// Parses a reply that should be JSON without duplicate object keys: the whole
/// text, a fenced ``` / ~~~ block, the last top-level JSON line (JSONL), or
/// the first top-level leading `{…}` object. Leading closed reasoning blocks
/// (`<think>…</think>`) are stripped before extraction so draft JSON inside
/// internal reasoning is never extracted as a final answer, and an earlier
/// object is never returned when trailing text begins another incomplete JSON
/// object or code fence. A complete JSON object followed solely by trailing
/// end-of-turn markers (`<|im_end|>`, `<|eot_id|>`, `<|endoftext|>`,
/// `<|end_of_text|>`) is accepted only when the remaining text parses directly
/// as a single JSON object with no extra text or remaining markup.
pub fn parse_json_text(text: &str) -> Option<Value> {
    let t = text.trim();
    if let Some(v) = parse_unique_json(t) {
        return Some(v);
    }
    let Some(t) = strip_leading_reasoning_blocks(t) else {
        return parse_exact_object_with_trailing_end_marker(t);
    };
    if let Some(v) = parse_unique_json(t) {
        return Some(v);
    }
    if let Some(fenced) = scan_fenced_json(t) {
        return fenced;
    }
    if t.contains('\n') {
        let trimmed_end = t.trim_end();
        let line_start = trimmed_end.rfind('\n').map_or(0, |i| i + 1);
        let last = trimmed_end[line_start..].trim();
        if !last.is_empty() && !has_open_json_container(&trimmed_end[..line_start]) {
            if let Some(v) = parse_unique_json(last).filter(Value::is_object) {
                return Some(v);
            }
            if serde_json::from_str::<Value>(last).is_ok_and(|v| v.is_object()) {
                return None;
            }
        }
    }
    let start = t.find('{')?;
    if has_open_json_container(&t[..start]) {
        return None;
    }
    let (UniqueJson(val), tail) = parse_leading_object::<UniqueJson>(&t[start..])?;
    (!tail_starts_json_or_fence(tail)).then_some(val)
}

/// Stop the whole dictation step. Retrying a refusal would send the text again.
pub(super) const DICTATION_REPLY_BLOCKED: &str = "dictation_reply_blocked";

fn blocked_reply() -> Error {
    Error::Service {
        code: DICTATION_REPLY_BLOCKED,
        message: "The provider did not return a complete, unambiguous dictation.".into(),
    }
}

/// An HTTP or process error can also carry a terminal refusal. Missing
/// or malformed output leaves the transport's original diagnosis intact.
pub(super) fn check_dictation_failure(reply: Result<Value, Error>) -> Result<(), Error> {
    match reply {
        Err(error) if error.code() == DICTATION_REPLY_BLOCKED => Err(error),
        _ => Ok(()),
    }
}

fn filtered(value: &Value) -> bool {
    value["filtered"] == true
        || value.as_object().is_some_and(|categories| {
            categories
                .values()
                .any(|category| category["filtered"] == true)
        })
}

fn policy_code(code: &str) -> bool {
    matches!(
        code,
        "content_filter"
            | "content_filtered"
            | "content_policy_violation"
            | "responsibleaipolicyviolation"
            | "safety"
            | "recitation"
            | "model_length"
            | "blocked"
            | "truncated"
            | "refusal"
            | "refused"
            | "prohibited_content"
            | "blocklist"
            | "filtered"
    )
}

fn policy_block(value: &Value) -> bool {
    let content =
        |v: &Value| filtered(&v["content_filter_results"]) || filtered(&v["content_filter_result"]);
    let prompt = |v: &Value| filtered(v) || content(v);
    value["filtered"] == true
        || content(value)
        || ["prompt_filter_results", "prompt_filter_result"]
            .iter()
            .any(|key| match &value[*key] {
                Value::Array(items) => items.iter().any(prompt),
                item => prompt(item),
            })
        || ["code", "type"]
            .iter()
            .filter_map(|key| value[*key].as_str())
            .any(|code| policy_code(&code.trim().to_ascii_lowercase()))
}

/// A generic interruption invalidates a candidate answer. On a failed
/// transport it can be the very reason to negotiate or retry.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DictationReply {
    Candidate,
    TransportError,
}

/// Inspect provider metadata only. A stop reason can also be a token ID or
/// a literal stop sequence. Never search the dictated text for these words.
fn check_dictation_status(value: &Value, reply: DictationReply) -> Result<(), Error> {
    let error = &value["error"];
    for metadata in [
        value,
        error,
        &error["innererror"],
        &error["inner_error"],
        &value["innererror"],
        &value["inner_error"],
    ] {
        if metadata.is_object() && dictation_blocked(metadata, reply) {
            return Err(blocked_reply());
        }
    }
    Ok(())
}

fn dictation_blocked(value: &Value, reply: DictationReply) -> bool {
    let interrupted = |reason: &str| {
        matches!(
            reason,
            "failed"
                | "cancelled"
                | "canceled"
                | "aborted"
                | "interrupted"
                | "error"
                | "timeout"
                | "timed_out"
        )
    };
    // Only the finish field describes completion exclusively. A stop
    // reason may instead contain the literal sequence or token that matched.
    let unfinished = ["finish_reason", "finishReason"]
        .iter()
        .any(|key| match &value[*key] {
            Value::Null => false,
            Value::String(reason) => {
                let reason = reason.trim().to_ascii_lowercase();
                !matches!(reason.as_str(), "stop" | "end_turn" | "eos")
                    && (reply == DictationReply::Candidate || !interrupted(&reason))
            }
            _ => true,
        });
    let failed = ["stop_reason", "stopReason", "status", "subtype"]
        .iter()
        .filter_map(|key| value.get(key)?.as_str())
        .any(|reason| {
            let reason = reason.trim().to_ascii_lowercase();
            policy_code(&reason)
                || matches!(
                    reason.as_str(),
                    "length"
                        | "max_tokens"
                        | "maxtokens"
                        | "max_output_tokens"
                        | "maxoutputtokens"
                        | "max_completion_tokens"
                        | "maxcompletiontokens"
                        | "model_context_window_exceeded"
                        | "context_length_exceeded"
                        | "error_max_turns"
                        | "max_turns"
                        | "pause_turn"
                        | "incomplete"
                )
                || (reply == DictationReply::Candidate && interrupted(&reason))
        });
    let refused = value.get("refusal").is_some_and(|v| match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.trim().is_empty(),
        _ => true,
    });
    unfinished
        || failed
        || refused
        || policy_block(value)
        || ["blocked", "truncated", "refused"]
            .iter()
            .any(|key| value.get(key).and_then(Value::as_bool) == Some(true))
        || value
            .get("incomplete_details")
            .is_some_and(|v| !v.is_null())
}

/// Check the envelope before extracting any content. A duplicate key could
/// mask a refusal even if the last value looks like a complete answer.
pub(super) fn parse_dictation_json(text: &str) -> Result<Value, Error> {
    let UniqueJson(body) = serde_json::from_str(text).map_err(|error| {
        if error.is_data() {
            blocked_reply()
        } else {
            Error::Schema("Invalid dictation JSON.".into())
        }
    })?;
    Ok(body)
}

fn check_envelope(body: &Value, reply: DictationReply) -> Result<(), Error> {
    check_dictation_status(body, reply)?;
    for path in ["/message", "/choices/0", "/choices/0/message"] {
        if let Some(metadata) = body.pointer(path) {
            check_dictation_status(metadata, reply)?;
        }
    }
    Ok(())
}

pub(super) fn parse_dictation_envelope(text: &str, reply: DictationReply) -> Result<Value, Error> {
    let body = parse_dictation_json(text)?;
    check_envelope(&body, reply)?;
    Ok(body)
}

fn dictation_text(value: Value) -> Result<Value, Error> {
    if value.as_object().is_some_and(|map| map.len() == 1) && value["text"].is_string() {
        Ok(value)
    } else {
        Err(Error::Schema("Expected one dictation text field.".into()))
    }
}

pub(super) fn parse_dictation_text(text: &str) -> Result<Value, Error> {
    dictation_text(parse_dictation_envelope(text, DictationReply::Candidate)?)
}

/// Decode a JSON document rejecting duplicate object keys at any depth.
pub(super) fn parse_unique_json(text: &str) -> Option<Value> {
    serde_json::from_str::<UniqueJson>(text)
        .ok()
        .map(|value| value.0)
}

struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        decoder.deserialize_any(UniqueJsonVisitor).map(Self)
    }
}

struct UniqueJsonVisitor;

impl<'de> Visitor<'de> for UniqueJsonVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON without duplicate object keys")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Value, M::Error> {
        let mut object = Map::new();
        while let Some((key, UniqueJson(value))) = input.next_entry()? {
            if object.insert(key, value).is_some() {
                return Err(de::Error::custom("duplicate object key"));
            }
        }
        Ok(Value::Object(object))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut input: S) -> Result<Value, S::Error> {
        let mut values = Vec::new();
        while let Some(UniqueJson(value)) = input.next_element()? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Value, E> {
        Ok(Value::from(value))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
}

/// The reply inside a CLI's JSON envelope: the first of `keys` holding an
/// object (or a string that parses as JSON); with no keys, the whole value.
pub fn unwrap_envelope(
    envelope: Value,
    keys: &[String],
    parse: fn(&str) -> Option<Value>,
) -> Result<Value, String> {
    if keys.is_empty() {
        return Ok(envelope);
    }
    let Value::Object(mut map) = envelope else {
        return Err("output is not a JSON object".into());
    };
    for key in keys {
        match map.remove(key) {
            Some(v @ Value::Object(_)) => return Ok(v),
            Some(Value::String(s)) => {
                if let Some(v) = parse(&s) {
                    return Ok(v);
                }
            }
            _ => {}
        }
    }
    Err(format!(
        "no JSON reply under any of the keys {}",
        keys.join(", ")
    ))
}

/// Take the first output value supplied by the CLI. A malformed reply at
/// that key fails the attempt, even when the envelope also includes a result.
pub(super) fn unwrap_dictation_envelope(
    envelope: Value,
    keys: &[String],
    reply: DictationReply,
) -> Result<Value, Error> {
    check_envelope(&envelope, reply)?;
    if keys.is_empty() {
        return dictation_text(envelope);
    }
    let Value::Object(mut map) = envelope else {
        return Err(Error::Schema("Expected a dictation object.".into()));
    };
    for key in keys {
        match map.remove(key) {
            Some(Value::String(text)) => {
                return dictation_text(parse_dictation_envelope(&text, reply)?);
            }
            None | Some(Value::Null) => {}
            Some(value) => {
                check_dictation_status(&value, reply)?;
                return dictation_text(value);
            }
        }
    }
    Err(Error::Schema("Missing dictation reply.".into()))
}

/// Checks `value` against the JSON Schema subset BroScribe's schemas use:
/// `type` (string or list), `properties`, `required`, `additionalProperties:
/// false`, `items`, `enum`, `minimum`/`maximum`, `minLength`/`maxLength`,
/// `minItems`/`maxItems`. Other keywords are ignored.
pub fn check_schema(value: &Value, schema: &Value) -> Result<(), String> {
    check_at(value, schema, "$")
}

fn type_matches(value: &Value, ty: &str) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn check_at(value: &Value, schema: &Value, path: &str) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(ty) = schema.get("type") {
        let ok = match ty {
            Value::String(t) => type_matches(value, t),
            Value::Array(ts) => ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| type_matches(value, t)),
            _ => true,
        };
        if !ok {
            return Err(format!("{path}: expected type {ty}"));
        }
    }
    if let Some(Value::Array(allowed)) = schema.get("enum")
        && !allowed.contains(value)
    {
        return Err(format!("{path}: not one of the allowed values"));
    }
    match value {
        Value::Number(n) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
                && (x.is_nan() || x < min)
            {
                return Err(format!("{path}: below the minimum {min}"));
            }
            if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
                && (x.is_nan() || x > max)
            {
                return Err(format!("{path}: above the maximum {max}"));
            }
        }
        Value::String(s) => {
            let len = s.chars().count() as u64;
            if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
                && len < min
            {
                return Err(format!("{path}: shorter than {min} characters"));
            }
            if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
                && len > max
            {
                return Err(format!("{path}: longer than {max} characters"));
            }
        }
        Value::Array(items) => {
            let len = items.len() as u64;
            if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
                && len < min
            {
                return Err(format!("{path}: fewer than {min} items"));
            }
            if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
                && len > max
            {
                return Err(format!("{path}: more than {max} items"));
            }
            if let Some(item_schema) = schema.get("items") {
                for (i, item) in items.iter().enumerate() {
                    check_at(item, item_schema, &format!("{path}[{i}]"))?;
                }
            }
        }
        Value::Object(map) => check_object(map, schema, path)?,
        _ => {}
    }
    Ok(())
}

fn check_object(
    map: &Map<String, Value>,
    schema: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    let props = schema.get("properties").and_then(Value::as_object);
    if let Some(Value::Array(required)) = schema.get("required") {
        for key in required.iter().filter_map(Value::as_str) {
            if !map.contains_key(key) {
                return Err(format!("{path}: missing required property `{key}`"));
            }
        }
    }
    let closed = schema.get("additionalProperties") == Some(&Value::Bool(false));
    for (key, v) in map {
        match props.and_then(|p| p.get(key)) {
            Some(sub) => check_at(v, sub, &format!("{path}.{key}"))?,
            None if closed => {
                // Only the key's length, never its text: keys come from the model.
                return Err(format!(
                    "{path}: unexpected property ({} characters)",
                    key.chars().count()
                ));
            }
            None => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_fenced_jsonl_and_embedded() {
        assert_eq!(parse_json_text(" {\"a\":1} ").unwrap(), json!({"a":1}));
        assert_eq!(
            parse_json_text("Here:\n```json\n{\"a\":2}\n```\n").unwrap(),
            json!({"a":2})
        );
        assert_eq!(
            parse_json_text("{\"type\":\"start\"}\n{\"a\":3}\n").unwrap(),
            json!({"a":3})
        );
        assert_eq!(
            parse_json_text("text {\"a\":4} more").unwrap(),
            json!({"a":4})
        );
        assert!(parse_json_text("no json here").is_none());

        // Draft JSON solely inside internal reasoning tags is never extracted.
        assert!(parse_json_text("<think>\n{\"summary\":\"Internal draft\"}\n</think>").is_none());
        assert!(parse_json_text("<think>\n{\"summary\":\"Unclosed draft\"}").is_none());
        assert!(
            parse_json_text(
                "<think>outer <think>inner</think> {\"summary\":\"still inside\"}\n</think>"
            )
            .is_none()
        );
        assert!(parse_json_text("Draft:\n<think>\n{\"summary\":\"Internal\"}\n</think>").is_none());
        assert!(parse_json_text("{\"summary\":\"Draft\"}\n</think>").is_none());
        assert!(parse_json_text("{\"summary\":\"Final\"}\n<think>oops</think>").is_none());

        // Unambiguous final JSON following a closed reasoning block is accepted.
        assert_eq!(
            parse_json_text(
                "<think>Draft {\"summary\":\"ignore\"}</think>\n{\"summary\":\"Final\"}"
            )
            .unwrap(),
            json!({"summary": "Final"})
        );
        assert_eq!(
            parse_json_text("<think>Draft</think>\n```json\n{\"summary\":\"Fenced\"}\n```")
                .unwrap(),
            json!({"summary": "Fenced"})
        );

        // Complete JSON object followed solely by trailing end-of-turn model
        // markers is accepted strictly as a single object, without accepting
        // drafts, unclosed reasoning, multiple objects, embedded markup, or
        // extra text.
        assert_eq!(
            parse_json_text("{\"summary\":\"Final\"}<|im_end|>").unwrap(),
            json!({"summary": "Final"})
        );
        assert_eq!(
            parse_json_text("{\"summary\":\"Final\"}\n<|eot_id|>").unwrap(),
            json!({"summary": "Final"})
        );
        assert_eq!(
            parse_json_text("<think>draft</think>\n{\"summary\":\"Final\"}<|im_end|>").unwrap(),
            json!({"summary": "Final"})
        );
        assert!(parse_json_text("<think>\n{\"summary\":\"Draft\"}\n</think><|im_end|>").is_none());
        assert!(parse_json_text("<think>\n{\"summary\":\"Unclosed\"}<|im_end|>").is_none());
        assert!(parse_json_text("{\"summary\":\"A\"}\n{\"summary\":\"B\"}<|im_end|>").is_none());
        assert!(parse_json_text("Here: {\"summary\":\"A\"}<|im_end|>").is_none());
        assert!(parse_json_text("{\"summary\":\"A\"} extra<|im_end|>").is_none());
        assert!(parse_json_text("{\"summary\":\"<|im_end|>\"}<|im_end|>").is_none());
        assert!(parse_json_text("<|im_start|>{\"summary\":\"A\"}<|im_end|>").is_none());
        assert!(parse_json_text("{\"summary\":\"Draft\"}\n</think><|im_end|>").is_none());

        // Incomplete second JSON object or structured correction (JSON string
        // array or bare JSON key-value line) after an earlier object is rejected,
        // while prose notes, timestamps, references and valid ANSI CSI prefixes
        // stay accepted without accepting genuinely open JSON containers.
        assert!(parse_json_text("{\"a\":1}\n{\"a\":\"cut").is_none());
        assert!(parse_json_text("{\"a\":1} {\"a\":\"cut").is_none());
        assert!(parse_json_text("```json\n{\"a\":1}\n```\n{\"a\":\"cut").is_none());
        assert!(parse_json_text("{\"a\":1}\nCorrection:\n[\"No.\"]").is_none());
        assert!(parse_json_text("{\"a\":1}\n\"markdown\": \"No.\"").is_none());
        assert_eq!(
            parse_json_text("{\"a\":1}\n[00:12:34] Note: [1] {{S#}}").unwrap(),
            json!({"a": 1})
        );
        assert_eq!(
            parse_json_text("\x1b[2mINFO\x1b[0m\n```json\n{\"a\":1}\n```").unwrap(),
            json!({"a": 1})
        );
        assert!(parse_json_text("[\n```json\n{\"a\":1}\n```").is_none());
        // Pretty JSON with populated string lists, surrounding prose, scalar line,
        // uppercase fence, or unclosed fence is preserved.
        let pretty = "{\n  \"a\": 1,\n  \"tags\": [\n    \"release\",\n    \"support\"\n  ]\n}";
        let expected = json!({"a": 1, "tags": ["release", "support"]});
        assert_eq!(
            parse_json_text(&format!("Here:\n\n{pretty}")).unwrap(),
            expected
        );
        assert_eq!(
            parse_json_text(&format!("{pretty}\n\nDone.")).unwrap(),
            expected
        );
        assert_eq!(parse_json_text(&format!("{pretty}\n1")).unwrap(), expected);
        assert_eq!(
            parse_json_text(&format!("```JSON\n{pretty}\n```")).unwrap(),
            expected
        );
        assert_eq!(
            parse_json_text(&format!("```json\n{pretty}")).unwrap(),
            expected
        );

        // CLI JSON envelope wrapping a think-only draft is rejected on unwrap.
        let keys = ["result".to_owned()];
        assert!(
            unwrap_envelope(
                json!({"result": "<think>\n{\"summary\":\"Internal draft\"}\n</think>"}),
                &keys,
                parse_json_text,
            )
            .is_err()
        );
    }

    #[test]
    fn unwraps_envelopes() {
        let keys = vec!["structured_output".to_string(), "result".to_string()];
        let env = json!({"type":"result","structured_output":{"x":1},"result":"ignored"});
        assert_eq!(
            unwrap_envelope(env, &keys, parse_json_text).unwrap(),
            json!({"x":1})
        );
        let env = json!({"type":"result","result":"```json\n{\"x\":2}\n```"});
        assert_eq!(
            unwrap_envelope(env, &keys, parse_json_text).unwrap(),
            json!({"x":2})
        );
        assert!(unwrap_envelope(json!({"result":"plain words"}), &keys, parse_json_text).is_err());
        assert!(
            unwrap_dictation_envelope(
                json!({"structured_output": [1], "result": {"text": "fallback"}}),
                &keys,
                DictationReply::Candidate
            )
            .is_err()
        );
        assert_eq!(
            unwrap_envelope(json!({"y":1}), &[], parse_json_text).unwrap(),
            json!({"y":1})
        );
    }

    #[test]
    fn schema_subset() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["s", "n", "list"],
            "properties": {
                "s": {"type": "string", "maxLength": 5},
                "n": {"type": ["number", "null"], "minimum": 0},
                "list": {"type": "array", "items": {"enum": ["a", "b"]}},
            }
        });
        assert!(check_schema(&json!({"s":"ok","n":null,"list":["a"]}), &schema).is_ok());
        assert!(check_schema(&json!({"s":"ok","n":1.5,"list":[]}), &schema).is_ok());
        let err = check_schema(&json!({"s":"secret words","n":1,"list":[]}), &schema).unwrap_err();
        assert!(err.contains("$.s") && !err.contains("secret"), "{err}");
        assert!(check_schema(&json!({"s":"x","n":-1,"list":[]}), &schema).is_err());
        let err = check_schema(&json!({"s":"x","n":1,"list":["secret"]}), &schema).unwrap_err();
        assert!(
            err.contains("$.list[0]") && !err.contains("secret"),
            "{err}"
        );
        let err = check_schema(&json!({"s":"x","n":1,"list":[],"secret":1}), &schema).unwrap_err();
        assert!(!err.contains("secret"), "{err}");
        assert!(check_schema(&json!({"s":"x","list":[]}), &schema).is_err());
        assert!(check_schema(&json!([1]), &schema).is_err());
    }
}
