//! The binary target: one `export def` per command of a binary described by a spec file.
//! The root is `main` and a subcommand carries the binary's name, so `use <bin>.nu *` names them as the binary does.
//! A wrapper is the binary's data form, as `^tool` is its text form: its body builds the binary's argv from its typed parameters, asks for the command's structured output with the spec's own selector words, and decodes it to the type its schema or annotation declares, so its return type is one type the parser checks.
//! The helper that builds the argv ships with the module as Nushell, and a helper runs each shell-backed completer.

use nu_protocol::{Span, Value};
use nusage_model::{
    Command, CommandTree, Completer, Conversion, Decoder, Encoder, ErrorChannel, ErrorMatcher,
    ErrorVariant, Execution, Fill, Framing, Param, ParamKind, ParamUsage, Step, Structured,
    StructuredInput,
};
use nusage_nu::{
    CommandName, Def, Expr, Ident, Infix, Item, Module, Param as NuParam, Params, Stmt,
    SyntaxError, Type, word,
};

use crate::common::{SPEC_COMPLETER, Target, attr_usage_alias, doc_of, nu_params, usage_attrs};

/// The fixed helpers every binary and service module carries.
pub(crate) const HELPERS: &str = include_str!("binary-helpers.nu");
/// The helper that holds a failed decode to the output's schema, carried when a wrapper decodes a JSON document that has one.
pub(crate) const DECODED: &str = include_str!("binary-decoded.nu");
/// Strict schema validation helper carried when a command declaring `nusage-error` validates success or error payloads so schema mismatches always raise `Defect`.
pub(crate) const RESULT_HELPERS: &str = include_str!("result-helpers.nu");
/// Strict stdin schema validation helper carried when a command declares a schema-backed `nusage-input` contract.
pub(crate) const INPUT_HELPERS: &str = include_str!("input-helpers.nu");

pub(crate) fn needs_decoded(tree: &CommandTree) -> bool {
    tree.commands.iter().any(|command| {
        !command.has_errors()
            && command
                .structured
                .as_ref()
                .is_some_and(|s| s.schema.is_some())
    })
}

pub(crate) fn needs_result_helpers(tree: &CommandTree) -> bool {
    tree.commands
        .iter()
        .any(|command| command.has_errors() && command.has_schema())
}

pub(crate) fn needs_input_helpers(tree: &CommandTree) -> bool {
    tree.commands.iter().any(Command::has_input_schema)
}

pub enum CompletionSpec {
    File(String),
    Inline(String),
}

/// Usage completes the words typed in Nu, before the wrapper converts them to the executable's argv.
/// Accept `--in_ value` even for a binary that requires `--in=value`.
/// Keep the original names for selectors and conflicts.
pub fn completion_kdl(spec: &usage::Spec) -> String {
    fn accept_nu_flags(cmd: &mut usage::SpecCommand) {
        let clause = cmd.clause.iter_mut().flat_map(|clause| &mut clause.flags);
        for flag in cmd.flags.iter_mut().chain(clause) {
            flag.require_equals = false;
            let long = crate::common::nu_flag_name(flag);
            if !flag.long.is_empty() && !flag.long.contains(&long) {
                flag.long.push(long.clone());
                flag.hidden_aliases.push(long);
            }
        }
        for child in cmd.subcommands.values_mut() {
            accept_nu_flags(child);
        }
    }
    let mut spec = spec.clone();
    accept_nu_flags(&mut spec.cmd);
    spec.to_string()
}

pub fn needs_spec(tree: &CommandTree) -> bool {
    tree.commands.iter().any(|command| {
        command
            .positionals
            .iter()
            .chain(command.flags.iter())
            .any(|param| param.completer == Some(Completer::Spec))
    })
}

/// The module for a binary: the helpers, the completer when a parameter wants one, then a wrapper per command.
pub fn module(tree: &CommandTree, spec: Option<CompletionSpec>) -> Result<Module, SyntaxError> {
    let mut items = vec![Item::Verbatim(HELPERS.to_string())];
    if let Some(spec) = spec {
        items.push(Item::Verbatim(spec_completer(&tree.bin, spec)));
    }
    if needs_decoded(tree) {
        items.push(Item::Verbatim(DECODED.to_string()));
    }
    if needs_result_helpers(tree) {
        items.push(Item::Verbatim(RESULT_HELPERS.to_string()));
    }
    if needs_input_helpers(tree) {
        items.push(Item::Verbatim(INPUT_HELPERS.to_string()));
    }
    for command in &tree.commands {
        let def = wrapper(tree, command)
            .map_err(|err| SyntaxError(format!("`{} {}`: {err}", tree.bin, command.path)))?;
        items.push(Item::Def(def));
    }
    Ok(Module {
        preamble: vec![attr_usage_alias()?],
        items,
    })
}

