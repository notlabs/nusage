//! Unified full-duplex JSON-RPC 2.0 client over HTTP, persistent stdio (NDJSON or LSP Content-Length), and persistent WebSocket.
//!
//! Powers OpenRPC, ACP (`agy acp`, `copilot --acp`), flat-session CDP (`sessionId` top-level multiplexing), and the WebMCP bridge.
//!
//! Persistent stdio and WebSocket transports run a background reader task that routes responses by `id` (enabling concurrent multiplexed requests) while capturing every server-pushed notification in a sequence-numbered ring buffer + broadcast channel (`events`, `wait_event`, `call_streaming`, and live subscriptions).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdout, Command};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;

use crate::Error;
use crate::exchange::{BridgePeer, Failure, Reply, exchange};

const MAX_BUFFERED_EVENTS: usize = 2048;

/// Framing for stdio JSON-RPC 2.0 streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Framing {
    Ndjson,
    ContentLength,
}

impl Framing {
    pub fn parse(s: &str) -> Result<Self, Error> {
        match s {
            "ndjson" | "jsonl" | "" => Ok(Self::Ndjson),
            "content-length" | "lsp" => Ok(Self::ContentLength),
            other => Err(Error::Invalid(format!(
                "unsupported JSON-RPC framing `{other}` (expected ndjson or content-length)"
            ))),
        }
    }
}

/// Returns `true` when `url` looks like a Chrome DevTools Protocol WebSocket endpoint (`/devtools/browser/...`, `/devtools/page/...`, etc.).
///
/// Chrome CDP strictly rejects `"jsonrpc": "2.0"` in outbound request frames with `-32600`.
pub fn is_cdp_ws_url(url: &str) -> bool {
    url.contains("/devtools/")
}

/// Transport specifier for a JSON-RPC 2.0 / CDP endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    Stdio {
        command: String,
        args: Vec<String>,
        framing: Framing,
    },
    Ws {
        url: String,
        headers: BTreeMap<String, String>,
        /// Omit `"jsonrpc": "2.0"` from outbound WebSocket frames (required by Chrome CDP; automatically enabled when `url` contains `/devtools/`).
        omit_jsonrpc: bool,
    },
}

impl Target {
    /// Construct a WebSocket RPC target, automatically omitting `"jsonrpc": "2.0"` when `url` points to a Chrome DevTools Protocol (`/devtools/...`) endpoint.
    pub fn ws(url: impl Into<String>, headers: BTreeMap<String, String>) -> Self {
        let url = url.into();
        let omit_jsonrpc = is_cdp_ws_url(&url);
        Self::Ws {
            url,
            headers,
            omit_jsonrpc,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Target::Http { url, .. } => format!("http:{url}"),
            Target::Stdio { command, args, .. } => {
                if args.is_empty() {
                    format!("stdio:{command}")
                } else {
                    format!("stdio:{command} {}", args.join(" "))
                }
            }
            Target::Ws { url, .. } => format!("ws:{url}"),
        }
    }
}

/// A server-pushed JSON-RPC 2.0 notification/event (e.g. CDP `Page.loadEventFired`, `WebMCP.toolsAdded`, or ACP `session/update`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RpcEvent {
    /// Monotonically increasing sequence number within the connection (1-based).
    pub seq: u64,
    /// Notification method name.
    pub method: String,
    /// Notification `params` payload (`null` when omitted).
    pub params: Value,
    /// Optional top-level `sessionId` (flat-session CDP multiplexing).
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Result of a streaming JSON-RPC 2.0 request: all notifications observed while the request was in flight, followed by the final JSON-RPC `result`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StreamedCall {
    pub events: Vec<RpcEvent>,
    pub result: Value,
}

impl StreamedCall {
    /// Hand the finished call over as the stream it would have been.
    pub(crate) fn into_channel(self) -> mpsc::Receiver<Result<RpcStreamItem, Error>> {
        // The channel has room for every item, so nothing has to wait for the reader.
        let (tx, rx) = mpsc::channel(self.events.len() + 1);
        let result = RpcStreamItem::Result {
            result: self.result,
        };
        for item in self.events.into_iter().map(RpcStreamItem::Event) {
            let _ = tx.try_send(Ok(item));
        }
        let _ = tx.try_send(Ok(result));
        rx
    }
}

/// One incremental item yielded by a streaming JSON-RPC 2.0 request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcStreamItem {
    Event(RpcEvent),
    Result { result: Value },
}

type Pending = std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value, Error>>>>;
type PendingMap = Arc<Pending>;

// No lock is held across an await, so cancellation can remove the sender synchronously.
struct PendingRequest<'a>(&'a Pending, u64);

impl Drop for PendingRequest<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

/// Signals for the end of each direction of a persistent connection.
#[derive(Clone, Default)]
struct Pipes {
    /// Cancelled to end the input of the server, once every message sent so far is written.
    input: CancellationToken,
    /// Cancelled when the server has ended its output.
    output: CancellationToken,
}

type CloseHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// A message on its way to the task that writes to the peer.
struct Outbound {
    message: Value,
    /// Told when the message is written, for a sender that no response will tell.
    written: Option<oneshot::Sender<()>>,
}

// The reader must not keep the writer (and the child's stdin) alive.
struct Responder {
    outbound: mpsc::WeakUnboundedSender<Outbound>,
    omit_jsonrpc: bool,
}

impl Responder {
    fn reject(&self, id: &Value) {
        if let Some(tx) = self.outbound.upgrade() {
            let mut message =
                json!({"id": id, "error": {"code": -32601, "message": "Method not found"}});
            if !self.omit_jsonrpc {
                message["jsonrpc"] = json!("2.0");
            }
            let _ = tx.send(Outbound {
                message,
                written: None,
            });
        }
    }
}

/// Shared full-duplex persistent JSON-RPC 2.0 / CDP connection (stdio or WebSocket).
#[derive(Clone)]
pub struct RpcConnection {
    outbound: mpsc::UnboundedSender<Outbound>,
    next_id: Arc<AtomicU64>,
    pending: PendingMap,
    events: Arc<Mutex<VecDeque<RpcEvent>>>,
    next_seq: Arc<AtomicU64>,
    event_tx: broadcast::Sender<RpcEvent>,
    alive: Arc<AtomicBool>,
    killer: CloseHook,
    pipes: Pipes,
    omit_jsonrpc: bool,
    request_timeout: Option<Duration>,
}

