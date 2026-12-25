//! End-to-end tests for unified `nus extract {openapi, graphql, openrpc, mcp, proto}` and `nus plugin register` CLI subcommands.

use std::path::{Path, PathBuf};
use std::process::Command;

use prost::Message;
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    MethodDescriptorProto, ServiceDescriptorProto,
    field_descriptor_proto::{Label, Type},
};
use serde_json::json;

fn nus() -> &'static str {
    env!("CARGO_BIN_EXE_nus")
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nusage-extract-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn petstore_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../openapi-usage/tests/petstore.json")
}

/// A variable that a client reads its authentication from, and whether it is a secret.
type Credential = (&'static str, bool);
const TOKEN: Credential = ("TOKEN", true);
const USER: Credential = ("USER", false);
const PASSWORD: Credential = ("PASSWORD", true);

/// The bundle in `out` requires exactly the `expected` variables, and a module can be generated from it.
fn requires_and_generates(out: &Path, name: &str, sidecar: &str, expected: &[Credential]) {
    let overlay = out.join(format!("{name}.overlay.kdl"));
    let text = std::fs::read_to_string(&overlay).unwrap();
    let required: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("nusage-require"))
        .collect();
    assert_eq!(required.len(), expected.len(), "{expected:?}: {text}");
    let prefix = name.to_uppercase();
    for (line, (variable, secret)) in required.iter().zip(expected) {
        let env = format!("env=\"{prefix}_{variable}\"");
        assert!(line.contains(&env), "{expected:?}: {text}");
        assert_eq!(line.contains("secret=#true"), *secret, "{text}");
    }
    nusage::generate_with(
        &out.join(format!("{name}.usage.kdl")),
        None,
        &[overlay],
        Some(&out.join(format!("{name}.{sidecar}.kdl"))),
    )
    .unwrap_or_else(|error| panic!("{expected:?}: {error}"));
}

/// Extract with each kind of `--auth`, and generate a module from what that writes.
fn generates_with_auth(dir: &Path, extract: &[&str], name: &str, sidecar: &str) {
    for (auth, expected) in [
        (vec!["bearer"], vec![TOKEN]),
        (vec!["header:X-Key"], vec![TOKEN]),
        (vec!["basic"], vec![USER, PASSWORD]),
        (vec!["bearer", "basic"], vec![TOKEN, USER, PASSWORD]),
    ] {
        let out = dir.join(auth.join("-").replace(':', "-"));
        let output = Command::new(nus())
            .args(["extract"])
            .args(extract)
            .args(["--name", name, "-o", out.to_str().unwrap()])
            .args(auth.iter().flat_map(|auth| ["--auth", auth]))
            .output()
            .unwrap();
        assert!(output.status.success(), "{auth:?}: {output:?}");
        requires_and_generates(&out, name, sidecar, &expected);
    }
}

#[test]
fn openapi_warns_about_unsupported_parameter_serialization() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("params.json");
    let doc = json!({"openapi":"3.1.0", "info":{"title":"Demo"}, "paths":{"/items":{"get":{"parameters":[
        {"in":"query","name":"ids","explode":false,"schema":{"type":"array","items":{"type":"integer"}}},
        {"in":"query","name":"filter","style":"deepObject"},
        {"in":"header","name":"details","content":{"application/json":{}}},
        {"in":"query","name":"ordinary","style":"form","explode":true}
    ]}}}});
    std::fs::write(&source, doc.to_string()).unwrap();
    let out = Command::new(nus())
        .args(["extract", "openapi"])
        .arg(&source)
        .output()
        .unwrap();
    let warnings = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{warnings}");
    for name in ["ids", "filter", "details"] {
        assert!(
            warnings.contains(&format!("parameter `{name}`")),
            "{warnings}"
        );
    }
    assert!(!warnings.contains("ordinary"));
}

