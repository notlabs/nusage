//! One HTTP exchange with a bridge, and what a failed one says about whether the bridge ran the request.
//!
//! A request goes to a bridge that was there a moment ago, without asking first whether it still is.
//! Sending it again after a failure is safe only when the bridge cannot have run it, or when running it twice changes nothing, so every bridge request goes through [`exchange`], which settles that in one place.

use std::time::Duration;

use bytes::Bytes;
use reqwest::header::HeaderMap;
use reqwest::{Method, StatusCode};

use crate::Error;
use crate::bridge::{BRIDGE_MARKER_HEADER, BRIDGE_REFUSED_HEADER};

/// What is known about the request of a failed exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fate {
    /// The bridge never ran it: nothing accepted the connection, or a bridge turned it away.
    NotRun,
    /// It may have run: the bridge went away or stopped responding, or something else answered on its port.
    Unknown,
    /// No answer came in the time that the request had, so the bridge is working on it, or hangs.
    Unanswered,
    /// The bridge is there and answered.
    Received,
}

/// A failed exchange: the error to report, and the [`Fate`] of the request.
#[derive(Debug)]
pub(crate) struct Failure {
    pub fate: Fate,
    pub error: Error,
}

impl Failure {
    pub fn received(error: Error) -> Self {
        Self {
            fate: Fate::Received,
            error,
        }
    }

    pub fn unanswered(error: Error) -> Self {
        Self {
            fate: Fate::Unanswered,
            error,
        }
    }
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        failure.error
    }
}

/// An error found while reading an answer: the bridge had the request.
impl From<serde_json::Error> for Failure {
    fn from(error: serde_json::Error) -> Self {
        Self::received(Error::Json(error))
    }
}

/// Whether a request may be sent again when nobody knows if the bridge ran it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Replay {
    /// It only reads, so running it twice changes nothing.
    Safe,
    /// It may change something, so it is sent again only when it was [`Fate::NotRun`].
    Never,
}

impl Replay {
    pub fn allows(self, fate: Fate) -> bool {
        match fate {
            Fate::NotRun => true,
            Fate::Unknown => self == Self::Safe,
            Fate::Unanswered | Fate::Received => false,
        }
    }
}

/// Where a bridge listens, and the token it asks for.
#[derive(Clone, Copy)]
pub(crate) struct BridgePeer<'a> {
    pub url: &'a str,
    pub token: Option<&'a str>,
    /// The kind of bridge its answers must be marked with, when no health check has just confirmed it.
    pub kind: Option<&'a str>,
}

impl<'a> BridgePeer<'a> {
    /// A bridge that the caller vouches for.
    pub fn confirmed(url: &'a str, token: Option<&'a str>) -> Self {
        Self {
            url,
            token,
            kind: None,
        }
    }

    /// Address `path` on the bridge, authorized.
    pub fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let url = format!("{}{path}", self.url.trim_end_matches('/'));
        let request = crate::loopback_http_client().request(method, url);
        match self.token {
            Some(token) if !token.is_empty() => request.bearer_auth(token),
            _ => request,
        }
    }
}

/// A complete HTTP answer.
pub(crate) struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    fate: Fate,
}

impl Reply {
    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }

    /// Turn an answer that reports a failure into `error`, keeping what its status says about the request.
    pub fn failure(&self, error: Error) -> Failure {
        Failure {
            fate: self.fate,
            error,
        }
    }
}

pub(crate) fn bears_marker(headers: &HeaderMap, kind: &str) -> bool {
    headers
        .get(BRIDGE_MARKER_HEADER)
        .is_some_and(|marker| marker == kind)
}

fn fate_of_error(error: &reqwest::Error) -> Fate {
    if error.is_connect() {
        Fate::NotRun
    } else if error.is_timeout() {
        Fate::Unanswered
    } else if error.is_builder() {
        Fate::Received
    } else {
        Fate::Unknown
    }
}

fn fate_of_answer(status: StatusCode, headers: &HeaderMap) -> Fate {
    let from_bridge = headers.contains_key(BRIDGE_MARKER_HEADER);
    match status {
        // The bridge checks the token, and whether its upstream is alive, before anything else.
        StatusCode::UNAUTHORIZED if from_bridge => Fate::NotRun,
        _ if headers.contains_key(BRIDGE_REFUSED_HEADER) => Fate::NotRun,
        // A bridge that shuts down gives up on the requests it is running.
        StatusCode::SERVICE_UNAVAILABLE | StatusCode::INTERNAL_SERVER_ERROR => Fate::Unknown,
        _ => Fate::Received,
    }
}

