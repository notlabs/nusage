//! Dynamic Protobuf codec built on `prost-reflect`: loads `FileDescriptorSet` binaries (`.binpb` / `.pb`) with in-memory caching and converts seamlessly between JSON/Nu values and Protobuf wire bytes without per-message Rust codegen.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use prost::Message;
use prost_reflect::{DescriptorPool, DynamicMessage, MessageDescriptor, SerializeOptions};
use serde_json::Value;

use crate::Error;

/// Cached `DescriptorPool` registry keyed by canonical file path.
#[derive(Clone, Default)]
pub struct ProtoCache {
    pools: Arc<Mutex<HashMap<PathBuf, Arc<DescriptorPool>>>>,
}

impl ProtoCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Load (or retrieve from cache) a `DescriptorPool` from a compiled `FileDescriptorSet` file.
    pub fn load(&self, path: &Path) -> Result<Arc<DescriptorPool>, Error> {
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(pool) = self
            .pools
            .lock()
            .map_err(|_| Error::Proto("descriptor cache lock poisoned".into()))?
            .get(&key)
        {
            return Ok(pool.clone());
        }
        let bytes = std::fs::read(&key)
            .map_err(|e| Error::Proto(format!("cannot read descriptor {}: {e}", key.display())))?;
        let pool = DescriptorPool::decode(bytes.as_slice()).map_err(|e| {
            Error::Proto(format!("invalid FileDescriptorSet {}: {e}", key.display()))
        })?;
        let arc = Arc::new(pool);
        self.pools
            .lock()
            .map_err(|_| Error::Proto("descriptor cache lock poisoned".into()))?
            .insert(key, arc.clone());
        Ok(arc)
    }

    /// Encode a JSON value into Protobuf wire bytes for `message_name`.
    pub fn encode_json(
        &self,
        descriptor_path: &Path,
        message_name: &str,
        value: &Value,
    ) -> Result<Vec<u8>, Error> {
        let pool = self.load(descriptor_path)?;
        let desc = resolve_message(&pool, message_name)?;
        encode_dynamic(&desc, value)
    }

    /// Decode Protobuf wire bytes for `message_name` into Proto3 JSON.
    pub fn decode_bytes(
        &self,
        descriptor_path: &Path,
        message_name: &str,
        bytes: &[u8],
    ) -> Result<Value, Error> {
        let pool = self.load(descriptor_path)?;
        let desc = resolve_message(&pool, message_name)?;
        decode_dynamic(&desc, bytes)
    }
}

/// Find a message descriptor by full name (with or without leading `.`).
pub fn resolve_message(pool: &DescriptorPool, name: &str) -> Result<MessageDescriptor, Error> {
    let clean = name.trim_start_matches('.');
    pool.get_message_by_name(clean)
        .ok_or_else(|| Error::Proto(format!("message `{clean}` not found in descriptor set")))
}

/// Encode a JSON value into Protobuf binary using `MessageDescriptor`.
pub fn encode_dynamic(desc: &MessageDescriptor, value: &Value) -> Result<Vec<u8>, Error> {
    let json_text = serde_json::to_string(value)?;
    let mut de = serde_json::Deserializer::from_str(&json_text);
    let msg = DynamicMessage::deserialize(desc.clone(), &mut de)
        .map_err(|e| Error::Proto(format!("encode `{}`: {e}", desc.full_name())))?;
    Ok(msg.encode_to_vec())
}

/// Decode Protobuf binary into Proto3 JSON using `MessageDescriptor`.
pub fn decode_dynamic(desc: &MessageDescriptor, bytes: &[u8]) -> Result<Value, Error> {
    let msg = DynamicMessage::decode(desc.clone(), bytes)
        .map_err(|e| Error::Proto(format!("decode `{}`: {e}", desc.full_name())))?;
    let opts = SerializeOptions::new().stringify_64_bit_integers(false);
    let serializer = serde_json::value::Serializer;
    msg.serialize_with_options(serializer, &opts)
        .map_err(|e| Error::Proto(format!("serialize `{}`: {e}", desc.full_name())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost_types::{
        DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
        field_descriptor_proto::{Label, Type},
    };

    pub(crate) fn sample_descriptor_bytes() -> Vec<u8> {
        let req = DescriptorProto {
            name: Some("HelloRequest".into()),
            field: vec![
                FieldDescriptorProto {
                    name: Some("name".into()),
                    number: Some(1),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::String as i32),
                    json_name: Some("name".into()),
                    ..Default::default()
                },
                FieldDescriptorProto {
                    name: Some("count".into()),
                    number: Some(2),
                    label: Some(Label::Optional as i32),
                    r#type: Some(Type::Int32 as i32),
                    json_name: Some("count".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let file = FileDescriptorProto {
            name: Some("hello.proto".into()),
            package: Some("demo".into()),
            syntax: Some("proto3".into()),
            message_type: vec![req],
            ..Default::default()
        };
        let fds = FileDescriptorSet { file: vec![file] };
        fds.encode_to_vec()
    }

    #[test]
    fn round_trips_json_to_protobuf_and_back() {
        let pool = DescriptorPool::decode(sample_descriptor_bytes().as_slice()).unwrap();
        let desc = resolve_message(&pool, "demo.HelloRequest").unwrap();
        let input = serde_json::json!({ "name": "world", "count": 42 });
        let bytes = encode_dynamic(&desc, &input).unwrap();
        assert!(!bytes.is_empty());
        let decoded = decode_dynamic(&desc, &bytes).unwrap();
        assert_eq!(decoded, input);
    }
}
