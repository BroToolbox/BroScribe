//! Blocking HTTP over `ureq`. Errors name the failure kind only: ureq
//! messages can carry URLs, and bodies of token requests carry secrets.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::{IntegrationError, Result};

const TIMEOUT: Duration = Duration::from_secs(30);
const BODY_LIMIT: u64 = 16 << 20;

/// A response with any status (HTTP errors are not transport errors here).
pub(crate) struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
    pub etag: Option<String>,
}

impl Reply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self, what: &str) -> Result<T> {
        serde_json::from_slice(&self.body)
            .map_err(|_| IntegrationError::Service(format!("{what}: unexpected reply")))
    }

    /// 408, 429 and 5xx: worth one retry.
    pub fn is_transient(&self) -> bool {
        matches!(self.status, 408 | 429) || self.status >= 500
    }
}

struct LazyTrust {
    store: Arc<dyn broscribe_platform::TrustStore>,
    agent: OnceLock<Option<ureq::Agent>>,
}

#[derive(Clone)]
enum Transport {
    /// Lazily initializes `DEFAULT_AGENT` on first use so `.with_trust_store()`
    /// never constructs an unused WebPKI agent.
    Default,
    Custom(ureq::Agent),
    /// Defers `TrustStore::tls_trust()` until the first remote HTTP request so
    /// startup, local calendars, status reads, and plain sign-out never pay
    /// for OS root-certificate loading. Still fails closed on first use.
    LazyTrust(Arc<LazyTrust>),
    Unavailable,
}

/// A provider transport. A failed availability probe leaves the transport unavailable
/// before connection, with no bundled-root fallback. Later native verifier
/// initialization/evaluation errors remain sanitized transfer failures.
/// Local calendars, removal and plain sign-out never use this transport; only an
/// explicit revoking sign-out does, after the local sign-out is done.
#[derive(Clone)]
pub(crate) struct Http {
    transport: Transport,
}

static DEFAULT_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

impl Http {
    /// Verifies TLS against the bundled public (WebPKI) roots (initialized lazily on use).
    pub fn new() -> Self {
        Self {
            transport: Transport::Default,
        }
    }

