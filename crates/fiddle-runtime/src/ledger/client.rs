use super::record::{LedgerRecordError, Name, WriteBatch};
use crate::gateway::REDACTED;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Method, StatusCode, Url};
use serde::Deserialize;
use std::net::IpAddr;
use std::sync::OnceLock;
use std::time::Duration;

pub const MAX_RESPONSE_BYTES: usize = 64 << 10;
pub const MAX_DIAGNOSTIC_BYTES: usize = 2048;

const WHOAMI: &str = "v1/whoami";
const RECORDS: &str = "v1/records";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactoryIdentity {
    factory: Name,
}

impl FactoryIdentity {
    pub fn factory(&self) -> &Name {
        &self.factory
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Appended {
    pub accepted: u64,
    pub duplicates: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub error: String,
    pub record_index: Option<usize>,
    pub record_id: Option<String>,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)?;
        match (self.record_index, &self.record_id) {
            (Some(index), Some(id)) => write!(f, " (record {index}, id {id})"),
            (Some(index), None) => write!(f, " (record {index})"),
            (None, Some(id)) => write!(f, " (id {id})"),
            (None, None) => Ok(()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LedgerClientError {
    #[error("the ledger URL {0:?} is not an absolute http or https URL")]
    InvalidUrl(String),

    #[error("the ledger URL names a user name or a password, and a credential travels only as the bearer token; the URL is not repeated here")]
    UrlCredentials,

    #[error("the ledger URL {0:?} is plain http to a host that is not loopback; a bearer token travels over https only")]
    InsecureUrl(String),

    #[error("the ledger token cannot be sent as a bearer header")]
    InvalidToken,

    #[error("no http client could be built for the ledger: {0}")]
    Client(String),

    #[error("whoami answered a person token for {subject}; the runtime writes only with a factory token")]
    PersonToken { subject: String },

    #[error("whoami answered token kind {kind:?}; the runtime writes only with a factory token")]
    UnknownTokenKind { kind: String },

    #[error("whoami answered a factory subject that is not a factory name: {0}")]
    FactorySubject(#[source] LedgerRecordError),

    #[error("the batch cannot be written: {0}")]
    Record(#[from] LedgerRecordError),

    #[error("the ledger refused the batch as schema-invalid or over a cap (HTTP 400): {0}")]
    Invalid(Rejection),

    #[error("the ledger refused the token (HTTP 401): {0}")]
    Unauthorized(Rejection),

    #[error("the ledger forbade the write for this token (HTTP 403): {0}")]
    Forbidden(Rejection),

    #[error("the ledger holds a record id with different content (HTTP 409): {0}")]
    Conflict(Rejection),

    #[error("the ledger refused the request (HTTP {status}): {rejection}")]
    Refused { status: u16, rejection: Rejection },

    #[error("the ledger failed to answer (HTTP {status}): {text}")]
    Unavailable { status: u16, text: String },

    #[error("the ledger could not be reached: {0}")]
    Unreachable(String),

    #[error("the ledger answered HTTP {status} outside its contract: {text}")]
    Malformed { status: u16, text: String },
}

impl LedgerClientError {
    pub fn status(&self) -> Option<u16> {
        match self {
            LedgerClientError::Invalid(_) => Some(400),
            LedgerClientError::Unauthorized(_) => Some(401),
            LedgerClientError::Forbidden(_) => Some(403),
            LedgerClientError::Conflict(_) => Some(409),
            LedgerClientError::Refused { status, .. }
            | LedgerClientError::Unavailable { status, .. }
            | LedgerClientError::Malformed { status, .. } => Some(*status),
            LedgerClientError::InvalidUrl(_)
            | LedgerClientError::UrlCredentials
            | LedgerClientError::InsecureUrl(_)
            | LedgerClientError::InvalidToken
            | LedgerClientError::Client(_)
            | LedgerClientError::PersonToken { .. }
            | LedgerClientError::UnknownTokenKind { .. }
            | LedgerClientError::FactorySubject(_)
            | LedgerClientError::Record(_)
            | LedgerClientError::Unreachable(_) => None,
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(
            self,
            LedgerClientError::Unavailable { .. } | LedgerClientError::Unreachable(_)
        )
    }
}

pub struct LedgerClient {
    client: reqwest::Client,
    base_url: Url,
    bearer: HeaderValue,
    token: String,
    timeout: Duration,
    identity: OnceLock<FactoryIdentity>,
}

impl std::fmt::Debug for LedgerClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerClient")
            .field("base_url", &self.base_url.as_str())
            .field("token", &REDACTED)
            .field("timeout", &self.timeout)
            .field("identity", &self.identity.get())
            .finish()
    }
}

#[derive(Deserialize)]
struct Whoami {
    kind: String,
    subject: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
    #[serde(default)]
    record_index: Option<usize>,
    #[serde(default)]
    record_id: Option<String>,
}

struct Answer {
    status: StatusCode,
    body: Vec<u8>,
    overflowed: bool,
}

impl LedgerClient {
    pub fn new(base_url: &str, token: &str, timeout: Duration) -> Result<Self, LedgerClientError> {
        let base_url = base(base_url)?;
        let mut bearer = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| LedgerClientError::InvalidToken)?;
        bearer.set_sensitive(true);
        let client = reqwest::Client::builder()
            .connect_timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| LedgerClientError::Client(error.to_string()))?;
        Ok(LedgerClient {
            client,
            base_url,
            bearer,
            token: token.to_string(),
            timeout,
            identity: OnceLock::new(),
        })
    }

    pub async fn whoami(&self) -> Result<FactoryIdentity, LedgerClientError> {
        if let Some(identity) = self.identity.get() {
            return Ok(identity.clone());
        }
        let answer = self.send(Method::GET, WHOAMI, None).await?;
        let whoami: Whoami = self.success(&answer)?;
        let identity = match whoami.kind.as_str() {
            "factory" => FactoryIdentity {
                factory: Name::parse(&whoami.subject)
                    .map_err(|error| LedgerClientError::FactorySubject(self.scrubbed(error)))?,
            },
            "person" => {
                return Err(LedgerClientError::PersonToken {
                    subject: self.quotable(&whoami.subject),
                })
            }
            _ => {
                return Err(LedgerClientError::UnknownTokenKind {
                    kind: self.quotable(&whoami.kind),
                })
            }
        };
        Ok(self.identity.get_or_init(|| identity).clone())
    }

    pub async fn append(&self, batch: &WriteBatch) -> Result<Appended, LedgerClientError> {
        let body = batch.encode()?;
        self.append_encoded(body, batch.records().len()).await
    }

    pub(crate) async fn append_encoded(
        &self,
        body: Vec<u8>,
        records: usize,
    ) -> Result<Appended, LedgerClientError> {
        self.whoami().await?;
        let answer = self.send(Method::POST, RECORDS, Some(body)).await?;
        let appended: Appended = self.success(&answer)?;
        let sent = records as u64;
        if appended.accepted.checked_add(appended.duplicates) != Some(sent) {
            return Err(LedgerClientError::Malformed {
                status: answer.status.as_u16(),
                text: format!(
                    "the ledger counted {} accepted and {} duplicates for {sent} records",
                    appended.accepted, appended.duplicates
                ),
            });
        }
        Ok(appended)
    }

    async fn send(
        &self,
        method: Method,
        route: &str,
        body: Option<Vec<u8>>,
    ) -> Result<Answer, LedgerClientError> {
        let url = self
            .base_url
            .join(route)
            .map_err(|_| LedgerClientError::InvalidUrl(self.base_url.to_string()))?;
        let request = self
            .client
            .request(method, url)
            .header(AUTHORIZATION, self.bearer.clone())
            .header(ACCEPT, "application/json")
            .timeout(self.timeout);
        let request = match body {
            Some(body) => request.header(CONTENT_TYPE, "application/json").body(body),
            None => request,
        };
        let mut response = request
            .send()
            .await
            .map_err(|error| self.unreachable(&error))?;
        let status = response.status();
        let mut body = Vec::new();
        let mut overflowed = false;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| self.unreachable(&error))?
        {
            let room = MAX_RESPONSE_BYTES - body.len();
            if chunk.len() > room {
                body.extend_from_slice(&chunk[..room]);
                overflowed = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }
        if overflowed {
            let kept = body.len() - self.token_prefix_at_end(&body);
            body.truncate(kept);
        }
        Ok(Answer {
            status,
            body,
            overflowed,
        })
    }

    fn success<T: serde::de::DeserializeOwned>(
        &self,
        answer: &Answer,
    ) -> Result<T, LedgerClientError> {
        let status = answer.status.as_u16();
        if !answer.status.is_success() {
            return Err(self.failure(answer));
        }
        if answer.overflowed {
            return Err(LedgerClientError::Malformed {
                status,
                text: format!("the answer exceeds {MAX_RESPONSE_BYTES} bytes"),
            });
        }
        serde_json::from_slice(&answer.body).map_err(|error| LedgerClientError::Malformed {
            status,
            text: self.quotable(&format!(
                "{error}: {}",
                String::from_utf8_lossy(&answer.body)
            )),
        })
    }

    fn failure(&self, answer: &Answer) -> LedgerClientError {
        let status = answer.status.as_u16();
        let text = String::from_utf8_lossy(&answer.body);
        let transient = matches!(
            answer.status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        );
        if answer.status.is_server_error() || transient {
            return LedgerClientError::Unavailable {
                status,
                text: self.quotable(&text),
            };
        }
        let parsed = match answer.overflowed {
            true => None,
            false => serde_json::from_slice::<ErrorBody>(&answer.body).ok(),
        };
        let rejection = match parsed {
            Some(body) => Rejection {
                error: self.quotable(&body.error),
                record_index: body.record_index,
                record_id: body.record_id.map(|id| self.quotable(&id)),
            },
            None => Rejection {
                error: self.quotable(&text),
                record_index: None,
                record_id: None,
            },
        };
        match status {
            400 => LedgerClientError::Invalid(rejection),
            401 => LedgerClientError::Unauthorized(rejection),
            403 => LedgerClientError::Forbidden(rejection),
            409 => LedgerClientError::Conflict(rejection),
            _ => LedgerClientError::Refused { status, rejection },
        }
    }

    fn unreachable(&self, error: &reqwest::Error) -> LedgerClientError {
        let mut said = error.to_string();
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            said.push_str(": ");
            said.push_str(&cause.to_string());
            source = cause.source();
        }
        LedgerClientError::Unreachable(self.quotable(&said))
    }

    fn scrubbed(&self, error: LedgerRecordError) -> LedgerRecordError {
        match error {
            LedgerRecordError::InvalidName { value } => LedgerRecordError::InvalidName {
                value: self.quotable(&value),
            },
            other => other,
        }
    }

    fn token_prefix_at_end(&self, body: &[u8]) -> usize {
        let token = self.token.as_bytes();
        (1..token.len())
            .rev()
            .find(|length| body.ends_with(&token[..*length]))
            .unwrap_or(0)
    }

    fn quotable(&self, text: &str) -> String {
        let redacted = match self.token.is_empty() {
            true => text.to_string(),
            false => text.replace(&self.token, REDACTED),
        };
        clamp(redacted.trim())
    }
}

pub fn names_userinfo(endpoint: &str) -> bool {
    let rest = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority.contains('@')
        || Url::parse(endpoint)
            .is_ok_and(|url| !url.username().is_empty() || url.password().is_some())
}

fn base(base_url: &str) -> Result<Url, LedgerClientError> {
    if names_userinfo(base_url) {
        return Err(LedgerClientError::UrlCredentials);
    }
    let invalid = || LedgerClientError::InvalidUrl(clamp(base_url));
    let mut url = Url::parse(base_url).map_err(|_| invalid())?;
    let host = url.host_str().ok_or_else(invalid)?;
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    match url.scheme() {
        "https" => {}
        "http" if loopback => {}
        "http" => return Err(LedgerClientError::InsecureUrl(clamp(base_url))),
        _ => return Err(invalid()),
    }
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

fn clamp(text: &str) -> String {
    if text.len() <= MAX_DIAGNOSTIC_BYTES {
        return text.to_string();
    }
    let mut at = MAX_DIAGNOSTIC_BYTES;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    format!("{}\u{2026} ({} bytes elided)", &text[..at], text.len() - at)
}
