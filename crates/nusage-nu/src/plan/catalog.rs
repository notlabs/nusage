//! Effect lattice, Nushell builtin effect table, and CLI effect catalog resolution.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use nusage_spec::effect::parse_catalog_kdl;
use nusage_spec::errors::{effective_errors, parse_catalog_kdl as parse_errors_catalog_kdl};
use nusage_spec::protocol::{McpOpKind, McpTransport, Protocol, RpcTransport, read_protocol};
use nusage_spec::require::{
    effective_requirements, parse_catalog_kdl as parse_requirements_catalog_kdl,
};
use nusage_spec::{
    CommandErrors, CommandPath, CommandRequirements, EffectKind, EffectSpec, ErrorSpec,
    RequirementSpec,
};

/// Monotone effect classification derived from a set of effect entries.
/// Policy decisions (caching, auto-convergence, gating) belong to Mise/Bri, not nusage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub verdict: String,
}

/// Map a set of `(kind, authority)` pairs onto the top-level effect verdict.
pub fn classify_effects<'a>(
    effects: impl IntoIterator<Item = (EffectKind, &'a str)>,
) -> Classification {
    let mut max_rank = 0u8;
    for (kind, auth) in effects {
        let r = kind.rank(auth);
        if r > max_rank {
            max_rank = r;
        }
    }
    let verdict = match max_rank {
        0 => "pure",
        1 | 2 => "workspace",
        3 => "observe",
        4 => "mutate",
        _ => "unknown",
    };
    Classification {
        verdict: verdict.into(),
    }
}

/// Parse a Windows drive prefix (`C:\...`, `C:/...`, or drive-relative `C:foo`).
fn parse_windows_drive(path: &str) -> Option<(u8, bool, &str)> {
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = bytes[0].to_ascii_lowercase();
        let rooted = matches!(bytes.get(2), Some(b'\\' | b'/'));
        let rest = if rooted { &path[3..] } else { &path[2..] };
        Some((drive, rooted, rest))
    } else {
        None
    }
}

/// Lexically normalize an already-trusted `workspace_root` path body into components.
fn normalize_root_components(rest: &str) -> Vec<&str> {
    let mut comps = Vec::new();
    for seg in rest.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                comps.pop();
            }
            s => comps.push(s),
        }
    }
    comps
}

/// Check whether a concrete path escapes the workspace (e.g. `~`, `..` traversal, any absolute POSIX/Windows/UNC path outside `workspace_root`, or a sibling prefix collision such as `/home/u/app2` against `/home/u/app`).
pub fn is_external_fs_path(path: &str, workspace_root: &str) -> bool {
    if path.is_empty() || path.starts_with('~') {
        return true;
    }
    // Reject any `..` or Nu multi-dot (`...`, `....`, etc.) parent traversal segment unconditionally (symlinks make lexical folding unsound).
    if path
        .split(['/', '\\'])
        .any(|seg| seg.len() >= 2 && seg.bytes().all(|b| b == b'.'))
    {
        return true;
    }
    // Reject UNC, device, and backslash-rooted paths.
    if path.starts_with("\\\\") || path.starts_with("//") || path.starts_with('\\') {
        return true;
    }
    // Windows drive paths (`C:\...`, `C:/...`, or drive-relative `C:foo`).
    if let Some((drive, rooted, rest)) = parse_windows_drive(path) {
        if !rooted {
            return true;
        }
        let Some((root_drive, root_rooted, root_rest)) = parse_windows_drive(workspace_root) else {
            return true;
        };
        if drive != root_drive || !root_rooted {
            return true;
        }
        let root_comps = normalize_root_components(root_rest);
        if root_comps.is_empty() {
            return true;
        }
        let path_comps: Vec<&str> = rest
            .split(['/', '\\'])
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        return !path_comps.starts_with(&root_comps);
    }
    // Any POSIX absolute path is external unless strictly contained component-wise in a non-empty POSIX `workspace_root`.
    if path.starts_with('/') {
        if !workspace_root.starts_with('/') || workspace_root.starts_with("//") {
            return true;
        }
        let root_comps = normalize_root_components(workspace_root);
        if root_comps.is_empty() {
            return true;
        }
        let path_comps: Vec<&str> = path
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        return !path_comps.starts_with(&root_comps);
    }
    false
}

/// Effect lookup result for a Nushell builtin command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinEffect {
    pub kind: EffectKind,
    pub authority: String,
    pub reads: Vec<String>,
    pub writes: Vec<String>,
}

/// Static effect table for Nushell built-in commands with a single optional concrete path.
///
/// Uses a closed allowlist of pure Nushell builtins; unlisted builtins conservatively return [`EffectKind::Unknown`].
#[cfg(test)]
fn lookup_builtin_effect(
    cmd_name: &str,
    concrete_path: Option<&str>,
    workspace_root: &str,
) -> BuiltinEffect {
    lookup_builtin_effect_paths(cmd_name, &[concrete_path], workspace_root)
}

/// Static effect table for Nushell built-in commands that may inspect or modify multiple paths (such as `cp`, `mv`, `rm`, `mkdir`, `touch`, or 0-arg `ls`/`du`).
///
/// An empty `paths` slice represents a 0-argument invocation (allowing `ls`/`du` to default to `"."`); a `None` element represents a dynamic/unresolved path argument, which is treated conservatively as external filesystem access.
pub fn lookup_builtin_effect_paths(
    cmd_name: &str,
    paths: &[Option<&str>],
    workspace_root: &str,
) -> BuiltinEffect {
    let impure = match cmd_name {
        // Network
        "http get" | "http head" | "http options" | "port" | "version check" => {
            Some((EffectKind::Observe, "network"))
        }
        "http post" | "http put" | "http patch" | "http delete" => {
            Some((EffectKind::Mutate, "network"))
        }
        "http" => Some((EffectKind::Observe, "network")),
        _ if cmd_name.starts_with("http ") => Some((EffectKind::Observe, "network")),

        // Clock / time
        "date now" | "sleep" | "timeit" | "date humanize" | "date from-human"
        | "date to-timezone" | "cal" | "into datetime" | "seq date" => {
            Some((EffectKind::Observe, "clock"))
        }

        // RNG
        "random" | "shuffle" => Some((EffectKind::Observe, "rng")),
        _ if cmd_name.starts_with("random ") => Some((EffectKind::Observe, "rng")),

        // Host / system / process observation & mutation
        "sys" | "ps" | "whoami" | "uname" | "pwd" | "is-admin" | "ulimit" | "umask"
        | "term size" | "term query" | "is-terminal" | "is-redirected" | "version" => {
            Some((EffectKind::Observe, "host"))
        }
        _ if cmd_name.starts_with("sys ") => Some((EffectKind::Observe, "host")),
        "which" => Some((EffectKind::Read, "workspace")),
        "kill" | "cd" => Some((EffectKind::Mutate, "process")),
        "start" => Some((EffectKind::Mutate, "host")),
        "job list" | "job id" | "job describe" => Some((EffectKind::Observe, "process")),
        "job spawn" => Some((EffectKind::Unknown, "nu:dynamic")),
        "job" => Some((EffectKind::Observe, "process")),
        _ if cmd_name.starts_with("job ") => Some((EffectKind::Mutate, "process")),

        // Process environment mutation
        "load-env" | "hide-env" | "export-env" | "with-env" => Some((EffectKind::Mutate, "env")),

        // Interactive stdin
        "input" | "input list" | "input listen" => Some((EffectKind::Observe, "stdin")),

        // Persistent/in-memory database state (`stor *`, sqlite)
        "stor open" => Some((EffectKind::Observe, "state")),
        "stor" => Some((EffectKind::Mutate, "state")),
        _ if cmd_name.starts_with("stor ") => Some((EffectKind::Mutate, "state")),
        "query db" | "into sqlite" => Some((EffectKind::Mutate, "external-fs")),

        // Plugins
        "plugin list" => Some((EffectKind::Observe, "host")),
        "plugin use" => Some((EffectKind::Observe, "host")),
        "plugin" => Some((EffectKind::Mutate, "host")),
        _ if cmd_name.starts_with("plugin ") => Some((EffectKind::Mutate, "host")),

        // Filesystem watchers & system temp files
        "watch" => Some((EffectKind::Observe, "external-fs")),
        "mktemp" => Some((EffectKind::Mutate, "external-fs")),

        // Dynamic execution & metaprogramming
        "run-external" | "exec" => Some((EffectKind::Unknown, "external:dynamic")),
        "run" => Some((EffectKind::Unknown, "nu:run")),
        "do" | "view source" | "source" | "source-env" | "overlay use" | "eval" | "tee"
        | "run-internal" => Some((EffectKind::Unknown, "nu:dynamic")),

        _ => None,
    };
    if let Some((kind, auth)) = impure {
        return BuiltinEffect {
            kind,
            authority: auth.into(),
            reads: Vec::new(),
            writes: Vec::new(),
        };
    }

    if matches!(
        cmd_name,
        "open"
            | "glob"
            | "ls"
            | "path exists"
            | "path type"
            | "path expand"
            | "du"
            | "stat"
            | "nu-check"
            | "polars open"
    ) {
        let ext = if paths.is_empty() {
            // `ls` and `du` with no arguments inspect the current workspace directory (`.`).
            !matches!(cmd_name, "ls" | "du")
        } else {
            paths
                .iter()
                .any(|p| p.is_none_or(|path| is_external_fs_path(path, workspace_root)))
        };
        let mut reads = Vec::new();
        for p in paths.iter().flatten() {
            push_unique(&mut reads, p);
        }
        return BuiltinEffect {
            kind: if ext {
                EffectKind::Observe
            } else {
                EffectKind::Read
            },
            authority: if ext { "external-fs" } else { "workspace" }.into(),
            reads,
            writes: Vec::new(),
        };
    }

    if matches!(
        cmd_name,
        "save" | "mkdir" | "rm" | "mv" | "cp" | "touch" | "polars save"
    ) {
        let ext = paths.is_empty()
            || paths
                .iter()
                .any(|p| p.is_none_or(|path| is_external_fs_path(path, workspace_root)));
        let mut reads = Vec::new();
        let mut writes = Vec::new();
        if matches!(cmd_name, "mv" | "cp") && paths.len() >= 2 {
            let (sources, dest) = paths.split_at(paths.len() - 1);
            for src in sources.iter().flatten() {
                push_unique(&mut reads, src);
            }
            if let Some(dst) = dest[0] {
                push_unique(&mut writes, dst);
            }
        } else {
            for p in paths.iter().flatten() {
                push_unique(&mut writes, p);
            }
        }
        return BuiltinEffect {
            kind: if ext {
                EffectKind::Mutate
            } else {
                EffectKind::Write
            },
            authority: if ext { "external-fs" } else { "workspace" }.into(),
            reads,
            writes,
        };
    }

    if is_pure_nu_builtin(cmd_name) {
        return BuiltinEffect {
            kind: EffectKind::Pure,
            authority: "workspace".into(),
            reads: Vec::new(),
            writes: Vec::new(),
        };
    }

    BuiltinEffect {
        kind: EffectKind::Unknown,
        authority: format!("nu:builtin:{cmd_name}"),
        reads: Vec::new(),
        writes: Vec::new(),
    }
}

