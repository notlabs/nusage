//! Persistent pooled WebSocket client (`tokio-tungstenite`) for interactive send/recv/stream.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::Error;

/// A WebSocket connection key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WsKey {
    pub url: String,
    pub headers: BTreeMap<String, String>,
}

/// A received WebSocket frame.
#[derive(Debug, Clone)]
pub enum WsFrame {
    Text(String),
    Binary(Vec<u8>),
    Closed,
}

type SharedWsStream = Arc<Mutex<WebSocketStream<MaybeTlsStream<TcpStream>>>>;
type WsConnMap = Arc<Mutex<HashMap<WsKey, SharedWsStream>>>;

/// Persistent WebSocket connection pool.
#[derive(Clone, Default)]
pub struct WsPool {
    conns: WsConnMap,
}

impl WsPool {
    pub fn new() -> Self {
        Self::default()
    }

    async fn get_or_connect(&self, key: &WsKey) -> Result<SharedWsStream, Error> {
        let mut map = self.conns.lock().await;
        if let Some(existing) = map.get(key) {
            return Ok(existing.clone());
        }
        let mut req = key
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| Error::Ws(e.to_string()))?;
        for (k, v) in &key.headers {
            let name = http::header::HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| Error::Invalid(e.to_string()))?;
            let val = http::header::HeaderValue::from_str(v)
                .map_err(|e| Error::Invalid(e.to_string()))?;
            req.headers_mut().insert(name, val);
        }
        let (stream, _) = tokio_tungstenite::connect_async(req)
            .await
            .map_err(|e| Error::Ws(e.to_string()))?;
        let arc = Arc::new(Mutex::new(stream));
        map.insert(key.clone(), arc.clone());
        Ok(arc)
    }

    /// Eagerly establish and cache the WebSocket connection for `key`.
    pub async fn connect(&self, key: &WsKey) -> Result<(), Error> {
        let _ = self.get_or_connect(key).await?;
        Ok(())
    }

    /// Send a text frame on a pooled WebSocket connection.
    pub async fn send_text(&self, key: &WsKey, text: String) -> Result<(), Error> {
        let conn = self.get_or_connect(key).await?;
        let mut guard = conn.lock().await;
        guard
            .send(Message::Text(text.into()))
            .await
            .map_err(|e| Error::Ws(e.to_string()))
    }

    /// Send a binary frame on a pooled WebSocket connection.
    pub async fn send_binary(&self, key: &WsKey, bytes: Vec<u8>) -> Result<(), Error> {
        let conn = self.get_or_connect(key).await?;
        let mut guard = conn.lock().await;
        guard
            .send(Message::Binary(bytes.into()))
            .await
            .map_err(|e| Error::Ws(e.to_string()))
    }

    /// Receive up to `max_frames` frames (with optional per-frame timeout).
    pub async fn recv(
        &self,
        key: &WsKey,
        max_frames: usize,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<WsFrame>, Error> {
        let conn = self.get_or_connect(key).await?;
        let mut guard = conn.lock().await;
        let mut out = Vec::new();
        while out.len() < max_frames {
            let next = match timeout_ms {
                Some(ms) => {
                    match tokio::time::timeout(Duration::from_millis(ms), guard.next()).await {
                        Ok(v) => v,
                        Err(_) => break,
                    }
                }
                None => guard.next().await,
            };
            let Some(frame) = next else {
                out.push(WsFrame::Closed);
                break;
            };
            match frame.map_err(|e| Error::Ws(e.to_string()))? {
                Message::Text(t) => out.push(WsFrame::Text(t.to_string())),
                Message::Binary(b) => out.push(WsFrame::Binary(b.to_vec())),
                Message::Ping(p) => {
                    let _ = guard.send(Message::Pong(p)).await;
                }
                Message::Close(_) => {
                    out.push(WsFrame::Closed);
                    break;
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// List open pooled WebSocket URLs.
    pub async fn sessions(&self) -> Vec<String> {
        let mut urls: Vec<String> = self
            .conns
            .lock()
            .await
            .keys()
            .map(|k| k.url.clone())
            .collect();
        urls.sort();
        urls
    }

    /// Close pooled WebSocket connections matching an optional substring filter.
    pub async fn close(&self, filter: Option<&str>) -> usize {
        let mut map = self.conns.lock().await;
        let keys: Vec<WsKey> = map
            .keys()
            .filter(|k| filter.is_none_or(|f| k.url.contains(f)))
            .cloned()
            .collect();
        let mut count = 0;
        for k in keys {
            if let Some(conn) = map.remove(&k) {
                let mut g = conn.lock().await;
                let _ = g.close(None).await;
                count += 1;
            }
        }
        count
    }
}
