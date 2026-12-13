//! HTTPS transfers with bounded bodies/socket I/O and cooperative cancellation.
//! Native certificate evaluation can outlive socket budgets or cancellation.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use broscribe_core::Result;
use broscribe_platform::TrustStore;

use crate::{codes, fail};

/// Cooperative cancellation shared with the caller (UI or CLI).
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// [`codes::CANCELLED`] once cancelled.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(fail(codes::CANCELLED, "the update was cancelled"));
        }
        Ok(())
    }
}

/// Optional HTTP cache/range validators carried on a response.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponseValidators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub date: Option<String>,
}

/// Byte-range resume parameters for an archive download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeRequest<'a> {
    /// Byte offset already written locally (`0 < offset < total_size`).
    pub offset: u64,
    /// Signed total artifact length.
    pub total_size: u64,
    /// Strong `ETag` (not weak `W/`) or `Last-Modified` for `If-Range`.
    pub if_range: Option<&'a str>,
}

/// Parameters for one GET transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchRequest<'a> {
    pub url: &'a str,
    pub limit: u64,
    /// Requests `Accept-Encoding: gzip` on the target host when not ranged.
    pub accept_gzip: bool,
    pub if_none_match: Option<&'a str>,
    pub if_modified_since: Option<&'a str>,
    /// Resolved resource identity (`https://github.com/.../releases/download/<tag>/<name>`
    /// or custom mirror URL without query string) that conditional validators belong to.
    /// Conditional headers are sent only when `None` or matching the resolved hop.
    pub expected_resource_id: Option<&'a str>,
    pub range: Option<RangeRequest<'a>>,
}

/// Result of [`Transport::fetch_with`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchOutcome {
    /// The server answered `304 Not Modified` for the sent validator(s).
    NotModified,
    /// The server delivered a full (`200 OK`, `partial: false`) or ranged
    /// (`206 Partial Content`, `partial: true`) body.
    Body {
        bytes: u64,
        validators: ResponseValidators,
        /// Resolved resource identity (tag URL for GitHub releases, feed URL
        /// without query string for custom mirrors) when known.
        resource_id: Option<String>,
        partial: bool,
        /// Exact `Content-Length` announced by the server when present.
        /// `None` for close-delimited, chunked, or transparently decompressed bodies.
        content_length: Option<u64>,
    },
}

/// Destination for streamed response bytes supporting full-body reset and
/// header validator observation before body streaming starts.
pub trait BodySink: Write {
    /// Called once response headers are accepted, before any body bytes of
    /// that response are written.
    fn on_headers(&mut self, _validators: &ResponseValidators) {}

    /// Resets the sink before streaming a full (`200 OK`) replacement body
    /// after a ranged request was answered with `200 OK` instead of `206`.
    fn reset(&mut self) -> Result<()> {
        Ok(())
    }
}

impl BodySink for Vec<u8> {
    fn reset(&mut self) -> Result<()> {
        self.clear();
        Ok(())
    }
}

struct WriteOnlySink<'a>(&'a mut dyn Write);

impl Write for WriteOnlySink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl BodySink for WriteOnlySink<'_> {}

/// One GET transfer.
pub trait Transport: Send + Sync {
    /// Writes the body of `url` to `sink` and returns its length. More than
    /// `limit` bytes is [`codes::SIZE_MISMATCH`]; a redirect outside the release
    /// policy is [`codes::REDIRECT_REFUSED`]. A 404 from the built-in feed
    /// reports [`broscribe_core::Error::NotFound`]; other HTTP or transport
    /// failures use [`codes::TRANSFER_FAILED`]. `cancel` is honoured between
    /// reads ([`codes::CANCELLED`]).
    fn fetch(&self, url: &str, limit: u64, sink: &mut dyn Write, cancel: &Cancel) -> Result<u64>;

    /// Performs a GET with optional gzip encoding, conditional validators
    /// (`If-None-Match` / `If-Modified-Since`), or byte-range resume (`Range` /
    /// `If-Range`). Default implementations fall back to [`Self::fetch`].
    fn fetch_with(
        &self,
        request: &FetchRequest<'_>,
        sink: &mut dyn BodySink,
        cancel: &Cancel,
    ) -> Result<FetchOutcome> {
        if request.range.is_some() {
            sink.reset()?;
        }
        let bytes = self.fetch(request.url, request.limit, sink, cancel)?;
        Ok(FetchOutcome::Body {
            bytes,
            validators: ResponseValidators::default(),
            resource_id: None,
            partial: false,
            content_length: Some(bytes),
        })
    }
}

const CHUNK: usize = 64 * 1024;
/// Maximum redirect response body drained so `ureq` returns the pooled
/// `github.com` TLS connection cleanly without risking unbounded reads.
const REDIRECT_DRAIN_LIMIT: u64 = 8 * 1024;
/// Compressed-wire headroom above the decompressed cap for gzip responses
/// (bounds empty-frame gzip tarpit streams while allowing incompressible inputs).
const GZIP_WIRE_HEADROOM: u64 = 64 * 1024;
/// Maximum byte length of a single cached `ETag` or `Last-Modified` header value.
const MAX_VALIDATOR_BYTES: usize = 512;

