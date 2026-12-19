//! Persistent pooled full-duplex WebSocket client (`tokio-tungstenite`) for interactive send/recv/stream.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};
use tokio::task::AbortHandle;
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

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;

struct WsConnection {
    sink: Arc<Mutex<WsSink>>,
    inbound: Mutex<mpsc::UnboundedReceiver<Result<WsFrame, String>>>,
    alive: Arc<AtomicBool>,
    reader_abort: AbortHandle,
}

impl WsConnection {
    async fn connect(key: &WsKey, connect_timeout: Duration) -> Result<Self, Error> {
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
        let (stream, _) =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(req))
                .await
                .map_err(|_| {
                    Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "timed out connecting to WebSocket `{}` after {connect_timeout:?}",
                            key.url
                        ),
                    ))
                })?
                .map_err(|e| Error::Ws(e.to_string()))?;

        let (sink, mut source) = stream.split();
        let sink = Arc::new(Mutex::new(sink));
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel::<Result<WsFrame, String>>();
        let alive = Arc::new(AtomicBool::new(true));

        let sink_r = sink.clone();
        let alive_r = alive.clone();
        let reader_handle = tokio::spawn(async move {
            let mut sent_terminal = false;
            while let Some(frame) = source.next().await {
                match frame {
                    Ok(Message::Text(t)) => {
                        let _ = inbound_tx.send(Ok(WsFrame::Text(t.to_string())));
                    }
                    Ok(Message::Binary(b)) => {
                        let _ = inbound_tx.send(Ok(WsFrame::Binary(b.to_vec())));
                    }
                    Ok(Message::Ping(p)) => {
                        let mut guard = sink_r.lock().await;
                        if let Err(err) = guard.send(Message::Pong(p)).await {
                            alive_r.store(false, Ordering::SeqCst);
                            let _ = inbound_tx.send(Err(err.to_string()));
                            sent_terminal = true;
                            break;
                        }
                    }
                    Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                    Ok(Message::Close(_)) => {
                        alive_r.store(false, Ordering::SeqCst);
                        let _ = inbound_tx.send(Ok(WsFrame::Closed));
                        sent_terminal = true;
                        break;
                    }
                    Err(err) => {
                        alive_r.store(false, Ordering::SeqCst);
                        let _ = inbound_tx.send(Err(err.to_string()));
                        sent_terminal = true;
                        break;
                    }
                }
            }
            alive_r.store(false, Ordering::SeqCst);
            if !sent_terminal {
                let _ = inbound_tx.send(Ok(WsFrame::Closed));
            }
        });

        Ok(Self {
            sink,
            inbound: Mutex::new(inbound_rx),
            alive,
            reader_abort: reader_handle.abort_handle(),
        })
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    async fn send(&self, msg: Message) -> Result<(), Error> {
        let mut guard = self.sink.lock().await;
        if let Err(err) = guard.send(msg).await {
            self.alive.store(false, Ordering::SeqCst);
            return Err(Error::Ws(err.to_string()));
        }
        Ok(())
    }

    async fn recv(
        &self,
        max_frames: usize,
        timeout_ms: Option<u64>,
    ) -> Result<(Vec<WsFrame>, bool), Error> {
        let mut rx = self.inbound.lock().await;
        let mut out = Vec::new();
        let mut saw_closed = false;
        while out.len() < max_frames {
            let next = match timeout_ms {
                Some(ms) => {
                    match tokio::time::timeout(Duration::from_millis(ms), rx.recv()).await {
                        Ok(v) => v,
                        Err(_) => break,
                    }
                }
                None => rx.recv().await,
            };
            let Some(item) = next else {
                self.alive.store(false, Ordering::SeqCst);
                out.push(WsFrame::Closed);
                saw_closed = true;
                break;
            };
            match item {
                Ok(WsFrame::Closed) => {
                    out.push(WsFrame::Closed);
                    saw_closed = true;
                    break;
                }
                Ok(frame) => out.push(frame),
                Err(err) => return Err(Error::Ws(err)),
            }
        }
        Ok((out, saw_closed))
    }

    async fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        self.reader_abort.abort();
        let mut guard = self.sink.lock().await;
        let _ = guard.close().await;
    }
}

impl Drop for WsConnection {
    fn drop(&mut self) {
        self.reader_abort.abort();
    }
}

type WsConnMap = Arc<Mutex<HashMap<WsKey, Arc<WsConnection>>>>;

