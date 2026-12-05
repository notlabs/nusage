//! The command line: the subcommands of `nus`, as usage-rs derives them, and what each runs.
//! Here rather than in `main.rs` so that the CLI's own usage spec, [`Nusage::to_kdl`], is a library value: a plugin takes its signatures from it, so a command inside Nushell and the same command on the command line are one interface, declared once.

use std::path::PathBuf;

use usage_rs::{Args, Cli, Run, Subcommands};

/// Typed Nushell commands from usage-annotated scripts
///
/// As an interpreter, `nus <script> [args...]` runs a script whose first line is `#!/usr/bin/env nus`: the arguments are parsed against its `#USAGE` header and the script runs in Nushell with its `$usage` record, as the generated module would run it.
///
/// The script runs in the `nu` on PATH.
/// Such a script calls another by its path, `./x.nu ...`, or as `nus x.nu ...` or `nu x.nu ...`: the call is that script's typed command, which runs it in the same Nushell and returns its value typed, while what it prints passes through.
/// The path is the calling script's, not the working directory's: `./x.nu` is the script beside it, wherever it runs from.
/// `^./x.nu` is the plain external, which returns text.
#[derive(Cli)]
#[usage(name = "nus", bin = "nus", version)]
pub struct Nusage {
    #[usage(subcommand)]
    pub command: Commands,
}

#[derive(Subcommands)]
#[usage(run)]
pub enum Commands {
    Generate(Generate),
    Spec(Spec),
    Model(Model),
    Check(Check),
    Overlay(Overlay),
    Lsp(Lsp),
    Nu(Nu),
    Activate(Activate),
    Modules(Modules),
    Parse(Parse),
    Prelude(Prelude),
    Inspect(Inspect),
    Plan(Plan),
    Validate(Validate),
}

/// Write the module for a script, a tree of scripts, or a usage spec of a binary
///
/// A script's interface is the `#USAGE` header at the top of the file.
/// A directory is a tree: its `mod.nu` is the root command, each `x.nu` the subcommand `x`, each subdirectory with its own `mod.nu` a group.
/// The module defines one typed command per script whose body hands the script its `$usage` record and `run`s it.
/// A `.kdl` spec file describes a binary on PATH: the module defines a command per command of the binary that runs it and decodes its output; write it as `<bin>.nu` and `use <bin>.nu *`.
#[derive(Args)]
pub struct Generate {
    /// The script, the directory of scripts, or the `.kdl` spec file
    source: PathBuf,
    /// Where to write the module; `run` paths are relative to it. Standard output when absent
    #[usage(long, short = 'o')]
    out: Option<PathBuf>,
    /// A usage KDL document merged onto the spec file first: a `cmd` merges into the command of the same name, any other node replaces the one with the same name and first argument.
    /// For outputs, selectors, media types, schemas, type annotations and `nusage-decode` pipelines a spec one does not own lacks; an `output`'s `nusage-args` child holds the words that ask for it where a `select` cannot, such as `--no-graph --template 'json(self)'`, and the wrapper owns the flags they name
    #[usage(long)]
    overlay: Vec<PathBuf>,
    /// The HTTP mapping beside a spec that describes a service, `<name>.http.kdl` as `openapi-usage` writes it: then each command's wrapper sends the request the mapping says, with the body as its input, and decodes the response as a binary's output.
    /// The service's base URL and credentials come from the environment, `$env.<NAME>_URL` and `$env.<NAME>_TOKEN`, as the module's helpers say
    #[usage(long)]
    http: Option<PathBuf>,
}

impl Run for Generate {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let module = crate::generate_with(
            &self.source,
            self.out.as_deref(),
            &self.overlay,
            self.http.as_deref(),
        )
        .map_err(|e| e.to_string())?;
        match &self.out {
            Some(out) => {
                std::fs::write(out, module).map_err(|err| format!("{}: {err}", out.display()))
            }
            None => {
                print!("{module}");
                Ok(())
            }
        }
    }
}

/// Print the assembled usage spec of a script or a tree, as KDL
///
/// The tree's per-file headers merged into one spec, which every usage tool can read.
#[derive(Args)]
pub struct Spec {
    /// The script, the directory of scripts, or the `.kdl` spec file
    source: PathBuf,
    /// A usage KDL document merged onto the spec file first, as for `generate`
    #[usage(long)]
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

/// Print the command model of a script, a tree or a spec, as NUON
///
/// What a target is handed: every command with its parameters, their types and defaults, its output and how a binary's or a service's is selected and decoded, and what runs when it is called, after every decision between usage's vocabulary and a Nushell signature is made and before any Nushell is written.
/// `spec` prints the stage before it, `generate` the one after.
#[derive(Args)]
pub struct Model {
    /// The script, the directory of scripts, or the `.kdl` spec file
    source: PathBuf,
    /// A usage KDL document merged onto the spec file first, as for `generate`
    #[usage(long)]
    overlay: Vec<PathBuf>,
    /// The HTTP mapping beside the spec, as for `generate`
    #[usage(long)]
    http: Option<PathBuf>,
}

impl Run for Model {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let model = crate::model(&self.source, &self.overlay, self.http.as_deref())
            .map_err(|e| e.to_string())?;
        println!("{model}");
        Ok(())
    }
}

