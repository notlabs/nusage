//! One HTTP exchange with a bridge, and what a failed one says about whether the bridge ran the request.
//!
//! A request goes to a bridge that was there a moment ago, without asking first whether it still is.
//! Sending it again after a failure is safe only when the bridge cannot have run it, or when running it twice changes nothing, so every bridge request goes through [`exchange`], which settles that in one place.

use bytes::Bytes;
use reqwest::header::HeaderMap;
use reqwest::{Method, StatusCode};

use crate::Error;
use crate::bridge::{BRIDGE_MARKER_HEADER, BRIDGE_REFUSED_HEADER};

/// What is known about the request of a failed exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fate {
    /// The bridge never ran it: nothing accepted the connection, the bridge turned it away, or something else answered on its port.
    NotRun,
    /// The bridge may have run it and went away before saying so.
    Unknown,
    /// The bridge is there and has the request: it answered, or was still working on it when the time ran out.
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
            Fate::Received => false,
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
    } else if error.is_timeout() || error.is_builder() {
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

/// Send `request` and read the whole answer.
///
/// `kind` is the bridge expected on the port when nothing has confirmed that it is still there: an answer without its marker comes from whatever took the port over, so the bridge never saw the request.
pub(crate) async fn exchange(
    request: reqwest::RequestBuilder,
    kind: Option<&str>,
    describe: impl Fn(String) -> Error,
) -> Result<Reply, Failure> {
    let failed = |error: reqwest::Error| Failure {
        fate: fate_of_error(&error),
        error: describe(error.to_string()),
    };
    let response = request.send().await.map_err(failed)?;
    let status = response.status();
    let headers = response.headers().clone();
    if let Some(kind) = kind
        && !bears_marker(&headers, kind)
    {
        return Err(Failure {
            fate: Fate::NotRun,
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
        }
        assert!(Replay::Safe.allows(Fate::Unknown));
        assert!(!Replay::Never.allows(Fate::Unknown));
    }

    #[tokio::test]
    async fn a_time_limit_means_that_the_bridge_is_still_there() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        // The connection waits to be accepted, so the request gets no answer.
        let request = BridgePeer::confirmed(&url, None)
            .request(Method::GET, "/")
            .timeout(std::time::Duration::from_millis(50));
        let failure = exchange(request, None, Error::Http).await.err().unwrap();
        assert_eq!(failure.fate, Fate::Received);
    }
}