/// How long a bridge may take over a request before it has to show that it responds at all.
const PATIENCE: Duration = Duration::from_secs(1);
/// How long it has to show that.
/// It is generous, so that a busy machine does not pass for a bridge that hangs.
const SIGN_OF_LIFE: Duration = Duration::from_secs(3);

/// Wait for the outcome of a request to `peer`, however long that takes, unless the bridge hangs.
///
/// Nobody asked for its health before sending, so a bridge that accepts requests and never gets to them would otherwise keep the caller waiting for good.
pub(crate) async fn while_responsive<T>(
    peer: &BridgePeer<'_>,
    outcome: impl Future<Output = Result<T, Failure>>,
) -> Result<T, Failure> {
    let mut outcome = std::pin::pin!(outcome);
    if let Ok(outcome) = tokio::time::timeout(PATIENCE, &mut outcome).await {
        return outcome;
    }
    // Whatever it says about its health, a bridge that answers has not hung.
    let sign_of_life = peer
        .request(Method::GET, "/health")
        .timeout(SIGN_OF_LIFE)
        .send();
    let sign_of_life = tokio::select! {
        biased;
        outcome = &mut outcome => return outcome,
        answer = sign_of_life => answer,
    };
    match sign_of_life {
        Ok(_) => outcome.await,
        Err(_) => Err(Failure {
            fate: Fate::Unknown,
            error: Error::Http(
                "the bridge stopped responding, so it is unknown whether the request ran".into(),
            ),
        }),
    }
}

/// Send `request` and read the whole answer.
///
/// `kind` is the bridge expected on the port when nothing has confirmed that it is still there: an answer without its marker comes from whatever took the port over.
pub(crate) async fn exchange(
    request: reqwest::RequestBuilder,
    kind: Option<&str>,
    describe: impl Fn(String) -> Error,
) -> Result<Reply, Failure> {
    let failed = |error: reqwest::Error| Failure {
        fate: fate_of_error(&error),
        error: describe(error.without_url().to_string()),
    };
    let response = request.send().await.map_err(failed)?;
    let status = response.status();
    let headers = response.headers().clone();
    if let Some(kind) = kind
        && !bears_marker(&headers, kind)
    {
        // Another bridge would have turned the token away, but any other program may have acted on the request.
        let fate = match fate_of_answer(status, &headers) {
            Fate::NotRun => Fate::NotRun,
            _ => Fate::Unknown,
        };
        return Err(Failure {
            fate,
            error: describe(format!(
                "HTTP {status} from something other than a `{kind}` bridge"
            )),
        });
    }
    let fate = fate_of_answer(status, &headers);
    let body = response.bytes().await.map_err(failed)?;
    Ok(Reply {
        status,
        headers,
        body,
        fate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_tells_whether_the_request_ran() {
        let bridge = |names: &[&str]| -> HeaderMap {
            let headers = names.iter().map(|name| {
                let name: reqwest::header::HeaderName = name.parse().unwrap();
                (name, reqwest::header::HeaderValue::from_static("mcp"))
            });
            headers.collect()
        };
        let marked = bridge(&[BRIDGE_MARKER_HEADER]);
        let refused = bridge(&[BRIDGE_MARKER_HEADER, BRIDGE_REFUSED_HEADER]);
        let unmarked = bridge(&[]);
        for (status, headers, fate) in [
            (503, &refused, Fate::NotRun),
            (401, &marked, Fate::NotRun),
            (503, &marked, Fate::Unknown),
            (500, &marked, Fate::Unknown),
            // Someone else asks for credentials: a server that the user named, not a bridge.
            (401, &unmarked, Fate::Received),
            (400, &marked, Fate::Received),
            (502, &marked, Fate::Received),
            (200, &marked, Fate::Received),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            assert_eq!(fate_of_answer(status, headers), fate, "{status}");
        }
    }

    #[test]
    fn only_a_request_that_reads_is_sent_again_without_knowing_its_fate() {
        for replay in [Replay::Safe, Replay::Never] {
            assert!(replay.allows(Fate::NotRun));
            assert!(!replay.allows(Fate::Received));
            assert!(!replay.allows(Fate::Unanswered));
        }
        assert!(Replay::Safe.allows(Fate::Unknown));
        assert!(!Replay::Never.allows(Fate::Unknown));
    }

    #[tokio::test]
    async fn a_request_that_ran_out_of_time_is_not_sent_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // The connection waits to be accepted, so the request gets no answer.
        let request = BridgePeer::confirmed(&url, None)
            .request(Method::GET, "/")
            .timeout(Duration::from_millis(50));
        let failure = exchange(request, None, Error::Http).await.err().unwrap();
        assert_eq!(failure.fate, Fate::Unanswered);
    }
}
