//! The command line: the subcommands of `nus`, as usage-rs derives them, and what each runs.
//! Here rather than in `main.rs` so that the CLI's own usage spec, [`Nusage::to_kdl`], is a library value: a plugin takes its signatures from it, so a command inside Nushell and the same command on the command line are one interface, declared once.

use std::path::PathBuf;

use nusage_spec::emit::replace_file;
use usage_rs::{Args, Cli, Run, Subcommands};

fn explain_report_schema() -> String {
    include_str!("../schemas/explain-report.schema.json").to_owned()
}

fn inspection_schema() -> String {
    include_str!("../schemas/inspection.schema.json").to_owned()
}

fn plan_report_schema() -> String {
    include_str!("../schemas/plan-report.schema.json").to_owned()
}

fn observe_event_schema() -> String {
    include_str!("../schemas/observe-event.schema.json").to_owned()
}

fn model_schema() -> String {
    include_str!("../schemas/model.schema.json").to_owned()
}

fn mise_output_schema() -> String {
    include_str!("../schemas/mise-output.schema.json").to_owned()
}

/// Typed Nushell commands from usage-annotated scripts
///
/// As an interpreter, `nus <script> [args...]` runs a script whose first line is `#!/usr/bin/env nus`: the arguments are parsed against its `#USAGE` header and the script runs in Nushell with its `$usage` record, as the generated module would run it.
/// `nus nu` runs scripts the same way from Nushell's own command line, `nus nu [flags] -c <script> [-- <args>...]` and `nus nu [flags] <script.nu> [args...]`, without a shebang; Mise's inline tasks use it as `shell = "nus nu -n -c"`.
///
/// The script runs in the `nu` on PATH.
/// Such a script calls another by its path, `./x.nu ...`, or as `nus x.nu ...` or `nu x.nu ...`: the call is that script's typed command, which runs it in the same Nushell and returns its value typed, while what it prints passes through.
/// The path is the calling script's, not the working directory's: `./x.nu` is the script beside it, wherever it runs from.
/// `^./x.nu` is the plain external, which returns text.
#[derive(Cli)]
#[usage(
    name = "nus",
    bin = "nus",
    version,
    usage = "Usage: nus <SCRIPT> [ARGS]...\n       nus <COMMAND>",
    subcommand_help_heading = "Help"
)]
pub struct Nusage {
    #[usage(subcommand)]
    pub command: Commands,
}

/// Every command, in the sections `nus --help` lists them in.
///
/// A `help_heading` names a command's section, and the one `display_order` in a section places the section and puts its command first.
///
/// These names are an interface: modules already generated, extracted specs, saved shell and tool configuration, Pitchfork daemons and the planner's effect catalog all use them.
/// So a command that is not for people is hidden, and never renamed or removed.
#[derive(Subcommands)]
#[usage(run)]
pub enum Commands {
    #[usage(help_heading = "Run a script", display_order = 1)]
    Nu(Nu),
    #[usage(help_heading = "Run a script")]
    Observe(Observe),

    #[usage(help_heading = "About a script", display_order = 2)]
    Model(Model),
    #[usage(help_heading = "About a script")]
    Check(Check),
    #[usage(help_heading = "About a script")]
    Inspect(Inspect),

    #[usage(help_heading = "About one call of a script", display_order = 3)]
    Explain(Explain),
    #[usage(help_heading = "About one call of a script")]
    Plan(Plan),
    #[usage(help_heading = "About one call of a script")]
    Search(Search),

    #[usage(help_heading = "Call another service", display_order = 4)]
    Mcp(crate::cli_clients::Mcp),
    #[usage(help_heading = "Call another service")]
    Rpc(crate::cli_clients::Rpc),
    #[usage(help_heading = "Call another service")]
    Grpc(crate::cli_clients::Grpc),
    #[usage(help_heading = "Call another service")]
    Ws(crate::cli_clients::Ws),
    #[usage(help_heading = "Call another service")]
    Proto(crate::cli_clients::Proto),

    #[usage(help_heading = "Make typed commands from a spec", display_order = 5)]
    Extract(crate::extract::Extract),
    #[usage(help_heading = "Make typed commands from a spec")]
    Generate(Generate),
    #[usage(help_heading = "Make typed commands from a spec")]
    Spec(Spec),
    #[usage(help_heading = "Make typed commands from a spec")]
    Overlay(Overlay),
    #[usage(help_heading = "Make typed commands from a spec")]
    MergeKdl(MergeKdl),
    #[usage(help_heading = "Make typed commands from a spec")]
    Validate(Validate),

    #[usage(help_heading = "Set up a shell or editor", display_order = 6)]
    Activate(Activate),
    #[usage(help_heading = "Set up a shell or editor")]
    Lsp(Lsp),
    #[usage(help_heading = "Set up a shell or editor")]
    Plugin(crate::plugin_cmd::Plugin),

    // `explain` answers this for people. This prints the record itself, with its Nushell types.
    #[usage(hide)]
    Parse(Parse),
    // Called by scripts and modules that declare schemas.
    #[usage(hide)]
    SchemaValue(SchemaValue),
    // For an editor or a linter to call.
    #[usage(hide)]
    Prelude(Prelude),
    // Called by the Nushell activation.
    #[usage(hide)]
    Modules(Modules),
    // Called by the Nushell activation.
    #[usage(hide)]
    MiseOutput(MiseOutput),
    // Called by generated modules.
    #[usage(hide)]
    MiseContext(MiseContext),
    // Started by Pitchfork.
    #[usage(hide)]
    Bridge(crate::cli_clients::Bridge),
}