impl RpcConnection {
    fn spawn_stdio(
        command: &str,
        args: &[String],
        framing: Framing,
        cwd: Option<&Path>,
        request_timeout: Option<Duration>,
    ) -> Result<Self, Error> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Invalid("failed to capture child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Invalid("failed to capture child stdout".into()))?;

        let (outbound, mut out_rx) = mpsc::unbounded_channel::<Outbound>();
        let pending: PendingMap = Arc::default();
        let events = Arc::new(Mutex::new(VecDeque::with_capacity(128)));
        let next_seq = Arc::new(AtomicU64::new(1));
        let (event_tx, _) = broadcast::channel(512);
        let alive = Arc::new(AtomicBool::new(true));

        let killer_child = Arc::new(Mutex::new(Some(child)));
        let killer_ref = killer_child.clone();
        let killer: Box<dyn FnOnce() + Send> = Box::new(move || {
            if let Ok(mut guard) = killer_ref.try_lock()
                && let Some(mut c) = guard.take()
            {
                let _ = c.start_kill();
            }
        });

        // Writer task
        let alive_w = alive.clone();
        let pipes = Pipes::default();
        let input = pipes.input.clone();
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    biased;
                    next = out_rx.recv() => next,
                    () = input.cancelled() => None,
                };
                let Some(Outbound { message, written }) = next else {
                    break;
                };
                let Ok(body) = serde_json::to_vec(&message) else {
                    continue;
                };
                let write_res: std::io::Result<()> = async {
                    match framing {
                        Framing::Ndjson => {
                            stdin.write_all(&body).await?;
                            stdin.write_all(b"\n").await?;
                        }
                        Framing::ContentLength => {
                            let header = format!("Content-Length: {}\r\n\r\n", body.len());
                            stdin.write_all(header.as_bytes()).await?;
                            stdin.write_all(&body).await?;
                        }
                    }
                    stdin.flush().await
                }
                .await;
                if write_res.is_err() {
                    alive_w.store(false, Ordering::SeqCst);
                    break;
                }
                if let Some(written) = written {
                    let _ = written.send(());
                }
            }
        });

        // Reader task
        let pending_r = pending.clone();
        let events_r = events.clone();
        let next_seq_r = next_seq.clone();
        let event_tx_r = event_tx.clone();
        let alive_r = alive.clone();
        let output = pipes.output.clone();
        let responder = Responder {
            outbound: outbound.downgrade(),
            omit_jsonrpc: false,
        };
        tokio::spawn(async move {
            let _ended = output.drop_guard();
            let mut reader = BufReader::new(stdout);
            let close_reason = loop {
                match read_stdio_frame(&mut reader, framing).await {
                    Ok(msg) => {
                        dispatch_incoming(
                            msg,
                            &pending_r,
                            &events_r,
                            &next_seq_r,
                            &event_tx_r,
                            &responder,
                        )
                        .await;
                    }
                    Err(err) => break err.to_string(),
                }
            };
            alive_r.store(false, Ordering::SeqCst);
            fail_all_pending(&pending_r, &close_reason);
            if let Some(mut c) = killer_child.lock().await.take() {
                let _ = c.start_kill();
            }
        });

        Ok(Self {
            outbound,
            next_id: Arc::new(AtomicU64::new(1)),
            pending,
            events,
            next_seq,
            event_tx,
            alive,
            killer: Arc::new(Mutex::new(Some(killer))),
            pipes,
            omit_jsonrpc: false,
            request_timeout,
        })
    }

    async fn connect_ws(
        url: &str,
        headers: &BTreeMap<String, String>,
        omit_jsonrpc: bool,
        connect_timeout: Duration,
        request_timeout: Option<Duration>,
    ) -> Result<Self, Error> {
        let mut req = url
            .into_client_request()
            .map_err(|e| Error::Ws(e.to_string()))?;
        for (k, v) in headers {
            let name = http::header::HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| Error::Invalid(e.to_string()))?;
            let val = http::header::HeaderValue::from_str(v)
                .map_err(|e| Error::Invalid(e.to_string()))?;
            req.headers_mut().insert(name, val);
        }
        let (stream, _) = tokio::time::timeout(
            connect_timeout,
            tokio_tungstenite::connect_async(req),
        )
        .await
        .map_err(|_| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "timed out connecting to JSON-RPC WebSocket `{}` after {connect_timeout:?}",
                    crate::shown_url(url)
                ),
            ))
        })?
        .map_err(|e| Error::Ws(e.to_string()))?;
        let (mut sink, mut source) = stream.split();

        let (outbound, mut out_rx) = mpsc::unbounded_channel::<Outbound>();
        let (pong_tx, mut pong_rx) = mpsc::unbounded_channel::<Message>();
        let pending: PendingMap = Arc::default();
        let events = Arc::new(Mutex::new(VecDeque::with_capacity(128)));
        let next_seq = Arc::new(AtomicU64::new(1));
        let (event_tx, _) = broadcast::channel(512);
        let alive = Arc::new(AtomicBool::new(true));

        let close_pong = pong_tx.clone();
        let killer: Box<dyn FnOnce() + Send> = Box::new(move || {
            let _ = close_pong.send(Message::Close(None));
        });

        // Writer task
        let alive_w = alive.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(ctrl) = pong_rx.recv() => {
                        let is_close = matches!(ctrl, Message::Close(_));
                        if sink.send(ctrl).await.is_err() || is_close {
                            alive_w.store(false, Ordering::SeqCst);
                            break;
                        }
                    }
                    msg = out_rx.recv() => {
                        let Some(Outbound { message, written }) = msg else { break; };
                        let Ok(text) = serde_json::to_string(&message) else { continue; };
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            alive_w.store(false, Ordering::SeqCst);
                            break;
                        }
                        if let Some(written) = written {
                            let _ = written.send(());
                        }
                    }
                }
            }
        });

        // Reader task
        let pending_r = pending.clone();
        let events_r = events.clone();
        let next_seq_r = next_seq.clone();
        let event_tx_r = event_tx.clone();
        let alive_r = alive.clone();
        let omit_jsonrpc = omit_jsonrpc || is_cdp_ws_url(url);
        let pipes = Pipes::default();
        let ended = pipes.output.clone().drop_guard();
        let responder = Responder {
            outbound: outbound.downgrade(),
            omit_jsonrpc,
        };
        tokio::spawn(async move {
            let _ended = ended;
            let mut close_reason = "WebSocket stream ended".to_string();
            while let Some(frame) = source.next().await {
                match frame {
                    Ok(Message::Text(txt)) => {
                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                            dispatch_incoming(
                                val,
                                &pending_r,
                                &events_r,
                                &next_seq_r,
                                &event_tx_r,
                                &responder,
                            )
                            .await;
                        }
                    }
                    Ok(Message::Binary(bin)) => {
                        if let Ok(val) = serde_json::from_slice::<Value>(&bin) {
                            dispatch_incoming(
                                val,
                                &pending_r,
                                &events_r,
                                &next_seq_r,
                                &event_tx_r,
                                &responder,
                            )
                            .await;
                        }
                    }
                    Ok(Message::Ping(p)) => {
                        let _ = pong_tx.send(Message::Pong(p));
                    }
                    Ok(Message::Close(_)) => {
                        close_reason = "WebSocket closed".to_string();
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        close_reason = format!("WebSocket error: {err}");
                        break;
                    }
                }
            }
            alive_r.store(false, Ordering::SeqCst);
            fail_all_pending(&pending_r, &close_reason);
        });

        Ok(Self {
            outbound,
            next_id: Arc::new(AtomicU64::new(1)),
            pending,
            events,
            next_seq,
            event_tx,
            alive,
            killer: Arc::new(Mutex::new(Some(killer))),
            pipes,
            omit_jsonrpc,
            request_timeout,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn current_seq(&self) -> u64 {
        self.next_seq.load(Ordering::SeqCst).saturating_sub(1)
    }

    /// Subscribe to live server-pushed notifications.
    pub fn subscribe(&self) -> broadcast::Receiver<RpcEvent> {
        self.event_tx.subscribe()
    }

    /// Send a JSON-RPC request and await its matched response (bounded by the connection's request timeout).
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, Error> {
        self.request_with_timeout(method, params, session_id, self.request_timeout)
            .await
    }

    /// Send a JSON-RPC request and await its matched response with an explicit optional timeout.
    pub async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<Value, Error> {
        if !self.is_alive() {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "JSON-RPC connection is closed",
            )));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let _pending = PendingRequest(&self.pending, id);
        let outbound = Outbound {
            message: build_request(Some(id), method, params, session_id, self.omit_jsonrpc),
            written: None,
        };
        if self.outbound.send(outbound).is_err() {
            self.alive.store(false, Ordering::SeqCst);
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "JSON-RPC outbound channel closed",
            )));
        }
        let response = match timeout {
            Some(dur) => match tokio::time::timeout(dur, rx).await {
                Ok(res) => res,
                Err(_) => {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("JSON-RPC request `{method}` timed out after {dur:?}"),
                    )));
                }
            },
            None => rx.await,
        };
        response.map_err(|_| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "JSON-RPC connection closed before response arrived",
            ))
        })?
    }

    /// Send a JSON-RPC request and capture all server notifications emitted while it runs.
    pub async fn request_streaming(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<StreamedCall, Error> {
        self.request_streaming_with_timeout(method, params, session_id, self.request_timeout)
            .await
    }

    /// Send a JSON-RPC request and capture all server notifications emitted while it runs, bounded by an explicit optional timeout.
    pub async fn request_streaming_with_timeout(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<StreamedCall, Error> {
        let mut rx = self.subscribe();
        let start_seq = self.current_seq();
        let req_fut = self.request_with_timeout(method, params, session_id, timeout);
        tokio::pin!(req_fut);

        let mut collected = Vec::new();
        let result = loop {
            tokio::select! {
                res = &mut req_fut => break res?,
                ev = rx.recv() => {
                    match ev {
                        Ok(event) if event.seq > start_seq => {
                            if session_id.is_none_or(|sid| event.session_id.as_deref() == Some(sid)) {
                                collected.push(event);
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {}
                    }
                }
            }
        };
        // Drain any notifications already queued right before the response arrived.
        while let Ok(event) = rx.try_recv() {
            if event.seq > start_seq
                && session_id.is_none_or(|sid| event.session_id.as_deref() == Some(sid))
            {
                collected.push(event);
            }
        }
        Ok(StreamedCall {
            events: collected,
            result,
        })
    }

    /// Send a JSON-RPC request and stream server notifications followed by the final result incrementally over a bounded channel without unbounded buffering.
    pub fn request_streaming_channel(
        &self,
        method: String,
        params: Value,
        session_id: Option<String>,
        timeout: Option<Duration>,
    ) -> mpsc::Receiver<Result<RpcStreamItem, Error>> {
        let conn = self.clone();
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            let mut sub = conn.subscribe();
            let start_seq = conn.current_seq();
            let req_fut =
                conn.request_with_timeout(&method, params, session_id.as_deref(), timeout);
            tokio::pin!(req_fut);

            let result = loop {
                tokio::select! {
                    res = &mut req_fut => break res,
                    ev = sub.recv() => {
                        match ev {
                            Ok(event) if event.seq > start_seq => {
                                if session_id.as_deref().is_none_or(|sid| event.session_id.as_deref() == Some(sid))
                                    && tx.send(Ok(RpcStreamItem::Event(event))).await.is_err()
                                {
                                    return;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                let _ = tx
                                    .send(Err(Error::Io(std::io::Error::other(format!(
                                        "JSON-RPC stream lagged and skipped {skipped} notifications"
                                    )))))
                                    .await;
                                return;
                            }
                            Ok(_) | Err(broadcast::error::RecvError::Closed) => {}
                        }
                    }
                }
            };
            loop {
                match sub.try_recv() {
                    Ok(event) => {
                        if event.seq > start_seq
                            && session_id
                                .as_deref()
                                .is_none_or(|sid| event.session_id.as_deref() == Some(sid))
                            && tx.send(Ok(RpcStreamItem::Event(event))).await.is_err()
                        {
                            return;
                        }
                    }
                    Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                        let _ = tx
                            .send(Err(Error::Io(std::io::Error::other(format!(
                                "JSON-RPC stream lagged and skipped {skipped} notifications"
                            )))))
                            .await;
                        return;
                    }
                    Err(
                        broadcast::error::TryRecvError::Empty
                        | broadcast::error::TryRecvError::Closed,
                    ) => break,
                }
            }
            match result {
                Ok(val) => {
                    let _ = tx.send(Ok(RpcStreamItem::Result { result: val })).await;
                }
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                }
            }
        });
        rx
    }

    /// Send a JSON-RPC notification (no `id`, no response expected), and return once it is written, so that closing the connection right after does not lose it.
    pub async fn notify(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<(), Error> {
        if !self.is_alive() {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "JSON-RPC connection is closed",
            )));
        }
        let (tx, written) = oneshot::channel();
        let outbound = Outbound {
            message: build_request(None, method, params, session_id, self.omit_jsonrpc),
            written: Some(tx),
        };
        let closed = || {
            self.alive.store(false, Ordering::SeqCst);
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "JSON-RPC outbound channel closed",
            ))
        };
        self.outbound.send(outbound).map_err(|_| closed())?;
        let written = match self.request_timeout {
            Some(timeout) => tokio::time::timeout(timeout, written).await.map_err(|_| {
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("JSON-RPC notification `{method}` was not written after {timeout:?}"),
                ))
            })?,
            None => written.await,
        };
        written.map_err(|_| closed())
    }

    /// Return buffered notifications after `after_seq`, optionally filtered by method prefix & sessionId.
    pub async fn events_since(
        &self,
        after_seq: u64,
        method_prefix: Option<&str>,
        session_id: Option<&str>,
        limit: usize,
    ) -> Vec<RpcEvent> {
        let guard = self.events.lock().await;
        guard
            .iter()
            .filter(|ev| ev.seq > after_seq)
            .filter(|ev| method_prefix.is_none_or(|p| ev.method.starts_with(p)))
            .filter(|ev| session_id.is_none_or(|s| ev.session_id.as_deref() == Some(s)))
            .take(limit.max(1))
            .cloned()
            .collect()
    }

    /// Wait for the next notification matching `method` (exact match or `*` / prefix ending with `*`), checking buffered events after `after_seq` first when provided.
    pub async fn wait_event(
        &self,
        method: &str,
        after_seq: Option<u64>,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<RpcEvent, Error> {
        let mut rx = self.subscribe();
        let min_seq = after_seq.unwrap_or_else(|| self.current_seq());
        if after_seq.is_some() {
            let guard = self.events.lock().await;
            if let Some(found) = guard.iter().find(|ev| {
                ev.seq > min_seq
                    && event_method_matches(&ev.method, method)
                    && session_id.is_none_or(|s| ev.session_id.as_deref() == Some(s))
            }) {
                return Ok(found.clone());
            }
        }
        let fut = async {
            loop {
                let next = tokio::select! {
                    biased;
                    event = rx.recv() => event,
                    () = self.pipes.output.cancelled() => Err(broadcast::error::RecvError::Closed),
                };
                match next {
                    Ok(ev) => {
                        if ev.seq > min_seq
                            && event_method_matches(&ev.method, method)
                            && session_id.is_none_or(|s| ev.session_id.as_deref() == Some(s))
                        {
                            return Ok(ev);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(Error::Io(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "JSON-RPC event stream closed",
                        )));
                    }
                }
            }
        };
        tokio::time::timeout(timeout, fut).await.map_err(|_| {
            Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("timed out waiting for JSON-RPC event `{method}`"),
            ))
        })?
    }

    /// Close the connection / terminate the child process.
    pub async fn close(&self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Some(kill) = self.killer.lock().await.take() {
            kill();
        }
    }
}