/// Bind the binary and its Usage spec to Nu's parameter completer.
pub(crate) fn spec_completer(bin: &str, spec: CompletionSpec) -> String {
    let (source, args) = match spec {
        CompletionSpec::File(name) => (
            format!("(path self | path dirname | path join {})", word(&name)),
            "$spec",
        ),
        // Feed stdin, since a spec can exceed the OS limit for one argument.
        CompletionSpec::Inline(kdl) => (word(&kdl), r#""-" $spec"#),
    };
    format!(
        r#"{candidates}
def "{SPEC_COMPLETER}" [place: record, buffer: string] {{
    const spec = {source}
    nus candidates $place $buffer {bin} {args}
}}
"#,
        candidates = include_str!("binary-complete.nu"),
        bin = word(bin),
    )
}

fn wrapper(tree: &CommandTree, command: &Command) -> Result<Def, SyntaxError> {
    if command.execution != Execution::External {
        return Err(SyntaxError(format!(
            "`{}` is a script; the binary target only wraps binaries",
            command.path
        )));
    }
    let name = if command.path.is_root() {
        "main".to_string()
    } else {
        format!("{} {}", tree.bin, command.path)
    };
    let (params, argv) = params_and_argv(command, Target::Binary)?;
    let io = match (command.input.as_ref(), command.result_type()) {
        (Some(_), Some(output)) => Some((
            Type::new(command.input_type().as_str())?,
            Type::new(output.as_str())?,
        )),
        (Some(_), None) => Some((
            Type::new(command.input_type().as_str())?,
            Type::new("string")?,
        )),
        (None, Some(output)) => Some((Type::new("nothing")?, Type::new(output.as_str())?)),
        (None, None) => None,
    };

    // `^demo status --format json ...(nus argv [$a ...$rest] {--flag: $flag})`: the
    // selector words come first, so a `--` the caller passes still comes after them.
    let prefix_args: Vec<Expr> = command
        .path
        .words()
        .iter()
        .chain(
            command
                .structured
                .iter()
                .flat_map(|structured| structured.args.iter()),
        )
        .map(|w| Expr::Str(w.clone()))
        .collect();

    let (prelude_stmts, run_expr, run_with_complete) = if let Some(input) = &command.input {
        build_input_invocation(&tree.bin, &prefix_args, argv, input)?
    } else {
        let mut args = prefix_args;
        args.push(Expr::Spread(Box::new(argv)));
        let run = Expr::External {
            name: tree.bin.clone(),
            args,
        };
        let complete = Expr::Group(Box::new(Expr::Pipeline(vec![
            run.clone(),
            call("complete", vec![])?,
        ])));
        (Vec::new(), run, complete)
    };

    // When `nusage-error` variants are declared, capture process exit status and streams so
    // exit 0 becomes `Ok`, declared exit codes become `Err`, and any undeclared code or schema
    // mismatch raises a `Defect` (`error make`).
    let mut body = crate::binding::clause_checks(command)?;
    body.extend(prelude_stmts);
    if command.has_errors() {
        let ran = Ident::new("ran")?;
        let stdout_cell = Expr::Cell {
            var: ran.clone(),
            path: vec!["stdout".into()],
        };
        let stderr_cell = Expr::Cell {
            var: ran.clone(),
            path: vec!["stderr".into()],
        };
        let mut arms = Vec::with_capacity(command.errors.len() + 2);
        let ok_val = ok_value_expr(stdout_cell.clone(), command.structured.as_ref())?;
        arms.push(("0".to_string(), ok_record(ok_val)));

        for variant in &command.errors {
            let Some(ErrorMatcher::ExitCode { code, channel }) = &variant.matcher else {
                return Err(SyntaxError(format!(
                    "binary error `{}` requires an exit code matcher",
                    variant.tag
                )));
            };
            let data = match channel {
                ErrorChannel::None => Expr::Raw("null".into()),
                ErrorChannel::Stdout => err_value_expr(stdout_cell.clone(), variant)?,
                ErrorChannel::Stderr => err_value_expr(stderr_cell.clone(), variant)?,
            };
            arms.push((code.to_string(), err_record(&variant.tag, data)));
        }

        let label = escape_nu_interp(&name);
        arms.push((
            "$code".to_string(),
            defect_expr(&format!(
                r#"$"({label}) exited with undeclared code ($code)\n($ran.stderr | str trim)""#
            ))?,
        ));

        body.push(Stmt::Let {
            name: ran.clone(),
            value: run_with_complete,
        });
        body.push(Stmt::Pipeline(vec![Expr::Match {
            scrutinee: Box::new(Expr::Cell {
                var: ran,
                path: vec!["exit_code".into()],
            }),
            arms,
        }]));
    } else {
        // Then `| from json | into datetime at` for a structured output. An output with a
        // schema is decoded by `nus decoded`, which holds the output to the schema when
        // decoding fails, line by line for JSON lines.
        match &command.structured {
            Some(structured) if structured.schema.is_some() => {
                let schema: serde_json::Value =
                    serde_json::from_str(structured.schema.as_deref().unwrap_or_default())
                        .map_err(|err| SyntaxError(format!("the output's schema: {err}")))?;
                let text = Ident::new("text")?;
                let mut args = vec![
                    Expr::Var(text.clone()),
                    Expr::Str(schema.to_string()),
                    Expr::Closure(Box::new(Expr::Pipeline(decode_stages(structured)?))),
                ];
                if structured.framing == Framing::Jsonl {
                    args.push(Expr::Str("--lines".into()));
                }
                body.push(Stmt::Let {
                    name: text,
                    value: run_expr,
                });
                body.push(Stmt::Pipeline(vec![call("nus decoded", args)?]));
            }
            Some(structured) => {
                if command.input.is_some() {
                    let out = Ident::new("__nusage_out")?;
                    body.push(Stmt::Let {
                        name: out.clone(),
                        value: run_expr,
                    });
                    let mut stages = vec![Expr::Var(out)];
                    stages.extend(decode_stages(structured)?);
                    body.push(Stmt::Pipeline(stages));
                } else {
                    let mut stages = vec![run_expr];
                    stages.extend(decode_stages(structured)?);
                    body.push(Stmt::Pipeline(stages));
                }
            }
            None => body.push(Stmt::Pipeline(vec![run_expr])),
        }
    }
    Ok(Def {
        export: true,
        doc: doc_of(command),
        attrs: usage_attrs(command)?,
        name: CommandName::new(name)?,
        params: Params::new(params)?,
        io,
        body,
    })
}

/// Build prelude statements and execution expressions (`run_expr`, `run_with_complete`) for a binary command declaring `nusage-input`: captures `$in`, enforces `replaces` mutual exclusion, appends `via` words when stdin is supplied, encodes/validates stdin, and pipes it to `^bin`.
fn build_input_invocation(
    bin: &str,
    prefix_args: &[Expr],
    argv_expr: Expr,
    input: &StructuredInput,
) -> Result<(Vec<Stmt>, Expr, Expr), SyntaxError> {
    let in_var = Ident::new("__nusage_in")?;
    let argv_var = Ident::new("__nusage_argv")?;
    let doc_var = Ident::new("__nusage_doc")?;
    let nothing = || Expr::Literal(Value::nothing(Span::unknown()));
    let has_in = Expr::Infix {
        lhs: Box::new(Expr::Var(in_var.clone())),
        op: Infix::Ne,
        rhs: Box::new(nothing()),
    };

    let mut prelude = vec![Stmt::Let {
        name: in_var.clone(),
        value: Expr::Var(Ident::new("in")?),
    }];

    if let Some(rep) = &input.replaces {
        let rep_var = Ident::new(&rep.var)?;
        let both_present = Expr::Group(Box::new(Expr::Infix {
            lhs: Box::new(has_in.clone()),
            op: Infix::And,
            rhs: Box::new(Expr::Infix {
                lhs: Box::new(Expr::Var(rep_var)),
                op: Infix::Ne,
                rhs: Box::new(nothing()),
            }),
        }));
        let msg = serde_json::to_string(&format!(
            "cannot supply both pipeline input and `{}`",
            rep.spec_ref
        ))
        .unwrap_or_else(|_| "\"cannot supply both pipeline input and replaced argument\"".into());
        prelude.push(Stmt::Pipeline(vec![Expr::If {
            cond: Box::new(both_present),
            then: Box::new(defect_expr(&msg)?),
            otherwise: Box::new(nothing()),
        }]));
    }

    prelude.push(Stmt::Let {
        name: argv_var.clone(),
        value: Expr::Group(Box::new(argv_expr)),
    });

    if !input.via.is_empty() {
        let via_list = Expr::List(input.via.iter().cloned().map(Expr::Str).collect());
        let appended = Expr::Pipeline(vec![
            Expr::Var(argv_var.clone()),
            call("append", vec![via_list])?,
        ]);
        let updated_argv = if input.required {
            Expr::Group(Box::new(appended))
        } else {
            Expr::If {
                cond: Box::new(has_in.clone()),
                then: Box::new(appended),
                otherwise: Box::new(Expr::Var(argv_var.clone())),
            }
        };
        prelude.push(Stmt::Let {
            name: argv_var.clone(),
            value: updated_argv,
        });
    }

    let mut call_args = prefix_args.to_vec();
    call_args.push(Expr::Spread(Box::new(Expr::Var(argv_var))));
    let ext = Expr::External {
        name: bin.to_string(),
        args: call_args,
    };
    let encoded_expr = encode_input_expr(Expr::Var(in_var), input)?;

    if input.required {
        prelude.push(Stmt::Let {
            name: doc_var.clone(),
            value: encoded_expr,
        });
        let run_expr = Expr::Group(Box::new(Expr::Pipeline(vec![
            Expr::Var(doc_var.clone()),
            ext.clone(),
        ])));
        let run_complete = Expr::Group(Box::new(Expr::Pipeline(vec![
            Expr::Var(doc_var),
            ext,
            call("complete", vec![])?,
        ])));
        Ok((prelude, run_expr, run_complete))
    } else {
        let then_run = Expr::Block(vec![
            Stmt::Let {
                name: doc_var.clone(),
                value: encoded_expr.clone(),
            },
            Stmt::Pipeline(vec![Expr::Var(doc_var.clone()), ext.clone()]),
        ]);
        let then_complete = Expr::Block(vec![
            Stmt::Let {
                name: doc_var.clone(),
                value: encoded_expr,
            },
            Stmt::Pipeline(vec![
                Expr::Var(doc_var),
                ext.clone(),
                call("complete", vec![])?,
            ]),
        ]);
        let run_expr = Expr::If {
            cond: Box::new(has_in.clone()),
            then: Box::new(then_run),
            otherwise: Box::new(ext.clone()),
        };
        let run_complete = Expr::If {
            cond: Box::new(has_in),
            then: Box::new(then_complete),
            otherwise: Box::new(Expr::Pipeline(vec![ext, call("complete", vec![])?])),
        };
        Ok((prelude, run_expr, run_complete))
    }
}

/// Encode a Nushell value expression into stdin text per `input.encoder`, enforcing strict JSON Schema validation when `input.schema` is declared.
fn encode_input_expr(val: Expr, input: &StructuredInput) -> Result<Expr, SyntaxError> {
    let raw_doc = match &input.encoder {
        Encoder::To { format, lines } if format == "json" && *lines => {
            Expr::Group(Box::new(Expr::Pipeline(vec![
                val,
                call(
                    "each",
                    vec![Expr::Closure(Box::new(Expr::Infix {
                        lhs: Box::new(Expr::Group(Box::new(Expr::Pipeline(vec![
                            Expr::Var(Ident::new("in")?),
                            call("to json", vec![Expr::Str("--raw".into())])?,
                        ])))),
                        op: Infix::Add,
                        rhs: Box::new(Expr::Raw("(char nl)".into())),
                    }))],
                )?,
                call("str join", vec![])?,
            ])))
        }
        Encoder::To { format, .. } if format == "json" => {
            Expr::Group(Box::new(Expr::Pipeline(vec![
                val,
                call("to json", vec![Expr::Str("--raw".into())])?,
            ])))
        }
        Encoder::To { format, .. } => Expr::Group(Box::new(Expr::Pipeline(vec![
            val,
            call(&format!("to {format}"), vec![])?,
        ]))),
        Encoder::Pipeline(pipeline) => Expr::Group(Box::new(Expr::Pipeline(vec![
            val,
            Expr::Raw(pipeline.clone()),
        ]))),
        Encoder::Raw => Expr::Group(Box::new(Expr::Pipeline(vec![
            val,
            call("into string", vec![])?,
        ]))),
    };
    if let Some(schema_text) = &input.schema {
        let schema: serde_json::Value = serde_json::from_str(schema_text)
            .map_err(|err| SyntaxError(format!("the input's schema: {err}")))?;
        let mut args = vec![raw_doc, Expr::Str(schema.to_string())];
        if input.framing == Framing::Jsonl {
            args.push(Expr::Str("--lines".into()));
        }
        Ok(Expr::Group(Box::new(call("nus encoded-strict", args)?)))
    } else {
        Ok(raw_doc)
    }
}

/// A wrapper's parameters, and the argv they make: `nus argv [$a ...$rest] {--flag: $flag}`.
/// A `def` has one rest parameter; a command declaring several variadic positionals, as usage allows (`[ARGS]...` and `[-- MORE]...`), gets the first, which takes every remaining word anyway, since the command parses them.
pub(crate) fn params_and_argv(
    command: &Command,
    target: Target,
) -> Result<(Vec<NuParam>, Expr), SyntaxError> {
    let mut rest_seen = false;
    let positionals: Vec<&Param> = command
        .positionals
        .iter()
        .filter(|param| {
            if param.kind != ParamKind::Rest {
                return true;
            }
            !std::mem::replace(&mut rest_seen, true)
        })
        .collect();
    let mut params = positionals
        .iter()
        .copied()
        .chain(command.flags.iter())
        .filter(|param| !param.clause)
        .map(|param| nu_params(param, target))
        .collect::<Result<Vec<_>, _>>()?
        .concat();
    if let Some(rows) = crate::binding::clause_param(command)? {
        params.insert(0, rows);
    }
    // The binary stops parsing its own flags at a forwarding boundary. Keep
    // the suffix intact, including words that look like flags of the parent.
    use usage::SpecDoubleDashChoices as Dash;
    let boundary = positionals
        .iter()
        .enumerate()
        .find_map(|(i, p)| match p.double_dash {
            Dash::Optional => None,
            Dash::Required => Some((i, true)),
            Dash::Automatic | Dash::Preserve => Some((i, false)),
        });
    let mut positionals = positionals
        .iter()
        .map(|param| {
            let var = if param.clause {
                row_field("args", param)
            } else {
                Expr::Var(Ident::new(&param.var)?)
            };
            Ok(match param.kind {
                ParamKind::Rest if param.clause => Expr::Spread(Box::new(Expr::Pipeline(vec![
                    var,
                    call("default", vec![Expr::List(Vec::new())])?,
                ]))),
                ParamKind::Rest => Expr::Spread(Box::new(var)),
                _ => var,
            })
        })
        .collect::<Result<Vec<_>, SyntaxError>>()?;
    // Keep scoped values in the row closure. A missing flag belongs to the
    // binary's own parser, even when it would bind the same value as a default.
    let mut flags = Vec::new();
    let mut scoped = Vec::new();
    for param in &command.flags {
        if param.clause {
            let field = row_field("flags", param);
            if matches!(&param.usage, Some(ParamUsage::Flag(f)) if f.bool_value) {
                let name = format!("{}=", flag_word(param).trim_end_matches('='));
                scoped.push((name, single_value(field)?));
                continue;
            }
            scoped.push((flag_word(param), flag_value(param, field.clone())?));
            if let Some(negate) = &param.negate {
                scoped.push((
                    format!("--{negate}"),
                    Expr::Group(Box::new(Expr::Infix {
                        lhs: Box::new(field),
                        op: Infix::Eq,
                        rhs: Box::new(Expr::Raw("false".into())),
                    })),
                ));
            }
            continue;
        }
        let value = Expr::Var(Ident::new(&param.var)?);
        flags.push((flag_word(param), flag_value(param, value)?));
        if let Some(negate) = &param.negate {
            flags.push((
                format!("--{negate}"),
                Expr::Var(Ident::new(negate.replace('-', "_"))?),
            ));
        }
    }
    let forwarded = boundary.map(|(i, separate)| (positionals.split_off(i), separate));
    let (inner_flags, outer_flags) = if command.usage.clause.is_some() {
        (Vec::new(), flags)
    } else {
        (flags, Vec::new())
    };
    let mut argv_args = vec![Expr::List(positionals), Expr::Record(inner_flags)];
    if !scoped.is_empty() {
        argv_args.push(Expr::Record(scoped));
    }
    if let Some((tail, separate)) = forwarded {
        argv_args.push(Expr::Str("--forward".into()));
        argv_args.push(Expr::List(tail));
        if separate {
            argv_args.push(Expr::Str("--separate".into()));
        }
    }
    let mut argv = call("nus argv", argv_args)?;
    if let Some(clause) = &command.usage.clause {
        let rows = Expr::Var(Ident::new(nusage_model::identifier(&clause.name).var)?);
        let render = Expr::ClosureWith {
            param: Ident::new("row")?,
            body: Box::new(argv),
        };
        let instances = Expr::Pipeline(vec![rows, call("each", vec![render])?]);
        let mut outer = vec![
            Expr::List(Vec::new()),
            Expr::Record(outer_flags),
            Expr::Str("--rows".into()),
            Expr::Group(Box::new(instances)),
        ];
        if let Some(separator) = &clause.separator {
            outer.extend([
                Expr::Str("--separator".into()),
                Expr::Str(separator.clone()),
            ]);
        }
        argv = call("nus argv", outer)?;
    }
    Ok((params, argv))
}

fn row_field(section: &str, param: &Param) -> Expr {
    Expr::Raw(format!("$row.{section}?.{}?", field_segment(&param.key)))
}

/// A flag's value as `nus argv` takes it.
/// The helper spells a flag by its value's type, an `int` as a count and a `bool` as a switch, so a valued flag of a type other than text goes as the list of its value, empty when absent, which it spells `--flag value`.
fn flag_value(param: &Param, var: Expr) -> Result<Expr, SyntaxError> {
    if param.kind != ParamKind::Valued || matches!(param.ty.as_str(), "string" | "path") {
        return Ok(var);
    }
    single_value(var)
}

fn single_value(var: Expr) -> Result<Expr, SyntaxError> {
    Ok(Expr::Group(Box::new(Expr::Pipeline(vec![
        Expr::List(vec![var]),
        call("compact", vec![])?,
    ]))))
}

/// The flag as the binary spells it, including the separator when the value must be appended to the same word.
fn flag_word(param: &Param) -> String {
    let mut word = match (&param.long, param.short) {
        (Some(long), _) => format!("--{long}"),
        (None, Some(short)) => format!("-{short}"),
        (None, None) => format!("--{}", param.usage_name),
    };
    if param.require_equals {
        word.push('=');
    }
    word
}

/// Build `{_tag: "Ok", value: <value>}`.
pub(crate) fn ok_record(value: Expr) -> Expr {
    Expr::Record(vec![
        ("_tag".into(), Expr::Str("Ok".into())),
        ("value".into(), value),
    ])
}

/// Build `{_tag: "Err", error: {_tag: "<tag>", data: <data>}}`.
pub(crate) fn err_record(tag: &str, data: Expr) -> Expr {
    Expr::Record(vec![
        ("_tag".into(), Expr::Str("Err".into())),
        (
            "error".into(),
            Expr::Record(vec![
                ("_tag".into(), Expr::Str(tag.to_string())),
                ("data".into(), data),
            ]),
        ),
    ])
}

/// Build `error make --unspanned {msg: <msg_expr>}` for raising a `Defect`.
pub(crate) fn defect_expr(msg_expr_raw: &str) -> Result<Expr, SyntaxError> {
    call(
        "error make",
        vec![
            Expr::Str("--unspanned".into()),
            Expr::Record(vec![("msg".into(), Expr::Raw(msg_expr_raw.to_string()))]),
        ],
    )
}

/// Escape text embedded inside a Nushell `$"..."` interpolated string.
pub(crate) fn escape_nu_interp(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '(' => out.push_str("\\("),
            other => out.push(other),
        }
    }
    out
}

