//! Shared request and error handling for document extractors.
use crate::emit::parse_header;
use reqwest::{
    Url,
    blocking::{RequestBuilder, Response},
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE},
};

/// Keep the document location without login, query or fragment.
pub fn public_url(mut url: Url) -> Url {
    let _ = url.set_password(None);
    let _ = url.set_username("");
    url.set_query(None);
    url.set_fragment(None);
    url
}

/// The credentials of a request, which its answer may repeat.
pub struct Hidden(Vec<String>);

impl Hidden {
    /// Replace every credential in a message from the server.
    pub fn redact(&self, mut message: String) -> String {
        for value in self.0.iter().filter(|s| !s.is_empty()) {
            message = message.replace(value, "***");
        }
        message
    }
}

/// Send a document request without exposing URL or header credentials in diagnostics.
pub fn fetch(
    action: &str,
    url: &str,
    headers: &[String],
    build: impl FnOnce(Url) -> RequestBuilder,
) -> Result<Response, String> {
    fetch_with_hidden(action, url, headers, build).map(|(response, _)| response)
}

/// [`fetch`] for an answer whose text ends up in a message, along with what to redact there.
pub fn fetch_with_hidden(
    action: &str,
    url: &str,
    headers: &[String],
    build: impl FnOnce(Url) -> RequestBuilder,
) -> Result<(Response, Hidden), String> {
    let shown = Url::parse(url).map_err(|_| format!("{action}: invalid URL"))?;
    let mut req = build(shown.clone());
    let mut hidden: Vec<String> = shown.query_pairs().map(|(_, v)| v.into_owned()).collect();
    for value in [Some(shown.username()), shown.password(), shown.fragment()]
        .into_iter()
        .flatten()
    {
        hidden.push(value.into());
        hidden.push(crate::schema_flag::percent_decode(value));
    }
    if let Some(query) = shown.query() {
        hidden.extend(
            query
                .split('&')
                .filter_map(|pair| pair.split_once('=').map(|(_, v)| v.to_owned())),
        );
    }
    let shown = public_url(shown);
    for raw in headers {
        let (k, v) = parse_header(raw).map_err(|_| "invalid --header (expected Key: Value)")?;
        req = req.header(k, v);
    }
    let fetch_error = |err: reqwest::Error| format!("{action} {shown}: {}", err.without_url());
    let (client, req) = req.build_split();
    let req = req.map_err(fetch_error)?;
    // Include Basic authentication that reqwest derived from the URL.
    for (name, value) in req.headers() {
        // The server's message may name a media type, which is no secret.
        if [CONTENT_TYPE, ACCEPT].contains(name) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            if name == AUTHORIZATION
                && let Some((_, credential)) = value.split_once(' ')
            {
                hidden.push(credential.into());
            }
            hidden.push(value.into());
        }
    }
    let resp = client.execute(req).map_err(fetch_error)?;
    hidden.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let hidden = Hidden(hidden);
    let status = resp.status();
    if !status.is_success() {
        let message = hidden.redact(resp.text().unwrap_or_default());
        return Err(format!("{action} {shown}: HTTP {status}\n{message}"));
    }

    Ok((resp, hidden))
}