/// Validates a cached HTTP validator header value (`Last-Modified` or `ETag`
/// outer bounds): non-empty, trimmed, within [`MAX_VALIDATOR_BYTES`], and
/// restricted to visible ASCII + space (`0x20..=0x7e`, no CR/LF/CTLs).
pub(crate) fn is_valid_validator(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_VALIDATOR_BYTES
        && value == value.trim()
        && value.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

fn is_opaque_etag(value: &str) -> bool {
    value.len() >= 2
        && value.starts_with('"')
        && value.ends_with('"')
        && value[1..value.len() - 1]
            .bytes()
            .all(|b| b == 0x21 || (0x23..=0x7e).contains(&b))
}

/// Validates RFC 9110 §8.8.3 entity-tag syntax (`"..."` or `W/"..."`, never `*`,
/// no spaces, no internal double quotes, no CTLs).
pub(crate) fn is_valid_etag(value: &str) -> bool {
    is_valid_validator(value) && is_opaque_etag(value.strip_prefix("W/").unwrap_or(value))
}

/// Validates a strong RFC 9110 entity-tag (`"..."`, never weak `W/`).
pub(crate) fn is_strong_etag(etag: &str) -> bool {
    is_valid_validator(etag) && is_opaque_etag(etag)
}

/// Parses a canonical RFC 9110 §5.6.7 IMF-fixdate (e.g.
/// `"Sun, 06 Nov 1994 08:49:37 GMT"`), rejecting non-canonical offsets,
/// wrong weekdays, extra whitespace, or arbitrary strings like `"*"`.
pub(crate) fn parse_http_date(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if !is_valid_validator(value) || value.len() != 29 {
        return None;
    }
    let dt = chrono::DateTime::parse_from_rfc2822(value)
        .ok()?
        .with_timezone(&chrono::Utc);
    (dt.format("%a, %d %b %Y %H:%M:%S GMT").to_string() == value).then_some(dt)
}

/// Validates a canonical RFC 9110 §5.6.7 IMF-fixdate HTTP-date header value.
pub(crate) fn is_valid_http_date(value: &str) -> bool {
    parse_http_date(value).is_some()
}

/// Validates a persisted feed resource identity (HTTPS URL with no query string).
pub(crate) fn is_valid_resource_id(id: &str) -> bool {
    crate::settings::check_https_url(id).is_ok() && !id.contains('?')
}

fn strip_query(url: &str) -> &str {
    url.split('?').next().unwrap_or(url)
}

/// Selects a strong `ETag` (never weak `W/` per RFC 9110 §13.1.5), or falls back
/// to `Last-Modified` only when the server returned no `ETag` header at all and
/// the response `Date` is at least 1 second after `Last-Modified` (RFC 9110
/// §8.8.2.2 / §13.1.5 strong `Last-Modified` requirement).
pub(crate) fn select_if_range(validators: &ResponseValidators) -> Option<String> {
    if let Some(etag) = validators.etag.as_deref() {
        return is_strong_etag(etag).then(|| etag.to_owned());
    }
    let lm = validators.last_modified.as_deref()?;
    let lm_dt = parse_http_date(lm)?;
    let date_dt = parse_http_date(validators.date.as_deref()?)?;
    (date_dt.signed_duration_since(lm_dt) >= chrono::Duration::seconds(1)).then(|| lm.to_owned())
}

#[cfg(test)]
#[derive(Clone, Debug)]
struct LoopbackRoutes {
    github_origin: String,
    asset_origin: String,
}

#[cfg(test)]
impl LoopbackRoutes {
    fn rewrite(&self, url: &str) -> String {
        if let Some(rest) = url.strip_prefix("https://github.com") {
            return format!("{}{rest}", self.github_origin);
        }
        for host in [
            "https://release-assets.githubusercontent.com",
            "https://objects.githubusercontent.com",
            "https://github-releases.githubusercontent.com",
            "https://updates.example",
        ] {
            if let Some(rest) = url.strip_prefix(host) {
                return format!("{}{rest}", self.asset_origin);
            }
        }
        url.to_owned()
    }
}

/// [`Transport`] over `ureq`: HTTPS only, bounded GitHub release redirects,
/// identity default with per-request gzip for manifests, TLS uses the injected
/// platform strategy. Native evaluation may perform OS retrieval outside socket
/// deadlines; cancellation can wait for that handshake.
pub struct HttpsTransport {
    agent: ureq::Agent,
    #[cfg(test)]
    loopback: Option<LoopbackRoutes>,
}

impl HttpsTransport {
    /// Fails closed when the trust store is unreadable or empty.
    pub fn new(trust: &dyn TrustStore) -> Result<Self> {
        let policy = trust.tls_trust()?;
        if policy.root_count() == 0 {
            return Err(fail(
                "trust_store_unavailable",
                "the system trust store has no root certificates",
            ));
        }
        let roots = match policy {
            broscribe_platform::TlsTrust::Platform { .. } => ureq::tls::RootCerts::PlatformVerifier,
            broscribe_platform::TlsTrust::Certificates(roots) => ureq::tls::RootCerts::from(
                roots
                    .iter()
                    .map(|der| ureq::tls::Certificate::from_der(der).to_owned()),
            ),
        };
        let agent = ureq::Agent::config_builder()
            .https_only(true)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .accept_encoding("identity")
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .user_agent(concat!("broscribe-updater/", env!("CARGO_PKG_VERSION")))
            .tls_config(ureq::tls::TlsConfig::builder().root_certs(roots).build())
            .build()
            .into();
        Ok(Self {
            agent,
            #[cfg(test)]
            loopback: None,
        })
    }

    #[cfg(test)]
    fn for_loopback_test(
        github_addr: std::net::SocketAddr,
        asset_addr: std::net::SocketAddr,
    ) -> Self {
        let agent = ureq::Agent::config_builder()
            .https_only(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            .accept_encoding("identity")
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_per_read(Some(Duration::from_secs(10)))
            .user_agent(concat!("broscribe-updater/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Self {
            agent,
            loopback: Some(LoopbackRoutes {
                github_origin: format!("http://{github_addr}"),
                asset_origin: format!("http://{asset_addr}"),
            }),
        }
    }

    fn wire_url(&self, url: &str) -> String {
        #[cfg(test)]
        if let Some(routes) = &self.loopback {
            return routes.rewrite(url);
        }
        url.to_owned()
    }
}

impl Transport for HttpsTransport {
    fn fetch(&self, url: &str, limit: u64, sink: &mut dyn Write, cancel: &Cancel) -> Result<u64> {
        let request = FetchRequest {
            url,
            limit,
            accept_gzip: false,
            if_none_match: None,
            if_modified_since: None,
            expected_resource_id: None,
            range: None,
        };
        let mut adapter = WriteOnlySink(sink);
        match self.fetch_with(&request, &mut adapter, cancel)? {
            FetchOutcome::Body { bytes, .. } => Ok(bytes),
            FetchOutcome::NotModified => Err(status_error(url, 304)),
        }
    }

    fn fetch_with(
        &self,
        request: &FetchRequest<'_>,
        sink: &mut dyn BodySink,
        cancel: &Cancel,
    ) -> Result<FetchOutcome> {
        let has_conditional_validators =
            request.if_none_match.is_some() || request.if_modified_since.is_some();
        let (response, sent_target_headers, resolved_resource_id) = follow_release_redirects(
            request.url,
            cancel,
            |current, send_target_headers, resolved_resource_id| {
                let wire_url = self.wire_url(current);
                let mut req = self.agent.get(&wire_url);
                if send_target_headers {
                    if let Some(range) = request.range {
                        req = req.header("Range", format!("bytes={}-", range.offset));
                        if let Some(if_range) = range.if_range {
                            req = req.header("If-Range", if_range);
                        }
                    } else {
                        if request.accept_gzip {
                            req = req.header("Accept-Encoding", "gzip");
                        }
                        let resource_matches = request
                            .expected_resource_id
                            .is_none_or(|expected| resolved_resource_id == Some(expected));
                        if has_conditional_validators && resource_matches {
                            if let Some(etag) = request.if_none_match {
                                req = req.header("If-None-Match", etag);
                            }
                            if let Some(since) = request.if_modified_since {
                                req = req.header("If-Modified-Since", since);
                            }
                        }
                    }
                }
                // ureq messages can carry URLs; report only the failure kind.
                let response = req.call().map_err(|e| {
                    fail(
                        codes::TRANSFER_FAILED,
                        format!("request failed: {}", kind(&e)),
                    )
                })?;
                let status = response.status().as_u16();
                if (300..400).contains(&status) && status != 304 {
                    let mut locations = response.headers().get_all("location").iter();
                    let location = locations.next().and_then(|value| value.to_str().ok());
                    let location = location.filter(|_| locations.next().is_none());
                    return Ok(Hop::Redirect(status, location.map(str::to_owned), response));
                }
                Ok(Hop::Final(response))
            },
            |response| drain_redirect_body(response, cancel),
        )?;
        let resource_matches = request
            .expected_resource_id
            .is_none_or(|expected| resolved_resource_id.as_deref() == Some(expected));
        let sent_conditional = sent_target_headers
            && request.range.is_none()
            && has_conditional_validators
            && resource_matches;
        let status = response.status().as_u16();
        if status == 304 {
            if !sent_conditional {
                return Err(status_error(request.url, status));
            }
            return Ok(FetchOutcome::NotModified);
        }
        if status == 206 {
            let Some(range) = request.range.filter(|_| sent_target_headers) else {
                return Err(status_error(request.url, status));
            };
            if range.offset == 0 || range.offset >= range.total_size {
                return Err(status_error(request.url, status));
            }
            check_content_encoding_identity(response.headers())?;
            let content_range = header_value(response.headers(), "content-range")
                .and_then(|value| parse_content_range(&value))
                .ok_or_else(|| {
                    fail(
                        codes::TRANSFER_FAILED,
                        "the server answered 206 without a valid Content-Range",
                    )
                })?;
            let (start, end, total) = content_range;
            if start != range.offset
                || total != range.total_size
                || end.checked_add(1) != Some(range.total_size)
            {
                return Err(fail(
                    codes::TRANSFER_FAILED,
                    format!(
                        "the server answered 206 with range {start}-{end}/{total}; expected {}-{}/{}",
                        range.offset,
                        range.total_size - 1,
                        range.total_size
                    ),
                ));
            }
            let expected_remaining = range.total_size - range.offset;
            // ureq strips both Content-Encoding and Content-Length whenever it
            // transparently decompresses gzip, so requiring an exact Content-Length
            // on 206 closes chunked/close-delimited gzip bypasses as well as
            // mismatched partial framing.
            let Some(announced) = response.body().content_length() else {
                return Err(fail(
                    codes::TRANSFER_FAILED,
                    "the server answered 206 without an exact Content-Length",
                ));
            };
            if announced > expected_remaining {
                return Err(fail(
                    codes::SIZE_MISMATCH,
                    format!(
                        "the server announces {announced} bytes; at most {expected_remaining} are expected"
                    ),
                ));
            }
            if announced < expected_remaining {
                return Err(fail(
                    codes::TRANSFER_FAILED,
                    format!(
                        "the server announces {announced} bytes for a {expected_remaining}-byte range"
                    ),
                ));
            }
            let validators = response_validators(response.headers());
            sink.on_headers(&validators);
            // ureq's LimitReader fails on the EOF read once remaining reaches 0,
            // so pass `expected_remaining + 1` to allow an exact-length EOF read
            // (and connection reuse) while copy_bounded enforces `expected_remaining`.
            let mut reader = response
                .into_body()
                .into_with_config()
                .limit(expected_remaining.saturating_add(1))
                .reader();
            let bytes = copy_bounded(&mut reader, sink, expected_remaining, cancel)?;
            if bytes < expected_remaining {
                return Err(fail(
                    codes::TRANSFER_FAILED,
                    format!(
                        "the server sent {bytes} bytes of a {expected_remaining}-byte range before closing"
                    ),
                ));
            }
            return Ok(FetchOutcome::Body {
                bytes,
                validators,
                resource_id: resolved_resource_id,
                partial: true,
                content_length: Some(announced),
            });
        }
        if status != 200 {
            return Err(status_error(request.url, status));
        }
        let body_limit = request
            .range
            .map_or(request.limit, |range| range.total_size);
        check_content_encoding_identity(response.headers())?;
        let announced = response.body().content_length();
        if let Some(announced) = announced
            && announced > body_limit
        {
            return Err(fail(
                codes::SIZE_MISMATCH,
                format!(
                    "the server announces {announced} bytes; at most {body_limit} are expected"
                ),
            ));
        }
        if request.range.is_some() {
            sink.reset()?;
        }
        let validators = response_validators(response.headers());
        sink.on_headers(&validators);
        let wire_limit = if sent_target_headers && request.accept_gzip && request.range.is_none() {
            body_limit.saturating_add(GZIP_WIRE_HEADROOM)
        } else {
            body_limit
        };
        // Enforce BOTH the compressed wire bound (inside ureq's decoder, with
        // +1 so exact-size EOF completes cleanly and returns the connection to
        // the pool) AND the decompressed byte bound in `copy_bounded`.
        let mut reader = response
            .into_body()
            .into_with_config()
            .limit(wire_limit.saturating_add(1))
            .reader();
        let bytes = copy_bounded(&mut reader, sink, body_limit, cancel)?;
        if let Some(expected) = announced
            && bytes < expected
        {
            return Err(fail(
                codes::TRANSFER_FAILED,
                format!(
                    "the server sent {bytes} bytes of an announced {expected}-byte body before closing"
                ),
            ));
        }
        Ok(FetchOutcome::Body {
            bytes,
            validators,
            resource_id: resolved_resource_id,
            partial: false,
            content_length: announced,
        })
    }
}

/// Drains a small redirect body (up to [`REDIRECT_DRAIN_LIMIT`] compressed and
/// decompressed bytes, honouring cancellation) so `ureq` finishes the HTTP/1.1
/// response and returns the `github.com` TLS connection to its idle pool.
fn drain_redirect_body(response: ureq::http::Response<ureq::Body>, cancel: &Cancel) {
    let mut reader = response
        .into_body()
        .into_with_config()
        .limit(REDIRECT_DRAIN_LIMIT.saturating_add(1))
        .reader();
    let _ = copy_bounded(&mut reader, &mut io::sink(), REDIRECT_DRAIN_LIMIT, cancel);
}

fn header_value(headers: &ureq::http::HeaderMap, name: &str) -> Option<String> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?.trim();
    if values.next().is_some() || !is_valid_validator(value) {
        return None;
    }
    Some(value.to_owned())
}

fn response_validators(headers: &ureq::http::HeaderMap) -> ResponseValidators {
    ResponseValidators {
        etag: header_value(headers, "etag").filter(|value| is_valid_etag(value)),
        last_modified: header_value(headers, "last-modified")
            .filter(|value| is_valid_http_date(value)),
        date: header_value(headers, "date").filter(|value| is_valid_http_date(value)),
    }
}

fn check_content_encoding_identity(headers: &ureq::http::HeaderMap) -> Result<()> {
    for value in headers.get_all("content-encoding") {
        let Ok(text) = value.to_str() else {
            return Err(fail(
                codes::TRANSFER_FAILED,
                "the server sent an invalid Content-Encoding header",
            ));
        };
        if !text.trim().eq_ignore_ascii_case("identity") {
            return Err(fail(
                codes::TRANSFER_FAILED,
                format!(
                    "the server sent unsupported Content-Encoding: {}",
                    text.trim()
                ),
            ));
        }
    }
    Ok(())
}

fn parse_canonical_u64(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    text.parse().ok()
}

/// Strictly parses `Content-Range: bytes <start>-<end>/<total>` (RFC 9110 §14.4).
fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = parse_canonical_u64(start)?;
    let end = parse_canonical_u64(end)?;
    let total = parse_canonical_u64(total)?;
    if start > end || end >= total {
        return None;
    }
    Some((start, end, total))
}

fn status_error(url: &str, status: u16) -> broscribe_core::Error {
    if status == 404 {
        if url == broscribe_core::config::RELEASE_FEED {
            return broscribe_core::Error::NotFound(
                "the latest release has no update envelope".into(),
            );
        }
        if url == broscribe_core::config::NIGHTLY_RELEASE_FEED {
            return broscribe_core::Error::NotFound(
                "the nightly pre-release has no update envelope".into(),
            );
        }
    }
    fail(
        codes::TRANSFER_FAILED,
        format!("the server answered {status}"),
    )
}

const MAX_REDIRECTS: usize = 5;
const GITHUB_RELEASE_PATH: &str = "https://github.com/BroToolbox/BroScribe/releases/";

enum Hop<T, R = ()> {
    Redirect(u16, Option<String>, R),
    Final(T),
}

fn github_release_url(url: &str) -> Option<(Option<&str>, &str)> {
    let path = url.split('?').next().unwrap_or(url);
    let path = path.strip_prefix(GITHUB_RELEASE_PATH)?;
    let valid = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"._-".contains(&ch))
    };
    let parts: Vec<_> = path.split('/').collect();
    match parts.as_slice() {
        ["latest", "download", name] if valid(name) => Some((None, name)),
        ["download", tag, name] if valid(tag) && valid(name) => Some((Some(tag), name)),
        _ => None,
    }
}

fn github_asset_url(url: &str) -> bool {
    crate::settings::check_https_url(url).is_ok()
        && url
            .strip_prefix("https://")
            .and_then(|rest| rest.split_once('/'))
            .is_some_and(|(host, path)| {
                !path.starts_with('/')
                    && !path.contains('\\')
                    && matches!(
                        host,
                        "objects.githubusercontent.com"
                            | "release-assets.githubusercontent.com"
                            | "github-releases.githubusercontent.com"
                    )
            })
}