/// Decode a raw string expression for the `Ok` value of a `Result`-returning command, enforcing strict schema validation whenever a JSON Schema is declared.
pub(crate) fn ok_value_expr(
    raw: Expr,
    structured: Option<&Structured>,
) -> Result<Expr, SyntaxError> {
    let Some(structured) = structured else {
        return Ok(raw);
    };
    decode_with_optional_schema(
        raw,
        structured.schema.as_deref(),
        structured.framing,
        decode_stages(structured)?,
    )
}

/// Decode a raw string expression for an `ErrorVariant`'s `data` field, enforcing strict schema validation whenever a JSON Schema is declared.
pub(crate) fn err_value_expr(raw: Expr, variant: &ErrorVariant) -> Result<Expr, SyntaxError> {
    let Some(structured) = &variant.structured else {
        return Ok(raw);
    };
    decode_with_optional_schema(
        raw,
        structured.schema.as_deref(),
        structured.framing,
        decode_pipeline(
            &structured.decoder,
            structured.framing,
            &structured.fills,
            &structured.conversions,
        )?,
    )
}

fn decode_with_optional_schema(
    raw: Expr,
    schema: Option<&str>,
    framing: Framing,
    stages: Vec<Expr>,
) -> Result<Expr, SyntaxError> {
    if let Some(schema_text) = schema {
        let schema: serde_json::Value = serde_json::from_str(schema_text)
            .map_err(|err| SyntaxError(format!("the schema: {err}")))?;
        let mut args = vec![
            raw,
            Expr::Str(schema.to_string()),
            Expr::Closure(Box::new(Expr::Pipeline(stages))),
        ];
        if framing == Framing::Jsonl {
            args.push(Expr::Str("--lines".into()));
        }
        Ok(Expr::Group(Box::new(call("nus decoded-strict", args)?)))
    } else {
        let mut pipeline = vec![raw];
        pipeline.extend(stages);
        Ok(Expr::Group(Box::new(Expr::Pipeline(pipeline))))
    }
}

