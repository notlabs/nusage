//! Persistent pooled full-duplex WebSocket client (`tokio-tungstenite`) for interactive send/recv/stream.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// Default upper bound on unread inbound WebSocket frames buffered per connection.
pub const DEFAULT_MAX_INBOUND_FRAMES: usize = 1024;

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

struct InboundState {
    rx: mpsc::Receiver<Result<WsFrame, String>>,
    pending_error: Option<String>,
}

struct WsConnection {
    sink: Arc<Mutex<WsSink>>,
    inbound: Mutex<InboundState>,
    transport_alive: Arc<AtomicBool>,
    reader_done: Arc<AtomicBool>,
    pending_data_frames: Arc<AtomicUsize>,
    pending_error_queued: Arc<AtomicBool>,
    drained: Arc<AtomicBool>,
    reader_abort: AbortHandle,
}

impl WsConnection {
    async fn connect(
        key: &WsKey,
        connect_timeout: Duration,
        max_inbound_frames: usize,
    ) -> Result<Self, Error> {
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
                            crate::shown_url(&key.url)
                        ),
                    ))
                })?
                .map_err(|e| Error::Ws(e.to_string()))?;

        let (sink, mut source) = stream.split();
        let sink = Arc::new(Mutex::new(sink));
        let (inbound_tx, inbound_rx) =
            mpsc::channel::<Result<WsFrame, String>>(max_inbound_frames.max(1));
        let transport_alive = Arc::new(AtomicBool::new(true));
        let reader_done = Arc::new(AtomicBool::new(false));
        let pending_data_frames = Arc::new(AtomicUsize::new(0));
        let pending_error_queued = Arc::new(AtomicBool::new(false));
        let drained = Arc::new(AtomicBool::new(false));

        let sink_r = sink.clone();
        let transport_alive_r = transport_alive.clone();
        let reader_done_r = reader_done.clone();
        let pending_data_r = pending_data_frames.clone();
        let pending_error_r = pending_error_queued.clone();
        let reader_handle = tokio::spawn(async move {
            let mut sent_terminal = false;
            while let Some(frame) = source.next().await {
                match frame {
                    Ok(Message::Text(t)) => {
                        let Ok(permit) = inbound_tx.reserve().await else {
                            break;
                        };
                        pending_data_r.fetch_add(1, Ordering::SeqCst);
                        permit.send(Ok(WsFrame::Text(t.to_string())));
                    }
                    Ok(Message::Binary(b)) => {
                        let Ok(permit) = inbound_tx.reserve().await else {
                            break;
                        };
                        pending_data_r.fetch_add(1, Ordering::SeqCst);
                        permit.send(Ok(WsFrame::Binary(b.to_vec())));
                    }
                    Ok(Message::Ping(p)) => {
                        let mut guard = sink_r.lock().await;
                        if let Err(err) = guard.send(Message::Pong(p)).await {
                            transport_alive_r.store(false, Ordering::SeqCst);
                            if let Ok(permit) = inbound_tx.reserve().await {
                                pending_error_r.store(true, Ordering::SeqCst);
                                permit.send(Err(err.to_string()));
                            }
                            sent_terminal = true;
                            break;
                        }
                    }
                    Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
                    Ok(Message::Close(_)) => {
                        transport_alive_r.store(false, Ordering::SeqCst);
                        if let Ok(permit) = inbound_tx.reserve().await {
                            permit.send(Ok(WsFrame::Closed));
                        }
                        sent_terminal = true;
                        break;
                    }
                    Err(err) => {
                        transport_alive_r.store(false, Ordering::SeqCst);
                        if let Ok(permit) = inbound_tx.reserve().await {
                            pending_error_r.store(true, Ordering::SeqCst);
                            permit.send(Err(err.to_string()));
                        }
                        sent_terminal = true;
                        break;
                    }
                }
            }
            transport_alive_r.store(false, Ordering::SeqCst);
            if !sent_terminal && let Ok(permit) = inbound_tx.reserve().await {
                permit.send(Ok(WsFrame::Closed));
            }
            reader_done_r.store(true, Ordering::SeqCst);
        });

        Ok(Self {
            sink,
            inbound: Mutex::new(InboundState {
                rx: inbound_rx,
                pending_error: None,
            }),
            transport_alive,
            reader_done,
            pending_data_frames,
            pending_error_queued,
            drained,
            reader_abort: reader_handle.abort_handle(),
        })
    }

    fn is_transport_alive(&self) -> bool {
        self.transport_alive.load(Ordering::SeqCst)
    }

    fn pending_data_count(&self) -> usize {
        self.pending_data_frames.load(Ordering::SeqCst)
    }

    fn has_pending_frames(&self) -> bool {
        self.pending_data_count() > 0
    }

    /// Whether the connection is both closed at the transport layer and has no remaining unread data frames or terminal errors to deliver (or has been explicitly drained/closed).
    fn is_exhausted(&self) -> bool {
        self.drained.load(Ordering::SeqCst)
            || (!self.is_transport_alive()
                && self.reader_done.load(Ordering::SeqCst)
                && !self.has_pending_frames()
                && !self.pending_error_queued.load(Ordering::SeqCst))
    }

    async fn send(&self, msg: Message) -> Result<(), Error> {
        let mut guard = self.sink.lock().await;
        if let Err(err) = guard.send(msg).await {
            self.transport_alive.store(false, Ordering::SeqCst);
            return Err(Error::Ws(err.to_string()));
        }
        Ok(())
    }

    async fn recv(
        &self,
        max_frames: usize,
        timeout_ms: Option<u64>,
    ) -> Result<(Vec<WsFrame>, bool), Error> {
        let mut inbound = self.inbound.lock().await;
        if let Some(err) = inbound.pending_error.take() {
            self.pending_error_queued.store(false, Ordering::SeqCst);
            self.transport_alive.store(false, Ordering::SeqCst);
            self.drained.store(true, Ordering::SeqCst);
            return Err(Error::Ws(err));
        }
        let mut out = Vec::new();
        let mut saw_closed = false;
        while out.len() < max_frames {
            let next = match timeout_ms {
                Some(ms) => {
                    match tokio::time::timeout(Duration::from_millis(ms), inbound.rx.recv()).await {
                        Ok(v) => v,
                        Err(_) => break,
                    }
                }
                None => inbound.rx.recv().await,
            };
            let Some(item) = next else {
                self.transport_alive.store(false, Ordering::SeqCst);
                self.drained.store(true, Ordering::SeqCst);
                out.push(WsFrame::Closed);
                saw_closed = true;
                break;
            };
            match item {
                Ok(WsFrame::Closed) => {
                    self.transport_alive.store(false, Ordering::SeqCst);
                    self.drained.store(true, Ordering::SeqCst);
                    out.push(WsFrame::Closed);
                    saw_closed = true;
                    break;
                }
                Ok(frame) => {
                    self.pending_data_frames.fetch_sub(1, Ordering::SeqCst);
                    out.push(frame);
                }
                Err(err) => {
                    self.transport_alive.store(false, Ordering::SeqCst);
                    if out.is_empty() {
                        self.pending_error_queued.store(false, Ordering::SeqCst);
                        self.drained.store(true, Ordering::SeqCst);
                        return Err(Error::Ws(err));
                    }
                    // Preserve already-collected frames in this batch and surface the terminal
                    // transport error on the next `recv()` call.
                    inbound.pending_error = Some(err);
                    self.pending_error_queued.store(true, Ordering::SeqCst);
                    break;
                }
            }
        }
        Ok((out, saw_closed))
    }

    async fn close(&self) {
        self.transport_alive.store(false, Ordering::SeqCst);
        self.pending_error_queued.store(false, Ordering::SeqCst);
        self.drained.store(true, Ordering::SeqCst);
        self.reader_done.store(true, Ordering::SeqCst);
        self.reader_abort.abort();
        let _ = tokio::time::timeout(Duration::from_secs(1), async {
            let mut guard = self.sink.lock().await;
            let _ = guard.close().await;
        })
        .await;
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
    max_inbound_frames: usize,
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
            max_inbound_frames: DEFAULT_MAX_INBOUND_FRAMES,
        }
    }

    /// Return a lightweight handle sharing the same connection pool with a custom connect timeout.
    pub fn with_connect_timeout(&self, timeout: Duration) -> Self {
        Self {
            conns: self.conns.clone(),
            connect_timeout: timeout,
            max_inbound_frames: self.max_inbound_frames,
        }
    }

    /// Return a lightweight handle sharing the same connection pool with a custom bounded inbound frame buffer capacity (minimum 1).
    pub fn with_max_inbound_frames(&self, max_frames: usize) -> Self {
        Self {
            conns: self.conns.clone(),
            connect_timeout: self.connect_timeout,
            max_inbound_frames: max_frames.max(1),
        }
    }

    async fn get_or_connect(
        &self,
        key: &WsKey,
        allow_draining_dead: bool,
    ) -> Result<Arc<WsConnection>, Error> {
        let mut map = self.conns.lock().await;
        if let Some(existing) = map.get(key) {
            if existing.is_transport_alive() || allow_draining_dead {
                return Ok(existing.clone());
            }
            if !existing.is_exhausted() {
                return Err(Error::Ws(
                    "WebSocket transport closed while buffered inbound frames remain unread; call recv to drain before reconnecting"
                        .into(),
                ));
            }
            let stale = map.remove(key);
            if let Some(conn) = stale {
                conn.reader_abort.abort();
            }
        }
        let conn = Arc::new(
            WsConnection::connect(key, self.connect_timeout, self.max_inbound_frames).await?,
        );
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

    /// Check whether a pooled WebSocket connection for `key` exists and its transport is alive.
    pub async fn is_connected_alive(&self, key: &WsKey) -> bool {
        self.conns
            .lock()
            .await
            .get(key)
            .is_some_and(|conn| conn.is_transport_alive())
    }

    /// Check whether a pooled WebSocket connection for `key` has unread buffered data frames.
    pub async fn has_pending_frames(&self, key: &WsKey) -> bool {
        self.conns
            .lock()
            .await
            .get(key)
            .is_some_and(|conn| conn.has_pending_frames())
    }

    /// Return the number of unread buffered data frames queued for `key`.
    pub async fn pending_frame_count(&self, key: &WsKey) -> usize {
        self.conns
            .lock()
            .await
            .get(key)
            .map_or(0, |conn| conn.pending_data_count())
    }

    /// Check whether `key` has an active connection or unread buffered frames awaiting drain.
    pub async fn is_connected_or_draining(&self, key: &WsKey) -> bool {
        self.conns
            .lock()
            .await
            .get(key)
            .is_some_and(|conn| !conn.is_exhausted())
    }

    /// Send a text frame on a pooled WebSocket connection.
    pub async fn send_text(&self, key: &WsKey, text: String) -> Result<(), Error> {
        let conn = self.get_or_connect(key, false).await?;
        if let Err(err) = conn.send(Message::Text(text.into())).await {
            if conn.is_exhausted() {
                self.evict_if_same(key, &conn).await;
            }
            return Err(err);
        }
        Ok(())
    }

    /// Send a binary frame on a pooled WebSocket connection.
    pub async fn send_binary(&self, key: &WsKey, bytes: Vec<u8>) -> Result<(), Error> {
        let conn = self.get_or_connect(key, false).await?;
        if let Err(err) = conn.send(Message::Binary(bytes.into())).await {
            if conn.is_exhausted() {
                self.evict_if_same(key, &conn).await;
            }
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
                if conn.is_exhausted() {
                    self.evict_if_same(key, &conn).await;
                }
                Err(err)
            }
        }
    }

    /// List open pooled WebSocket URLs (pruning exhausted connections while preserving connections with unread buffered frames).
    pub async fn sessions(&self) -> Vec<String> {
        let mut map = self.conns.lock().await;
        map.retain(|_, conn| !conn.is_exhausted());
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn a_websocket_timeout_hides_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let key = WsKey {
            url: format!("ws://{addr}/events?key=s3cret"),
            headers: BTreeMap::new(),
        };
        let limit = Duration::from_millis(50);
        let ws = WsConnection::connect(&key, limit, 1).await.err().unwrap();
        let rpc = crate::jsonrpc::RpcPool::new()
            .with_connect_timeout(limit)
            .connect(&crate::jsonrpc::Target::ws(&key.url, key.headers))
            .await
            .err()
            .unwrap();
        for error in [ws, rpc] {
            let message = error.to_string();
            assert!(
                message.contains(&format!("ws://{addr}/events?key=***")),
                "{message}"
            );
            assert!(!message.contains("s3cret"), "{message}");
        }
    }

    #[tokio::test]
    async fn ws_connection_close_is_bounded_when_sink_mutex_is_held() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _ws = tokio_tungstenite::accept_async(stream).await;
                std::future::pending::<()>().await;
            }
        });

        let key = WsKey {
            url: format!("ws://{addr}"),
            headers: BTreeMap::new(),
        };
        let conn = WsConnection::connect(&key, Duration::from_secs(2), 16)
            .await
            .unwrap();

        // Hold the sink mutex across `close()` to simulate a blocked writer.
        let _held_sink = conn.sink.lock().await;
        let started = std::time::Instant::now();
        conn.close().await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "WsConnection::close must not hang when sink mutex is held, took {elapsed:?}"
        );
        assert!(!conn.is_transport_alive());
        assert!(conn.is_exhausted());
    }
}