fn event_method_matches(actual: &str, pattern: &str) -> bool {
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        actual.starts_with(prefix)
    } else {
        actual == pattern
    }
}

async fn read_stdio_frame(
    reader: &mut BufReader<ChildStdout>,
    framing: Framing,
) -> Result<Value, Error> {
    match framing {
        Framing::Ndjson => loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "JSON-RPC stdio server closed stdout",
                )));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            return Ok(serde_json::from_str(trimmed)?);
        },
        Framing::ContentLength => {
            let mut content_length: Option<usize> = None;
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await?;
                if n == 0 {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "JSON-RPC stdio server closed stdout while reading headers",
                    )));
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().ok();
                }
            }
            let len = content_length.ok_or_else(|| {
                Error::Invalid("missing Content-Length header on stdio JSON-RPC frame".into())
            })?;
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf).await?;
            Ok(serde_json::from_slice(&buf)?)
        }
    }
}

async fn dispatch_incoming(
    msg: Value,
    pending: &Pending,
    events: &Mutex<VecDeque<RpcEvent>>,
    next_seq: &AtomicU64,
    event_tx: &broadcast::Sender<RpcEvent>,
    responder: &Responder,
) {
    if let Some(method) = msg.get("method").and_then(Value::as_str) {
        if let Some(id) = msg.get("id") {
            responder.reject(id);
        }
        let event = RpcEvent {
            seq: next_seq.fetch_add(1, Ordering::SeqCst),
            method: method.to_string(),
            params: msg.get("params").cloned().unwrap_or(Value::Null),
            session_id: msg
                .get("sessionId")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        };
        {
            let mut buf = events.lock().await;
            if buf.len() >= MAX_BUFFERED_EVENTS {
                buf.pop_front();
            }
            buf.push_back(event.clone());
        }
        let _ = event_tx.send(event);
        return;
    }
    // Any response carrying a non-null `id` belongs strictly to that request: correlate only JSON
    // number IDs (matching our strictly numeric outgoing `u64` IDs) and ignore unmatched or
    // non-numeric IDs (such as string IDs like `"02"` or delayed errors after timeout). Never fall
    // through to the id-less fail-all error path.
    if msg.get("id").is_some_and(|id| !id.is_null()) {
        if let Some(id) = extract_numeric_id(&msg)
            && let Some(tx) = pending.lock().unwrap().remove(&id)
        {
            let _ = tx.send(extract_result(msg));
        }
        return;
    }
    // Per JSON-RPC 2.0 §5 (`"id": null`) and Chrome CDP (id-less `-32600` frames), protocol-level
    // errors can arrive without a correlatable `id`. Fail pending requests with the wire error
    // instead of silently dropping the frame and hanging `request()` forever.
    if msg.get("error").is_some_and(|e| !e.is_null()) {
        let (code, message, data) = match extract_result(msg) {
            Err(Error::Rpc {
                code,
                message,
                data,
            }) => (code, message, data),
            _ => (-32000, "unknown JSON-RPC error".to_string(), None),
        };
        let drained: Vec<_> = pending.lock().unwrap().drain().collect();
        for (_, tx) in drained {
            let _ = tx.send(Err(Error::Rpc {
                code,
                message: message.clone(),
                data: data.clone(),
            }));
        }
    }
}

