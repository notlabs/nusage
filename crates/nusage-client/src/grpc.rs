//! Dynamic gRPC client built on `tonic` + `prost-reflect`: pooled HTTP/2 channels, dynamic `DynamicMessage` codec (unary, server-streaming, client-streaming, bidi), and live gRPC Server Reflection (`v1` with `v1alpha` fallback).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use bytes::{Buf, BufMut};
use futures_util::StreamExt;
use prost::Message;
use prost_reflect::{
    DescriptorPool, DynamicMessage, MethodDescriptor, ReflectMessage, SerializeOptions,
};
use prost_types::{FileDescriptorProto, FileDescriptorSet};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::client::Grpc;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::metadata::{Ascii, BinaryMetadataKey, BinaryMetadataValue, MetadataKey, MetadataValue};
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{Request, Status};

use crate::Error;
use crate::proto::ProtoCache;

const BASE64_INDIFFERENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Dynamic `tonic::codec::Codec` for arbitrary `prost-reflect` messages.
#[derive(Debug, Clone)]
pub struct DynamicCodec {
    response_desc: prost_reflect::MessageDescriptor,
}

impl DynamicCodec {
    pub fn new(response_desc: prost_reflect::MessageDescriptor) -> Self {
        Self { response_desc }
    }
}

#[derive(Debug, Clone)]
pub struct DynamicEncoder;

impl Encoder for DynamicEncoder {
    type Item = DynamicMessage;
    type Error = Status;

