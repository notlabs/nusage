//! The petstore, as OpenAPI 3.0 has it, through the transformer: the spec usage parses, the mapping beside it, and the schemas in the dialect.

use std::path::Path;

use openapi_usage::{Options, Transformed, transform};
use serde_json::json;

#[test]
fn relative_servers_in_local_files_leave_the_service_url_to_the_environment() {
    let doc = json!({"openapi":"3.1.0", "info":{"title":"Demo"}, "servers":[{"url":"/api/v3"}], "paths":{"/items":{"get":{}}}});
    let out = transform(&doc, &Options::default()).unwrap();
    assert!(!out.http.contains("base "), "{}", out.http);
}

#[test]
fn help_is_reserved_only_for_flags() {
    let doc = json!({
        "openapi":"3.1.0", "info":{"title":"Demo"},
        "paths":{"/{help}":{"get":{"operationId":"help","parameters":[
            {"name":"help","in":"query","schema":{"type":"string"}},
            {"name":"help","in":"path","required":true,"schema":{"type":"string"}}
        ]}}}
    });
    let out = transform(&doc, &Options::default()).unwrap();
    assert!(out.spec.contains(r#"cmd "help""#));
    assert!(out.spec.contains(r#"arg "<help>""#));
    assert!(out.spec.contains(r#"flag "--help-query""#));
    assert!(out.http.contains(r#"query "help" flag="help-query""#));
}

#[test]
fn a_parameter_that_takes_one_text_or_a_list_stays_a_list() {
    let doc = json!({
        "openapi":"3.1.0", "info":{"title":"Demo"},
        "components":{"schemas":{"Tags":{"type":"array","items":{"type":"string"}}}},
        "paths":{"/items":{"get":{"parameters":[
            {"name":"tags","in":"query","schema":{"anyOf":[{"type":"string"},{"type":"array","items":{"type":"integer"}},{"type":"null"}]}},
            {"name":"shared","in":"query","schema":{"oneOf":[{"type":"string"},{"$ref":"#/components/schemas/Tags"}]}},
            {"name":"count","in":"query","schema":{"anyOf":[{"type":"integer"},{"type":"array","items":{"type":"integer"}}]}},
            {"name":"sort","in":"query","schema":{"anyOf":[{"type":"string","enum":["asc","desc"]},{"type":"array","items":{"type":"string"}}]}},
            {"name":"since","in":"query","schema":{"anyOf":[{"type":"string","format":"date-time"},{"type":"array","items":{"type":"string"}}]}}
        ]}}}
    });
    let out = transform(&doc, &Options::default()).unwrap().spec;
    let spec: usage::Spec = out.parse().unwrap();
    let flags = &spec.cmd.subcommands.values().next().unwrap().flags;
    let list = |name: &str| flags.iter().find(|flag| flag.name == name).unwrap().var;
    assert!(list("tags") && list("shared"), "{out}");
    assert!(!list("count") && !list("sort") && !list("since"), "{out}");
    assert!(
        out.contains(r#"choices "asc" "desc""#) && !out.contains("strict"),
        "{out}"
    );
    assert!(out.contains(r#"arg (datetime)"<SINCE>""#), "{out}");
}

#[test]
fn a_reference_missing_inside_an_object_parameter_does_not_stop_the_extraction() {
    let doc = json!({
        "openapi":"3.1.0", "info":{"title":"Demo"},
        "paths":{"/items":{"get":{"parameters":[
            {"name":"filter","in":"query","schema":{"type":"object","properties":{"a":{"$ref":"https://example.com/s.json"}}}}
        ]}}}
    });
    let out = transform(&doc, &Options::default()).unwrap();
    assert!(out.spec.contains("--filter"), "{}", out.spec);
}

#[test]
fn scalar_unions_keep_all_types_and_open_choices() {
    let doc = json!({
        "openapi":"3.1.0", "info":{"title":"Demo"},
        "paths":{"/items":{"get":{"parameters":[
            {"name":"id","in":"query","schema":{"anyOf":[{"type":"integer"},{"type":"string"}]}},
            {"name":"code","in":"query","schema":{"type":["string","integer","null"]}},
            {"name":"model","in":"query","schema":{"anyOf":[{"type":"string"},{"enum":["m1","m2"]}]}},
            {"name":"color","in":"query","schema":{"anyOf":[{"type":"boolean","const":false},{"enum":["auto","always"]}]}}
        ]}}}
    });
    let out = transform(&doc, &Options::default()).unwrap();
    assert!(
        out.spec.contains(r#"arg ("oneof<int, string>")"<ID>""#),
        "{}",
        out.spec
    );
    assert!(out.spec.contains(r#"arg ("oneof<string, int>")"<CODE>""#));
    assert!(out.spec.contains(r#"choices "m1" "m2" strict=#false"#));
    assert!(
        out.spec.contains(r#"choices "false" "auto" "always""#),
        "{}",
        out.spec
    );
    out.spec.parse::<usage::Spec>().unwrap();
}

#[test]
fn openapi_194_split_operation_keeps_its_login_and_relative_references() {
    let dir = std::env::temp_dir().join(format!("openapi-split-{}", std::process::id()));
    let resources = dir.join("resources");
    std::fs::create_dir_all(&resources).unwrap();
    std::fs::write(
        resources.join("read.yml"),
        r#"
operationId: readItem
security: [{key: []}]
parameters:
  - $ref: filter.yml
"#,
    )
    .unwrap();
    std::fs::write(resources.join("filter.yml"), "name: filter\nin: query\n").unwrap();
    let doc = json!({
        "openapi":"3.1.0", "info":{"title":"Split"},
        "components":{"securitySchemes":{"key":{"type":"apiKey","in":"header","name":"X-Key"}}},
        "paths":{"/items":{"get":{"$ref":"resources/read.yml"}}}
    });
    let run = || openapi_usage::transform_with_base(&doc, Some(&dir), &Options::default());
    let out = run().unwrap();
    assert!(out.http.contains(r#"cmd "read-item""#) && out.spec.contains("--filter"));
    assert!(out.http.contains(r#"auth "header" name="X-Key""#));
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(matches!(run(), Err(openapi_usage::Error::Reference { .. })));
}

fn login_document(security: serde_json::Value) -> serde_json::Value {
    json!({
        "openapi":"3.1.0", "info":{"title":"Example"}, "security":security,
        "components":{"securitySchemes":{
            "key":{"type":"apiKey","in":"header","name":"X-Key"},
            "cookie":{"type":"apiKey","in":"cookie","name":"session"},
            "oauth":{"type":"oauth2"},
            "basic":{"type":"http","scheme":"basic"},
            "bearer":{"type":"http","scheme":"bearer"},
            "auth":{"type":"apiKey","in":"header","name":"authorization"}
        }},
        "paths":{"/a":{"get":{"operationId":"read"}}}
    })
}

#[test]
fn openapi_194_keeps_the_supported_part_only_if_no_complete_alternative_exists() {
    for entry in [
        json!({"oauth":[], "key":[]}),
        json!({"key":[], "cookie":[]}),
    ] {
        let out = transform(&login_document(json!([entry])), &Options::default()).unwrap();
        assert!(out.http.contains(r#"auth "header" name="X-Key""#));
        assert!(out.overlay.unwrap().contains("EXAMPLE_TOKEN"));
        let out = transform(
            &login_document(json!([entry, {"basic":[]}])),
            &Options::default(),
        )
        .unwrap();
        assert!(out.http.contains(r#"auth "basic""#) && !out.http.contains("X-Key"));
    }
}

#[test]
fn openapi_194_colliding_headers_make_a_login_partial() {
    for entry in [
        json!({"basic":[], "bearer":[]}),
        json!({"auth":[], "basic":[]}),
    ] {
        let out = transform(
            &login_document(json!([entry, {"key":[]}])),
            &Options::default(),
        )
        .unwrap();
        assert!(out.http.contains("X-Key") && !out.http.contains("basic"));
        let out = transform(&login_document(json!([entry])), &Options::default()).unwrap();
        assert_eq!(out.http.matches("auth \"").count(), 1);
    }
}

#[test]
fn openapi_194_explicit_auth_fills_gaps_but_never_an_explicit_public_operation() {
    let mut doc = login_document(json!([{"key":[]}]));
    let options = Options {
        auths: vec!["query:ticket".into()],
        ..Default::default()
    };
    assert!(
        transform(
            &doc,
            &Options {
                auths: vec!["nonsense".into()],
                ..Default::default()
            }
        )
        .is_err()
    );
    doc["paths"]["/b"] = json!({"get":{"operationId":"other","security":[{"oauth":[]}]}});
    doc["paths"]["/c"] = json!({"get":{"operationId":"public","security":[]}});
    doc["paths"]["/d"] = json!({"get":{"operationId":"open","security":[{}]}});
    for (security, count) in [
        (json!([{"key":[]}]), 1),
        (json!([]), 2),
        (json!([{"oauth":[]}]), 2),
    ] {
        doc["security"] = security;
        let out = transform(&doc, &options).unwrap();
        assert_eq!(out.http.matches("ticket").count(), count, "{}", out.http);
        assert!(
            !out.http
                .split_once("cmd \"public\"")
                .unwrap()
                .1
                .contains("auth")
        );
    }
}

#[test]
fn openapi_194_only_schema_positions_contain_references() {
    let data = json!({"$ref": "not-a-reference"});
    let schema = json!({
        "type": "object", "example": data, "examples": [data], "default": data,
        "const": data, "enum": [data], "x-extension": {"items": data},
        "properties": {
            "default": {"$ref": "#/components/schemas/Name"},
            "example": {"items": {"$ref": "#/components/schemas/Name"}},
            "x-key": {"$ref": "#/components/schemas/Name"}
        }
    });
    let doc = json!({
        "openapi": "3.1.0", "info": {"title": "Example"},
        "components": {"schemas": {"Name": {"type": "string"}}},
        "paths": {"/a": {"get": {"operationId": "show", "responses": {
            "200": {"content": {"application/json": {"schema": schema}}}
        }}}}
    });
    let out = transform(&doc, &Options::default()).unwrap();
    let bundled = &out.schemas["schemas/show.schema.json"];
    for key in [
        "example",
        "examples",
        "default",
        "const",
        "enum",
        "x-extension",
    ] {
        assert_eq!(bundled[key], schema[key]);
    }
    for pointer in ["/default/$ref", "/example/items/$ref", "/x-key/$ref"] {
        assert_eq!(
            bundled["properties"].pointer(pointer).unwrap(),
            "#/$defs/Name"
        );
    }
    assert_eq!(bundled["$defs"]["Name"]["type"], "string");
}

#[test]
fn openapi_194_tolerates_metadata_but_names_the_bad_parameter() {
    let mut doc = json!({
        "openapi": "3.0.3", "info": {"title":"Example", "version": 1, "description": 2},
        "servers": [{"url":"http://h:{port}", "variables":{"port":{"default":8080}}}],
        "security": null,
        "paths": {"/a/{id}": {"parameters":null, "post":{
            "summary": 3, "description": 4, "security":null,
            "parameters":[{"in":"path","name":"id"}, {"in":"query","name":"q","required":"true"}],
            "requestBody":{"content":null}, "responses": null
        }}}
    });
    let out = transform(&doc, &Options::default()).unwrap();
    assert!(out.http.contains(r#"base "http://h:8080""#));
    assert!(
        out.spec.contains(r#"flag "--q" required=#true"#),
        "{}",
        out.spec
    );
    doc["paths"]["/a/{id}"]["post"]["parameters"][0]["name"] = json!(42);
    let err = transform(&doc, &Options::default())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("POST /a/{id}") && err.contains("name"),
        "{err}"
    );
}

#[test]
fn openapi_194_anonymous_access_is_independent_of_order() {
    for security in [json!([{}, {"bearer": []}]), json!([{"bearer": []}, {}])] {
        let mut doc = petstore();
        doc["security"] = security;
        let out = transform(&doc, &Options::default()).unwrap();
        assert!(out.http.contains(r#"auth "bearer""#));
        assert!(!out.overlay.unwrap().contains("nusage-require"));
    }
}

fn petstore() -> serde_json::Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/petstore.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The spec and its schemas written where usage can read them together.
fn written(transformed: &Transformed, name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("openapi-usage-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("schemas")).unwrap();
    std::fs::write(dir.join("api.usage.kdl"), &transformed.spec).unwrap();
    for (file, schema) in &transformed.schemas {
        std::fs::write(
            dir.join(file),
            serde_json::to_string_pretty(schema).unwrap(),
        )
        .unwrap();
    }
    dir
}

#[test]
fn the_petstore_is_a_spec_usage_parses() {
    let transformed = transform(&petstore(), &Options::default()).unwrap();
    insta::assert_snapshot!("spec", transformed.spec);
    insta::assert_snapshot!("http", transformed.http);
    let files: Vec<&String> = transformed.schemas.keys().collect();
    assert_eq!(
        files,
        [
            "schemas/create-pets.body.schema.json",
            "schemas/create-pets.schema.json",
            "schemas/list-pets.schema.json",
            "schemas/show-pet-by-id.schema.json",
        ]
    );
    for (file, schema) in &transformed.schemas {
        insta::assert_json_snapshot!(file.as_str(), schema);
    }
    // usage reads the spec, with every command, and finds the schema files beside it.
    let dir = written(&transformed, "parses");
    let spec = usage::Spec::parse_file(&dir.join("api.usage.kdl")).unwrap();
    let mut names: Vec<&String> = spec.cmd.subcommands.keys().collect();
    names.sort();
    assert_eq!(
        names,
        [
            "create-pets",
            "delete-pets-pet-id",
            "list-pets",
            "show-pet-by-id"
        ]
    );
    let list = &spec.cmd.subcommands["list-pets"];
    assert_eq!(list.help.as_deref(), Some("List all pets"));
    let flags: Vec<&str> = list.flags.iter().map(|flag| flag.name.as_str()).collect();
    assert_eq!(flags, ["limit", "status", "tags", "x-request-id"]);
    assert_eq!(
        spec.cmd.subcommands["delete-pets-pet-id"]
            .deprecated
            .as_deref(),
        Some("deprecated")
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_schemas_are_in_the_dialect() {
    let transformed = transform(&petstore(), &Options::default()).unwrap();
    for (file, schema) in &transformed.schemas {
        nushell_schema::validate::conforms(schema).unwrap_or_else(|err| panic!("{file}: {err}"));
        nushell_schema::shape_of(schema).unwrap_or_else(|err| panic!("{file}: {err}"));
    }
    // A pet is a new pet with an id, as the document's `allOf` says.
    let pets =
        nushell_schema::shape_of(&transformed.schemas["schemas/list-pets.schema.json"]).unwrap();
    assert_eq!(
        pets.ty.as_str(),
        "table<name: string, tag: oneof<string, nothing>, owner: oneof<record<name: string, pets: oneof<int, nothing>>, nothing>, born: oneof<datetime, nothing>, id: int>"
    );
}

#[test]
fn the_name_is_the_titles_word_unless_said() {
    let named = transform(
        &petstore(),
        &Options {
            name: Some("pets".into()),
            bin: Some("petctl".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        named.spec.starts_with("name \"pets\"\nbin \"petctl\"\n"),
        "{}",
        named.spec
    );
}

#[test]
fn what_is_not_read_says_so() {
    let mut doc = petstore();
    doc["openapi"] = "2.0".into();
    assert!(matches!(
        transform(&doc, &Options::default()),
        Err(openapi_usage::Error::Version(_))
    ));
    let mut doc = petstore();
    doc["paths"]["/pets"]["get"]["responses"]["200"]["content"]["application/json"]["schema"] =
        serde_json::json!({"$ref": "https://example.com/pet.json"});
    assert!(matches!(
        transform(&doc, &Options::default()),
        Err(openapi_usage::Error::Reference { .. })
    ));
}

#[test]
fn typed_errors_extracts_non_2xx_responses_into_errors_overlay() {
    let transformed = transform(
        &petstore(),
        &Options {
            typed_errors: true,
            ..Default::default()
        },
    )
    .unwrap();
    let overlay = transformed
        .errors_overlay
        .as_deref()
        .expect("petstore 404 response extracted");
    assert!(
        overlay.contains(r#"nusage-error "NotFound" status=404"#),
        "{overlay}"
    );
    assert!(
        overlay.contains(r#"schema file="schemas/show-pet-by-id.error.404.schema.json""#),
        "{overlay}"
    );
    assert!(
        transformed
            .schemas
            .contains_key("schemas/show-pet-by-id.error.404.schema.json")
    );
    // Base spec stays pure canonical Usage KDL without `nusage-error`.
    assert!(!transformed.spec.contains("nusage-error"));
}

#[test]
fn handles_openapi_31_refs_escapes_discriminator_server_vars_collisions_and_overlays() {
    use serde_json::json;

    let dir = std::env::temp_dir().join(format!("openapi-usage-ext-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("common.yaml"),
        r#"
components:
  schemas:
    ExternalTag:
      type: object
      required: [label]
      properties:
        label:
          type: string
"#,
    )
    .unwrap();

    let doc = json!({
        "openapi": "3.1.0",
        "info": { "title": "Widget API", "version": "2.0.0" },
        "servers": [{
            "url": "https://{region}.widgets.example.com/{stage}",
            "variables": {
                "region": { "default": "us-east" },
                "stage": { "default": "v2" }
            }
        }],
        "security": [{ "bearerAuth": [] }],
        "components": {
            "securitySchemes": {
                "bearerAuth": { "type": "http", "scheme": "bearer" }
            },
            "pathItems": {
                "SharedWidget": {
                    "get": {
                        "operationId": "dup",
                        "summary": "Read widget via PathItem ref",
                        "parameters": [
                            { "$ref": "#/components/parameters/ParamChain" },
                            {
                                "name": "since",
                                "in": "query",
                                "schema": {
                                    "anyOf": [
                                        { "type": "string", "format": "date-time" },
                                        { "type": "null" }
                                    ]
                                }
                            },
                            {
                                "name": "id",
                                "in": "query",
                                "schema": { "allOf": [{ "$ref": "#/components/schemas/a~1b~0c" }] }
                            },
                            {
                                "name": "id",
                                "in": "header",
                                "schema": { "type": "string" }
                            }
                        ],
                        "responses": {
                            "200": { "$ref": "#/components/responses/RespChain" },
                            "4XX": {
                                "description": "Client failure",
                                "content": {
                                    "application/problem+json": {
                                        "schema": { "$ref": "#/components/schemas/ErrBody" }
                                    }
                                }
                            },
                            "5XX": { "description": "Server failure" },
                            "default": { "description": "Fallback failure" }
                        }
                    }
                }
            },
            "parameters": {
                "ParamChain": { "$ref": "#/components/parameters/RealLimit" },
                "RealLimit": {
                    "name": "limit",
                    "in": "query",
                    "schema": { "$ref": "#/components/schemas/Limit" }
                }
            },
            "responses": {
                "RespChain": { "$ref": "#/components/responses/WidgetResp" },
                "WidgetResp": {
                    "description": "OK",
                    "content": {
                        "application/json": {
                            "schema": {
                                "$defs": {
                                    "LocalNote": { "type": "string" }
                                },
                                "type": "object",
                                "properties": {
                                    "animal": { "$ref": "#/components/schemas/Animal" },
                                    "subId": { "$ref": "#/components/schemas/User/properties/id" },
                                    "note": { "$ref": "#/$defs/LocalNote" },
                                    "ext": { "$ref": "./common.yaml#/components/schemas/ExternalTag" }
                                }
                            }
                        }
                    }
                }
            },
            "schemas": {
                "Limit": { "type": "integer" },
                "a/b~c": { "type": "integer" },
                "User": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "integer" }
                    }
                },
                "Cat": {
                    "type": "object",
                    "properties": { "kind": { "type": "string" } }
                },
                "Animal": {
                    "oneOf": [{ "$ref": "#/components/schemas/Cat" }],
                    "discriminator": {
                        "propertyName": "kind",
                        "mapping": {
                            "cat": "#/components/schemas/Cat"
                        }
                    }
                },
                "ErrBody": {
                    "type": "object",
                    "required": ["detail"],
                    "properties": { "detail": { "type": "string" } }
                }
            }
        },
        "paths": {
            "/a": { "$ref": "#/components/pathItems/SharedWidget" },
            "/b": {
                "get": {
                    "operationId": "dup",
                    "responses": {
                        "200": {
                            "description": "Binary download",
                            "content": {
                                "application/octet-stream": {
                                    "schema": { "type": "string", "format": "binary" }
                                }
                            }
                        }
                    }
                }
            },
            "/c": {
                "get": {
                    "operationId": "dup",
                    "responses": { "204": { "description": "Empty" } }
                },
                "post": {
                    "operationId": "createWidget",
                    "requestBody": {
                        "required": true,
                        "content": {
                            "application/xml": { "schema": { "type": "string" } },
                            "application/vnd.widget+json": {
                                "schema": { "$ref": "#/components/schemas/Cat" }
                            }
                        }
                    },
                    "responses": { "201": { "description": "Created" } }
                }
            }
        }
    });

    let out = openapi_usage::transform_with_base(
        &doc,
        Some(&dir),
        &Options {
            typed_errors: true,
            ..Default::default()
        },
    )
    .unwrap();

    // Server URL variables expanded.
    assert!(
        out.http
            .contains(r#"base "https://us-east.widgets.example.com/v2""#),
        "{}",
        out.http
    );
    // 3-way command name collision deduplicated (`dup`, `dup-get`, `dup-get-2`).
    assert!(out.spec.contains(r#"cmd "dup""#), "{}", out.spec);
    assert!(out.spec.contains(r#"cmd "dup-get""#), "{}", out.spec);
    assert!(out.spec.contains(r#"cmd "dup-get-2""#), "{}", out.spec);
    // Parameter $ref, allOf with RFC 6901 escape, nullable datetime, and flag collision (`--id` + `--id-header`).
    assert!(out.spec.contains(r#"arg (int)"<LIMIT>""#), "{}", out.spec);
    assert!(
        out.spec.contains(r#"arg (datetime)"<SINCE>""#),
        "{}",
        out.spec
    );
    assert!(out.spec.contains(r#"flag "--id""#), "{}", out.spec);
    assert!(out.spec.contains(r#"flag "--id-header""#), "{}", out.spec);
    assert!(out.spec.contains(r#"arg (int)"<ID>""#), "{}", out.spec);
    // Request body prefers `+json` over `application/xml`.
    assert!(
        out.http.contains(r#"body "application/vnd.widget+json""#),
        "{}",
        out.http
    );
    // Binary response emitted as typed binary output.
    assert!(
        out.spec
            .contains(r#"output "binary" media_type="application/octet-stream" default=#true"#),
        "{}",
        out.spec
    );
    // External file ref, sub-pointer, local $defs, and discriminator.mapping rewritten cleanly.
    let dup_schema = &out.schemas["schemas/dup.schema.json"];
    let defs = dup_schema["$defs"].as_object().unwrap();
    assert!(defs.contains_key("Cat"), "{dup_schema}");
    assert!(defs.contains_key("LocalNote"), "{dup_schema}");
    assert!(
        defs.keys().any(|k| k.contains("ExternalTag")),
        "{dup_schema}"
    );
    assert_eq!(
        defs["Animal"]["discriminator"]["mapping"]["cat"],
        json!("#/$defs/Cat")
    );
    // 4XX / 5XX / default typed errors extracted cleanly.
    let err_overlay = out.errors_overlay.as_deref().unwrap();
    assert!(
        err_overlay.contains(r#"nusage-error "ClientError" status="4XX""#),
        "{err_overlay}"
    );
    assert!(
        err_overlay.contains(r#"nusage-error "ServerError" status="5XX""#),
        "{err_overlay}"
    );
    assert!(
        err_overlay.contains(r#"nusage-error "Error" status="default""#),
        "{err_overlay}"
    );
    // Overlay emits `nusage-require` and `nusage-effect` (observe vs mutate).
    let overlay = out.overlay.as_deref().unwrap();
    assert!(
        overlay.contains(
            r#"nusage-require "credential:widget-api" env="WIDGET_API_TOKEN" secret=#true"#
        ),
        "{overlay}"
    );
    assert!(
        overlay.contains(r#"nusage-effect "observe" authority="network""#),
        "{overlay}"
    );
    assert!(
        overlay.contains(r#"nusage-effect "mutate" authority="network""#),
        "{overlay}"
    );

    // Pure Usage spec parses cleanly with `usage-lib`.
    let spec_dir = written(&out, "openapi31");
    let parsed = usage::Spec::parse_file(&spec_dir.join("api.usage.kdl")).unwrap();
    assert!(parsed.cmd.subcommands.contains_key("dup"));
    assert!(parsed.cmd.subcommands.contains_key("dup-get"));
    assert!(parsed.cmd.subcommands.contains_key("dup-get-2"));
    let _ = std::fs::remove_dir_all(&spec_dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejects_external_ref_path_traversal_and_absolute_or_uri_refs() {
    use serde_json::json;

    let root = std::env::temp_dir().join(format!("openapi-ref-escape-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let base_dir = root.join("spec");
    std::fs::create_dir_all(&base_dir).unwrap();
    let secret = root.join("secret.yaml");
    std::fs::write(
        &secret,
        "components:\n  schemas:\n    Secret:\n      type: object\n      properties:\n        key:\n          type: string\n",
    )
    .unwrap();

    let make_doc = |reference: String| {
        json!({
            "openapi": "3.1.0",
            "info": { "title": "Escape Test", "version": "1.0.0" },
            "paths": {
                "/item": {
                    "get": {
                        "operationId": "getItem",
                        "responses": {
                            "200": {
                                "description": "OK",
                                "content": {
                                    "application/json": {
                                        "schema": { "$ref": reference }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        })
    };

    let cases = [
        "../secret.yaml#/components/schemas/Secret".to_string(),
        format!("{}#/components/schemas/Secret", secret.display()),
        format!("file://{}#/components/schemas/Secret", secret.display()),
    ];
    for reference in cases {
        let err = openapi_usage::transform_with_base(
            &make_doc(reference.clone()),
            Some(base_dir.as_path()),
            &Options::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, openapi_usage::Error::Reference { .. }),
            "expected Error::Reference for `{reference}`, got {err:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

/// Three operations on two paths with two tags, one of which can't be read, and two that would share a name.
fn shop() -> serde_json::Value {
    let ok = serde_json::json!({ "200": { "description": "ok" } });
    serde_json::json!({
        "openapi": "3.1.0",
        "info": { "title": "Shop", "version": "1.0.0" },
        "paths": {
            "/pets": {
                "get": { "operationId": "list", "tags": ["pets"], "responses": ok },
                "post": { "operationId": "addPet", "tags": ["pets", "admin"], "responses": ok }
            },
            "/pets/{id}/toys": {
                "get": { "operationId": "listToys", "tags": ["toys"], "responses": ok }
            },
            "/petshops": {
                "post": { "operationId": "list", "tags": ["admin"], "responses": ok }
            },
            "/broken": {
                "get": { "operationId": "broken", "tags": ["broken"], "responses": { "200": {
                    "description": "ok",
                    "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Gone" } } }
                } } }
            }
        }
    })
}

fn commands(paths: &[&str], tags: &[&str]) -> Result<Vec<String>, openapi_usage::Error> {
    let options = Options {
        paths: paths.iter().map(|path| path.to_string()).collect(),
        tags: tags.iter().map(|tag| tag.to_string()).collect(),
        ..Default::default()
    };
    let transformed = transform(&shop(), &options)?;
    let named = |text: &str| -> Vec<String> {
        text.lines()
            .filter_map(|line| line.strip_prefix("cmd ")?.split_whitespace().next())
            .map(|name| name.trim_matches('"').to_string())
            .collect()
    };
    let commands = named(&transformed.spec);
    // The mapping and the overlay have the same commands as the spec.
    assert_eq!(commands, named(&transformed.http));
    assert_eq!(commands, named(transformed.overlay.as_deref().unwrap()));
    Ok(commands)
}

#[test]
fn a_part_of_the_document_is_chosen_by_path_and_tag() {
    // A path is the operations on it and below it, and not those on `/petshops`.
    assert_eq!(
        commands(&["/pets"], &[]).unwrap(),
        ["list", "add-pet", "list-toys"]
    );
    assert_eq!(commands(&["/pets/{id}/"], &[]).unwrap(), ["list-toys"]);
    assert_eq!(commands(&[], &["toys"]).unwrap(), ["list-toys"]);
    assert_eq!(
        commands(&[], &["toys", "pets"]).unwrap(),
        ["list", "add-pet", "list-toys"]
    );
    // Together, they are what both choose.
    assert_eq!(commands(&["/pets"], &["admin"]).unwrap(), ["add-pet"]);
    // A command has the name that it has in the whole client, where this one is the second `list`.
    assert_eq!(commands(&["/petshops"], &[]).unwrap(), ["list-post"]);
}

#[test]
fn a_choice_that_finds_nothing_is_an_error() {
    for (paths, tags, says) in [
        (
            &["/pets", "/pet"][..],
            &[][..],
            "no operation has a path at or below `/pet`",
        ),
        (
            &[],
            &["pet"],
            "no operation has the tag `pet`; the document has `pets`, `admin`, `toys`, `broken`",
        ),
        (
            &["/petshops"],
            &["toys"],
            "no operation has both a chosen path and a chosen tag",
        ),
    ] {
        let err = commands(paths, tags).unwrap_err().to_string();
        assert_eq!(err, says);
    }
    // Without a choice, the operation that can't be read is an error.
    assert!(commands(&[], &[]).is_err());
}