/// The decoder, `from json` or the reader for the media type or the pipeline the output states; then what the schema or annotation declares and the text cannot carry: first `default null` for each property the schema does not require, so the field is there to read; then each conversion at its cell path, `into <ty> <path>` where the value is text or a count of bytes, else an `update` whose closure counts the unit and leaves `null` alone where the value may be one.
pub(crate) fn decode_stages(structured: &Structured) -> Result<Vec<Expr>, SyntaxError> {
    decode_pipeline(
        &structured.decoder,
        structured.framing,
        &structured.fills,
        &structured.conversions,
    )
}

pub(crate) fn decode_pipeline(
    decoder: &Decoder,
    framing: Framing,
    fills: &[Fill],
    conversions: &[Conversion],
) -> Result<Vec<Expr>, SyntaxError> {
    let is_jsonl = framing == Framing::Jsonl;
    let mut stages = vec![match decoder {
        Decoder::From { format, objects } => {
            let args = if *objects {
                vec![Expr::Str("--objects".into())]
            } else {
                vec![]
            };
            call(&format!("from {format}"), args)?
        }
        Decoder::Pipeline(pipeline) => Expr::Raw(pipeline.clone()),
    }];
    // A value that may itself be null, with fields to fill or convert under it: asked
    // once, and everything under it runs on anything else.
    let under_null = |nullable: &[usize]| nullable.first() == Some(&0);
    let nullable_value = fills.iter().any(|f| under_null(&f.nullable))
        || conversions
            .iter()
            .any(|c| under_null(&c.nullable) && !c.path.is_empty());
    let within = |nullable: &[usize]| -> Vec<usize> {
        if nullable_value {
            nullable.iter().copied().filter(|&n| n != 0).collect()
        } else {
            nullable.to_vec()
        }
    };
    let mut under = Vec::new();
    for fill in fills {
        under.push(fill_stage(&Fill {
            path: fill.path.clone(),
            nullable: within(&fill.nullable),
            tables: fill.tables.clone(),
        })?);
    }
    for conversion in conversions {
        if !conversion.steps.is_empty() {
            let mut steps = conversion.steps.clone();
            if nullable_value && steps.first() == Some(&Step::IfNotNull) {
                steps.remove(0);
            }
            under.push(step_stage(&steps, conversion)?);
        } else {
            under.push(conversion_stage(&Conversion {
                nullable: within(&conversion.nullable),
                ..conversion.clone()
            })?);
        }
    }
    let per_doc = if nullable_value {
        vec![unless_null(&[], under)?]
    } else {
        under
    };
    if is_jsonl && !per_doc.is_empty() {
        let body = if per_doc.len() == 1 {
            per_doc.into_iter().next().unwrap()
        } else {
            Expr::Pipeline(per_doc)
        };
        stages.push(call(
            "each",
            vec![
                Expr::Str("--keep-empty".into()),
                Expr::Closure(Box::new(body)),
            ],
        )?);
    } else {
        stages.extend(per_doc);
    }
    Ok(stages)
}

