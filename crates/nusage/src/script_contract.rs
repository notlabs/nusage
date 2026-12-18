//! Shared runtime contract enforcement and process-boundary serialization for `#!/usr/bin/env nus` scripts.
//!
//! Direct execution (`interpret.rs`), nested script calls (`calls.rs`), and generated modules (`shim.rs`) all emit contract checks through this module so one Usage declaration governs typed inputs, typed outputs, JSON Schemas, machine-readable wire framing, and `#NUSAGE nusage-error` results uniformly without double execution or double encoding.

use nu_protocol::{Type, Value};
use nusage_model::{Command, ErrorVariant, Framing, NuType, OutputContract, nu_type};
use nusage_nu::plan::{ExitReturn, PlanDiagnostic, ResultLiteral};
use nusage_nu::{Expr, Ident, Stmt, SyntaxError};

/// Process exit code used when a `#!/usr/bin/env nus` script returns a declared `#NUSAGE nusage-error` `Err`.
/// Keeps exit codes distinct: `0` = `Ok`, `1` = `Defect` / contract violation, `2` = CLI/stdin usage error, `3` = typed `Err`.
pub const TYPED_ERROR_EXIT_CODE: i32 = 3;

/// Whether the caller expects native Nushell values in-process or serialized bytes across a process boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BoundaryMode {
    InProcess,
    Process,
}

/// How schema validation invokes `nus schema-value`.
#[derive(Debug, Clone)]
pub(crate) enum SchemaRunner {
    /// Interpreter / runtime nested calls: uses the current `nus` executable and content-addressed schema cache files.
    Runtime { nus_exe: String },
    /// Portable generated `.nu` modules (`nus generate`): invokes `^nus` from `PATH` with an inline NUON envelope.
    Portable,
}

impl SchemaRunner {
    pub(crate) fn runtime() -> Self {
        let nus_exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "nus".to_string());
        Self::Runtime { nus_exe }
    }

    fn exe_word(&self) -> String {
        match self {
            Self::Runtime { nus_exe } => nusage_nu::word(nus_exe),
            Self::Portable => "nus".to_string(),
        }
    }

    /// Build a single-line-safe Nu expression invoking `nus schema-value` on `$val_var`.
    /// When `from_json` is true, `$val_var` is raw JSON/JSONL text; otherwise it is a native Nu value.
    fn check_expr(
        &self,
        val_var: &str,
        schema: &str,
        lines: bool,
        from_json: bool,
        emit: &str,
        label: &str,
    ) -> String {
        let exe = self.exe_word();
        let lines_flag = if lines { " --lines" } else { "" };
        let from_json_flag = if from_json { " --from-json" } else { "" };
        let cached = match self {
            Self::Runtime { .. } => crate::interpret::written_schema(schema).ok(),
            Self::Portable => None,
        };
        let (pipe_input, schema_flag) = match cached {
            Some(path) => {
                let input = if from_json {
                    format!("${val_var}")
                } else {
                    format!("(${val_var} | to nuon)")
                };
                (
                    input,
                    format!(" --schema {}", nusage_nu::word(&path.to_string_lossy())),
                )
            }
            None => {
                let schema_lit = nu_string_literal(schema);
                let field = if from_json { "text" } else { "value" };
                (
                    format!("({{schema: {schema_lit}, {field}: ${val_var}}} | to nuon)"),
                    String::new(),
                )
            }
        };
        let cmd = format!(
            "^{exe} schema-value{schema_flag}{lines_flag}{from_json_flag} --emit {emit} --label {label}"
        );
        format!(
            "(do {{ let __nusage_chk = ({pipe_input} | {cmd} | complete); if $__nusage_chk.exit_code != 0 {{ error make --unspanned {{msg: ($__nusage_chk.stderr | str trim)}} }}; $__nusage_chk.stdout }})"
        )
    }
}

fn nu_string_literal(text: &str) -> String {
    nusage_nu::nuon(&nu_protocol::Value::string(
        text,
        nu_protocol::Span::unknown(),
    ))
}

