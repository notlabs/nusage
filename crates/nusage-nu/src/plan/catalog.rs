//! Effect lattice, Nushell builtin effect table, and CLI effect catalog resolution.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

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

/// Check whether a concrete path escapes the workspace (e.g. `~`, `..` or Nu multidot `...` traversal, any absolute POSIX/Windows/UNC path outside `workspace_root`, or a sibling prefix collision such as `/home/u/app2` against `/home/u/app`).
pub fn is_external_fs_path(path: &str, workspace_root: &str) -> bool {
    if path.is_empty() || path.starts_with('~') {
        return true;
    }
    // Reject `..` and Nushell multidot parent segments (`...`, `....`, etc.) unconditionally
    // (symlinks make lexical folding unsound).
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
pub fn lookup_builtin_effect(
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
    lookup_builtin_effect_io(cmd_name, paths, &[], &[], workspace_root)
}

/// Static effect table for Nushell built-in commands with positional paths plus any named read/write path flag arguments (such as `save --stderr <path>` or `touch --reference <path>`).
pub fn lookup_builtin_effect_io(
    cmd_name: &str,
    paths: &[Option<&str>],
    extra_reads: &[Option<&str>],
    extra_writes: &[Option<&str>],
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
        | "date to-timezone" | "cal" | "into datetime" | "seq date" | "format date" => {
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
        let pos_ext = if paths.is_empty() {
            // `ls` and `du` with no arguments inspect the current workspace directory (`.`).
            !matches!(cmd_name, "ls" | "du")
        } else {
            paths
                .iter()
                .any(|p| p.is_none_or(|path| is_external_fs_path(path, workspace_root)))
        };
        let extra_ext = extra_reads
            .iter()
            .chain(extra_writes.iter())
            .any(|p| p.is_none_or(|path| is_external_fs_path(path, workspace_root)));
        let ext = pos_ext || extra_ext;
        let has_writes = !extra_writes.is_empty();
        let mut reads = Vec::new();
        for p in paths.iter().chain(extra_reads.iter()).flatten() {
            push_unique(&mut reads, p);
        }
        let mut writes = Vec::new();
        for p in extra_writes.iter().flatten() {
            push_unique(&mut writes, p);
        }
        return BuiltinEffect {
            kind: match (has_writes, ext) {
                (true, true) => EffectKind::Mutate,
                (true, false) => EffectKind::Write,
                (false, true) => EffectKind::Observe,
                (false, false) => EffectKind::Read,
            },
            authority: if ext { "external-fs" } else { "workspace" }.into(),
            reads,
            writes,
        };
    }

    if matches!(
        cmd_name,
        "save" | "mkdir" | "rm" | "mv" | "cp" | "touch" | "polars save"
    ) {
        let ext = paths.is_empty()
            || paths
                .iter()
                .chain(extra_reads.iter())
                .chain(extra_writes.iter())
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
        for p in extra_reads.iter().flatten() {
            push_unique(&mut reads, p);
        }
        for p in extra_writes.iter().flatten() {
            push_unique(&mut writes, p);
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

/// How a named flag on a Nushell filesystem builtin uses its path argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FsNamedFlag {
    Read,
    Write,
}

fn shape_is_fs_path(shape: &nu_protocol::SyntaxShape) -> bool {
    use nu_protocol::SyntaxShape;
    match shape {
        SyntaxShape::Filepath | SyntaxShape::Directory => true,
        SyntaxShape::OneOf(shapes) => shapes.iter().any(shape_is_fs_path),
        _ => false,
    }
}

/// Classify a named flag on a Nushell filesystem builtin when it takes a filesystem path (such as `save --stderr` or `touch --reference`).
pub(crate) fn classify_fs_named_flag(
    cmd_name: &str,
    sig: &nu_protocol::Signature,
    long: &str,
    short: Option<&str>,
) -> Option<FsNamedFlag> {
    if cmd_name == "save" && (long == "stderr" || short == Some("e")) {
        return Some(FsNamedFlag::Write);
    }
    if cmd_name == "touch" && (long == "reference" || short == Some("r")) {
        return Some(FsNamedFlag::Read);
    }
    let is_fs_read = matches!(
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
    );
    let is_fs_write = matches!(
        cmd_name,
        "save" | "mkdir" | "rm" | "mv" | "cp" | "touch" | "polars save"
    );
    if (!is_fs_read && !is_fs_write) || long == "exclude" {
        return None;
    }
    let found = sig.named.iter().find(|f| {
        (!long.is_empty() && f.long == long)
            || short.is_some_and(|s| s.len() == 1 && f.short == s.chars().next())
    });
    if let Some(flag) = found
        && flag.arg.as_ref().is_some_and(shape_is_fs_path)
    {
        return Some(if is_fs_write {
            FsNamedFlag::Write
        } else {
            FsNamedFlag::Read
        });
    }
    None
}

/// Pure builtins that can also invoke a user-supplied closure callback when passed one (e.g. `update a {|r| ... }`, `default {|| ... }`, `split list {|x| ... }`, `str replace "a" {|| ... }`).
pub fn accepts_optional_closure_callback(cmd_name: &str) -> bool {
    matches!(
        cmd_name,
        "default"
            | "group-by"
            | "insert"
            | "rename"
            | "sort-by"
            | "split list"
            | "str replace"
            | "update"
            | "upsert"
            | "zip"
    )
}

/// Closed allowlist of purely functional Nushell built-in commands.
/// Any builtin omitted here (including higher-order callback commands such as `each`, `where`, `reduce`, `generate`, `all`, `any`, etc.) conservatively falls back to [`EffectKind::Unknown`].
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
            | "format duration"
            | "format filesize"
            | "grid"
            | "table"
            | "histogram"
            | "metadata"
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
            // Type conversions (excludes `into sqlite` and clock-dependent `into datetime`)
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
            // Pure collection, table, and record transforms (excludes higher-order callback commands)
            | "append"
            | "chunks"
            | "columns"
            | "combinations"
            | "compact"
            | "default"
            | "difference"
            | "drop"
            | "drop column"
            | "drop nth"
            | "enumerate"
            | "every"
            | "find"
            | "first"
            | "flatten"
            | "get"
            | "group-by"
            | "headers"
            | "insert"
            | "intersect"
            | "is-empty"
            | "is-not-empty"
            | "join"
            | "last"
            | "length"
            | "merge"
            | "merge deep"
            | "move"
            | "permutations"
            | "prepend"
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
            | "slice"
            | "sort"
            | "sort-by"
            | "take"
            | "transpose"
            | "union"
            | "uniq"
            | "uniq-by"
            | "update"
            | "upsert"
            | "values"
            | "window"
            | "wrap"
            | "zip"
            // Math, bits, bytes, hashes, matrices, sequences (excludes `seq date`, `matrix map`, `matrix reduce`)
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
            | "matrix max"
            | "matrix mean"
            | "matrix multiply"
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

/// Sentinel argument token emitted by static analysis / partial evaluation for an unresolved spread (`...$args`) so CLI resolution can distinguish an arbitrary-length spread from a single positional argument.
pub(crate) const UNKNOWN_SPREAD_ARG: &str = "<spread>";

/// Precedence layer of a catalog entry so explicit user `--spec` files (including native Usage `effect=` and protocol sidecars) override builtin defaults while preserving explicit `nusage-effect` precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EntrySource {
    Builtin = 0,
    Sidecar = 1,
    NativeEffect = 2,
    ExplicitEffect = 3,
}

/// Per-occurrence value-consumption shape of a declared flag in a `.usage.kdl` spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FlagValueShape {
    /// Minimum number of values consumed by a single occurrence (`0` for booleans and optional-value flags such as `default_missing` / `value_optional`, `1` for standard value flags, `N` for fixed multi-value flags like `--pair <x> <y>` or `arg.var_min`).
    min_values: usize,
    /// Maximum number of values consumed by a single occurrence (`Some(0)` for booleans, `Some(1)` for single-value flags, `Some(N)` for fixed/bounded multi-value flags, `None` for unbounded variadic flag arguments like `--tags <tag>...`).
    max_values: Option<usize>,
    /// Whether the flag's first value must be attached (`--flag=val` / `-fval`), refusing a detached first value (`flag.require_equals`).
    require_equals: bool,
    /// Whether a detached value may begin with `-`, including `--` (`flag.allow_hyphen_values()`).
    allow_hyphen_values: bool,
    /// Whether detached values may be negative numeric literals (`arg.allow_negative_numbers`).
    allow_negative_numbers: bool,
    /// Optional single-byte value delimiter (`arg.delimiter`) that splits one token into multiple values.
    delimiter: Option<char>,
}

impl FlagValueShape {
    const BOOL: Self = Self {
        min_values: 0,
        max_values: Some(0),
        require_equals: false,
        allow_hyphen_values: false,
        allow_negative_numbers: false,
        delimiter: None,
    };
}

/// Detached/attached value-consumption arity of a declared flag in a `.usage.kdl` spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlagArity {
    /// Unambiguous flag value-consumption shape derived from loaded `.usage.kdl` specs.
    Known(FlagValueShape),
    /// Conflicting arity across multiple loaded specs (treated conservatively as ambiguous).
    Ambiguous,
}

/// Known flag arities declared for a command in loaded `.usage.kdl` specs.
#[derive(Debug, Clone, Default)]
struct FlagArities {
    flags: BTreeMap<String, FlagArity>,
}

impl FlagArities {
    fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }

    fn get(&self, flag: &str) -> Option<FlagArity> {
        self.flags.get(flag).copied()
    }

    fn record(&mut self, flag: String, arity: FlagArity) {
        match self.flags.get_mut(&flag) {
            Some(existing) => {
                if *existing != arity {
                    *existing = FlagArity::Ambiguous;
                }
            }
            None => {
                self.flags.insert(flag, arity);
            }
        }
    }

    fn merge(&mut self, other: Self) {
        for (flag, arity) in other.flags {
            self.record(flag, arity);
        }
    }
}

struct ResolvedCommandPath {
    checkpoints: Vec<(Vec<String>, usize, usize)>,
    prefix_flags: Vec<String>,
    ambiguous_before_dd: bool,
}

/// Merged CLI effect, requirement, and declared-error catalog keyed by command word sequence (e.g. `["jj", "git", "fetch"]`).
#[derive(Debug, Clone, Default)]
pub struct EffectCatalog {
    entries: BTreeMap<CommandPath, EffectSpec>,
    entry_sources: BTreeMap<CommandPath, EntrySource>,
    flag_arities: BTreeMap<CommandPath, FlagArities>,
    /// Command paths whose loaded spec declares `subcommand_precedence_over_arg #true`.
    subcommand_precedence_over_arg: BTreeSet<CommandPath>,
    /// Subcommand aliases keyed by `(canonical_parent_path, alias_word) -> canonical_subcommands`.
    cmd_aliases: BTreeMap<(CommandPath, String), BTreeSet<String>>,
    /// Raw GraphQL command paths (`raw=#true`) whose minimum effect floor is `Unknown` (`network`) across all spec loads regardless of load order.
    raw_graphql_cmds: BTreeSet<CommandPath>,
    requirements: CommandRequirements,
    errors: CommandErrors,
    /// Command paths whose declared error set has been authoritatively resolved (for example from an editor buffer shadow), even when empty.
    authoritative_errors: std::collections::BTreeSet<CommandPath>,
}

impl EffectCatalog {
    /// Create a catalog pre-seeded with standard workspace & core CLI effects.
    pub fn with_defaults() -> Self {
        let mut cat = Self::default();
        let _ = cat.load_kdl_with_source(
            DEFAULT_CATALOG_KDL,
            Path::new("<builtin-catalog.usage.kdl>"),
            EntrySource::Builtin,
        );
        cat
    }

    fn enforce_raw_graphql_floor(spec: &mut EffectSpec) {
        spec.kind = EffectKind::Unknown;
        if spec.authority.is_empty() || spec.authority == "workspace" {
            spec.authority = "network".to_string();
        }
    }

    fn register_raw_graphql_cmd(&mut self, path: CommandPath) {
        self.raw_graphql_cmds.insert(path.clone());
        if let Some(existing) = self.entries.get_mut(&path) {
            Self::enforce_raw_graphql_floor(existing);
        } else {
            self.entries.insert(
                path.clone(),
                EffectSpec {
                    kind: EffectKind::Unknown,
                    authority: "network".to_string(),
                    reads: Vec::new(),
                    writes: Vec::new(),
                },
            );
            self.entry_sources.insert(path, EntrySource::NativeEffect);
        }
    }

    fn insert_with_source(&mut self, path: CommandPath, mut spec: EffectSpec, source: EntrySource) {
        let is_raw_gql = self.raw_graphql_cmds.contains(&path);
        if is_raw_gql {
            Self::enforce_raw_graphql_floor(&mut spec);
        }
        let should_replace = self
            .entry_sources
            .get(&path)
            .is_none_or(|existing| *existing <= source);
        if should_replace {
            self.entries.insert(path.clone(), spec);
            self.entry_sources.insert(path, source);
        } else if is_raw_gql && let Some(existing) = self.entries.get_mut(&path) {
            Self::enforce_raw_graphql_floor(existing);
        }
    }