/// `default null <field>` on the fill's record: the whole value, or `update <record> { default null <field> }` below it; held off where a record on the way may be null, and routed per row across any table below the top.
fn fill_stage(fill: &Fill) -> Result<Expr, SyntaxError> {
    let nullable_at = fill
        .nullable
        .first()
        .copied()
        .filter(|&at| at < fill.path.len());
    let table_at = fill
        .tables
        .first()
        .copied()
        .filter(|&at| 0 < at && at < fill.path.len() - 1);
    let below = |at: usize| Fill {
        path: fill.path[at..].to_vec(),
        nullable: fill
            .nullable
            .iter()
            .filter(|&&n| n > at)
            .map(|n| n - at)
            .collect(),
        tables: fill
            .tables
            .iter()
            .filter(|&&n| n > at)
            .map(|n| n - at)
            .collect(),
    };
    match (nullable_at, table_at) {
        (Some(at), table) if table.is_none_or(|t| at <= t) => {
            let outer = &fill.path[..at];
            return unless_null(outer, vec![fill_stage(&below(at))?]);
        }
        (_, Some(at)) => {
            let outer = &fill.path[..at];
            return each_row(outer, vec![fill_stage(&below(at))?]);
        }
        _ => {}
    }
    let (parent, field) = fill.path.split_at(fill.path.len() - 1);
    let default = call(
        "default",
        vec![
            Expr::Literal(Value::nothing(Span::unknown())),
            Expr::Raw(field_segment(&field[0])),
        ],
    )?;
    if parent.is_empty() {
        return Ok(default);
    }
    call(
        "update",
        vec![
            Expr::Raw(cell_path(parent)),
            Expr::Closure(Box::new(default)),
        ],
    )
}

/// `update <table> {|row| $row.<table> | <stages> }`: the stages on the table at the path, where they run on every row, as they would on the whole value.
fn each_row(outer: &[String], stages: Vec<Expr>) -> Result<Expr, SyntaxError> {
    let row = Ident::new("row")?;
    let body = Expr::Pipeline(
        std::iter::once(row_cell(&row, outer))
            .chain(stages)
            .collect(),
    );
    call(
        "update",
        vec![
            Expr::Raw(cell_path(outer)),
            Expr::ClosureWith {
                param: row,
                body: Box::new(body),
            },
        ],
    )
}

/// `stages` on the value at `outer` where that may be null, such as jj's `operation` with `time.start` under it: a null is left as it is, and the stages run on anything else.
/// On the whole value when `outer` is empty.
fn unless_null(outer: &[String], stages: Vec<Expr>) -> Result<Expr, SyntaxError> {
    let nothing = || Expr::Literal(Value::nothing(Span::unknown()));
    let guarded = move |value: Expr| Expr::If {
        cond: Box::new(Expr::Infix {
            lhs: Box::new(value.clone()),
            op: Infix::Eq,
            rhs: Box::new(nothing()),
        }),
        then: Box::new(nothing()),
        otherwise: Box::new(Expr::Pipeline(
            std::iter::once(value).chain(stages).collect(),
        )),
    };
    if outer.is_empty() {
        return Ok(guarded(Expr::Var(Ident::new("in")?)));
    }
    let row = Ident::new("row")?;
    let body = guarded(row_cell(&row, outer));
    call(
        "update",
        vec![
            Expr::Raw(cell_path(outer)),
            Expr::ClosureWith {
                param: row,
                body: Box::new(body),
            },
        ],
    )
}