/// Split top-level comma-separated type arguments inside `oneof<...>`, respecting nested `<...>`.
fn split_type_args(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in inner.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(inner[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

/// Nu 0.117.0 collapses `oneof<record<...>, record<...>>` (and multi-table `oneof`) down to their common columns during both parsing and runtime `let x: T = ...` checks.
/// Inspect the raw type syntax before Nu collapses it, returning the individual arm spellings whenever >=2 record/table arms are present.
pub(crate) fn multi_record_oneof_arms(ty: &NuType) -> Option<Vec<String>> {
    let raw = ty.as_str().trim();
    let inner = raw.strip_prefix("oneof<")?.strip_suffix('>')?;
    let members = split_type_args(inner);
    let record_like = members
        .iter()
        .filter(|m| {
            let m = m.trim();
            m == "record" || m.starts_with("record<") || m == "table" || m.starts_with("table<")
        })
        .count();
    if record_like < 2 {
        return None;
    }
    Some(members.into_iter().map(str::to_string).collect())
}

/// Single-line-safe Nu expression checking `$val_var` against `ty`, returning `$val_var`.
fn check_nu_type_expr(val_var: &str, ty: &NuType, label: &str) -> String {
    if ty.as_str() == "any" {
        return format!("${val_var}");
    }
    if let Some(arms) = multi_record_oneof_arms(ty) {
        let checks = arms
            .iter()
            .map(|arm| format!("(try {{ let _: {arm} = ${val_var}; true }} catch {{ false }})"))
            .collect::<Vec<_>>()
            .join(" or ");
        let ty_lit = nu_string_literal(ty.as_str());
        return format!(
            "(do {{ if not ({checks}) {{ error make --unspanned {{msg: (\"{label} does not match declared type \" + {ty_lit} + \": got \" + (${val_var} | describe))}} }}; ${val_var} }})"
        );
    }
    format!(
        "(do {{ let __nusage_typed: {} = ${val_var}; $__nusage_typed }})",
        ty.as_str()
    )
}

/// Statements enforcing a script's declared `nusage-input` contract for in-process Nu callers (`calls.rs` nested calls and `shim.rs` generated modules).
///
/// Returns `(preamble_stmts, input_var_name)` where `input_var_name` is `"__nusage_in"` when input enforcement ran, or `"in"` when Nu's own `def` signature already suffices.
pub(crate) fn input_stmts(
    command: &Command,
    runner: &SchemaRunner,
) -> Result<(Vec<Stmt>, &'static str), SyntaxError> {
    let Some(input) = command.input.as_ref() else {
        return Ok((Vec::new(), "in"));
    };
    if let Some(schema) = input.schema.as_deref() {
        let lines = input.framing == Framing::Jsonl;
        let check = runner.check_expr("__nusage_in_val", schema, lines, false, "nuon", "input");
        let checked_expr = format!("({check} | from nuon)");
        let body = if input.required {
            checked_expr
        } else {
            format!("(if $__nusage_in_val == null {{ null }} else {{ {checked_expr} }})")
        };
        let stmts = vec![
            Stmt::Let {
                name: Ident::new("__nusage_in_val")?,
                value: Expr::Var(Ident::new("in")?),
            },
            Stmt::Let {
                name: Ident::new("__nusage_in")?,
                value: Expr::Raw(body),
            },
        ];
        return Ok((stmts, "__nusage_in"));
    }
    let input_ty = command.input_type();
    if multi_record_oneof_arms(&input_ty).is_some() {
        let check = check_nu_type_expr("__nusage_in_val", &input_ty, "input");
        let stmts = vec![
            Stmt::Let {
                name: Ident::new("__nusage_in_val")?,
                value: Expr::Var(Ident::new("in")?),
            },
            Stmt::Let {
                name: Ident::new("__nusage_in")?,
                value: Expr::Raw(check),
            },
        ];
        return Ok((stmts, "__nusage_in"));
    }
    Ok((Vec::new(), "in"))
}

/// Statements wrapping `run_expr` (executed once) with output contract enforcement, process-boundary wire serialization, and `#NUSAGE nusage-error` `Ok`/`Err`/`Defect` handling.
pub(crate) fn output_stmts(
    command: &Command,
    run_expr: Expr,
    mode: BoundaryMode,
    selected: Option<&OutputContract>,
    runner: &SchemaRunner,
) -> Result<Vec<Stmt>, SyntaxError> {
    if command.has_errors() {
        let ok_expr = match mode {
            BoundaryMode::Process => match selected {
                Some(contract) => enforce_value_expr(contract, "__nusage_ok_raw", mode, runner),
                None => "$__nusage_ok_raw".to_string(),
            },
            BoundaryMode::InProcess => {
                in_process_dispatch_expr(command, "__nusage_ok_raw", runner)?
            }
        };
        let err_uses_nuon = matches!(mode, BoundaryMode::Process)
            && selected.is_some_and(|c| c.wire_format() == Some(("nuon", false)));
        let result_expr =
            enforce_result_expr(&command.errors, &ok_expr, mode, err_uses_nuon, runner);
        return Ok(vec![
            Stmt::Let {
                name: Ident::new("__nusage_raw")?,
                value: Expr::Group(Box::new(run_expr)),
            },
            Stmt::Pipeline(vec![Expr::Raw(result_expr)]),
        ]);
    }

    match mode {
        BoundaryMode::Process => {
            let Some(contract) = selected else {
                return Ok(vec![Stmt::Pipeline(vec![run_expr])]);
            };
            if contract.ty.is_none()
                && contract.schema.is_none()
                && contract.wire_format().is_none()
            {
                return Ok(vec![Stmt::Pipeline(vec![run_expr])]);
            }
            let enforced = enforce_value_expr(contract, "__nusage_raw", mode, runner);
            Ok(vec![
                Stmt::Let {
                    name: Ident::new("__nusage_raw")?,
                    value: Expr::Group(Box::new(run_expr)),
                },
                Stmt::Pipeline(vec![Expr::Raw(enforced)]),
            ])
        }
        BoundaryMode::InProcess => {
            let contracts = command.all_output_contracts().map_err(SyntaxError)?;
            let needs_check = contracts
                .iter()
                .any(|c| c.ty.is_some() || c.schema.is_some());
            if !needs_check {
                return Ok(vec![Stmt::Pipeline(vec![run_expr])]);
            }
            // Fast, clean generated code when there is a single always-active annotated output
            // without a schema and without pre-encoded wire text decoding.
            if contracts.len() == 1
                && (contracts[0].default
                    || (contracts[0].select.is_none() && command.usage.select.is_none()))
            {
                let contract = &contracts[0];
                if contract.schema.is_none()
                    && let Some(ty) = &contract.ty
                    && (contract.wire_format().is_none() || contract.accepts_string())
                    && multi_record_oneof_arms(ty).is_none()
                {
                    if ty.as_str() == "any" {
                        return Ok(vec![Stmt::Pipeline(vec![run_expr])]);
                    }
                    let printed_run = nusage_nu::print(&nusage_nu::Module {
                        preamble: vec![Stmt::Pipeline(vec![run_expr])],
                        items: Vec::new(),
                    });
                    let trimmed = printed_run.trim();
                    return Ok(vec![
                        Stmt::Pipeline(vec![Expr::Raw(format!(
                            "let __nusage_out: {} = ({trimmed})",
                            ty.as_str()
                        ))]),
                        Stmt::Pipeline(vec![Expr::Var(Ident::new("__nusage_out")?)]),
                    ]);
                }
            }
            let dispatch = in_process_dispatch_expr(command, "__nusage_raw", runner)?;
            Ok(vec![
                Stmt::Let {
                    name: Ident::new("__nusage_raw")?,
                    value: Expr::Group(Box::new(run_expr)),
                },
                Stmt::Pipeline(vec![Expr::Raw(dispatch)]),
            ])
        }
    }
}

/// Dispatch `$val_var` to the active `OutputContract` for an in-process Nu call based on `$usage.flags`.
fn in_process_dispatch_expr(
    command: &Command,
    val_var: &str,
    runner: &SchemaRunner,
) -> Result<String, SyntaxError> {
    let contracts = command.all_output_contracts().map_err(SyntaxError)?;
    if contracts.is_empty() {
        return Ok(format!("${val_var}"));
    }
    if contracts.len() == 1
        && (contracts[0].default
            || (contracts[0].select.is_none() && command.usage.select.is_none()))
    {
        return Ok(enforce_value_expr(
            &contracts[0],
            val_var,
            BoundaryMode::InProcess,
            runner,
        ));
    }

    let flag_key_for = |selector: &str| -> Option<String> {
        let name = selector.trim_start_matches('-');
        command
            .flags
            .iter()
            .find(|f| {
                f.long.as_deref() == Some(name)
                    || (name.chars().count() == 1 && f.short == name.chars().next())
            })
            .map(|f| f.key.clone())
    };
    let cmd_select_key = command.usage.select.as_deref().and_then(flag_key_for);

    // Explicit per-output switches take precedence over the command-wide selector flag, matching `Command::selected_output`.
    let mut branches: Vec<(String, String)> = Vec::new();
    for contract in &contracts {
        if let Some(switch) = contract.select.as_deref()
            && let Some(key) = flag_key_for(switch)
        {
            let cond = format!("($usage.flags.{key}? | default false)");
            let body = enforce_value_expr(contract, val_var, BoundaryMode::InProcess, runner);
            branches.push((cond, body));
        }
    }
    if let Some(key) = &cmd_select_key {
        for contract in &contracts {
            if contract.select.is_some() {
                continue;
            }
            let name_lit = nu_string_literal(&contract.name);
            let cond = format!("(($usage.flags.{key}? | default \"\") == {name_lit})");
            let body = enforce_value_expr(contract, val_var, BoundaryMode::InProcess, runner);
            branches.push((cond, body));
        }
    }
    let default_body = match contracts.iter().find(|c| c.default) {
        Some(default_contract) => {
            enforce_value_expr(default_contract, val_var, BoundaryMode::InProcess, runner)
        }
        None => format!("${val_var}"),
    };
    if branches.is_empty() {
        return Ok(default_body);
    }
    let mut expr = String::new();
    for (idx, (cond, body)) in branches.into_iter().enumerate() {
        if idx == 0 {
            expr.push_str(&format!("if {cond} {{ {body} }}"));
        } else {
            expr.push_str(&format!(" else if {cond} {{ {body} }}"));
        }
    }
    expr.push_str(&format!(" else {{ {default_body} }}"));
    Ok(expr)
}

/// Enforce `contract` on `$val_var` and return the resulting value (in-process) or serialized output (process boundary).
fn enforce_value_expr(
    contract: &OutputContract,
    val_var: &str,
    mode: BoundaryMode,
    runner: &SchemaRunner,
) -> String {
    let wire = contract.wire_format();
    let accepts_string = contract.accepts_string();

    // 1. Schema-backed output (JSON or JSONL).
    if let Some(schema) = contract.schema.as_deref() {
        let lines = contract.framing == Framing::Jsonl;
        return match mode {
            BoundaryMode::InProcess => {
                let native_check =
                    runner.check_expr(val_var, schema, lines, false, "nuon", "output");
                let native_branch = format!("({native_check} | from nuon)");
                if accepts_string {
                    native_branch
                } else {
                    let text_check =
                        runner.check_expr(val_var, schema, lines, true, "nuon", "output");
                    format!(
                        "(if (${val_var} | describe) == \"string\" {{ {text_check} | from nuon }} else {{ {native_branch} }})"
                    )
                }
            }
            BoundaryMode::Process => {
                let native_check =
                    runner.check_expr(val_var, schema, lines, false, "json", "output");
                let native_branch = format!(
                    "let __nusage_emit = {native_check}; if ($__nusage_emit | is-empty) {{ null }} else {{ print -n $__nusage_emit; null }}"
                );
                if accepts_string {
                    format!("(do {{ {native_branch} }})")
                } else {
                    let text_check =
                        runner.check_expr(val_var, schema, lines, true, "none", "output");
                    let emit_pre = emit_preencoded_text_expr(val_var, lines);
                    format!(
                        "(if (${val_var} | describe) == \"string\" {{ let _ = {text_check}; {emit_pre} }} else {{ {native_branch} }})"
                    )
                }
            }
        };
    }

    // 2. Typed output without JSON Schema.
    if let Some(ty) = &contract.ty {
        return match (mode, wire) {
            (BoundaryMode::InProcess, Some((format, objects))) if !accepts_string => {
                let decoded = decode_wire_expr(val_var, format, objects);
                let checked = check_nu_type_expr("__nusage_val", ty, "output");
                format!(
                    "(do {{ let __nusage_val = (if (${val_var} | describe) == \"string\" {{ {decoded} }} else {{ ${val_var} }}); {checked} }})"
                )
            }
            (BoundaryMode::InProcess, _) => check_nu_type_expr(val_var, ty, "output"),
            (BoundaryMode::Process, Some((format, objects))) if !accepts_string => {
                let decoded = decode_wire_expr(val_var, format, objects);
                let checked_pre = check_nu_type_expr("__nusage_dec", ty, "output");
                let emit_pre = emit_preencoded_text_expr(val_var, objects);
                let checked_native = check_nu_type_expr(val_var, ty, "output");
                let emit_native = encode_wire_expr("__nusage_ok", format, objects);
                format!(
                    "(if (${val_var} | describe) == \"string\" {{ let __nusage_dec = ({decoded}); let _ = {checked_pre}; {emit_pre} }} else {{ let __nusage_ok = {checked_native}; {emit_native} }})"
                )
            }
            (BoundaryMode::Process, Some((format, objects))) => {
                let checked_native = check_nu_type_expr(val_var, ty, "output");
                let emit_native = encode_wire_expr("__nusage_ok", format, objects);
                format!("(do {{ let __nusage_ok = {checked_native}; {emit_native} }})")
            }
            (BoundaryMode::Process, None) => check_nu_type_expr(val_var, ty, "output"),
        };
    }

    // 3. Untyped output with a machine-readable wire format (e.g. bare `output "nuon"` or `output "json"`).
    if let (BoundaryMode::Process, Some((format, objects))) = (mode, wire) {
        let emit_native = encode_wire_expr(val_var, format, objects);
        let emit_pre = emit_preencoded_text_expr(val_var, objects);
        let is_already_encoded = already_encoded_check_expr(val_var, format, objects);
        return format!(
            "(if ${val_var} == null {{ null }} else if (${val_var} | describe) == \"string\" {{ if {is_already_encoded} {{ {emit_pre} }} else {{ {emit_native} }} }} else {{ {emit_native} }})"
        );
    }

    // 4. Untyped display output or in-process untyped output.
    format!("${val_var}")
}

/// Enforce `#NUSAGE nusage-error` Result record structure, `Ok` value contract, and declared `Err` variant tags + payloads + schemas, mapping `Err` to stderr + exit 3 at process boundaries.
fn enforce_result_expr(
    variants: &[ErrorVariant],
    ok_expr: &str,
    mode: BoundaryMode,
    err_uses_nuon: bool,
    runner: &SchemaRunner,
) -> String {
    let ok_branch = match mode {
        BoundaryMode::InProcess => {
            format!(
                "let __nusage_ok_raw = $__nusage_raw.value; let __nusage_ok = {ok_expr}; {{_tag: \"Ok\", value: $__nusage_ok}}"
            )
        }
        BoundaryMode::Process => {
            format!("let __nusage_ok_raw = $__nusage_raw.value; {ok_expr}")
        }
    };

    let mut err_branches = String::new();
    for (idx, variant) in variants.iter().enumerate() {
        let tag_lit = nu_string_literal(&variant.tag);
        let check_data = check_nu_type_expr("__nusage_err_raw", &variant.payload_type, "error");
        let schema_step = if let Some(schema) = variant
            .structured
            .as_ref()
            .and_then(|s| s.schema.as_deref())
        {
            let lines = variant
                .structured
                .as_ref()
                .is_some_and(|s| s.framing == Framing::Jsonl);
            let emit = match mode {
                BoundaryMode::InProcess => "none",
                BoundaryMode::Process => "json",
            };
            let check = runner.check_expr("__nusage_err_data", schema, lines, false, emit, "error");
            Some(check)
        } else {
            None
        };
        let arm_body = match (mode, schema_step) {
            (BoundaryMode::InProcess, Some(check)) => format!(
                "let __nusage_err_raw = $__nusage_err.data; let __nusage_err_data = {check_data}; let _ = {check}; {{_tag: \"Err\", error: {{_tag: $__nusage_err._tag, data: $__nusage_err_data}}}}"
            ),
            (BoundaryMode::InProcess, None) => format!(
                "let __nusage_err_raw = $__nusage_err.data; let __nusage_err_data = {check_data}; {{_tag: \"Err\", error: {{_tag: $__nusage_err._tag, data: $__nusage_err_data}}}}"
            ),
            (BoundaryMode::Process, Some(check)) => {
                let is_jsonl = variant
                    .structured
                    .as_ref()
                    .is_some_and(|s| s.framing == Framing::Jsonl);
                let data_json = if is_jsonl {
                    "(\"[\" + ($__nusage_err_json | lines | where { ($in | str trim | is-not-empty) } | str join \",\") + \"]\")"
                } else {
                    "$__nusage_err_json"
                };
                format!(
                    "let __nusage_err_raw = $__nusage_err.data; let __nusage_err_data = {check_data}; let __nusage_err_json = ({check} | str trim); let __nusage_err_line = (\"{{\\\"_tag\\\":\\\"Err\\\",\\\"error\\\":{{\\\"_tag\\\":\" + ($__nusage_err._tag | to json --raw) + \",\\\"data\\\":\" + {data_json} + \"}}}}\"); print --stderr $__nusage_err_line; exit {TYPED_ERROR_EXIT_CODE}"
                )
            }
            (BoundaryMode::Process, None) => {
                let encode = if err_uses_nuon {
                    "to nuon"
                } else {
                    "to json --raw"
                };
                format!(
                    "let __nusage_err_raw = $__nusage_err.data; let __nusage_err_data = {check_data}; print --stderr ({{_tag: \"Err\", error: {{_tag: $__nusage_err._tag, data: $__nusage_err_data}}}} | {encode}); exit {TYPED_ERROR_EXIT_CODE}"
                )
            }
        };
        if idx == 0 {
            err_branches.push_str(&format!(
                "if $__nusage_err._tag == {tag_lit} {{ {arm_body} }}"
            ));
        } else {
            err_branches.push_str(&format!(
                " else if $__nusage_err._tag == {tag_lit} {{ {arm_body} }}"
            ));
        }
    }
    err_branches.push_str(
        " else { error make --unspanned {msg: $\"nusage-error defect: undeclared error tag ($__nusage_err._tag)\"} }",
    );

    format!(
        "(do {{ \
            if (not (($__nusage_raw | describe) | str starts-with \"record\")) or (\"_tag\" not-in $__nusage_raw) {{ \
                error make --unspanned {{msg: $\"nusage-error defect: expected Result record with _tag Ok or Err, got ($__nusage_raw | describe)\"}} \
            }}; \
            if $__nusage_raw._tag == \"Ok\" {{ \
                if \"value\" not-in $__nusage_raw {{ \
                    error make --unspanned {{msg: \"nusage-error defect: Ok record missing value field\"}} \
                }}; \
                {ok_branch} \
            }} else if $__nusage_raw._tag == \"Err\" {{ \
                if \"error\" not-in $__nusage_raw {{ \
                    error make --unspanned {{msg: \"nusage-error defect: Err record missing error field\"}} \
                }}; \
                let __nusage_err = $__nusage_raw.error; \
                if (not (($__nusage_err | describe) | str starts-with \"record\")) or (\"_tag\" not-in $__nusage_err) or (\"data\" not-in $__nusage_err) {{ \
                    error make --unspanned {{msg: $\"nusage-error defect: Err.error must be record<_tag, data>, got ($__nusage_err | describe)\"}} \
                }}; \
                if ($__nusage_err._tag | describe) != \"string\" {{ \
                    error make --unspanned {{msg: $\"nusage-error defect: Err.error._tag must be string, got ($__nusage_err._tag | describe)\"}} \
                }}; \
                {err_branches} \
            }} else {{ \
                error make --unspanned {{msg: $\"nusage-error defect: unexpected Result _tag ($__nusage_raw._tag)\"}} \
            }} \
        }})"
    )
}

fn decode_wire_expr(val_var: &str, format: &str, objects: bool) -> String {
    match (format, objects) {
        ("json", true) => format!("${val_var} | from json --strict --objects"),
        ("json", false) => format!("${val_var} | from json --strict"),
        ("nuon", _) => format!("${val_var} | from nuon"),
        (other, _) => format!("${val_var} | from {other}"),
    }
}

fn encode_wire_expr(val_var: &str, format: &str, objects: bool) -> String {
    match (format, objects) {
        ("nuon", _) => format!("${val_var} | to nuon"),
        ("json", false) => format!("${val_var} | to json --raw"),
        ("json", true) => format!(
            "if (${val_var} | is-empty) {{ null }} else {{ ${val_var} | each --keep-empty {{ to json --raw }} | str join (char nl) }}"
        ),
        (other, _) => format!(
            "let __nusage_txt = (${val_var} | to {other}); if ($__nusage_txt | str ends-with (char nl)) {{ print -n $__nusage_txt; null }} else {{ $__nusage_txt }}"
        ),
    }
}

fn emit_preencoded_text_expr(val_var: &str, is_jsonl: bool) -> String {
    if is_jsonl {
        format!(
            "if (${val_var} | is-empty) {{ null }} else if (${val_var} | str ends-with (char nl)) {{ print -n ${val_var}; null }} else {{ ${val_var} }}"
        )
    } else {
        format!(
            "if (${val_var} | str ends-with (char nl)) {{ print -n ${val_var}; null }} else {{ ${val_var} }}"
        )
    }
}

/// For untyped machine-readable outputs (`output "json"`, `output "nuon"`, etc.), detect when a handler already returned pre-encoded text in that format so the boundary does not double-encode it.
fn already_encoded_check_expr(val_var: &str, format: &str, objects: bool) -> String {
    match (format, objects) {
        ("json", true) => {
            format!("(try {{ ${val_var} | from json --strict --objects; true }} catch {{ false }})")
        }
        ("json", false) => {
            format!("(try {{ ${val_var} | from json --strict; true }} catch {{ false }})")
        }
        ("nuon", _) => {
            format!("(try {{ ${val_var} | from nuon; true }} catch {{ false }})")
        }
        ("yaml" | "toml", _) => format!(
            "(try {{ let __p = (${val_var} | from {format}); (($__p | describe) | str starts-with \"record\") or (($__p | describe) | str starts-with \"list\") or (($__p | describe) | str starts-with \"table\") }} catch {{ false }})"
        ),
        ("xml", _) => format!(
            "((${val_var} | str trim | str starts-with \"<\") and (try {{ ${val_var} | from xml; true }} catch {{ false }}))"
        ),
        ("csv" | "tsv", _) => format!(
            "((${val_var} | str contains (char nl)) and (try {{ ${val_var} | from {format}; true }} catch {{ false }}))"
        ),
        _ => "false".to_string(),
    }
}

/// Select the active [`OutputContract`] from a JSON `$usage` binding map (used by `plan --args-json`).
pub(crate) fn select_contract_from_args(
    command: &Command,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<OutputContract>, String> {
    let flags = args.get("flags").and_then(|v| v.as_object());
    let flag_key_for = |selector: &str| -> Option<String> {
        let name = selector.trim_start_matches('-');
        command
            .flags
            .iter()
            .find(|f| {
                f.long.as_deref() == Some(name)
                    || (name.chars().count() == 1 && f.short == name.chars().next())
            })
            .map(|f| f.key.clone())
    };
    if let Some(flags) = flags {
        for output in &command.usage.outputs {
            if let Some(switch) = output.select.as_deref()
                && let Some(key) = flag_key_for(switch)
                && flags.get(&key).and_then(|v| v.as_bool()) == Some(true)
            {
                return command.output_contract(output).map(Some);
            }
        }
        if let Some(select_flag) = command.usage.select.as_deref()
            && let Some(key) = flag_key_for(select_flag)
            && let Some(chosen) = flags.get(&key).and_then(|v| v.as_str())
            && let Some(output) = command.usage.outputs.iter().find(|o| o.name == chosen)
        {
            return command.output_contract(output).map(Some);
        }
    }
    command.default_output_contract()
}

/// Validate a concrete folded return value (from Phase B partial evaluation or constant literal) against a command's declared output contract and `#NUSAGE nusage-error` variants.
pub(crate) fn check_known_output(
    command: &Command,
    contract: Option<&OutputContract>,
    value: &Value,
    line: usize,
) -> Vec<PlanDiagnostic> {
    if command.has_errors() {
        return check_concrete_result_value(command, contract, value, line);
    }
    let Some(contract) = contract else {
        return Vec::new();
    };
    match check_concrete_value_against_contract(value, contract) {
        Ok(()) => Vec::new(),
        Err((code, message)) => vec![PlanDiagnostic {
            level: "error".into(),
            code: code.into(),
            message,
            line,
        }],
    }
}

/// Validate statically collected entrypoint exit returns (`nus check`, `nus lsp`, `nus plan`) against a command's declared output contract(s) and `#NUSAGE nusage-error` variants.
pub(crate) fn check_static_outputs(
    command: &Command,
    active_contract: Option<&OutputContract>,
    exits: &[ExitReturn],
) -> Vec<PlanDiagnostic> {
    let mut diags = Vec::new();
    if exits.is_empty() {
        return diags;
    }

    if command.has_errors() {
        let allowed_ok: Vec<OutputContract> = match active_contract {
            Some(c) => vec![c.clone()],
            None => command.all_output_contracts().unwrap_or_default(),
        };
        let ok_has_untyped = allowed_ok.is_empty()
            || allowed_ok
                .iter()
                .any(|c| c.ty.is_none() && c.schema.is_none());
        for exit in exits {
            if let Some(val) = &exit.literal {
                let effective_ok = if allowed_ok.len() == 1 {
                    Some(&allowed_ok[0])
                } else {
                    None
                };
                diags.extend(check_concrete_result_value(
                    command,
                    effective_ok,
                    val,
                    exit.line,
                ));
                continue;
            }
            if let Some(rl) = &exit.result_literal {
                match rl {
                    ResultLiteral::Malformed { reason } => {
                        diags.push(PlanDiagnostic {
                            level: "error".into(),
                            code: "output_type_mismatch".into(),
                            message: format!(
                                "script declares `nusage-error`, but returns malformed Result: {reason}"
                            ),
                            line: exit.line,
                        });
                    }
                    ResultLiteral::Ok {
                        value_line,
                        value_ty,
                        value_literal,
                    } => {
                        if !ok_has_untyped
                            && let Some((code, msg)) = check_exit_against_contracts(
                                &allowed_ok,
                                value_ty,
                                value_literal.as_ref(),
                            )
                        {
                            diags.push(PlanDiagnostic {
                                level: "error".into(),
                                code: code.into(),
                                message: msg,
                                line: *value_line,
                            });
                        }
                    }
                    ResultLiteral::Err {
                        tag: Some(tag),
                        data_line,
                        data_ty,
                        data_literal,
                    } => {
                        let Some(variant) = command.errors.iter().find(|v| v.tag == *tag) else {
                            diags.push(PlanDiagnostic {
                                level: "error".into(),
                                code: "undeclared_propagated_error".into(),
                                message: format!(
                                    "returned error variant `{tag}` is not declared in `#NUSAGE nusage-error`"
                                ),
                                line: exit.line,
                            });
                            continue;
                        };
                        if let Some(val) = data_literal {
                            if let Err((code, msg)) = check_concrete_error_payload(variant, val) {
                                diags.push(PlanDiagnostic {
                                    level: "error".into(),
                                    code: code.into(),
                                    message: msg,
                                    line: *data_line,
                                });
                            }
                        } else if !nu_type_statically_compatible(
                            data_ty,
                            &variant.payload_type,
                            variant
                                .structured
                                .as_ref()
                                .is_some_and(|s| s.schema.is_some()),
                        ) {
                            diags.push(PlanDiagnostic {
                                level: "error".into(),
                                code: "output_type_mismatch".into(),
                                message: format!(
                                    "error variant `{}` expects payload type `{}`, got `{}`",
                                    variant.tag,
                                    variant.payload_type.as_str(),
                                    data_ty
                                ),
                                line: *data_line,
                            });
                        }
                    }
                    ResultLiteral::Err { tag: None, .. } => {}
                }
                continue;
            }
            // Dynamic expression in a `nusage-error` script: must be compatible with a Result record.
            if !type_can_be_record(&exit.ty) {
                diags.push(PlanDiagnostic {
                    level: "error".into(),
                    code: "output_type_mismatch".into(),
                    message: format!(
                        "script declares `nusage-error` and must return a Result record (`{{_tag: \"Ok\", value: ...}}` or `{{_tag: \"Err\", error: ...}}`), got `{}`",
                        exit.ty
                    ),
                    line: exit.line,
                });
            }
        }
        return diags;
    }

    let allowed: Vec<OutputContract> = match active_contract {
        Some(c) => vec![c.clone()],
        None => command.all_output_contracts().unwrap_or_default(),
    };
    if allowed.is_empty() || allowed.iter().any(|c| c.ty.is_none() && c.schema.is_none()) {
        return diags;
    }

    for exit in exits {
        if let Some((code, message)) =
            check_exit_against_contracts(&allowed, &exit.ty, exit.literal.as_ref())
        {
            diags.push(PlanDiagnostic {
                level: "error".into(),
                code: code.into(),
                message,
                line: exit.line,
            });
        }
    }
    diags
}

fn check_exit_against_contracts(
    contracts: &[OutputContract],
    actual_ty: &Type,
    literal: Option<&Value>,
) -> Option<(&'static str, String)> {
    let mut first_err: Option<(&'static str, String)> = None;
    for contract in contracts {
        let res = if let Some(val) = literal {
            check_concrete_value_against_contract(val, contract)
        } else {
            check_static_type_against_contract(actual_ty, contract)
        };
        match res {
            Ok(()) => return None,
            Err(err) => {
                if first_err.is_none() || contract.default {
                    first_err = Some(err);
                }
            }
        }
    }
    first_err
}

fn check_concrete_result_value(
    command: &Command,
    ok_contract: Option<&OutputContract>,
    value: &Value,
    line: usize,
) -> Vec<PlanDiagnostic> {
    let err_diag = |code: &str, message: String| {
        vec![PlanDiagnostic {
            level: "error".into(),
            code: code.into(),
            message,
            line,
        }]
    };
    let Ok(rec) = value.as_record() else {
        return err_diag(
            "output_type_mismatch",
            format!(
                "script declares `nusage-error` and must return a Result record, got `{}`",
                value.get_type()
            ),
        );
    };
    let Some(tag_val) = rec.get("_tag") else {
        return err_diag(
            "output_type_mismatch",
            "script declares `nusage-error`, but returned record is missing `_tag`".into(),
        );
    };
    let Ok(tag) = tag_val.as_str() else {
        return err_diag(
            "output_type_mismatch",
            format!(
                "Result `_tag` must be a string (`\"Ok\"` or `\"Err\"`), got `{}`",
                tag_val.get_type()
            ),
        );
    };
    match tag {
        "Ok" => {
            let Some(val) = rec.get("value") else {
                return err_diag(
                    "output_type_mismatch",
                    "`Ok` Result record is missing `value` field".into(),
                );
            };
            if let Some(contract) = ok_contract
                && let Err((code, msg)) = check_concrete_value_against_contract(val, contract)
            {
                return err_diag(code, msg);
            }
            Vec::new()
        }
        "Err" => {
            let Some(err_val) = rec.get("error") else {
                return err_diag(
                    "output_type_mismatch",
                    "`Err` Result record is missing `error` field".into(),
                );
            };
            let Ok(err_rec) = err_val.as_record() else {
                return err_diag(
                    "output_type_mismatch",
                    format!(
                        "`Err.error` must be a record `<_tag, data>`, got `{}`",
                        err_val.get_type()
                    ),
                );
            };
            let Some(err_tag) = err_rec.get("_tag").and_then(|v| v.as_str().ok()) else {
                return err_diag(
                    "output_type_mismatch",
                    "`Err.error` is missing string `_tag` field".into(),
                );
            };
            let Some(err_data) = err_rec.get("data") else {
                return err_diag(
                    "output_type_mismatch",
                    "`Err.error` is missing `data` field".into(),
                );
            };
            let Some(variant) = command.errors.iter().find(|v| v.tag == err_tag) else {
                return err_diag(
                    "undeclared_propagated_error",
                    format!(
                        "returned error variant `{err_tag}` is not declared in `#NUSAGE nusage-error`"
                    ),
                );
            };
            match check_concrete_error_payload(variant, err_data) {
                Ok(()) => Vec::new(),
                Err((code, msg)) => err_diag(code, msg),
            }
        }
        other => err_diag(
            "output_type_mismatch",
            format!("unexpected Result `_tag` `{other}` (expected `\"Ok\"` or `\"Err\"`)"),
        ),
    }
}

fn check_concrete_error_payload(
    variant: &ErrorVariant,
    data: &Value,
) -> Result<(), (&'static str, String)> {
    let has_schema = variant
        .structured
        .as_ref()
        .is_some_and(|s| s.schema.is_some());
    if !value_matches_nu_type(data, &variant.payload_type, has_schema) {
        return Err((
            "output_type_mismatch",
            format!(
                "error variant `{}` expects payload type `{}`, got `{}`",
                variant.tag,
                variant.payload_type.as_str(),
                data.get_type()
            ),
        ));
    }
    if let Some(structured) = &variant.structured
        && let Some(schema) = structured.schema.as_deref()
    {
        let lines = structured.framing == Framing::Jsonl;
        if let Err(Ok(why)) = crate::validate::validate_nu_value(data, schema, lines) {
            return Err((
                "output_schema_mismatch",
                format!(
                    "error variant `{}` payload does not match declared schema: {why}",
                    variant.tag
                ),
            ));
        }
    }
    Ok(())
}

fn check_concrete_value_against_contract(
    value: &Value,
    contract: &OutputContract,
) -> Result<(), (&'static str, String)> {
    let wire = contract.wire_format();
    let accepts_string = contract.accepts_string();

    if let Some(schema) = contract.schema.as_deref() {
        let lines = contract.framing == Framing::Jsonl;
        if !accepts_string && let Value::String { val: text, .. } = value {
            return match crate::validate::validate_json_text(text, schema, lines) {
                Ok(_) => Ok(()),
                Err(Ok(why)) => Err((
                    "output_schema_mismatch",
                    format!(
                        "output `{}` does not match declared schema: {why}",
                        contract.name
                    ),
                )),
                Err(Err(_)) => Ok(()),
            };
        }
        return match crate::validate::validate_nu_value(value, schema, lines) {
            Ok(_) => Ok(()),
            Err(Ok(why)) => Err((
                "output_schema_mismatch",
                format!(
                    "output `{}` does not match declared schema: {why}",
                    contract.name
                ),
            )),
            Err(Err(_)) => Ok(()),
        };
    }

    let Some(ty) = &contract.ty else {
        return Ok(());
    };
    if !accepts_string
        && let Some((format, objects)) = wire
        && let Value::String { val: text, .. } = value
    {
        let decoded = match (format, objects) {
            ("nuon", _) => nuon::from_nuon(text, None).map_err(|e| e.to_string()),
            ("json", false) => serde_json::from_str::<serde_json::Value>(text)
                .map(|j| nusage_plugin::value::from_json(j, nu_protocol::Span::unknown()))
                .map_err(|e| e.to_string()),
            ("json", true) => text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line)
                        .map(|j| nusage_plugin::value::from_json(j, nu_protocol::Span::unknown()))
                        .map_err(|e| e.to_string())
                })
                .collect::<Result<Vec<_>, _>>()
                .map(|rows| Value::list(rows, nu_protocol::Span::unknown())),
            _ => return Ok(()),
        };
        let decoded = match decoded {
            Ok(v) => v,
            Err(why) => {
                return Err((
                    "output_type_mismatch",
                    format!(
                        "output `{}` declares `{}` ({format}), but returned string failed to decode: {why}",
                        contract.name,
                        ty.as_str()
                    ),
                ));
            }
        };
        if !value_matches_nu_type(&decoded, ty, false) {
            return Err((
                "output_type_mismatch",
                format!(
                    "output `{}` declares `{}`, got `{}`",
                    contract.name,
                    ty.as_str(),
                    decoded.get_type()
                ),
            ));
        }
        return Ok(());
    }

    if !value_matches_nu_type(value, ty, false) {
        return Err((
            "output_type_mismatch",
            format!(
                "output `{}` declares `{}`, got `{}`",
                contract.name,
                ty.as_str(),
                value.get_type()
            ),
        ));
    }
    Ok(())
}

fn nu_type_statically_compatible(
    actual: &Type,
    expected: &NuType,
    schema_number_compat: bool,
) -> bool {
    if let Some(arms) = multi_record_oneof_arms(expected) {
        return arms.iter().any(|arm| {
            nu_type(&NuType(arm.clone()))
                .map(|arm_ty| types_statically_compatible(actual, &arm_ty, schema_number_compat))
                .unwrap_or(true)
        });
    }
    let Ok(parsed) = nu_type(expected) else {
        return true;
    };
    types_statically_compatible(actual, &parsed, schema_number_compat)
}

fn check_static_type_against_contract(
    actual: &Type,
    contract: &OutputContract,
) -> Result<(), (&'static str, String)> {
    let Some(ty) = &contract.ty else {
        return Ok(());
    };
    // Dynamic `string` is allowed when the output has a machine-readable wire format (e.g. `$rec | to json --raw`).
    if *actual == Type::String && contract.wire_format().is_some() && !contract.accepts_string() {
        return Ok(());
    }
    if !nu_type_statically_compatible(actual, ty, contract.schema.is_some()) {
        return Err((
            "output_type_mismatch",
            format!(
                "output `{}` declares `{}`, got `{}`",
                contract.name,
                ty.as_str(),
                actual
            ),
        ));
    }
    Ok(())
}

fn type_can_be_record(ty: &Type) -> bool {
    match ty {
        Type::Any | Type::Custom(_) | Type::Record(_) => true,
        Type::OneOf(members) => members.iter().any(type_can_be_record),
        _ => false,
    }
}

fn type_is_nullable(ty: &Type) -> bool {
    match ty {
        Type::Any | Type::Nothing => true,
        Type::OneOf(members) => members.iter().any(type_is_nullable),
        _ => false,
    }
}

/// Accurate value-to-Nu-type check that handles multi-record `oneof` unions without Nu 0.117.0's collapse.
pub(crate) fn value_matches_nu_type(
    value: &Value,
    expected: &NuType,
    schema_number_compat: bool,
) -> bool {
    if let Some(arms) = multi_record_oneof_arms(expected) {
        return arms.iter().any(|arm| {
            let arm_ty = NuType(arm.clone());
            value_matches_nu_type(value, &arm_ty, schema_number_compat)
        });
    }
    let Ok(ty) = nu_type(expected) else {
        return true;
    };
    value_matches_type(value, &ty, schema_number_compat)
}

fn value_matches_type(value: &Value, expected: &Type, schema_number_compat: bool) -> bool {
    match expected {
        Type::Any | Type::Custom(_) => true,
        Type::Nothing => value.is_nothing(),
        Type::Bool => matches!(value, Value::Bool { .. }),
        Type::Int => matches!(value, Value::Int { .. }),
        Type::Float => {
            matches!(value, Value::Float { .. })
                || (schema_number_compat && matches!(value, Value::Int { .. }))
        }
        Type::Number => matches!(value, Value::Int { .. } | Value::Float { .. }),
        Type::String | Type::Glob => matches!(value, Value::String { .. } | Value::Glob { .. }),
        Type::Date => matches!(value, Value::Date { .. }),
        Type::Duration => matches!(value, Value::Duration { .. }),
        Type::Filesize => matches!(value, Value::Filesize { .. }),
        Type::Binary => matches!(value, Value::Binary { .. }),
        Type::Range => matches!(value, Value::Range { .. }),
        Type::Closure => matches!(value, Value::Closure { .. }),
        Type::CellPath => matches!(value, Value::CellPath { .. }),
        Type::OneOf(members) => members
            .iter()
            .any(|m| value_matches_type(value, m, schema_number_compat)),
        Type::Record(cols) => {
            let Ok(rec) = value.as_record() else {
                return false;
            };
            for (k, col_ty) in cols.iter() {
                match rec.get(k) {
                    Some(v) => {
                        if !value_matches_type(v, col_ty, schema_number_compat) {
                            return false;
                        }
                    }
                    None => {
                        if !(schema_number_compat && type_is_nullable(col_ty)) {
                            return false;
                        }
                    }
                }
            }
            true
        }
        Type::Table(cols) => {
            let Value::List { vals, .. } = value else {
                return false;
            };
            let row_ty = Type::Record(cols.clone());
            vals.iter()
                .all(|row| value_matches_type(row, &row_ty, schema_number_compat))
        }
        Type::List(inner) => {
            let Value::List { vals, .. } = value else {
                return false;
            };
            vals.iter()
                .all(|item| value_matches_type(item, inner, schema_number_compat))
        }
        _ => true,
    }
}

/// Conservative static compatibility between two `nu_protocol::Type`s: returns `false` only when the two types are provably disjoint.
fn types_statically_compatible(actual: &Type, expected: &Type, schema_number_compat: bool) -> bool {
    if matches!(actual, Type::Any | Type::Custom(_))
        || matches!(expected, Type::Any | Type::Custom(_))
    {
        return true;
    }
    if let Type::OneOf(a_members) = actual {
        return a_members
            .iter()
            .any(|m| types_statically_compatible(m, expected, schema_number_compat));
    }
    if let Type::OneOf(e_members) = expected {
        return e_members
            .iter()
            .any(|m| types_statically_compatible(actual, m, schema_number_compat));
    }
    match (actual, expected) {
        (Type::Record(a_cols), Type::Record(e_cols)) => {
            if a_cols.is_empty() || e_cols.is_empty() {
                return true;
            }
            for (ek, ety) in e_cols.iter() {
                match a_cols.iter().find(|(ak, _)| ak == ek) {
                    Some((_, aty)) => {
                        if !types_statically_compatible(aty, ety, schema_number_compat) {
                            return false;
                        }
                    }
                    None => {
                        if !(schema_number_compat && type_is_nullable(ety)) {
                            return false;
                        }
                    }
                }
            }
            true
        }
        (Type::Table(a_cols), Type::Table(e_cols)) => {
            if a_cols.is_empty() || e_cols.is_empty() {
                return true;
            }
            types_statically_compatible(
                &Type::Record(a_cols.clone()),
                &Type::Record(e_cols.clone()),
                schema_number_compat,
            )
        }
        (Type::List(a_inner), Type::Table(e_cols)) => types_statically_compatible(
            a_inner,
            &Type::Record(e_cols.clone()),
            schema_number_compat,
        ),
        (Type::Table(a_cols), Type::List(e_inner)) => types_statically_compatible(
            &Type::Record(a_cols.clone()),
            e_inner,
            schema_number_compat,
        ),
        (Type::List(a_inner), Type::List(e_inner)) => {
            types_statically_compatible(a_inner, e_inner, schema_number_compat)
        }
        (Type::Int, Type::Float) => schema_number_compat,
        (Type::Int | Type::Float, Type::Number) | (Type::Number, Type::Int | Type::Float) => true,
        (Type::String, Type::Glob) | (Type::Glob, Type::String) => true,
        _ => actual == expected,
    }
}