    fn resolve_trust_store(store: &dyn broscribe_platform::TrustStore) -> Option<ureq::Agent> {
        match store.tls_trust() {
            Ok(policy) if policy.root_count() != 0 => {
                let roots = match policy {
                    broscribe_platform::TlsTrust::Platform { .. } => {
                        ureq::tls::RootCerts::PlatformVerifier
                    }
                    broscribe_platform::TlsTrust::Certificates(roots) => {
                        ureq::tls::RootCerts::from(
                            roots
                                .iter()
                                .map(|der| ureq::tls::Certificate::from_der(der).to_owned()),
                        )
                    }
                };
                Some(Self::build_agent(
                    ureq::tls::TlsConfig::builder().root_certs(roots).build(),
                ))
            }
            Ok(_) => {
                tracing::warn!("system trust store has no roots; provider connections are off");
                None
            }
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "system trust store unreadable; provider connections are off"
                );
                None
            }
        }
    }

    /// Use the platform-selected strategy, or an exact injected root snapshot.
    /// An unreadable or empty strategy leaves the transport unavailable.
    pub fn from_trust_store(store: &dyn broscribe_platform::TrustStore) -> Self {
        match Self::resolve_trust_store(store) {
            Some(agent) => Self {
                transport: Transport::Custom(agent),
            },
            None => Self {
                transport: Transport::Unavailable,
            },
        }
    }

    /// Lazily resolves a shared [`TrustStore`] on first remote HTTP call.
    /// Fails closed with `trust_store_unavailable` if unreadable or empty.
    pub fn from_shared_trust_store(store: Arc<dyn broscribe_platform::TrustStore>) -> Self {
        Self {
            transport: Transport::LazyTrust(Arc::new(LazyTrust {
                store,
                agent: OnceLock::new(),
            })),
        }
    }

    fn build_agent(tls: ureq::tls::TlsConfig) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .tls_config(tls)
            .user_agent(concat!("broscribe/", env!("CARGO_PKG_VERSION")))
            .build()
            .into()
    }

    fn unavailable_error() -> IntegrationError {
        crate::service::service_error(
            "trust_store_unavailable",
            "the system trust store could not be read, so provider connections are off; local calendars and sign-out still work",
        )
    }

    /// The transport, or `trust_store_unavailable` when no trust anchors could be read.
    /// Callers check it before user-visible steps (opening a sign-in browser).
    pub fn ready(&self) -> Result<&ureq::Agent> {
        match &self.transport {
            Transport::Default => Ok(
                DEFAULT_AGENT.get_or_init(|| Self::build_agent(ureq::tls::TlsConfig::default()))
            ),
            Transport::Custom(agent) => Ok(agent),
            Transport::LazyTrust(lazy) => lazy
                .agent
                .get_or_init(|| Self::resolve_trust_store(lazy.store.as_ref()))
                .as_ref()
                .ok_or_else(Self::unavailable_error),
            Transport::Unavailable => Err(Self::unavailable_error()),
        }
    }

    /// `application/x-www-form-urlencoded` POST (token and device endpoints).
    pub fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<Reply> {
        let resp = self
            .ready()?
            .post(url)
            .header("Accept", "application/json")
            .send_form(form.iter().copied());
        read(resp)
    }

    /// [`Self::post_form`] under a shorter whole-request `timeout`. ureq's timers do not
    /// bound native (Apple `SecTrust`) certificate evaluation, so this is not a hard limit.
    pub fn post_form_with_timeout(
        &self,
        url: &str,
        form: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Reply> {
        let resp = self
            .ready()?
            .post(url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Accept", "application/json")
            .send_form(form.iter().copied());
        read(resp)
    }

    /// GET with an optional bearer token, query pairs, extra headers and optional `If-None-Match`.
    pub fn get(
        &self,
        url: &str,
        bearer: Option<&str>,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        if_none_match: Option<&str>,
    ) -> Result<Reply> {
        let mut req = self.ready()?.get(url).query_pairs(query.iter().copied());
        if let Some(token) = bearer {
            req = req.header("Authorization", &format!("Bearer {token}"));
        }
        if let Some(etag) = if_none_match {
            req = req.header("If-None-Match", etag);
        }
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        read(req.call())
    }
}

fn read(resp: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Reply> {
    read_with_limit(resp, BODY_LIMIT)
}

fn read_with_limit(
    resp: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    limit: u64,
) -> Result<Reply> {
    use std::io::Read as _;

    let mut resp = resp.map_err(|e| IntegrationError::Transient(error_kind(&e).into()))?;
    let status = resp.status().as_u16();
    let etag = resp
        .headers()
        .get(ureq::http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    // ureq's `.limit(...)` bounds compressed wire bytes inside its gzip decoder;
    // the outer `.take(limit + 1)` also caps decompressed output against gzip bombs.
    let cap = limit.saturating_add(1);
    let mut reader = resp.body_mut().with_config().limit(cap).reader().take(cap);
    let mut body = Vec::new();
    reader.read_to_end(&mut body).map_err(|e| {
        let ureq_err: ureq::Error = e.into();
        IntegrationError::Transient(format!("reading the reply: {}", error_kind(&ureq_err)))
    })?;
    if body.len() as u64 > limit {
        return Err(IntegrationError::Transient(
            "reading the reply: reply too large".into(),
        ));
    }
    Ok(Reply { status, body, etag })
}

pub(crate) fn is_reply_too_large(error: &IntegrationError) -> bool {
    matches!(
        error,
        IntegrationError::Transient(msg) if msg.contains("reply too large")
    )
}

fn error_kind(e: &ureq::Error) -> &'static str {
    match e {
        ureq::Error::Timeout(_) => "timed out",
        ureq::Error::Io(_) => "connection error",
        ureq::Error::HostNotFound => "host not found",
        ureq::Error::BodyExceedsLimit(_) => "reply too large",
        _ => "HTTP error",
    }
}