fn conversion_stage(conversion: &Conversion) -> Result<Expr, SyntaxError> {
    // Below the first record on the way that may be null, or the first table, the rest of
    // the path is converted under an `update` of it: on anything but null, or on each row,
    // where a cell path from above would stop. Of the two the shorter prefix comes first; a
    // nullable table is asked about null first, then its rows are the whole value.
    let nullable_at = conversion
        .nullable
        .first()
        .copied()
        .filter(|&at| at < conversion.path.len());
    let table_at = conversion
        .tables
        .first()
        .copied()
        .filter(|&at| 0 < at && at < conversion.path.len());
    let below = |at: usize| Conversion {
        path: conversion.path[at..].to_vec(),
        nullable: conversion
            .nullable
            .iter()
            .filter(|&&n| n > at)
            .map(|n| n - at)
            .collect(),
        tables: conversion
            .tables
            .iter()
            .filter(|&&n| n > at)
            .map(|n| n - at)
            .collect(),
        ..conversion.clone()
    };
    match (nullable_at, table_at) {
        (Some(at), table) if table.is_none_or(|t| at <= t) => {
            let outer = &conversion.path[..at];
            return unless_null(outer, vec![conversion_stage(&below(at))?]);
        }
        (_, Some(at)) => {
            let outer = &conversion.path[..at];
            return each_row(outer, vec![conversion_stage(&below(at))?]);
        }
        _ => {}
    }
    let nullable = conversion.nullable.last() == Some(&conversion.path.len());
    let path = cell_path(&conversion.path);
    let plain = conversion.unit.is_none()
        && !matches!(
            conversion.ty.as_str(),
            "base64" | "base64url" | "iso-duration" | "int"
        );
    if plain && !nullable {
        let args = if conversion.path.is_empty() {
            vec![]
        } else {
            vec![Expr::Raw(path)]
        };
        return call(&format!("into {}", conversion.ty), args);
    }
    // `update <path> {|row| ... }`, or on the whole value `... | <convert>`.
    let row = Ident::new("row")?;
    let value = if conversion.path.is_empty() {
        Expr::Var(Ident::new("in")?)
    } else {
        row_cell(&row, &conversion.path)
    };
    let converted = leaf_conversion_expr(
        value.clone(),
        conversion.ty.as_str(),
        conversion.unit.as_deref(),
    )?;
    let body = if nullable {
        Expr::If {
            cond: Box::new(Expr::Infix {
                lhs: Box::new(value),
                op: Infix::Eq,
                rhs: Box::new(Expr::Literal(Value::nothing(Span::unknown()))),
            }),
            then: Box::new(Expr::Literal(Value::nothing(Span::unknown()))),
            otherwise: Box::new(converted),
        }
    } else {
        converted
    };
    if conversion.path.is_empty() {
        Ok(body)
    } else {
        call(
            "update",
            vec![
                Expr::Raw(path),
                Expr::ClosureWith {
                    param: row,
                    body: Box::new(body),
                },
            ],
        )
    }
}

/// Inline Nushell expression converting an ISO 8601 duration string on `$in` into a Nu `duration`.
const ISO_DURATION_CONVERT: &str = r#"do { let __s = $in; let __m = ($__s | parse --regex '^(?<sign>[+-])?P(?:(?<wk>\d+)W|(?:(?<y>\d+)Y)?(?:(?<mo>\d+)M)?(?:(?<day>\d+)D)?(?:T(?:(?<hr>\d+)H)?(?:(?<min>\d+)M)?(?:(?<sec>\d+)(?:\.(?<frac>\d+))?S)?)?)$'); if ($__m | is-empty) or ($__s in [P PT +P +PT -P -PT]) or ($__s | str ends-with "T") { error make --unspanned {msg: $"invalid ISO 8601 duration: ($__s)"} }; let __g = $__m.0; if (($__g.y | is-not-empty) and ($__g.y | into int) != 0) or (($__g.mo | is-not-empty) and ($__g.mo | into int) != 0) { error make --unspanned {msg: $"ISO 8601 duration with years or months has no fixed Nushell duration: ($__s)"} }; let __ns = ((if ($__g.wk | is-not-empty) { ($__g.wk | into int) * 604800000000000 } else { 0 }) + (if ($__g.day | is-not-empty) { ($__g.day | into int) * 86400000000000 } else { 0 }) + (if ($__g.hr | is-not-empty) { ($__g.hr | into int) * 3600000000000 } else { 0 }) + (if ($__g.min | is-not-empty) { ($__g.min | into int) * 60000000000 } else { 0 }) + (if ($__g.sec | is-not-empty) { ($__g.sec | into int) * 1000000000 } else { 0 }) + (if ($__g.frac | is-not-empty) { ($__g.frac | fill --alignment left --character 0 --width 9 | str substring 0..<9 | into int) } else { 0 })); (if $__g.sign == "-" { -$__ns } else { $__ns }) | into duration }"#;

/// Inline Nushell expression decoding a base64url string on `$in`, accepting valid RFC 4648 padded or unpadded forms while rejecting malformed padding.
const BASE64URL_DECODE: &str = r#"do { let __b = $in; if ($__b | str contains "=") { $__b | decode base64 --url } else { $__b | decode base64 --url --nopad } }"#;

/// Inline Nushell expression normalizing an exact integral `float` (such as JSON `1.0`) into a 64-bit signed `int`, rejecting fractional floats, non-integers, and out-of-`i64`-range values (such as `9223372036854775808.0`, which bare `into int` would silently clamp).
const INT_NORMALIZE: &str = r#"do { let __n = $in; let __t = ($__n | describe); if $__t == "int" { $__n } else if $__t == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n mod 1 | into string) not-in ["0", "-0"]) or (($__n - 9223372036854775808.0) >= 0) or (($__n - -9223372036854775808.0) < 0) { error make --unspanned {msg: $"JSON integer ($__n) is outside Nushell's exact 64-bit signed integer range"} }; $__n | into int } else { error make --unspanned {msg: $"expected int, got ($__t)"} } }"#;

/// Integer scaling factor for a counted `x-nu` `(ty, unit)` pair.
fn counted_unit_scale(ty: &str, unit: &str) -> Result<i64, SyntaxError> {
    match (ty, unit) {
        ("duration" | "datetime", "ns") | ("filesize", "b" | "B") => Ok(1),
        ("duration" | "datetime", "us") | ("filesize", "kB") => Ok(1_000),
        ("duration" | "datetime", "ms") | ("filesize", "MB") => Ok(1_000_000),
        ("duration" | "datetime", "sec") | ("filesize", "GB") => Ok(1_000_000_000),
        ("duration", "min") => Ok(60_000_000_000),
        ("duration", "hr") => Ok(3_600_000_000_000),
        ("duration", "day") => Ok(86_400_000_000_000),
        ("duration", "wk") => Ok(604_800_000_000_000),
        ("filesize", "TB") => Ok(1_000_000_000_000),
        ("filesize", "PB") => Ok(1_000_000_000_000_000),
        ("filesize", "EB") => Ok(1_000_000_000_000_000_000),
        ("filesize", "KiB") => Ok(1_024),
        ("filesize", "MiB") => Ok(1_048_576),
        ("filesize", "GiB") => Ok(1_073_741_824),
        ("filesize", "TiB") => Ok(1_099_511_627_776),
        ("filesize", "PiB") => Ok(1_125_899_906_842_624),
        ("filesize", "EiB") => Ok(1_152_921_504_606_846_976),
        _ => Err(SyntaxError(format!(
            "a {ty} counts no `{unit}`; the model should not have declared one"
        ))),
    }
}

