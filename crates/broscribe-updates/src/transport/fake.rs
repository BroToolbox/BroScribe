//! The in-memory [`Transport`] of the updater's tests.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use super::*;

/// One hop recorded by [`FakeTransport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedRequest {
    pub url: String,
    pub accept_gzip: bool,
    pub if_none_match: Option<String>,
    pub if_modified_since: Option<String>,
    pub range_offset: Option<u64>,
    pub if_range: Option<String>,
}

#[derive(Clone)]
struct FakeResource {
    body: Vec<u8>,
    validators: ResponseValidators,
    ignore_range: bool,
}

#[derive(Default)]
struct FakeTransportState {
    bodies: HashMap<String, FakeResource>,
    redirects: HashMap<String, Option<String>>,
    cancel_after: Option<(Cancel, u64)>,
    drop_after: HashMap<String, VecDeque<u64>>,
    requests: Vec<RecordedRequest>,
}

/// Deterministic [`Transport`] serving in-memory bodies with the same
/// bounds, redirect policy and cancellation points as [`HttpsTransport`].
#[derive(Clone, Default)]
pub struct FakeTransport {
    state: Arc<Mutex<FakeTransportState>>,
}

impl FakeTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn serve(&self, url: &str, body: Vec<u8>) {
        self.serve_with_validators(url, body, None, None);
    }

    /// Serves `body` with optional `ETag` and `Last-Modified` validators.
    pub fn serve_with_validators(
        &self,
        url: &str,
        body: Vec<u8>,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) {
        self.serve_with_response_validators(
            url,
            body,
            ResponseValidators {
                etag: etag.map(str::to_owned),
                last_modified: last_modified.map(str::to_owned),
                date: None,
            },
        );
    }

    /// Serves `body` with explicit [`ResponseValidators`] (including `Date`).
    pub fn serve_with_response_validators(
        &self,
        url: &str,
        body: Vec<u8>,
        validators: ResponseValidators,
    ) {
        self.state.lock().unwrap().bodies.insert(
            url.to_owned(),
            FakeResource {
                body,
                validators,
                ignore_range: false,
            },
        );
    }

    /// Causes `url` to ignore `Range` requests and answer `200 OK` with the full body.
    pub fn ignore_range(&self, url: &str, ignore: bool) {
        if let Some(resource) = self.state.lock().unwrap().bodies.get_mut(url) {
            resource.ignore_range = ignore;
        }
    }

    /// Scripts transient mid-stream connection drops on successive requests to
    /// `url`; each entry is the number of bytes delivered before failing with
    /// `ConnectionReset`.
    pub fn drop_after(&self, url: &str, cuts: impl IntoIterator<Item = u64>) {
        self.state
            .lock()
            .unwrap()
            .drop_after
            .insert(url.to_owned(), cuts.into_iter().collect());
    }

    /// Answers `url` with a redirect.
    pub fn redirect(&self, url: &str) {
        self.state
            .lock()
            .unwrap()
            .redirects
            .insert(url.to_owned(), None);
    }

    /// Answers with a redirect to an explicit URL.
    pub fn redirect_to(&self, url: &str, location: &str) {
        self.state
            .lock()
            .unwrap()
            .redirects
            .insert(url.to_owned(), Some(location.to_owned()));
    }

    /// Cancels `cancel` once `bytes` bytes of any body were delivered.
    pub fn cancel_after(&self, cancel: Cancel, bytes: u64) {
        self.state.lock().unwrap().cancel_after = Some((cancel, bytes));
    }

    /// URLs requested so far.
    pub fn requests(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .map(|r| r.url.clone())
            .collect()
    }

    /// Detailed requests (including headers per hop) recorded so far.
    pub fn recorded_requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }
}

struct CancellingReader<'a> {
    body: &'a [u8],
    sent: u64,
    trigger: Option<(Cancel, u64)>,
    drop_at: Option<u64>,
}

impl Read for CancellingReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some((cancel, at)) = &self.trigger
            && self.sent >= *at
        {
            cancel.cancel();
        }
        if let Some(at) = self.drop_at {
            if self.sent >= at {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    "synthetic mid-stream drop",
                ));
            }
            let remaining = (at - self.sent).min(usize::MAX as u64) as usize;
            let n = buf.len().min(self.body.len()).min(4096).min(remaining);
            buf[..n].copy_from_slice(&self.body[..n]);
            self.body = &self.body[n..];
            self.sent += n as u64;
            return Ok(n);
        }
        let n = buf.len().min(self.body.len()).min(4096);
        buf[..n].copy_from_slice(&self.body[..n]);
        self.body = &self.body[n..];
        self.sent += n as u64;
        Ok(n)
    }
}

fn etag_weak_matches(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> &str {
        let s = s.trim();
        s.strip_prefix("W/").unwrap_or(s)
    }
    norm(a) == norm(b)
}