fn follow_release_redirects<T, R>(
    url: &str,
    cancel: &Cancel,
    mut get: impl FnMut(&str, bool, Option<&str>) -> Result<Hop<T, R>>,
    mut on_follow: impl FnMut(R),
) -> Result<(T, bool, Option<String>)> {
    crate::settings::check_https_url(url)?;
    let release = github_release_url(url);
    let mut current = url.to_owned();
    let mut resolved_resource_id = match release {
        Some((Some(tag), name)) => Some(format!("{GITHUB_RELEASE_PATH}download/{tag}/{name}")),
        Some((None, _)) => None,
        None => Some(strip_query(url).to_owned()),
    };
    for hops in 0..=MAX_REDIRECTS {
        cancel.check()?;
        let send_target_headers = if release.is_some() {
            github_asset_url(&current)
        } else {
            hops == 0
        };
        match get(
            &current,
            send_target_headers,
            resolved_resource_id.as_deref(),
        )? {
            Hop::Final(response) => {
                return Ok((response, send_target_headers, resolved_resource_id));
            }
            Hop::Redirect(status, Some(next), redirect_state)
                if release.is_some()
                    && hops < MAX_REDIRECTS
                    && matches!(status, 301 | 302 | 303 | 307 | 308)
                    && (github_asset_url(&next)
                        || (hops == 0
                            && crate::settings::check_https_url(&next).is_ok()
                            && !next.contains('?')
                            && matches!(
                                (release, github_release_url(&next)),
                                (Some((None, from)), Some((Some(_), to))) if from == to
                            ))) =>
            {
                if hops == 0
                    && let Some((Some(tag), name)) = github_release_url(&next)
                {
                    resolved_resource_id =
                        Some(format!("{GITHUB_RELEASE_PATH}download/{tag}/{name}"));
                }
                on_follow(redirect_state);
                // A fresh GET carries neither authorization nor a referrer.
                current = next;
            }
            Hop::Redirect(status, _, _) => {
                return Err(fail(
                    codes::REDIRECT_REFUSED,
                    format!("the server redirected ({status}) outside the release redirect policy"),
                ));
            }
        }
    }
    unreachable!("the final redirect cannot be followed")
}

fn kind(error: &ureq::Error) -> &'static str {
    match error {
        ureq::Error::Timeout(_) => "timed out",
        ureq::Error::Io(_) => "connection error",
        ureq::Error::Tls(_) => "TLS failure",
        ureq::Error::RequireHttpsOnly(_) => "not HTTPS",
        ureq::Error::TooManyRedirects => "redirected",
        _ => "transfer error",
    }
}

fn is_body_exceeds_limit(error: &io::Error) -> bool {
    let Some(ureq_err) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<ureq::Error>())
    else {
        return false;
    };
    match ureq_err {
        ureq::Error::BodyExceedsLimit(_) => true,
        ureq::Error::Decompress(_, inner) => is_body_exceeds_limit(inner),
        _ => false,
    }
}