/// Closed allowlist of purely functional Nushell built-in commands.
/// Any builtin omitted here conservatively falls back to [`EffectKind::Unknown`].
fn is_pure_nu_builtin(cmd_name: &str) -> bool {
    matches!(
        cmd_name,
        // Core language keywords & control-flow forms
        "let"
            | "mut"
            | "const"
            | "if"
            | "else"
            | "match"
            | "for"
            | "while"
            | "loop"
            | "try"
            | "def"
            | "alias"
            | "module"
            | "export"
            | "export def"
            | "export const"
            | "export alias"
            | "export use"
            | "use"
            | "hide"
            | "extern"
            // Core / output formatting / control
            | "echo"
            | "print"
            | "eprint"
            | "ignore"
            | "describe"
            | "error make"
            | "panic"
            | "not"
            | "return"
            | "exit"
            | "complete"
            | "break"
            | "continue"
            | "char"
            | "ansi"
            | "ansi gradient"
            | "ansi link"
            | "ansi opt"
            | "ansi strip"
            | "format pattern"
            | "format number"
            | "format bits"
            | "format date"
            | "format duration"
            | "format filesize"
            | "grid"
            | "table"
            | "histogram"
            | "metadata"
            | "metadata access"
            | "metadata set"
            // Strings, parsing, encoding, URLs
            | "str camel-case"
            | "str capitalize"
            | "str contains"
            | "str distance"
            | "str downcase"
            | "str ends-with"
            | "str escape-regex"
            | "str expand"
            | "str index-of"
            | "str join"
            | "str kebab-case"
            | "str length"
            | "str lowercase"
            | "str pascal-case"
            | "str replace"
            | "str reverse"
            | "str screaming-snake-case"
            | "str snake-case"
            | "str starts-with"
            | "str stats"
            | "str substring"
            | "str title-case"
            | "str trim"
            | "str upcase"
            | "str uppercase"
            | "split chars"
            | "split column"
            | "split list"
            | "split row"
            | "split words"
            | "split cell-path"
            | "parse"
            | "lines"
            | "detect columns"
            | "detect type"
            | "nu-highlight"
            | "encode"
            | "encode base32"
            | "encode base32hex"
            | "encode base64"
            | "encode hex"
            | "decode"
            | "decode base32"
            | "decode base32hex"
            | "decode base64"
            | "decode hex"
            | "url build-query"
            | "url decode"
            | "url encode"
            | "url join"
            | "url parse"
            | "url split-query"
            // Syntactic path manipulation (excludes `path exists`, `path type`, `path expand`, `path self`)
            | "path basename"
            | "path dirname"
            | "path join"
            | "path parse"
            | "path relative-to"
            | "path split"
            // Pure data format parsers & serializers
            | "from csv"
            | "from dotenv"
            | "from json"
            | "from kdl"
            | "from md"
            | "from msgpack"
            | "from msgpackz"
            | "from nuon"
            | "from ods"
            | "from ssv"
            | "from toml"
            | "from tsv"
            | "from url"
            | "from xlsx"
            | "from xml"
            | "from yaml"
            | "from yml"
            | "to csv"
            | "to dotenv"
            | "to html"
            | "to json"
            | "to kdl"
            | "to md"
            | "to msgpack"
            | "to msgpackz"
            | "to nuon"
            | "to text"
            | "to toml"
            | "to tsv"
            | "to txt"
            | "to xml"
            | "to yaml"
            | "to yml"
            // Type conversions (excludes `into sqlite`, `into datetime`)
            | "into binary"
            | "into bool"
            | "into cell-path"
            | "into duration"
            | "into filesize"
            | "into float"
            | "into glob"
            | "into int"
            | "into matrix"
            | "into record"
            | "into semver"
            | "into semver-range"
            | "into string"
            | "into value"
            | "fill"
            // Pure collection, table, and record filters (excludes `tee`, `shuffle`, `par-each`)
            | "all"
            | "any"
            | "append"
            | "chunk-by"
            | "chunks"
            | "columns"
            | "combinations"
            | "compact"
            | "default"
            | "difference"
            | "drop"
            | "drop column"
            | "drop nth"
            | "each"
            | "par-each"
            | "each while"
            | "enumerate"
            | "every"
            | "filter"
            | "find"
            | "first"
            | "flatten"
            | "generate"
            | "get"
            | "group-by"
            | "headers"
            | "insert"
            | "interleave"
            | "intersect"
            | "is-empty"
            | "is-not-empty"
            | "items"
            | "join"
            | "last"
            | "length"
            | "merge"
            | "merge deep"
            | "move"
            | "permutations"
            | "prepend"
            | "record apply"
            | "record each"
            | "record walk"
            | "record where"
            | "reduce"
            | "reject"
            | "rename"
            | "reverse"
            | "roll"
            | "roll down"
            | "roll left"
            | "roll right"
            | "roll up"
            | "rotate"
            | "select"
            | "semver bump"
            | "skip"
            | "skip until"
            | "skip while"
            | "slice"
            | "sort"
            | "sort-by"
            | "take"
            | "take until"
            | "take while"
            | "transpose"
            | "union"
            | "uniq"
            | "uniq-by"
            | "update"
            | "update cells"
            | "upsert"
            | "values"
            | "where"
            | "window"
            | "wrap"
            | "zip"
            // Math, bits, bytes, hashes, matrices, sequences
            | "math abs"
            | "math arccos"
            | "math arccosh"
            | "math arcsin"
            | "math arcsinh"
            | "math arctan"
            | "math arctanh"
            | "math avg"
            | "math cbrt"
            | "math ceil"
            | "math cos"
            | "math cosh"
            | "math exp"
            | "math floor"
            | "math ln"
            | "math log"
            | "math max"
            | "math median"
            | "math min"
            | "math mode"
            | "math product"
            | "math round"
            | "math sin"
            | "math sinh"
            | "math sqrt"
            | "math stddev"
            | "math sum"
            | "math tan"
            | "math tanh"
            | "math variance"
            | "bits and"
            | "bits not"
            | "bits or"
            | "bits rol"
            | "bits ror"
            | "bits shl"
            | "bits shr"
            | "bits xor"
            | "bytes add"
            | "bytes at"
            | "bytes build"
            | "bytes collect"
            | "bytes ends-with"
            | "bytes index-of"
            | "bytes length"
            | "bytes remove"
            | "bytes replace"
            | "bytes reverse"
            | "bytes split"
            | "bytes starts-with"
            | "hash md5"
            | "hash sha256"
            | "hash sha512"
            | "matrix add"
            | "matrix get-col"
            | "matrix get-row"
            | "matrix identity"
            | "matrix into-nu"
            | "matrix map"
            | "matrix max"
            | "matrix mean"
            | "matrix multiply"
            | "matrix reduce"
            | "matrix reshape"
            | "matrix scale"
            | "matrix set-col"
            | "matrix set-row"
            | "matrix subtract"
            | "matrix sum"
            | "matrix transpose"
            | "matrix zeros"
            | "seq"
            | "seq char"
    )
}

/// Resolved CLI effect after longest-prefix matching and `reads`/`writes` arg binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCliEffect {
    pub known: bool,
    pub matched_key: Option<String>,
    pub kind: EffectKind,
    pub authority: String,
    pub reads: Vec<String>,
    pub writes: Vec<String>,
}