/// Write the typed Nushell module for a script, a tree of scripts or a usage spec
///
/// A script's interface is the `#USAGE` header at the top of the file.
/// A directory's `mod.nu` is the root. A script `x.nu` declares the subcommand `x`.
/// Static `cmd` declarations select matching Nu exports, including `export use`.
/// Each generated command passes its typed `$usage` record to the selected script or handler.
/// A script that captures `$mise` also needs `nus` on PATH and the Mise task exports when called.
/// A `.kdl` spec file describes a binary on PATH: the module defines a command per command of the binary that runs it and decodes its output; write it as `<bin>.nu` and `use <bin>.nu *`.
#[derive(Args)]
#[usage(output("text", framing = "text", media_type = "text/plain", default))]
pub struct Generate {
    /// The script, the directory of scripts, or the `.kdl` spec file
    #[usage(value_hint = usage_rs::ValueHint::AnyPath)]
    source: PathBuf,
    /// Where to write the module.
    /// Binary modules using Usage completions also write `<stem>.completions.kdl` beside it.
    /// Standard output embeds the spec instead
    #[usage(long, short = 'o', value_hint = usage_rs::ValueHint::FilePath)]
    out: Option<PathBuf>,
    /// A usage KDL document merged onto the spec file first: a node merges into the spec's node with the same name and first argument, and any other is added.
    /// For outputs, selectors, media types, schemas, type annotations and `nusage-decode` pipelines a spec one does not own lacks; an `output`'s `nusage-args` child holds the words that ask for it where a `select` cannot, such as `--no-graph --template 'json(self)'`, and the wrapper owns the flags they name
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    overlay: Vec<PathBuf>,
    /// The HTTP mapping beside a spec that describes a service, `<name>.http.kdl` as `openapi-usage` writes it: then each command's wrapper sends the request the mapping says, with the body as its input, and decodes the response as a binary's output.
    /// The service's base URL and credentials can come from `$env.<NAME>_*` variables, as the module's helpers say
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    http: Option<PathBuf>,
    /// Any protocol mapping beside a spec (`.http.kdl`, `.graphql.kdl`, `.rpc.kdl`, `.mcp.kdl`, or `.grpc.kdl`)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    protocol: Option<PathBuf>,
}

impl Run for Generate {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let mapping = self.protocol.as_deref().or(self.http.as_deref());
        let generated = crate::render(
            &self.source,
            self.out.as_deref(),
            &self.overlay,
            mapping,
            self.out
                .as_ref()
                .map(|p| p.with_extension("completions.kdl")),
        )
        .map_err(|e| e.to_string())?;
        if let Some((path, kdl)) = generated.completions {
            const HEADER: &str = "// @generated by nus generate for usage complete-word\n";
            if path.exists()
                && !std::fs::read_to_string(&path)
                    .map_err(|err| format!("{}: {err}", path.display()))?
                    .starts_with(HEADER)
            {
                return Err(format!(
                    "{}: refusing to overwrite a non-generated spec",
                    path.display()
                ));
            }
            replace_file(&path, format!("{HEADER}{kdl}").as_bytes())?;
        }
        match &self.out {
            Some(out) => replace_file(out, generated.module.as_bytes()),
            None => {
                print!("{}", generated.module);
                Ok(())
            }
        }
    }
}

/// Print the usage spec of a script or a tree as KDL, for any usage tool
///
/// The tree's per-file headers merged into one spec, which every usage tool can read.
/// For a script or a tree, unlike `model`, this runs the commands a `mount run=` names, since their output is part of the spec.
#[derive(Args)]
#[usage(output("text", framing = "text", media_type = "text/plain", default))]
pub struct Spec {
    /// The script, the directory of scripts, or the `.kdl` spec file
    #[usage(value_hint = usage_rs::ValueHint::AnyPath)]
    source: PathBuf,
    /// A usage KDL document merged onto the spec file first, as for `generate`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    overlay: Vec<PathBuf>,
}

impl Run for Spec {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let spec = crate::spec(&self.source, &self.overlay).map_err(|e| e.to_string())?;
        print!("{spec}");
        Ok(())
    }
}

/// Show what a script accepts and returns: its commands, parameters, types and outputs
///
/// The command model of a script, tree, spec or public Mise task, as NUON or JSON.
///
/// Each parameter carries its effective Usage declaration in `usage`.
/// A flag's `usage.required` governs presence and `usage.arg.required` governs its value.
/// Read `usage.groups` for relationships and `usage.hidden_flags` for hidden flags.
/// The `usage.ancestors` entries group parent-only parameters by declaring command.
/// Use `spec` to see the assembled input and `generate` to produce the module.
#[derive(Args)]
#[usage(output("nuon", media_type = "application/nuon", default))]
#[usage(output(
    "json",
    framing = "json",
    media_type = "application/json",
    select = "--json",
    schema_fn = model_schema
))]
pub struct Model {
    /// Emit JSON instead of NUON
    #[usage(long)]
    json: bool,
    /// JSON file with authoritative task info or host facts, as for plan
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("json"))]
    context: Option<PathBuf>,
    /// Inline equivalent of --context
    #[usage(long)]
    context_json: Option<String>,
    /// Take the source as a public Mise task name, whatever file or directory shares it
    #[usage(long)]
    mise: bool,
    /// A script, directory of scripts, `.kdl` spec file or active Mise task name
    #[usage(value_hint = usage_rs::ValueHint::AnyPath)]
    source: PathBuf,
    /// A usage KDL document merged onto the spec file first, as for `generate`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    overlay: Vec<PathBuf>,
    /// The HTTP mapping beside the spec, as for `generate`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    http: Option<PathBuf>,
    /// Any protocol mapping beside the spec, as for `generate`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    protocol: Option<PathBuf>,
}

impl Run for Model {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let mapping = self.protocol.as_deref().or(self.http.as_deref());
        let context = read_context(self.context.as_deref(), self.context_json.as_deref())?;
        let model = if let Some(task) =
            crate::task_surface::Surface::target(&self.source, self.mise, context.as_ref())
                .map_err(|e| e.to_string())?
        {
            if !self.overlay.is_empty() || mapping.is_some() {
                return Err("overlays and protocol mappings require a spec file".into());
            }
            task.model(self.json)
        } else if self.json {
            crate::model_json_with_context(
                &self.source,
                &self.overlay,
                mapping,
                &context.unwrap_or_default().spec_context(),
            )
        } else {
            crate::model_with_context(
                &self.source,
                &self.overlay,
                mapping,
                &context.unwrap_or_default().spec_context(),
            )
        }
        .map_err(|e| e.to_string())?;
        println!("{model}");
        Ok(())
    }
}