/// Persistent full-duplex WebSocket connection pool.
#[derive(Clone)]
pub struct WsPool {
    conns: WsConnMap,
    connect_timeout: Duration,
}

impl Default for WsPool {
    fn default() -> Self {
        Self::new()
    }
}

impl WsPool {
    pub fn new() -> Self {
        Self {
            conns: Arc::new(Mutex::new(HashMap::new())),
            connect_timeout: crate::default_connect_timeout(),
        }
    }

    /// Return a lightweight handle sharing the same connection pool with a custom connect timeout.
    pub fn with_connect_timeout(&self, timeout: Duration) -> Self {
        Self {
            conns: self.conns.clone(),
            connect_timeout: timeout,
        }
    }

    async fn get_or_connect(
        &self,
        key: &WsKey,
        allow_draining_dead: bool,
    ) -> Result<Arc<WsConnection>, Error> {
        let mut map = self.conns.lock().await;
        if let Some(existing) = map.get(key) {
            if existing.is_alive() || allow_draining_dead {
                return Ok(existing.clone());
            }
            let stale = map.remove(key);
            if let Some(conn) = stale {
                conn.reader_abort.abort();
            }
        }
        let conn = Arc::new(WsConnection::connect(key, self.connect_timeout).await?);
        map.insert(key.clone(), conn.clone());
        Ok(conn)
    }

    async fn evict_if_same(&self, key: &WsKey, conn: &Arc<WsConnection>) {
        let mut map = self.conns.lock().await;
        if map.get(key).is_some_and(|cur| Arc::ptr_eq(cur, conn)) {
            map.remove(key);
        }
    }

    /// Eagerly establish and cache the WebSocket connection for `key`.
    pub async fn connect(&self, key: &WsKey) -> Result<(), Error> {
        let _ = self.get_or_connect(key, false).await?;
        Ok(())
    }

    /// Check whether a pooled WebSocket connection for `key` exists and is currently alive.
    pub async fn is_connected_alive(&self, key: &WsKey) -> bool {
        self.conns
            .lock()
            .await
            .get(key)
            .is_some_and(|conn| conn.is_alive())
    }

    /// Send a text frame on a pooled WebSocket connection.
    pub async fn send_text(&self, key: &WsKey, text: String) -> Result<(), Error> {
        let conn = self.get_or_connect(key, false).await?;
        if let Err(err) = conn.send(Message::Text(text.into())).await {
            self.evict_if_same(key, &conn).await;
            return Err(err);
        }
        Ok(())
    }

    /// Send a binary frame on a pooled WebSocket connection.
    pub async fn send_binary(&self, key: &WsKey, bytes: Vec<u8>) -> Result<(), Error> {
        let conn = self.get_or_connect(key, false).await?;
        if let Err(err) = conn.send(Message::Binary(bytes.into())).await {
            self.evict_if_same(key, &conn).await;
            return Err(err);
        }
        Ok(())
    }

    /// Receive up to `max_frames` frames (with optional per-frame timeout).
    pub async fn recv(
        &self,
        key: &WsKey,
        max_frames: usize,
        timeout_ms: Option<u64>,
    ) -> Result<Vec<WsFrame>, Error> {
        let conn = self.get_or_connect(key, true).await?;
        match conn.recv(max_frames, timeout_ms).await {
            Ok((frames, saw_closed)) => {
                if saw_closed {
                    self.evict_if_same(key, &conn).await;
                }
                Ok(frames)
            }
            Err(err) => {
                self.evict_if_same(key, &conn).await;
                Err(err)
            }
        }
    }

    /// List open pooled WebSocket URLs (pruning dead connections).
    pub async fn sessions(&self) -> Vec<String> {
        let mut map = self.conns.lock().await;
        map.retain(|_, conn| conn.is_alive());
        let mut urls: Vec<String> = map.keys().map(|k| k.url.clone()).collect();
        urls.sort();
        urls
    }

    /// Close pooled WebSocket connections matching an optional substring filter.
    pub async fn close(&self, filter: Option<&str>) -> usize {
        let removed: Vec<Arc<WsConnection>> = {
            let mut map = self.conns.lock().await;
            let keys: Vec<WsKey> = map
                .keys()
                .filter(|k| filter.is_none_or(|f| k.url.contains(f)))
                .cloned()
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(conn) = map.remove(&k) {
                    removed.push(conn);
                }
            }
            removed
        };
        let count = removed.len();
        for conn in removed {
            conn.close().await;
        }
        count
    }
}