/// Merged CLI effect, requirement, and declared-error catalog keyed by command word sequence (e.g. `["jj", "git", "fetch"]`).
#[derive(Debug, Clone, Default)]
pub struct EffectCatalog {
    entries: BTreeMap<CommandPath, EffectSpec>,
    requirements: CommandRequirements,
    errors: CommandErrors,
    /// Command paths whose declared error set has been authoritatively resolved (for example from an editor buffer shadow), even when empty.
    authoritative_errors: std::collections::BTreeSet<CommandPath>,
}

static DEFAULT_CATALOG: LazyLock<EffectCatalog> = LazyLock::new(|| {
    let mut cat = EffectCatalog::default();
    let _ = cat.load_kdl(
        DEFAULT_CATALOG_KDL,
        Path::new("<builtin-catalog.usage.kdl>"),
    );
    cat
});

impl EffectCatalog {
    /// Create a catalog pre-seeded with standard workspace & core CLI effects.
    pub fn with_defaults() -> Self {
        DEFAULT_CATALOG.clone()
    }

    /// Borrow the cached built-in default effect catalog without cloning.
    pub fn defaults() -> &'static Self {
        &DEFAULT_CATALOG
    }

    /// Merge `nusage-effect`, `nusage-require`, and `nusage-error` declarations from a KDL string (either a multi-tool catalog or a single binary's `.usage.kdl`).
    pub fn load_kdl(&mut self, kdl: &str, file: &Path) -> Result<(), nusage_spec::Diagnostic> {
        let parsed = parse_catalog_kdl(kdl, file)?;
        self.entries.extend(parsed);
        if let Ok(parsed_reqs) = parse_requirements_catalog_kdl(kdl, file) {
            for (path, specs) in parsed_reqs {
                self.requirements.entry(path).or_default().extend(specs);
            }
        }
        if let Ok(parsed_errors) = parse_errors_catalog_kdl(kdl, file) {
            for (path, specs) in parsed_errors {
                self.errors.entry(path).or_default().extend(specs);
            }
        }
        Ok(())
    }

    /// Load a `.usage.kdl` file, Usage's native `SpecCommand::effect` annotations, and any sibling protocol sidecar (`.http.kdl`, `.graphql.kdl`, `.rpc.kdl`, `.openrpc.kdl`, `.mcp.kdl`, `.grpc.kdl`) into the catalog.
    ///
    /// Only `.kdl` spec files are loaded (scripts are ignored), and parsing is strictly inert (never executes `mount run=...`).
    /// Precedence: explicit `nusage-effect` > native Usage `effect=` > protocol sidecar defaults.
    pub fn load_spec_file(&mut self, path: &Path) -> Result<(), nusage_spec::Diagnostic> {
        if path.extension().and_then(|e| e.to_str()) != Some("kdl") {
            return Ok(());
        }
        let Ok(text) = fs::read_to_string(path) else {
            return Ok(());
        };
        let _ = self.load_kdl(&text, path);

        let stem = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".usage.kdl"))
            .map(str::to_string);

        // Auto-load sibling protocol sidecar (if any).
        let sidecar: Option<Protocol> = stem.as_deref().and_then(|stem| {
            [
                ".http.kdl",
                ".graphql.kdl",
                ".rpc.kdl",
                ".openrpc.kdl",
                ".mcp.kdl",
                ".grpc.kdl",
            ]
            .into_iter()
            .map(|suffix| path.with_file_name(format!("{stem}{suffix}")))
            .find(|candidate| candidate.is_file())
            .and_then(|candidate| read_protocol(&candidate).ok())
        });

        let protocol_authority: Option<&'static str> = sidecar.as_ref().map(|proto| match proto {
            Protocol::Http(_) | Protocol::Graphql(_) | Protocol::Grpc(_) => "network",
            Protocol::Rpc(rpc) => match rpc.transport {
                RpcTransport::Http | RpcTransport::Ws => "network",
                RpcTransport::Stdio => "rpc",
            },
            Protocol::Mcp(mcp) => match mcp.transport {
                McpTransport::Http | McpTransport::WebMcp => "network",
                McpTransport::Stdio => "mcp",
            },
        });

        // Parse Usage's native `SpecCommand::effect` (and flag/arg effects via `max_effect()`) inertly without running mounts.
        let assembled = nusage_spec::declare_in(
            path,
            &nusage_spec::Texts::new(),
            &nusage_spec::SpecContext::default(),
        )
        .ok();
        let bin = assembled
            .as_ref()
            .map(|a| a.spec.bin.clone())
            .filter(|b| !b.is_empty())
            .or(stem);

        if let (Some(assembled), Some(bin_name)) = (&assembled, &bin) {
            let mut stack = vec![(vec![bin_name.clone()], &assembled.spec.cmd)];
            while let Some((words, cmd)) = stack.pop() {
                if let Some(effect) = cmd.max_effect() {
                    let spec = match (effect.as_str(), protocol_authority) {
                        ("read", Some(auth)) => EffectSpec {
                            kind: EffectKind::Observe,
                            authority: auth.to_string(),
                            reads: Vec::new(),
                            writes: Vec::new(),
                        },
                        ("write" | "destructive", Some(auth)) => EffectSpec {
                            kind: EffectKind::Mutate,
                            authority: auth.to_string(),
                            reads: Vec::new(),
                            writes: Vec::new(),
                        },
                        ("read", None) => EffectSpec {
                            kind: EffectKind::Read,
                            authority: "workspace".to_string(),
                            reads: Vec::new(),
                            writes: Vec::new(),
                        },
                        ("write", None) => EffectSpec {
                            kind: EffectKind::Write,
                            authority: "workspace".to_string(),
                            reads: Vec::new(),
                            writes: Vec::new(),
                        },
                        ("destructive", None) => EffectSpec {
                            kind: EffectKind::Mutate,
                            authority: "workspace".to_string(),
                            reads: Vec::new(),
                            writes: Vec::new(),
                        },
                        _ => EffectSpec {
                            kind: EffectKind::Unknown,
                            authority: protocol_authority.unwrap_or("workspace").to_string(),
                            reads: Vec::new(),
                            writes: Vec::new(),
                        },
                    };
                    self.entries
                        .entry(CommandPath(words.clone()))
                        .or_insert(spec);
                }
                for (sub_name, sub_cmd) in &cmd.subcommands {
                    let mut child_words = words.clone();
                    child_words.push(sub_name.clone());
                    stack.push((child_words, sub_cmd));
                }
            }
        }

        // Fill remaining protocol sidecar commands that declared neither `nusage-effect` nor `effect=`.
        if let (Some(proto), Some(bin_name)) = (sidecar, bin) {
            let insert_cmd = |entries: &mut BTreeMap<CommandPath, EffectSpec>,
                              cmd_path: &CommandPath,
                              spec: EffectSpec| {
                let mut words = Vec::with_capacity(cmd_path.words().len() + 1);
                words.push(bin_name.clone());
                words.extend(cmd_path.words().iter().cloned());
                entries.entry(CommandPath(words)).or_insert(spec);
            };
            match proto {
                Protocol::Http(http) => {
                    // OpenAPI writes requirements in the sibling overlay, relative to the spec's bin.
                    // An optional login has a wire mapping but no requirement.
                    for (mut path, entries) in nusage_spec::http::sibling_requirements(path)? {
                        path.0.insert(0, bin_name.clone());
                        self.requirements.entry(path).or_default().extend(entries);
                    }
                    for (cmd_path, req) in &http.commands {
                        insert_cmd(
                            &mut self.entries,
                            cmd_path,
                            EffectSpec::from_http_method(&req.method),
                        );
                    }
                }
                Protocol::Graphql(gql) => {
                    for (cmd_path, op) in &gql.commands {
                        let kind = if op.raw {
                            EffectKind::Unknown
                        } else if op.operation == "mutation" {
                            EffectKind::Mutate
                        } else {
                            EffectKind::Observe
                        };
                        insert_cmd(
                            &mut self.entries,
                            cmd_path,
                            EffectSpec {
                                kind,
                                authority: "network".to_string(),
                                reads: Vec::new(),
                                writes: Vec::new(),
                            },
                        );
                    }
                }
                Protocol::Rpc(rpc) => {
                    let auth = match rpc.transport {
                        RpcTransport::Http | RpcTransport::Ws => "network",
                        RpcTransport::Stdio => "rpc",
                    };
                    for cmd_path in rpc.commands.keys() {
                        insert_cmd(
                            &mut self.entries,
                            cmd_path,
                            EffectSpec {
                                kind: EffectKind::Mutate,
                                authority: auth.to_string(),
                                reads: Vec::new(),
                                writes: Vec::new(),
                            },
                        );
                    }
                }
                Protocol::Mcp(mcp) => {
                    let auth = match mcp.transport {
                        McpTransport::Http | McpTransport::WebMcp => "network",
                        McpTransport::Stdio => "mcp",
                    };
                    for (cmd_path, op) in &mcp.commands {
                        let kind = match op.kind {
                            McpOpKind::ResourcesList
                            | McpOpKind::ResourceTemplatesList
                            | McpOpKind::ResourceRead
                            | McpOpKind::PromptsList
                            | McpOpKind::Prompt => EffectKind::Observe,
                            McpOpKind::Tool => EffectKind::Mutate,
                        };
                        insert_cmd(
                            &mut self.entries,
                            cmd_path,
                            EffectSpec {
                                kind,
                                authority: auth.to_string(),
                                reads: Vec::new(),
                                writes: Vec::new(),
                            },
                        );
                    }
                }
                Protocol::Grpc(grpc) => {
                    for cmd_path in grpc.commands.keys() {
                        insert_cmd(
                            &mut self.entries,
                            cmd_path,
                            EffectSpec {
                                kind: EffectKind::Mutate,
                                authority: "network".to_string(),
                                reads: Vec::new(),
                                writes: Vec::new(),
                            },
                        );
                    }
                }
            }
        }
        Ok(())
    }

    /// Insert a single entry directly (useful in tests).
    pub fn insert(&mut self, words: &[&str], spec: EffectSpec) {
        self.entries.insert(
            CommandPath(words.iter().map(|s| (*s).to_string()).collect()),
            spec,
        );
    }

    /// Insert declared error tags for a command path directly (useful in tests).
    #[cfg(test)]
    pub(crate) fn insert_errors(&mut self, words: &[&str], tags: &[&str]) {
        let path = CommandPath(words.iter().map(|s| (*s).to_string()).collect());
        let specs: Vec<ErrorSpec> = tags
            .iter()
            .map(|tag| ErrorSpec {
                tag: (*tag).to_string(),
                help: None,
                matcher: None,
                ty: None,
                framing: None,
                media_type: None,
                schema: None,
                decode: None,
                hide: false,
                line: 0,
            })
            .collect();
        self.errors.entry(path).or_default().extend(specs);
    }

    /// Authoritatively set declared error tags for a command path, replacing any prior entry and preventing stale on-disk fallbacks even when `tags` is empty.
    pub fn set_errors(&mut self, words: &[&str], tags: &[&str]) {
        let path = CommandPath(words.iter().map(|s| (*s).to_string()).collect());
        let specs: Vec<ErrorSpec> = tags
            .iter()
            .map(|tag| ErrorSpec {
                tag: (*tag).to_string(),
                help: None,
                matcher: None,
                ty: None,
                framing: None,
                media_type: None,
                schema: None,
                decode: None,
                hide: false,
                line: 0,
            })
            .collect();
        self.authoritative_errors.insert(path.clone());
        self.errors.insert(path, specs);
    }

    /// Resolve declared `nusage-error` tags for `(bin, args)`, returning `Some(tags)` (possibly empty) whenever the command path is present in the catalog or marked authoritative via [`Self::set_errors`], and `None` when unknown.
    pub fn lookup_errors(&self, bin: &str, args: &[String]) -> Option<Vec<String>> {
        if self.errors.is_empty() && self.authoritative_errors.is_empty() {
            return None;
        }
        let path = self.match_error_command_path(bin, args);
        let resolved: Vec<String> =
            match effective_errors(&self.errors, &path, Path::new("<catalog>")) {
                Ok(specs) => specs.into_iter().map(|e| e.tag).collect(),
                Err(_) => Vec::new(),
            };
        if !resolved.is_empty() {
            return Some(resolved);
        }
        for depth in (1..=path.words().len()).rev() {
            let prefix = CommandPath(path.words()[..depth].to_vec());
            if self.authoritative_errors.contains(&prefix) {
                return Some(Vec::new());
            }
        }
        None
    }

    fn has_error_path_prefix(&self, prefix: &[String]) -> bool {
        self.errors
            .keys()
            .chain(self.authoritative_errors.iter())
            .any(|p| p.words().starts_with(prefix))
    }

    fn match_error_command_path(&self, bin: &str, args: &[String]) -> CommandPath {
        let mut path = vec![bin.to_string()];
        let mut i = 0;
        let mut matched_subwords = 0usize;
        while i < args.len() && matched_subwords < 4 {
            let tok = &args[i];
            if tok == "--" || tok == "<unknown>" || tok.starts_with('$') {
                break;
            }
            if tok.starts_with('-') && tok != "-" {
                if tok.contains('=') {
                    i += 1;
                    continue;
                }
                if let Some(next) = args.get(i + 1)
                    && next != "--"
                    && next != "<unknown>"
                    && !next.starts_with('-')
                    && !next.starts_with('$')
                {
                    let mut candidate = path.clone();
                    candidate.push(next.clone());
                    if self.has_error_path_prefix(&candidate) {
                        i += 1;
                    } else {
                        i += 2;
                    }
                } else {
                    i += 1;
                }
                continue;
            }
            let mut candidate = path.clone();
            candidate.push(tok.clone());
            if self.has_error_path_prefix(&candidate) {
                path = candidate;
                matched_subwords += 1;
                i += 1;
            } else {
                break;
            }
        }
        CommandPath(path)
    }

    /// Insert declared capability requirements for a command path directly (useful in tests).
    pub fn insert_requirements(&mut self, words: &[&str], reqs: Vec<RequirementSpec>) {
        let path = CommandPath(words.iter().map(|s| (*s).to_string()).collect());
        self.requirements.entry(path).or_default().extend(reqs);
    }

    /// Resolve effective declared `nusage-require` capabilities for `(bin, args)` using ancestor inheritance (up to 4 leading non-flag subcommand words).
    pub fn resolve_requirements(&self, bin: &str, args: &[String]) -> Vec<RequirementSpec> {
        if self.requirements.is_empty() {
            return Vec::new();
        }
        let subwords: Vec<String> = args
            .iter()
            .take_while(|a| !a.starts_with('-') && !a.starts_with('$') && *a != "<unknown>")
            .take(4)
            .cloned()
            .collect();
        let mut full = Vec::with_capacity(subwords.len() + 1);
        full.push(bin.to_string());
        full.extend(subwords);
        effective_requirements(&self.requirements, &CommandPath(full))
    }

    /// Check whether a root binary name is known in this catalog.
    pub fn has_bin(&self, bin: &str) -> bool {
        self.entries
            .keys()
            .any(|p| p.words().first().is_some_and(|w| w == bin))
    }

    /// Resolve a CLI invocation `(bin, args)` using longest subcommand prefix match and bind any `reads`/`writes` argument/flag selectors against concrete `args`.
    pub fn resolve(&self, bin: &str, args: &[String]) -> ResolvedCliEffect {
        self.resolve_in(bin, args, "")
    }

    /// Resolve a CLI invocation `(bin, args)` relative to `workspace_root`, promoting `"workspace"` authority to `"fs:external"` when any bound `reads` or `writes` path escapes `workspace_root`.
    pub fn resolve_in(
        &self,
        bin: &str,
        args: &[String],
        workspace_root: &str,
    ) -> ResolvedCliEffect {
        let subwords: Vec<String> = args
            .iter()
            .take_while(|a| !a.starts_with('-') && !a.starts_with('$') && *a != "<unknown>")
            .take(4)
            .cloned()
            .collect();

        for depth in (0..=subwords.len()).rev() {
            let mut key = Vec::with_capacity(depth + 1);
            key.push(bin.to_string());
            key.extend(subwords[..depth].iter().cloned());
            let path = CommandPath(key.clone());
            if let Some(spec) = self.entries.get(&path) {
                let tail = &args[depth..];
                let value_flags = collect_flag_selectors(&spec.reads, &spec.writes);
                let reads = bind_io_specs(&spec.reads, tail, &value_flags);
                let writes = bind_io_specs(&spec.writes, tail, &value_flags);
                let mut kind =
                    if writes.matched && matches!(spec.kind, EffectKind::Pure | EffectKind::Read) {
                        EffectKind::Write
                    } else {
                        spec.kind
                    };
                // `git branch` creates/modifies/deletes branches unless restricted to proven read-only listing forms.
                if key.len() == 2
                    && key[0] == "git"
                    && key[1] == "branch"
                    && kind == EffectKind::Read
                    && !is_readonly_git_branch(tail)
                {
                    kind = EffectKind::Write;
                }
                let mut authority = spec.authority.clone();
                if authority == "workspace"
                    && reads
                        .values
                        .iter()
                        .chain(writes.values.iter())
                        .any(|p| is_external_fs_path(p, workspace_root))
                {
                    authority = "fs:external".to_string();
                    if kind == EffectKind::Pure {
                        kind = EffectKind::Read;
                    }
                }
                return ResolvedCliEffect {
                    known: true,
                    matched_key: Some(key.join(" ")),
                    kind,
                    authority,
                    reads: reads.values,
                    writes: writes.values,
                };
            }
        }

        ResolvedCliEffect {
            known: false,
            matched_key: None,
            kind: EffectKind::Unknown,
            authority: format!("external:{bin}"),
            reads: Vec::new(),
            writes: Vec::new(),
        }
    }
}