/// Check that a script is correct, or that a generated module matches its spec
///
/// With two paths (`source` and `module`), every command the spec shows must be a definition with the spec's positionals, flags and completers, named as `generate` names them, with its description once.
/// With one script or directory, check the header, handler coverage and signatures, calls, and typed-error (`nusage-error`) match exhaustiveness and propagation rules.
/// If a parameter reads a variable, Mise is asked for the secrets of the tasks that run the script, as a parameter may not take one.
#[derive(Args)]
pub struct Check {
    /// Supply template, task type and mount facts as JSON
    #[usage(long)]
    context_json: Option<String>,
    /// The script, the directory of scripts, or the `.kdl` spec file to check
    #[usage(value_hint = usage_rs::ValueHint::AnyPath)]
    source: PathBuf,
    /// The generated module to check against `source` (omit to statically check a `.nu` script)
    #[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("nu"))]
    module: Option<PathBuf>,
    /// A usage KDL document merged onto the spec file first, as for `generate`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    overlay: Vec<PathBuf>,
    /// Additional `.usage.kdl` spec files declaring `nusage-error` contracts when checking a script
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    spec: Vec<PathBuf>,
    /// The HTTP mapping beside the spec, as for `generate`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    http: Option<PathBuf>,
    /// Any protocol mapping beside the spec, as for `generate`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    protocol: Option<PathBuf>,
}

impl Run for Check {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let context = optional_facts(self.context_json.as_deref())?;
        match self.module {
            Some(module) => {
                let mapping = self.protocol.as_deref().or(self.http.as_deref());
                crate::check_with_context(
                    &self.source,
                    &self.overlay,
                    mapping,
                    &module,
                    context.as_ref(),
                )
                .map_err(|e| e.to_string())
            }
            None => {
                crate::check_script_with_context(&self.source, &self.spec, None, context.as_ref())
                    .map_err(|e| e.to_string())
            }
        }
    }
}

/// Print an overlay that declares the output a switch such as `--json` selects
///
/// For a binary whose spec declares no `output` but whose commands share a switch that selects one, such as `--json`: every command with the switch gets `output <framing> framing=<framing> select=<switch>`, so its wrapper asks for and decodes that output.
/// Save it and pass it to `generate --overlay`; a second overlay adds the types.
/// A command already declaring such an output is left alone.
#[derive(Args)]
#[usage(output("text", framing = "text", media_type = "text/plain", default))]
pub struct Overlay {
    /// The `.kdl` spec file
    #[usage(value_hint = usage_rs::ValueHint::AnyPath)]
    source: PathBuf,
    /// A usage KDL document merged onto the spec file first, as for `generate`
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    overlay: Vec<PathBuf>,
    /// The switch that selects the output, with its dashes, so written `--switch=--json`
    #[usage(long)]
    switch: String,
    /// The output's framing: `json` for one document, `jsonl` for one per line
    #[usage(long, choices("text", "json", "jsonl"))]
    framing: String,
}

impl Run for Overlay {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let overlay =
            crate::switch_overlay(&self.source, &self.overlay, &self.switch, &self.framing)
                .map_err(|e| e.to_string())?;
        print!("{overlay}");
        Ok(())
    }
}

/// Merge two edits of a usage spec, given their common ancestor
///
/// The merge reads KDL only and runs no command a spec names.
/// Print the result or write it to --out.
/// Conflicting edits and invalid documents fail before writing anything, so jj can leave the file unresolved.
#[derive(Args)]
#[usage(output("text", framing = "text", media_type = "text/plain", default))]
pub struct MergeKdl {
    /// Common ancestor
    #[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    base: PathBuf,
    /// First edit of the ancestor
    #[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    left: PathBuf,
    /// Second edit of the ancestor
    #[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    right: PathBuf,
    /// Destination for a successful merge
    #[usage(long, short = 'o', value_hint = usage_rs::ValueHint::FilePath)]
    out: Option<PathBuf>,
}

impl Run for MergeKdl {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let read = |file: &PathBuf| {
            std::fs::read_to_string(file).map_err(|err| format!("{}: {err}", file.display()))
        };
        let merged =
            nusage_spec::merge_kdl(&read(&self.base)?, &read(&self.left)?, &read(&self.right)?)?;
        if let Some(out) = self.out {
            replace_file(&out, merged.as_bytes())?;
        } else {
            print!("{merged}");
        }
        Ok(())
    }
}

/// Check JSON documents against a JSON Schema
///
/// The schema is held to its metaschema first, then each document to the schema; `-` is standard input, and no document holds the schema alone.
/// Every finding is a line, `<document>:<path>: <what>`, and any finding is exit code 1; a check that did not run, for a schema or document that cannot be read or a schema its metaschema refuses, is exit code 2.
/// What a binary prints for an `output` whose schema a spec or overlay declares can be held to that schema this way, before a module decodes it.
#[derive(Args)]
pub struct Validate {
    /// Inline JSON Schema document (instead of reading a schema file)
    #[usage(long)]
    schema_json: Option<String>,
    /// The JSON Schema file path (or the first document when `--schema-json` is given)
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    schema: Option<PathBuf>,
    /// The JSON documents, `-` for standard input
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    documents: Vec<PathBuf>,
    /// Read each document as JSON lines: every line that is not blank is a document of its own, and a finding names the line, `<document>:<line>:<path>: <what>`
    #[usage(long)]
    lines: bool,
}

