//! Dynamic gRPC client built on `tonic` + `prost-reflect`: pooled HTTP/2 channels, dynamic `DynamicMessage` codec (unary, server-streaming, client-streaming, bidi), and live gRPC Server Reflection (`v1` with `v1alpha` fallback).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use bytes::{Buf, BufMut};
use futures_util::StreamExt;
use prost::Message;
use prost_reflect::{
    DescriptorPool, DynamicMessage, MethodDescriptor, ReflectMessage, SerializeOptions,
};
use prost_types::{FileDescriptorProto, FileDescriptorSet};
use serde_json::Value;
use tokio::sync::Mutex;
use tonic::client::Grpc;
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::metadata::{MetadataKey, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use tonic::{Request, Status};

use crate::Error;
use crate::proto::ProtoCache;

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
    #[prost(string, tag = "3")]
    file_by_filename: String,
    #[prost(string, tag = "4")]
    file_containing_symbol: String,
    #[prost(string, tag = "7")]
    list_services: String,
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

/// Result of a dynamic gRPC invocation.
#[derive(Debug, Clone)]
pub enum GrpcOutput {
    Unary(Value),
    Stream(Vec<Value>),
}

/// Pooled dynamic gRPC client.
#[derive(Clone)]
pub struct GrpcPool {
    channels: Arc<Mutex<HashMap<String, Channel>>>,
    reflected: Arc<Mutex<HashMap<String, Arc<DescriptorPool>>>>,
    proto: ProtoCache,
}

impl GrpcPool {
    pub fn new(proto: ProtoCache) -> Self {
        Self {
            channels: Arc::new(Mutex::new(HashMap::new())),
            reflected: Arc::new(Mutex::new(HashMap::new())),
            proto,
        }
    }

    async fn channel(&self, endpoint: &str) -> Result<Channel, Error> {
        let mut map = self.channels.lock().await;
        if let Some(ch) = map.get(endpoint) {
            return Ok(ch.clone());
        }
        let ep = Endpoint::from_shared(endpoint.to_string())
            .map_err(|e| Error::Grpc(format!("invalid endpoint `{endpoint}`: {e}")))?;
        let ch = ep
            .connect()
            .await
            .map_err(|e| Error::Grpc(format!("connect `{endpoint}`: {e}")))?;
        map.insert(endpoint.to_string(), ch.clone());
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
        )
        .await
        {
            Ok(fds) => Ok(fds),
            Err(_) => {
                reflect_with_path(
                    ch,
                    "/grpc.reflection.v1alpha.ServerReflection/ServerReflectionInfo",
                    headers,
                )
                .await
            }
        }
    }

    /// Resolve a `DescriptorPool` from a local file or live gRPC Server Reflection (cached).
    pub async fn descriptor_pool(
        &self,
        endpoint: &str,
        descriptor_file: Option<&Path>,
        headers: &BTreeMap<String, String>,
    ) -> Result<Arc<DescriptorPool>, Error> {
        if let Some(file) = descriptor_file {
            return self.proto.load(file);
        }
        {
            let map = self.reflected.lock().await;
            if let Some(pool) = map.get(endpoint) {
                return Ok(pool.clone());
            }
        }
        let fds = self.reflect_descriptor_set(endpoint, headers).await?;
        let pool = DescriptorPool::from_file_descriptor_set(fds)
            .map_err(|e| Error::Grpc(format!("reflected descriptors invalid: {e}")))?;
        let arc = Arc::new(pool);
        self.reflected
            .lock()
            .await
            .insert(endpoint.to_string(), arc.clone());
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
        client
            .ready()
            .await
            .map_err(|e| Error::Grpc(format!("channel not ready: {e}")))?;

        let codec = DynamicCodec::new(method.output());

        match (method.is_client_streaming(), method.is_server_streaming()) {
            (false, false) => {
                let msg = json_to_dynamic(&method.input(), &payload)?;
                let mut req = Request::new(msg);
                apply_headers(&mut req, headers)?;
                let resp = client
                    .unary(req, path, codec)
                    .await
                    .map_err(|s| grpc_status_error(&s))?;
                Ok(GrpcOutput::Unary(dynamic_to_json(&resp.into_inner())?))
            }
            (false, true) => {
                let msg = json_to_dynamic(&method.input(), &payload)?;
                let mut req = Request::new(msg);
                apply_headers(&mut req, headers)?;
                let mut stream = client
                    .server_streaming(req, path, codec)
                    .await
                    .map_err(|s| grpc_status_error(&s))?
                    .into_inner();
                let mut items = Vec::new();
                while let Some(item) = stream.next().await {
                    let msg = item.map_err(|s| grpc_status_error(&s))?;
                    items.push(dynamic_to_json(&msg)?);
                }
                Ok(GrpcOutput::Stream(items))
            }
            (true, false) => {
                let msgs = json_to_dynamic_list(&method.input(), &payload)?;
                let mut req = Request::new(tokio_stream::iter(msgs));
                apply_headers(&mut req, headers)?;
                let resp = client
                    .client_streaming(req, path, codec)
                    .await
                    .map_err(|s| grpc_status_error(&s))?;
                Ok(GrpcOutput::Unary(dynamic_to_json(&resp.into_inner())?))
            }
            (true, true) => {
                let msgs = json_to_dynamic_list(&method.input(), &payload)?;
                let mut req = Request::new(tokio_stream::iter(msgs));
                apply_headers(&mut req, headers)?;
                let mut stream = client
                    .streaming(req, path, codec)
                    .await
                    .map_err(|s| grpc_status_error(&s))?
                    .into_inner();
                let mut items = Vec::new();
                while let Some(item) = stream.next().await {
                    let msg = item.map_err(|s| grpc_status_error(&s))?;
                    items.push(dynamic_to_json(&msg)?);
                }
                Ok(GrpcOutput::Stream(items))
            }
        }
    }
}