#[test]
fn openapi_194_warnings_name_fields_and_auth_uses_the_service_variables() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("library.json");
    let mut doc = json!({
        "openapi": "3.1.0", "info": {"title": "Library", "version": 1},
        "servers": [{"url":"http://h:{port}", "variables":{"port":{"default":8080}}}],
        "paths": {"/items": {"get": {"summary": {"value":"s3cret"}, "responses":null},
            "post": {"summary": 42, "description": null}}}
    });
    std::fs::write(&source, doc.to_string()).unwrap();
    let extract = || {
        Command::new(nus())
            .args(["extract", "openapi"])
            .arg(&source)
            .env("LIBRARY_TOKEN", "s3cret")
            .output()
            .unwrap()
    };
    let out = extract();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    for field in ["warning", "version", "default", "summary", "2 occurrences"] {
        assert!(stderr.contains(field), "{stderr}");
    }
    assert_eq!(stderr.matches("summary").count(), 1);
    assert!(!stderr.contains("responses") && !stderr.contains("description"));
    assert!(!stderr.contains("s3cret"));
    generates_with_auth(
        dir.path(),
        &["openapi", source.to_str().unwrap()],
        "library",
        "http",
    );

    doc["components"] = json!({"securitySchemes": {
        "bearer": {"type":"http","scheme":"bearer"},
        "key": {"type":"apiKey","in":"query","name":"key"}
    }});
    doc["security"] = json!([{"key":[], "unsupported":[]}, {"bearer":[]}, {"key":[]}, {}]);
    std::fs::write(&source, doc.to_string()).unwrap();
    let out = extract();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && stderr.contains("unsupported") && stderr.contains("alternatives"),
        "{stderr}"
    );
    assert!(!stderr.contains("s3cret"));
    let out = openapi_usage::transform(&doc, &Default::default()).unwrap();
    assert!(out.http.contains(r#"auth "bearer""#) && !out.http.contains(r#"auth "query""#));
    assert!(!out.overlay.unwrap().contains("nusage-require"));

    doc["info"] = json!({"title":123, "description": null});
    doc["components"] = json!({"securitySchemes":null});
    doc["security"] = json!(null);
    doc["servers"] = json!([{"url":"https://example.org","variables":null},
        {"url":"https://{region}.example.org","variables":{"region":{}}}]);
    doc["paths"] = json!({"/gone":null, "/items":{"get":null,"post":{"description":null}}});
    std::fs::write(&source, doc.to_string()).unwrap();
    let out = extract();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && stderr.contains("title"), "{stderr}");
    assert_eq!(stderr.matches("warning").count(), 1, "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).matches("cmd ").count(),
        1
    );
}