impl Run for Validate {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let result = match (self.schema_json.as_deref(), self.schema) {
            (Some(raw), first_doc) => {
                let mut docs =
                    Vec::with_capacity(self.documents.len() + usize::from(first_doc.is_some()));
                if let Some(first) = first_doc {
                    docs.push(first);
                }
                docs.extend(self.documents);
                crate::validate::validate_inline(raw, &docs, self.lines)
            }
            (None, Some(schema)) => crate::validate(&schema, &self.documents, self.lines),
            (None, None) => Err("missing schema: supply a schema path or --schema-json".into()),
        };
        let findings = match result {
            Ok(findings) => findings,
            // Not a finding: nothing was held to anything, as the exit code says.
            Err(why) => {
                eprintln!("nus: {why}");
                std::process::exit(2)
            }
        };
        if findings.is_empty() {
            return Ok(());
        }
        for finding in findings {
            eprintln!("{finding}");
        }
        std::process::exit(1)
    }
}

/// Validate a native NUON value or JSON text against a JSON Schema and optionally emit JSON or decoded NUON
#[derive(Args)]
pub struct SchemaValue {
    /// Path to a JSON Schema file (when omitted along with `--schema-json`, read `{schema, value}` or `{schema, text}` NUON from stdin)
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath)]
    schema: Option<PathBuf>,
    /// Inline JSON Schema document (instead of reading a schema file or NUON envelope)
    #[usage(long)]
    schema_json: Option<String>,
    /// Validate as JSON lines (list of documents for native values, line-by-line for JSON text)
    #[usage(long)]
    lines: bool,
    /// Read raw JSON/JSONL text instead of native NUON
    #[usage(long)]
    from_json: bool,
    /// Emit mode after successful validation: `none`, `json`, or `nuon`
    #[usage(long)]
    emit: Option<String>,
    /// Subject label used in schema violation messages (`output`, `input`, or `error`)
    #[usage(long)]
    label: Option<String>,
}

impl Run for SchemaValue {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let emit = match self.emit.as_deref().unwrap_or("none") {
            "none" => crate::validate::SchemaEmit::None,
            "json" => crate::validate::SchemaEmit::Json,
            "nuon" => crate::validate::SchemaEmit::Nuon,
            other => {
                eprintln!("nus: unknown --emit mode `{other}` (expected none, json, or nuon)");
                std::process::exit(2);
            }
        };
        let label = self.label.as_deref().unwrap_or("output");
        match crate::validate::check_schema_value(
            self.schema.as_deref(),
            self.schema_json.as_deref(),
            self.lines,
            self.from_json,
            emit,
            label,
        ) {
            crate::validate::SchemaValueOutcome::Ok(Some(text)) => {
                if text.ends_with('\n') {
                    print!("{text}");
                } else {
                    println!("{text}");
                }
                Ok(())
            }
            crate::validate::SchemaValueOutcome::Ok(None) => Ok(()),
            crate::validate::SchemaValueOutcome::Violation(why) => {
                eprintln!("nus: {why}");
                std::process::exit(1);
            }
            crate::validate::SchemaValueOutcome::Error(why) => {
                eprintln!("nus: {why}");
                std::process::exit(2);
            }
        }
    }
}

/// Print the `$usage` record a script would see for the arguments, as NUON
///
/// What `nus <script> [args...]` hands the script, without running it: the arguments parsed by usage against the `#USAGE` header.
/// Put the script's arguments after `--`.
#[derive(Args)]
#[usage(output("nuon", media_type = "application/nuon", default))]
pub struct Parse {
    /// Supply template, task type and mount facts as JSON
    #[usage(long)]
    context_json: Option<String>,
    /// The script
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    script: PathBuf,
    /// The script's arguments
    args: Vec<String>,
}

impl Run for Parse {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let context = facts(self.context_json.as_deref())?;
        match crate::parse_with_context(&self.script, &self.args, Some(&context))
            .map_err(|e| e.to_string())?
        {
            crate::Parsed::Record(record) => {
                println!("{}", nusage_nu::nuon(&record));
                Ok(())
            }
            crate::Parsed::Help(page) => {
                println!("{page}");
                Ok(())
            }
            // usage's refusal, with the exit code the interpreter gives it.
            crate::Parsed::Rejected(why) => {
                eprintln!("{why}");
                std::process::exit(2)
            }
        }
    }
}

#[derive(Args)]
struct InvocationInput {
    /// Saved JSON draft, as emitted by explain
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("json"))]
    draft: Option<PathBuf>,
    /// Inline draft with ordered explicit fields
    #[usage(long)]
    draft_json: Option<String>,
    /// JSON file with authoritative host facts, task info or Mise template fields
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("json"))]
    context: Option<PathBuf>,
    /// Inline equivalent of --context. Only task execution fields are accepted inside env.
    #[usage(long)]
    context_json: Option<String>,
}

impl InvocationInput {
    fn read(
        &self,
        args: &[String],
    ) -> Result<(Option<crate::explain::Draft>, Option<crate::MiseContext>), String> {
        let draft = crate::explain::Draft::read(self.draft.as_deref(), self.draft_json.as_deref())?;
        if draft.is_some() && !args.is_empty() {
            return Err("supply either draft fields or arguments".into());
        }
        let context = read_context(self.context.as_deref(), self.context_json.as_deref())?;
        Ok((draft, context))
    }
}

/// Show what one call would receive: each value, where it came from and what is wrong
///
/// The argument tokens, origins and validation, as JSON, without running the script or task.
///
/// Put the draft arguments after `--`.
/// A report can describe invalid input, so check `valid` before using `usage`.
/// A null `valid` means live checks remain in `pending`.
/// Arguments and effective environment values can be sensitive.
#[derive(Args)]
#[usage(output(
    "json",
    framing = "json",
    media_type = "application/json",
    default,
    schema_fn = explain_report_schema
))]
pub struct Explain {
    #[usage(flatten)]
    input: InvocationInput,
    /// Usage KDL overlay to merge before inspecting a spec file
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    overlay: Vec<PathBuf>,
    /// HTTP mapping beside the spec
    #[usage(long)]
    http: Option<PathBuf>,
    /// Protocol mapping beside the spec
    #[usage(long)]
    protocol: Option<PathBuf>,
    /// Take the script as a public Mise task name, whatever file or directory shares it
    #[usage(long)]
    mise: bool,
    /// Script, public Mise task name or Usage KDL file
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    script: PathBuf,
    /// The script's arguments
    args: Vec<String>,
}

