//! In-process Nushell plugin integration tests for `nu_plugin_nus`'s persistent protocol clients: verifies command registration from `Nusage::to_kdl()`, persistent stdio JSON-RPC session reuse across calls inside one plugin process, and dynamic Protobuf encode/decode round-trip.

use nu_plugin_nus::NusagePlugin;
use nusage_client::ClientPool;
use nusage_client::pitchfork::{PitchforkSupervisor, SupervisorMode};
use nusage_plugin::nu_protocol::SyntaxShape;
use nusage_plugin::test::{harness, value};
use prost::Message;
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    field_descriptor_proto::{Label, Type},
};

#[test]
fn registers_all_protocol_client_plugin_commands() {
    let plugin = NusagePlugin::new().unwrap();
    let test = harness("nus", plugin).unwrap();
    let state = test.engine_state();
    for cmd in [
        "nus validate",
        "nus rpc call",
        "nus rpc stream",
        "nus rpc notify",
        "nus rpc events",
        "nus rpc wait-event",
        "nus rpc sessions",
        "nus rpc close",
        "nus ws send",
        "nus ws recv",
        "nus ws sessions",
        "nus ws close",
        "nus mcp call",
        "nus mcp spec",
        "nus mcp exec",
        "nus mcp resources",
        "nus mcp read-resource",
        "nus mcp prompts",
        "nus mcp prompt",
        "nus mcp complete",
        "nus mcp sessions",
        "nus mcp close",
        "nus proto encode",
        "nus proto decode",
        "nus grpc call",
        "nus grpc services",
    ] {
        assert!(
            state.find_decl(cmd.as_bytes(), &[]).is_some(),
            "missing plugin command `{cmd}`"
        );
    }
}

#[test]
fn persistent_rpc_stdio_session_lives_across_plugin_calls() {
    let pool =
        ClientPool::with_supervisor(PitchforkSupervisor::from_env(), SupervisorMode::InProcess)
            .unwrap();
    let mut test = harness("nus", NusagePlugin::with_pool(pool).unwrap()).unwrap();
    let awk_prog = r#"BEGIN { c = 0 } /"method"/ { c++; id = 0; if (match($0, /"id":[0-9]+/)) { s = substr($0, RSTART + 5, RLENGTH - 5); id = s + 0 } print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"count\":" c "}}"; fflush() }"#;
    let args_json = serde_json::to_string(&vec![awk_prog]).unwrap();
    let call_expr = format!(
        "{{}} | nus rpc call --transport stdio --target awk --args-json r#'{args_json}'# --method ping",
    );

    let r1 = value(&mut test, &call_expr).unwrap();
    let r2 = value(&mut test, &call_expr).unwrap();
    assert_eq!(r1.get_data_by_key("count").unwrap().as_int().unwrap(), 1);
    assert_eq!(r2.get_data_by_key("count").unwrap().as_int().unwrap(), 2);

    let sessions = value(&mut test, "nus rpc sessions").unwrap();
    assert_eq!(sessions.into_list().unwrap().len(), 1);
    let closed = value(&mut test, "nus rpc close").unwrap();
    assert_eq!(closed.as_int().unwrap(), 1);
}

#[test]
fn plugin_rpc_stream_and_events_capture_server_notifications() {
    let pool =
        ClientPool::with_supervisor(PitchforkSupervisor::from_env(), SupervisorMode::InProcess)
            .unwrap();
    let mut test = harness("nus", NusagePlugin::with_pool(pool).unwrap()).unwrap();
    let awk_prog = r#"BEGIN { c = 0 } /"method"/ { c++; id = 0; if (match($0, /"id":[0-9]+/)) { s = substr($0, RSTART + 5, RLENGTH - 5); id = s + 0 } print "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"step\":" c "}}"; print "{\"jsonrpc\":\"2.0\",\"id\":" id ",\"result\":{\"done\":true}}"; fflush() }"#;
    let args_json = serde_json::to_string(&vec![awk_prog]).unwrap();
    let stream_expr = format!(
        "{{}} | nus rpc stream --transport stdio --target awk --args-json r#'{args_json}'# --method session/prompt",
    );

    let streamed = value(&mut test, &stream_expr).unwrap();
    assert!(
        streamed
            .get_data_by_key("result")
            .unwrap()
            .get_data_by_key("done")
            .unwrap()
            .as_bool()
            .unwrap()
    );
    let evs = streamed
        .get_data_by_key("events")
        .unwrap()
        .into_list()
        .unwrap();
    assert_eq!(evs.len(), 1);
    assert_eq!(
        evs[0]
            .get_data_by_key("method")
            .unwrap()
            .coerce_string()
            .unwrap(),
        "session/update"
    );

    let events_expr = format!(
        "nus rpc events --transport stdio --target awk --args-json r#'{args_json}'# --method session/",
    );
    let buffered = value(&mut test, &events_expr).unwrap().into_list().unwrap();
    assert_eq!(buffered.len(), 1);
    // The flags that take a number take it as one, from a literal and from a variable.
    for (numbers, found) in [("--after 0 --limit 1", 1), ("--after 1000", 0)] {
        let numbered = value(&mut test, &format!("{events_expr} {numbers}")).unwrap();
        assert_eq!(numbered.into_list().unwrap().len(), found, "{numbers}");
    }
    let wait_expr = format!("{}*", events_expr.replace("rpc events", "rpc wait-event"));
    let waited = format!("let limit = 5000; {wait_expr} --after 0 --timeout-ms $limit");
    let event = value(&mut test, &waited).unwrap();
    let method = event.get_data_by_key("method").unwrap();
    assert_eq!(method.coerce_string().unwrap(), "session/update");
    let _ = value(&mut test, "nus rpc close").unwrap();
}