/// Check a generated module against the spec of its source
///
/// Every command the spec shows must be a definition with the spec's positionals, flags and completers, named as `generate` names them, with its description once.
/// The spec is read by usage itself, so this holds the generator to usage rather than to its own model; `generate` runs the same check on what it writes.
#[derive(Args)]
pub struct Check {
    /// The script, the directory of scripts, or the `.kdl` spec file the module was generated from
    source: PathBuf,
    /// The generated module
    module: PathBuf,
    /// A usage KDL document merged onto the spec file first, as for `generate`
    #[usage(long)]
    overlay: Vec<PathBuf>,
    /// The HTTP mapping beside the spec, as for `generate`
    #[usage(long)]
    http: Option<PathBuf>,
}

impl Run for Check {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        crate::check(
            &self.source,
            &self.overlay,
            self.http.as_deref(),
            &self.module,
        )
        .map_err(|e| e.to_string())
    }
}

/// Print an overlay declaring a framed output for every command that has a switch
///
/// For a binary whose spec declares no `output` but whose commands share a switch that selects one, such as `--json`: every command with the switch gets `output <framing> framing=<framing> select=<switch>`, so its wrapper asks for and decodes that output.
/// Save it and pass it to `generate --overlay`; a second overlay adds the types.
/// A command already declaring such an output is left alone.
#[derive(Args)]
pub struct Overlay {
    /// The `.kdl` spec file
    source: PathBuf,
    /// A usage KDL document merged onto the spec file first, as for `generate`
    #[usage(long)]
    overlay: Vec<PathBuf>,
    /// The switch that selects the output, with its dashes, so written `--switch=--json`
    #[usage(long)]
    switch: String,
    /// The output's framing: `json` for one document, `jsonl` for one per line
    #[usage(long)]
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

/// Hold JSON documents to a JSON Schema
///
/// The schema is held to its metaschema first, then each document to the schema; `-` is standard input, and no document holds the schema alone.
/// Every finding is a line, `<document>:<path>: <what>`, and any finding is exit code 1; a check that did not run, for a schema or document that cannot be read or a schema its metaschema refuses, is exit code 2.
/// What a binary prints for an `output` whose schema a spec or overlay declares can be held to that schema this way, before a module decodes it.
#[derive(Args)]
pub struct Validate {
    /// The JSON Schema
    schema: PathBuf,
    /// The JSON documents, `-` for standard input
    documents: Vec<PathBuf>,
    /// Read each document as JSON lines: every line that is not blank is a document of its own, and a finding names the line, `<document>:<line>:<path>: <what>`
    #[usage(long)]
    lines: bool,
}

impl Run for Validate {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let findings = match crate::validate(&self.schema, &self.documents, self.lines) {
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

/// Print the `$usage` record a script would see for the arguments, as NUON
///
/// What `nus <script> [args...]` hands the script, without running it: the arguments parsed by usage against the `#USAGE` header.
/// Put the script's arguments after `--`.
#[derive(Args)]
pub struct Parse {
    /// The script
    script: PathBuf,
    /// The script's arguments
    args: Vec<String>,
}

impl Run for Parse {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        match crate::parse(&self.script, &self.args).map_err(|e| e.to_string())? {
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

/// Inspect a script's resolved calls and findings as JSON, without running it
///
/// The same analysis as the interpreter and language server.
/// Calls are resolved command shadows, not a complete dependency graph; paths are absolute and finding spans are UTF-8 byte offsets.
/// Header and call findings remain structured data in the result.
#[derive(Args)]
pub struct Inspect {
    /// The script whose shebang names nusage
    script: PathBuf,
}

impl Run for Inspect {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let inspection = crate::inspect(&self.script).map_err(|e| e.to_string())?;
        println!(
            "{}",
            serde_json::to_string_pretty(&inspection).map_err(|e| e.to_string())?
        );
        Ok(())
    }
}

/// Statically audit effects, external authorities, mise tools, and `@const` purity, and partially evaluate a script into its canonical residual Nushell program
///
/// Combines Phase A (AST-based effect/authority/tool-graph audit using `.usage.kdl` `nusage-effect` metadata) with Phase B (invocation-time partial evaluation folding concrete arguments and stripping dead branches).
/// Put the script's concrete CLI arguments after `--`, or supply structured bindings with `--args-json`.
#[derive(Args)]
pub struct Plan {
    /// The script file path, or a colon-scoped mise task name (e.g. `knowledge:export`)
    script: PathBuf,
    /// Additional `.usage.kdl` effect catalog files to load on top of workspace discovery
    #[usage(long)]
    spec: Vec<PathBuf>,
    /// Additional declared tool names on top of workspace mise `[tools]`
    #[usage(long)]
    tool: Vec<String>,
    /// Concrete `$env` / template var override as `KEY=VALUE` (JSON literal or plain string)
    #[usage(long)]
    var: Vec<String>,
    /// Explicit JSON object of argument bindings (overrides CLI arg parsing)
    #[usage(long)]
    args_json: Option<String>,
    /// Explicit workspace root directory (auto-discovered when absent)
    #[usage(long)]
    workspace: Option<PathBuf>,
    /// Print only the canonical residual Nushell script instead of the JSON report
    #[usage(long)]
    residual: bool,
    /// Exit non-zero if any error diagnostic, undeclared tool, or `unknown` effect verdict is found
    #[usage(long)]
    strict: bool,
    /// Concrete arguments to bind against the script's `#USAGE` header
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
        let options = crate::PlanOptions {
            specs: self.spec,
            tools: self.tool,
            vars,
            args_json,
            cli_args: self.args,
            workspace_root: self.workspace,
        };
        let report = crate::plan(&self.script, &options).map_err(|e| e.to_string())?;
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
            let is_unknown = report.partial_eval.verdict == "unknown";
            if has_err || has_undeclared || is_unknown {
                std::process::exit(1);
            }
        }
        Ok(())
    }
}

/// Print the line that stands in for a script's first where Nushell checks it
///
/// For an editor or a linter: with this line in place of the shebang, Nushell checks the script as nusage runs it.
/// The line binds `$usage` with its type, and defines a shadow for each script the script calls by its path, as `./x.nu`, `nus x.nu` or `nu x.nu`: that script's typed command, named as the call writes it, which the interpreter and the module define too.
/// Every other line stays where it was.
/// What the calls get wrong goes to standard error, a line each, `<script>:<line>:<column>: <what>`.
#[derive(Args)]
pub struct Prelude {
    /// The script, whose shebang names nusage
    script: PathBuf,
    /// Print the definitions the interpreter `source`s before the script instead: the shadows, each running its script by its absolute path
    #[usage(long)]
    run: bool,
}

impl Run for Prelude {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        if self.run {
            print!(
                "{}",
                crate::prelude_run(&self.script).map_err(|e| e.to_string())?
            );
            return Ok(());
        }
        let (line, findings) = crate::prelude(&self.script).map_err(|e| e.to_string())?;
        println!("{line}");
        for finding in findings {
            eprintln!("{finding}");
        }
        Ok(())
    }
}

/// Serve Nushell's language server for the scripts nusage runs
///
/// For an editor, in place of `nu --lsp`, which it starts and stands in front of.
/// A script whose shebang names nusage reaches Nushell with its first line replaced by the line `nusage prelude` writes, so Nushell knows `$usage` and holds each call of another script to that script's header; what the header and the calls get wrong joins Nushell's diagnostics, and a definition of a called script leads to it.
/// Every other line is the editor's, and any other document passes as it is.
/// Arguments after `--` go to `nu --lsp`.
#[derive(Args)]
pub struct Lsp {
    /// Arguments for `nu --lsp`, such as `--config <file>`
    args: Vec<String>,
}

impl Run for Lsp {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        let code = crate::lsp(&self.args).map_err(|err| err.to_string())?;
        std::process::exit(code)
    }
}

/// Run as `nu`, in Nushell's place
///
/// For a command wrapper that starts every `nu` as `nus nu`, such as mise's `[wrappers.nu]` with `args = ["nu"]`, so an editor that starts `nu --lsp` gets nusage's language server unasked: kakehashi with nusage's layer when kakehashi is on PATH, which highlights a script's header and bridges the script to `nus lsp`, else `nus lsp` alone.
/// Anything else is `nu` itself, as it was asked for.
/// The arguments are Nushell's, flags included, read by Nushell's own command line.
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
pub struct Activate {
    /// The shell: `nu`
    shell: String,
}

impl Run for Activate {
    type Output = Result<(), String>;

    fn run(self) -> Self::Output {
        print!("{}", crate::activate::script(&self.shell)?);
        Ok(())
    }
}

/// Print a module that exports every package `NUS_MODULES` names, for `overlay use`
///
/// A package whose tool `NUS_TOOLS` gives at another version than the package was generated from is left out, and why is said on standard error, so a session has the rest.
#[derive(Args)]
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