impl Run for Explain {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let (draft, context) = self.input.read(&self.args)?;
        let facts = context
            .as_ref()
            .map(crate::MiseContext::spec_context)
            .unwrap_or_default();
        let mapping = self.protocol.as_deref().or(self.http.as_deref());
        let mut report = if !self.mise && self.script.extension().is_some_and(|ext| ext == "kdl") {
            let explain = |args: &[String]| {
                crate::explain::wrapper::wrapper(&self.script, &self.overlay, mapping, args, &facts)
            };
            if let Some(draft) = &draft {
                // Drafts edit the public flags, including selectors that the
                // generated Nu wrapper supplies on behalf of its caller.
                let tree = crate::explain::wrapper::model_declarations(
                    &self.script,
                    &self.overlay,
                    mapping,
                    &facts,
                )
                .and_then(|assembled| nusage_model::task_model(&assembled, &facts))
                .map_err(|e| e.to_string())?;
                draft.preview(&tree, &[], explain)
            } else {
                explain(&self.args)
            }
        } else if mapping.is_some() || !self.overlay.is_empty() {
            return Err("overlays and protocol mappings require a spec file".into());
        } else {
            let task =
                crate::task_surface::Surface::target(&self.script, self.mise, context.as_ref())
                    .map_err(|e| e.to_string())?;
            match (&draft, task) {
                (Some(draft), task) => draft.for_target(&self.script, context.as_ref(), task),
                (None, Some(task)) => task.explain(&self.args),
                (None, None) => crate::explain::script(&self.script, &self.args, &facts),
            }
        }
        .map_err(|e| e.to_string())?;
        if draft.is_none() {
            crate::explain::attach(&mut report);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Run a script, wrapper or Mise task and stream its output as JSON Lines events
///
/// A wrapper is named by its `.kdl` spec file.
///
/// Pass the target's arguments after `--`.
/// The process inherits stdin unless `--stdin-null` is set. Output chunks are base64 encoded.
/// The exit status follows the child. Context is used for draft validation only.
/// The child inherits the live environment.
///
/// On Unix, keyboard Ctrl-C goes to the foreground child group.
/// For supervised cancellation, signal the observer directly or use `--timeout-ms`.
#[derive(Args)]
#[usage(output(
    "jsonl",
    framing = "jsonl",
    media_type = "application/jsonl",
    default,
    schema_fn = observe_event_schema
))]
pub struct Observe {
    #[usage(flatten)]
    input: InvocationInput,
    /// Run a task through Mise instead of a script through nus
    #[usage(long)]
    mise: bool,
    /// Usage KDL overlay to merge before running a spec file
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    overlay: Vec<PathBuf>,
    /// HTTP mapping beside a spec file
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    http: Option<PathBuf>,
    /// Protocol mapping beside a spec file
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    protocol: Option<PathBuf>,
    /// Cancel the process group after this many milliseconds
    #[usage(long)]
    timeout_ms: Option<u64>,
    /// Milliseconds to wait after a graceful cancellation signal before forcing termination
    #[usage(long)]
    grace_ms: Option<u64>,
    /// Milliseconds to keep draining stdout/stderr pipes after the child exits
    #[usage(long)]
    drain_ms: Option<u64>,
    /// Redirect child standard input from the null device instead of inheriting stdin
    #[usage(long)]
    stdin_null: bool,
    /// Script file, `.kdl` spec file, or, with --mise, a public task name
    target: PathBuf,
    /// Original argument words
    args: Vec<String>,
}

impl Observe {
    fn prepare(self, options: crate::observe::Options) -> Result<crate::observe::Prepared, String> {
        let (draft, context) = self.input.read(&self.args)?;
        let mapping = self.protocol.as_deref().or(self.http.as_deref());
        let is_kdl = !self.mise && self.target.extension().is_some_and(|ext| ext == "kdl");

        if self.mise && (!self.overlay.is_empty() || mapping.is_some()) {
            return Err("overlays and protocol mappings cannot be combined with --mise".into());
        }
        if !is_kdl && (!self.overlay.is_empty() || mapping.is_some()) {
            return Err("overlays and protocol mappings require a spec file".into());
        }
        if draft.is_none() && context.is_some() {
            return Err("observe uses --context only when rechecking a draft".into());
        }

        if self.mise {
            crate::task::task_name(&self.target).map_err(|why| why.to_string())?;
            let args = if let Some(draft) = draft {
                let task = crate::task_surface::Surface::named(&self.target, context.as_ref())
                    .map_err(|e| e.to_string())?;
                draft.mise_words(task)?
            } else {
                self.args
            };
            crate::task::single_task(&args)?;
            return Ok(crate::observe::Prepared::Mise {
                target: self.target,
                args,
            });
        }

        if is_kdl {
            if !self.target.is_file() {
                return Err(format!("expected a spec file: {}", self.target.display()));
            }
            let facts = context
                .as_ref()
                .map(crate::MiseContext::spec_context)
                .unwrap_or_default();
            let explain = |words: &[String]| {
                crate::explain::wrapper::wrapper(
                    &self.target,
                    &self.overlay,
                    mapping,
                    words,
                    &facts,
                )
            };
            let report = if let Some(draft) = &draft {
                let tree = crate::explain::wrapper::model_declarations(
                    &self.target,
                    &self.overlay,
                    mapping,
                    &facts,
                )
                .and_then(|assembled| nusage_model::task_model(&assembled, &facts))
                .map_err(|e| e.to_string())?;
                draft
                    .preview(&tree, &[], explain)
                    .map_err(|e| e.to_string())?
            } else {
                explain(&self.args).map_err(|e| e.to_string())?
            };
            if report.valid == Some(false) || !report.fallbacks_applied || report.builtin.is_some()
            {
                let label = if draft.is_some() {
                    "invalid draft"
                } else {
                    "invalid wrapper arguments"
                };
                let diagnostics =
                    serde_json::to_string(&report.diagnostics).unwrap_or_else(|_| "[]".to_owned());
                return Err(format!("{label}: {diagnostics}"));
            }
            let argv = report
                .argv
                .ok_or_else(|| "missing wrapper argv".to_string())?;
            let Some((bin, args)) = argv.split_first() else {
                return Err("wrapper spec resolved no command".into());
            };
            if bin.is_empty() {
                return Err("wrapper spec declares no executable `bin`".into());
            }
            if let Some(mapping) = mapping {
                // Validation context is for draft validation only; live execution
                // resolves defaults and environment variables against the live environment.
                let live = crate::SpecContext::default();
                return crate::observe::prepare_protocol_wrapper(
                    &self.target,
                    &self.overlay,
                    mapping,
                    &argv,
                    &live,
                    options.stdin_null,
                );
            }
            return Ok(crate::observe::Prepared::BinaryWrapper {
                bin: bin.clone(),
                args: args.to_vec(),
            });
        }

        // A missing file must never be reinterpreted as a nus subcommand.
        if !self.target.is_file() {
            return Err(format!("expected a script file: {}", self.target.display()));
        }
        let args = if let Some(draft) = draft {
            draft.words(&self.target, context.as_ref(), None)?
        } else {
            self.args
        };
        Ok(crate::observe::Prepared::Script {
            target: std::path::absolute(&self.target).map_err(|e| e.to_string())?,
            args,
        })
    }
}