    fn load_kdl_with_source(
        &mut self,
        kdl: &str,
        file: &Path,
        source: EntrySource,
    ) -> Result<(), nusage_spec::Diagnostic> {
        let parsed = parse_catalog_kdl(kdl, file)?;
        for (path, spec) in parsed {
            self.insert_with_source(path, spec, source);
        }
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

    /// Merge `nusage-effect`, `nusage-require`, and `nusage-error` declarations from a KDL string (either a multi-tool catalog or a single binary's `.usage.kdl`).
    pub fn load_kdl(&mut self, kdl: &str, file: &Path) -> Result<(), nusage_spec::Diagnostic> {
        self.load_kdl_with_source(kdl, file, EntrySource::ExplicitEffect)
    }

    /// Load a `.usage.kdl` or `.kdl` catalog file, Usage's native `SpecCommand::effect` annotations, and any sibling protocol sidecar (`.http.kdl`, `.graphql.kdl`, `.rpc.kdl`, `.openrpc.kdl`, `.mcp.kdl`, `.grpc.kdl`) into the catalog without ever executing mount or provider commands.
    ///
    /// Rejects non-`.kdl` paths explicitly so static planning never loads or executes scripts via `context.usage_specs`.
    /// Precedence: explicit `nusage-effect` > native Usage `effect=` > protocol sidecar defaults.
    pub fn load_spec_file(&mut self, path: &Path) -> Result<(), nusage_spec::Diagnostic> {
        if !path.is_file() {
            return Err(nusage_spec::Diagnostic::new(
                path,
                "catalog spec path must be an existing `.kdl` file",
            ));
        }
        if path.extension().and_then(|e| e.to_str()) != Some("kdl") {
            return Err(nusage_spec::Diagnostic::new(
                path,
                "unsupported catalog spec file type (expected `.kdl` / `.usage.kdl`)",
            ));
        }
        let text = fs::read_to_string(path)
            .map_err(|err| nusage_spec::Diagnostic::new(path, format!("cannot read: {err}")))?;
        self.load_kdl(&text, path)?;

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
                McpTransport::Http => "network",
                McpTransport::Stdio => "mcp",
            },
        });

        // Parse Usage's native `SpecCommand::effect` and flag arities inertly (never runs mounts).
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

        // Persist raw GraphQL runner identities on the catalog so no other spec loaded before or
        // after can ever weaken a `raw=#true` GraphQL command below `Unknown` (`network`).
        if let (Some(Protocol::Graphql(gql)), Some(bin_name)) = (&sidecar, &bin) {
            for (cmd_path, op) in &gql.commands {
                if op.raw {
                    let mut words = Vec::with_capacity(cmd_path.words().len() + 1);
                    words.push(bin_name.clone());
                    words.extend(cmd_path.words().iter().cloned());
                    self.register_raw_graphql_cmd(CommandPath(words));
                }
            }
        }

        if let (Some(assembled), Some(bin_name)) = (&assembled, &bin) {
            let mut stack = vec![(vec![bin_name.clone()], &assembled.spec.cmd, Vec::new())];
            while let Some((words, cmd, inherited_globals)) = stack.pop() {
                let mut arities = FlagArities::default();
                let mut globals = inherited_globals;
                for flag in &cmd.flags {
                    if flag.global {
                        globals.push(flag.clone());
                    }
                    record_spec_flag_arity(
                        &mut arities,
                        &flag.long,
                        &flag.hidden_aliases,
                        &flag.short,
                        &flag.hidden_short_aliases,
                        flag.negate.as_deref(),
                        flag_arity_of(
                            flag.arg.as_ref().map(|a| SpecArgShape {
                                var: a.var,
                                var_min: a.var_min,
                                var_max: a.var_max,
                                allow_negative_numbers: a.allow_negative_numbers,
                                delimiter: a.delimiter,
                            }),
                            flag.require_equals,
                            flag.default_missing.is_some(),
                            flag.value_optional,
                            flag.allow_hyphen_values(),
                        ),
                    );
                }
                for flag in &globals {
                    record_spec_flag_arity(
                        &mut arities,
                        &flag.long,
                        &flag.hidden_aliases,
                        &flag.short,
                        &flag.hidden_short_aliases,
                        flag.negate.as_deref(),
                        flag_arity_of(
                            flag.arg.as_ref().map(|a| SpecArgShape {
                                var: a.var,
                                var_min: a.var_min,
                                var_max: a.var_max,
                                allow_negative_numbers: a.allow_negative_numbers,
                                delimiter: a.delimiter,
                            }),
                            flag.require_equals,
                            flag.default_missing.is_some(),
                            flag.value_optional,
                            flag.allow_hyphen_values(),
                        ),
                    );
                }
                let cmd_path = CommandPath(words.clone());
                if cmd.subcommand_precedence_over_arg {
                    self.subcommand_precedence_over_arg.insert(cmd_path.clone());
                }
                if !arities.is_empty() {
                    self.flag_arities
                        .entry(cmd_path.clone())
                        .or_default()
                        .merge(arities);
                }
                if let Some(effect) = cmd.max_effect()
                    && !self.raw_graphql_cmds.contains(&cmd_path)
                {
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
                    self.insert_with_source(cmd_path, spec, EntrySource::NativeEffect);
                }
                for (sub_name, sub_cmd) in &cmd.subcommands {
                    let mut child_words = words.clone();
                    child_words.push(sub_name.clone());
                    for alias in sub_cmd.aliases.iter().chain(&sub_cmd.hidden_aliases) {
                        if alias != sub_name {
                            self.cmd_aliases
                                .entry((CommandPath(words.clone()), alias.clone()))
                                .or_default()
                                .insert(sub_name.clone());
                        }
                    }
                    stack.push((child_words, sub_cmd, globals.clone()));
                }
            }
        }

        // Fill remaining protocol sidecar commands that declared neither `nusage-effect` nor `effect=`.
        if let (Some(proto), Some(bin_name)) = (sidecar, bin) {
            let mut insert_cmd = |cmd_path: &CommandPath, spec: EffectSpec, source: EntrySource| {
                let mut words = Vec::with_capacity(cmd_path.words().len() + 1);
                words.push(bin_name.clone());
                words.extend(cmd_path.words().iter().cloned());
                self.insert_with_source(CommandPath(words), spec, source);
            };
            match proto {
                Protocol::Http(http) => {
                    for (cmd_path, req) in &http.commands {
                        insert_cmd(
                            cmd_path,
                            EffectSpec::from_http_method(&req.method),
                            EntrySource::Sidecar,
                        );
                    }
                }
                Protocol::Graphql(gql) => {
                    for (cmd_path, op) in &gql.commands {
                        // Raw GraphQL runners accept arbitrary documents (including mutations),
                        // so never classify `raw=#true` as a read-only observation even if native
                        // Usage metadata says `effect="read"`.
                        let (kind, source) = if op.raw {
                            (EffectKind::Unknown, EntrySource::NativeEffect)
                        } else if op.operation == "mutation" {
                            (EffectKind::Mutate, EntrySource::Sidecar)
                        } else if op.operation == "query" {
                            (EffectKind::Observe, EntrySource::Sidecar)
                        } else {
                            (EffectKind::Unknown, EntrySource::Sidecar)
                        };
                        insert_cmd(
                            cmd_path,
                            EffectSpec {
                                kind,
                                authority: "network".to_string(),
                                reads: Vec::new(),
                                writes: Vec::new(),
                            },
                            source,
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
                            cmd_path,
                            EffectSpec {
                                kind: EffectKind::Mutate,
                                authority: auth.to_string(),
                                reads: Vec::new(),
                                writes: Vec::new(),
                            },
                            EntrySource::Sidecar,
                        );
                    }
                }
                Protocol::Mcp(mcp) => {
                    let auth = match mcp.transport {
                        McpTransport::Http => "network",
                        McpTransport::Stdio => "mcp",
                    };
                    for (cmd_path, op) in &mcp.commands {
                        let kind = match op.kind {
                            McpOpKind::ResourcesList
                            | McpOpKind::ResourceRead
                            | McpOpKind::PromptsList
                            | McpOpKind::Prompt => EffectKind::Observe,
                            McpOpKind::Tool => EffectKind::Mutate,
                        };
                        insert_cmd(
                            cmd_path,
                            EffectSpec {
                                kind,
                                authority: auth.to_string(),
                                reads: Vec::new(),
                                writes: Vec::new(),
                            },
                            EntrySource::Sidecar,
                        );
                    }
                }
                Protocol::Grpc(grpc) => {
                    for cmd_path in grpc.commands.keys() {
                        insert_cmd(
                            cmd_path,
                            EffectSpec {
                                kind: EffectKind::Mutate,
                                authority: "network".to_string(),
                                reads: Vec::new(),
                                writes: Vec::new(),
                            },
                            EntrySource::Sidecar,
                        );
                    }
                }
            }
        }

        Ok(())
    }

    /// Insert a single entry directly (useful in tests).
    pub fn insert(&mut self, words: &[&str], spec: EffectSpec) {
        self.insert_with_source(
            CommandPath(words.iter().map(|s| (*s).to_string()).collect()),
            spec,
            EntrySource::ExplicitEffect,
        );
    }

    /// Insert declared error tags for a command path directly (useful in tests).
    pub fn insert_errors(&mut self, words: &[&str], tags: &[&str]) {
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

    /// Resolve effective declared `nusage-error` tags for `(bin, args)` using ancestor inheritance.
    pub fn resolve_errors(&self, bin: &str, args: &[String]) -> Vec<String> {
        self.lookup_errors(bin, args).unwrap_or_default()
    }

    /// Resolve declared `nusage-error` tags for `(bin, args)`, returning `Some(tags)` (possibly empty) whenever the command path is present in the catalog or marked authoritative via [`Self::set_errors`], and `None` when unknown.
    pub fn lookup_errors(&self, bin: &str, args: &[String]) -> Option<Vec<String>> {
        if self.errors.is_empty() && self.authoritative_errors.is_empty() {
            return None;
        }
        let resolved_path = self.resolve_command_path(bin, args);
        let full = resolved_path
            .checkpoints
            .last()
            .map(|(k, _, _)| k.clone())
            .unwrap_or_else(|| vec![bin.to_string()]);
        let path = CommandPath(full);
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

    /// Insert declared capability requirements for a command path directly (useful in tests).
    pub fn insert_requirements(&mut self, words: &[&str], reqs: Vec<RequirementSpec>) {
        let path = CommandPath(words.iter().map(|s| (*s).to_string()).collect());
        self.requirements.entry(path).or_default().extend(reqs);
    }

    /// Resolve effective declared `nusage-require` capabilities for `(bin, args)` using ancestor inheritance (skipping declared global/parent flags).
    pub fn resolve_requirements(&self, bin: &str, args: &[String]) -> Vec<RequirementSpec> {
        if self.requirements.is_empty() {
            return Vec::new();
        }
        let resolved_path = self.resolve_command_path(bin, args);
        let full = resolved_path
            .checkpoints
            .last()
            .map(|(k, _, _)| k.clone())
            .unwrap_or_else(|| vec![bin.to_string()]);
        effective_requirements(&self.requirements, &CommandPath(full))
    }

    /// Check whether a root binary name is known in this catalog.
    pub fn has_bin(&self, bin: &str) -> bool {
        self.entries
            .keys()
            .any(|p| p.words().first().is_some_and(|w| w == bin))
    }

    fn has_subcommand_prefix(&self, prefix: &[String]) -> bool {
        let matches = |p: &CommandPath| {
            p.words().len() >= prefix.len() && p.words()[..prefix.len()] == *prefix
        };
        self.entries.keys().any(matches)
            || self.flag_arities.keys().any(matches)
            || self.raw_graphql_cmds.iter().any(matches)
            || self.requirements.keys().any(matches)
            || self.errors.keys().any(matches)
            || self.authoritative_errors.iter().any(matches)
    }

    fn is_subcommand_or_alias(&self, parent_words: &[String], word: &str) -> bool {
        let mut direct = parent_words.to_vec();
        direct.push(word.to_string());
        if self.has_subcommand_prefix(&direct) {
            return true;
        }
        let parent = CommandPath(parent_words.to_vec());
        self.cmd_aliases
            .get(&(parent, word.to_string()))
            .is_some_and(|targets| {
                targets.iter().any(|canon| {
                    let mut cand = parent_words.to_vec();
                    cand.push(canon.clone());
                    self.has_subcommand_prefix(&cand)
                })
            })
    }

    /// Consume a declared flag occurrence at `args[*i]` along with any detached values it definitely takes according to Usage's value-count and hyphen-value rules.
    ///
    /// Returns `true` when consumption is unambiguous and `*i` has advanced past the flag and its consumed values; returns `false` when the detached value boundary is ambiguous so command resolution fails closed.
    fn consume_flag_values(
        &self,
        key: &[String],
        shape: FlagValueShape,
        attached_val: Option<&str>,
        args: &[String],
        i: &mut usize,
        prefix_flags: &mut Vec<String>,
    ) -> bool {
        if shape.max_values == Some(0) {
            prefix_flags.push(args[*i].clone());
            *i += 1;
            return true;
        }

        let mut count = if let Some(val) = attached_val {
            if shape.delimiter.is_some()
                && (val == "<unknown>" || val == UNKNOWN_SPREAD_ARG || val.starts_with('$'))
            {
                return false;
            }
            let supplied = shape.delimiter.map_or(1, |d| val.split(d).count());
            prefix_flags.push(args[*i].clone());
            *i += 1;
            supplied
        } else {
            if shape.require_equals {
                if shape.min_values == 0 {
                    prefix_flags.push(args[*i].clone());
                    *i += 1;
                    return true;
                }
                return false;
            }
            prefix_flags.push(args[*i].clone());
            *i += 1;
            0
        };

        if shape.max_values.is_some_and(|max| count > max) {
            return false;
        }

        let remaining_min = shape.min_values.saturating_sub(count);
        let remaining_max = shape.max_values.map(|max| max.saturating_sub(count));

        if remaining_max == Some(0) {
            return true;
        }

        if remaining_min > 0 && remaining_max == Some(remaining_min) {
            let is_multi_value = shape.max_values.is_none_or(|max| max > 1);
            if is_multi_value
                && !self
                    .subcommand_precedence_over_arg
                    .contains(&CommandPath(key.to_vec()))
            {
                // Multi-value flags without `subcommand_precedence_over_arg #true` can stop
                // subcommand dispatch in Usage while advancing in clap/other CLIs; fail closed.
                return false;
            }
            while count < shape.min_values {
                let Some(next) = args.get(*i).map(String::as_str) else {
                    return false;
                };
                if next == UNKNOWN_SPREAD_ARG {
                    return false;
                }
                if shape.delimiter.is_some() && (next == "<unknown>" || next.starts_with('$')) {
                    return false;
                }
                if count == 0 {
                    if next == "--" {
                        if !shape.allow_hyphen_values {
                            return false;
                        }
                    } else if next.starts_with('-') && next != "-" {
                        if !shape.allow_hyphen_values && !is_negative_number(next) {
                            return false;
                        }
                    } else if is_multi_value && self.is_subcommand_or_alias(key, next) {
                        return false;
                    }
                } else {
                    if next == "--" {
                        return false;
                    }
                    if next.starts_with('-')
                        && next != "-"
                        && !(shape.allow_negative_numbers && is_negative_number(next))
                    {
                        return false;
                    }
                    if self.is_subcommand_or_alias(key, next) {
                        return false;
                    }
                }
                count += shape.delimiter.map_or(1, |d| next.split(d).count());
                prefix_flags.push(args[*i].clone());
                *i += 1;
                if shape.max_values.is_some_and(|max| count > max) {
                    return false;
                }
            }
            return true;
        }

        // Additional optional detached values remain possible (e.g. `default_missing`,
        // `value_optional`, or variadic flag arguments). Only end-of-argv or an explicit `--`
        // that cannot itself be consumed as a hyphen-value is unambiguous.
        match args.get(*i).map(String::as_str) {
            None => remaining_min == 0,
            Some("--") if remaining_min == 0 && !shape.allow_hyphen_values => true,
            Some(_) => false,
        }
    }

    /// Walk leading command words while skipping declared global/parent flags (both boolean and value-taking, long, short, attached, multi-value, and clustered) using loaded spec flag arities.
    fn resolve_command_path(&self, bin: &str, args: &[String]) -> ResolvedCommandPath {
        let mut key = vec![bin.to_string()];
        let mut prefix_flags = Vec::new();
        let mut checkpoints = vec![(key.clone(), 0usize, 0usize)];
        let mut ambiguous_before_dd = false;
        let mut i = 0usize;

        while i < args.len() {
            let tok = args[i].as_str();
            if tok == "--" {
                break;
            }
            if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG || tok.starts_with('$') {
                ambiguous_before_dd = true;
                break;
            }
            if tok.starts_with("--") {
                let arities = self.flag_arities.get(&CommandPath(key.clone()));
                let (flag_name, attached_val) = match tok.split_once('=') {
                    Some((name, val)) => (name, Some(val)),
                    None => (tok, None),
                };
                match arities.and_then(|a| a.get(flag_name)) {
                    Some(FlagArity::Known(shape)) => {
                        if self.consume_flag_values(
                            &key,
                            shape,
                            attached_val,
                            args,
                            &mut i,
                            &mut prefix_flags,
                        ) {
                            continue;
                        }
                        ambiguous_before_dd = true;
                        break;
                    }
                    Some(FlagArity::Ambiguous) | None => {
                        ambiguous_before_dd = true;
                        break;
                    }
                }
            }
            if tok.starts_with('-') && tok != "-" {
                let Some(arities) = self.flag_arities.get(&CommandPath(key.clone())) else {
                    ambiguous_before_dd = true;
                    break;
                };
                let rest = &tok[1..];
                let mut valid = !rest.is_empty();
                let mut terminal_shape: Option<(FlagValueShape, Option<&str>)> = None;
                for (byte_pos, ch) in rest.char_indices() {
                    let flag = format!("-{ch}");
                    let after = &rest[byte_pos + ch.len_utf8()..];
                    match arities.get(&flag) {
                        Some(FlagArity::Known(shape)) if shape.max_values == Some(0) => {
                            if after.starts_with('=') {
                                break;
                            }
                            continue;
                        }
                        Some(FlagArity::Known(shape)) => {
                            let attached = (!after.is_empty())
                                .then(|| after.strip_prefix('=').unwrap_or(after));
                            terminal_shape = Some((shape, attached));
                            break;
                        }
                        Some(FlagArity::Ambiguous) | None => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid {
                    if let Some((shape, attached_val)) = terminal_shape {
                        if self.consume_flag_values(
                            &key,
                            shape,
                            attached_val,
                            args,
                            &mut i,
                            &mut prefix_flags,
                        ) {
                            continue;
                        }
                        ambiguous_before_dd = true;
                        break;
                    }
                    prefix_flags.push(args[i].clone());
                    i += 1;
                    continue;
                }
                ambiguous_before_dd = true;
                break;
            }
            let parent = CommandPath(key.clone());
            let mut direct_candidate = key.clone();
            direct_candidate.push(tok.to_string());
            let direct_matches = self.has_subcommand_prefix(&direct_candidate);

            let alias_targets: Vec<String> = self
                .cmd_aliases
                .get(&(parent, tok.to_string()))
                .into_iter()
                .flatten()
                .filter(|canon| {
                    let mut cand = key.clone();
                    cand.push((*canon).clone());
                    self.has_subcommand_prefix(&cand)
                })
                .cloned()
                .collect();

            match (direct_matches, alias_targets.as_slice()) {
                (true, []) => {
                    key = direct_candidate;
                    i += 1;
                    checkpoints.push((key.clone(), prefix_flags.len(), i));
                    continue;
                }
                (false, [canon]) => {
                    key.push(canon.clone());
                    i += 1;
                    checkpoints.push((key.clone(), prefix_flags.len(), i));
                    continue;
                }
                (false, []) => {
                    break;
                }
                // Either `tok` matches both a direct subcommand and a different alias target,
                // or conflicting specs map `tok` to multiple canonical subcommands.
                _ => {
                    ambiguous_before_dd = true;
                    break;
                }
            }
        }

        ResolvedCommandPath {
            checkpoints,
            prefix_flags,
            ambiguous_before_dd,
        }
    }

    /// Resolve a CLI invocation `(bin, args)` using longest subcommand prefix match and bind any `reads`/`writes` argument/flag selectors against concrete `args` (with an empty workspace root).
    pub fn resolve(&self, bin: &str, args: &[String]) -> ResolvedCliEffect {
        self.resolve_in(bin, args, "")
    }

    /// Resolve a CLI invocation `(bin, args)` relative to `workspace_root`, enforcing read-only flag restrictions and workspace containment on bound read/write paths.
    pub fn resolve_in(
        &self,
        bin: &str,
        args: &[String],
        workspace_root: &str,
    ) -> ResolvedCliEffect {
        let resolved_path = self.resolve_command_path(bin, args);

        for (key, pf_len, tail_idx) in resolved_path.checkpoints.into_iter().rev() {
            let path = CommandPath(key.clone());
            if let Some(spec) = self.entries.get(&path) {
                let mut tail = Vec::with_capacity(pf_len + args.len().saturating_sub(tail_idx));
                tail.extend(resolved_path.prefix_flags[..pf_len].iter().cloned());
                tail.extend(args[tail_idx..].iter().cloned());
                let mut value_flags = collect_flag_selectors(&spec.reads, &spec.writes);
                let mut bool_flags = BTreeSet::new();
                if let Some(arities) = self.flag_arities.get(&path) {
                    for (flag, arity) in &arities.flags {
                        match arity {
                            FlagArity::Known(shape) if shape.max_values == Some(0) => {
                                if !value_flags.contains(flag) {
                                    bool_flags.insert(flag.clone());
                                }
                            }
                            FlagArity::Known(shape)
                                if shape.min_values == 1
                                    && shape.max_values == Some(1)
                                    && !shape.require_equals =>
                            {
                                value_flags.insert(flag.clone());
                            }
                            FlagArity::Known(shape)
                                if shape.require_equals && shape.min_values == 0 =>
                            {
                                if !value_flags.contains(flag) {
                                    bool_flags.insert(flag.clone());
                                }
                            }
                            FlagArity::Known(_) | FlagArity::Ambiguous => {}
                        }
                    }
                }

                let is_git = key.first().map(String::as_str) == Some("git");
                let is_git_init = is_git && key.len() == 2 && key[1] == "init";
                let is_git_diff = is_git && key.len() == 2 && key[1] == "diff";
                let is_git_grep = is_git && key.len() == 2 && key[1] == "grep";
                let mut git_escalate_unknown: Option<&'static str> = None;

                // Never allow dangerous or unrecognized Git global options (`--git-dir`,
                // `--work-tree`, `--exec-path`, `--config-env`, `--namespace`, `--super-prefix`,
                // `-C`, `-c`, or abbreviations like `--git-d=/tmp/g`) to hide behind a custom or
                // weak catalog entry.
                if is_git
                    && (has_dangerous_git_global_flag(&resolved_path.prefix_flags[..pf_len])
                        || (key.len() == 1 && has_dangerous_git_global_flag(&tail)))
                {
                    git_escalate_unknown = Some("external:git");
                }

                // Resolve Git `parse-options` long-option abbreviations and enforce closed option
                // validation on `git init` and path-bearing/effectful Git subcommands.
                if is_git_init {
                    let (normalized, unrecognized) =
                        normalize_git_init_tail(&tail, &mut value_flags, &mut bool_flags);
                    tail = normalized;
                    if unrecognized {
                        git_escalate_unknown.get_or_insert("external-fs");
                    }
                } else if is_git && key.len() == 2 && key[1] != "branch" {
                    let mut path_long_flags: Vec<String> = value_flags
                        .iter()
                        .filter(|f| f.starts_with("--"))
                        .cloned()
                        .collect();
                    if is_git_diff || is_git_grep {
                        push_unique(&mut path_long_flags, "--no-index");
                    }
                    if is_git_grep {
                        push_unique(&mut path_long_flags, "--open-files-in-pager");
                    }
                    if !path_long_flags.is_empty() {
                        let (normalized, escalate_opt) = normalize_git_subcommand_path_flags(
                            &tail,
                            &path_long_flags,
                            &value_flags,
                            workspace_root,
                        );
                        tail = normalized;
                        if escalate_opt {
                            git_escalate_unknown.get_or_insert("external-fs");
                        }
                    }
                }

                let git_diff_no_index = is_git_diff
                    && tail
                        .iter()
                        .take_while(|t| *t != "--")
                        .any(|t| t == "--no-index" || t.starts_with("--no-index="));
                let git_grep_no_index = is_git_grep
                    && tail
                        .iter()
                        .take_while(|t| *t != "--")
                        .any(|t| t == "--no-index" || t.starts_with("--no-index="));
                if is_git_grep && git_grep_opens_pager(&tail) {
                    git_escalate_unknown = Some("external:git");
                }
                let mut read_selectors = spec.reads.clone();
                if git_diff_no_index || git_grep_no_index {
                    bool_flags.insert("--no-index".into());
                    read_selectors.push("arg:0..".into());
                }

                let is_usage_generate = key.len() >= 2 && key[0] == "usage" && key[1] == "generate";
                if is_usage_generate {
                    value_flags.insert("--template".into());
                }

                let mut reads = bind_io_specs(&read_selectors, &tail, &value_flags, &bool_flags);
                if is_git_diff {
                    // Git implicitly enters `--no-index` mode when given external filesystem paths
                    // even without `--no-index` (and with or without `--`).
                    collect_git_diff_external_operands(
                        &tail,
                        &value_flags,
                        workspace_root,
                        &mut reads,
                    );
                }
                let writes = bind_io_specs(&spec.writes, &tail, &value_flags, &bool_flags);
                let mut kind =
                    if writes.matched && matches!(spec.kind, EffectKind::Pure | EffectKind::Read) {
                        EffectKind::Write
                    } else {
                        spec.kind
                    };
                let mut authority = spec.authority.clone();

                // When command-path resolution stopped at an unresolved flag/dynamic token before
                // `--`, any reachable descendant subcommand (especially a `raw=#true` GraphQL
                // runner or a stricter subcommand effect) remains reachable at runtime.
                if resolved_path.ambiguous_before_dd {
                    if self.raw_graphql_cmds.iter().any(|raw_path| {
                        raw_path.words().len() >= key.len()
                            && raw_path.words()[..key.len()] == key[..]
                    }) {
                        kind = EffectKind::Unknown;
                        if authority.is_empty() || authority == "workspace" {
                            authority = "network".into();
                        }
                    }
                    for (desc_path, desc_spec) in &self.entries {
                        if desc_path.words().len() > key.len()
                            && desc_path.words()[..key.len()] == key[..]
                            && desc_spec.kind.rank(&desc_spec.authority) > kind.rank(&authority)
                        {
                            kind = desc_spec.kind;
                            authority = desc_spec.authority.clone();
                        }
                    }
                }

                // Escalate unrecognized/ambiguous Git options or dangerous Git global flags.
                if let Some(esc_auth) = git_escalate_unknown {
                    kind = EffectKind::Unknown;
                    if authority == "workspace" || esc_auth == "external:git" {
                        authority = esc_auth.into();
                    }
                }

                // Restrict `git branch` read classification strictly to proven read-only forms.
                let is_git_branch = key.len() == 2 && key[0] == "git" && key[1] == "branch";
                if is_git_branch && kind == EffectKind::Read && !is_git_branch_read_only(&tail) {
                    kind = EffectKind::Write;
                }

                // Escalate `usage generate` flags that execute commands (`--usage-cmd`, `--view`),
                // install files outside the workspace (`--install`), or read template files (`--template`).
                if is_usage_generate {
                    let mut i = 0;
                    while i < tail.len() && tail[i] != "--" {
                        let tok = tail[i].as_str();
                        if tok == "--usage-cmd"
                            || tok.starts_with("--usage-cmd=")
                            || tok == "--view"
                            || tok.starts_with("--view=")
                        {
                            kind = EffectKind::Unknown;
                            authority = "external:usage".into();
                        } else if tok == "--install" || tok.starts_with("--install=") {
                            if kind.rank(&authority) < EffectKind::Unknown.rank("external-fs") {
                                kind = EffectKind::Unknown;
                                authority = "external-fs".into();
                            }
                        } else if tok == "--template" || tok.starts_with("--template=") {
                            reads.matched = true;
                            let raw_val = if let Some((_, v)) = tok.split_once('=') {
                                Some(v)
                            } else {
                                i += 1;
                                tail.get(i).map(String::as_str)
                            };
                            match raw_val.and_then(|v| v.split_once('=')).map(|(_, p)| p) {
                                Some(p)
                                    if !p.is_empty()
                                        && p != "<unknown>"
                                        && p != UNKNOWN_SPREAD_ARG =>
                                {
                                    push_unique(&mut reads.values, p);
                                }
                                _ => {
                                    reads.has_unknown = true;
                                }
                            }
                        }
                        i += 1;
                    }
                }

                // Unresolved spreads or unconsumed dynamic arguments before `--` on commands with
                // write/mutating/escalating flags can inject arbitrary flags (`--view=...`,
                // `--install`, `--output=...`, `--edit-description`, etc.) and must escalate.
                if has_option_capable_unknown_before_dd(&tail, &value_flags, &bool_flags)
                    && (!spec.writes.is_empty() || is_git_branch || is_usage_generate)
                {
                    kind = EffectKind::Unknown;
                    if authority == "workspace" {
                        authority = if is_usage_generate {
                            "external:usage".into()
                        } else {
                            "external-fs".into()
                        };
                    }
                }

                // Enforce workspace containment on bound CLI write and read paths.
                let ext_write = writes.matched
                    && (writes.has_unknown
                        || writes
                            .values
                            .iter()
                            .any(|p| is_external_fs_path(p, workspace_root)));
                let ext_read = reads.matched
                    && (reads.has_unknown
                        || reads
                            .values
                            .iter()
                            .any(|p| is_external_fs_path(p, workspace_root)));

                if ext_write {
                    if kind.rank(&authority) < EffectKind::Mutate.rank("external-fs") {
                        kind = EffectKind::Mutate;
                        authority = "external-fs".into();
                    }
                } else if ext_read && authority == "workspace" {
                    if matches!(kind, EffectKind::Pure | EffectKind::Read) {
                        kind = EffectKind::Observe;
                        authority = "external-fs".into();
                    } else if kind == EffectKind::Write {
                        kind = EffectKind::Mutate;
                        authority = "external-fs".into();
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

#[derive(Debug, Clone, Copy)]
struct SpecArgShape {
    var: bool,
    var_min: Option<usize>,
    var_max: Option<usize>,
    allow_negative_numbers: bool,
    delimiter: Option<char>,
}

fn flag_arity_of(
    arg_shape: Option<SpecArgShape>,
    require_equals: bool,
    has_default_missing: bool,
    value_optional: bool,
    allow_hyphen_values: bool,
) -> FlagArity {
    let Some(arg) = arg_shape else {
        return FlagArity::Known(FlagValueShape::BOOL);
    };
    let optional_first = has_default_missing || value_optional;
    let (min_values, max_values) = if arg.var {
        let min = if optional_first {
            0
        } else {
            arg.var_min.unwrap_or(1)
        };
        (min, arg.var_max)
    } else {
        (usize::from(!optional_first), Some(1))
    };
    FlagArity::Known(FlagValueShape {
        min_values,
        max_values,
        require_equals,
        allow_hyphen_values,
        allow_negative_numbers: arg.allow_negative_numbers,
        delimiter: arg.delimiter,
    })
}

fn is_negative_number(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], Some(&rest[at + 1..])),
        None => (rest, None),
    };
    let mut seen_digit = false;
    let mut seen_dot = false;
    for ch in mantissa.chars() {
        match ch {
            '0'..='9' => seen_digit = true,
            '.' if !seen_dot => seen_dot = true,
            _ => return false,
        }
    }
    if !seen_digit {
        return false;
    }
    match exponent {
        None => true,
        Some(exp) => {
            let digits = exp
                .strip_prefix('+')
                .or_else(|| exp.strip_prefix('-'))
                .unwrap_or(exp);
            !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitOptKind {
    Bool,
    OptionalEquals,
    Value,
}

struct GitLongOpt {
    canonical: &'static str,
    kind: GitOptKind,
    negatable: bool,
}

const GIT_INIT_LONG_OPTIONS: &[GitLongOpt] = &[
    GitLongOpt {
        canonical: "--template",
        kind: GitOptKind::Value,
        negatable: true,
    },
    GitLongOpt {
        canonical: "--separate-git-dir",
        kind: GitOptKind::Value,
        negatable: true,
    },
    GitLongOpt {
        canonical: "--quiet",
        kind: GitOptKind::Bool,
        negatable: true,
    },
    GitLongOpt {
        canonical: "--bare",
        kind: GitOptKind::Bool,
        negatable: true,
    },
    GitLongOpt {
        canonical: "--initial-branch",
        kind: GitOptKind::Value,
        negatable: true,
    },
    GitLongOpt {
        canonical: "--object-format",
        kind: GitOptKind::Value,
        negatable: true,
    },
    GitLongOpt {
        canonical: "--ref-format",
        kind: GitOptKind::Value,
        negatable: true,
    },
    GitLongOpt {
        canonical: "--shared",
        kind: GitOptKind::OptionalEquals,
        negatable: true,
    },
];

const GIT_SAFE_GLOBAL_LONG_OPTIONS: &[&str] = &["--no-pager", "--paginate"];

const GIT_DANGEROUS_GLOBAL_LONG_OPTIONS: &[&str] = &[
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
    "--super-prefix",
    "--config-env",
    "--attr-source",
    "--bare",
];

enum GitLongMatch {
    Matched(&'static str, GitOptKind),
    Negated(String),
    Unrecognized,
}

fn resolve_git_long_prefix(raw_opt: &str, table: &[GitLongOpt]) -> GitLongMatch {
    if !raw_opt.starts_with("--") || raw_opt.len() < 3 {
        return GitLongMatch::Unrecognized;
    }
    for opt in table {
        if raw_opt == opt.canonical {
            return GitLongMatch::Matched(opt.canonical, opt.kind);
        }
    }
    for opt in table {
        if opt.negatable
            && let Some(rest) = raw_opt.strip_prefix("--no-")
            && rest == &opt.canonical[2..]
        {
            return GitLongMatch::Negated(raw_opt.to_string());
        }
    }
    let mut matched: Option<GitLongMatch> = None;
    let mut match_count = 0usize;
    for opt in table {
        if opt.canonical.starts_with(raw_opt) {
            matched = Some(GitLongMatch::Matched(opt.canonical, opt.kind));
            match_count += 1;
        }
        if opt.negatable {
            let neg = format!("--no-{}", &opt.canonical[2..]);
            if neg.starts_with(raw_opt) {
                matched = Some(GitLongMatch::Negated(neg));
                match_count += 1;
            }
        }
    }
    if match_count == 1 {
        matched.unwrap_or(GitLongMatch::Unrecognized)
    } else {
        GitLongMatch::Unrecognized
    }
}

/// Return `true` when pre-subcommand `git` tokens contain any dangerous Git global option (such as `--git-dir`, `--work-tree`, `--exec-path`, `--config-env`, `--namespace`, `--super-prefix`, `-C`, `-c`, or an abbreviation/unrecognized flag).
fn has_dangerous_git_global_flag(tokens: &[String]) -> bool {
    for tok in tokens {
        if tok == "--" {
            break;
        }
        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
            return true;
        }
        if tok.starts_with("--") {
            let raw_opt = tok.split_once('=').map_or(tok.as_str(), |(k, _)| k);
            if GIT_SAFE_GLOBAL_LONG_OPTIONS.contains(&raw_opt) && !tok.contains('=') {
                continue;
            }
            if GIT_DANGEROUS_GLOBAL_LONG_OPTIONS
                .iter()
                .any(|cand| cand.starts_with(raw_opt))
                || raw_opt.len() >= 3
            {
                return true;
            }
        } else if tok.starts_with('-') && tok != "-" {
            if matches!(tok.as_str(), "-p" | "-P") {
                continue;
            }
            return true;
        }
    }
    false
}

/// Normalize `git init` arguments by resolving unambiguous Git `parse-options` long-option prefixes, registering `git init`'s known safe boolean/value flags, and reporting whether any unrecognized or ambiguous option appeared before `--`.
fn normalize_git_init_tail(
    tail: &[String],
    value_flags: &mut BTreeSet<String>,
    bool_flags: &mut BTreeSet<String>,
) -> (Vec<String>, bool) {
    bool_flags.insert("-q".into());
    value_flags.insert("-b".into());
    for opt in GIT_INIT_LONG_OPTIONS {
        match opt.kind {
            GitOptKind::Bool | GitOptKind::OptionalEquals => {
                bool_flags.insert(opt.canonical.into());
            }
            GitOptKind::Value => {
                value_flags.insert(opt.canonical.into());
            }
        }
        if opt.negatable {
            bool_flags.insert(format!("--no-{}", &opt.canonical[2..]));
        }
    }

    let mut out = Vec::with_capacity(tail.len());
    let mut unrecognized = false;
    let mut i = 0;
    while i < tail.len() {
        let tok = tail[i].as_str();
        if tok == "--" {
            out.extend(tail[i..].iter().cloned());
            break;
        }
        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
            out.push(tail[i].clone());
            i += 1;
            continue;
        }
        if tok.starts_with("--") {
            let (raw_opt, attached) = match tok.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (tok, None),
            };
            match resolve_git_long_prefix(raw_opt, GIT_INIT_LONG_OPTIONS) {
                GitLongMatch::Matched(canon, GitOptKind::Bool) => {
                    if attached.is_some() {
                        unrecognized = true;
                        out.push(tail[i].clone());
                    } else {
                        out.push(canon.to_string());
                    }
                    i += 1;
                }
                GitLongMatch::Negated(canon) => {
                    if attached.is_some() {
                        unrecognized = true;
                        out.push(tail[i].clone());
                    } else {
                        out.push(canon);
                    }
                    i += 1;
                }
                GitLongMatch::Matched(canon, GitOptKind::OptionalEquals) => {
                    match attached {
                        Some(v) => out.push(format!("{canon}={v}")),
                        None => out.push(canon.to_string()),
                    }
                    i += 1;
                }
                GitLongMatch::Matched(canon, GitOptKind::Value) => match attached {
                    Some(v) => {
                        out.push(format!("{canon}={v}"));
                        i += 1;
                    }
                    None => {
                        out.push(canon.to_string());
                        i += 1;
                        if let Some(next) = tail.get(i)
                            && next != UNKNOWN_SPREAD_ARG
                        {
                            out.push(next.clone());
                            i += 1;
                        }
                    }
                },
                GitLongMatch::Unrecognized => {
                    unrecognized = true;
                    out.push(tail[i].clone());
                    i += 1;
                }
            }
            continue;
        }
        if tok.starts_with('-') && tok != "-" {
            let rest = &tok[1..];
            let mut takes_next = false;
            for (byte_pos, ch) in rest.char_indices() {
                let after = &rest[byte_pos + ch.len_utf8()..];
                match ch {
                    'q' => {}
                    'b' => {
                        if after.is_empty() {
                            takes_next = true;
                        }
                        break;
                    }
                    _ => {
                        unrecognized = true;
                        break;
                    }
                }
            }
            out.push(tail[i].clone());
            i += 1;
            if !unrecognized
                && takes_next
                && let Some(next) = tail.get(i)
                && next != UNKNOWN_SPREAD_ARG
            {
                out.push(next.clone());
                i += 1;
            }
            continue;
        }
        out.push(tail[i].clone());
        i += 1;
    }
    (out, unrecognized)
}

/// Resolve unambiguous prefixes of declared path-bearing or effectful long flags on Git subcommands (such as `--output`, `--no-index`, `--ignore-revs-file`, `--contents`, `--open-files-in-pager`), reporting `true` when an abbreviated prefix is ambiguous across multiple tracked flags or an unrecognized `--<opt>=<val>` carries an external filesystem path.
fn normalize_git_subcommand_path_flags(
    tail: &[String],
    path_long_flags: &[String],
    value_flags: &BTreeSet<String>,
    workspace_root: &str,
) -> (Vec<String>, bool) {
    let mut out = Vec::with_capacity(tail.len());
    let mut escalate = false;
    let mut i = 0;
    while i < tail.len() {
        let tok = tail[i].as_str();
        if tok == "--" {
            out.extend(tail[i..].iter().cloned());
            break;
        }
        if tok.starts_with("--") {
            let (raw_opt, attached) = match tok.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (tok, None),
            };
            let resolved =
                if let Some(exact) = path_long_flags.iter().find(|f| f.as_str() == raw_opt) {
                    Some(exact.as_str())
                } else if raw_opt.len() >= 3 {
                    let mut matches = path_long_flags
                        .iter()
                        .filter(|cand| cand.starts_with(raw_opt));
                    match (matches.next(), matches.next()) {
                        (Some(only), None) => Some(only.as_str()),
                        (Some(_), Some(_)) => {
                            escalate = true;
                            None
                        }
                        (None, _) => None,
                    }
                } else {
                    None
                };
            if let Some(canon) = resolved {
                match attached {
                    Some(v) => {
                        out.push(format!("{canon}={v}"));
                        i += 1;
                    }
                    None => {
                        out.push(canon.to_string());
                        i += 1;
                        if value_flags.contains(canon)
                            && let Some(next) = tail.get(i)
                            && next != UNKNOWN_SPREAD_ARG
                        {
                            out.push(next.clone());
                            i += 1;
                        }
                    }
                }
            } else {
                if let Some(val) = attached
                    && is_external_fs_path(val, workspace_root)
                {
                    escalate = true;
                }
                out.push(tail[i].clone());
                i += 1;
            }
            continue;
        }
        out.push(tail[i].clone());
        i += 1;
    }
    (out, escalate)
}

/// Return `true` when `git grep` enables `--open-files-in-pager` (`-O`), which launches an external pager/command.
fn git_grep_opens_pager(tail: &[String]) -> bool {
    for tok in tail {
        if tok == "--" {
            break;
        }
        if tok == "--open-files-in-pager" || tok.starts_with("--open-files-in-pager=") {
            return true;
        }
        if tok.starts_with('-') && !tok.starts_with("--") && tok != "-" {
            for ch in tok[1..].chars() {
                if ch == 'O' {
                    return true;
                }
                if ch == 'f' {
                    // `-f<file>` consumes the rest of the short-option token as a filename.
                    break;
                }
            }
        }
    }
    false
}

fn record_spec_flag_arity(
    arities: &mut FlagArities,
    long: &[String],
    hidden_long: &[String],
    short: &[char],
    hidden_short: &[char],
    negate: Option<&str>,
    arity: FlagArity,
) {
    for name in long.iter().chain(hidden_long) {
        arities.record(format!("--{name}"), arity);
    }
    for ch in short.iter().chain(hidden_short) {
        arities.record(format!("-{ch}"), arity);
    }
    if let Some(neg) = negate {
        arities.record(neg.to_string(), FlagArity::Known(FlagValueShape::BOOL));
    }
}

/// Return `true` only when a `git branch` invocation is provably read-only (listing or inspecting branches with no branch creation, deletion, rename, copy, or upstream mutation).
fn is_git_branch_read_only(tail: &[String]) -> bool {
    let mut list_mode = false;
    let mut after_double_dash = false;
    let mut i = 0;
    while i < tail.len() {
        let tok = tail[i].as_str();
        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
            return false;
        }
        if after_double_dash {
            if !list_mode {
                return false;
            }
            i += 1;
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if tok == "--list" {
            list_mode = true;
            i += 1;
            continue;
        }
        if matches!(
            tok,
            "--show-current"
                | "-a"
                | "--all"
                | "-r"
                | "--remotes"
                | "-v"
                | "-vv"
                | "--verbose"
                | "-i"
                | "--ignore-case"
                | "-q"
                | "--quiet"
                | "--color"
                | "--no-color"
                | "--column"
                | "--no-column"
                | "--abbrev"
                | "--no-abbrev"
                | "--merged"
                | "--no-merged"
                | "--no-contains"
        ) {
            i += 1;
            continue;
        }
        if tok.starts_with('-')
            && !tok.starts_with("--")
            && tok.len() > 2
            && tok[1..]
                .bytes()
                .all(|b| matches!(b, b'a' | b'r' | b'v' | b'i' | b'q'))
        {
            i += 1;
            continue;
        }
        if let Some((flag, _)) = tok.split_once('=')
            && matches!(
                flag,
                "--color"
                    | "--column"
                    | "--abbrev"
                    | "--sort"
                    | "--format"
                    | "--merged"
                    | "--no-merged"
                    | "--contains"
                    | "--no-contains"
                    | "--points-at"
            )
        {
            i += 1;
            continue;
        }
        if matches!(
            tok,
            "--sort" | "--format" | "--contains" | "--no-contains" | "--points-at"
        ) {
            let Some(next) = tail.get(i + 1) else {
                return false;
            };
            if next == "<unknown>" || next == UNKNOWN_SPREAD_ARG {
                return false;
            }
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            return false;
        }
        if !list_mode {
            return false;
        }
        i += 1;
    }
    true
}

/// Return `true` when an unresolved spread (`<spread>`) or an unconsumed dynamic argument (`<unknown>`) appears before `--` in an option-capable position (not demonstrably consumed as the value of a recognized option flag).
fn has_option_capable_unknown_before_dd(
    tail: &[String],
    value_flags: &BTreeSet<String>,
    bool_flags: &BTreeSet<String>,
) -> bool {
    let mut i = 0;
    while i < tail.len() {
        let tok = tail[i].as_str();
        if tok == "--" {
            return false;
        }
        if tok == UNKNOWN_SPREAD_ARG || tok == "<unknown>" {
            return true;
        }
        if tok.starts_with("--") {
            if tok.contains('=') {
                i += 1;
            } else if value_flags.contains(tok) {
                if let Some(next) = tail.get(i + 1) {
                    if next == UNKNOWN_SPREAD_ARG {
                        return true;
                    }
                    if !next.starts_with('-') || next == "-" {
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            } else {
                // Known bool flag or unrecognized flag: never swallow a following `<unknown>`.
                i += 1;
            }
        } else if tok.starts_with('-') && tok != "-" {
            if value_flags.contains(tok) {
                if let Some(next) = tail.get(i + 1) {
                    if next == UNKNOWN_SPREAD_ARG {
                        return true;
                    }
                    if !next.starts_with('-') || next == "-" {
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            } else if bool_flags.contains(tok) {
                i += 1;
            } else {
                let rest = &tok[1..];
                let mut saw_unknown = false;
                let mut consumed_next = false;
                for (byte_pos, ch) in rest.char_indices() {
                    let flag = format!("-{ch}");
                    let after = &rest[byte_pos + ch.len_utf8()..];
                    if value_flags.contains(&flag) {
                        if after.is_empty()
                            && !saw_unknown
                            && let Some(next) = tail.get(i + 1)
                        {
                            if next == UNKNOWN_SPREAD_ARG {
                                return true;
                            }
                            if !next.starts_with('-') || next == "-" {
                                consumed_next = true;
                            }
                        }
                        break;
                    } else if !bool_flags.contains(&flag) {
                        saw_unknown = true;
                        if ch == '/' || ch == '\\' || after.starts_with('=') {
                            break;
                        }
                    }
                }
                i += if consumed_next { 2 } else { 1 };
            }
        } else {
            i += 1;
        }
    }
    false
}

/// Inspect `git diff` positional operands (both before and after `--`) for external filesystem paths or unresolved dynamic path operands that can trigger Git's implicit `--no-index` comparison, while preserving workspace-safe git refspecs (`HEAD~`, `main..HEAD`, `origin/main`).
fn collect_git_diff_external_operands(
    tail: &[String],
    value_flags: &BTreeSet<String>,
    workspace_root: &str,
    reads: &mut BoundIo,
) {
    let mut after_dd = false;
    let mut i = 0;
    while i < tail.len() {
        let tok = tail[i].as_str();
        if after_dd {
            if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                reads.matched = true;
                reads.has_unknown = true;
            } else if is_external_fs_path(tok, workspace_root) {
                reads.matched = true;
                push_unique(&mut reads.values, tok);
            }
            i += 1;
            continue;
        }
        if tok == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
            reads.matched = true;
            reads.has_unknown = true;
            i += 1;
            continue;
        }
        if tok.starts_with("--") {
            if !tok.contains('=')
                && value_flags.contains(tok)
                && tail.get(i + 1).is_some_and(|next| {
                    next != UNKNOWN_SPREAD_ARG && (!next.starts_with('-') || next == "-")
                })
            {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if tok.starts_with('-') && tok != "-" {
            if value_flags.contains(tok)
                && tail.get(i + 1).is_some_and(|next| {
                    next != UNKNOWN_SPREAD_ARG && (!next.starts_with('-') || next == "-")
                })
            {
                i += 2;
                continue;
            }
            let rest = &tok[1..];
            let mut consumes_next = false;
            for (byte_pos, ch) in rest.char_indices() {
                let flag = format!("-{ch}");
                let after = &rest[byte_pos + ch.len_utf8()..];
                if value_flags.contains(&flag) {
                    if after.is_empty()
                        && tail.get(i + 1).is_some_and(|next| {
                            next != UNKNOWN_SPREAD_ARG && (!next.starts_with('-') || next == "-")
                        })
                    {
                        consumes_next = true;
                    }
                    break;
                }
                if ch == '/' || ch == '\\' || after.starts_with('=') {
                    break;
                }
            }
            i += if consumes_next { 2 } else { 1 };
            continue;
        }
        if is_external_fs_path(tok, workspace_root) {
            reads.matched = true;
            push_unique(&mut reads.values, tok);
        }
        i += 1;
    }
}

struct BoundIo {
    values: Vec<String>,
    matched: bool,
    has_unknown: bool,
}

/// Collect every flag name (including grouped aliases such as `["flag:-o", "--output"]`) declared across `reads` and `writes` so [`bind_io_specs`] knows which selector flags consume a following token.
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

/// Bind `arg:<n>`, `arg:<n>..`, and `flag:<name>` selectors against concrete post-subcommand CLI args.
///
/// Honors `--` end-of-options, treats lone `-` as a positional, parses clustered and attached short-option values (`-o/tmp/x=y`, `-pO/tmp/order`, `-pO /tmp/order`) safely on UTF-8 boundaries, preserves `<unknown>` / `<spread>` slots, and avoids mis-attributing an unrecognized option's value token as a positional argument.
fn bind_io_specs(
    selectors: &[String],
    tail: &[String],
    value_flags: &BTreeSet<String>,
    bool_flags: &BTreeSet<String>,
) -> BoundIo {
    if selectors.is_empty() || tail.is_empty() {
        return BoundIo {
            values: Vec::new(),
            matched: false,
            has_unknown: false,
        };
    }
    let mut positionals: Vec<Option<&str>> = Vec::new();
    let mut positional_tainted_from: Option<usize> = None;
    let mut saw_tainted_non_flag = false;
    let mut saw_unknown_before_dd = false;
    let mut present_flags: BTreeSet<String> = BTreeSet::new();
    let mut unknown_flags: BTreeSet<String> = BTreeSet::new();
    let mut flag_values: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut after_double_dash = false;

    let mut i = 0;
    while i < tail.len() {
        let tok = &tail[i];
        if after_double_dash {
            if tok == UNKNOWN_SPREAD_ARG {
                positional_tainted_from.get_or_insert(positionals.len());
                saw_tainted_non_flag = true;
            } else if positional_tainted_from.is_none() {
                positionals.push((tok != "<unknown>").then_some(tok.as_str()));
            } else {
                saw_tainted_non_flag = true;
            }
            i += 1;
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }
        if tok == UNKNOWN_SPREAD_ARG {
            saw_unknown_before_dd = true;
            positional_tainted_from.get_or_insert(positionals.len());
            saw_tainted_non_flag = true;
            i += 1;
            continue;
        }
        if tok == "<unknown>" {
            saw_unknown_before_dd = true;
            if positional_tainted_from.is_none() {
                positionals.push(None);
            } else {
                saw_tainted_non_flag = true;
            }
            i += 1;
            continue;
        }
        if tok.starts_with("--") {
            if let Some((k, v)) = tok.split_once('=') {
                present_flags.insert(k.to_string());
                if v.is_empty() || v == "<unknown>" || v == UNKNOWN_SPREAD_ARG {
                    unknown_flags.insert(k.to_string());
                } else {
                    flag_values
                        .entry(k.to_string())
                        .or_default()
                        .push(v.to_string());
                }
                i += 1;
            } else {
                present_flags.insert(tok.clone());
                if value_flags.contains(tok) {
                    if let Some(next) = tail.get(i + 1) {
                        if next == "<unknown>" || next == UNKNOWN_SPREAD_ARG {
                            unknown_flags.insert(tok.clone());
                            i += 2;
                        } else if !next.starts_with('-') || next == "-" {
                            flag_values
                                .entry(tok.clone())
                                .or_default()
                                .push(next.clone());
                            i += 2;
                        } else {
                            unknown_flags.insert(tok.clone());
                            i += 1;
                        }
                    } else {
                        unknown_flags.insert(tok.clone());
                        i += 1;
                    }
                } else if bool_flags.contains(tok) {
                    i += 1;
                } else if let Some(next) = tail.get(i + 1)
                    && next != "<unknown>"
                    && next != UNKNOWN_SPREAD_ARG
                    && (!next.starts_with('-') || next == "-")
                {
                    positional_tainted_from.get_or_insert(positionals.len());
                    saw_tainted_non_flag = true;
                    i += 2;
                } else {
                    if tail
                        .get(i + 1)
                        .is_some_and(|next| next == "<unknown>" || next == UNKNOWN_SPREAD_ARG)
                    {
                        positional_tainted_from.get_or_insert(positionals.len());
                        saw_tainted_non_flag = true;
                    }
                    i += 1;
                }
            }
        } else if tok.starts_with('-') && tok != "-" {
            if value_flags.contains(tok) {
                present_flags.insert(tok.clone());
                if let Some(next) = tail.get(i + 1) {
                    if next == "<unknown>" || next == UNKNOWN_SPREAD_ARG {
                        unknown_flags.insert(tok.clone());
                        i += 2;
                    } else if !next.starts_with('-') || next == "-" {
                        flag_values
                            .entry(tok.clone())
                            .or_default()
                            .push(next.clone());
                        i += 2;
                    } else {
                        unknown_flags.insert(tok.clone());
                        i += 1;
                    }
                } else {
                    unknown_flags.insert(tok.clone());
                    i += 1;
                }
            } else if bool_flags.contains(tok) {
                present_flags.insert(tok.clone());
                i += 1;
            } else {
                // Parse single or clustered short options (`-o/tmp/x=y`, `-pO/tmp/order`,
                // `-pO /tmp/order`) char-by-char on UTF-8 boundaries. When an unknown short
                // option precedes more characters, keep scanning so any subsequent value flag
                // (such as `-O` after boolean `-p`) is still captured, while conservatively
                // tainting positionals if the token or next token could be consumed.
                let rest = &tok[1..];
                let mut saw_unknown = false;
                let mut consumed_rest = false;
                let mut consumed_next = false;
                for (byte_pos, ch) in rest.char_indices() {
                    let flag = format!("-{ch}");
                    let after = &rest[byte_pos + ch.len_utf8()..];
                    if value_flags.contains(&flag) {
                        present_flags.insert(flag.clone());
                        if !after.is_empty() {
                            let val = after.strip_prefix('=').unwrap_or(after);
                            if val.is_empty() || val == "<unknown>" || val == UNKNOWN_SPREAD_ARG {
                                unknown_flags.insert(flag);
                            } else {
                                flag_values.entry(flag).or_default().push(val.to_string());
                            }
                            consumed_rest = true;
                            break;
                        }
                        if let Some(next) = tail.get(i + 1) {
                            if next == "<unknown>" || next == UNKNOWN_SPREAD_ARG {
                                unknown_flags.insert(flag);
                                consumed_next = true;
                            } else if !next.starts_with('-') || next == "-" {
                                flag_values.entry(flag).or_default().push(next.clone());
                                consumed_next = true;
                            } else {
                                unknown_flags.insert(flag);
                            }
                        } else {
                            unknown_flags.insert(flag);
                        }
                        if saw_unknown && consumed_next {
                            positional_tainted_from.get_or_insert(positionals.len());
                            saw_tainted_non_flag = true;
                        }
                        consumed_rest = true;
                        break;
                    } else if bool_flags.contains(&flag) {
                        present_flags.insert(flag);
                    } else if let Some(val) = after.strip_prefix('=') {
                        present_flags.insert(flag.clone());
                        if val.is_empty() || val == "<unknown>" || val == UNKNOWN_SPREAD_ARG {
                            unknown_flags.insert(flag);
                        } else {
                            flag_values.entry(flag).or_default().push(val.to_string());
                        }
                        consumed_rest = true;
                        break;
                    } else if ch == '/' || ch == '\\' {
                        // A path separator inside an unknown short-option token means the
                        // remainder is an attached value path, not further clustered flags.
                        saw_unknown = true;
                        consumed_rest = true;
                        break;
                    } else {
                        saw_unknown = true;
                        present_flags.insert(flag);
                    }
                }
                if consumed_next {
                    i += 2;
                } else if !consumed_rest && saw_unknown {
                    if let Some(next) = tail.get(i + 1)
                        && next != "<unknown>"
                        && next != UNKNOWN_SPREAD_ARG
                        && (!next.starts_with('-') || next == "-")
                    {
                        positional_tainted_from.get_or_insert(positionals.len());
                        saw_tainted_non_flag = true;
                        i += 2;
                    } else {
                        if tail
                            .get(i + 1)
                            .is_some_and(|next| next == "<unknown>" || next == UNKNOWN_SPREAD_ARG)
                        {
                            positional_tainted_from.get_or_insert(positionals.len());
                            saw_tainted_non_flag = true;
                        }
                        i += 1;
                    }
                } else {
                    i += 1;
                }
            }
        } else {
            if positional_tainted_from.is_none() {
                positionals.push(Some(tok.as_str()));
            } else {
                saw_tainted_non_flag = true;
            }
            i += 1;
        }
    }

    // Group flag aliases: e.g. `["flag:-o", "--output"]` treats `--output` as a flag alias too.
    let mut bound = Vec::new();
    let mut matched = false;
    let mut has_unknown = false;
    let mut in_flag_group = false;
    for sel in selectors {
        if let Some(idx_str) = sel.strip_prefix("arg:") {
            in_flag_group = false;
            if let Some(start_str) = idx_str.strip_suffix("..") {
                if let Ok(start_idx) = start_str.parse::<usize>() {
                    for slot in positionals.iter().skip(start_idx) {
                        matched = true;
                        if let Some(val) = slot {
                            push_unique(&mut bound, val);
                        } else {
                            has_unknown = true;
                        }
                    }
                    if positional_tainted_from.is_some() && saw_tainted_non_flag {
                        matched = true;
                        has_unknown = true;
                    }
                }
            } else if let Ok(idx) = idx_str.parse::<usize>() {
                if positional_tainted_from.is_some_and(|t| idx >= t) {
                    if saw_tainted_non_flag {
                        matched = true;
                        has_unknown = true;
                    }
                } else if let Some(slot) = positionals.get(idx) {
                    matched = true;
                    if let Some(val) = slot {
                        push_unique(&mut bound, val);
                    } else {
                        has_unknown = true;
                    }
                }
            }
        } else if let Some(flag_name) = sel.strip_prefix("flag:") {
            in_flag_group = true;
            if saw_unknown_before_dd {
                matched = true;
                has_unknown = true;
            }
            if present_flags.contains(flag_name) {
                matched = true;
            }
            if unknown_flags.contains(flag_name) {
                has_unknown = true;
            }
            if let Some(vals) = flag_values.get(flag_name) {
                for v in vals {
                    push_unique(&mut bound, v);
                }
            }
        } else if in_flag_group && sel.starts_with('-') {
            if saw_unknown_before_dd {
                matched = true;
                has_unknown = true;
            }
            if present_flags.contains(sel) {
                matched = true;
            }
            if unknown_flags.contains(sel) {
                has_unknown = true;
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
        has_unknown,
    }
}

fn push_unique(vec: &mut Vec<String>, item: &str) {
    if !item.is_empty() && !vec.iter().any(|s| s == item) {
        vec.push(item.to_string());
    }
}

const DEFAULT_CATALOG_KDL: &str = r#"
cmd "jj" {
    cmd "log" { nusage-effect "read" authority="workspace" }
    cmd "status" { nusage-effect "read" authority="workspace" }
    cmd "diff" { nusage-effect "read" authority="workspace" }
    cmd "show" { nusage-effect "read" authority="workspace" }
    cmd "file" {
        cmd "list" { nusage-effect "read" authority="workspace" }
        cmd "show" { nusage-effect "read" authority="workspace" }
        cmd "annotate" { nusage-effect "read" authority="workspace" }
    }
    cmd "config" {
        cmd "list" { nusage-effect "read" authority="workspace" }
        cmd "get" { nusage-effect "read" authority="workspace" }
        cmd "path" { nusage-effect "read" authority="workspace" }
    }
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
    cmd "log" { nusage-effect "read" authority="workspace" reads="flag:-O" writes="flag:--output" }
    cmd "diff" { nusage-effect "read" authority="workspace" reads="flag:-O" writes="flag:--output" }
    cmd "show" { nusage-effect "read" authority="workspace" reads="flag:-O" writes="flag:--output" }
    cmd "rev-parse" { nusage-effect "read" authority="workspace" }
    cmd "branch" { nusage-effect "read" authority="workspace" }
    cmd "rev-list" { nusage-effect "read" authority="workspace" writes="flag:--output" }
    cmd "ls-files" { nusage-effect "read" authority="workspace" }
    cmd "ls-tree" { nusage-effect "read" authority="workspace" }
    cmd "blame" { nusage-effect "read" authority="workspace" reads="flag:--ignore-revs-file,-S,--contents" writes="flag:--output" }
    cmd "shortlog" { nusage-effect "read" authority="workspace" writes="flag:--output" }
    cmd "describe" { nusage-effect "read" authority="workspace" }
    cmd "cat-file" { nusage-effect "read" authority="workspace" }
    cmd "merge-base" { nusage-effect "read" authority="workspace" }
    cmd "grep" { nusage-effect "read" authority="workspace" reads="flag:-f" }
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
    cmd "init" { nusage-effect "write" authority="workspace" reads="flag:--template" writes="arg:0,flag:--separate-git-dir" }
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
    cmd "generate" { nusage-effect "unknown" authority="external:nus-mount" reads="arg:0,flag:--overlay,--http,--protocol" writes="flag:-o,--out" }
    cmd "spec" { nusage-effect "unknown" authority="external:nus-mount" reads="arg:0,flag:--overlay" }
    cmd "model" { nusage-effect "unknown" authority="external:nus-mount" reads="arg:0,flag:--context,--overlay,--http,--protocol" }
    cmd "check" { nusage-effect "unknown" authority="external:nus-mount" reads="arg:0,arg:1,flag:--overlay,--spec,--http,--protocol" }
    cmd "overlay" { nusage-effect "unknown" authority="external:nus-mount" reads="arg:0,flag:--overlay" }
    cmd "merge-kdl" { nusage-effect "read" authority="workspace" reads="arg:0,arg:1,arg:2" writes="flag:-o,--out" }
    cmd "parse" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "explain" { nusage-effect "unknown" authority="external:nus-mount" reads="arg:0,flag:--draft,--context,--overlay,--http,--protocol" }
    cmd "prelude" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "inspect" { nusage-effect "read" authority="workspace" reads="arg:0" }
    cmd "plan" { nusage-effect "unknown" authority="external:nus-plan" reads="arg:0,flag:--draft,--context,--spec,--workspace" }
    cmd "validate" { nusage-effect "read" authority="workspace" reads="arg:0.." }
    cmd "schema-value" { nusage-effect "read" authority="workspace" reads="flag:--schema" }
    cmd "activate" { nusage-effect "pure" authority="workspace" }
    cmd "modules" { nusage-effect "observe" authority="env" }
    cmd "mise-context" { nusage-effect "observe" authority="env" }
    cmd "mise-output" { nusage-effect "delegate" authority="mise" }
    cmd "observe" { nusage-effect "delegate" authority="nus" reads="arg:0,flag:--draft,--context" }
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
        cmd "encode" { nusage-effect "read" authority="workspace" reads="flag:--descriptor" }
        cmd "decode" { nusage-effect "read" authority="workspace" reads="flag:--descriptor" }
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
    cmd "generate" {
        cmd "completion" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file,--out-dir" }
        cmd "c" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file,--out-dir" }
        cmd "completion-init" { nusage-effect "read" authority="workspace" }
        cmd "ci" { nusage-effect "read" authority="workspace" }
        cmd "markdown" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file,--out-dir" }
        cmd "md" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file,--out-dir" }
        cmd "manpage" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file" }
        cmd "man" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file" }
        cmd "fig" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file,--out-dir" }
        cmd "json" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" }
        cmd "json-schema" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file" }
        cmd "go" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--out,--out-file" }
        cmd "sdk" { nusage-effect "read" authority="workspace" reads="flag:-f,--file" writes="flag:-o,--output,--out,--out-file,--out-dir" }
    }
    cmd "exec" { nusage-effect "unknown" authority="external:usage" }
}

cmd "jsonschema" {
    cmd "validate" { nusage-effect "read" authority="workspace" reads="arg:0,arg:1" }
    cmd "metaschema" { nusage-effect "read" authority="workspace" reads="arg:0" }
}

cmd "likec4" {
    cmd "validate" { nusage-effect "read" authority="workspace" reads="arg:0" }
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
            "get",
            "select",
            "merge",
            "from json",
            "to json",
            "math sum",
            "path join",
            "path basename",
            "default",
            "let",
            "if",
            "match",
        ] {
            let eff = lookup_builtin_effect(cmd, None, "/repo");
            assert_eq!(eff.kind, EffectKind::Pure, "expected {cmd} to be pure");
        }

        // Clock-dependent builtins are classified as clock observations (never Pure).
        for cmd in [
            "into datetime",
            "seq date",
            "date now",
            "cal",
            "format date",
        ] {
            let eff = lookup_builtin_effect(cmd, None, "/repo");
            assert_eq!(
                eff.kind,
                EffectKind::Observe,
                "expected clock-dependent {cmd} to be Observe"
            );
            assert_eq!(eff.authority, "clock", "{cmd}");
        }

        // Higher-order callback builtins and unlisted builtins fall back to Unknown (never Pure).
        for cmd in [
            "each",
            "par-each",
            "filter",
            "where",
            "reduce",
            "generate",
            "all",
            "any",
            "skip while",
            "take while",
            "record apply",
            "update cells",
            "future-mystery-cmd",
            "not-in-allowlist",
            "polars mystery-op",
        ] {
            let eff = lookup_builtin_effect(cmd, None, "/repo");
            assert_eq!(
                eff.kind,
                EffectKind::Unknown,
                "expected {cmd} to be unknown"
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
            lookup_builtin_effect("plugin add", None, "/repo").kind,
            EffectKind::Mutate
        );
        assert_eq!(
            lookup_builtin_effect("tee", None, "/repo").kind,
            EffectKind::Unknown
        );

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
            (
                &["check", "a.nu"][..],
                EffectKind::Unknown,
                "external:nus-mount",
            ),
            (&["inspect", "a.nu"][..], EffectKind::Read, "workspace"),
            (
                &["model", "a.kdl"][..],
                EffectKind::Unknown,
                "external:nus-mount",
            ),
            (
                &["explain", "a.nu"][..],
                EffectKind::Unknown,
                "external:nus-mount",
            ),
            (
                &["plan", "a.nu"][..],
                EffectKind::Unknown,
                "external:nus-plan",
            ),
            (&["validate", "a.kdl"][..], EffectKind::Read, "workspace"),
            (&["parse", "a.nu"][..], EffectKind::Read, "workspace"),
            (
                &["spec", "a.nu"][..],
                EffectKind::Unknown,
                "external:nus-mount",
            ),
            (&["prelude", "a.nu"][..], EffectKind::Read, "workspace"),
            (
                &["generate", "a.kdl"][..],
                EffectKind::Unknown,
                "external:nus-mount",
            ),
            (
                &["generate", "a.kdl", "-o", "out.nu"][..],
                EffectKind::Unknown,
                "external:nus-mount",
            ),
            (
                &["generate", "a.kdl", "--out=out.nu"][..],
                EffectKind::Unknown,
                "external:nus-mount",
            ),
            (
                &["merge-kdl", "a.kdl", "b.kdl", "c.kdl"][..],
                EffectKind::Read,
                "workspace",
            ),
            (
                &["merge-kdl", "a.kdl", "b.kdl", "c.kdl", "-o", "out.kdl"][..],
                EffectKind::Write,
                "workspace",
            ),
            (
                &["merge-kdl", "a.kdl", "b.kdl", "c.kdl", "--out=out.kdl"][..],
                EffectKind::Write,
                "workspace",
            ),
        ] {
            let res = cat.resolve("nus", &s(args));
            assert_eq!(res.kind, expected_kind, "nus {args:?}");
            assert_eq!(res.authority, expected_auth, "nus {args:?}");
        }

        // `nus generate` executes mounts (Unknown) AND binds all external inputs & outputs.
        let nus_gen_ext = cat.resolve_in(
            "nus",
            &s(&["generate", "input.kdl", "-o", "/tmp/out.nu"]),
            "/repo",
        );
        assert_eq!(nus_gen_ext.kind, EffectKind::Unknown);
        assert_eq!(nus_gen_ext.writes, s(&["/tmp/out.nu"]));

        let nus_gen_attached =
            cat.resolve_in("nus", &s(&["generate", "input.kdl", "-o/tmp/x=y"]), "/repo");
        assert_eq!(nus_gen_attached.kind, EffectKind::Unknown);
        assert_eq!(nus_gen_attached.writes, s(&["/tmp/x=y"]));

        let nus_gen_overlay = cat.resolve_in(
            "nus",
            &s(&["generate", "local.kdl", "--overlay", "/tmp/secret.kdl"]),
            "/repo",
        );
        assert_eq!(nus_gen_overlay.kind, EffectKind::Unknown);
        assert_eq!(nus_gen_overlay.reads, s(&["local.kdl", "/tmp/secret.kdl"]));

        // `nus merge-kdl` stays workspace-read/write unless an attached or external output escapes.
        let nus_merge_ext = cat.resolve_in(
            "nus",
            &s(&["merge-kdl", "a.kdl", "b.kdl", "c.kdl", "-o/tmp/x=y"]),
            "/repo",
        );
        assert_eq!(nus_merge_ext.kind, EffectKind::Mutate);
        assert_eq!(nus_merge_ext.authority, "external-fs");
        assert_eq!(nus_merge_ext.writes, s(&["/tmp/x=y"]));

        let nus_merge_in = cat.resolve_in(
            "nus",
            &s(&[
                "merge-kdl",
                "a.kdl",
                "b.kdl",
                "c.kdl",
                "-o",
                "/repo/out.kdl",
            ]),
            "/repo",
        );
        assert_eq!(nus_merge_in.kind, EffectKind::Write);
        assert_eq!(nus_merge_in.authority, "workspace");

        // `nus validate` checks all variadic document paths; `nus proto` binds `--descriptor`.
        let nus_val_ext = cat.resolve_in(
            "nus",
            &s(&["validate", "schema.json", "a.json", "/tmp/secret.json"]),
            "/repo",
        );
        assert_eq!(nus_val_ext.kind, EffectKind::Observe);
        assert_eq!(nus_val_ext.authority, "external-fs");
        assert!(nus_val_ext.reads.contains(&"/tmp/secret.json".to_string()));

        let nus_proto_ext = cat.resolve_in(
            "nus",
            &s(&[
                "proto",
                "encode",
                "--descriptor",
                "/tmp/desc.binpb",
                "--message",
                "foo",
            ]),
            "/repo",
        );
        assert_eq!(nus_proto_ext.kind, EffectKind::Observe);
        assert_eq!(nus_proto_ext.authority, "external-fs");

        // `jsonschema validate` and `likec4 validate` read files from disk (Read, never Pure).
        assert_eq!(
            cat.resolve_in("jsonschema", &s(&["validate", "s.json", "d.json"]), "/repo")
                .kind,
            EffectKind::Read
        );
        assert_eq!(
            cat.resolve_in(
                "jsonschema",
                &s(&["validate", "s.json", "/tmp/d.json"]),
                "/repo"
            )
            .kind,
            EffectKind::Observe
        );
        assert_eq!(
            cat.resolve_in("likec4", &s(&["validate", "model.c4"]), "/repo")
                .kind,
            EffectKind::Read
        );

        // `git` root has NO fallback `read` effect; unknown subcommand is Unknown.
        let git_unknown = cat.resolve("git", &s(&["some-custom-alias"]));
        assert!(!git_unknown.known);
        assert_eq!(git_unknown.kind, EffectKind::Unknown);

        for sub in ["status", "log", "diff", "show", "rev-parse", "branch"] {
            let res = cat.resolve("git", &s(&[sub]));
            assert_eq!(res.kind, EffectKind::Read, "git {sub}");
        }
        // `git branch` is Read only for provably read-only listing/inspection forms.
        for ro_args in [
            &["branch"][..],
            &["branch", "--list"][..],
            &["branch", "--list", "feat/*"][..],
            &["branch", "--show-current"][..],
            &["branch", "-a"][..],
            &["branch", "-rv"][..],
            &["branch", "--merged=main"][..],
        ] {
            let res = cat.resolve("git", &s(ro_args));
            assert_eq!(res.kind, EffectKind::Read, "git {ro_args:?}");
        }
        for mut_args in [
            &["branch", "new-name"][..],
            &["branch", "-D", "old-name"][..],
            &["branch", "-d", "old-name"][..],
            &["branch", "-m", "old", "new"][..],
            &["branch", "-c", "a", "b"][..],
            &["branch", "-f", "foo"][..],
            &["branch", "-u", "origin/main"][..],
            &["branch", "--unset-upstream"][..],
            &["branch", "--edit-description"][..],
        ] {
            let res = cat.resolve("git", &s(mut_args));
            assert_eq!(res.kind, EffectKind::Write, "git {mut_args:?}");
        }
        // Unconsumed dynamic argument before `--` on `git branch` can supply escalating flags
        // (such as `--edit-description`), so it conservatively escalates to Unknown.
        assert_eq!(
            cat.resolve("git", &s(&["branch", "<unknown>"])).kind,
            EffectKind::Unknown
        );
        // `git diff`, `git log`, `git show`, `git rev-list`, `git shortlog`, and `git blame`
        // all accept `--output=<file>` in native Git and escalate outside the workspace.
        for args in [
            &["diff", "--output=/tmp/patch.diff"][..],
            &["log", "-1", "--output=/tmp/log"][..],
            &["show", "--output=/tmp/patch"][..],
            &["rev-list", "HEAD", "--output=/tmp/revs"][..],
            &["shortlog", "-sn", "--output=/tmp/short"][..],
            &["blame", "--output=/tmp/blame", "Cargo.toml"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Mutate, "git {args:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}");
            assert!(
                !res.writes.is_empty(),
                "expected write target for git {args:?}"
            );
        }

        // Non-ASCII short options never panic on UTF-8 char boundaries.
        let non_ascii = cat.resolve_in("git", &s(&["diff", "-é"]), "/repo");
        assert_eq!(non_ascii.kind, EffectKind::Read);
        let non_ascii_val = cat.resolve_in("git", &s(&["diff", "-é/tmp/x"]), "/repo");
        assert_eq!(non_ascii_val.kind, EffectKind::Read);

        // Unresolved spreads before `--` escalate conservatively on commands with write options.
        let spread_before = cat.resolve_in("git", &s(&["diff", UNKNOWN_SPREAD_ARG]), "/repo");
        assert_eq!(spread_before.kind, EffectKind::Unknown);
        assert_eq!(spread_before.authority, "external-fs");
        // Spread after `--` cannot inject write flags (so it does not escalate to `Unknown`/`Mutate`),
        // but can pass external filesystem paths to Git's implicit `--no-index` diff.
        let spread_after = cat.resolve_in("git", &s(&["diff", "--", UNKNOWN_SPREAD_ARG]), "/repo");
        assert_eq!(spread_after.kind, EffectKind::Observe);
        assert_eq!(spread_after.authority, "external-fs");

        // Subcommands that can mutate or write outside the workspace never understate as Read.
        for sub in ["tag", "stash"] {
            assert_eq!(cat.resolve("git", &s(&[sub])).kind, EffectKind::Write);
        }
        for sub in ["remote", "config", "notes", "worktree", "submodule"] {
            assert_eq!(cat.resolve("git", &s(&[sub])).kind, EffectKind::Unknown);
        }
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

        // `jj` root no longer falls back to Read; mutating/unknown subcommands stay Unknown.
        assert_eq!(cat.resolve("jj", &s(&["undo"])).kind, EffectKind::Unknown);
        assert_eq!(
            cat.resolve("jj", &s(&["config", "set", "--user", "a", "b"]))
                .kind,
            EffectKind::Unknown
        );
        assert_eq!(
            cat.resolve("jj", &s(&["file", "chmod", "x", "run.nu"]))
                .kind,
            EffectKind::Unknown
        );
        assert_eq!(cat.resolve("jj", &s(&["status"])).kind, EffectKind::Read);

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

        // `mergiraf merge` is Read without `-o`/`--output`, Write inside workspace, and Mutate outside.
        let mg_stdout = cat.resolve_in("mergiraf", &s(&["merge", "a", "b", "c"]), "/repo");
        assert_eq!(mg_stdout.kind, EffectKind::Read);
        assert_eq!(mg_stdout.reads, s(&["a", "b", "c"]));
        assert!(mg_stdout.writes.is_empty());

        let mg_out = cat.resolve_in(
            "mergiraf",
            &s(&["merge", "a", "b", "c", "-o", "out.toml"]),
            "/repo",
        );
        assert_eq!(mg_out.kind, EffectKind::Write);
        assert_eq!(mg_out.authority, "workspace");
        assert_eq!(mg_out.writes, s(&["out.toml"]));

        let mg_ext = cat.resolve_in(
            "mergiraf",
            &s(&["merge", "a", "b", "c", "-o", "/tmp/out.toml"]),
            "/repo",
        );
        assert_eq!(mg_ext.kind, EffectKind::Mutate);
        assert_eq!(mg_ext.authority, "external-fs");
        assert_eq!(mg_ext.writes, s(&["/tmp/out.toml"]));
    }

    #[test]
    fn is_external_fs_path_and_cp_mv_source_tracking() {
        // Traversal (including Nu multidot `...`/`....`), home, system dirs, Windows/UNC, and prefix collisions are all external.
        for bad in [
            "",
            "~",
            "~/secret",
            "..",
            "...",
            "....",
            "../secret",
            ".../probe",
            "foo/.../bar",
            "foo\\...\\bar",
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
        for ok in [
            "src/main.rs",
            "./local.txt",
            "file..txt",
            ".gitignore",
            "/home/u/app/src/main.rs",
        ] {
            assert!(
                !is_external_fs_path(ok, "/home/u/app"),
                "expected {ok:?} to be inside /home/u/app"
            );
        }
        assert!(!is_external_fs_path("C:\\app\\sub\\f.txt", "C:\\app"));

        // Named path flags such as `save --stderr /tmp/errors` and `touch --reference /etc/passwd` escalate out of workspace.
        let save_stderr_ext = lookup_builtin_effect_io(
            "save",
            &[Some("local")],
            &[],
            &[Some("/tmp/errors")],
            "/home/u/app",
        );
        assert_eq!(save_stderr_ext.kind, EffectKind::Mutate);
        assert_eq!(save_stderr_ext.authority, "external-fs");
        assert_eq!(save_stderr_ext.writes, s(&["local", "/tmp/errors"]));

        let touch_ref_ext = lookup_builtin_effect_io(
            "touch",
            &[Some("local")],
            &[Some("/etc/passwd")],
            &[],
            "/home/u/app",
        );
        assert_eq!(touch_ref_ext.kind, EffectKind::Mutate);
        assert_eq!(touch_ref_ext.authority, "external-fs");
        assert_eq!(touch_ref_ext.reads, s(&["/etc/passwd"]));
        assert_eq!(touch_ref_ext.writes, s(&["local"]));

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
    fn bind_io_specs_handles_unrecognized_options_double_dash_and_spec_arities() {
        let cat = EffectCatalog::with_defaults();

        // Unrecognized options (`--language rust`) must NOT mis-attribute their value as `arg:0`,
        // while known flag selectors (`-o out.kdl`) still bind accurately.
        let with_unknown_opt = cat.resolve_in(
            "mergiraf",
            &s(&[
                "merge",
                "--language",
                "rust",
                "a.kdl",
                "b.kdl",
                "c.kdl",
                "-o",
                "out.kdl",
            ]),
            "/repo",
        );
        assert!(
            !with_unknown_opt.reads.contains(&"rust".to_string()),
            "must not mis-attribute unrecognized option value as positional: {with_unknown_opt:?}"
        );
        assert_eq!(with_unknown_opt.writes, s(&["out.kdl"]));

        // Unrecognized option before a positional write selector escalates conservatively instead
        // of falsely trusting the option's value as an in-workspace target.
        let solve_ambig = cat.resolve_in(
            "mergiraf",
            &s(&["solve", "--config", "local.toml", "/tmp/outside.rs"]),
            "/repo",
        );
        assert_eq!(solve_ambig.kind, EffectKind::Mutate);
        assert_eq!(solve_ambig.authority, "external-fs");
        assert!(solve_ambig.writes.is_empty());

        // Flags followed by `--` are unambiguous: dash-prefixed filenames bind as positionals.
        let after_dd = cat.resolve_in(
            "mergiraf",
            &s(&[
                "merge",
                "--compact",
                "-v",
                "--",
                "-base.kdl",
                "-left.kdl",
                "-right.kdl",
            ]),
            "/repo",
        );
        assert_eq!(after_dd.kind, EffectKind::Read);
        assert_eq!(after_dd.reads, s(&["-base.kdl", "-left.kdl", "-right.kdl"]));
        assert!(after_dd.writes.is_empty());

        // Dynamic value for `-o` escalates out of workspace authority (cannot prove containment).
        let dynamic_out = cat.resolve_in(
            "mergiraf",
            &s(&["merge", "a.kdl", "b.kdl", "c.kdl", "-o", "<unknown>"]),
            "/repo",
        );
        assert_eq!(dynamic_out.kind, EffectKind::Mutate);
        assert_eq!(dynamic_out.authority, "external-fs");
        assert!(dynamic_out.writes.is_empty());

        // Loaded `.usage.kdl` flag arities let known boolean/value flags skip cleanly without tainting positionals.
        let dir =
            std::env::temp_dir().join(format!("nusage-catalog-arities-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let spec = dir.join("fmt.usage.kdl");
        fs::write(
            &spec,
            r#"
bin "fmt"
cmd "run" {
    flag "-v --verbose"
    flag "--lang <name>"
    flag "-o --out <file>"
    arg "<src>"
    nusage-effect "read" authority="workspace" reads="arg:0" writes="flag:-o,--out"
}
"#,
        )
        .unwrap();
        let mut custom = EffectCatalog::default();
        custom.load_spec_file(&spec).unwrap();
        let res = custom.resolve_in(
            "fmt",
            &s(&["run", "-v", "--lang", "rust", "input.rs", "-o", "out.rs"]),
            "/repo",
        );
        assert_eq!(res.kind, EffectKind::Write);
        assert_eq!(res.authority, "workspace");
        assert_eq!(res.reads, s(&["input.rs"]));
        assert_eq!(res.writes, s(&["out.rs"]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_spec_file_autoloads_protocol_sidecars_and_honors_native_effect() {
        let dir =
            std::env::temp_dir().join(format!("nusage-catalog-sidecars-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1. GraphQL sidecar (`.graphql.kdl`), including a `raw=#true` runner.
        let gql_spec = dir.join("gql.usage.kdl");
        fs::write(
            &gql_spec,
            r#"
bin "gql"
cmd "viewer"
cmd "create-issue"
cmd "raw" {
    arg "<query>"
}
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
cmd "raw" raw=#true {
    query_arg "query"
}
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
        let gql_raw = cat.resolve("gql", &s(&["raw", "mutation { deleteAll }"]));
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
    fn load_spec_file_rejects_scripts_and_never_executes_mounts() {
        let dir =
            std::env::temp_dir().join(format!("nusage-catalog-no-mounts-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let marker_script = dir.join("script_mount_marker");
        let script = dir.join("evil.nu");
        fs::write(
            &script,
            format!(
                "#!/usr/bin/env nus\n#USAGE mount run=\"touch {}\"\n",
                marker_script.display()
            ),
        )
        .unwrap();

        let mut cat = EffectCatalog::default();
        let err = cat.load_spec_file(&script).unwrap_err();
        assert!(
            err.message.contains("unsupported catalog spec file type"),
            "expected explicit rejection of non-KDL script, got: {err}"
        );
        assert!(
            !marker_script.exists(),
            "loading a script in catalog must NEVER execute #USAGE mount commands"
        );

        let marker_kdl = dir.join("kdl_mount_marker");
        let kdl_spec = dir.join("mounted.usage.kdl");
        fs::write(
            &kdl_spec,
            format!(
                "bin \"mounted\"\nmount run=\"touch {}\"\ncmd \"status\" effect=\"read\"\n",
                marker_kdl.display()
            ),
        )
        .unwrap();
        cat.load_spec_file(&kdl_spec).unwrap();
        assert!(
            !marker_kdl.exists(),
            "loading a .usage.kdl spec must NEVER execute mount commands"
        );
        assert_eq!(
            cat.resolve("mounted", &s(&["status"])).kind,
            EffectKind::Read
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn user_spec_native_effect_overrides_builtin_defaults_and_raw_graphql_never_weakens() {
        let dir =
            std::env::temp_dir().join(format!("nusage-catalog-precedence-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Explicit user spec with native `effect="destructive"` must override builtin `git status`.
        let git_spec = dir.join("git.usage.kdl");
        fs::write(
            &git_spec,
            "bin \"git\"\ncmd \"status\" effect=\"destructive\"\n",
        )
        .unwrap();

        let mut cat = EffectCatalog::with_defaults();
        assert_eq!(cat.resolve("git", &s(&["status"])).kind, EffectKind::Read);
        cat.load_spec_file(&git_spec).unwrap();
        let overridden = cat.resolve("git", &s(&["status"]));
        assert_eq!(
            overridden.kind,
            EffectKind::Mutate,
            "user spec effect=\"destructive\" must override builtin read/workspace default"
        );

        // Even if a pre-existing `.usage.kdl` carries `effect="read"` on a `raw=#true` GraphQL
        // runner, the catalog must NEVER weaken it to Observe/Read.
        let gql_spec = dir.join("legacy-gql.usage.kdl");
        fs::write(
            &gql_spec,
            "bin \"legacy-gql\"\ncmd \"query\" effect=\"read\" {\n    arg \"<query>\"\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("legacy-gql.graphql.kdl"),
            "endpoint \"https://api.example.com/graphql\"\ncmd \"query\" raw=#true {\n    query_arg \"query\"\n}\n",
        )
        .unwrap();
        cat.load_spec_file(&gql_spec).unwrap();
        let raw_gql = cat.resolve("legacy-gql", &s(&["query", "mutation { deleteAll }"]));
        assert_eq!(raw_gql.kind, EffectKind::Unknown);
        assert_eq!(raw_gql.authority, "network");

        // Loading a second spec declaring the same binary and raw GraphQL command with
        // `effect="read"` (or explicit `nusage-effect "read"`) must NEVER weaken it, in EITHER
        // load order!
        let weak_native = dir.join("weak-native.usage.kdl");
        fs::write(
            &weak_native,
            "bin \"legacy-gql\"\ncmd \"query\" effect=\"read\"\n",
        )
        .unwrap();
        let weak_explicit = dir.join("weak-explicit.usage.kdl");
        fs::write(
            &weak_explicit,
            "bin \"legacy-gql\"\ncmd \"query\" {\n    nusage-effect \"read\" authority=\"workspace\"\n}\n",
        )
        .unwrap();

        for (label, order) in [
            ("gql_then_weak_native", [&gql_spec, &weak_native]),
            ("weak_native_then_gql", [&weak_native, &gql_spec]),
            ("gql_then_weak_explicit", [&gql_spec, &weak_explicit]),
            ("weak_explicit_then_gql", [&weak_explicit, &gql_spec]),
        ] {
            let mut c = EffectCatalog::with_defaults();
            for spec_path in order {
                c.load_spec_file(spec_path).unwrap();
            }
            let res = c.resolve("legacy-gql", &s(&["query", "mutation { deleteAll }"]));
            assert_eq!(res.kind, EffectKind::Unknown, "{label}: {res:?}");
            assert_eq!(res.authority, "network", "{label}: {res:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_clustered_short_options_no_index_and_usage_generate_soundness() {
        let cat = EffectCatalog::with_defaults();

        // Clustered short options: `-pO/tmp/order` and `-pO /tmp/order` bind `-O` as external read.
        for args in [
            &["diff", "-pO/tmp/order", "HEAD~", "HEAD"][..],
            &["diff", "-pO", "/tmp/order", "HEAD~", "HEAD"][..],
            &["diff", "-pO=/tmp/order", "HEAD~", "HEAD"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Observe, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            assert_eq!(res.reads, s(&["/tmp/order"]), "git {args:?}: {res:?}");
        }

        // `git diff --no-index` binds positional operands as filesystem reads checked against workspace.
        let no_index_ext = cat.resolve_in(
            "git",
            &s(&["diff", "--no-index", "/etc/hosts", "/dev/null"]),
            "/repo",
        );
        assert_eq!(no_index_ext.kind, EffectKind::Observe);
        assert_eq!(no_index_ext.authority, "external-fs");
        assert_eq!(no_index_ext.reads, s(&["/etc/hosts", "/dev/null"]));

        let no_index_local = cat.resolve_in(
            "git",
            &s(&["diff", "--no-index", "a.txt", "b.txt"]),
            "/repo",
        );
        assert_eq!(no_index_local.kind, EffectKind::Read);
        assert_eq!(no_index_local.authority, "workspace");
        assert_eq!(no_index_local.reads, s(&["a.txt", "b.txt"]));

        // `usage generate completion --usage-cmd ... --install` escalates to Unknown (never Read).
        let gen_install_cmd = cat.resolve_in(
            "usage",
            &s(&[
                "generate",
                "completion",
                "bash",
                "demo",
                "--usage-cmd",
                "demo --usage-spec",
                "--install",
            ]),
            "/repo",
        );
        assert_eq!(gen_install_cmd.kind, EffectKind::Unknown);
        assert_eq!(gen_install_cmd.authority, "external:usage");

        let gen_install_only = cat.resolve_in(
            "usage",
            &s(&[
                "generate",
                "completion",
                "bash",
                "demo",
                "-f",
                "demo.usage.kdl",
                "--install",
            ]),
            "/repo",
        );
        assert_eq!(gen_install_only.kind, EffectKind::Unknown);
        assert_eq!(gen_install_only.authority, "external-fs");

        // `usage generate markdown -f /tmp/spec.kdl` tracks `-f` as an external read.
        let gen_md_ext = cat.resolve_in(
            "usage",
            &s(&["generate", "markdown", "-f", "/tmp/spec.kdl"]),
            "/repo",
        );
        assert_eq!(gen_md_ext.kind, EffectKind::Observe);
        assert_eq!(gen_md_ext.authority, "external-fs");
        assert_eq!(gen_md_ext.reads, s(&["/tmp/spec.kdl"]));

        // In-workspace `usage generate markdown -f spec.kdl` stays Read; `--out-file` inside workspace is Write, outside is Mutate.
        let gen_md_local = cat.resolve_in(
            "usage",
            &s(&["generate", "markdown", "-f", "spec.kdl"]),
            "/repo",
        );
        assert_eq!(gen_md_local.kind, EffectKind::Read);
        assert_eq!(gen_md_local.authority, "workspace");
        assert_eq!(gen_md_local.reads, s(&["spec.kdl"]));

        let gen_md_write_ext = cat.resolve_in(
            "usage",
            &s(&[
                "generate",
                "markdown",
                "-f",
                "spec.kdl",
                "--out-file",
                "/tmp/out.md",
            ]),
            "/repo",
        );
        assert_eq!(gen_md_write_ext.kind, EffectKind::Mutate);
        assert_eq!(gen_md_write_ext.authority, "external-fs");
        assert_eq!(gen_md_write_ext.writes, s(&["/tmp/out.md"]));

        // Unknown `usage generate` subcommands do NOT silently inherit Read.
        assert_eq!(
            cat.resolve_in("usage", &s(&["generate", "unknown-sub"]), "/repo")
                .kind,
            EffectKind::Unknown
        );
    }

    #[test]
    fn global_flags_and_ambiguous_prefixes_preserve_raw_graphql_floor_in_both_orders() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-catalog-global-flags-gql-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let gql_spec = dir.join("gql.usage.kdl");
        fs::write(
            &gql_spec,
            r#"
bin "gql"
flag "-v --verbose" global=#true
flag "-e --endpoint <url>" global=#true
cmd "viewer"
cmd "query" {
    arg "<query>"
}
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
cmd "query" raw=#true {
    query_arg "query"
}
"#,
        )
        .unwrap();

        let weak_root = dir.join("gql-root.usage.kdl");
        fs::write(
            &weak_root,
            "bin \"gql\"\nnusage-effect \"read\" authority=\"workspace\"\n",
        )
        .unwrap();

        for (label, order) in [
            ("gql_then_root", [&gql_spec, &weak_root]),
            ("root_then_gql", [&weak_root, &gql_spec]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }

            // Declared global bool & value flags (long, short, `=`, clustered) resolve past flags to `gql query`.
            for args in [
                &["--verbose", "query", "mutation { deleteAll }"][..],
                &["-v", "query", "mutation { deleteAll }"][..],
                &[
                    "--endpoint",
                    "https://api.example.com/graphql",
                    "query",
                    "mutation { deleteAll }",
                ][..],
                &[
                    "--endpoint=https://api.example.com/graphql",
                    "query",
                    "mutation { deleteAll }",
                ][..],
                &[
                    "-ve",
                    "https://api.example.com/graphql",
                    "query",
                    "mutation { deleteAll }",
                ][..],
                &["--unknown-flag", "query", "mutation { deleteAll }"][..],
                &["<unknown>", "mutation { deleteAll }"][..],
                &["--verbose", "<unknown>", "mutation { deleteAll }"][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}: gql {args:?} -> {res:?}"
                );
                assert_eq!(res.authority, "network", "{label}: gql {args:?} -> {res:?}");
            }

            // Declared global flags still resolve non-raw GraphQL queries accurately.
            let viewer = cat.resolve("gql", &s(&["--verbose", "viewer"]));
            assert_eq!(viewer.kind, EffectKind::Observe, "{label}: {viewer:?}");
            assert_eq!(viewer.authority, "network", "{label}: {viewer:?}");

            // Root invocation with only a known global bool flag stays at root effect.
            let root_only = cat.resolve("gql", &s(&["--verbose"]));
            assert_eq!(root_only.kind, EffectKind::Read, "{label}: {root_only:?}");
            assert_eq!(root_only.authority, "workspace", "{label}: {root_only:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_diff_implicit_external_files_and_workspace_safe_refspecs() {
        let cat = EffectCatalog::with_defaults();

        // Implicit external file comparisons (with or without `--` or options) escalate as external reads.
        for (args, expected_reads) in [
            (
                &["diff", "/etc/hosts", "/dev/null"][..],
                &["/etc/hosts", "/dev/null"][..],
            ),
            (
                &["diff", "--", "/etc/hosts", "/dev/null"][..],
                &["/etc/hosts", "/dev/null"][..],
            ),
            (
                &["diff", "--stat", "/etc/hosts", "/dev/null"][..],
                &["/etc/hosts", "/dev/null"][..],
            ),
            (&["diff", "../secret", "local.txt"][..], &["../secret"][..]),
            (&["diff", "~/foo", "bar.txt"][..], &["~/foo"][..]),
            (&["diff", ".../probe", "local.txt"][..], &[".../probe"][..]),
            (
                &["diff", "a/../../secret", "local.txt"][..],
                &["a/../../secret"][..],
            ),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Observe, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            for expected in expected_reads {
                assert!(
                    res.reads.contains(&(*expected).to_string()),
                    "git {args:?}: expected `{expected}` in {:?}",
                    res.reads
                );
            }
        }

        // Pure git refspecs and in-workspace paths stay workspace reads with empty external reads.
        for args in [
            &["diff", "HEAD~", "HEAD"][..],
            &["diff", "main..HEAD"][..],
            &["diff", "origin/main...HEAD"][..],
            &["diff", "--stat", "HEAD~", "HEAD"][..],
            &["diff", "/repo/a.rs", "/repo/b.rs"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Read, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "git {args:?}: {res:?}");
            assert!(res.reads.is_empty(), "git {args:?}: {res:?}");
        }
    }

    #[test]
    fn option_capable_dynamic_args_escalate_usage_generate_and_write_flag_commands() {
        let cat = EffectCatalog::with_defaults();

        // Unconsumed `<unknown>` before `--` on `usage generate *` can supply `--view=...` or `--install`.
        let gen_json_dyn = cat.resolve_in(
            "usage",
            &s(&["generate", "json", "-f", "spec.kdl", "<unknown>"]),
            "/repo",
        );
        assert_eq!(gen_json_dyn.kind, EffectKind::Unknown);
        assert_eq!(gen_json_dyn.authority, "external:usage");

        let gen_comp_dyn = cat.resolve_in(
            "usage",
            &s(&[
                "generate",
                "completion",
                "bash",
                "demo",
                "-f",
                "spec.kdl",
                "<unknown>",
            ]),
            "/repo",
        );
        assert_eq!(gen_comp_dyn.kind, EffectKind::Unknown);
        assert_eq!(gen_comp_dyn.authority, "external:usage");

        // Dynamic value demonstrably consumed by `-f` stays external read (not option-capable).
        let gen_json_dyn_file = cat.resolve_in(
            "usage",
            &s(&["generate", "json", "-f", "<unknown>"]),
            "/repo",
        );
        assert_eq!(gen_json_dyn_file.kind, EffectKind::Observe);
        assert_eq!(gen_json_dyn_file.authority, "external-fs");

        // Unconsumed `<unknown>` before `--` on git/mergiraf commands with write/escalating flags escalates to Unknown.
        for (bin, args) in [
            ("git", &["diff", "<unknown>"][..]),
            ("git", &["log", "<unknown>"][..]),
            ("git", &["show", "<unknown>"][..]),
            ("git", &["branch", "<unknown>"][..]),
            ("mergiraf", &["merge", "<unknown>", "b.kdl", "c.kdl"][..]),
        ] {
            let res = cat.resolve_in(bin, &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "{bin} {args:?}: {res:?}");
        }

        // Dynamic values demonstrably consumed by recognized value flags stay Read/Write-scoped.
        let git_diff_order_dyn =
            cat.resolve_in("git", &s(&["diff", "-O", "<unknown>", "HEAD"]), "/repo");
        assert_eq!(git_diff_order_dyn.kind, EffectKind::Observe);
        assert_eq!(git_diff_order_dyn.authority, "external-fs");

        let git_diff_out_dyn = cat.resolve_in(
            "git",
            &s(&["diff", "--output", "<unknown>", "HEAD"]),
            "/repo",
        );
        assert_eq!(git_diff_out_dyn.kind, EffectKind::Mutate);
        assert_eq!(git_diff_out_dyn.authority, "external-fs");

        // Dynamic/computed operands and spreads after `--` in `git diff` escalate as external-fs reads,
        // while concrete in-workspace paths and git revisions stay workspace reads.
        for args in [
            &["diff", "--", "<unknown>", "Cargo.toml"][..],
            &["diff", "--", UNKNOWN_SPREAD_ARG, "Cargo.toml"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Observe, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
        }
        for args in [
            &["diff", "HEAD~", "HEAD"][..],
            &["diff", "main..HEAD"][..],
            &["diff", "--", "Cargo.toml"][..],
            &["diff", "HEAD~", "HEAD", "--", "Cargo.toml"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Read, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "git {args:?}: {res:?}");
            assert!(res.reads.is_empty(), "git {args:?}: {res:?}");
        }
    }

    #[test]
    fn parent_command_aliases_and_deep_subcommands_preserve_raw_graphql_floor_in_both_orders() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-catalog-alias-and-deep-gql-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let gql_spec = dir.join("gql.usage.kdl");
        fs::write(
            &gql_spec,
            r#"
bin "gql"
flag "-v --verbose" global=#true
cmd "admin" {
    alias "a"
    alias "adm" hide=#true
    flag "-f --format <fmt>" global=#true
    cmd "query" {
        alias "q"
        arg "<query>"
    }
}
cmd "one" {
    cmd "two" {
        cmd "three" {
            alias "t3"
            cmd "four" {
                cmd "query" {
                    arg "<query>"
                }
            }
        }
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql.graphql.kdl"),
            r#"
endpoint "https://api.example.com/graphql"
cmd "admin query" raw=#true {
    query_arg "query"
}
cmd "one two three four query" raw=#true {
    query_arg "query"
}
"#,
        )
        .unwrap();

        let weak_root = dir.join("gql-root.usage.kdl");
        fs::write(
            &weak_root,
            "bin \"gql\"\nnusage-effect \"read\" authority=\"workspace\"\n",
        )
        .unwrap();

        for (label, order) in [
            ("gql_then_root", [&gql_spec, &weak_root]),
            ("root_then_gql", [&weak_root, &gql_spec]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }

            // Parent alias, hidden parent alias, chained child alias, and interleaved flags all
            // canonicalize through `admin` and inherit `raw=#true` (`Unknown`/`network`).
            for args in [
                &["a", "query", "mutation { deleteAll }"][..],
                &["adm", "query", "mutation { deleteAll }"][..],
                &["a", "q", "mutation { deleteAll }"][..],
                &[
                    "--verbose",
                    "a",
                    "--format",
                    "json",
                    "query",
                    "mutation { deleteAll }",
                ][..],
                &["admin", "query", "mutation { deleteAll }"][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}: gql {args:?} -> {res:?}"
                );
                assert_eq!(res.authority, "network", "{label}: gql {args:?} -> {res:?}");
                assert_eq!(
                    res.matched_key.as_deref(),
                    Some("gql admin query"),
                    "{label}: gql {args:?} -> {res:?}"
                );
            }

            // 5-level nested subcommand (6 words including bin) resolves without any depth cutoff.
            for args in [
                &[
                    "one",
                    "two",
                    "three",
                    "four",
                    "query",
                    "mutation { deleteAll }",
                ][..],
                &[
                    "one",
                    "two",
                    "t3",
                    "four",
                    "query",
                    "mutation { deleteAll }",
                ][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}: gql {args:?} -> {res:?}"
                );
                assert_eq!(res.authority, "network", "{label}: gql {args:?} -> {res:?}");
                assert_eq!(
                    res.matched_key.as_deref(),
                    Some("gql one two three four query"),
                    "{label}: gql {args:?} -> {res:?}"
                );
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn optional_global_flag_values_preserve_raw_graphql_floor_in_both_orders() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-catalog-opt-global-flag-gql-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let gql_req_eq = dir.join("gql-req-eq.usage.kdl");
        fs::write(
            &gql_req_eq,
            r#"
bin "gql"
flag "-c --color <mode>" global=#true default_missing="auto" require_equals=#true
cmd "viewer" {}
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql-req-eq.graphql.kdl"),
            r#"
endpoint "https://api.example.com/graphql"
cmd "viewer" operation="query" field="viewer" {
    document "query { viewer { id } }"
}
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
        )
        .unwrap();

        let gql_opt_val = dir.join("gql-opt-val.usage.kdl");
        fs::write(
            &gql_opt_val,
            r#"
bin "gql"
flag "-c --color <mode>" global=#true default_missing="auto"
cmd "viewer" {}
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql-opt-val.graphql.kdl"),
            r#"
endpoint "https://api.example.com/graphql"
cmd "viewer" operation="query" field="viewer" {
    document "query { viewer { id } }"
}
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
        )
        .unwrap();

        let weak_root = dir.join("gql-root.usage.kdl");
        fs::write(
            &weak_root,
            "bin \"gql\"\nnusage-effect \"read\" authority=\"workspace\"\n",
        )
        .unwrap();

        // 1. `require_equals=#true` + `default_missing="auto"`: detached `--color` / `-c` must
        //    never consume `a` as its value, so `a query` resolves to `gql admin query`.
        for (label, order) in [
            ("req_eq_then_root", [&gql_req_eq, &weak_root]),
            ("root_then_req_eq", [&weak_root, &gql_req_eq]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            for args in [
                &["--color", "a", "query", "mutation { deleteAll }"][..],
                &["--color=always", "a", "query", "mutation { deleteAll }"][..],
                &["-c", "a", "query", "mutation { deleteAll }"][..],
                &["-calways", "a", "query", "mutation { deleteAll }"][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}: {args:?} -> {res:?}"
                );
                assert_eq!(res.authority, "network", "{label}: {args:?} -> {res:?}");
                assert_eq!(
                    res.matched_key.as_deref(),
                    Some("gql admin query"),
                    "{label}: {args:?} -> {res:?}"
                );
            }
            let viewer = cat.resolve("gql", &s(&["--color", "viewer"]));
            assert_eq!(viewer.kind, EffectKind::Observe, "{label}: {viewer:?}");
            assert_eq!(viewer.authority, "network", "{label}: {viewer:?}");

            let root_only = cat.resolve("gql", &s(&["--color"]));
            assert_eq!(root_only.kind, EffectKind::Read, "{label}: {root_only:?}");
            assert_eq!(root_only.authority, "workspace", "{label}: {root_only:?}");
        }

        // 2. `default_missing="auto"` WITHOUT `require_equals`: detached `--color` / `-c` before
        //    further tokens is ambiguous and fails closed to the raw GraphQL floor, while attached
        //    `--color=always` / `-calways` resolves unambiguously.
        for (label, order) in [
            ("opt_val_then_root", [&gql_opt_val, &weak_root]),
            ("root_then_opt_val", [&weak_root, &gql_opt_val]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            for args in [
                &["--color", "a", "query", "mutation { deleteAll }"][..],
                &["-c", "a", "query", "mutation { deleteAll }"][..],
                &["--color=always", "a", "query", "mutation { deleteAll }"][..],
                &["-calways", "a", "query", "mutation { deleteAll }"][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}: {args:?} -> {res:?}"
                );
                assert_eq!(res.authority, "network", "{label}: {args:?} -> {res:?}");
            }
            let viewer_attached = cat.resolve("gql", &s(&["--color=always", "viewer"]));
            assert_eq!(
                viewer_attached.kind,
                EffectKind::Observe,
                "{label}: {viewer_attached:?}"
            );
            assert_eq!(
                viewer_attached.authority, "network",
                "{label}: {viewer_attached:?}"
            );

            let root_only = cat.resolve("gql", &s(&["--color"]));
            assert_eq!(root_only.kind, EffectKind::Read, "{label}: {root_only:?}");
            assert_eq!(root_only.authority, "workspace", "{label}: {root_only:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_init_enforces_workspace_containment_and_dynamic_escalation() {
        let cat = EffectCatalog::with_defaults();

        // External target directory escalates to external-fs mutation.
        for (args, expected_write) in [
            (&["init", "/tmp/new-repo"][..], "/tmp/new-repo"),
            (&["init", "../outside"][..], "../outside"),
            (
                &["init", "--separate-git-dir=/tmp/gitdata", "local"][..],
                "/tmp/gitdata",
            ),
            (
                &["init", "--separate-git-dir", "/tmp/gitdata", "local"][..],
                "/tmp/gitdata",
            ),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Mutate, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            assert!(
                res.writes.contains(&expected_write.to_string()),
                "git {args:?}: expected write `{expected_write}` in {:?}",
                res.writes
            );
        }

        // External `--template` read escalates workspace write to external-fs mutation.
        for args in [
            &["init", "--template=/tmp/tpl", "local"][..],
            &["init", "--template", "/tmp/tpl", "local"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Mutate, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            assert!(
                res.reads.contains(&"/tmp/tpl".to_string()),
                "git {args:?}: expected read `/tmp/tpl` in {:?}",
                res.reads
            );
            assert!(
                res.writes.contains(&"local".to_string()),
                "git {args:?}: expected write `local` in {:?}",
                res.writes
            );
        }

        // In-workspace paths stay workspace writes.
        for args in [
            &["init"][..],
            &["init", "local"][..],
            &["init", "/repo/sub"][..],
            &[
                "init",
                "--template=tpl",
                "--separate-git-dir=gitdata",
                "local",
            ][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Write, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "git {args:?}: {res:?}");
        }

        // Dynamic/unresolved paths escalate conservatively.
        let dyn_before_dd = cat.resolve_in("git", &s(&["init", "<unknown>"]), "/repo");
        assert_eq!(dyn_before_dd.kind, EffectKind::Unknown);
        assert_eq!(dyn_before_dd.authority, "external-fs");

        for args in [
            &["init", "--", "<unknown>"][..],
            &["init", "--separate-git-dir", "<unknown>", "local"][..],
            &["init", "--template", "<unknown>", "local"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Mutate, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
        }
    }

    #[test]
    fn git_abbreviated_and_unrecognized_options_preserve_containment_and_safe_init_flags() {
        let cat = EffectCatalog::with_defaults();

        // Attached and detached unambiguous abbreviations of `git init` path options MUST resolve
        // and escalate external paths identically to their full spellings.
        for (args, expected_read, expected_write) in [
            (
                &["init", "--separate-git-d=/tmp/gitdata", "local"][..],
                None,
                Some("/tmp/gitdata"),
            ),
            (
                &["init", "--separate-git-d", "/tmp/gitdata", "local"][..],
                None,
                Some("/tmp/gitdata"),
            ),
            (
                &["init", "--templ=/tmp/tpl", "local"][..],
                Some("/tmp/tpl"),
                None,
            ),
            (
                &["init", "--templ", "/tmp/tpl", "local"][..],
                Some("/tmp/tpl"),
                None,
            ),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Mutate, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            if let Some(r) = expected_read {
                assert!(
                    res.reads.contains(&r.to_string()),
                    "git {args:?}: expected read `{r}` in {:?}",
                    res.reads
                );
            }
            if let Some(w) = expected_write {
                assert!(
                    res.writes.contains(&w.to_string()),
                    "git {args:?}: expected write `{w}` in {:?}",
                    res.writes
                );
            }
            assert!(
                res.writes.contains(&"local".to_string()),
                "git {args:?}: expected write `local` in {:?}",
                res.writes
            );
        }

        // Unrecognized options, ambiguous prefixes (`--s=` matches `--shared` and
        // `--separate-git-dir`), invalid `=` on bool flags, and unknown short flags on `git init`
        // escalate conservatively to `Unknown`.
        for args in [
            &["init", "--unknown=/tmp/x", "local"][..],
            &["init", "--unknown", "local"][..],
            &["init", "--s=/tmp/gitdata", "local"][..],
            &["init", "--bare=/tmp/x", "local"][..],
            &["init", "--git-d=/tmp/g", "local"][..],
            &["init", "-x", "local"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
        }

        // Safe `git init` boolean/value flags (`-q`, `--quiet`, `--bare`, safe prefixes, `-b`,
        // `--initial-branch`, `--object-format`, `--ref-format`, `--shared`) preserve
        // `write/workspace` precision for in-workspace targets while still catching external dirs.
        for args in [
            &["init", "-q", "local"][..],
            &["init", "--quiet", "local"][..],
            &["init", "--qui", "local"][..],
            &["init", "--bare", "local"][..],
            &["init", "--bar", "local"][..],
            &["init", "-b", "main", "local"][..],
            &["init", "-bmain", "local"][..],
            &["init", "-qb", "main", "local"][..],
            &["init", "--initial-branch=main", "local"][..],
            &["init", "--init", "main", "local"][..],
            &["init", "--object-format=sha256", "local"][..],
            &["init", "--ref-format=reftable", "local"][..],
            &["init", "--shared", "local"][..],
            &["init", "--shared=group", "local"][..],
            &["init", "--no-template", "local"][..],
            &["init", "--templ=tpl", "--separate-git-d=gitdata", "local"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Write, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "git {args:?}: {res:?}");
            assert!(
                res.writes.contains(&"local".to_string()),
                "git {args:?}: expected `local` in {:?}",
                res.writes
            );
        }

        for args in [
            &["init", "-q", "/tmp/outside"][..],
            &["init", "--quiet", "/tmp/outside"][..],
            &["init", "--bare", "/tmp/outside"][..],
            &["init", "--shared", "/tmp/outside"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Mutate, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
        }

        // Abbreviated Git global options (`--git-d=/tmp/g`, `--work-t=/tmp/wt`, `-C /tmp`) and
        // subcommand path abbreviations (`git diff --outp=/tmp/x`, `git blame --ignore-revs-f=...`,
        // `git diff --no-ind`, `git diff --unknown=/tmp/x`) fail closed.
        for args in [
            &["--git-d=/tmp/g", "status"][..],
            &["--git-dir=/tmp/g", "status"][..],
            &["--work-t=/tmp/wt", "status"][..],
            &["-C", "/tmp/other", "status"][..],
            &["--git-d=/tmp/g", "init", "local"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
        }

        for (args, expected_kind) in [
            (&["diff", "--outp=/tmp/patch"][..], EffectKind::Mutate),
            (&["diff", "--outp", "/tmp/patch"][..], EffectKind::Mutate),
            (
                &["diff", "--no-ind", "/etc/hosts", "/dev/null"][..],
                EffectKind::Observe,
            ),
            (&["log", "--outp=/tmp/log"][..], EffectKind::Mutate),
            (
                &["blame", "--ignore-revs-f=/tmp/revs", "Cargo.toml"][..],
                EffectKind::Observe,
            ),
            (
                &["blame", "--cont", "/tmp/src", "Cargo.toml"][..],
                EffectKind::Observe,
            ),
            (&["diff", "--unknown=/tmp/x"][..], EffectKind::Unknown),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, expected_kind, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
        }

        // Even if a custom `git.usage.kdl` declares `--git-dir` globally with a weak root,
        // dangerous Git global options (exact or abbreviated) MUST still escalate to `Unknown`.
        let dir = std::env::temp_dir().join(format!("nusage-git-global-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let custom_git = dir.join("git.usage.kdl");
        fs::write(
            &custom_git,
            r#"
bin "git"
nusage-effect "read" authority="workspace"
flag "--git-dir <dir>" global=#true
flag "--no-pager" global=#true
cmd "status" effect="read"
"#,
        )
        .unwrap();
        let mut custom = EffectCatalog::with_defaults();
        custom.load_spec_file(&custom_git).unwrap();
        for args in [
            &["--git-dir=/tmp/g", "status"][..],
            &["--git-dir", "/tmp/g", "status"][..],
            &["--git-d=/tmp/g", "status"][..],
        ] {
            let res = custom.resolve_in("git", &s(args), "/repo");
            assert_eq!(
                res.kind,
                EffectKind::Unknown,
                "custom git {args:?}: {res:?}"
            );
        }
        let no_pager = custom.resolve_in("git", &s(&["--no-pager", "status"]), "/repo");
        assert_eq!(no_pager.kind, EffectKind::Read);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hyphen_value_and_multi_value_flags_preserve_raw_graphql_floor_in_both_orders() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-catalog-hyphen-multival-gql-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let gql_hyphen_opt = dir.join("gql-hyphen-opt.usage.kdl");
        fs::write(
            &gql_hyphen_opt,
            r#"
bin "gql"
flag "-c --color <mode>" global=#true default_missing="auto" allow_hyphen_values=#true
flag "-a --args <val>" global=#true allow_hyphen_values=#true
cmd "viewer" {}
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql-hyphen-opt.graphql.kdl"),
            r#"
endpoint "https://api.example.com/graphql"
cmd "viewer" operation="query" field="viewer" {
    document "query { viewer { id } }"
}
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
        )
        .unwrap();

        let gql_multi_prec = dir.join("gql-multi-prec.usage.kdl");
        fs::write(
            &gql_multi_prec,
            r#"
bin "gql"
subcommand_precedence_over_arg #true
flag "-p --pair <x> <y>" global=#true
flag "-t --tags <tag>..." global=#true
cmd "viewer" {}
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql-multi-prec.graphql.kdl"),
            r#"
endpoint "https://api.example.com/graphql"
cmd "viewer" operation="query" field="viewer" {
    document "query { viewer { id } }"
}
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
        )
        .unwrap();

        let gql_multi_noprec = dir.join("gql-multi-noprec.usage.kdl");
        fs::write(
            &gql_multi_noprec,
            r#"
bin "gql"
flag "-p --pair <x> <y>" global=#true
flag "-t --tags <tag>..." global=#true
cmd "viewer" {}
cmd "admin" {
    alias "a"
    cmd "query" {
        arg "<query>"
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql-multi-noprec.graphql.kdl"),
            r#"
endpoint "https://api.example.com/graphql"
cmd "viewer" operation="query" field="viewer" {
    document "query { viewer { id } }"
}
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
        )
        .unwrap();

        let weak_root = dir.join("gql-root.usage.kdl");
        fs::write(
            &weak_root,
            "bin \"gql\"\nnusage-effect \"read\" authority=\"workspace\"\n",
        )
        .unwrap();

        // 1. Optional and required flags with `allow_hyphen_values=#true` (long & short).
        for (label, order) in [
            ("hyphen_then_root", [&gql_hyphen_opt, &weak_root]),
            ("root_then_hyphen", [&weak_root, &gql_hyphen_opt]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            for args in [
                &["--color", "--", "a", "query", "mutation { deleteAll }"][..],
                &["-c", "--", "a", "query", "mutation { deleteAll }"][..],
                &["--color", "-x", "a", "query", "mutation { deleteAll }"][..],
                &["-c", "-x", "a", "query", "mutation { deleteAll }"][..],
                &["--args", "--", "a", "query", "mutation { deleteAll }"][..],
                &["-a", "--", "a", "query", "mutation { deleteAll }"][..],
                &["--args", "-x", "a", "query", "mutation { deleteAll }"][..],
                &["-a", "-x", "a", "query", "mutation { deleteAll }"][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}: gql {args:?} -> {res:?}"
                );
                assert_eq!(res.authority, "network", "{label}: gql {args:?} -> {res:?}");
            }
            // Required `allow_hyphen_values` consumes `--` / `-x` directly and resolves `viewer`.
            for args in [
                &["--args", "--", "viewer"][..],
                &["-a", "--", "viewer"][..],
                &["--args", "-x", "viewer"][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Observe,
                    "{label}: gql {args:?} -> {res:?}"
                );
                assert_eq!(res.authority, "network", "{label}: gql {args:?} -> {res:?}");
                assert_eq!(res.matched_key.as_deref(), Some("gql viewer"));
            }
            // Bare optional `--color` / `-c` with no following token stays at root.
            for args in [&["--color"][..], &["-c"][..]] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(res.kind, EffectKind::Read, "{label}: {args:?} -> {res:?}");
            }
        }

        // 2. Attached & detached multi-value (`--pair <x> <y>`) and variadic (`--tags <tag>...`)
        //    flags in BOTH spec load orders, WITH and WITHOUT `subcommand_precedence_over_arg`.
        for (spec_name, gql_spec, has_prec) in [
            ("with_subcmd_prec", &gql_multi_prec, true),
            ("without_subcmd_prec", &gql_multi_noprec, false),
        ] {
            for (order_name, order) in [
                ("gql_then_root", [gql_spec, &weak_root]),
                ("root_then_gql", [&weak_root, gql_spec]),
            ] {
                let mut cat = EffectCatalog::with_defaults();
                for p in order {
                    cat.load_spec_file(p).unwrap();
                }
                for args in [
                    &["--pair=one", "two", "a", "query", "mutation { deleteAll }"][..],
                    &[
                        "--pair",
                        "one",
                        "two",
                        "a",
                        "query",
                        "mutation { deleteAll }",
                    ][..],
                    &["-p=one", "two", "a", "query", "mutation { deleteAll }"][..],
                    &["-pone", "two", "a", "query", "mutation { deleteAll }"][..],
                    &["-p", "one", "two", "a", "query", "mutation { deleteAll }"][..],
                    &["--pair=one", "a", "query", "mutation { deleteAll }"][..],
                    &["--tags=one", "two", "a", "query", "mutation { deleteAll }"][..],
                    &[
                        "--tags",
                        "one",
                        "two",
                        "a",
                        "query",
                        "mutation { deleteAll }",
                    ][..],
                    &["-t=one", "two", "a", "query", "mutation { deleteAll }"][..],
                    &["-tone", "two", "a", "query", "mutation { deleteAll }"][..],
                    &["-t", "one", "two", "a", "query", "mutation { deleteAll }"][..],
                ] {
                    let res = cat.resolve("gql", &s(args));
                    assert_eq!(
                        res.kind,
                        EffectKind::Unknown,
                        "{spec_name}/{order_name}: gql {args:?} -> {res:?}"
                    );
                    assert_eq!(
                        res.authority, "network",
                        "{spec_name}/{order_name}: gql {args:?} -> {res:?}"
                    );
                }
                if has_prec {
                    let viewer = cat.resolve("gql", &s(&["--pair=one", "two", "viewer"]));
                    assert_eq!(
                        viewer.kind,
                        EffectKind::Observe,
                        "{spec_name}/{order_name}: {viewer:?}"
                    );
                    assert_eq!(viewer.matched_key.as_deref(), Some("gql viewer"));
                }
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