#[test]
fn flags_that_take_a_number_are_declared_as_integers() {
    let test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    let state = test.engine_state();
    for (command, flags) in [
        ("nus rpc events", ["after", "limit"]),
        ("nus rpc wait-event", ["after", "timeout-ms"]),
        ("nus ws recv", ["count", "timeout-ms"]),
    ] {
        let id = state.find_decl(command.as_bytes(), &[]).unwrap();
        let signature = state.get_decl(id).signature();
        for flag in flags {
            let declared = signature.get_long_flag(flag).unwrap();
            assert_eq!(declared.arg, Some(SyntaxShape::Int), "{command} --{flag}");
        }
    }
}

#[test]
fn proto_encode_and_decode_round_trip_through_plugin() {
    let dir = std::env::temp_dir().join(format!("nu-plugin-proto-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let desc_file = dir.join("hello.binpb");
    let fds = FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("hello.proto".into()),
            package: Some("demo".into()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Hello".into()),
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
            }],
            ..Default::default()
        }],
    };
    std::fs::write(&desc_file, fds.encode_to_vec()).unwrap();

    let mut test = harness("nus", NusagePlugin::new().unwrap()).unwrap();
    let path_lit = format!("{:?}", desc_file.to_string_lossy());
    let out = value(
        &mut test,
        &format!(
            r#"{{name: "nusage", count: 42}} | nus proto encode --descriptor {path_lit} --message demo.Hello | nus proto decode --descriptor {path_lit} --message demo.Hello"#
        ),
    )
    .unwrap();
    assert_eq!(
        out.get_data_by_key("name")
            .unwrap()
            .coerce_string()
            .unwrap(),
        "nusage"
    );
    assert_eq!(out.get_data_by_key("count").unwrap().as_int().unwrap(), 42);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn a_raw_mcp_resource_is_the_json_that_the_server_sent() {
    let pool =
        ClientPool::with_supervisor(PitchforkSupervisor::from_env(), SupervisorMode::InProcess)
            .unwrap();
    let mut test = harness("nus", NusagePlugin::with_pool(pool).unwrap()).unwrap();
    let result = r#"{"contents":[{"uri":"book://a","text":"{\"title\":\"Ērgļi\\n\"}"}]}"#;
    let script = r##"while read -r line; do
        id=${line#*"\"id\":"}
        id=${id%%[,\}]*}
        case "$line" in
        *\"initialize\"*) result="{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{\"resources\":{}},\"serverInfo\":{\"name\":\"shelf\",\"version\":\"1\"}}" ;;
        *\"resources/read\"*) result=$0 ;;
        *) continue ;;
        esac
        printf "%s\n" "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":$result}"
    done"##;
    let args_json = serde_json::to_string(&["-c", script, result]).unwrap();
    let read = format!(
        "nus mcp read-resource --transport stdio --target sh --args-json r####QUOTE{args_json}QUOTE#### --uri book://a",
    )
    .replace("QUOTE", "\u{27}");
    let raw = value(&mut test, &format!("{read} --raw")).unwrap();
    assert_eq!(raw.as_str().unwrap(), result);
    let decoded = value(&mut test, &format!("({read}).contents.0.text")).unwrap();
    assert_eq!(decoded.as_str().unwrap(), "{\"title\":\"Ērgļi\\n\"}");
    let _ = value(&mut test, "nus mcp close").unwrap();
}