impl Run for Observe {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        let options = crate::observe::Options {
            timeout_ms: self.timeout_ms,
            grace_ms: self.grace_ms,
            drain_ms: self.drain_ms,
            stdin_null: self.stdin_null,
        };
        let prepared = match self.prepare(options) {
            Ok(prepared) => prepared,
            Err(message) => return crate::observe::validation_failure(&message),
        };
        crate::observe::run(prepared, options)
    }
}

/// List the scripts a script calls and what handles each of its commands, as JSON
///
/// The same analysis as the interpreter and language server, without running the script.
/// It does not say whether a script is correct: what Nushell's parser reports, such as a syntax or type error, is a finding of `check` only.
/// Calls are resolved command shadows, not a complete dependency graph; paths are absolute and finding spans are UTF-8 byte offsets.
/// Header and call findings remain structured data in the result.
#[derive(Args)]
#[usage(output(
    "json",
    framing = "json",
    media_type = "application/json",
    default,
    schema_fn = inspection_schema
))]
pub struct Inspect {
    /// JSON file with authoritative host facts, as for plan
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("json"))]
    context: Option<PathBuf>,
    /// Inline equivalent of --context
    #[usage(long)]
    context_json: Option<String>,
    /// Additional `.usage.kdl` spec files declaring `nusage-error` contracts
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    spec: Vec<PathBuf>,
    /// The script whose shebang names `nus`
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    script: PathBuf,
}

impl Run for Inspect {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let context = read_context(self.context.as_deref(), self.context_json.as_deref())?;
        let inspection = crate::inspect::with_context(
            &self.script,
            &context.unwrap_or_default().spec_context(),
            &self.spec,
        )
        .map_err(|e| e.to_string())?;
        println!(
            "{}",
            serde_json::to_string_pretty(&inspection).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Show what one call would do: its effects, what it requires and the program left to run
///
/// Statically audits effects, capability requirements, external authorities, mise tools, and `@const` purity, and partially evaluates a script into its tri-state `Analysis` and canonical residual Nushell program.
///
/// Combines Phase A (AST-based effect/requirement/authority/tool-graph audit using `.usage.kdl` `nusage-effect`, `nusage-require`, `nusage-input`, and `nusage-error` metadata) with Phase B (invocation-time partial evaluation folding concrete arguments and stripping dead branches).
/// Put the script's concrete CLI arguments after `--`, supply structured bindings with `--args-json`, supply an explicit pipeline value (including `null`) with `--input-json`, or supply an authoritative host `MiseContext` via `--context` / `--context-json`.
#[derive(Args)]
#[usage(output(
    "json",
    framing = "json",
    media_type = "application/json",
    default,
    schema_fn = plan_report_schema
))]
#[usage(output(
    "text",
    framing = "text",
    media_type = "text/plain",
    select = "--residual"
))]
pub struct Plan {
    #[usage(flatten)]
    input: InvocationInput,
    /// Take the script as a public Mise task name, whatever file shares it
    #[usage(long)]
    mise: bool,
    /// The script file path, or an active colon-scoped mise task name (e.g. `nusage:mise:capture`)
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    script: PathBuf,
    /// Additional `.usage.kdl` effect/requirement/error catalog files to load
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    spec: Vec<PathBuf>,
    /// Additional declared tool names on top of host/workspace mise `[tools]`
    #[usage(long)]
    tool: Vec<String>,
    /// Bind an `$env` entry as `KEY=VALUE` (JSON literal or plain string)
    #[usage(long)]
    var: Vec<String>,
    /// Host-provided capability name (discharges matching `nusage-require` without erasing `nusage-effect`)
    #[usage(long)]
    capability: Vec<String>,
    /// Validate saved script bindings (`cmd`, `args`, `flags`) or bind ordinary Nu parameters.
    /// Omitted script fields use declared defaults without consulting the environment.
    #[usage(long)]
    args_json: Option<String>,
    /// Explicit JSON value supplied on pipeline input (`$in`); omitted means absent input, whereas `null` is a present finite `null` value
    #[usage(long)]
    input_json: Option<String>,
    /// Explicit workspace root directory (auto-discovered when absent)
    #[usage(long, value_hint = usage_rs::ValueHint::DirPath)]
    workspace: Option<PathBuf>,
    /// Print only the canonical residual Nushell script instead of the JSON report
    #[usage(long)]
    residual: bool,
    /// Exit non-zero if analysis is unsupported, effects are unknown, the residual does not parse, or any error diagnostic or undeclared tool is found
    #[usage(long)]
    strict: bool,
    /// Concrete arguments to bind against the script's `#USAGE` header (or Mise task spec)
    args: Vec<String>,
}