#[test]
fn nus_extract_openapi_writes_bundle_and_generates_module() {
    let dir = temp_dir("openapi");
    let out_dir = dir.join("out");

    let output = Command::new(nus())
        .args([
            "extract",
            "openapi",
            petstore_path().to_str().unwrap(),
            "--typed-errors",
            "--out",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let spec = out_dir.join("swagger-petstore.usage.kdl");
    let http = out_dir.join("swagger-petstore.http.kdl");
    let overlay = out_dir.join("swagger-petstore.overlay.kdl");
    let errors = out_dir.join("swagger-petstore.errors.overlay.kdl");
    assert!(spec.is_file(), "missing {}", spec.display());
    assert!(http.is_file(), "missing {}", http.display());
    assert!(overlay.is_file(), "missing {}", overlay.display());
    assert!(errors.is_file(), "missing {}", errors.display());
    assert!(out_dir.join("schemas/list-pets.schema.json").is_file());

    // Stdout mode (without --out) matches the written .usage.kdl byte-for-byte.
    let stdout_run = Command::new(nus())
        .args(["extract", "openapi", petstore_path().to_str().unwrap()])
        .output()
        .unwrap();
    assert!(stdout_run.status.success());
    assert_eq!(
        String::from_utf8(stdout_run.stdout).unwrap(),
        std::fs::read_to_string(&spec).unwrap()
    );

    // Extracted spec + HTTP sidecar + overlays generate a valid Nushell module.
    let module = nusage::generate_with(&spec, None, &[overlay, errors], Some(&http)).unwrap();
    assert!(module.contains(r#"export def "swagger-petstore list-pets""#));

    // Its document names the schemes, so there is no `--auth`.
    let doc_path = dir.join("guarded.json");
    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "Guarded", "version": "1.0.0" },
        "servers": [{ "url": "http://127.0.0.1:4000" }],
        "security": [{ "login": [] }],
        "components": { "securitySchemes": { "login": { "type": "http", "scheme": "basic" } } },
        "paths": { "/items": { "get": {
            "operationId": "listItems",
            "responses": { "200": { "description": "All items" } }
        } } }
    });
    std::fs::write(&doc_path, doc.to_string()).unwrap();
    let out = dir.join("guarded");
    let output = Command::new(nus())
        .args(["extract", "openapi", doc_path.to_str().unwrap()])
        .args(["--name", "guarded", "-o", out.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    requires_and_generates(&out, "guarded", "http", &[USER, PASSWORD]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nus_extract_openapi_takes_the_chosen_operations_only() {
    let extract = |choice: &[&str]| {
        Command::new(nus())
            .args(["extract", "openapi", petstore_path().to_str().unwrap()])
            .args(choice)
            .output()
            .unwrap()
    };
    let output = extract(&["--path", "/pets/{petId}"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let spec = String::from_utf8(output.stdout).unwrap();
    assert!(spec.contains("show-pet-by-id"), "{spec}");
    assert!(!spec.contains("list-pets"), "{spec}");

    let output = extract(&["--path", "/pets", "--tag", "store"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("no operation has the tag `store`; the document has no tags"),
        "{stderr}"
    );
}

#[test]
fn nus_extract_graphql_writes_bundle_and_generates_module() {
    let dir = temp_dir("graphql");
    let sdl = dir.join("api.graphql");
    let out_dir = dir.join("out");
    std::fs::write(
        &sdl,
        r#"
        type Item {
            id: ID!
            title: String!
        }

        type Query {
            items(limit: Int): [Item!]!
        }
        "#,
    )
    .unwrap();

    let output = Command::new(nus())
        .args([
            "extract",
            "graphql",
            sdl.to_str().unwrap(),
            "--name",
            "catalog",
            "--endpoint",
            "http://127.0.0.1:4000/graphql",
            "--auth",
            "bearer",
            "-o",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let spec = out_dir.join("catalog.usage.kdl");
    let sidecar = out_dir.join("catalog.graphql.kdl");
    let overlay = out_dir.join("catalog.overlay.kdl");
    assert!(spec.is_file());
    assert!(sidecar.is_file());
    assert!(overlay.is_file());
    assert!(out_dir.join("schemas/items.schema.json").is_file());

    let module = nusage::generate_with(&spec, None, &[overlay], Some(&sidecar)).unwrap();
    assert!(module.contains(r#"export def "catalog items""#));

    let extract = ["graphql", sdl.to_str().unwrap()];
    let endpoint = ["--endpoint", "http://127.0.0.1:4000/graphql"];
    let extract = [extract, endpoint].concat();
    generates_with_auth(&dir, &extract, "catalog", "graphql");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nus_extract_openrpc_writes_bundle_and_generates_module() {
    let dir = temp_dir("openrpc");
    let doc_path = dir.join("rpc.json");
    let out_dir = dir.join("out");
    let doc = json!({
        "openrpc": "1.3.2",
        "info": { "title": "Tasks RPC", "version": "1.0.0" },
        "methods": [
            {
                "name": "tasks/get",
                "summary": "Fetch a task by ID",
                "params": [
                    { "name": "id", "required": true, "schema": { "type": "string" } }
                ],
                "result": {
                    "name": "task",
                    "schema": {
                        "type": "object",
                        "required": ["id"],
                        "properties": { "id": { "type": "string" } }
                    }
                },
                "errors": [
                    { "code": -32004, "message": "Not found" }
                ]
            }
        ]
    });
    std::fs::write(&doc_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

    let output = Command::new(nus())
        .args([
            "extract",
            "openrpc",
            doc_path.to_str().unwrap(),
            "--name",
            "tasks",
            "--transport",
            "stdio",
            "--command",
            "tasks-srv",
            "--arg",
            "--stdio",
            "-o",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let spec = out_dir.join("tasks.usage.kdl");
    let sidecar = out_dir.join("tasks.rpc.kdl");
    let overlay = out_dir.join("tasks.overlay.kdl");
    let errors = out_dir.join("tasks.errors.overlay.kdl");
    assert!(spec.is_file());
    assert!(sidecar.is_file());
    assert!(overlay.is_file());
    assert!(errors.is_file());
    assert!(out_dir.join("schemas/tasks-get.schema.json").is_file());

    let module = nusage::generate_with(&spec, None, &[overlay, errors], Some(&sidecar)).unwrap();
    assert!(module.contains(r#"export def "tasks tasks get""#));

    let extract = ["openrpc", doc_path.to_str().unwrap()];
    let server = ["--transport", "stdio", "--command", "tasks-srv"];
    let extract = [&extract[..], &server[..]].concat();
    generates_with_auth(&dir, &extract, "tasks", "rpc");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nus_extract_mcp_supports_positional_and_from_json_and_mount() {
    let dir = temp_dir("mcp");
    let snapshot = dir.join("catalog.json");
    let out_pos = dir.join("out-pos");
    let out_flag = dir.join("out-flag");
    let cat = json!({
        "tools": [
            {
                "name": "search_docs",
                "description": "Search workspace documentation",
                "inputSchema": {
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "query": { "type": "string", "description": "Search phrase" }
                    }
                }
            }
        ]
    });
    std::fs::write(&snapshot, serde_json::to_string_pretty(&cat).unwrap()).unwrap();

    let run_flag = Command::new(nus())
        .args([
            "extract",
            "mcp",
            "--from-json",
            snapshot.to_str().unwrap(),
            "--name",
            "kb",
            "--command",
            "kb-mcp",
            "-o",
            out_flag.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        run_flag.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run_flag.stderr)
    );

    let run_pos = Command::new(nus())
        .args([
            "extract",
            "mcp",
            snapshot.to_str().unwrap(),
            "--name",
            "kb",
            "--command",
            "kb-mcp",
            "-o",
            out_pos.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        run_pos.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run_pos.stderr)
    );

    assert_eq!(
        std::fs::read_to_string(out_flag.join("kb.usage.kdl")).unwrap(),
        std::fs::read_to_string(out_pos.join("kb.usage.kdl")).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(out_flag.join("kb.mcp.kdl")).unwrap(),
        std::fs::read_to_string(out_pos.join("kb.mcp.kdl")).unwrap()
    );

    let module = nusage::generate_with(
        &out_flag.join("kb.usage.kdl"),
        None,
        &[out_flag.join("kb.overlay.kdl")],
        Some(&out_flag.join("kb.mcp.kdl")),
    )
    .unwrap();
    assert!(module.contains(r#"export def "kb search-docs""#));
    let extract = ["mcp", snapshot.to_str().unwrap(), "--command", "kb-mcp"];
    generates_with_auth(&dir, &extract, "kb", "mcp");

    // `--mount` emits a self-contained Usage KDL fragment without top-level `name`/`bin`.
    let mount_out = Command::new(nus())
        .args(["extract", "mcp", snapshot.to_str().unwrap(), "--mount"])
        .output()
        .unwrap();
    assert!(mount_out.status.success());
    let mount_kdl = String::from_utf8(mount_out.stdout).unwrap();
    assert!(mount_kdl.contains(r#"cmd "search-docs""#), "{mount_kdl}");
    assert!(!mount_kdl.contains("name \""), "{mount_kdl}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nus_extract_proto_writes_bundle_with_descriptors_and_generates_module() {
    let dir = temp_dir("proto");
    let desc_path = dir.join("echo.binpb");
    let out_dir = dir.join("out");

    let req = DescriptorProto {
        name: Some("EchoRequest".into()),
        field: vec![FieldDescriptorProto {
            name: Some("message".into()),
            number: Some(1),
            label: Some(Label::Optional as i32),
            r#type: Some(Type::String as i32),
            json_name: Some("message".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let resp = DescriptorProto {
        name: Some("EchoReply".into()),
        field: vec![FieldDescriptorProto {
            name: Some("reply".into()),
            number: Some(1),
            label: Some(Label::Optional as i32),
            r#type: Some(Type::String as i32),
            json_name: Some("reply".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let svc = ServiceDescriptorProto {
        name: Some("EchoService".into()),
        method: vec![MethodDescriptorProto {
            name: Some("Say".into()),
            input_type: Some(".demo.EchoRequest".into()),
            output_type: Some(".demo.EchoReply".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let fds = FileDescriptorSet {
        file: vec![FileDescriptorProto {
            name: Some("echo.proto".into()),
            package: Some("demo".into()),
            syntax: Some("proto3".into()),
            message_type: vec![req, resp],
            service: vec![svc],
            ..Default::default()
        }],
    };
    let bytes = fds.encode_to_vec();
    std::fs::write(&desc_path, &bytes).unwrap();

    let output = Command::new(nus())
        .args([
            "extract",
            "proto",
            desc_path.to_str().unwrap(),
            "--name",
            "echo",
            "--endpoint",
            "http://127.0.0.1:50051",
            "-o",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let spec = out_dir.join("echo.usage.kdl");
    let sidecar = out_dir.join("echo.grpc.kdl");
    let overlay = out_dir.join("echo.overlay.kdl");
    let saved_desc = out_dir.join("descriptors.binpb");
    assert!(spec.is_file());
    assert!(sidecar.is_file());
    assert!(overlay.is_file());
    assert_eq!(std::fs::read(&saved_desc).unwrap(), bytes);
    assert!(
        out_dir
            .join("schemas/echo-service-say.schema.json")
            .is_file()
    );

    let module = nusage::generate_with(&spec, None, &[overlay], Some(&sidecar)).unwrap();
    assert!(module.contains(r#"export def "echo echo-service say""#));
    let endpoint = "http://127.0.0.1:50051";
    let extract = ["proto", desc_path.to_str().unwrap(), "--endpoint", endpoint];
    generates_with_auth(&dir, &extract, "echo", "grpc");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nus_plugin_register_print_and_dry_run_do_not_mutate_registry() {
    let dir = temp_dir("plugin-register");
    let fake_plugin = dir.join(nusage::plugin_cmd::plugin_filename());
    std::fs::write(&fake_plugin, b"").unwrap();
    let cfg = dir.join("plugin.msgpackz");

    for flag in ["--print", "--dry-run"] {
        let output = Command::new(nus())
            .args([
                "plugin",
                "register",
                "--path",
                fake_plugin.to_str().unwrap(),
                "--plugin-config",
                cfg.to_str().unwrap(),
                flag,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "flag {flag} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let canonical_plugin = std::fs::canonicalize(&fake_plugin).unwrap();
        let expected_snippet =
            nusage::plugin_cmd::nu_register_snippet(&canonical_plugin, Some(&cfg))
                .replace('\'', "'\\''");
        assert!(stdout.contains("--no-config-file"), "{stdout}");
        assert!(stdout.contains(&expected_snippet), "{stdout}");
        assert!(
            !cfg.exists(),
            "{flag} must not create or mutate plugin config"
        );
    }

    // Missing explicit path fails with non-zero exit status.
    let missing = Command::new(nus())
        .args([
            "plugin",
            "register",
            "--path",
            dir.join("does-not-exist").to_str().unwrap(),
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(!missing.status.success());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nus_cli_spec_exposes_extract_and_plugin_and_loads_in_plugin_model() {
    let kdl = nusage::cli::Nusage::to_kdl();
    assert!(kdl.contains("cmd extract"), "{kdl}");
    assert!(kdl.contains("cmd openapi"), "{kdl}");
    assert!(kdl.contains("cmd graphql"), "{kdl}");
    assert!(kdl.contains("cmd openrpc"), "{kdl}");
    assert!(kdl.contains("cmd mcp"), "{kdl}");
    assert!(kdl.contains("cmd proto"), "{kdl}");
    assert!(kdl.contains("cmd plugin"), "{kdl}");
    assert!(kdl.contains("cmd register"), "{kdl}");

    // Ensure `nu_plugin_nus`'s startup command model parses `Nusage::to_kdl()` cleanly.
    nusage::commands::Commands::new().expect("plugin commands parse Nusage CLI spec");
}