/// Inline Nushell expression guarding float counts against IEEE-754 precision loss at/beyond `±2^53` (`±9007199254740992.0`) and scaled `i64` overflow, while normalizing exact integral floats strictly inside `(-2^53, 2^53)` to `int` so unit scaling runs with exact checked 64-bit integer arithmetic.
///
/// Differences against `±9007199254740992.0` and `±9223372036854775808.0` are compared with `0` rather than comparing directly because Nushell's float comparison operators apply a relative epsilon.
fn float_count_guard(scale: i64) -> String {
    if scale == 1 {
        r#"do { let __n = $in; if ($__n | describe) == "float" { if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n - 9007199254740992.0) >= 0) or (($__n + 9007199254740992.0) <= 0) { error make --unspanned {msg: $"numeric count overflows or loses precision as float: ($__n)"} }; if (($__n mod 1) | into string) in ["0", "-0"] { $__n | into int } else { $__n } } else { $__n } }"#.to_string()
    } else {
        format!(
            r#"do {{ let __n = $in; if ($__n | describe) == "float" {{ if ($__n | into string) in ["NaN", "inf", "-inf"] or (($__n - 9007199254740992.0) >= 0) or (($__n + 9007199254740992.0) <= 0) {{ error make --unspanned {{msg: $"numeric count overflows or loses precision as float: ($__n)"}} }}; if (($__n mod 1) | into string) in ["0", "-0"] {{ $__n | into int }} else {{ let __p = ($__n * {scale}.0); if ($__p | into string) in ["NaN", "inf", "-inf"] or (($__p - -9223372036854775808.0) <= 0) or (($__p - 9223372036854775808.0) >= 0) {{ error make --unspanned {{msg: $"numeric count overflows i64: ($__n)"}} }}; $__n }} }} else {{ $__n }} }}"#
        )
    }
}

fn leaf_conversion_expr(value: Expr, ty: &str, unit: Option<&str>) -> Result<Expr, SyntaxError> {
    match (ty, unit) {
        ("base64", _) => Ok(Expr::Pipeline(vec![value, call("decode base64", vec![])?])),
        ("base64url", _) => Ok(Expr::Pipeline(vec![
            value,
            Expr::Raw(BASE64URL_DECODE.to_string()),
        ])),
        ("iso-duration", None) => Ok(Expr::Pipeline(vec![
            value,
            Expr::Raw(ISO_DURATION_CONVERT.to_string()),
        ])),
        ("int", None) => Ok(Expr::Pipeline(vec![
            value,
            Expr::Raw(INT_NORMALIZE.to_string()),
        ])),
        ("duration", Some(unit)) => {
            let guard = float_count_guard(counted_unit_scale("duration", unit)?);
            Ok(Expr::Pipeline(vec![
                value,
                Expr::Raw(guard),
                call(
                    "into duration",
                    vec![Expr::Str("--unit".into()), Expr::Str(unit.to_string())],
                )?,
            ]))
        }
        // The epoch plus the count, as a duration. Nushell reads a datetime literal at the
        // head of an expression only in parentheses.
        ("datetime", Some(unit)) => {
            let guard = float_count_guard(counted_unit_scale("datetime", unit)?);
            Ok(Expr::Infix {
                lhs: Box::new(Expr::Group(Box::new(Expr::Raw(
                    "1970-01-01T00:00:00Z".into(),
                )))),
                op: Infix::Add,
                rhs: Box::new(Expr::Group(Box::new(Expr::Pipeline(vec![
                    value,
                    Expr::Raw(guard),
                    call(
                        "into duration",
                        vec![Expr::Str("--unit".into()), Expr::Str(unit.to_string())],
                    )?,
                ])))),
            })
        }
        ("filesize", Some(unit)) => {
            let guard = float_count_guard(counted_unit_scale("filesize", unit)?);
            Ok(Expr::Infix {
                lhs: Box::new(Expr::Group(Box::new(Expr::Pipeline(vec![
                    value,
                    Expr::Raw(guard),
                ])))),
                op: Infix::Mul,
                rhs: Box::new(Expr::Raw(format!("1{unit}"))),
            })
        }
        (ty, None) => Ok(Expr::Pipeline(vec![
            value,
            call(&format!("into {ty}"), vec![])?,
        ])),
        (ty, Some(unit)) => Err(SyntaxError(format!(
            "a {ty} counts no `{unit}`; the model should not have declared one"
        ))),
    }
}

fn expr_on_one_line(expr: &Expr) -> String {
    nusage_nu::print(&Module {
        preamble: vec![Stmt::Pipeline(vec![expr.clone()])],
        items: Vec::new(),
    })
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .collect::<Vec<_>>()
    .join(" ")
}