impl Run for Plan {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let mut vars = std::collections::BTreeMap::new();
        for raw in &self.var {
            let (k, v) = crate::plan::parse_kv(raw)?;
            vars.insert(k, v);
        }
        let args_json = match &self.args_json {
            Some(raw) => match serde_json::from_str::<serde_json::Value>(raw) {
                Ok(serde_json::Value::Object(map)) => Some(map),
                Ok(_) => return Err("--args-json must be a JSON object".into()),
                Err(err) => return Err(format!("invalid --args-json: {err}")),
            },
            None => None,
        };
        let pipeline_input = match &self.input_json {
            Some(raw) => {
                let value = serde_json::from_str::<serde_json::Value>(raw)
                    .map_err(|err| format!("invalid --input-json: {err}"))?;
                crate::PipelineInput::Present { value }
            }
            None => crate::PipelineInput::Absent,
        };
        let (draft, context) = self.input.read(&self.args)?;
        if draft.is_some() && args_json.is_some() {
            return Err("supply either a draft, --args-json or arguments".into());
        }
        let options = crate::PlanOptions {
            specs: self.spec,
            tools: self.tool,
            vars,
            capabilities: self.capability,
            args_json,
            pipeline_input,
            cli_args: self.args,
            workspace_root: self.workspace,
            context,
            mise: self.mise,
        };
        let report = crate::plan::plan_with_draft(&self.script, &options, draft.as_ref())
            .map_err(|e| e.to_string())?;
        if self.residual {
            if !report.partial_eval.residual_script.is_empty() {
                println!("{}", report.partial_eval.residual_script);
            }
        } else {
            println!(
                "{}",
                serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
            );
        }
        if self.strict {
            let has_err = report.diagnostics.iter().any(|d| d.level == "error");
            let has_undeclared = !report.static_audit.tools.undeclared.is_empty();
            let is_unsupported = report.analysis.kind == crate::AnalysisKind::Unsupported;
            let is_unknown = report.analysis.effect_status == crate::EffectStatus::Unknown
                || report.partial_eval.verdict == "unknown";
            let unparseable = !report.partial_eval.residual_parses;
            if has_err || has_undeclared || is_unsupported || is_unknown || unparseable {
                std::process::exit(1);
            }
        }
        Ok(())
    }
}

/// Print the line that stands in for a script's first where Nushell checks it
///
/// For an editor or a linter: with this line in place of the shebang, Nushell checks the script as nusage runs it.
/// The line imports the modules the script's calls name, declares `$usage` with its type, the host record `$mise` and the typed commands for the scripts it calls.
/// Every other line stays where it was.
/// What the calls get wrong goes to standard error, a line each, `<script>:<line>:<column>: <what>`.
#[derive(Args)]
#[usage(output("text", framing = "text", media_type = "text/plain", default))]
pub struct Prelude {
    /// Supply template, task type and mount facts as JSON
    #[usage(long)]
    context_json: Option<String>,
    /// The script, whose shebang names `nus`
    #[usage(value_hint = usage_rs::ValueHint::FilePath)]
    script: PathBuf,
    /// Print what the interpreter `source`s before the script instead: the imports of the modules its calls name, and the shadows, each running its script by its absolute path
    #[usage(long)]
    run: bool,
}

impl Run for Prelude {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let context = facts(self.context_json.as_deref())?;
        if self.run {
            print!(
                "{}",
                crate::prelude::definitions(&self.script, Some(&context))
                    .map_err(|e| e.to_string())?
            );
            return Ok(());
        }
        let (line, findings) =
            crate::prelude_with_context(&self.script, &context).map_err(|e| e.to_string())?;
        println!("{line}");
        for finding in findings {
            eprintln!("{finding}");
        }
        Ok(())
    }
}

pub(crate) fn read_context(
    path: Option<&std::path::Path>,
    json: Option<&str>,
) -> Result<Option<crate::MiseContext>, String> {
    match (path, json) {
        (Some(_), Some(_)) => Err("pass either --context or --context-json, not both".into()),
        (Some(path), None) => {
            let raw = std::fs::read_to_string(path)
                .map_err(|err| format!("{}: cannot read context: {err}", path.display()))?;
            crate::parse_context_json(&raw).map(Some)
        }
        (None, raw) => raw.map(crate::parse_context_json).transpose(),
    }
}

pub(crate) fn optional_facts(json: Option<&str>) -> Result<Option<crate::SpecContext>, String> {
    json.map(crate::parse_context_json)
        .transpose()
        .map(|ctx| ctx.map(|ctx| ctx.spec_context()))
}

pub(crate) fn facts(json: Option<&str>) -> Result<crate::SpecContext, String> {
    optional_facts(json).map(Option::unwrap_or_default)
}

/// List the values a task type suggests for an argument, by running its search
///
/// The suggestions of a trusted task type, as NUON, from its Nu `search` export.
#[derive(Args)]
#[usage(output("nuon", media_type = "application/nuon", default))]
pub struct Search {
    /// An authoritative set of task_types, as for check. Omit to use active, trusted Mise tasks.
    #[usage(long)]
    context_json: Option<String>,
    /// The colon-scoped task type
    task: String,
    /// Search prefix
    prefix: Option<String>,
}

impl Run for Search {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        if !nusage_spec::is_task_type_name(&self.task) {
            return Err("expected a colon-scoped task type".into());
        }
        let mut providers = if let Some(raw) = &self.context_json {
            facts(Some(raw))?.task_types
        } else {
            crate::mise_host::search_provider(&self.task)?
        };
        let supplied = providers
            .remove(&self.task)
            .ok_or_else(|| format!("task type {} missing from supplied context", self.task))?;
        let tt = nusage_model::TaskType::from_module(&self.task, &supplied)?;
        crate::interpret::search(&tt, self.prefix.as_deref().unwrap_or_default())
    }
}