/// Return `true` only when `git branch` arguments are proven read-only listing/query forms (no branch creation, deletion, rename, copy, or upstream mutation).
fn is_readonly_git_branch(tail: &[String]) -> bool {
    let mut saw_list = false;
    let mut after_double_dash = false;
    let mut i = 0;
    while i < tail.len() {
        let tok = tail[i].as_str();
        if tok == "<unknown>" {
            return false;
        }
        if after_double_dash {
            if !saw_list {
                return false;
            }
            i += 1;
            continue;
        }
        if tok == "--" {
            if !saw_list {
                return false;
            }
            after_double_dash = true;
            i += 1;
            continue;
        }
        if let Some((flag, _)) = tok.split_once('=')
            && flag.starts_with('-')
        {
            if matches!(
                flag,
                "--format"
                    | "--sort"
                    | "--contains"
                    | "--no-contains"
                    | "--points-at"
                    | "--color"
                    | "--column"
                    | "--abbrev"
                    | "--merged"
                    | "--no-merged"
            ) {
                i += 1;
                continue;
            }
            return false;
        }
        if tok.starts_with('-') {
            match tok {
                "--list" => {
                    saw_list = true;
                    i += 1;
                }
                "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--verbose"
                | "--show-current" | "-i" | "--ignore-case" | "--color" | "--no-color"
                | "--column" | "--no-column" | "--abbrev" | "--no-abbrev" => {
                    i += 1;
                }
                "--format" | "--sort" | "--contains" | "--no-contains" | "--points-at" => {
                    i += if i + 1 < tail.len() { 2 } else { 1 };
                }
                "--merged" | "--no-merged" => {
                    if i + 1 < tail.len() && !tail[i + 1].starts_with('-') {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                _ => return false,
            }
        } else if saw_list {
            i += 1;
        } else {
            return false;
        }
    }
    true
}

struct BoundIo {
    values: Vec<String>,
    matched: bool,
}

/// Collect every flag name (including grouped aliases such as `["flag:-o", "--output"]`) declared across `reads` and `writes` so [`bind_io_specs`] only treats known value-taking flags as consuming the following token.
fn collect_flag_selectors(reads: &[String], writes: &[String]) -> BTreeSet<String> {
    let mut flags = BTreeSet::new();
    for selectors in [reads, writes] {
        let mut in_flag_group = false;
        for sel in selectors {
            if sel.starts_with("arg:") {
                in_flag_group = false;
            } else if let Some(flag_name) = sel.strip_prefix("flag:") {
                in_flag_group = true;
                if flag_name.starts_with('-') {
                    flags.insert(flag_name.to_string());
                }
            } else if in_flag_group && sel.starts_with('-') {
                flags.insert(sel.clone());
            }
        }
    }
    flags
}

/// Bind `arg:<n>` and `flag:<name>` selectors against concrete post-subcommand CLI args.
///
/// Honors `--` end-of-options, treats lone `-` as a positional, preserves `<unknown>` positional slots, and only consumes a separate value token for flags listed in `value_flags` (so boolean flags never shift positional indices).
fn bind_io_specs(selectors: &[String], tail: &[String], value_flags: &BTreeSet<String>) -> BoundIo {
    if selectors.is_empty() || tail.is_empty() {
        return BoundIo {
            values: Vec::new(),
            matched: false,
        };
    }
    let mut positionals: Vec<Option<&str>> = Vec::new();
    let mut present_flags: BTreeSet<String> = BTreeSet::new();
    let mut flag_values: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut after_double_dash = false;

    let mut i = 0;
    while i < tail.len() {
        let tok = &tail[i];
        if after_double_dash {
            positionals.push((tok != "<unknown>").then_some(tok.as_str()));
            i += 1;
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if tok == "<unknown>" {
            positionals.push(None);
            i += 1;
            continue;
        }
        if let Some((k, v)) = tok.split_once('=')
            && k.starts_with('-')
            && k != "-"
        {
            present_flags.insert(k.to_string());
            if !v.is_empty() && v != "<unknown>" {
                flag_values
                    .entry(k.to_string())
                    .or_default()
                    .push(v.to_string());
            }
            i += 1;
        } else if tok.starts_with('-') && tok != "-" {
            present_flags.insert(tok.clone());
            if value_flags.contains(tok) && i + 1 < tail.len() {
                let next = &tail[i + 1];
                if next == "<unknown>" {
                    i += 2;
                } else if !next.starts_with('-') || next == "-" {
                    flag_values
                        .entry(tok.clone())
                        .or_default()
                        .push(next.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            } else {
                // Unknown or boolean flag: do not consume the following positional token.
                i += 1;
            }
        } else {
            positionals.push(Some(tok.as_str()));
            i += 1;
        }
    }

    // Group flag aliases: e.g. `["flag:-o", "--output"]` treats `--output` as a flag alias too.
    let mut bound = Vec::new();
    let mut matched = false;
    let mut in_flag_group = false;
    for sel in selectors {
        if let Some(idx_str) = sel.strip_prefix("arg:") {
            in_flag_group = false;
            if let Ok(idx) = idx_str.parse::<usize>()
                && let Some(slot) = positionals.get(idx)
            {
                matched = true;
                if let Some(val) = slot {
                    push_unique(&mut bound, val);
                }
            }
        } else if let Some(flag_name) = sel.strip_prefix("flag:") {
            in_flag_group = true;
            if present_flags.contains(flag_name) {
                matched = true;
            }
            if let Some(vals) = flag_values.get(flag_name) {
                for v in vals {
                    push_unique(&mut bound, v);
                }
            }
        } else if in_flag_group && sel.starts_with('-') {
            if present_flags.contains(sel) {
                matched = true;
            }
            if let Some(vals) = flag_values.get(sel) {
                for v in vals {
                    push_unique(&mut bound, v);
                }
            }
        }
    }
    BoundIo {
        values: bound,
        matched,
    }
}

fn push_unique(vec: &mut Vec<String>, item: &str) {
    if !item.is_empty() && !vec.iter().any(|s| s == item) {
        vec.push(item.to_string());
    }
}

const DEFAULT_CATALOG_KDL: &str = r#"
cmd "jj" {
    nusage-effect "read" authority="workspace"
    cmd "log" { nusage-effect "read" authority="workspace" }
    cmd "status" { nusage-effect "read" authority="workspace" }
    cmd "diff" { nusage-effect "read" authority="workspace" }
    cmd "file" { nusage-effect "read" authority="workspace" }
    cmd "config" { nusage-effect "read" authority="workspace" }
    cmd "commit" { nusage-effect "write" authority="workspace" }
    cmd "new" { nusage-effect "write" authority="workspace" }
    cmd "squash" { nusage-effect "write" authority="workspace" }
    cmd "rebase" { nusage-effect "write" authority="workspace" }
    cmd "describe" { nusage-effect "write" authority="workspace" }
    cmd "abandon" { nusage-effect "write" authority="workspace" }
    cmd "resolve" { nusage-effect "write" authority="workspace" }
    cmd "workspace" { nusage-effect "write" authority="workspace" }
    cmd "git" {
        cmd "fetch" { nusage-effect "observe" authority="network" }
        cmd "push" { nusage-effect "mutate" authority="network" }
    }
}

cmd "git" {
    cmd "status" { nusage-effect "read" authority="workspace" }
    cmd "log" { nusage-effect "read" authority="workspace" }
    cmd "diff" { nusage-effect "read" authority="workspace" }
    cmd "show" { nusage-effect "read" authority="workspace" }
    cmd "rev-parse" { nusage-effect "read" authority="workspace" }
    cmd "branch" { nusage-effect "read" authority="workspace" }
    cmd "rev-list" { nusage-effect "read" authority="workspace" }
    cmd "ls-files" { nusage-effect "read" authority="workspace" }
    cmd "ls-tree" { nusage-effect "read" authority="workspace" }
    cmd "blame" { nusage-effect "read" authority="workspace" }
    cmd "shortlog" { nusage-effect "read" authority="workspace" }
    cmd "describe" { nusage-effect "read" authority="workspace" }
    cmd "cat-file" { nusage-effect "read" authority="workspace" }
    cmd "merge-base" { nusage-effect "read" authority="workspace" }
    cmd "grep" { nusage-effect "read" authority="workspace" }
    cmd "add" { nusage-effect "write" authority="workspace" }
    cmd "commit" { nusage-effect "write" authority="workspace" }
    cmd "reset" { nusage-effect "write" authority="workspace" }
    cmd "clean" { nusage-effect "write" authority="workspace" }
    cmd "rebase" { nusage-effect "write" authority="workspace" }
    cmd "checkout" { nusage-effect "write" authority="workspace" }
    cmd "switch" { nusage-effect "write" authority="workspace" }
    cmd "merge" { nusage-effect "write" authority="workspace" }
    cmd "cherry-pick" { nusage-effect "write" authority="workspace" }
    cmd "revert" { nusage-effect "write" authority="workspace" }
    cmd "stash" { nusage-effect "write" authority="workspace" }
    cmd "restore" { nusage-effect "write" authority="workspace" }
    cmd "apply" { nusage-effect "write" authority="workspace" }
    cmd "am" { nusage-effect "write" authority="workspace" }
    cmd "init" { nusage-effect "write" authority="workspace" }
    cmd "rm" { nusage-effect "write" authority="workspace" }
    cmd "mv" { nusage-effect "write" authority="workspace" }
    cmd "tag" { nusage-effect "write" authority="workspace" }
    cmd "ls-remote" { nusage-effect "observe" authority="network" }
    cmd "fetch" { nusage-effect "observe" authority="network" }
    cmd "pull" { nusage-effect "mutate" authority="network" }
    cmd "clone" { nusage-effect "mutate" authority="network" }
    cmd "push" { nusage-effect "mutate" authority="network" }
}

cmd "mergiraf" {
    cmd "merge" {
        nusage-effect "read" authority="workspace" reads="arg:0,arg:1,arg:2" writes="flag:-o,--output"
    }
    cmd "solve" {
        nusage-effect "write" authority="workspace" reads="arg:0" writes="arg:0"
    }
}

cmd "mise" {
    cmd "tasks" { nusage-effect "read" authority="workspace" }
    cmd "ls" { nusage-effect "read" authority="workspace" }
    cmd "which" { nusage-effect "read" authority="workspace" }
    cmd "run" { nusage-effect "delegate" authority="mise" }
    cmd "exec" { nusage-effect "delegate" authority="mise" }
}

cmd "nus" {
    cmd "generate" { nusage-effect "read" authority="workspace" reads="arg:0" writes="flag:-o,--out" }
    cmd "spec" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "model" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "check" { nusage-effect "read" authority="workspace" reads="arg:0,arg:1" }
    cmd "overlay" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "merge-kdl" { nusage-effect "read" authority="workspace" reads="arg:0,arg:1,arg:2" writes="flag:-o,--out" }
    cmd "parse" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "explain" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "prelude" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "inspect" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "plan" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "validate" { nusage-effect "read" authority="workspace" reads="arg:0,arg:1" }
    cmd "schema-value" { nusage-effect "read" authority="workspace" reads="flag:--schema" }
    cmd "activate" { nusage-effect "pure" authority="workspace" }
    cmd "modules" { nusage-effect "observe" authority="env" }
    cmd "mise-context" { nusage-effect "observe" authority="env" }
    cmd "mise-output" { nusage-effect "delegate" authority="mise" }
    cmd "observe" { nusage-effect "delegate" authority="nus" }
    cmd "search" { nusage-effect "delegate" authority="nus" }
    cmd "lsp" { nusage-effect "unknown" authority="external:nus-lsp" }
    cmd "nu" { nusage-effect "unknown" authority="external:interpreter" }
    cmd "bridge" { nusage-effect "mutate" authority="network" }
    cmd "rpc" {
        nusage-effect "mutate" authority="network"
        cmd "call" { nusage-effect "mutate" authority="network" }
        cmd "stream" { nusage-effect "mutate" authority="network" }
        cmd "notify" { nusage-effect "mutate" authority="network" }
        cmd "events" { nusage-effect "observe" authority="network" }
        cmd "wait-event" { nusage-effect "observe" authority="network" }
        cmd "sessions" { nusage-effect "observe" authority="network" }
        cmd "close" { nusage-effect "mutate" authority="network" }
    }
    cmd "ws" {
        nusage-effect "mutate" authority="network"
        cmd "send" { nusage-effect "mutate" authority="network" }
        cmd "recv" { nusage-effect "observe" authority="network" }
        cmd "sessions" { nusage-effect "observe" authority="network" }
        cmd "close" { nusage-effect "mutate" authority="network" }
    }
    cmd "mcp" {
        nusage-effect "mutate" authority="network"
        cmd "call" { nusage-effect "mutate" authority="network" }
        cmd "exec" { nusage-effect "mutate" authority="network" }
        cmd "spec" { nusage-effect "observe" authority="network" }
        cmd "resources" { nusage-effect "observe" authority="network" }
        cmd "read-resource" { nusage-effect "observe" authority="network" }
        cmd "prompts" { nusage-effect "observe" authority="network" }
        cmd "prompt" { nusage-effect "observe" authority="network" }
        cmd "complete" { nusage-effect "observe" authority="network" }
        cmd "sessions" { nusage-effect "observe" authority="network" }
        cmd "close" { nusage-effect "mutate" authority="network" }
    }
    cmd "proto" {
        cmd "encode" { nusage-effect "read" authority="workspace" }
        cmd "decode" { nusage-effect "read" authority="workspace" }
    }
    cmd "grpc" {
        nusage-effect "mutate" authority="network"
        cmd "call" { nusage-effect "mutate" authority="network" }
        cmd "services" { nusage-effect "observe" authority="network" }
    }
}

cmd "usage" {
    cmd "lint" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "diff" { nusage-effect "read" authority="workspace" reads="arg:0,arg:1" }
    cmd "generate" { nusage-effect "read" authority="workspace" writes="flag:-o,--out,--out-file,--out-dir" }
    cmd "exec" { nusage-effect "unknown" authority="external:usage" }
}

cmd "jsonschema" {
    cmd "validate" { nusage-effect "pure" authority="workspace" reads="arg:0,arg:1" }
    cmd "metaschema" { nusage-effect "pure" authority="workspace" reads="arg:0" }
}

cmd "likec4" {
    cmd "validate" { nusage-effect "pure" authority="workspace" reads="arg:0" }
    cmd "export" { nusage-effect "write" authority="workspace" }
}

cmd "curl" { nusage-effect "observe" authority="network" }
cmd "mktemp" { nusage-effect "mutate" authority="external-fs" }
cmd "node" { nusage-effect "unknown" authority="external:interpreter" }
cmd "nu" { nusage-effect "unknown" authority="external:interpreter" }
cmd "rg" { nusage-effect "read" authority="workspace" }
cmd "fd" { nusage-effect "read" authority="workspace" }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn closed_pure_builtin_allowlist_and_impure_classifications() {
        // Known pure builtins stay Pure.
        for cmd in [
            "str length",
            "str trim",
            "where",
            "each",
            "par-each",
            "complete",
            "exit",
            "get",
            "select",
            "merge",
            "from json",
            "to json",
            "math sum",
            "path join",
            "path basename",
            "default",
            "format date",
            "let",
            "if",
            "match",
        ] {
            let eff = lookup_builtin_effect(cmd, None, "/repo");
            assert_eq!(eff.kind, EffectKind::Pure, "expected {cmd} to be pure");
        }

        // Unlisted / unknown builtins fall back to Unknown (never Pure).
        for cmd in [
            "future-mystery-cmd",
            "not-in-allowlist",
            "polars mystery-op",
        ] {
            let eff = lookup_builtin_effect(cmd, None, "/repo");
            assert_eq!(
                eff.kind,
                EffectKind::Unknown,
                "expected unlisted {cmd} to be unknown"
            );
            assert_eq!(eff.authority, format!("nu:builtin:{cmd}"));
        }

        // Side-effecting builtins are classified accurately.
        assert_eq!(
            lookup_builtin_effect("kill", None, "/repo").kind,
            EffectKind::Mutate
        );
        assert_eq!(
            lookup_builtin_effect("exec", None, "/repo").kind,
            EffectKind::Unknown
        );
        assert_eq!(
            lookup_builtin_effect("job list", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("job spawn", None, "/repo").kind,
            EffectKind::Unknown
        );
        assert_eq!(
            lookup_builtin_effect("job kill", None, "/repo").kind,
            EffectKind::Mutate
        );
        assert_eq!(
            lookup_builtin_effect("job send", None, "/repo").kind,
            EffectKind::Mutate
        );
        assert_eq!(
            lookup_builtin_effect("stor open", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("stor insert", None, "/repo").kind,
            EffectKind::Mutate
        );
        for env_cmd in ["load-env", "hide-env", "export-env", "with-env"] {
            let eff = lookup_builtin_effect(env_cmd, None, "/repo");
            assert_eq!(eff.kind, EffectKind::Mutate, "{env_cmd}");
            assert_eq!(eff.authority, "env", "{env_cmd}");
        }
        assert_eq!(
            lookup_builtin_effect("cd", None, "/repo").kind,
            EffectKind::Mutate
        );
        assert_eq!(
            lookup_builtin_effect("pwd", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("watch", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("port", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("mktemp", None, "/repo").kind,
            EffectKind::Mutate
        );
        assert_eq!(
            lookup_builtin_effect("plugin list", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("plugin use", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("plugin add", None, "/repo").kind,
            EffectKind::Mutate
        );
        assert_eq!(
            lookup_builtin_effect("tee", None, "/repo").kind,
            EffectKind::Unknown
        );

        // Clock-dependent builtins are Observe(clock), never Pure.
        for clock_cmd in ["into datetime", "seq date"] {
            let eff = lookup_builtin_effect(clock_cmd, None, "/repo");
            assert_eq!(eff.kind, EffectKind::Observe, "{clock_cmd}");
            assert_eq!(eff.authority, "clock", "{clock_cmd}");
        }

        // FS builtins with workspace vs external/dynamic paths.
        assert_eq!(
            lookup_builtin_effect("path expand", Some("sub/file.nu"), "/repo").kind,
            EffectKind::Read
        );
        assert_eq!(
            lookup_builtin_effect("path expand", Some("/etc/passwd"), "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("path expand", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("nu-check", Some("script.nu"), "/repo").kind,
            EffectKind::Read
        );
        assert_eq!(
            lookup_builtin_effect("nu-check", None, "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("polars open", Some("data.parquet"), "/repo").kind,
            EffectKind::Read
        );
        assert_eq!(
            lookup_builtin_effect("polars open", Some("/tmp/data.parquet"), "/repo").kind,
            EffectKind::Observe
        );
        assert_eq!(
            lookup_builtin_effect("polars save", Some("out.parquet"), "/repo").kind,
            EffectKind::Write
        );
        assert_eq!(
            lookup_builtin_effect("polars save", None, "/repo").kind,
            EffectKind::Mutate
        );
    }

    #[test]
    fn default_catalog_classifies_nus_git_usage_and_mergiraf_soundly() {
        let cat = EffectCatalog::with_defaults();

        // `nus` root has NO fallback `pure` effect; arbitrary script execution or unknown subcommand is Unknown.
        let nus_script = cat.resolve("nus", &s(&["./script.nu"]));
        assert!(!nus_script.known);
        assert_eq!(nus_script.kind, EffectKind::Unknown);

        for (args, expected_kind, expected_auth) in [
            (&["grpc", "call"][..], EffectKind::Mutate, "network"),
            (&["grpc", "services"][..], EffectKind::Observe, "network"),
            (&["mcp", "call"][..], EffectKind::Mutate, "network"),
            (&["mcp", "resources"][..], EffectKind::Observe, "network"),
            (&["rpc", "call"][..], EffectKind::Mutate, "network"),
            (&["rpc", "events"][..], EffectKind::Observe, "network"),
            (&["ws", "send"][..], EffectKind::Mutate, "network"),
            (&["ws", "recv"][..], EffectKind::Observe, "network"),
            (&["bridge"][..], EffectKind::Mutate, "network"),
            (&["observe", "echo"][..], EffectKind::Delegate, "nus"),
            (
                &["nu", "-c", "1"][..],
                EffectKind::Unknown,
                "external:interpreter",
            ),
            (&["check", "a.nu"][..], EffectKind::Read, "workspace"),
            (&["inspect", "a.nu"][..], EffectKind::Read, "workspace"),
            (&["model", "a.kdl"][..], EffectKind::Read, "workspace"),
            (&["explain", "a.nu"][..], EffectKind::Read, "workspace"),
            (&["plan", "a.nu"][..], EffectKind::Read, "workspace"),
            (&["validate", "a.kdl"][..], EffectKind::Read, "workspace"),
            (&["parse", "a.nu"][..], EffectKind::Read, "workspace"),
            (&["spec", "a.nu"][..], EffectKind::Read, "workspace"),
            (&["prelude", "a.nu"][..], EffectKind::Read, "workspace"),
            (&["generate", "a.kdl"][..], EffectKind::Read, "workspace"),
            (
                &["generate", "a.kdl", "-o", "out.nu"][..],
                EffectKind::Write,
                "workspace",
            ),
            (
                &["generate", "a.kdl", "--out=out.nu"][..],
                EffectKind::Write,
                "workspace",
            ),
        ] {
            let res = cat.resolve("nus", &s(args));
            assert_eq!(res.kind, expected_kind, "nus {args:?}");
            assert_eq!(res.authority, expected_auth, "nus {args:?}");
        }

        // `git` root has NO fallback `read` effect; unknown subcommand is Unknown.
        let git_unknown = cat.resolve("git", &s(&["some-custom-alias"]));
        assert!(!git_unknown.known);
        assert_eq!(git_unknown.kind, EffectKind::Unknown);

        for sub in ["status", "log", "diff", "show", "rev-parse", "branch"] {
            let res = cat.resolve("git", &s(&[sub]));
            assert_eq!(res.kind, EffectKind::Read, "git {sub}");
        }
        // `git branch` read-only vs mutating forms.
        for ro in [
            &["branch", "--show-current"][..],
            &["branch", "-a", "-v"][..],
            &["branch", "--list", "feat/*"][..],
        ] {
            assert_eq!(cat.resolve("git", &s(ro)).kind, EffectKind::Read, "{ro:?}");
        }
        for mutating in [
            &["branch", "new-name"][..],
            &["branch", "-D", "old"][..],
            &["branch", "-d", "old"][..],
            &["branch", "-m", "old", "new"][..],
            &["branch", "--set-upstream-to=origin/main"][..],
            &["branch", "<unknown>"][..],
        ] {
            assert_eq!(
                cat.resolve("git", &s(mutating)).kind,
                EffectKind::Write,
                "{mutating:?}"
            );
        }

        // External paths bound to workspace-authority commands promote authority to `fs:external`.
        let nus_ext_write = cat.resolve_in(
            "nus",
            &s(&["generate", "input.kdl", "-o", "/tmp/out.nu"]),
            "/repo",
        );
        assert_eq!(nus_ext_write.kind, EffectKind::Write);
        assert_eq!(nus_ext_write.authority, "fs:external");
        assert_eq!(
            classify_effects([(nus_ext_write.kind, nus_ext_write.authority.as_str())]).verdict,
            "mutate"
        );
        let nus_in_ws = cat.resolve_in(
            "nus",
            &s(&["generate", "input.kdl", "-o", "/repo/out.nu"]),
            "/repo",
        );
        assert_eq!(nus_in_ws.kind, EffectKind::Write);
        assert_eq!(nus_in_ws.authority, "workspace");
        for sub in [
            "commit", "reset", "clean", "rebase", "checkout", "switch", "merge",
        ] {
            let res = cat.resolve("git", &s(&[sub]));
            assert_eq!(res.kind, EffectKind::Write, "git {sub}");
        }
        assert_eq!(cat.resolve("git", &s(&["fetch"])).kind, EffectKind::Observe);
        for sub in ["pull", "clone", "push"] {
            let res = cat.resolve("git", &s(&[sub]));
            assert_eq!(res.kind, EffectKind::Mutate, "git {sub}");
        }

        // `usage` root has NO fallback `pure`; `usage exec` is Unknown.
        assert_eq!(
            cat.resolve("usage", &s(&["exec", "cmd"])).kind,
            EffectKind::Unknown
        );
        assert_eq!(
            cat.resolve("usage", &s(&["unknown"])).kind,
            EffectKind::Unknown
        );
        assert_eq!(
            cat.resolve("usage", &s(&["lint", "spec.kdl"])).kind,
            EffectKind::Read
        );

        // `mergiraf merge` is Read without `-o`/`--output` and Write with `-o`/`--output`.
        let mg_stdout = cat.resolve("mergiraf", &s(&["merge", "a", "b", "c"]));
        assert_eq!(mg_stdout.kind, EffectKind::Read);
        assert_eq!(mg_stdout.reads, s(&["a", "b", "c"]));
        assert!(mg_stdout.writes.is_empty());

        let mg_out = cat.resolve("mergiraf", &s(&["merge", "a", "b", "c", "-o", "out.toml"]));
        assert_eq!(mg_out.kind, EffectKind::Write);
        assert_eq!(mg_out.writes, s(&["out.toml"]));
    }

    #[test]
    fn is_external_fs_path_and_cp_mv_source_tracking() {
        // Traversal, home, system dirs, Windows/UNC, and prefix collisions are all external.
        for bad in [
            "",
            "~",
            "~/secret",
            "..",
            "../secret",
            "...",
            "..../secret",
            "a/.../b",
            "a\\...\\b",
            "a/../b",
            "a\\..\\b",
            "/tmp/x",
            "/opt/tool",
            "/usr/bin/env",
            "/root/.ssh/id_ed25519",
            "/dev/null",
            "/",
            "\\\\server\\share\\file",
            "//host/share/file",
            "\\Windows\\System32",
            "C:\\Windows\\win.ini",
            "C:/Users/alice",
            "C:relative.txt",
            "/home/u/app2/file.txt",
        ] {
            assert!(
                is_external_fs_path(bad, "/home/u/app"),
                "expected {bad:?} to be external relative to /home/u/app"
            );
        }
        assert!(is_external_fs_path("C:\\app2\\file.txt", "C:\\app"));

        // Safe relative and strictly contained absolute paths are in-workspace.
        for ok in ["src/main.rs", "./local.txt", "/home/u/app/src/main.rs"] {
            assert!(
                !is_external_fs_path(ok, "/home/u/app"),
                "expected {ok:?} to be inside /home/u/app"
            );
        }
        assert!(!is_external_fs_path("C:\\app\\sub\\f.txt", "C:\\app"));

        // Dynamic (None) paths escalate to Observe / Mutate on external-fs.
        let open_dyn = lookup_builtin_effect("open", None, "/home/u/app");
        assert_eq!(open_dyn.kind, EffectKind::Observe);
        assert_eq!(open_dyn.authority, "external-fs");
        let save_dyn = lookup_builtin_effect("save", None, "/home/u/app");
        assert_eq!(save_dyn.kind, EffectKind::Mutate);
        assert_eq!(save_dyn.authority, "external-fs");

        // 0-arg `ls`/`du` stay workspace reads.
        assert_eq!(
            lookup_builtin_effect_paths("ls", &[], "/home/u/app").kind,
            EffectKind::Read
        );
        assert_eq!(
            lookup_builtin_effect_paths("du", &[], "/home/u/app").kind,
            EffectKind::Read
        );

        // `cp`/`mv` track source paths in `reads` and reject external/dynamic sources.
        let cp_ok =
            lookup_builtin_effect_paths("cp", &[Some("src.txt"), Some("dst.txt")], "/home/u/app");
        assert_eq!(cp_ok.kind, EffectKind::Write);
        assert_eq!(cp_ok.reads, s(&["src.txt"]));
        assert_eq!(cp_ok.writes, s(&["dst.txt"]));

        let cp_ext_src = lookup_builtin_effect_paths(
            "cp",
            &[Some("/etc/passwd"), Some("dst.txt")],
            "/home/u/app",
        );
        assert_eq!(cp_ext_src.kind, EffectKind::Mutate);
        assert_eq!(cp_ext_src.authority, "external-fs");
        assert_eq!(cp_ext_src.reads, s(&["/etc/passwd"]));
        assert_eq!(cp_ext_src.writes, s(&["dst.txt"]));

        let mv_traversal = lookup_builtin_effect_paths(
            "mv",
            &[Some("../escape.txt"), Some("dst.txt")],
            "/home/u/app",
        );
        assert_eq!(mv_traversal.kind, EffectKind::Mutate);
        assert_eq!(mv_traversal.authority, "external-fs");
        assert_eq!(mv_traversal.reads, s(&["../escape.txt"]));

        let cp_dyn_src = lookup_builtin_effect_paths("cp", &[None, Some("dst.txt")], "/home/u/app");
        assert_eq!(cp_dyn_src.kind, EffectKind::Mutate);
        assert_eq!(cp_dyn_src.authority, "external-fs");
    }

    #[test]
    fn bind_io_specs_handles_boolean_flags_and_double_dash() {
        let cat = EffectCatalog::with_defaults();

        // Boolean flags (`--compact`, `-v`) must NOT consume the following positional argument.
        let with_bools = cat.resolve(
            "mergiraf",
            &s(&[
                "merge",
                "--compact",
                "-v",
                "a.kdl",
                "b.kdl",
                "c.kdl",
                "-o",
                "out.kdl",
            ]),
        );
        assert_eq!(with_bools.kind, EffectKind::Write);
        assert_eq!(with_bools.reads, s(&["a.kdl", "b.kdl", "c.kdl"]));
        assert_eq!(with_bools.writes, s(&["out.kdl"]));

        // `--` terminates option parsing so dash-prefixed filenames bind as positionals.
        let after_dd = cat.resolve(
            "mergiraf",
            &s(&["merge", "--", "-base.kdl", "-left.kdl", "-right.kdl"]),
        );
        assert_eq!(after_dd.kind, EffectKind::Read);
        assert_eq!(after_dd.reads, s(&["-base.kdl", "-left.kdl", "-right.kdl"]));
        assert!(after_dd.writes.is_empty());

        // Dynamic value for `-o` still promotes `mergiraf merge` from Read to Write.
        let dynamic_out = cat.resolve(
            "mergiraf",
            &s(&["merge", "a.kdl", "b.kdl", "c.kdl", "-o", "<unknown>"]),
        );
        assert_eq!(dynamic_out.kind, EffectKind::Write);
        assert!(dynamic_out.writes.is_empty());
    }

    #[test]
    fn load_spec_file_autoloads_protocol_sidecars_and_honors_native_effect() {
        let dir =
            std::env::temp_dir().join(format!("nusage-catalog-sidecars-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. GraphQL sidecar (`.graphql.kdl`)
        let gql_spec = dir.join("gql.usage.kdl");
        fs::write(
            &gql_spec,
            r#"
bin "gql"
cmd "viewer"
cmd "create-issue"
cmd "raw-exec"
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql.graphql.kdl"),
            r#"
endpoint "https://api.example.com/graphql"
cmd "viewer" operation="query" field="viewer" {
    document "query { viewer { id } }"
}
cmd "create-issue" operation="mutation" field="createIssue" {
    document "mutation { createIssue { id } }"
}
cmd "raw-exec" raw=#true
"#,
        )
        .unwrap();

        // 2. JSON-RPC sidecar (`.rpc.kdl`)
        let rpc_spec = dir.join("rpccli.usage.kdl");
        fs::write(&rpc_spec, "bin \"rpccli\"\ncmd \"ping\"\n").unwrap();
        fs::write(
            dir.join("rpccli.rpc.kdl"),
            r#"
transport "stdio"
command "rpc-server"
cmd "ping" method="system.ping"
"#,
        )
        .unwrap();

        // 3. MCP sidecar (`.mcp.kdl`)
        let mcp_spec = dir.join("mcpcli.usage.kdl");
        fs::write(
            &mcp_spec,
            "bin \"mcpcli\"\ncmd \"list-res\"\ncmd \"run-tool\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("mcpcli.mcp.kdl"),
            r#"
transport "stdio"
command "mcp-server"
cmd "list-res" kind="resources_list"
cmd "run-tool" kind="tool" target="deploy"
"#,
        )
        .unwrap();

        // 4. gRPC sidecar (`.grpc.kdl`)
        let grpc_spec = dir.join("grpccli.usage.kdl");
        fs::write(&grpc_spec, "bin \"grpccli\"\ncmd \"hello\"\n").unwrap();
        fs::write(
            dir.join("grpccli.grpc.kdl"),
            r#"
endpoint "https://grpc.example.com"
cmd "hello" service="demo.Greeter" method="SayHello" request="demo.HelloReq" response="demo.HelloResp"
"#,
        )
        .unwrap();

        // 5. Native Usage `effect="read"|"write"|"destructive"` + explicit `nusage-effect` override.
        let native_spec = dir.join("native.usage.kdl");
        fs::write(
            &native_spec,
            r#"
bin "native"
cmd "inspect" effect="read"
cmd "apply" effect="write"
cmd "nuke" effect="destructive"
cmd "custom" effect="read" {
    nusage-effect "mutate" authority="store:custom"
}
"#,
        )
        .unwrap();

        let mut cat = EffectCatalog::default();
        for p in [&gql_spec, &rpc_spec, &mcp_spec, &grpc_spec, &native_spec] {
            cat.load_spec_file(p).unwrap();
        }

        let gql_q = cat.resolve("gql", &s(&["viewer"]));
        assert_eq!(gql_q.kind, EffectKind::Observe);
        assert_eq!(gql_q.authority, "network");
        let gql_m = cat.resolve("gql", &s(&["create-issue"]));
        assert_eq!(gql_m.kind, EffectKind::Mutate);
        assert_eq!(gql_m.authority, "network");
        let gql_raw = cat.resolve("gql", &s(&["raw-exec"]));
        assert_eq!(gql_raw.kind, EffectKind::Unknown);
        assert_eq!(gql_raw.authority, "network");

        let rpc_r = cat.resolve("rpccli", &s(&["ping"]));
        assert_eq!(rpc_r.kind, EffectKind::Mutate);
        assert_eq!(rpc_r.authority, "rpc");

        let mcp_res = cat.resolve("mcpcli", &s(&["list-res"]));
        assert_eq!(mcp_res.kind, EffectKind::Observe);
        assert_eq!(mcp_res.authority, "mcp");
        let mcp_tool = cat.resolve("mcpcli", &s(&["run-tool"]));
        assert_eq!(mcp_tool.kind, EffectKind::Mutate);
        assert_eq!(mcp_tool.authority, "mcp");

        let grpc_r = cat.resolve("grpccli", &s(&["hello"]));
        assert_eq!(grpc_r.kind, EffectKind::Mutate);
        assert_eq!(grpc_r.authority, "network");

        assert_eq!(
            cat.resolve("native", &s(&["inspect"])).kind,
            EffectKind::Read
        );
        assert_eq!(
            cat.resolve("native", &s(&["apply"])).kind,
            EffectKind::Write
        );
        assert_eq!(
            cat.resolve("native", &s(&["nuke"])).kind,
            EffectKind::Mutate
        );
        let custom = cat.resolve("native", &s(&["custom"]));
        assert_eq!(custom.kind, EffectKind::Mutate);
        assert_eq!(custom.authority, "store:custom");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_spec_file_never_executes_mounts_and_ignores_scripts() {
        let dir =
            std::env::temp_dir().join(format!("nusage-catalog-no-mount-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let marker = dir.join("mount-ran");
        // A `\` would start an escape in the spec.
        let cmd = format!("touch {}", marker.display()).replace('\\', "/");
        let kdl_spec = dir.join("mounted.usage.kdl");
        fs::write(
            &kdl_spec,
            format!("bin \"mounted\"\ncmd \"ok\" effect=\"read\"\nmount run=\"{cmd}\"\n"),
        )
        .unwrap();
        let script = dir.join("script.nu");
        fs::write(
            &script,
            format!("#!/usr/bin/env nus\n#USAGE mount run=\"{cmd}\"\n1\n"),
        )
        .unwrap();

        let mut cat = EffectCatalog::default();
        cat.load_spec_file(&kdl_spec).unwrap();
        cat.load_spec_file(&script).unwrap();

        assert!(
            !marker.exists(),
            "load_spec_file must never execute mount commands"
        );
        assert_eq!(cat.resolve("mounted", &s(&["ok"])).kind, EffectKind::Read);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_catalog_is_cached_in_lazylock() {
        assert!(std::ptr::eq(
            EffectCatalog::defaults(),
            EffectCatalog::defaults()
        ));
        let cloned = EffectCatalog::with_defaults();
        assert_eq!(
            EffectCatalog::defaults().resolve("git", &s(&["status"])),
            cloned.resolve("git", &s(&["status"]))
        );
    }

    #[test]
    fn lookup_errors_resolves_across_leading_flags_and_spaced_script_paths() {
        let mut cat = EffectCatalog::default();
        cat.set_errors(&["./tool/mod.nu", "deploy"], &["DeployFailed"]);
        cat.set_errors(&["nu", "./my script.nu"], &["SpacedFailed"]);

        assert_eq!(
            cat.lookup_errors("./tool/mod.nu", &s(&["-v", "deploy", "prod"])),
            Some(s(&["DeployFailed"]))
        );
        assert_eq!(
            cat.lookup_errors("./tool/mod.nu", &s(&["-c", "prod.toml", "deploy", "prod"])),
            Some(s(&["DeployFailed"]))
        );
        assert_eq!(
            cat.lookup_errors("./tool/mod.nu", &s(&["--config=prod.toml", "deploy"])),
            Some(s(&["DeployFailed"]))
        );
        // After `--`, tokens are positionals and never match subcommands.
        assert_eq!(
            cat.lookup_errors("./tool/mod.nu", &s(&["--", "deploy"])),
            None
        );
        assert_eq!(
            cat.lookup_errors("nu", &s(&["./my script.nu", "world"])),
            Some(s(&["SpacedFailed"]))
        );
    }
}