fn if_range_matches(if_range: &str, validators: &ResponseValidators) -> bool {
    let if_range = if_range.trim();
    if is_strong_etag(if_range) {
        validators
            .etag
            .as_deref()
            .map(str::trim)
            .is_some_and(|etag| is_strong_etag(etag) && etag == if_range)
    } else if is_valid_http_date(if_range) {
        validators
            .last_modified
            .as_deref()
            .map(str::trim)
            .is_some_and(|lm| is_valid_http_date(lm) && lm == if_range)
    } else {
        false
    }
}

impl Transport for FakeTransport {
    fn fetch_with(
        &self,
        request: &FetchRequest<'_>,
        sink: &mut dyn BodySink,
        cancel: &Cancel,
    ) -> Result<FetchOutcome> {
        let original = request.url;
        let has_conditional =
            request.if_none_match.is_some() || request.if_modified_since.is_some();
        let ((resource, trigger, drop_at), sent_target_headers, resolved_resource_id) =
            follow_release_redirects(
                request.url,
                cancel,
                |url, send_target_headers, resolved_resource_id| {
                    let resource_matches = request
                        .expected_resource_id
                        .is_none_or(|expected| resolved_resource_id == Some(expected));
                    let send_conditional = send_target_headers
                        && request.range.is_none()
                        && has_conditional
                        && resource_matches;
                    let mut state = self.state.lock().unwrap();
                    state.requests.push(RecordedRequest {
                        url: url.to_owned(),
                        accept_gzip: send_target_headers
                            && request.accept_gzip
                            && request.range.is_none(),
                        if_none_match: send_conditional
                            .then_some(request.if_none_match)
                            .flatten()
                            .map(str::to_owned),
                        if_modified_since: send_conditional
                            .then_some(request.if_modified_since)
                            .flatten()
                            .map(str::to_owned),
                        range_offset: send_target_headers
                            .then_some(request.range.map(|r| r.offset))
                            .flatten(),
                        if_range: send_target_headers
                            .then_some(request.range.and_then(|r| r.if_range))
                            .flatten()
                            .map(str::to_owned),
                    });
                    if let Some(location) = state.redirects.get(url) {
                        return Ok(Hop::Redirect(302, location.clone(), ()));
                    }
                    let resource = state
                        .bodies
                        .get(url)
                        .cloned()
                        .ok_or_else(|| status_error(original, 404))?;
                    let drop_at = state.drop_after.get_mut(url).and_then(VecDeque::pop_front);
                    Ok(Hop::Final((resource, state.cancel_after.clone(), drop_at)))
                },
                |()| {},
            )?;
        let resource_matches = request
            .expected_resource_id
            .is_none_or(|expected| resolved_resource_id.as_deref() == Some(expected));
        if sent_target_headers && request.range.is_none() && resource_matches {
            let not_modified = if let Some(inm) = request.if_none_match {
                resource
                    .validators
                    .etag
                    .as_deref()
                    .is_some_and(|etag| etag_weak_matches(inm, etag))
            } else if let Some(ims) = request.if_modified_since {
                resource
                    .validators
                    .last_modified
                    .as_deref()
                    .is_some_and(|lm| lm.trim() == ims.trim())
            } else {
                false
            };
            if not_modified {
                return Ok(FetchOutcome::NotModified);
            }
        }
        if let Some(range) = request.range {
            let range_ok = sent_target_headers
                && !resource.ignore_range
                && range.offset > 0
                && range.offset < range.total_size
                && range
                    .if_range
                    .is_none_or(|v| if_range_matches(v, &resource.validators));
            if range_ok {
                if resource.body.len() as u64 != range.total_size {
                    return Err(fail(
                        codes::TRANSFER_FAILED,
                        "synthetic ranged resource total differs from expected size",
                    ));
                }
                let expected_remaining = range.total_size - range.offset;
                sink.on_headers(&resource.validators);
                let mut reader = CancellingReader {
                    body: &resource.body[range.offset as usize..],
                    sent: 0,
                    trigger,
                    drop_at,
                };
                let bytes = copy_bounded(&mut reader, sink, expected_remaining, cancel)?;
                return Ok(FetchOutcome::Body {
                    bytes,
                    validators: resource.validators,
                    resource_id: resolved_resource_id,
                    partial: true,
                    content_length: Some(expected_remaining),
                });
            }
            sink.reset()?;
        }
        let body_limit = request
            .range
            .map_or(request.limit, |range| range.total_size);
        let announced = resource.body.len() as u64;
        sink.on_headers(&resource.validators);
        let mut reader = CancellingReader {
            body: &resource.body,
            sent: 0,
            trigger,
            drop_at,
        };
        let bytes = copy_bounded(&mut reader, sink, body_limit, cancel)?;
        Ok(FetchOutcome::Body {
            bytes,
            validators: resource.validators,
            resource_id: resolved_resource_id,
            partial: false,
            content_length: Some(announced),
        })
    }
}