/// Serve Nushell's language server for the scripts nusage runs
///
/// For an editor, in place of `nu --lsp`, which it starts and stands in front of.
/// A script whose shebang names `nus` reaches Nushell with its first line replaced by the line `nus prelude` writes, so Nushell knows `$usage` and holds each call of another script to that script's header; what the header and the calls get wrong joins Nushell's diagnostics, and a definition of a called script leads to it.
/// Every other line is the editor's, and any other document passes as it is.
/// Arguments after `--` go to `nu --lsp`.
#[derive(Args)]
pub struct Lsp {
    /// Additional `.usage.kdl` spec files declaring `nusage-error` contracts
    #[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("kdl"))]
    spec: Vec<PathBuf>,
    /// Arguments for `nu --lsp`, such as `--config <file>`
    args: Vec<String>,
}

impl Run for Lsp {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let code = crate::lsp_with_specs(&self.args, &self.spec).map_err(|err| err.to_string())?;
        std::process::exit(code)
    }
}

/// Run a script or command with `nu`'s own flags, or stand in for `nu`
///
/// The arguments are Nushell's, flags included, read by Nushell's own command line.
/// `nus nu [flags] -c <script> [-- <args>...]` and `nus nu [flags] <script.nu> [args...]` run the script as `nus <script>` does, a shebang or none, in a Nushell with those flags: `$usage` from its `#USAGE` header, `$mise` in a Mise task, and its declared input, output and errors.
/// Mise runs inline tasks so with `shell = "nus nu -n -c"`, or `shell = "nus nu -c"` for a Nushell that loads what `nu -c` loads.
/// One with no header, sidecar or `nus` shebang is `nu`'s, arguments and standard input included, unless it reads `$mise` in a Mise task.
/// Every word after the script is the script's, `--lsp` and `--help` too.
///
/// It stands in for `nu` in a command wrapper, such as mise's `[wrappers.nu]` with `args = ["nu"]`, so an editor that starts `nu --lsp` gets nusage's language server unasked: kakehashi with nusage's layer when kakehashi is on PATH, which highlights a script's header and bridges the script to `nus lsp`, else `nus lsp` alone.
/// Anything else, a prompt, `--help` or `--version`, is `nu` itself, as it was asked for.
#[derive(Args)]
pub struct Nu {
    /// Nushell's arguments
    args: Vec<String>,
}

impl Run for Nu {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let code = crate::nu(&self.args).map_err(|err| err.to_string())?;
        std::process::exit(code)
    }
}

/// Print what activates mise and nusage in a shell, in place of `mise activate`
///
/// For Nushell, `nu`, save it beside Nushell's configuration, `nus activate nu | save --force ($nu.default-config-dir | path join nus.nu)`, and use it from `config.nu` instead of `mise activate nu`'s: `use ($nu.default-config-dir | path join nus.nu)`.
/// It is one file for every nusage and machine, so it is saved once, or linked into place.
/// The environment mise resolves for the working directory and `MISE_ENV` is then an overlay, and the typed commands of the packages it names, as `nus modules` writes them, another.
/// Before each prompt a hook asks mise for the environment and, when it changed, hides the last environment's overlays and uses this one's, so the line after a `cd` has them and leaving takes away all they set.
/// What is set at the prompt lands in the overlay `prompt` above them, and stays; it has `mise shell`.
/// Only an interactive shell is activated.
#[derive(Args)]
#[usage(output("text", framing = "text", media_type = "text/plain", default))]
pub struct Activate {
    /// The shell: `nu`
    #[usage(value_enum)]
    shell: crate::activate::Shell,
}

impl Run for Activate {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        print!("{}", self.shell.script());
        Ok(())
    }
}

/// Select a task's structured reader for the Nu activation
#[derive(Args)]
#[usage(output(
    "json",
    framing = "json",
    media_type = "application/json",
    default,
    schema_fn = mise_output_schema
))]
#[usage(output("nuon", media_type = "application/nuon", select = "--decode"))]
#[usage(output(
    "text",
    framing = "text",
    media_type = "text/plain",
    select = "--module"
))]
pub struct MiseOutput {
    /// Emit the Nu command for the interactive prompt overlay
    #[usage(long)]
    module: bool,
    /// Validate and restore a schema-backed response from the Nu wrapper
    #[usage(long)]
    decode: bool,
    /// Trust the project the way the `mise run` that follows does, instead of failing in an untrusted one
    #[usage(long)]
    trust: bool,
    /// Original arguments to mise run, after the delimiter
    words: Vec<String>,
}

impl Run for MiseOutput {
    type Output = Result<(), String>;
    fn run(self) -> Self::Output {
        if self.module {
            print!(
                "{}",
                crate::mise_output::module(std::path::Path::new("nus"))
            );
            return Ok(());
        }
        crate::mise_output::run(
            self.decode,
            self.words,
            crate::task::Lookup::trusting(self.trust),
        )
    }
}

/// Print the current task's $mise record as JSON for generated modules
///
/// Reads the task exports at invocation time. Project variables may contain sensitive values.
#[derive(Args)]
#[usage(output("json", framing = "json", media_type = "application/json", default))]
pub struct MiseContext;

impl Run for MiseContext {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let binding = crate::mise_host::task_binding()?.ok_or(
            "the script needs $mise, but this invocation has no Mise task context (MISE_TASK_* or NUS_MISE_VARS)",
        )?;
        println!("{}", serde_json::Value::Object(binding));
        Ok(())
    }
}

/// Print a module that exports the modules of the packages on PATH and those `NUS_MODULES` names, for `overlay use`
///
/// A module that cannot be used, such as one whose tool `NUS_TOOLS` gives at another version than it was generated from, is left out, and why is said on standard error.
#[derive(Args)]
#[usage(output("text", framing = "text", media_type = "text/plain", default))]
pub struct Modules;

impl Run for Modules {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let (modules, left) = crate::modules::every();
        for why in &left {
            eprintln!("nus: {why}");
        }
        for line in crate::modules::exports(&modules) {
            println!("{line}");
        }
        Ok(())
    }
}