    fn encode(&mut self, item: Self::Item, dst: &mut EncodeBuf<'_>) -> Result<(), Self::Error> {
        let bytes = item.encode_to_vec();
        dst.put_slice(&bytes);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct DynamicDecoder {
    desc: prost_reflect::MessageDescriptor,
}

impl Decoder for DynamicDecoder {
    type Item = DynamicMessage;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Self::Error> {
        let len = src.remaining();
        let bytes = src.copy_to_bytes(len);
        let msg = DynamicMessage::decode(self.desc.clone(), bytes)
            .map_err(|e| Status::internal(format!("decode protobuf response: {e}")))?;
        Ok(Some(msg))
    }
}

impl Codec for DynamicCodec {
    type Encode = DynamicMessage;
    type Decode = DynamicMessage;
    type Encoder = DynamicEncoder;
    type Decoder = DynamicDecoder;

    fn encoder(&mut self) -> Self::Encoder {
        DynamicEncoder
    }

    fn decoder(&mut self) -> Self::Decoder {
        DynamicDecoder {
            desc: self.response_desc.clone(),
        }
    }
}

/// Raw byte passthrough codec used for gRPC Server Reflection without codegen.
#[derive(Debug, Clone, Default)]
struct RawBytesCodec;

#[derive(Debug, Clone, Default)]
struct RawBytesEncoder;

impl Encoder for RawBytesEncoder {
    type Item = Vec<u8>;
    type Error = Status;

    fn encode(&mut self, item: Self::Item, dst: &mut EncodeBuf<'_>) -> Result<(), Self::Error> {
        dst.put_slice(&item);
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
struct RawBytesDecoder;

impl Decoder for RawBytesDecoder {
    type Item = Vec<u8>;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Self::Error> {
        let len = src.remaining();
        Ok(Some(src.copy_to_bytes(len).to_vec()))
    }
}

impl Codec for RawBytesCodec {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = RawBytesEncoder;
    type Decoder = RawBytesDecoder;

    fn encoder(&mut self) -> Self::Encoder {
        RawBytesEncoder
    }

    fn decoder(&mut self) -> Self::Decoder {
        RawBytesDecoder
    }
}

// Minimal proto3 reflection wire messages (binary-compatible with both v1 and v1alpha).
#[derive(Clone, PartialEq, Message)]
struct ServerReflectionRequest {
    #[prost(string, tag = "1")]
    host: String,
    #[prost(oneof = "server_reflection_request::MessageRequest", tags = "3, 4, 7")]
    message_request: Option<server_reflection_request::MessageRequest>,
}

mod server_reflection_request {
    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum MessageRequest {
        #[prost(string, tag = "3")]
        FileByFilename(String),
        #[prost(string, tag = "4")]
        FileContainingSymbol(String),
        #[prost(string, tag = "7")]
        ListServices(String),
    }
}

#[derive(Clone, PartialEq, Message)]
struct ServerReflectionResponse {
    #[prost(message, optional, tag = "4")]
    file_descriptor_response: Option<FileDescriptorResponse>,
    #[prost(message, optional, tag = "6")]
    list_services_response: Option<ListServiceResponse>,
    #[prost(message, optional, tag = "7")]
    error_response: Option<ReflectionErrorResponse>,
}

#[derive(Clone, PartialEq, Message)]
struct FileDescriptorResponse {
    #[prost(bytes = "vec", repeated, tag = "1")]
    file_descriptor_proto: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
struct ListServiceResponse {
    #[prost(message, repeated, tag = "1")]
    service: Vec<ServiceResponse>,
}

#[derive(Clone, PartialEq, Message)]
struct ServiceResponse {
    #[prost(string, tag = "1")]
    name: String,
}

#[derive(Clone, PartialEq, Message)]
struct ReflectionErrorResponse {
    #[prost(int32, tag = "1")]
    error_code: i32,
    #[prost(string, tag = "2")]
    error_message: String,
}

// Canonical `google.rpc.Status` + well-known `google.rpc.*` error detail messages for decoding
// `grpc-status-details-bin` trailers without per-message build-time codegen.
#[derive(Clone, PartialEq, Message)]
struct GoogleRpcStatus {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
    #[prost(message, repeated, tag = "3")]
    details: Vec<prost_types::Any>,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcErrorInfo {
    #[prost(string, tag = "1")]
    reason: String,
    #[prost(string, tag = "2")]
    domain: String,
    #[prost(map = "string, string", tag = "3")]
    metadata: HashMap<String, String>,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcRetryInfo {
    #[prost(message, optional, tag = "1")]
    retry_delay: Option<prost_types::Duration>,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcDebugInfo {
    #[prost(string, repeated, tag = "1")]
    stack_entries: Vec<String>,
    #[prost(string, tag = "2")]
    detail: String,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcQuotaViolation {
    #[prost(string, tag = "1")]
    subject: String,
    #[prost(string, tag = "2")]
    description: String,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcQuotaFailure {
    #[prost(message, repeated, tag = "1")]
    violations: Vec<GoogleRpcQuotaViolation>,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcPreconditionViolation {
    #[prost(string, tag = "1")]
    r#type: String,
    #[prost(string, tag = "2")]
    subject: String,
    #[prost(string, tag = "3")]
    description: String,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcPreconditionFailure {
    #[prost(message, repeated, tag = "1")]
    violations: Vec<GoogleRpcPreconditionViolation>,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcFieldViolation {
    #[prost(string, tag = "1")]
    field: String,
    #[prost(string, tag = "2")]
    description: String,
    #[prost(string, tag = "3")]
    reason: String,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcBadRequest {
    #[prost(message, repeated, tag = "1")]
    field_violations: Vec<GoogleRpcFieldViolation>,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcResourceInfo {
    #[prost(string, tag = "1")]
    resource_type: String,
    #[prost(string, tag = "2")]
    resource_name: String,
    #[prost(string, tag = "3")]
    owner: String,
    #[prost(string, tag = "4")]
    description: String,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcHelpLink {
    #[prost(string, tag = "1")]
    description: String,
    #[prost(string, tag = "2")]
    url: String,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcHelp {
    #[prost(message, repeated, tag = "1")]
    links: Vec<GoogleRpcHelpLink>,
}

#[derive(Clone, PartialEq, Message)]
struct GoogleRpcLocalizedMessage {
    #[prost(string, tag = "1")]
    locale: String,
    #[prost(string, tag = "2")]
    message: String,
}

/// Result of a dynamic gRPC invocation.
#[derive(Debug, Clone)]
pub enum GrpcOutput {
    Unary(Value),
    Stream(Vec<Value>),
}

/// Incremental result of a dynamic gRPC invocation (avoids buffering unbounded streams).
pub enum GrpcCallStream {
    Unary(Value),
    Stream(mpsc::Receiver<Result<Value, Error>>),
}

type ChannelKey = (String, Duration, Option<Duration>);
type ReflectedKey = (String, u128);

/// Pooled dynamic gRPC client.
#[derive(Clone)]
pub struct GrpcPool {
    channels: Arc<Mutex<HashMap<ChannelKey, Channel>>>,
    reflected: Arc<Mutex<HashMap<ReflectedKey, Arc<DescriptorPool>>>>,
    proto: ProtoCache,
    connect_timeout: Duration,
    request_timeout: Option<Duration>,
}

fn transport_error(mut error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    while let Some(cause) = error.source() {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        error = cause;
    }
    message
}

impl GrpcPool {
    pub fn new(proto: ProtoCache) -> Self {
        Self {
            channels: Arc::new(Mutex::new(HashMap::new())),
            reflected: Arc::new(Mutex::new(HashMap::new())),
            proto,
            connect_timeout: crate::default_connect_timeout(),
            request_timeout: crate::default_request_timeout(),
        }
    }

    /// Return a lightweight handle sharing the same caches with custom connect/request timeouts.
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

    /// Return a lightweight handle sharing the same caches with a custom connect timeout.
    pub fn with_connect_timeout(&self, connect_timeout: Duration) -> Self {
        let mut cloned = self.clone();
        cloned.connect_timeout = connect_timeout;
        cloned
    }

    /// Return a lightweight handle sharing the same caches with a custom request timeout (`None` disables request timeouts).
    pub fn with_request_timeout(&self, request_timeout: Option<Duration>) -> Self {
        let mut cloned = self.clone();
        cloned.request_timeout = request_timeout;
        cloned
    }

    async fn channel(&self, endpoint: &str) -> Result<Channel, Error> {
        let key = (
            endpoint.to_string(),
            self.connect_timeout,
            self.request_timeout,
        );
        let mut map = self.channels.lock().await;
        if let Some(ch) = map.get(&key) {
            return Ok(ch.clone());
        }
        let mut ep = Endpoint::from_shared(endpoint.to_string())
            .map_err(|e| {
                Error::Grpc(format!(
                    "invalid endpoint `{}`: {e}",
                    crate::shown_url(endpoint)
                ))
            })?
            .connect_timeout(self.connect_timeout);
        if ep.uri().scheme() == Some(&http::uri::Scheme::HTTPS) {
            ep = ep
                .tls_config(ClientTlsConfig::new().with_enabled_roots())
                .map_err(|e| Error::Grpc(format!("TLS configuration: {}", transport_error(&e))))?;
        }
        if let Some(req_timeout) = self.request_timeout {
            ep = ep.timeout(req_timeout);
        }
        let ch = ep.connect().await.map_err(|e| {
            Error::Grpc(format!(
                "connect `{}`: {}",
                crate::shown_url(endpoint),
                transport_error(&e)
            ))
        })?;
        map.insert(key, ch.clone());
        Ok(ch)
    }

    /// Fetch a `FileDescriptorSet` from a live gRPC server via Server Reflection (`v1` or `v1alpha`).
    pub async fn reflect_descriptor_set(
        &self,
        endpoint: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<FileDescriptorSet, Error> {
        let ch = self.channel(endpoint).await?;
        match reflect_with_path(
            ch.clone(),
            "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
            headers,
            self.request_timeout,
        )
        .await
        {
            Ok(fds) => Ok(fds),
            Err(_) => {
                reflect_with_path(
                    ch,
                    "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo",
                    headers,
                    self.request_timeout,
                )
                .await
            }
        }
    }

    /// Resolve a `DescriptorPool` from a local file or live gRPC Server Reflection (cached per `(endpoint, headers_hash)`).
    pub async fn descriptor_pool(
        &self,
        endpoint: &str,
        descriptor_file: Option<&Path>,
        headers: &BTreeMap<String, String>,
    ) -> Result<Arc<DescriptorPool>, Error> {
        if let Some(file) = descriptor_file {
            return self.proto.load(file);
        }
        let cache_key = (endpoint.to_string(), headers_fingerprint(headers));
        {
            let map = self.reflected.lock().await;
            if let Some(pool) = map.get(&cache_key) {
                return Ok(pool.clone());
            }
        }
        let fds = self.reflect_descriptor_set(endpoint, headers).await?;
        let pool = DescriptorPool::from_file_descriptor_set(fds)
            .map_err(|e| Error::Grpc(format!("reflected descriptors invalid: {e}")))?;
        let arc = Arc::new(pool);
        self.reflected.lock().await.insert(cache_key, arc.clone());
        Ok(arc)
    }

    /// List services declared in a descriptor file or via live gRPC reflection.
    pub async fn list_services(
        &self,
        endpoint: Option<&str>,
        descriptor_file: Option<&Path>,
        headers: &BTreeMap<String, String>,
    ) -> Result<Vec<String>, Error> {
        let pool = if let Some(file) = descriptor_file {
            self.proto.load(file)?
        } else if let Some(ep) = endpoint {
            self.descriptor_pool(ep, None, headers).await?
        } else {
            return Err(Error::Invalid(
                "provide `--descriptor <file>` or `--endpoint <url>`".into(),
            ));
        };
        let mut names: Vec<String> = pool.services().map(|s| s.full_name().to_string()).collect();
        names.sort();
        Ok(names)
    }

    /// Dynamically invoke any gRPC RPC (unary, server-streaming, client-streaming, or bidi).
    pub async fn call(
        &self,
        endpoint: &str,
        descriptor_file: Option<&Path>,
        service_name: &str,
        method_name: &str,
        payload: Value,
        headers: &BTreeMap<String, String>,
    ) -> Result<GrpcOutput, Error> {
        let pool = self
            .descriptor_pool(endpoint, descriptor_file, headers)
            .await?;
        let method = find_method(&pool, service_name, method_name)?;
        let path_str = format!("/{}/{}", method.parent_service().full_name(), method.name());
        let path = http::uri::PathAndQuery::from_str(&path_str)
            .map_err(|e| Error::Grpc(format!("invalid gRPC path `{path_str}`: {e}")))?;

        let channel = self.channel(endpoint).await?;
        let mut client = Grpc::new(channel);
        let codec = DynamicCodec::new(method.output());

        match (method.is_client_streaming(), method.is_server_streaming()) {
            (false, false) => {
                let msg = json_to_dynamic(&method.input(), &payload)?;
                let mut req = Request::new(msg);
                apply_headers(&mut req, headers)?;
                if let Some(t) = self.request_timeout {
                    req.set_timeout(t);
                }
                with_grpc_timeout(self.request_timeout, async {
                    client.ready().await.map_err(|e| {
                        Error::Grpc(format!("channel not ready: {}", transport_error(&e)))
                    })?;
                    let resp = client
                        .unary(req, path, codec)
                        .await
                        .map_err(|s| grpc_status_error(&s, Some(&pool)))?;
                    Ok(GrpcOutput::Unary(dynamic_to_json(&resp.into_inner())?))
                })
                .await
            }
            (false, true) => {
                let msg = json_to_dynamic(&method.input(), &payload)?;
                let mut req = Request::new(msg);
                apply_headers(&mut req, headers)?;
                if let Some(t) = self.request_timeout {
                    req.set_timeout(t);
                }
                with_grpc_timeout(self.request_timeout, async {
                    client.ready().await.map_err(|e| {
                        Error::Grpc(format!("channel not ready: {}", transport_error(&e)))
                    })?;
                    let mut stream = client
                        .server_streaming(req, path, codec)
                        .await
                        .map_err(|s| grpc_status_error(&s, Some(&pool)))?
                        .into_inner();
                    let items = drain_response_stream(&mut stream, &pool).await?;
                    Ok(GrpcOutput::Stream(items))
                })
                .await
            }
            (true, false) => {
                let msgs = json_to_dynamic_list(&method.input(), &payload)?;
                let mut req = Request::new(tokio_stream::iter(msgs));
                apply_headers(&mut req, headers)?;
                if let Some(t) = self.request_timeout {
                    req.set_timeout(t);
                }
                with_grpc_timeout(self.request_timeout, async {
                    client.ready().await.map_err(|e| {
                        Error::Grpc(format!("channel not ready: {}", transport_error(&e)))
                    })?;
                    let resp = client
                        .client_streaming(req, path, codec)
                        .await
                        .map_err(|s| grpc_status_error(&s, Some(&pool)))?;
                    Ok(GrpcOutput::Unary(dynamic_to_json(&resp.into_inner())?))
                })
                .await
            }
            (true, true) => {
                let msgs = json_to_dynamic_list(&method.input(), &payload)?;
                let mut req = Request::new(tokio_stream::iter(msgs));
                apply_headers(&mut req, headers)?;
                if let Some(t) = self.request_timeout {
                    req.set_timeout(t);
                }
                with_grpc_timeout(self.request_timeout, async {
                    client.ready().await.map_err(|e| {
                        Error::Grpc(format!("channel not ready: {}", transport_error(&e)))
                    })?;
                    let mut stream = client
                        .streaming(req, path, codec)
                        .await
                        .map_err(|s| grpc_status_error(&s, Some(&pool)))?
                        .into_inner();
                    let items = drain_response_stream(&mut stream, &pool).await?;
                    Ok(GrpcOutput::Stream(items))
                })
                .await
            }
        }
    }

    /// Dynamically invoke any gRPC RPC, streaming server/bidi responses incrementally over a bounded channel instead of buffering the entire response stream in memory.
    pub async fn call_stream(
        &self,
        endpoint: &str,
        descriptor_file: Option<&Path>,
        service_name: &str,
        method_name: &str,
        payload: Value,
        headers: &BTreeMap<String, String>,
    ) -> Result<GrpcCallStream, Error> {
        let pool = self
            .descriptor_pool(endpoint, descriptor_file, headers)
            .await?;
        let method = find_method(&pool, service_name, method_name)?;
        let path_str = format!("/{}/{}", method.parent_service().full_name(), method.name());
        let path = http::uri::PathAndQuery::from_str(&path_str)
            .map_err(|e| Error::Grpc(format!("invalid gRPC path `{path_str}`: {e}")))?;

        let channel = self.channel(endpoint).await?;
        let mut client = Grpc::new(channel);
        client
            .ready()
            .await
            .map_err(|e| Error::Grpc(format!("channel not ready: {}", transport_error(&e))))?;

        let codec = DynamicCodec::new(method.output());

        match (method.is_client_streaming(), method.is_server_streaming()) {
            (false, false) => {
                let msg = json_to_dynamic(&method.input(), &payload)?;
                let mut req = Request::new(msg);
                apply_headers(&mut req, headers)?;
                if let Some(t) = self.request_timeout {
                    req.set_timeout(t);
                }
                let resp = client
                    .unary(req, path, codec)
                    .await
                    .map_err(|s| grpc_status_error(&s, Some(&pool)))?;
                Ok(GrpcCallStream::Unary(dynamic_to_json(&resp.into_inner())?))
            }
            (false, true) => {
                let msg = json_to_dynamic(&method.input(), &payload)?;
                let mut req = Request::new(msg);
                apply_headers(&mut req, headers)?;
                if let Some(t) = self.request_timeout {
                    req.set_timeout(t);
                }
                let stream = client
                    .server_streaming(req, path, codec)
                    .await
                    .map_err(|s| grpc_status_error(&s, Some(&pool)))?
                    .into_inner();
                Ok(GrpcCallStream::Stream(spawn_response_stream(
                    stream,
                    pool,
                    self.request_timeout,
                )))
            }
            (true, false) => {
                let msgs = json_to_dynamic_list(&method.input(), &payload)?;
                let mut req = Request::new(tokio_stream::iter(msgs));
                apply_headers(&mut req, headers)?;
                if let Some(t) = self.request_timeout {
                    req.set_timeout(t);
                }
                let resp = client
                    .client_streaming(req, path, codec)
                    .await
                    .map_err(|s| grpc_status_error(&s, Some(&pool)))?;
                Ok(GrpcCallStream::Unary(dynamic_to_json(&resp.into_inner())?))
            }
            (true, true) => {
                let msgs = json_to_dynamic_list(&method.input(), &payload)?;
                let mut req = Request::new(tokio_stream::iter(msgs));
                apply_headers(&mut req, headers)?;
                if let Some(t) = self.request_timeout {
                    req.set_timeout(t);
                }
                let stream = client
                    .streaming(req, path, codec)
                    .await
                    .map_err(|s| grpc_status_error(&s, Some(&pool)))?
                    .into_inner();
                Ok(GrpcCallStream::Stream(spawn_response_stream(
                    stream,
                    pool,
                    self.request_timeout,
                )))
            }
        }
    }
}

fn spawn_response_stream(
    mut stream: tonic::Streaming<DynamicMessage>,
    pool: Arc<DescriptorPool>,
    timeout: Option<Duration>,
) -> mpsc::Receiver<Result<Value, Error>> {
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
        loop {
            let next_item = match deadline {
                Some(dl) => match tokio::time::timeout_at(dl, stream.next()).await {
                    Ok(item) => item,
                    Err(_) => {
                        let _ = tx
                            .send(Err(Error::GrpcStatus {
                                status: "DEADLINE_EXCEEDED".to_string(),
                                message: format!(
                                    "gRPC stream timed out after {:?}",
                                    timeout.unwrap_or_default()
                                ),
                                details: Vec::new(),
                            }))
                            .await;
                        break;
                    }
                },
                None => stream.next().await,
            };
            let Some(item) = next_item else {
                break;
            };
            let mapped = item
                .map_err(|s| grpc_status_error(&s, Some(&pool)))
                .and_then(|msg| dynamic_to_json(&msg));
            let is_err = mapped.is_err();
            if tx.send(mapped).await.is_err() || is_err {
                break;
            }
        }
    });
    rx
}

async fn with_grpc_timeout<T, F>(timeout: Option<Duration>, fut: F) -> Result<T, Error>
where
    F: std::future::Future<Output = Result<T, Error>>,
{
    match timeout {
        Some(dur) => tokio::time::timeout(dur, fut)
            .await
            .map_err(|_| Error::GrpcStatus {
                status: "DEADLINE_EXCEEDED".to_string(),
                message: format!("gRPC request timed out after {dur:?}"),
                details: Vec::new(),
            })?,
        None => fut.await,
    }
}

async fn drain_response_stream(
    stream: &mut tonic::Streaming<DynamicMessage>,
    pool: &DescriptorPool,
) -> Result<Vec<Value>, Error> {
    let mut items = Vec::new();
    while let Some(item) = stream.next().await {
        let msg = item.map_err(|s| grpc_status_error(&s, Some(pool)))?;
        items.push(dynamic_to_json(&msg)?);
    }
    Ok(items)
}

fn grpc_status_error(s: &Status, pool: Option<&DescriptorPool>) -> Error {
    let status = match s.code() {
        tonic::Code::Ok => "OK",
        tonic::Code::Cancelled => "CANCELLED",
        tonic::Code::Unknown => "UNKNOWN",
        tonic::Code::InvalidArgument => "INVALID_ARGUMENT",
        tonic::Code::DeadlineExceeded => "DEADLINE_EXCEEDED",
        tonic::Code::NotFound => "NOT_FOUND",
        tonic::Code::AlreadyExists => "ALREADY_EXISTS",
        tonic::Code::PermissionDenied => "PERMISSION_DENIED",
        tonic::Code::ResourceExhausted => "RESOURCE_EXHAUSTED",
        tonic::Code::FailedPrecondition => "FAILED_PRECONDITION",
        tonic::Code::Aborted => "ABORTED",
        tonic::Code::OutOfRange => "OUT_OF_RANGE",
        tonic::Code::Unimplemented => "UNIMPLEMENTED",
        tonic::Code::Internal => "INTERNAL",
        tonic::Code::Unavailable => "UNAVAILABLE",
        tonic::Code::DataLoss => "DATA_LOSS",
        tonic::Code::Unauthenticated => "UNAUTHENTICATED",
    };
    let (decoded_msg, details) = decode_grpc_status_details(s.details(), pool);
    let message = if !s.message().is_empty() {
        s.message().to_string()
    } else {
        decoded_msg.unwrap_or_default()
    };
    Error::GrpcStatus {
        status: status.to_string(),
        message,
        details,
    }
}

fn decode_grpc_status_details(
    raw: &[u8],
    pool: Option<&DescriptorPool>,
) -> (Option<String>, Vec<Value>) {
    if raw.is_empty() {
        return (None, Vec::new());
    }
    let Ok(rpc_status) = GoogleRpcStatus::decode(raw) else {
        return (
            None,
            vec![json!({
                "raw_base64": base64::engine::general_purpose::STANDARD.encode(raw)
            })],
        );
    };
    let msg = (!rpc_status.message.is_empty()).then_some(rpc_status.message);
    let details = rpc_status
        .details
        .into_iter()
        .map(|any| decode_any_detail(&any, pool))
        .collect();
    (msg, details)
}

fn decode_any_detail(any: &prost_types::Any, pool: Option<&DescriptorPool>) -> Value {
    let msg_name = any
        .type_url
        .rsplit('/')
        .next()
        .unwrap_or(any.type_url.as_str())
        .trim_start_matches('.');

    if let Some(desc_pool) = pool
        && let Some(desc) = desc_pool.get_message_by_name(msg_name)
        && let Ok(msg) = DynamicMessage::decode(desc, any.value.as_slice())
        && let Ok(Value::Object(mut obj)) = dynamic_to_json(&msg)
    {
        obj.insert("@type".to_string(), Value::String(any.type_url.clone()));
        return Value::Object(obj);
    }

    if let Some(val) = decode_well_known_google_rpc_detail(msg_name, any) {
        return val;
    }

    json!({
        "@type": any.type_url,
        "value_base64": base64::engine::general_purpose::STANDARD.encode(&any.value),
    })
}

fn decode_well_known_google_rpc_detail(msg_name: &str, any: &prost_types::Any) -> Option<Value> {
    let bytes = any.value.as_slice();
    match msg_name {
        "google.rpc.ErrorInfo" => {
            let d = GoogleRpcErrorInfo::decode(bytes).ok()?;
            let metadata: BTreeMap<String, String> = d.metadata.into_iter().collect();
            Some(json!({
                "@type": any.type_url,
                "reason": d.reason,
                "domain": d.domain,
                "metadata": metadata,
            }))
        }
        "google.rpc.RetryInfo" => {
            let d = GoogleRpcRetryInfo::decode(bytes).ok()?;
            let delay = d.retry_delay.map(|dur| {
                if dur.nanos == 0 {
                    format!("{}s", dur.seconds)
                } else {
                    format!("{}.{:09}s", dur.seconds, dur.nanos.unsigned_abs())
                }
            });
            Some(json!({
                "@type": any.type_url,
                "retryDelay": delay,
            }))
        }
        "google.rpc.DebugInfo" => {
            let d = GoogleRpcDebugInfo::decode(bytes).ok()?;
            Some(json!({
                "@type": any.type_url,
                "stackEntries": d.stack_entries,
                "detail": d.detail,
            }))
        }
        "google.rpc.QuotaFailure" => {
            let d = GoogleRpcQuotaFailure::decode(bytes).ok()?;
            let violations: Vec<Value> = d
                .violations
                .into_iter()
                .map(|v| json!({ "subject": v.subject, "description": v.description }))
                .collect();
            Some(json!({
                "@type": any.type_url,
                "violations": violations,
            }))
        }
        "google.rpc.PreconditionFailure" => {
            let d = GoogleRpcPreconditionFailure::decode(bytes).ok()?;
            let violations: Vec<Value> = d
                .violations
                .into_iter()
                .map(|v| {
                    json!({
                        "type": v.r#type,
                        "subject": v.subject,
                        "description": v.description,
                    })
                })
                .collect();
            Some(json!({
                "@type": any.type_url,
                "violations": violations,
            }))
        }
        "google.rpc.BadRequest" => {
            let d = GoogleRpcBadRequest::decode(bytes).ok()?;
            let violations: Vec<Value> = d
                .field_violations
                .into_iter()
                .map(|v| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("field".into(), Value::String(v.field));
                    obj.insert("description".into(), Value::String(v.description));
                    if !v.reason.is_empty() {
                        obj.insert("reason".into(), Value::String(v.reason));
                    }
                    Value::Object(obj)
                })
                .collect();
            Some(json!({
                "@type": any.type_url,
                "fieldViolations": violations,
            }))
        }
        "google.rpc.ResourceInfo" => {
            let d = GoogleRpcResourceInfo::decode(bytes).ok()?;
            Some(json!({
                "@type": any.type_url,
                "resourceType": d.resource_type,
                "resourceName": d.resource_name,
                "owner": d.owner,
                "description": d.description,
            }))
        }
        "google.rpc.Help" => {
            let d = GoogleRpcHelp::decode(bytes).ok()?;
            let links: Vec<Value> = d
                .links
                .into_iter()
                .map(|l| json!({ "description": l.description, "url": l.url }))
                .collect();
            Some(json!({
                "@type": any.type_url,
                "links": links,
            }))
        }
        "google.rpc.LocalizedMessage" => {
            let d = GoogleRpcLocalizedMessage::decode(bytes).ok()?;
            Some(json!({
                "@type": any.type_url,
                "locale": d.locale,
                "message": d.message,
            }))
        }
        _ => None,
    }
}

fn find_method(
    pool: &DescriptorPool,
    service_name: &str,
    method_name: &str,
) -> Result<MethodDescriptor, Error> {
    let clean_svc = service_name.trim_start_matches('.');
    let svc = pool
        .get_service_by_name(clean_svc)
        .ok_or_else(|| Error::Grpc(format!("service `{clean_svc}` not found in descriptor set")))?;
    svc.methods()
        .find(|m| m.name() == method_name)
        .ok_or_else(|| {
            Error::Grpc(format!(
                "method `{method_name}` not found on service `{clean_svc}`"
            ))
        })
}

fn json_to_dynamic(
    desc: &prost_reflect::MessageDescriptor,
    value: &Value,
) -> Result<DynamicMessage, Error> {
    let val = if value.is_null() {
        serde_json::json!({})
    } else {
        value.clone()
    };
    let text = serde_json::to_string(&val)?;
    let mut de = serde_json::Deserializer::from_str(&text);
    DynamicMessage::deserialize(desc.clone(), &mut de)
        .map_err(|e| Error::Proto(format!("request `{}`: {e}", desc.full_name())))
}

fn json_to_dynamic_list(
    desc: &prost_reflect::MessageDescriptor,
    value: &Value,
) -> Result<Vec<DynamicMessage>, Error> {
    match value {
        Value::Array(items) => items.iter().map(|v| json_to_dynamic(desc, v)).collect(),
        other => Ok(vec![json_to_dynamic(desc, other)?]),
    }
}

fn dynamic_to_json(msg: &DynamicMessage) -> Result<Value, Error> {
    let opts = SerializeOptions::new().stringify_64_bit_integers(false);
    msg.serialize_with_options(serde_json::value::Serializer, &opts)
        .map_err(|e| Error::Proto(format!("serialize `{}`: {e}", msg.descriptor().full_name())))
}

fn apply_headers<T>(req: &mut Request<T>, headers: &BTreeMap<String, String>) -> Result<(), Error> {
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if lower.ends_with("-bin") {
            let key = BinaryMetadataKey::from_bytes(lower.as_bytes()).map_err(|e| {
                Error::Invalid(format!("invalid gRPC binary metadata key `{k}`: {e}"))
            })?;
            let decoded = BASE64_INDIFFERENT
                .decode(v.trim().as_bytes())
                .map_err(|e| {
                    Error::Invalid(format!(
                        "invalid base64 value for binary gRPC metadata `{k}`: {e}"
                    ))
                })?;
            let val = BinaryMetadataValue::from_bytes(&decoded);
            req.metadata_mut().insert_bin(key, val);
        } else {
            let key = MetadataKey::<Ascii>::from_bytes(lower.as_bytes())
                .map_err(|e| Error::Invalid(format!("invalid gRPC metadata key `{k}`: {e}")))?;
            let val = MetadataValue::try_from(v.as_str()).map_err(|e| {
                Error::Invalid(format!("invalid gRPC metadata value for `{k}`: {e}"))
            })?;
            req.metadata_mut().insert(key, val);
        }
    }
    Ok(())
}

/// Deterministic 128-bit FNV-1a fingerprint of canonicalized headers so reflection cache entries are auth/tenant-scoped without retaining plaintext credentials in map keys.
fn headers_fingerprint(headers: &BTreeMap<String, String>) -> u128 {
    let mut normalized: BTreeMap<String, &str> = BTreeMap::new();
    for (k, v) in headers {
        normalized.insert(k.to_ascii_lowercase(), v.as_str());
    }
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u128::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    for (k, v) in normalized {
        feed(k.as_bytes());
        feed(&[0xff]);
        feed(v.as_bytes());
        feed(&[0x00]);
    }
    hash
}

async fn reflect_with_path(
    channel: Channel,
    path_str: &str,
    headers: &BTreeMap<String, String>,
    request_timeout: Option<Duration>,
) -> Result<FileDescriptorSet, Error> {
    let path =
        http::uri::PathAndQuery::from_str(path_str).map_err(|e| Error::Grpc(e.to_string()))?;

    let mut client = Grpc::new(channel);
    client.ready().await.map_err(|e| {
        Error::Grpc(format!(
            "reflection channel not ready: {}",
            transport_error(&e)
        ))
    })?;

    // Open a single bidirectional ServerReflectionInfo stream and send `list_services`
    // immediately so the server receives the initial request before flushing response headers.
    let (tx, rx) = mpsc::channel::<Vec<u8>>(16);
    let list_req = ServerReflectionRequest {
        host: String::new(),
        message_request: Some(server_reflection_request::MessageRequest::ListServices(
            String::new(),
        )),
    };
    tx.send(list_req.encode_to_vec())
        .await
        .map_err(|_| Error::Grpc("reflection outbound channel closed".into()))?;

    let mut grpc_req = Request::new(ReceiverStream::new(rx));
    apply_headers(&mut grpc_req, headers)?;
    if let Some(t) = request_timeout {
        grpc_req.set_timeout(t);
    }

    let mut stream = client
        .streaming(grpc_req, path, RawBytesCodec)
        .await
        .map_err(|s| {
            Error::Grpc(format!(
                "reflection call failed ({}): {}",
                s.code(),
                s.message()
            ))
        })?
        .into_inner();

    let services = {
        let resp = recv_reflection_response(&mut stream, request_timeout).await?;
        let list = resp
            .list_services_response
            .ok_or_else(|| Error::Grpc("reflection returned no service list".into()))?;
        list.service.into_iter().map(|s| s.name).collect::<Vec<_>>()
    };

    let mut files: BTreeMap<String, FileDescriptorProto> = BTreeMap::new();
    let mut pending_deps: Vec<String> = Vec::new();
    let mut fetched_files: BTreeSet<String> = BTreeSet::new();

    for svc in services {
        if svc.starts_with("grpc.reflection.") {
            continue;
        }
        let req = ServerReflectionRequest {
            host: String::new(),
            message_request: Some(
                server_reflection_request::MessageRequest::FileContainingSymbol(svc),
            ),
        };
        tx.send(req.encode_to_vec())
            .await
            .map_err(|_| Error::Grpc("reflection outbound channel closed".into()))?;
        let resp = recv_reflection_response(&mut stream, request_timeout).await?;
        if let Some(fdr) = resp.file_descriptor_response {
            for raw in fdr.file_descriptor_proto {
                let fdp = FileDescriptorProto::decode(raw.as_slice())
                    .map_err(|e| Error::Proto(e.to_string()))?;
                let name = fdp.name.clone().unwrap_or_default();
                for dep in &fdp.dependency {
                    if !fetched_files.contains(dep) {
                        pending_deps.push(dep.clone());
                    }
                }
                fetched_files.insert(name.clone());
                files.insert(name, fdp);
            }
        }
    }

    while let Some(dep) = pending_deps.pop() {
        if files.contains_key(&dep) {
            continue;
        }
        let req = ServerReflectionRequest {
            host: String::new(),
            message_request: Some(server_reflection_request::MessageRequest::FileByFilename(
                dep.clone(),
            )),
        };
        if tx.send(req.encode_to_vec()).await.is_err() {
            break;
        }
        if let Ok(resp) = recv_reflection_response(&mut stream, request_timeout).await
            && let Some(fdr) = resp.file_descriptor_response
        {
            for raw in fdr.file_descriptor_proto {
                let fdp = FileDescriptorProto::decode(raw.as_slice())
                    .map_err(|e| Error::Proto(e.to_string()))?;
                let name = fdp.name.clone().unwrap_or_default();
                for d in &fdp.dependency {
                    if !files.contains_key(d) {
                        pending_deps.push(d.clone());
                    }
                }
                files.insert(name, fdp);
            }
        }
    }

    drop(tx);
    Ok(FileDescriptorSet {
        file: files.into_values().collect(),
    })
}

async fn recv_reflection_response(
    stream: &mut tonic::Streaming<Vec<u8>>,
    timeout: Option<Duration>,
) -> Result<ServerReflectionResponse, Error> {
    let next = match timeout {
        Some(dur) => tokio::time::timeout(dur, stream.next())
            .await
            .map_err(|_| Error::Grpc(format!("reflection timed out after {dur:?}")))?,
        None => stream.next().await,
    };
    let Some(first) = next else {
        return Err(Error::Grpc("reflection stream ended unexpectedly".into()));
    };
    let bytes = first.map_err(|s| Error::Grpc(format!("reflection error: {}", s.message())))?;
    let resp = ServerReflectionResponse::decode(bytes.as_slice())
        .map_err(|e| Error::Proto(format!("invalid reflection response: {e}")))?;
    if let Some(err) = resp.error_response {
        return Err(Error::Grpc(format!(
            "reflection error {}: {}",
            err.error_code, err.error_message
        )));
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_invalid_endpoint_hides_credentials() {
        let pool = GrpcPool::new(ProtoCache::new());
        let message = pool
            .channel("http://login:s3cret@bad host/api?key=s3cret")
            .await
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("invalid endpoint `http://***@bad host/api?key=***`"),
            "{message}"
        );
        assert!(!message.contains("s3cret"), "{message}");
    }

    #[test]
    fn reflection_list_services_encodes_oneof_tag_even_for_empty_string() {
        let req = ServerReflectionRequest {
            host: String::new(),
            message_request: Some(server_reflection_request::MessageRequest::ListServices(
                String::new(),
            )),
        };
        let wire = req.encode_to_vec();
        // Field 7, wire type 2 (length-delimited) => (7 << 3) | 2 = 0x3a, length 0 => 0x00.
        assert_eq!(wire, vec![0x3a, 0x00]);
        let decoded = ServerReflectionRequest::decode(wire.as_slice()).unwrap();
        assert_eq!(
            decoded.message_request,
            Some(server_reflection_request::MessageRequest::ListServices(
                String::new()
            ))
        );

        let empty = ServerReflectionRequest::decode(&[][..]).unwrap();
        assert_eq!(empty.message_request, None);
    }
}