fn grpc_status_error(s: &Status) -> Error {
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
    Error::GrpcStatus {
        status: status.to_string(),
        message: s.message().to_string(),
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
        let key = MetadataKey::from_bytes(k.to_ascii_lowercase().as_bytes())
            .map_err(|e| Error::Invalid(format!("invalid gRPC metadata key `{k}`: {e}")))?;
        let val = MetadataValue::try_from(v.as_str())
            .map_err(|e| Error::Invalid(format!("invalid gRPC metadata value for `{k}`: {e}")))?;
        req.metadata_mut().insert(key, val);
    }
    Ok(())
}

async fn reflect_with_path(
    channel: Channel,
    path_str: &str,
    headers: &BTreeMap<String, String>,
) -> Result<FileDescriptorSet, Error> {
    let path =
        http::uri::PathAndQuery::from_str(path_str).map_err(|e| Error::Grpc(e.to_string()))?;

    let list_req = ServerReflectionRequest {
        list_services: String::new(),
        ..Default::default()
    };
    let services = {
        let resp = reflection_roundtrip(channel.clone(), path.clone(), headers, list_req).await?;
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
            file_containing_symbol: svc,
            ..Default::default()
        };
        let resp = reflection_roundtrip(channel.clone(), path.clone(), headers, req).await?;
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
            file_by_filename: dep.clone(),
            ..Default::default()
        };
        if let Ok(resp) = reflection_roundtrip(channel.clone(), path.clone(), headers, req).await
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

    Ok(FileDescriptorSet {
        file: files.into_values().collect(),
    })
}

async fn reflection_roundtrip(
    channel: Channel,
    path: http::uri::PathAndQuery,
    headers: &BTreeMap<String, String>,
    req: ServerReflectionRequest,
) -> Result<ServerReflectionResponse, Error> {
    let mut client = Grpc::new(channel);
    client
        .ready()
        .await
        .map_err(|e| Error::Grpc(format!("reflection channel not ready: {e}")))?;
    let mut grpc_req = Request::new(tokio_stream::iter(vec![req.encode_to_vec()]));
    apply_headers(&mut grpc_req, headers)?;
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
    let Some(first) = stream.next().await else {
        return Err(Error::Grpc("reflection returned empty stream".into()));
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