/// Format `text` as a single-line Nushell double-quoted string literal so control characters such as `\n` and `\r` are escaped rather than altered by `expr_on_one_line`, and flag-shaped values such as `--kind` are never parsed as flags.
fn nu_string_lit(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Format one field segment for cell-path or command-argument positions (`get`, `update`, `default`, `into`): bare only when it is a safe plain ASCII identifier, else double-quoted on a single line so redirections (`out>`, `err>`, `o+e>`), delimiters, flags (`--kind`), numeric keys (`123`), keywords (`null`, `true`), and control characters never misparse.
fn field_segment(name: &str) -> String {
    nushell_schema::quote_nu_field(name)
}

fn row_cell(var: &Ident, path: &[String]) -> Expr {
    Expr::Raw(format!("${}.{}", var.as_str(), cell_path(path)))
}

/// Compare an exact `i64` against an `f64` without precision loss above `2^53`.
fn exact_i64_eq_f64(i: i64, f: f64) -> bool {
    const MIN_I64_F64: f64 = i64::MIN as f64;
    const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
    f.is_finite() && f.fract() == 0.0 && (MIN_I64_F64..TWO_POW_63).contains(&f) && (f as i64) == i
}

/// Exact Nushell predicate testing whether `$__tag` matches a JSON discriminator literal without triggering Nushell's approximate float `==` tolerance.
fn nu_tag_matches_literal(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => r#"(($__tag | describe) == "nothing")"#.to_string(),
        serde_json::Value::Bool(b) => {
            format!(r#"(($__tag | describe) == "bool" and $__tag == {b})"#)
        }
        serde_json::Value::String(s) => {
            format!(
                r#"(($__tag | describe) == "string" and $__tag == {})"#,
                nu_string_lit(s)
            )
        }
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i == 0 {
                    r#"((($__tag | describe) == "int" and $__tag == 0) or (($__tag | describe) == "float" and (($__tag | into string) in ["0", "-0"])))"#.to_string()
                } else if exact_i64_eq_f64(i, i as f64) {
                    let f_str = nu_string_lit(&(i as f64).to_string());
                    format!(
                        r#"((($__tag | describe) == "int" and $__tag == {i}) or (($__tag | describe) == "float" and ($__tag | into string) == {f_str}))"#
                    )
                } else {
                    format!(r#"(($__tag | describe) == "int" and $__tag == {i})"#)
                }
            } else if let Some(f) = n.as_f64() {
                const MIN_I64_F64: f64 = i64::MIN as f64;
                const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0;
                if f == 0.0 {
                    r#"((($__tag | describe) == "int" and $__tag == 0) or (($__tag | describe) == "float" and (($__tag | into string) in ["0", "-0"])))"#.to_string()
                } else if f.is_finite()
                    && f.fract() == 0.0
                    && (MIN_I64_F64..TWO_POW_63).contains(&f)
                {
                    let i = f as i64;
                    let f_str = nu_string_lit(&f.to_string());
                    format!(
                        r#"((($__tag | describe) == "int" and $__tag == {i}) or (($__tag | describe) == "float" and ($__tag | into string) == {f_str}))"#
                    )
                } else {
                    let f_str = nu_string_lit(&f.to_string());
                    format!(
                        r#"(($__tag | describe) == "float" and ($__tag | into string) == {f_str})"#
                    )
                }
            } else {
                "false".to_string()
            }
        }
        _ => "false".to_string(),
    }
}

/// Build a single-line pipeline stage navigating explicit [`Step`]s (lists, tuples, dynamic maps, discriminated unions) down to the leaf conversion.
fn step_stage(steps: &[Step], conversion: &Conversion) -> Result<Expr, SyntaxError> {
    let Some((step, rest)) = steps.split_first() else {
        return leaf_conversion_expr(
            Expr::Var(Ident::new("in")?),
            conversion.ty.as_str(),
            conversion.unit.as_deref(),
        );
    };
    let inner = step_stage(rest, conversion)?;
    let inner_line = expr_on_one_line(&inner);
    match step {
        Step::IfNotNull => Ok(Expr::Raw(format!(
            "do {{ let __v = $in; if $__v == null {{ null }} else {{ $__v | {inner_line} }} }}"
        ))),
        Step::Field { name, optional } => {
            let field_word = field_segment(name);
            let upd = format!("update {field_word} {{ {inner_line} }}");
            if *optional {
                let key_lit = nu_string_lit(name);
                Ok(Expr::Raw(format!(
                    r#"do {{ let __v = $in; if ($__v | describe -d).type == "record" and ({key_lit} in $__v) {{ $__v | {upd} }} else {{ $__v }} }}"#
                )))
            } else {
                Ok(Expr::Raw(format!(
                    r#"do {{ let __v = $in; if ($__v | describe -d).type == "record" {{ $__v | {upd} }} else {{ $__v }} }}"#
                )))
            }
        }
        Step::Each { from: 0 } => Ok(Expr::Raw(format!(
            r#"do {{ let __v = $in; let __t = ($__v | describe -d).type; if $__t == "list" or $__t == "table" {{ $__v | each --keep-empty {{ {inner_line} }} }} else {{ $__v }} }}"#
        ))),
        Step::Each { from } => Ok(Expr::Raw(format!(
            r#"do {{ let __v = $in; let __t = ($__v | describe -d).type; if $__t == "list" or $__t == "table" {{ $__v | enumerate | each --keep-empty {{|__e| if $__e.index >= {from} {{ $__e.item | {inner_line} }} else {{ $__e.item }} }} }} else {{ $__v }} }}"#
        ))),
        Step::Index { index } => Ok(Expr::Raw(format!(
            r#"do {{ let __v = $in; let __t = ($__v | describe -d).type; if ($__t == "list" or $__t == "table") and ($__v | length) > {index} {{ $__v | update {index} {{ {inner_line} }} }} else {{ $__v }} }}"#
        ))),
        Step::Values {
            exclude,
            exclude_patterns,
        } => {
            let val_expr = if exclude.is_empty() && exclude_patterns.is_empty() {
                format!("($__v | {inner_line})")
            } else if exclude_patterns.is_empty() {
                let excl = exclude
                    .iter()
                    .map(|k| nu_string_lit(k))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("(if $__k in [{excl}] {{ $__v }} else {{ $__v | {inner_line} }})")
            } else {
                let mut guards = Vec::new();
                if !exclude.is_empty() {
                    let excl = exclude
                        .iter()
                        .map(|k| nu_string_lit(k))
                        .collect::<Vec<_>>()
                        .join(", ");
                    guards.push(format!("($__k in [{excl}])"));
                }
                for pat in exclude_patterns {
                    let translated =
                        nushell_schema::translate_ecma_regex(pat).map_err(SyntaxError)?;
                    guards.push(format!("($__k =~ {})", nu_string_lit(&translated)));
                }
                format!(
                    "(if {} {{ $__v }} else {{ $__v | {inner_line} }})",
                    guards.join(" or ")
                )
            };
            Ok(Expr::Raw(format!(
                r#"do {{ let __v = $in; if ($__v | describe -d).type == "record" {{ $__v | items {{|__k, __v| [$__k {val_expr}] }} | into record }} else {{ $__v }} }}"#
            )))
        }
        Step::When { field, values } => {
            let key_lit = nu_string_lit(field);
            let cond = values
                .iter()
                .map(nu_tag_matches_literal)
                .collect::<Vec<_>>()
                .join(" or ");
            Ok(Expr::Raw(format!(
                r#"do {{ let __v = $in; if ($__v | describe -d).type == "record" and ({key_lit} in $__v) {{ let __tag = ($__v | get {key_lit}); if {cond} {{ $__v | {inner_line} }} else {{ $__v }} }} else {{ $__v }} }}"#
            )))
        }
    }
}

/// A cell path as `into` and `update` take it, written as is, each part quoted when it needs to be.
fn cell_path(path: &[String]) -> String {
    path.iter()
        .map(|part| field_segment(part))
        .collect::<Vec<_>>()
        .join(".")
}

pub(crate) fn call(name: &str, args: Vec<Expr>) -> Result<Expr, SyntaxError> {
    Ok(Expr::Call {
        name: CommandName::new(name)?,
        args,
    })
}