fn fail_all_pending(pending: &Pending, reason: &str) {
    let drained: Vec<_> = pending.lock().unwrap().drain().collect();
    for (_, tx) in drained {
        let _ = tx.send(Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            reason.to_string(),
        ))));
    }
}

type RpcConnKey = (Target, Option<PathBuf>);

/// Persistent JSON-RPC 2.0 session pool.
#[derive(Clone)]
pub struct RpcPool {
    http_id: Arc<AtomicU64>,
    conns: Arc<Mutex<HashMap<RpcConnKey, RpcConnection>>>,
    cwd: Option<PathBuf>,
    connect_timeout: Duration,
    request_timeout: Option<Duration>,
}

impl Default for RpcPool {
    fn default() -> Self {
        Self::new()
    }
}

impl RpcPool {
    pub fn new() -> Self {
        Self {
            http_id: Arc::new(AtomicU64::new(1)),
            conns: Arc::new(Mutex::new(HashMap::new())),
            cwd: None,
            connect_timeout: crate::default_connect_timeout(),
            request_timeout: crate::default_request_timeout(),
        }
    }

    /// Return a lightweight handle sharing the same session pool, scoped to `cwd` for stdio spawns.
    pub fn with_cwd(&self, cwd: Option<PathBuf>) -> Self {
        let mut cloned = self.clone();
        cloned.cwd = cwd;
        cloned
    }

