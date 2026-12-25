//! Shared request and error handling for document extractors.
use crate::emit::parse_header;
use reqwest::{
    Url,
    blocking::{RequestBuilder, Response},
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE},
};

/// Send a document request without exposing URL or header credentials in diagnostics.
pub fn fetch(
    action: &str,
    url: &str,
    headers: &[String],
    build: impl FnOnce(Url) -> RequestBuilder,
) -> Result<Response, String> {
    let mut shown = Url::parse(url).map_err(|_| format!("{action}: invalid URL"))?;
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
    let _ = shown.set_password(None);
    let _ = shown.set_username("");
    shown.set_query(None);
    shown.set_fragment(None);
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
    let status = resp.status();
    if !status.is_success() {
        let mut message = resp.text().unwrap_or_default();
        hidden.sort_by_key(|s| std::cmp::Reverse(s.len()));
        for value in hidden.iter().filter(|s| !s.is_empty()) {
            message = message.replace(value, "***");
        }
        return Err(format!("{action} {shown}: HTTP {status}\n{message}"));
    }

    Ok(resp)
}