/// Copies at most `limit` bytes, checking `cancel` between reads.
fn copy_bounded(
    reader: &mut dyn Read,
    sink: &mut dyn Write,
    limit: u64,
    cancel: &Cancel,
) -> Result<u64> {
    let mut buf = vec![0; CHUNK];
    let mut total = 0u64;
    loop {
        cancel.check()?;
        let read = reader.read(&mut buf);
        // A cancellation during the read (the final, end-of-body one
        // included) wins over its result.
        cancel.check()?;
        let n = match read {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if is_body_exceeds_limit(&e) => {
                return Err(fail(
                    codes::SIZE_MISMATCH,
                    format!("the server sent more than {limit} bytes"),
                ));
            }
            Err(e) => {
                return Err(fail(
                    codes::TRANSFER_FAILED,
                    format!("reading the body failed: {}", e.kind()),
                ));
            }
        };
        total += n as u64;
        if total > limit {
            return Err(fail(
                codes::SIZE_MISMATCH,
                format!("the server sent more than {limit} bytes"),
            ));
        }
        sink.write_all(&buf[..n])
            .map_err(|e| broscribe_core::Error::io("writing the download", e))?;
    }
}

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
    fn fetch(&self, url: &str, limit: u64, sink: &mut dyn Write, cancel: &Cancel) -> Result<u64> {
        let request = FetchRequest {
            url,
            limit,
            accept_gzip: false,
            if_none_match: None,
            if_modified_since: None,
            expected_resource_id: None,
            range: None,
        };
        let mut adapter = WriteOnlySink(sink);
        match self.fetch_with(&request, &mut adapter, cancel)? {
            FetchOutcome::Body { bytes, .. } => Ok(bytes),
            FetchOutcome::NotModified => Err(status_error(url, 304)),
        }
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_github_release_redirects_reach_asset_hosts() {
        let feed = broscribe_core::config::RELEASE_FEED;
        let asset = "https://release-assets.githubusercontent.com/path?sig=token";
        let second = "https://objects.githubusercontent.com/next";
        let fake = FakeTransport::new();
        let tagged = "https://github.com/BroToolbox/BroScribe/releases/download/v1.0.0/broscribe-update.json";
        fake.redirect_to(feed, tagged);
        fake.redirect_to(tagged, asset);
        fake.redirect_to(asset, second);
        fake.serve(second, b"verified downstream".to_vec());
        let mut body = Vec::new();
        assert_eq!(fake.fetch(feed, 19, &mut body, &Cancel::new()).unwrap(), 19);
        assert_eq!(fake.requests(), [feed, tagged, asset, second]);
        assert_eq!(body, b"verified downstream");

        for (start, end) in [
            (feed, "http://objects.githubusercontent.com/next"),
            (feed, "https://user@objects.githubusercontent.com/next"),
            (
                feed,
                "https://objects.githubusercontent.com.evil.example/next",
            ),
            (feed, "https://objects.githubusercontent.com:8443/next"),
            (feed, "https://objects.githubusercontent.com/next#fragment"),
            (
                feed,
                "https://github.com/BroToolbox/BroScribe/releases/download/v1.0.0/a",
            ),
            (
                "https://github.com/other/project/releases/download/v1.0.0/a",
                asset,
            ),
            (
                "https://github.com/BroToolbox/BroScribe/releases/download/v1.0.0/a/b",
                asset,
            ),
            ("https://mirror.example/feed", asset),
            (asset, second),
        ] {
            let fake = FakeTransport::new();
            fake.redirect_to(start, end);
            let err = fake
                .fetch(start, 100, &mut Vec::new(), &Cancel::new())
                .unwrap_err();
            assert_eq!(err.code(), codes::REDIRECT_REFUSED, "{start} -> {end}");
            assert_eq!(fake.requests(), [start]);
        }
    }

    #[test]
    fn redirects_stop_after_five_hops() {
        let fake = FakeTransport::new();
        let start = "https://github.com/BroToolbox/BroScribe/releases/download/v1.0.0/a.zip";
        let asset = "https://github-releases.githubusercontent.com/asset";
        fake.redirect_to(start, asset);
        fake.redirect_to(asset, asset);
        let error = fake
            .fetch(start, 100, &mut Vec::new(), &Cancel::new())
            .unwrap_err();
        assert_eq!(error.code(), codes::REDIRECT_REFUSED);
        assert_eq!(fake.requests().len(), 6);
    }

    #[test]
    fn content_range_parser_is_strict() {
        assert_eq!(
            parse_content_range("bytes 750-999/1000"),
            Some((750, 999, 1000))
        );
        assert_eq!(parse_content_range("bytes 0-0/1"), Some((0, 0, 1)));
        for bad in [
            "bytes 750-999/*",
            "bytes */1000",
            "bytes 750-1000/1000",
            "bytes 800-750/1000",
            "bytes +750-999/1000",
            "bytes 0750-999/1000",
            "items 750-999/1000",
            "bytes  750-999/1000",
            "",
        ] {
            assert_eq!(parse_content_range(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn validator_and_if_range_rules_follow_rfc9110() {
        let lm = "Thu, 10 Dec 2026 00:00:00 GMT";
        let date_same = "Thu, 10 Dec 2026 00:00:00 GMT";
        let date_earlier = "Wed, 09 Dec 2026 23:59:59 GMT";
        let date_plus_1s = "Thu, 10 Dec 2026 00:00:01 GMT";
        let date_later = "Fri, 11 Dec 2026 12:34:56 GMT";

        assert_eq!(
            select_if_range(&ResponseValidators {
                etag: Some("\"strong-1\"".into()),
                last_modified: Some(lm.into()),
                date: Some(date_plus_1s.into()),
            }),
            Some("\"strong-1\"".into())
        );
        // Strong ETag does not require Date.
        assert_eq!(
            select_if_range(&ResponseValidators {
                etag: Some("\"strong-1\"".into()),
                last_modified: None,
                date: None,
            }),
            Some("\"strong-1\"".into())
        );
        // RFC 9110 §13.1.5: do not fall back to HTTP-date when an ETag exists (even weak).
        assert_eq!(
            select_if_range(&ResponseValidators {
                etag: Some("W/\"weak-1\"".into()),
                last_modified: Some(lm.into()),
                date: Some(date_later.into()),
            }),
            None
        );
        assert_eq!(
            select_if_range(&ResponseValidators {
                etag: Some("W/\"weak-1\"".into()),
                last_modified: None,
                date: None,
            }),
            None
        );
        // RFC 9110 §13.1.5 / §8.8.2.2: without ETag, accept Last-Modified only when
        // both Last-Modified and Date are valid IMF-fixdates and Date - Last-Modified >= 1s.
        assert_eq!(
            select_if_range(&ResponseValidators {
                etag: None,
                last_modified: Some(lm.into()),
                date: Some(date_plus_1s.into()),
            }),
            Some(lm.into())
        );
        assert_eq!(
            select_if_range(&ResponseValidators {
                etag: None,
                last_modified: Some(lm.into()),
                date: Some(date_later.into()),
            }),
            Some(lm.into())
        );
        // Omit If-Range when Date is absent, equal to Last-Modified, or earlier than Last-Modified.
        for bad_date in [None, Some(date_same), Some(date_earlier), Some("*")] {
            assert_eq!(
                select_if_range(&ResponseValidators {
                    etag: None,
                    last_modified: Some(lm.into()),
                    date: bad_date.map(str::to_owned),
                }),
                None,
                "date={bad_date:?} must not produce If-Range"
            );
        }
        // Omit If-Range when Last-Modified is invalid even if Date is valid.
        for bad_lm in ["*", "Thu, 10 Dec 2026\r\nX-Inject: 1", "not-a-date"] {
            assert_eq!(
                select_if_range(&ResponseValidators {
                    etag: None,
                    last_modified: Some(bad_lm.into()),
                    date: Some(date_later.into()),
                }),
                None,
                "last_modified={bad_lm:?} must not produce If-Range"
            );
        }

        assert!(is_strong_etag("\"abc-123\""));
        assert!(is_strong_etag("\"\""));
        assert!(is_valid_etag("\"abc-123\""));
        assert!(is_valid_etag("W/\"weak-123\""));
        assert!(!is_strong_etag("W/\"weak-123\""));
        for bad_etag in [
            "",
            "*",
            "abc",
            "\"unterminated",
            "w/\"lowercase\"",
            "W/ \"space\"",
            "\"has space\"",
            "\"inner\"quote\"",
            "\"cr\r\nlf\"",
            "\"non-ascii-é\"",
            " \"padded\"",
            &format!("\"{}\"", "a".repeat(MAX_VALIDATOR_BYTES)),
        ] {
            assert!(!is_strong_etag(bad_etag), "strong accepted {bad_etag:?}");
            assert!(!is_valid_etag(bad_etag), "valid accepted {bad_etag:?}");
        }

        // Strict canonical IMF-fixdate HTTP-date validation (RFC 9110 §5.6.7).
        assert!(is_valid_http_date("Sun, 06 Nov 1994 08:49:37 GMT"));
        assert!(is_valid_http_date(lm));
        assert!(is_valid_http_date(date_later));
        for bad_date in [
            "",
            "*",
            "Thu, 10 Dec 2026 00:00:00 +0000",
            "Thu, 10 Dec 2026 00:00:00 UTC",
            "Fri, 10 Dec 2026 00:00:00 GMT", // wrong weekday (Dec 10 2026 is Thu)
            "Sun, 6 Nov 1994 08:49:37 GMT",  // single-digit day
            "sun, 06 nov 1994 08:49:37 gmt", // lowercase
            "Sunday, 06-Nov-94 08:49:37 GMT", // obsolete RFC 850
            "Sun Nov  6 08:49:37 1994",      // obsolete asctime
            " Thu, 10 Dec 2026 00:00:00 GMT",
            "Thu, 10 Dec 2026 00:00:00 GMT ",
            "Thu, 10 Dec 2026\r\nX-Inject: 1",
            "Thu, 10 Dec 2026 24:00:00 GMT",
        ] {
            assert!(
                !is_valid_http_date(bad_date),
                "is_valid_http_date accepted {bad_date:?}"
            );
        }

        assert!(is_valid_validator(lm));
        for bad_val in [
            "",
            " leading",
            "trailing ",
            "line1\r\nline2",
            "tab\there",
            "del\x7fchar",
            "utf8-é",
            &"x".repeat(MAX_VALIDATOR_BYTES + 1),
        ] {
            assert!(!is_valid_validator(bad_val), "accepted {bad_val:?}");
        }
    }

    // ---- Real HttpsTransport loopback wire tests (real TCP sockets + ureq 3.5.1) ----

    use std::io::BufRead as _;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::thread;

    use broscribe_core::config::{RELEASE_FEED, UpdateSettings};
    use broscribe_platform::update::{FakeUpdatePlatform, PayloadIdentity};
    use chrono::{DateTime, Duration as ChronoDuration, Utc};
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};
    use serde_json::json;
    use sha2::{Digest as _, Sha256};
    use zip::write::SimpleFileOptions;

    use crate::{
        CheckOutcome, ENVELOPE_FORMAT, KeyId, MANIFEST_FORMAT, SIGNING_CONTEXT, Updater,
        verify_envelope,
    };

    #[derive(Clone, Debug)]
    struct WireRequest {
        target: String,
        headers: HashMap<String, String>,
    }

    impl WireRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .get(&name.to_ascii_lowercase())
                .map(String::as_str)
        }
    }

    struct MockResponse {
        status: u16,
        reason: &'static str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        /// Sends `Content-Length: body.len()`, writes only `n` bytes, then drops the socket.
        truncate_after: Option<usize>,
        close: bool,
        omit_content_length: bool,
    }

    impl MockResponse {
        fn ok(body: Vec<u8>) -> Self {
            Self {
                status: 200,
                reason: "OK",
                headers: Vec::new(),
                body,
                truncate_after: None,
                close: false,
                omit_content_length: false,
            }
        }

        fn redirect(location: &str, html_body: Vec<u8>) -> Self {
            Self {
                status: 302,
                reason: "Found",
                headers: vec![
                    ("Location".into(), location.into()),
                    ("Content-Type".into(), "text/html; charset=utf-8".into()),
                ],
                body: html_body,
                truncate_after: None,
                close: false,
                omit_content_length: false,
            }
        }

        fn not_modified(headers: Vec<(String, String)>) -> Self {
            Self {
                status: 304,
                reason: "Not Modified",
                headers,
                body: Vec::new(),
                truncate_after: None,
                close: false,
                omit_content_length: true,
            }
        }

        fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.headers.push((name.into(), value.into()));
            self
        }
    }

    type MockHandler = dyn Fn(&WireRequest) -> MockResponse + Send + Sync;

    struct MockStats {
        connections: AtomicUsize,
        response_body_bytes: AtomicU64,
        requests: Mutex<Vec<WireRequest>>,
    }

    impl Default for MockStats {
        fn default() -> Self {
            Self {
                connections: AtomicUsize::new(0),
                response_body_bytes: AtomicU64::new(0),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    struct MockHttpServer {
        addr: SocketAddr,
        stats: Arc<MockStats>,
        shutdown: Arc<AtomicBool>,
        accept_thread: Option<thread::JoinHandle<()>>,
        workers: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    }

    impl MockHttpServer {
        fn start(handler: impl Fn(&WireRequest) -> MockResponse + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let stats = Arc::new(MockStats::default());
            let shutdown = Arc::new(AtomicBool::new(false));
            let handler: Arc<MockHandler> = Arc::new(handler);
            let workers: Arc<Mutex<Vec<thread::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

            let accept_stats = stats.clone();
            let accept_shutdown = shutdown.clone();
            let accept_workers = workers.clone();
            let accept_thread = thread::spawn(move || {
                for incoming in listener.incoming() {
                    if accept_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        break;
                    };
                    if accept_shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    accept_stats.connections.fetch_add(1, Ordering::SeqCst);
                    let worker_stats = accept_stats.clone();
                    let worker_shutdown = accept_shutdown.clone();
                    let worker_handler = handler.clone();
                    let handle = thread::spawn(move || {
                        serve_connection(stream, &worker_stats, &worker_shutdown, &*worker_handler);
                    });
                    accept_workers.lock().unwrap().push(handle);
                }
            });

            Self {
                addr,
                stats,
                shutdown,
                accept_thread: Some(accept_thread),
                workers,
            }
        }

        fn connections(&self) -> usize {
            self.stats.connections.load(Ordering::SeqCst)
        }

        fn response_body_bytes(&self) -> u64 {
            self.stats.response_body_bytes.load(Ordering::SeqCst)
        }

        fn requests(&self) -> Vec<WireRequest> {
            self.stats.requests.lock().unwrap().clone()
        }

        fn reset_counts(&self) {
            self.stats.connections.store(0, Ordering::SeqCst);
            self.stats.response_body_bytes.store(0, Ordering::SeqCst);
            self.stats.requests.lock().unwrap().clear();
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(handle) = self.accept_thread.take() {
                let _ = handle.join();
            }
            let workers = std::mem::take(&mut *self.workers.lock().unwrap());
            for worker in workers {
                let _ = worker.join();
            }
        }
    }

    fn read_line_until_shutdown(
        reader: &mut io::BufReader<TcpStream>,
        buf: &mut String,
        shutdown: &AtomicBool,
    ) -> io::Result<usize> {
        loop {
            if shutdown.load(Ordering::SeqCst) {
                return Ok(0);
            }
            match reader.read_line(buf) {
                Ok(n) => return Ok(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    fn serve_connection(
        stream: TcpStream,
        stats: &MockStats,
        shutdown: &AtomicBool,
        handler: &MockHandler,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
        let _ = stream.set_nodelay(true);
        let mut writer = match stream.try_clone() {
            Ok(w) => w,
            Err(_) => return,
        };
        let mut reader = io::BufReader::new(stream);
        loop {
            let mut request_line = String::new();
            let Ok(n) = read_line_until_shutdown(&mut reader, &mut request_line, shutdown) else {
                return;
            };
            if n == 0 {
                return;
            }
            let mut parts = request_line.split_whitespace();
            let _method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("/").to_owned();
            let mut headers = HashMap::new();
            loop {
                let mut line = String::new();
                let Ok(len) = read_line_until_shutdown(&mut reader, &mut line, shutdown) else {
                    return;
                };
                if len == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                }
            }
            let req = WireRequest { target, headers };
            stats.requests.lock().unwrap().push(req.clone());

            let resp = handler(&req);
            let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, resp.reason);
            let has_connection = resp
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("connection"));
            let has_cl = resp
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
            for (k, v) in &resp.headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            if !resp.omit_content_length && !has_cl {
                head.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
            }
            if !has_connection {
                if resp.close || resp.truncate_after.is_some() {
                    head.push_str("Connection: close\r\n");
                } else {
                    head.push_str("Connection: keep-alive\r\n");
                }
            }
            head.push_str("\r\n");

            let body_to_send = match resp.truncate_after {
                Some(cut) => &resp.body[..cut.min(resp.body.len())],
                None => &resp.body[..],
            };
            // Record body bytes before writing to the socket so the client
            // cannot finish reading and assert or reset counts before the
            // server thread increments the counter.
            if !body_to_send.is_empty() {
                stats
                    .response_body_bytes
                    .fetch_add(body_to_send.len() as u64, Ordering::SeqCst);
            }
            if writer.write_all(head.as_bytes()).is_err() {
                return;
            }
            if !body_to_send.is_empty() && writer.write_all(body_to_send).is_err() {
                return;
            }
            let _ = writer.flush();
            if resp.close
                || resp.truncate_after.is_some()
                || req
                    .header("connection")
                    .is_some_and(|c| c.eq_ignore_ascii_case("close"))
            {
                return;
            }
        }
    }

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn realistic_v040_manifest(
        now: DateTime<Utc>,
        archive_bytes: &[u8],
        entries: u64,
        installed: u64,
    ) -> serde_json::Value {
        let sha = crate::settings::hex(&Sha256::digest(archive_bytes));
        let dummy_sha = "ab".repeat(32);
        json!({
            "format": MANIFEST_FORMAT,
            "schema": 2,
            "product": "BroScribe",
            "channel": "stable",
            "version": "0.4.0",
            "build": 40,
            "published_at": (now - ChronoDuration::hours(1)).to_rfc3339(),
            "expires_at": (now + ChronoDuration::days(90)).to_rfc3339(),
            "release_notes": "Redesigned desktop app on one colour system, removals limited to files BroScribe created, Keep this recording and Delete recording, CLI and MCP parity with library-bound printed commands, and updater HTTP wire reductions.",
            "artifacts": [
                {
                    "target": "aarch64-apple-darwin",
                    "app_id": "org.broscribe.BroScribe",
                    "url": "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/BroScribe-0.4.0-40-macos-arm64.zip",
                    "size": archive_bytes.len(),
                    "sha256": sha,
                    "archive": "zip",
                    "root": "BroScribe.app",
                    "entries": entries,
                    "installed_size": installed,
                },
                {
                    "target": "x86_64-pc-windows-msvc",
                    "app_id": "BroScribe",
                    "url": "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/BroScribe-0.4.0-40-windows-x64.zip",
                    "size": 84_123_456u64,
                    "sha256": dummy_sha,
                    "archive": "zip",
                    "root": "BroScribe",
                    "entries": 14,
                    "installed_size": 190_000_000u64,
                },
                {
                    "target": "x86_64-unknown-linux-gnu",
                    "app_id": "BroScribe",
                    "url": "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/BroScribe-0.4.0-40-linux-x64.tar.gz",
                    "size": 81_987_654u64,
                    "sha256": dummy_sha,
                    "archive": "tar.gz",
                    "root": "BroScribe",
                    "entries": 15,
                    "installed_size": 185_000_000u64,
                },
                {
                    "target": "aarch64-unknown-linux-gnu",
                    "app_id": "BroScribe",
                    "url": "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/BroScribe-0.4.0-40-linux-arm64.tar.gz",
                    "size": 79_654_321u64,
                    "sha256": dummy_sha,
                    "archive": "tar.gz",
                    "root": "BroScribe",
                    "entries": 15,
                    "installed_size": 180_000_000u64,
                },
            ],
        })
    }

    fn sign_test_envelope(
        key: &Ed25519KeyPair,
        manifest: &serde_json::Value,
        pretty_inner: bool,
    ) -> Vec<u8> {
        let text = if pretty_inner {
            format!("{}\n", serde_json::to_string_pretty(manifest).unwrap())
        } else {
            serde_json::to_string(manifest).unwrap()
        };
        let mut msg = SIGNING_CONTEXT.to_vec();
        msg.extend_from_slice(text.as_bytes());
        let sig = key.sign(&msg);
        json!({
            "format": ENVELOPE_FORMAT,
            "schema": 1,
            "manifest": text,
            "signatures": [{
                "key_id": KeyId::of(key.public_key().as_ref()).to_string(),
                "ed25519": crate::settings::hex(sig.as_ref()),
            }],
        })
        .to_string()
        .into_bytes()
    }

    fn synthetic_archive(
        id: &PayloadIdentity,
        signer: &str,
        noise_len: usize,
    ) -> (Vec<u8>, u64, u64) {
        let info = json!({
            "schema": 1,
            "product": id.product,
            "app_id": id.app_id,
            "version": id.version,
            "build": id.build,
            "target": id.target,
        })
        .to_string()
        .into_bytes();
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let noise: Vec<u8> = (0..noise_len)
            .map(|_| {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 56) as u8
            })
            .collect();
        let mut writer = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        let mut installed = 0u64;
        writer
            .add_directory("BroScribe.app/", SimpleFileOptions::default())
            .unwrap();
        let mut add = |name: &str, data: &[u8]| {
            writer
                .start_file(
                    name,
                    SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated)
                        .unix_permissions(0o644),
                )
                .unwrap();
            writer.write_all(data).unwrap();
            installed += data.len() as u64;
        };
        add("BroScribe.app/build-info.json", &info);
        add("BroScribe.app/signature", signer.as_bytes());
        add("BroScribe.app/payload.bin", &noise);
        let bytes = writer.finish().unwrap().into_inner();
        (bytes, 4, installed)
    }

    #[test]
    fn loopback_302_redirect_drain_reuses_github_tcp_connection() {
        let redirect_html_1 = b"<html><body>You are being <a href=\"https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json\">redirected</a>.</body></html>".to_vec();
        let redirect_html_2 = b"<html><body>You are being <a href=\"https://release-assets.githubusercontent.com/broscribe-update.json?sig=test\">redirected</a>.</body></html>".to_vec();
        let github = MockHttpServer::start(move |req| match req.target.as_str() {
            "/BroToolbox/BroScribe/releases/latest/download/broscribe-update.json" => {
                MockResponse::redirect(
                    "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json",
                    redirect_html_1.clone(),
                )
            }
            "/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json" => {
                MockResponse::redirect(
                    "https://release-assets.githubusercontent.com/broscribe-update.json?sig=test",
                    redirect_html_2.clone(),
                )
            }
            _ => MockResponse::ok(Vec::new()),
        });
        let asset = MockHttpServer::start(|_| {
            MockResponse::ok(b"verified-manifest".to_vec()).with_header("ETag", "W/\"e1\"")
        });

        let transport = HttpsTransport::for_loopback_test(github.addr, asset.addr);
        let mut body = Vec::new();
        let outcome = transport
            .fetch_with(
                &FetchRequest {
                    url: RELEASE_FEED,
                    limit: 4096,
                    accept_gzip: true,
                    if_none_match: Some("W/\"old\""),
                    if_modified_since: Some("Wed, 09 Dec 2026 00:00:00 GMT"),
                    expected_resource_id: None,
                    range: None,
                },
                &mut body,
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(body, b"verified-manifest");
        assert!(matches!(outcome, FetchOutcome::Body { bytes: 17, .. }));

        // Both GitHub redirect hops MUST reuse a single TCP connection (1 instead of 2).
        assert_eq!(github.requests().len(), 2);
        assert_eq!(
            github.connections(),
            1,
            "draining the 302 HTML body must keep the github.com connection pooled"
        );
        // Conditional and gzip headers MUST NEVER be sent on github.com redirect hops.
        for hop in github.requests() {
            assert_eq!(hop.header("accept-encoding"), Some("identity"));
            assert_eq!(hop.header("if-none-match"), None);
            assert_eq!(hop.header("if-modified-since"), None);
            assert_eq!(hop.header("range"), None);
            assert_eq!(hop.header("if-range"), None);
        }
        // Final asset host MUST receive gzip and conditional headers.
        let asset_reqs = asset.requests();
        assert_eq!(asset_reqs.len(), 1);
        assert_eq!(asset_reqs[0].header("accept-encoding"), Some("gzip"));
        assert_eq!(asset_reqs[0].header("if-none-match"), Some("W/\"old\""));
        assert_eq!(
            asset_reqs[0].header("if-modified-since"),
            Some("Wed, 09 Dec 2026 00:00:00 GMT")
        );

        // Oversized (> 8 KiB) redirect body stops draining at cap and still follows the redirect.
        let big_html = vec![b'X'; 32 * 1024];
        let github_big = MockHttpServer::start(move |_| {
            MockResponse::redirect(
                "https://release-assets.githubusercontent.com/broscribe-update.json?sig=big",
                big_html.clone(),
            )
        });
        let transport_big = HttpsTransport::for_loopback_test(github_big.addr, asset.addr);
        let mut out = Vec::new();
        transport_big
            .fetch_with(
                &FetchRequest {
                    url: "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json",
                    limit: 4096,
                    accept_gzip: false,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut out,
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(out, b"verified-manifest");
    }

    #[test]
    fn loopback_gzip_manifest_cuts_wire_bytes_while_archives_stay_identity() {
        let now = Utc::now();
        let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let manifest = realistic_v040_manifest(now, b"synthetic-zip", 4, 1024);
        let pretty_envelope = sign_test_envelope(&key, &manifest, true);
        let pretty_len = pretty_envelope.len();
        let compact_envelope = sign_test_envelope(&key, &manifest, false);
        let gzipped_compact = gzip_bytes(&compact_envelope);
        let archive_body = vec![0x5a; 4096];

        let gzipped_for_server = gzipped_compact.clone();
        let archive_for_server = archive_body.clone();
        let server = MockHttpServer::start(move |req| match req.target.as_str() {
            "/feed.json" => {
                if req
                    .header("accept-encoding")
                    .is_some_and(|v| v.contains("gzip"))
                {
                    MockResponse::ok(gzipped_for_server.clone())
                        .with_header("Content-Encoding", "gzip")
                        .with_header("Content-Type", "application/json")
                } else {
                    MockResponse::ok(pretty_envelope.clone())
                }
            }
            "/archive.zip" => MockResponse::ok(archive_for_server.clone()),
            _ => MockResponse::ok(Vec::new()),
        });

        let transport = HttpsTransport::for_loopback_test(server.addr, server.addr);
        let mut manifest_out = Vec::new();
        transport
            .fetch_with(
                &FetchRequest {
                    url: "https://updates.example/feed.json",
                    limit: 256 * 1024,
                    accept_gzip: true,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut manifest_out,
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(manifest_out, compact_envelope);
        let anchors =
            crate::TrustAnchors::from_hex(&[crate::settings::hex(key.public_key().as_ref())])
                .unwrap();
        verify_envelope(&manifest_out, &anchors, &crate::Limits::default(), now).unwrap();

        let gzip_wire_body = server.response_body_bytes();
        assert_eq!(gzip_wire_body, gzipped_compact.len() as u64);
        assert!(
            compact_envelope.len() < pretty_len,
            "compact envelope should be smaller than pretty envelope"
        );
        assert!(
            gzip_wire_body < compact_envelope.len() as u64,
            "gzipped manifest should transfer fewer wire bytes than uncompressed JSON"
        );

        let mut archive_out = Vec::new();
        transport
            .fetch_with(
                &FetchRequest {
                    url: "https://updates.example/archive.zip",
                    limit: archive_body.len() as u64,
                    accept_gzip: false,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut archive_out,
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(archive_out, archive_body);
        let reqs = server.requests();
        assert_eq!(reqs[0].header("accept-encoding"), Some("gzip"));
        assert_eq!(reqs[1].header("accept-encoding"), Some("identity"));
        // Same host reused the pooled connection for both requests.
        assert_eq!(server.connections(), 1);
    }

    #[test]
    fn loopback_dual_byte_limits_reject_gzip_bomb_and_compressed_tarpit_and_allow_exact_limit() {
        // 1. Gzip bomb: tiny compressed stream (~1 KiB) expanding to 1 MiB (> 8 KiB limit).
        let bomb_gz = gzip_bytes(&vec![0u8; 1024 * 1024]);
        assert!(bomb_gz.len() < 4096);

        // 2. Compressed tarpit: > (limit + 64 KiB) of empty gzip members producing 0 decompressed bytes!
        let empty_member = gzip_bytes(&[]);
        assert!(!empty_member.is_empty());
        let limit = 4096u64;
        let tarpit_target = (limit + GZIP_WIRE_HEADROOM + 4096) as usize;
        let mut tarpit_gz = Vec::with_capacity(tarpit_target + empty_member.len());
        while tarpit_gz.len() < tarpit_target {
            tarpit_gz.extend_from_slice(&empty_member);
        }

        // 3. Exact-limit uncompressed and gzipped bodies (must succeed & keep connection pooled).
        let exact_plain = vec![b'A'; limit as usize];
        let exact_gz = gzip_bytes(&exact_plain);

        let bomb_clone = bomb_gz.clone();
        let tarpit_clone = tarpit_gz.clone();
        let plain_clone = exact_plain.clone();
        let exact_gz_clone = exact_gz.clone();
        let server = MockHttpServer::start(move |req| match req.target.as_str() {
            "/bomb" => MockResponse::ok(bomb_clone.clone()).with_header("Content-Encoding", "gzip"),
            "/tarpit" => {
                MockResponse::ok(tarpit_clone.clone()).with_header("Content-Encoding", "gzip")
            }
            "/exact-plain" => MockResponse::ok(plain_clone.clone()),
            "/exact-gz" => {
                MockResponse::ok(exact_gz_clone.clone()).with_header("Content-Encoding", "gzip")
            }
            _ => MockResponse::ok(Vec::new()),
        });

        let transport = HttpsTransport::for_loopback_test(server.addr, server.addr);

        let err = transport
            .fetch_with(
                &FetchRequest {
                    url: "https://updates.example/bomb",
                    limit,
                    accept_gzip: true,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut Vec::new(),
                &Cancel::new(),
            )
            .unwrap_err();
        assert_eq!(
            err.code(),
            codes::SIZE_MISMATCH,
            "gzip bomb must hit SIZE_MISMATCH"
        );

        let err = transport
            .fetch_with(
                &FetchRequest {
                    url: "https://updates.example/tarpit",
                    limit,
                    accept_gzip: true,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut Vec::new(),
                &Cancel::new(),
            )
            .unwrap_err();
        assert_eq!(
            err.code(),
            codes::SIZE_MISMATCH,
            "compressed empty-frame tarpit must hit SIZE_MISMATCH"
        );

        server.reset_counts();
        let mut out_plain = Vec::new();
        transport
            .fetch_with(
                &FetchRequest {
                    url: "https://updates.example/exact-plain",
                    limit,
                    accept_gzip: false,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut out_plain,
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(out_plain, exact_plain);

        let mut out_gz = Vec::new();
        transport
            .fetch_with(
                &FetchRequest {
                    url: "https://updates.example/exact-gz",
                    limit,
                    accept_gzip: true,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut out_gz,
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(out_gz, exact_plain);
        // Both exact-limit transfers completed EOF cleanly and shared 1 connection.
        assert_eq!(server.connections(), 1);
    }

    #[test]
    fn loopback_etag_304_verifies_ed25519_expiry_and_falls_back_on_tampered_cache() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications/BroScribe.app");
        let state_dir = temp.path().join("updates");
        let installed = PayloadIdentity {
            product: "BroScribe".into(),
            app_id: "org.broscribe.BroScribe".into(),
            version: "0.3.0".into(),
            build: 30,
            target: "aarch64-apple-darwin".into(),
        };
        FakeUpdatePlatform::write_payload(&root, &installed, "TEAMID1234").unwrap();
        let platform = FakeUpdatePlatform::new(root, "aarch64-apple-darwin");

        let now = Utc::now();
        let key = Ed25519KeyPair::from_seed_unchecked(&[9; 32]).unwrap();
        let manifest = realistic_v040_manifest(now, b"zip", 4, 1024);
        let compact_envelope = sign_test_envelope(&key, &manifest, false);
        let gzipped = gzip_bytes(&compact_envelope);
        let etag = "W/\"v040-etag\"";
        let last_modified = "Thu, 10 Dec 2026 00:00:00 GMT";

        let github = MockHttpServer::start(|req| match req.target.as_str() {
            "/BroToolbox/BroScribe/releases/latest/download/broscribe-update.json" => {
                MockResponse::redirect(
                    "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json",
                    b"<html>redirect-1</html>".to_vec(),
                )
            }
            "/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json" => {
                MockResponse::redirect(
                    "https://release-assets.githubusercontent.com/broscribe-update.json?v=40",
                    b"<html>redirect-2</html>".to_vec(),
                )
            }
            _ => MockResponse::ok(Vec::new()),
        });
        let gzipped_clone = gzipped.clone();
        let asset = MockHttpServer::start(move |req| {
            if req.header("if-none-match") == Some(etag) {
                return MockResponse::not_modified(vec![
                    ("ETag".into(), etag.into()),
                    ("Last-Modified".into(), last_modified.into()),
                ]);
            }
            MockResponse::ok(gzipped_clone.clone())
                .with_header("Content-Encoding", "gzip")
                .with_header("ETag", etag)
                .with_header("Last-Modified", last_modified)
        });

        let transport = HttpsTransport::for_loopback_test(github.addr, asset.addr);
        let settings = UpdateSettings {
            enabled: true,
            feed_url: None, // RELEASE_FEED
            channel: "stable".into(),
            trusted_keys: vec![crate::settings::hex(key.public_key().as_ref())],
            signer: Some("TEAMID1234".into()),
        };
        let mut updater = Updater::open(&state_dir, &settings, &platform, &transport).unwrap();

        // 1. Cold check: 200 OK (gzipped), writes mode-0600 feed-cache.json.
        let outcome = updater.check(now, &Cancel::new()).unwrap();
        assert!(
            matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 40)
        );
        assert_eq!(asset.response_body_bytes(), gzipped.len() as u64);
        let cache_path = state_dir.join("feed-cache.json");
        assert!(cache_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&cache_path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(mode, 0o600);
        }

        // 2. Warm check: 304 Not Modified -> 0 manifest body bytes, still verifies Ed25519!
        asset.reset_counts();
        github.reset_counts();
        let outcome = updater.check(now, &Cancel::new()).unwrap();
        assert!(
            matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 40)
        );
        assert_eq!(
            asset.response_body_bytes(),
            0,
            "304 must transfer 0 body bytes"
        );
        assert_eq!(asset.requests()[0].header("if-none-match"), Some(etag));
        for hop in github.requests() {
            assert_eq!(hop.header("if-none-match"), None);
        }

        // 3. Expiry on 304: advancing `now` past expires_at returns NoVerifiedUpdate (never error).
        asset.reset_counts();
        let expired_now = now + ChronoDuration::days(91);
        let outcome = updater.check(expired_now, &Cancel::new()).unwrap();
        assert_eq!(
            outcome,
            CheckOutcome::NoVerifiedUpdate {
                installed: installed.clone()
            }
        );
        assert_eq!(asset.response_body_bytes(), 0);

        // 4. Tampered cache on 304: fails Ed25519 -> deletes cache -> falls back ONCE to 200 OK.
        let mut cache_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
        let original_envelope = cache_json["envelope"].as_str().unwrap().to_owned();
        let tampered = original_envelope.replace("\\\"build\\\":40", "\\\"build\\\":99");
        assert_ne!(
            tampered, original_envelope,
            "test must actually mutate cached envelope"
        );
        cache_json["envelope"] = json!(tampered);
        std::fs::write(&cache_path, serde_json::to_vec(&cache_json).unwrap()).unwrap();

        asset.reset_counts();
        let outcome = updater.check(now, &Cancel::new()).unwrap();
        assert!(
            matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 40)
        );
        let reqs = asset.requests();
        assert_eq!(reqs.len(), 2, "must fall back once to unconditional fetch");
        assert_eq!(reqs[0].header("if-none-match"), Some(etag));
        assert_eq!(reqs[1].header("if-none-match"), None);
        assert_eq!(asset.response_body_bytes(), gzipped.len() as u64);

        // Next check uses the repaired cache and returns 304 again!
        asset.reset_counts();
        let outcome = updater.check(now, &Cancel::new()).unwrap();
        assert!(
            matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 40)
        );
        assert_eq!(asset.response_body_bytes(), 0);
    }

    #[test]
    fn loopback_range_if_range_resume_and_fallbacks_and_strict_content_range() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications/BroScribe.app");
        let state_dir = temp.path().join("updates");
        let installed = PayloadIdentity {
            product: "BroScribe".into(),
            app_id: "org.broscribe.BroScribe".into(),
            version: "0.3.0".into(),
            build: 30,
            target: "aarch64-apple-darwin".into(),
        };
        let next = PayloadIdentity {
            version: "0.4.0".into(),
            build: 40,
            ..installed.clone()
        };
        FakeUpdatePlatform::write_payload(&root, &installed, "TEAMID1234").unwrap();
        let platform = FakeUpdatePlatform::new(root, "aarch64-apple-darwin");

        let (archive, entries, installed_size) = synthetic_archive(&next, "TEAMID1234", 256 * 1024);
        let total = archive.len();
        let cut_75 = (total * 3) / 4;
        let now = Utc::now();
        let key = Ed25519KeyPair::from_seed_unchecked(&[11; 32]).unwrap();
        let manifest = realistic_v040_manifest(now, &archive, entries, installed_size);
        let envelope = sign_test_envelope(&key, &manifest, false);
        let strong_etag = "\"archive-sha-v40\"";

        let github = MockHttpServer::start(|req| {
            if req.target.ends_with("broscribe-update.json") {
                MockResponse::redirect(
                    "https://release-assets.githubusercontent.com/feed.json",
                    b"<html>r</html>".to_vec(),
                )
            } else {
                MockResponse::redirect(
                    "https://release-assets.githubusercontent.com/archive.zip",
                    b"<html>r</html>".to_vec(),
                )
            }
        });

        let archive_clone = archive.clone();
        let envelope_clone = envelope.clone();
        let drop_once = Arc::new(AtomicBool::new(true));
        let drop_flag = drop_once.clone();
        let asset = MockHttpServer::start(move |req| {
            if req.target == "/feed.json" {
                return MockResponse::ok(envelope_clone.clone());
            }
            if let Some(range) = req.header("range") {
                let offset: usize = range
                    .strip_prefix("bytes=")
                    .and_then(|s| s.strip_suffix('-'))
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(req.header("if-range"), Some(strong_etag));
                assert_eq!(req.header("accept-encoding"), Some("identity"));
                let slice = archive_clone[offset..].to_vec();
                return MockResponse {
                    status: 206,
                    reason: "Partial Content",
                    headers: vec![
                        ("ETag".into(), strong_etag.into()),
                        (
                            "Content-Range".into(),
                            format!(
                                "bytes {offset}-{}/{}",
                                archive_clone.len() - 1,
                                archive_clone.len()
                            ),
                        ),
                    ],
                    body: slice,
                    truncate_after: None,
                    close: false,
                    omit_content_length: false,
                };
            }
            let mut resp = MockResponse::ok(archive_clone.clone()).with_header("ETag", strong_etag);
            if drop_flag.swap(false, Ordering::SeqCst) {
                resp.truncate_after = Some(cut_75);
            }
            resp
        });

        let transport = HttpsTransport::for_loopback_test(github.addr, asset.addr);
        let settings = UpdateSettings {
            enabled: true,
            feed_url: None,
            channel: "stable".into(),
            trusted_keys: vec![crate::settings::hex(key.public_key().as_ref())],
            signer: Some("TEAMID1234".into()),
        };
        let mut updater = Updater::open(&state_dir, &settings, &platform, &transport).unwrap();
        let CheckOutcome::Available(offer) = updater.check(now, &Cancel::new()).unwrap() else {
            panic!("expected available update");
        };

        // 1. Interrupted at 75% -> resumes via 206 with 0 wasted re-downloaded bytes!
        asset.reset_counts();
        github.reset_counts();
        let mut last_progress = 0;
        let staged = updater
            .download(&offer, &Cancel::new(), &mut |n| last_progress = n)
            .unwrap();
        assert_eq!(staged.to, next);
        assert_eq!(last_progress, total as u64);
        assert_eq!(
            asset.response_body_bytes(),
            total as u64,
            "resumed download must transfer exactly 1x archive bytes (0 wasted)"
        );
        for hop in github.requests() {
            assert_eq!(hop.header("range"), None);
            assert_eq!(hop.header("if-range"), None);
        }
        updater.discard().unwrap();
        drop(updater);

        // 2a. Last-Modified-only server (no ETag) with strong Date (>= LM + 1s)
        //     sends If-Range: Last-Modified and 200 OK resets cleanly!
        let archive_clone = archive.clone();
        let drop_once = Arc::new(AtomicBool::new(true));
        let drop_flag = drop_once.clone();
        let lm_only = "Thu, 10 Dec 2026 00:00:00 GMT";
        let lm_strong_date = "Thu, 10 Dec 2026 00:00:01 GMT";
        let fallback_server = MockHttpServer::start(move |req| {
            if req.header("range").is_some() {
                // Server ignores Range (or If-Range mismatched) and answers 200 OK.
                assert_eq!(req.header("if-range"), Some(lm_only));
                return MockResponse::ok(archive_clone.clone())
                    .with_header("ETag", "\"new-strong\"");
            }
            let mut resp = MockResponse::ok(archive_clone.clone())
                .with_header("Last-Modified", lm_only)
                .with_header("Date", lm_strong_date);
            if drop_flag.swap(false, Ordering::SeqCst) {
                resp.truncate_after = Some(total / 2);
            }
            resp
        });
        let transport2 = HttpsTransport::for_loopback_test(github.addr, fallback_server.addr);
        let mut updater2 = Updater::open(&state_dir, &settings, &platform, &transport2).unwrap();
        let mut saw_reset = false;
        let mut max_before_reset = 0u64;
        let staged2 = updater2
            .download(&offer, &Cancel::new(), &mut |n| {
                if n == 0 && max_before_reset > 0 {
                    saw_reset = true;
                }
                max_before_reset = max_before_reset.max(n);
            })
            .unwrap();
        assert_eq!(staged2.to, next);
        assert!(saw_reset, "200 OK fallback must reset sink progress to 0");
        updater2.discard().unwrap();
        drop(updater2);

        // 2b. Weak ETag + strong Last-Modified/Date omits If-Range (RFC 9110 §13.1.5)
        //     and still resets cleanly.
        let archive_clone = archive.clone();
        let drop_once = Arc::new(AtomicBool::new(true));
        let drop_flag = drop_once.clone();
        let weak_server = MockHttpServer::start(move |req| {
            if req.header("range").is_some() {
                assert_eq!(req.header("if-range"), None);
                return MockResponse::ok(archive_clone.clone());
            }
            let mut resp = MockResponse::ok(archive_clone.clone())
                .with_header("ETag", "W/\"weak-not-for-if-range\"")
                .with_header("Last-Modified", lm_only)
                .with_header("Date", lm_strong_date);
            if drop_flag.swap(false, Ordering::SeqCst) {
                resp.truncate_after = Some(total / 2);
            }
            resp
        });
        let transport_weak = HttpsTransport::for_loopback_test(github.addr, weak_server.addr);
        let mut updater_weak =
            Updater::open(&state_dir, &settings, &platform, &transport_weak).unwrap();
        let staged_weak = updater_weak
            .download(&offer, &Cancel::new(), &mut |_| {})
            .unwrap();
        assert_eq!(staged_weak.to, next);
        updater_weak.discard().unwrap();
        drop(updater_weak);

        // 2c. Last-Modified without Date (or with Date < LM + 1s) omits If-Range
        //     per RFC 9110 §13.1.5 strong Last-Modified rule.
        for maybe_date in [None, Some(lm_only)] {
            let archive_clone = archive.clone();
            let drop_once = Arc::new(AtomicBool::new(true));
            let drop_flag = drop_once.clone();
            let weak_lm_server = MockHttpServer::start(move |req| {
                if req.header("range").is_some() {
                    assert_eq!(
                        req.header("if-range"),
                        None,
                        "weak Last-Modified (date={maybe_date:?}) must omit If-Range"
                    );
                    return MockResponse::ok(archive_clone.clone());
                }
                let mut resp =
                    MockResponse::ok(archive_clone.clone()).with_header("Last-Modified", lm_only);
                if let Some(date) = maybe_date {
                    resp = resp.with_header("Date", date);
                }
                if drop_flag.swap(false, Ordering::SeqCst) {
                    resp.truncate_after = Some(total / 2);
                }
                resp
            });
            let transport_weak_lm =
                HttpsTransport::for_loopback_test(github.addr, weak_lm_server.addr);
            let mut updater_weak_lm =
                Updater::open(&state_dir, &settings, &platform, &transport_weak_lm).unwrap();
            let staged_weak_lm = updater_weak_lm
                .download(&offer, &Cancel::new(), &mut |_| {})
                .unwrap();
            assert_eq!(staged_weak_lm.to, next);
            updater_weak_lm.discard().unwrap();
        }

        // 3. Strict Content-Range, Content-Length, and Content-Encoding rejection on 206.
        struct BadPartialCase<'a> {
            label: &'a str,
            headers: &'a [(&'a str, &'a str)],
            body: Vec<u8>,
            close: bool,
            omit_content_length: bool,
        }
        let bad_cases = [
            BadPartialCase {
                label: "wrong-start",
                headers: &[("Content-Range", "bytes 10-99/100")],
                body: vec![0; 90],
                close: false,
                omit_content_length: false,
            },
            BadPartialCase {
                label: "wrong-total",
                headers: &[("Content-Range", "bytes 50-98/99")],
                body: vec![0; 49],
                close: false,
                omit_content_length: false,
            },
            BadPartialCase {
                label: "wrong-end",
                headers: &[("Content-Range", "bytes 50-98/100")],
                body: vec![0; 49],
                close: false,
                omit_content_length: false,
            },
            BadPartialCase {
                label: "missing-content-range",
                headers: &[],
                body: vec![0; 50],
                close: false,
                omit_content_length: false,
            },
            BadPartialCase {
                label: "deflate-encoding",
                headers: &[
                    ("Content-Range", "bytes 50-99/100"),
                    ("Content-Encoding", "deflate"),
                ],
                body: vec![0; 50],
                close: false,
                omit_content_length: false,
            },
            BadPartialCase {
                label: "gzip-encoding-on-206",
                headers: &[
                    ("Content-Range", "bytes 50-99/100"),
                    ("Content-Encoding", "gzip"),
                ],
                body: gzip_bytes(&[0; 50]),
                close: false,
                omit_content_length: false,
            },
            BadPartialCase {
                label: "gzip-encoding-on-206-with-connection-close",
                headers: &[
                    ("Content-Range", "bytes 50-99/100"),
                    ("Content-Encoding", "gzip"),
                ],
                body: gzip_bytes(&[0; 50]),
                close: true,
                omit_content_length: false,
            },
            BadPartialCase {
                label: "close-delimited-206-without-content-length",
                headers: &[("Content-Range", "bytes 50-99/100")],
                body: vec![0; 50],
                close: true,
                omit_content_length: true,
            },
        ];
        for BadPartialCase {
            label,
            headers,
            body,
            close,
            omit_content_length,
        } in bad_cases
        {
            let hdrs_owned: Vec<(String, String)> =
                headers.iter().map(|&(k, v)| (k.into(), v.into())).collect();
            let bad_server = MockHttpServer::start(move |_| MockResponse {
                status: 206,
                reason: "Partial Content",
                headers: hdrs_owned.clone(),
                body: body.clone(),
                truncate_after: None,
                close,
                omit_content_length,
            });
            let t = HttpsTransport::for_loopback_test(bad_server.addr, bad_server.addr);
            let err = t
                .fetch_with(
                    &FetchRequest {
                        url: "https://updates.example/bad.zip",
                        limit: 100,
                        accept_gzip: false,
                        if_none_match: None,
                        if_modified_since: None,
                        expected_resource_id: None,
                        range: Some(RangeRequest {
                            offset: 50,
                            total_size: 100,
                            if_range: None,
                        }),
                    },
                    &mut Vec::new(),
                    &Cancel::new(),
                )
                .unwrap_err();
            assert_eq!(err.code(), codes::TRANSFER_FAILED, "case {label}");
        }
    }

    #[test]
    fn loopback_non_target_hop_rejects_304_206_and_withholds_gzip_headroom() {
        // 1. github.com answering 304 directly (without redirecting to an asset host) must fail.
        let github_304 = MockHttpServer::start(|_| {
            MockResponse::not_modified(vec![("ETag".into(), "\"e\"".into())])
        });
        let unused_asset = MockHttpServer::start(|_| MockResponse::ok(Vec::new()));
        let t_304 = HttpsTransport::for_loopback_test(github_304.addr, unused_asset.addr);
        let err = t_304
            .fetch_with(
                &FetchRequest {
                    url: RELEASE_FEED,
                    limit: 4096,
                    accept_gzip: true,
                    if_none_match: Some("\"e\""),
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut Vec::new(),
                &Cancel::new(),
            )
            .unwrap_err();
        assert_eq!(err.code(), codes::TRANSFER_FAILED);

        // 2. github.com answering 206 directly must fail even when Range was requested.
        let github_206 = MockHttpServer::start(|_| MockResponse {
            status: 206,
            reason: "Partial Content",
            headers: vec![("Content-Range".into(), "bytes 50-99/100".into())],
            body: vec![b'x'; 50],
            truncate_after: None,
            close: false,
            omit_content_length: false,
        });
        let t_206 = HttpsTransport::for_loopback_test(github_206.addr, unused_asset.addr);
        let err = t_206
            .fetch_with(
                &FetchRequest {
                    url: "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/a.zip",
                    limit: 100,
                    accept_gzip: false,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: Some(RangeRequest {
                        offset: 50,
                        total_size: 100,
                        if_range: None,
                    }),
                },
                &mut Vec::new(),
                &Cancel::new(),
            )
            .unwrap_err();
        assert_eq!(err.code(), codes::TRANSFER_FAILED);

        // 3. GZIP_WIRE_HEADROOM must NOT be granted on non-target github.com hops.
        //    Build a valid gzip stream whose compressed length exceeds `limit` by 1 KiB
        //    (well within limit + GZIP_WIRE_HEADROOM) while decompressing to < limit.
        let limit = 2048u64;
        let empty_member = gzip_bytes(&[]);
        let mut padded_gz = Vec::new();
        while padded_gz.len() < (limit as usize) + 1024 {
            padded_gz.extend_from_slice(&empty_member);
        }
        padded_gz.extend_from_slice(&gzip_bytes(b"ok-payload"));

        let gz_for_github = padded_gz.clone();
        let github_gz = MockHttpServer::start(move |_| {
            MockResponse::ok(gz_for_github.clone()).with_header("Content-Encoding", "gzip")
        });
        let gz_for_target = padded_gz.clone();
        let target_gz = MockHttpServer::start(move |_| {
            MockResponse::ok(gz_for_target.clone()).with_header("Content-Encoding", "gzip")
        });
        let t_gz = HttpsTransport::for_loopback_test(github_gz.addr, target_gz.addr);
        let err = t_gz
            .fetch_with(
                &FetchRequest {
                    url: RELEASE_FEED,
                    limit,
                    accept_gzip: true,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut Vec::new(),
                &Cancel::new(),
            )
            .unwrap_err();
        assert_eq!(
            err.code(),
            codes::SIZE_MISMATCH,
            "non-target hop must not receive GZIP_WIRE_HEADROOM"
        );
        let mut ok_out = Vec::new();
        t_gz.fetch_with(
            &FetchRequest {
                url: "https://updates.example/feed.json",
                limit,
                accept_gzip: true,
                if_none_match: None,
                if_modified_since: None,
                expected_resource_id: None,
                range: None,
            },
            &mut ok_out,
            &Cancel::new(),
        )
        .unwrap();
        assert_eq!(ok_out, b"ok-payload");

        // 4. Redirect drain bounds decompressed bytes (e.g. a 302 carrying a gzip bomb).
        let bomb_gz = gzip_bytes(&vec![0u8; 512 * 1024]);
        assert!((bomb_gz.len() as u64) < REDIRECT_DRAIN_LIMIT);
        let github_bomb_302 = MockHttpServer::start(move |_| {
            MockResponse::redirect(
                "https://release-assets.githubusercontent.com/feed.json",
                bomb_gz.clone(),
            )
            .with_header("Content-Encoding", "gzip")
        });
        let ok_asset = MockHttpServer::start(|_| MockResponse::ok(b"after-bomb".to_vec()));
        let t_bomb = HttpsTransport::for_loopback_test(github_bomb_302.addr, ok_asset.addr);
        let mut out = Vec::new();
        t_bomb
            .fetch_with(
                &FetchRequest {
                    url: "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json",
                    limit: 4096,
                    accept_gzip: false,
                    if_none_match: None,
                    if_modified_since: None,
                    expected_resource_id: None,
                    range: None,
                },
                &mut out,
                &Cancel::new(),
            )
            .unwrap();
        assert_eq!(out, b"after-bomb");
    }

    #[test]
    fn loopback_feed_cache_binds_to_resolved_tag_and_heals_malformed_validators() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications/BroScribe.app");
        let state_dir = temp.path().join("updates");
        let installed = PayloadIdentity {
            product: "BroScribe".into(),
            app_id: "org.broscribe.BroScribe".into(),
            version: "0.3.0".into(),
            build: 30,
            target: "aarch64-apple-darwin".into(),
        };
        FakeUpdatePlatform::write_payload(&root, &installed, "TEAMID1234").unwrap();
        let platform = FakeUpdatePlatform::new(root, "aarch64-apple-darwin");

        let now = Utc::now();
        let key = Ed25519KeyPair::from_seed_unchecked(&[15; 32]).unwrap();
        let manifest_v40 = realistic_v040_manifest(now, b"zip-40", 4, 1024);
        let env_v40 = sign_test_envelope(&key, &manifest_v40, false);
        let mut manifest_v50 = realistic_v040_manifest(now, b"zip-50", 4, 1024);
        manifest_v50["version"] = json!("0.5.0");
        manifest_v50["build"] = json!(50);
        let env_v50 = sign_test_envelope(&key, &manifest_v50, false);

        // Intentionally use the SAME ETag across both releases to prove tag binding
        // suppresses conditional headers when `releases/latest` moves to a new tag!
        let shared_etag = "\"shared-etag\"";
        let shared_lm = "Thu, 10 Dec 2026 00:00:00 GMT";
        let latest_is_v50 = Arc::new(AtomicBool::new(false));
        let tag_flag = latest_is_v50.clone();

        let github = MockHttpServer::start(move |req| match req.target.as_str() {
            "/BroToolbox/BroScribe/releases/latest/download/broscribe-update.json" => {
                let tag = if tag_flag.load(Ordering::SeqCst) {
                    "v0.5.0"
                } else {
                    "v0.4.0"
                };
                MockResponse::redirect(
                    &format!(
                        "https://github.com/BroToolbox/BroScribe/releases/download/{tag}/broscribe-update.json"
                    ),
                    b"<html>r1</html>".to_vec(),
                )
            }
            "/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json" => {
                MockResponse::redirect(
                    "https://release-assets.githubusercontent.com/v40.json?sig=secret-token-40",
                    b"<html>r2</html>".to_vec(),
                )
            }
            "/BroToolbox/BroScribe/releases/download/v0.5.0/broscribe-update.json" => {
                MockResponse::redirect(
                    "https://release-assets.githubusercontent.com/v50.json?sig=secret-token-50",
                    b"<html>r2</html>".to_vec(),
                )
            }
            _ => MockResponse::ok(Vec::new()),
        });

        let env_v40_clone = env_v40.clone();
        let env_v50_clone = env_v50.clone();
        let asset = MockHttpServer::start(move |req| {
            if req.header("if-none-match") == Some(shared_etag) {
                return MockResponse::not_modified(vec![("ETag".into(), shared_etag.into())]);
            }
            let body = if req.target.starts_with("/v50.json") {
                env_v50_clone.clone()
            } else {
                env_v40_clone.clone()
            };
            MockResponse::ok(body)
                .with_header("ETag", shared_etag)
                .with_header("Last-Modified", shared_lm)
        });

        let transport = HttpsTransport::for_loopback_test(github.addr, asset.addr);
        let settings = UpdateSettings {
            enabled: true,
            feed_url: None,
            channel: "stable".into(),
            trusted_keys: vec![crate::settings::hex(key.public_key().as_ref())],
            signer: Some("TEAMID1234".into()),
        };
        let mut updater = Updater::open(&state_dir, &settings, &platform, &transport).unwrap();
        let cache_path = state_dir.join("feed-cache.json");

        // 1. Cold check on v0.4.0 caches the resolved tag URL with NO query/signed tokens.
        let outcome = updater.check(now, &Cancel::new()).unwrap();
        assert!(
            matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 40)
        );
        let raw_cache = std::fs::read_to_string(&cache_path).unwrap();
        assert!(
            !raw_cache.contains("secret-token"),
            "signed CDN query tokens must never be persisted in feed-cache.json"
        );
        let cache_json: serde_json::Value = serde_json::from_str(&raw_cache).unwrap();
        assert_eq!(
            cache_json["resource_id"],
            json!(
                "https://github.com/BroToolbox/BroScribe/releases/download/v0.4.0/broscribe-update.json"
            )
        );

        // 2. When `releases/latest` moves to v0.5.0, old v0.4.0 validators MUST NOT be sent!
        latest_is_v50.store(true, Ordering::SeqCst);
        asset.reset_counts();
        let outcome = updater.check(now, &Cancel::new()).unwrap();
        assert!(
            matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 50),
            "must fetch v0.5.0 unconditionally when resolved tag changes"
        );
        let v50_reqs = asset.requests();
        assert_eq!(v50_reqs.len(), 1);
        assert_eq!(v50_reqs[0].header("if-none-match"), None);
        assert_eq!(v50_reqs[0].header("if-modified-since"), None);
        assert_eq!(v50_reqs[0].header("accept-encoding"), Some("gzip"));
        let updated_cache: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
        assert_eq!(
            updated_cache["resource_id"],
            json!(
                "https://github.com/BroToolbox/BroScribe/releases/download/v0.5.0/broscribe-update.json"
            )
        );

        // 3. Steady-state check on v0.5.0 now hits 304 with matching tag identity.
        asset.reset_counts();
        let outcome = updater.check(now, &Cancel::new()).unwrap();
        assert!(
            matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 50)
        );
        assert_eq!(asset.response_body_bytes(), 0);
        assert_eq!(
            asset.requests()[0].header("if-none-match"),
            Some(shared_etag)
        );

        // 4. Malformed validators in feed-cache.json (CRLF injection, wildcard `*`, bad LM)
        //    must self-heal via unconditional fetch and never wedge Updater::check.
        for (label, mutate) in [
            (
                "crlf-in-etag",
                Box::new(|v: &mut serde_json::Value| {
                    v["etag"] = json!("\"bad\r\nInjected: 1\"");
                }) as Box<dyn Fn(&mut serde_json::Value)>,
            ),
            (
                "wildcard-etag",
                Box::new(|v: &mut serde_json::Value| {
                    v["etag"] = json!("*");
                }),
            ),
            (
                "crlf-in-last-modified",
                Box::new(|v: &mut serde_json::Value| {
                    v["last_modified"] = json!("Thu, 10 Dec 2026\r\nX-Evil: 1");
                }),
            ),
            (
                "wildcard-last-modified",
                Box::new(|v: &mut serde_json::Value| {
                    v["last_modified"] = json!("*");
                }),
            ),
            (
                "non-canonical-last-modified",
                Box::new(|v: &mut serde_json::Value| {
                    v["last_modified"] = json!("Thu, 10 Dec 2026 00:00:00 +0000");
                }),
            ),
        ] {
            let mut corrupted = updated_cache.clone();
            mutate(&mut corrupted);
            std::fs::write(&cache_path, serde_json::to_vec(&corrupted).unwrap()).unwrap();

            asset.reset_counts();
            let outcome = updater.check(now, &Cancel::new()).unwrap();
            assert!(
                matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 50),
                "case {label} must self-heal"
            );
            let reqs = asset.requests();
            assert_eq!(
                reqs.len(),
                1,
                "case {label} should make one unconditional fetch"
            );
            assert_eq!(reqs[0].header("if-none-match"), None, "case {label}");
            assert_eq!(reqs[0].header("if-modified-since"), None, "case {label}");

            // Healed cache immediately returns to 304 on the next check.
            asset.reset_counts();
            let outcome = updater.check(now, &Cancel::new()).unwrap();
            assert!(
                matches!(outcome, CheckOutcome::Available(ref offer) if offer.manifest.build == 50)
            );
            assert_eq!(
                asset.response_body_bytes(),
                0,
                "case {label} healed cache must 304"
            );
        }
    }

    #[test]
    fn loopback_close_delimited_short_eof_resumes_and_206_keeps_strong_etag() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Applications/BroScribe.app");
        let state_dir = temp.path().join("updates");
        let installed = PayloadIdentity {
            product: "BroScribe".into(),
            app_id: "org.broscribe.BroScribe".into(),
            version: "0.3.0".into(),
            build: 30,
            target: "aarch64-apple-darwin".into(),
        };
        let next = PayloadIdentity {
            version: "0.4.0".into(),
            build: 40,
            ..installed.clone()
        };
        FakeUpdatePlatform::write_payload(&root, &installed, "TEAMID1234").unwrap();
        let platform = FakeUpdatePlatform::new(root, "aarch64-apple-darwin");

        let (archive, entries, installed_size) = synthetic_archive(&next, "TEAMID1234", 192 * 1024);
        let total = archive.len();
        let cut_50 = total / 2;
        let cut_25 = total / 4;
        let now = Utc::now();
        let key = Ed25519KeyPair::from_seed_unchecked(&[17; 32]).unwrap();
        let manifest = realistic_v040_manifest(now, &archive, entries, installed_size);
        let envelope = sign_test_envelope(&key, &manifest, false);
        let strong_etag = "\"zip-strong-v40\"";
        let lm = "Thu, 10 Dec 2026 00:00:00 GMT";
        let strong_date = "Thu, 10 Dec 2026 00:00:05 GMT";

        let github = MockHttpServer::start(|req| {
            if req.target.ends_with("broscribe-update.json") {
                MockResponse::redirect(
                    "https://release-assets.githubusercontent.com/feed.json",
                    b"<html>r</html>".to_vec(),
                )
            } else {
                MockResponse::redirect(
                    "https://release-assets.githubusercontent.com/archive.zip",
                    b"<html>r</html>".to_vec(),
                )
            }
        });

        let archive_clone = archive.clone();
        let envelope_clone = envelope.clone();
        let attempt = Arc::new(AtomicUsize::new(0));
        let attempt_flag = attempt.clone();
        let asset = MockHttpServer::start(move |req| {
            if req.target == "/feed.json" {
                return MockResponse::ok(envelope_clone.clone());
            }
            let n = attempt_flag.fetch_add(1, Ordering::SeqCst);
            match n {
                0 => {
                    // Close-delimited 200 OK (no Content-Length) ends cleanly at 50% (Ok(0)).
                    MockResponse {
                        status: 200,
                        reason: "OK",
                        headers: vec![
                            ("ETag".into(), strong_etag.into()),
                            ("Last-Modified".into(), lm.into()),
                            ("Date".into(), strong_date.into()),
                        ],
                        body: archive_clone.clone(),
                        truncate_after: Some(cut_50),
                        close: true,
                        omit_content_length: true,
                    }
                }
                1 => {
                    // First 206 omits ETag and sends strong Last-Modified + Date, then drops after 25%.
                    assert_eq!(
                        req.header("range"),
                        Some(format!("bytes={cut_50}-").as_str())
                    );
                    assert_eq!(req.header("if-range"), Some(strong_etag));
                    MockResponse {
                        status: 206,
                        reason: "Partial Content",
                        headers: vec![
                            ("Last-Modified".into(), lm.into()),
                            ("Date".into(), strong_date.into()),
                            (
                                "Content-Range".into(),
                                format!("bytes {cut_50}-{}/{}", total - 1, total),
                            ),
                        ],
                        body: archive_clone[cut_50..].to_vec(),
                        truncate_after: Some(cut_25),
                        close: true,
                        omit_content_length: false,
                    }
                }
                _ => {
                    // Second 206 MUST STILL carry the strong ETag in If-Range (not downgraded to LM)!
                    let offset = cut_50 + cut_25;
                    assert_eq!(
                        req.header("range"),
                        Some(format!("bytes={offset}-").as_str())
                    );
                    assert_eq!(
                        req.header("if-range"),
                        Some(strong_etag),
                        "206 omitting ETag must not downgrade If-Range to Last-Modified"
                    );
                    MockResponse {
                        status: 206,
                        reason: "Partial Content",
                        headers: vec![(
                            "Content-Range".into(),
                            format!("bytes {offset}-{}/{}", total - 1, total),
                        )],
                        body: archive_clone[offset..].to_vec(),
                        truncate_after: None,
                        close: false,
                        omit_content_length: false,
                    }
                }
            }
        });

        let transport = HttpsTransport::for_loopback_test(github.addr, asset.addr);
        let settings = UpdateSettings {
            enabled: true,
            feed_url: None,
            channel: "stable".into(),
            trusted_keys: vec![crate::settings::hex(key.public_key().as_ref())],
            signer: Some("TEAMID1234".into()),
        };
        let mut updater = Updater::open(&state_dir, &settings, &platform, &transport).unwrap();
        let CheckOutcome::Available(offer) = updater.check(now, &Cancel::new()).unwrap() else {
            panic!("expected offer");
        };

        asset.reset_counts();
        let staged = updater
            .download(&offer, &Cancel::new(), &mut |_| {})
            .unwrap();
        assert_eq!(staged.to, next);
        assert_eq!(asset.response_body_bytes(), total as u64);
        updater.discard().unwrap();
        drop(updater);

        // Exhausting retries on persistent close-delimited short EOF fails with SIZE_MISMATCH
        // and cleans up staging.
        let archive_short = archive.clone();
        let always_short = MockHttpServer::start(move |_| MockResponse {
            status: 200,
            reason: "OK",
            headers: Vec::new(),
            body: archive_short.clone(),
            truncate_after: Some(cut_50),
            close: true,
            omit_content_length: true,
        });
        let transport_short = HttpsTransport::for_loopback_test(github.addr, always_short.addr);
        let mut updater_short =
            Updater::open(&state_dir, &settings, &platform, &transport_short).unwrap();
        let err = updater_short
            .download(&offer, &Cancel::new(), &mut |_| {})
            .unwrap_err();
        assert_eq!(err.code(), codes::SIZE_MISMATCH);
        assert_eq!(
            always_short.requests().len(),
            4,
            "1 initial + 3 bounded Range retries before SIZE_MISMATCH"
        );
        assert!(
            !temp
                .path()
                .join("Applications/.BroScribe.app.update")
                .exists()
        );
    }
}