    /// Return a lightweight handle sharing the same session pool with custom connect/request timeouts.
    pub fn with_timeouts(
        &self,
        connect_timeout: Duration,
        request_timeout: Option<Duration>,
    ) -> Self {
        let mut cloned = self.clone();
        cloned.connect_timeout = connect_timeout;
        cloned.request_timeout = request_timeout;
        cloned
    }

    /// Return a lightweight handle sharing the same session pool with a custom connect timeout.
    pub fn with_connect_timeout(&self, connect_timeout: Duration) -> Self {
        let mut cloned = self.clone();
        cloned.connect_timeout = connect_timeout;
        cloned
    }

    /// Return a lightweight handle sharing the same session pool with a custom request timeout (`None` disables request timeouts).
    pub fn with_request_timeout(&self, request_timeout: Option<Duration>) -> Self {
        let mut cloned = self.clone();
        cloned.request_timeout = request_timeout;
        cloned
    }

    fn conn_key(&self, target: &Target) -> RpcConnKey {
        let cwd = match target {
            Target::Stdio { .. } => self
                .cwd
                .as_ref()
                .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())),
            Target::Http { .. } | Target::Ws { .. } => None,
        };
        (target.clone(), cwd)
    }

    /// Connect or retrieve a live persistent [`RpcConnection`] for a stdio or WebSocket target.
    pub async fn connect(&self, target: &Target) -> Result<RpcConnection, Error> {
        let key = self.conn_key(target);
        let mut map = self.conns.lock().await;
        if let Some(existing) = map.get(&key)
            && existing.is_alive()
        {
            return Ok(existing.clone());
        }
        if let Some(stale) = map.remove(&key) {
            stale.close().await;
        }
        let conn = match target {
            Target::Stdio {
                command,
                args,
                framing,
            } => RpcConnection::spawn_stdio(
                command,
                args,
                *framing,
                self.cwd.as_deref(),
                self.request_timeout,
            )?,
            Target::Ws {
                url,
                headers,
                omit_jsonrpc,
            } => {
                RpcConnection::connect_ws(
                    url,
                    headers,
                    *omit_jsonrpc,
                    self.connect_timeout,
                    self.request_timeout,
                )
                .await?
            }
            Target::Http { .. } => {
                return Err(Error::Invalid(
                    "HTTP JSON-RPC is stateless; persistent connection requires stdio or ws".into(),
                ));
            }
        };
        map.insert(key, conn.clone());
        Ok(conn)
    }

    async fn evict_if_same(&self, target: &Target, conn: &RpcConnection) {
        let key = self.conn_key(target);
        let removed = {
            let mut map = self.conns.lock().await;
            if map
                .get(&key)
                .is_some_and(|cur| Arc::ptr_eq(&cur.alive, &conn.alive))
            {
                map.remove(&key)
            } else {
                None
            }
        };
        if let Some(stale) = removed {
            stale.close().await;
        }
    }

    /// Ensure a pooled connection is alive before dispatching request bytes, replacing a cached connection that died externally while idle without ever replaying dispatched calls.
    async fn connect_live_before_dispatch(&self, target: &Target) -> Result<RpcConnection, Error> {
        let conn = self.connect(target).await?;
        if !conn.is_alive() {
            self.evict_if_same(target, &conn).await;
            return self.connect(target).await;
        }
        Ok(conn)
    }

    /// Check whether a pooled stdio/WS connection for `target` exists and is currently alive.
    pub async fn is_connected_alive(&self, target: &Target) -> bool {
        let key = self.conn_key(target);
        self.conns
            .lock()
            .await
            .get(&key)
            .is_some_and(RpcConnection::is_alive)
    }

    /// Invoke a JSON-RPC 2.0 method and return its `result` JSON value.
    pub async fn call(&self, target: &Target, method: &str, params: Value) -> Result<Value, Error> {
        self.call_with_session(target, method, params, None).await
    }

    /// Invoke a JSON-RPC 2.0 method with an optional top-level `sessionId` (flat-session CDP).
    ///
    /// Replaces a dead cached session before dispatch and evicts dead sessions on disconnect, but never replays an already-dispatched request because the server may have already committed a non-idempotent mutation before closing the transport.
    pub async fn call_with_session(
        &self,
        target: &Target,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, Error> {
        match target {
            Target::Http { url, headers } => {
                let peer = HttpPeer::Named { url, headers };
                Ok(self.http_call(&peer, method, &params, session_id).await?)
            }
            Target::Stdio { .. } | Target::Ws { .. } => {
                let conn = self.connect_live_before_dispatch(target).await?;
                let res = conn
                    .request_with_timeout(method, params, session_id, self.request_timeout)
                    .await;
                if res.is_err() && !conn.is_alive() {
                    self.evict_if_same(target, &conn).await;
                }
                res
            }
        }
    }

    /// Invoke a JSON-RPC 2.0 method and return all notifications observed while it executes plus its final result (ACP `session/prompt`, CDP navigation/evaluation).
    pub async fn call_streaming(
        &self,
        target: &Target,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<StreamedCall, Error> {
        match target {
            Target::Http { url, headers } => {
                let peer = HttpPeer::Named { url, headers };
                // `nus bridge --kind rpc` serves `/rpc/stream` beside its `/rpc`.
                if url.trim_end_matches('/').ends_with("/rpc") {
                    Ok(self
                        .http_call_streaming(&peer, method, &params, session_id)
                        .await?)
                } else {
                    let result = self.http_call(&peer, method, &params, session_id).await?;
                    Ok(StreamedCall {
                        events: Vec::new(),
                        result,
                    })
                }
            }
            Target::Stdio { .. } | Target::Ws { .. } => {
                let conn = self.connect_live_before_dispatch(target).await?;
                let res = conn
                    .request_streaming_with_timeout(
                        method,
                        params,
                        session_id,
                        self.request_timeout,
                    )
                    .await;
                if res.is_err() && !conn.is_alive() {
                    self.evict_if_same(target, &conn).await;
                }
                res
            }
        }
    }

    /// Invoke a JSON-RPC 2.0 method and stream notifications plus the final result incrementally over a bounded channel.
    pub async fn call_streaming_channel(
        &self,
        target: &Target,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<mpsc::Receiver<Result<RpcStreamItem, Error>>, Error> {
        match target {
            Target::Stdio { .. } | Target::Ws { .. } => {
                let conn = self.connect_live_before_dispatch(target).await?;
                Ok(conn.request_streaming_channel(
                    method.to_string(),
                    params,
                    session_id.map(ToOwned::to_owned),
                    self.request_timeout,
                ))
            }
            Target::Http { .. } => Ok(self
                .call_streaming(target, method, params, session_id)
                .await?
                .into_channel()),
        }
    }

    /// Send a JSON-RPC 2.0 notification (no response expected).
    pub async fn notify(&self, target: &Target, method: &str, params: Value) -> Result<(), Error> {
        self.notify_with_session(target, method, params, None).await
    }

    /// Send a JSON-RPC 2.0 notification with an optional top-level `sessionId`.
    pub async fn notify_with_session(
        &self,
        target: &Target,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<(), Error> {
        match target {
            Target::Http { url, headers } => {
                let peer = HttpPeer::Named { url, headers };
                Ok(self.http_notify(&peer, method, &params, session_id).await?)
            }
            Target::Stdio { .. } | Target::Ws { .. } => {
                let conn = self.connect_live_before_dispatch(target).await?;
                let res = conn.notify(method, params, session_id).await;
                if res.is_err() && !conn.is_alive() {
                    self.evict_if_same(target, &conn).await;
                }
                res
            }
        }
    }

    /// Fetch buffered notifications from a persistent stdio/WS connection (or HTTP bridge `/rpc/events`).
    pub async fn events_since(
        &self,
        target: &Target,
        after_seq: u64,
        method_prefix: Option<&str>,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RpcEvent>, Error> {
        match target {
            Target::Http { url, headers } => Ok(self
                .http_events_since(
                    &HttpPeer::Named { url, headers },
                    after_seq,
                    method_prefix,
                    session_id,
                    limit,
                )
                .await?),
            Target::Stdio { .. } | Target::Ws { .. } => {
                let conn = self.connect(target).await?;
                Ok(conn
                    .events_since(after_seq, method_prefix, session_id, limit)
                    .await)
            }
        }
    }

    /// Wait for the next matching server-pushed event.
    pub async fn wait_event(
        &self,
        target: &Target,
        method: &str,
        after_seq: Option<u64>,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<RpcEvent, Error> {
        match target {
            Target::Http { url, headers } => Ok(self
                .http_wait_event(
                    &HttpPeer::Named { url, headers },
                    method,
                    after_seq,
                    session_id,
                    timeout,
                )
                .await?),
            Target::Stdio { .. } | Target::Ws { .. } => {
                let conn = self.connect_live_before_dispatch(target).await?;
                let res = conn
                    .wait_event(method, after_seq, session_id, timeout)
                    .await;
                if res.is_err() && !conn.is_alive() {
                    self.evict_if_same(target, &conn).await;
                }
                res
            }
        }
    }

    /// List currently pooled persistent JSON-RPC sessions.
    pub async fn sessions(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .conns
            .lock()
            .await
            .keys()
            .map(|(target, _)| target.describe())
            .collect();
        out.sort();
        out
    }

    /// Close every session, after giving each server that this process runs up to `limit` to act on what it was sent.
    ///
    /// A server that is killed right after a notification may not even have read it.
    pub async fn finish(&self, limit: Duration) {
        let pipes: Vec<Pipes> = {
            let conns = self.conns.lock().await;
            conns
                .iter()
                .filter(|((target, _), _)| matches!(target, Target::Stdio { .. }))
                .map(|(_, conn)| conn.pipes.clone())
                .collect()
        };
        for pipes in &pipes {
            pipes.input.cancel();
        }
        let ended = pipes.iter().map(|pipes| pipes.output.cancelled());
        let _ = tokio::time::timeout(limit, futures_util::future::join_all(ended)).await;
        self.close(None).await;
    }

    /// Close all pooled sessions (or those matching a substring filter).
    pub async fn close(&self, filter: Option<&str>) -> usize {
        let removed: Vec<RpcConnection> = {
            let mut map = self.conns.lock().await;
            let keys: Vec<RpcConnKey> = map
                .keys()
                .filter(|(target, cwd)| {
                    filter.is_none_or(|f| {
                        target.describe().contains(f)
                            || cwd
                                .as_ref()
                                .is_some_and(|p| p.to_string_lossy().contains(f))
                    })
                })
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
        let closed = removed.len();
        for conn in removed {
            conn.close().await;
        }
        closed
    }
}

/// What answers JSON-RPC over HTTP: a server the caller named by its `/rpc` URL, or a bridge.
pub(crate) enum HttpPeer<'a> {
    Named {
        url: &'a str,
        headers: &'a BTreeMap<String, String>,
    },
    Bridge(BridgePeer<'a>),
}

impl HttpPeer<'_> {
    /// Send to `path` as a bridge names it, and read an answer that reports success.
    async fn send(
        &self,
        method: Method,
        path: &str,
        timeout: Option<Duration>,
        fill: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<Reply, Failure> {
        let (url, kind, request) = match self {
            Self::Named { url, headers } => {
                let base = url.trim_end_matches('/');
                let url = match path {
                    "/rpc" => (*url).to_owned(),
                    _ => format!("{}{path}", base.strip_suffix("/rpc").unwrap_or(base)),
                };
                let mut request = crate::http_client().request(method.clone(), &url);
                for (name, value) in *headers {
                    request = request.header(name.as_str(), value.as_str());
                }
                (url, None, request)
            }
            Self::Bridge(peer) => (
                format!("{}{path}", peer.url.trim_end_matches('/')),
                peer.kind,
                peer.request(method.clone(), path),
            ),
        };
        let mut request = fill(request);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let reply = exchange(request, kind, |reason| match self {
            Self::Named { .. } => Error::Http(format!(
                "{method} {} failed: {reason}",
                crate::shown_url(&url)
            )),
            Self::Bridge(_) => Error::Http(reason),
        })
        .await?;
        if !reply.status.is_success() {
            if let Ok(body) = serde_json::from_slice::<Value>(&reply.body)
                && body.pointer("/error/code").is_some_and(Value::is_i64)
                && let Err(error) = extract_result(body)
            {
                return Err(reply.failure(error));
            }
            return Err(reply.failure(Error::Http(format!(
                "{method} {} answered {}: {}",
                crate::shown_url(&url),
                reply.status,
                reply.text()
            ))));
        }
        Ok(reply)
    }

    async fn post(
        &self,
        path: &str,
        message: &RpcMessage<'_>,
        timeout: Option<Duration>,
    ) -> Result<Reply, Failure> {
        self.send(Method::POST, path, timeout, |request| request.json(message))
            .await
    }
}

/// A JSON-RPC message, borrowed from its parts so that a large `params` is not copied to send it.
#[derive(Serialize)]
struct RpcMessage<'a> {
    jsonrpc: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    method: &'a str,
    #[serde(skip_serializing_if = "Value::is_null")]
    params: &'a Value,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

impl<'a> RpcMessage<'a> {
    fn new(
        id: Option<u64>,
        method: &'a str,
        params: &'a Value,
        session_id: Option<&'a str>,
    ) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            method,
            params,
            session_id: session_id.filter(|id| !id.is_empty()),
        }
    }
}

/// The HTTP side of the pool, which bridges and servers named by URL share.
impl RpcPool {
    fn next_http_id(&self) -> u64 {
        self.http_id.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) async fn http_call(
        &self,
        peer: &HttpPeer<'_>,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
    ) -> Result<Value, Failure> {
        let message = RpcMessage::new(Some(self.next_http_id()), method, params, session_id);
        let reply = peer.post("/rpc", &message, self.request_timeout).await?;
        extract_result(serde_json::from_slice(&reply.body)?).map_err(Failure::received)
    }

    pub(crate) async fn http_call_streaming(
        &self,
        peer: &HttpPeer<'_>,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
    ) -> Result<StreamedCall, Failure> {
        let message = RpcMessage::new(Some(self.next_http_id()), method, params, session_id);
        let reply = peer
            .post("/rpc/stream", &message, self.request_timeout)
            .await?;
        let mut answer: Value = serde_json::from_slice(&reply.body)?;
        let events = match answer.get_mut("events") {
            Some(events) => serde_json::from_value(events.take())?,
            None => Vec::new(),
        };
        let result = extract_result(answer).map_err(Failure::received)?;
        Ok(StreamedCall { events, result })
    }

    pub(crate) async fn http_notify(
        &self,
        peer: &HttpPeer<'_>,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
    ) -> Result<(), Failure> {
        let message = RpcMessage::new(None, method, params, session_id);
        peer.post("/rpc", &message, self.request_timeout).await?;
        Ok(())
    }

    pub(crate) async fn http_events_since(
        &self,
        peer: &HttpPeer<'_>,
        after_seq: u64,
        method_prefix: Option<&str>,
        session_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RpcEvent>, Failure> {
        let reply = peer
            .send(
                Method::GET,
                "/rpc/events",
                self.request_timeout,
                |mut request| {
                    request = request.query(&[
                        ("after", after_seq.to_string()),
                        ("limit", limit.to_string()),
                    ]);
                    if let Some(method) = method_prefix {
                        request = request.query(&[("method", method)]);
                    }
                    if let Some(session_id) = session_id {
                        request = request.query(&[("sessionId", session_id)]);
                    }
                    request
                },
            )
            .await?;
        Ok(serde_json::from_slice(&reply.body)?)
    }

    pub(crate) async fn http_wait_event(
        &self,
        peer: &HttpPeer<'_>,
        method: &str,
        after_seq: Option<u64>,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<RpcEvent, Failure> {
        let body = json!({
            "method": method,
            "after": after_seq,
            "sessionId": session_id,
            "timeout_ms": timeout.as_millis() as u64,
        });
        let http_timeout = Some(timeout.saturating_add(Duration::from_secs(5)));
        let reply = peer
            .send(Method::POST, "/rpc/wait-event", http_timeout, |request| {
                request.json(&body)
            })
            .await?;
        Ok(serde_json::from_slice(&reply.body)?)
    }
}

fn build_request(
    id: Option<u64>,
    method: &str,
    params: Value,
    session_id: Option<&str>,
    omit_jsonrpc: bool,
) -> Value {
    let mut obj = serde_json::Map::new();
    if !omit_jsonrpc {
        obj.insert("jsonrpc".into(), Value::String("2.0".into()));
    }
    if let Some(id) = id {
        obj.insert("id".into(), json!(id));
    }
    obj.insert("method".into(), Value::String(method.to_string()));
    if !params.is_null() {
        obj.insert("params".into(), params);
    }
    if let Some(sid) = session_id
        && !sid.is_empty()
    {
        obj.insert("sessionId".into(), Value::String(sid.to_string()));
    }
    Value::Object(obj)
}

/// Extract a JSON-RPC numeric (`u64`) response ID without coercing string IDs (e.g. `"02"` must never collide with numeric `2`).
fn extract_numeric_id(msg: &Value) -> Option<u64> {
    match msg.get("id") {
        Some(Value::Number(n)) => n.as_u64(),
        _ => None,
    }
}

fn extract_result(mut msg: Value) -> Result<Value, Error> {
    if let Some(err) = msg.get("error")
        && !err.is_null()
    {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown JSON-RPC error")
            .to_string();
        let data = err.get("data").cloned();
        return Err(Error::Rpc {
            code,
            message,
            data,
        });
    }
    Ok(msg.get_mut("result").map_or(Value::Null, Value::take))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn http_failures_preserve_rpc_errors_and_replay_rules() {
        use crate::exchange::Fate;
        use axum::{Json, Router, http::StatusCode, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/rpc",
            post(|Json(req): Json<Value>| async move {
                if req["method"] == "bad" {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({
                            "error": {"code": -32602, "message": "bad param", "data": 3}
                        })),
                    )
                } else {
                    (StatusCode::BAD_GATEWAY, Json(json!({"error": "offline"})))
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await });
        let peer = HttpPeer::Bridge(BridgePeer::confirmed(&url, None));
        let pool = RpcPool::new();
        let failure = pool
            .http_call(&peer, "bad", &Value::Null, None)
            .await
            .unwrap_err();
        assert_eq!(failure.fate, Fate::Unknown);
        assert!(
            matches!(failure.error, Error::Rpc {code: -32602, message, data: Some(data)} if message == "bad param" && data == 3)
        );
        let failure = pool
            .http_call(&peer, "other", &Value::Null, None)
            .await
            .unwrap_err();
        assert!(matches!(failure.error, Error::Http(message) if message.contains("502")));
    }

    #[test]
    fn extract_numeric_id_never_coerces_string_ids() {
        assert_eq!(extract_numeric_id(&json!({ "id": 2 })), Some(2));
        assert_eq!(extract_numeric_id(&json!({ "id": "02" })), None);
        assert_eq!(extract_numeric_id(&json!({ "id": "2" })), None);
        assert_eq!(extract_numeric_id(&json!({ "id": "req-2" })), None);
        assert_eq!(extract_numeric_id(&json!({ "id": null })), None);
        assert_eq!(extract_numeric_id(&json!({})), None);
    }

    #[tokio::test]
    async fn dispatch_incoming_ignores_string_id_errors_without_corrupting_numeric_request() {
        let responder = Responder {
            outbound: mpsc::unbounded_channel().0.downgrade(),
            omit_jsonrpc: false,
        };
        let pending = Pending::default();
        let events = Mutex::new(VecDeque::new());
        let next_seq = AtomicU64::new(1);
        let (event_tx, _) = broadcast::channel(16);

        let (tx2, mut rx2) = oneshot::channel();
        pending.lock().unwrap().insert(2, tx2);

        for foreign_id in [json!("02"), json!("2"), json!("foreign-id")] {
            dispatch_incoming(
                json!({
                    "jsonrpc": "2.0",
                    "id": foreign_id,
                    "error": { "code": -32602, "message": "unrelated string-id error" }
                }),
                &pending,
                &events,
                &next_seq,
                &event_tx,
                &responder,
            )
            .await;
            assert!(
                rx2.try_recv().is_err(),
                "string ID error must neither match numeric ID 2 nor fail-all pending requests"
            );
            assert!(pending.lock().unwrap().contains_key(&2));
        }

        dispatch_incoming(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": { "ok": "legitimate-numeric-2" }
            }),
            &pending,
            &events,
            &next_seq,
            &event_tx,
            &responder,
        )
        .await;

        let result = rx2
            .await
            .expect("numeric request 2 channel must resolve")
            .expect("numeric request 2 must receive legitimate result");
        assert_eq!(result, json!({ "ok": "legitimate-numeric-2" }));
    }

    #[tokio::test]
    async fn request_streaming_channel_propagates_broadcast_lag_as_error() {
        let (outbound, mut out_rx) = mpsc::unbounded_channel::<Outbound>();
        let responder = Responder {
            outbound: outbound.downgrade(),
            omit_jsonrpc: false,
        };
        let pending: PendingMap = Arc::default();
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let next_seq = Arc::new(AtomicU64::new(1));
        let (event_tx, _) = broadcast::channel(4);
        let conn = RpcConnection {
            outbound,
            next_id: Arc::new(AtomicU64::new(1)),
            pending: pending.clone(),
            events: events.clone(),
            next_seq: next_seq.clone(),
            event_tx: event_tx.clone(),
            alive: Arc::new(AtomicBool::new(true)),
            killer: Arc::new(Mutex::new(None)),
            pipes: Pipes::default(),
            omit_jsonrpc: false,
            request_timeout: Some(Duration::from_secs(5)),
        };

        let mut rx = conn.request_streaming_channel(
            "demo/stream".into(),
            json!({}),
            None,
            Some(Duration::from_secs(5)),
        );
        let req = out_rx.recv().await.expect("outbound request").message;
        let id = req["id"].as_u64().expect("request id");

        // Overflow the 4-slot broadcast channel before the stream task drains it.
        for i in 0..10 {
            dispatch_incoming(
                json!({ "jsonrpc": "2.0", "method": "chunk", "params": { "n": i } }),
                &pending,
                &events,
                &next_seq,
                &event_tx,
                &responder,
            )
            .await;
        }
        dispatch_incoming(
            json!({ "jsonrpc": "2.0", "id": id, "result": { "done": true } }),
            &pending,
            &events,
            &next_seq,
            &event_tx,
            &responder,
        )
        .await;

        let mut saw_lag_err = false;
        while let Some(item) = rx.recv().await {
            if let Err(err) = item {
                assert!(err.to_string().contains("lagged"), "unexpected err: {err}");
                saw_lag_err = true;
                break;
            }
        }
        assert!(
            saw_lag_err,
            "stream channel must propagate RecvError::Lagged instead of silently dropping chunks"
        );
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn wait_event_checks_buffered_events_before_reporting_eof() {
        let conn = RpcConnection::spawn_stdio(
            "sh",
            &["-c".into(), r#"echo '{"method":"last"}'"#.into()],
            Framing::Ndjson,
            None,
            None,
        )
        .unwrap();
        let limit = Duration::from_secs(2);
        tokio::time::timeout(limit, conn.pipes.output.cancelled())
            .await
            .unwrap();
        assert_eq!(
            conn.wait_event("last", Some(0), None, limit)
                .await
                .unwrap()
                .method,
            "last"
        );
        let error = conn
            .wait_event("missing", None, None, limit)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof));
    }

    #[tokio::test]
    async fn cancelling_an_unlimited_request_removes_its_sender() {
        let (outbound, mut out_rx) = mpsc::unbounded_channel();
        let conn = RpcConnection {
            outbound,
            next_id: Arc::new(AtomicU64::new(1)),
            pending: Arc::default(),
            events: Arc::default(),
            next_seq: Arc::new(AtomicU64::new(1)),
            event_tx: broadcast::channel(4).0,
            alive: Arc::new(AtomicBool::new(true)),
            killer: Arc::new(Mutex::new(None)),
            pipes: Pipes::default(),
            omit_jsonrpc: false,
            request_timeout: None,
        };
        tokio::select! {
            _ = conn.request("silent", Value::Null, None) => panic!("no response"),
            Some(_) = out_rx.recv() => {}
        }
        assert!(conn.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_notification_is_sent_once_it_is_written() {
        let (outbound, mut out_rx) = mpsc::unbounded_channel::<Outbound>();
        let (event_tx, _) = broadcast::channel(4);
        let conn = RpcConnection {
            outbound,
            next_id: Arc::new(AtomicU64::new(1)),
            pending: Arc::default(),
            events: Arc::default(),
            next_seq: Arc::new(AtomicU64::new(1)),
            event_tx,
            alive: Arc::new(AtomicBool::new(true)),
            killer: Arc::new(Mutex::new(None)),
            pipes: Pipes::default(),
            omit_jsonrpc: false,
            request_timeout: Some(Duration::from_secs(5)),
        };
        let notify = |method: &str| {
            let (conn, method) = (conn.clone(), method.to_owned());
            tokio::spawn(async move { conn.notify(&method, Value::Null, None).await })
        };

        let sent = notify("first");
        let first = out_rx.recv().await.unwrap();
        assert_eq!(first.message["method"], "first");
        tokio::task::yield_now().await;
        assert!(!sent.is_finished(), "it is not written yet");
        first.written.unwrap().send(()).unwrap();
        sent.await.unwrap().unwrap();

        // The writer gives up on what it cannot write.
        let lost = notify("second");
        drop(out_rx.recv().await.unwrap());
        assert!(lost.await.unwrap().is_err());
        assert!(!conn.is_alive());
    }
}
