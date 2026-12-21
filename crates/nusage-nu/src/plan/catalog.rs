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

/// Filesystem path argument passed to a Nushell builtin, preserving glob-expansion provenance (`Value::Glob { no_expand: false }` / unquoted `Expr::GlobPattern(_, false)`) so builtin workspace-containment checks never confuse expanding glob patterns with literal filenames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BuiltinPath<'a> {
    Literal(&'a str),
    Glob(&'a str),
    Dynamic,
}

impl<'a> BuiltinPath<'a> {
    pub(crate) fn as_str(self) -> Option<&'a str> {
        match self {
            Self::Literal(s) | Self::Glob(s) => Some(s),
            Self::Dynamic => None,
        }
    }

    pub(crate) fn is_external(self, cmd_name: &str, workspace_root: &str) -> bool {
        match self {
            Self::Dynamic => true,
            Self::Glob(pat) => is_external_glob_pattern(pat, workspace_root),
            Self::Literal(path) if cmd_name == "glob" => {
                is_external_glob_pattern(path, workspace_root)
            }
            Self::Literal(path) => is_external_fs_path(path, workspace_root),
        }
    }
}

/// Owned counterpart of [`BuiltinPath`] used by AST and partial-evaluation collectors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedBuiltinPath {
    Literal(String),
    Glob(String),
    Dynamic,
}

impl OwnedBuiltinPath {
    pub(crate) fn as_ref(&self) -> BuiltinPath<'_> {
        match self {
            Self::Literal(s) => BuiltinPath::Literal(s.as_str()),
            Self::Glob(s) => BuiltinPath::Glob(s.as_str()),
            Self::Dynamic => BuiltinPath::Dynamic,
        }
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        self.as_ref().as_str()
    }
}

/// Static effect table for Nushell built-in commands with positional paths plus any named read/write path flag arguments (such as `save --stderr <path>` or `touch --reference <path>`).
pub fn lookup_builtin_effect_io(
    cmd_name: &str,
    paths: &[Option<&str>],
    extra_reads: &[Option<&str>],
    extra_writes: &[Option<&str>],
    workspace_root: &str,
) -> BuiltinEffect {
    fn to_typed<'a>(items: &[Option<&'a str>]) -> Vec<BuiltinPath<'a>> {
        items
            .iter()
            .map(|p| p.map_or(BuiltinPath::Dynamic, BuiltinPath::Literal))
            .collect()
    }
    let pos = to_typed(paths);
    let reads = to_typed(extra_reads);
    let writes = to_typed(extra_writes);
    lookup_builtin_effect_typed(cmd_name, &pos, &reads, &writes, workspace_root)
}

/// Static effect table for Nushell built-in commands preserving glob-expansion metadata (`BuiltinPath::Glob`) alongside literal and dynamic paths.
pub(crate) fn lookup_builtin_effect_typed(
    cmd_name: &str,
    paths: &[BuiltinPath<'_>],
    extra_reads: &[BuiltinPath<'_>],
    extra_writes: &[BuiltinPath<'_>],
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
                .any(|p| p.is_external(cmd_name, workspace_root))
        };
        let extra_ext = extra_reads
            .iter()
            .chain(extra_writes.iter())
            .any(|p| p.is_external(cmd_name, workspace_root));
        let ext = pos_ext || extra_ext;
        let has_writes = !extra_writes.is_empty();
        let mut reads = Vec::new();
        for p in paths
            .iter()
            .chain(extra_reads.iter())
            .filter_map(|p| p.as_str())
        {
            push_unique(&mut reads, p);
        }
        let mut writes = Vec::new();
        for p in extra_writes.iter().filter_map(|p| p.as_str()) {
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
                .any(|p| p.is_external(cmd_name, workspace_root));
        let mut reads = Vec::new();
        let mut writes = Vec::new();
        if matches!(cmd_name, "mv" | "cp") && paths.len() >= 2 {
            let (sources, dest) = paths.split_at(paths.len() - 1);
            for src in sources.iter().filter_map(|p| p.as_str()) {
                push_unique(&mut reads, src);
            }
            if let Some(dst) = dest[0].as_str() {
                push_unique(&mut writes, dst);
            }
        } else {
            for p in paths.iter().filter_map(|p| p.as_str()) {
                push_unique(&mut writes, p);
            }
        }
        for p in extra_reads.iter().filter_map(|p| p.as_str()) {
            push_unique(&mut reads, p);
        }
        for p in extra_writes.iter().filter_map(|p| p.as_str()) {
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

/// Sentinel prefix tagging an unquoted Nushell glob argument (`Expr::GlobPattern(_, false)` or `Expr::GlobInterpolation(_, false)` containing `*`, `?`, or `[`) that Nu expands at runtime into 0, 1, or multiple argv tokens.
/// Leading NUL cannot appear in any valid OS argv string.
pub(crate) const GLOB_ARG_PREFIX: &str = "\0glob:";

/// Sentinel prefix tagging an unquoted Nushell tilde-expanding argument (`Expr::GlobPattern(_, false)` starting with `~` without glob wildcards) that Nu resolves against user home directories at runtime.
/// Leading NUL cannot appear in any valid OS argv string.
pub(crate) const TILDE_ARG_PREFIX: &str = "\0tilde:";

/// Return `true` when an unquoted Nushell glob pattern performs runtime wildcard expansion (`*`, `?`, or `[`) when passed to an external command.
pub(crate) fn has_nu_glob_wildcards(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

/// Return `true` when an unquoted Nushell glob/path triggers runtime tilde expansion (`~`, `~/...`, `~\...`, `~user`, `~user/...`) when passed to an external command.
pub(crate) fn is_nu_tilde_path(s: &str) -> bool {
    s.starts_with('~')
}

/// Return `true` when `s` contains a Nushell multidot parent-directory segment (`...`, `....`, etc.) that Nu expands into repeated `..` components on bare/unquoted external arguments.
pub(crate) fn has_nu_multidot_segment(s: &str) -> bool {
    s.split(['/', '\\'])
        .any(|seg| seg.len() >= 3 && seg.bytes().all(|b| b == b'.'))
}

/// Encode an expanding Nushell glob argument for [`EffectCatalog`] resolution.
pub(crate) fn encode_glob_arg(pattern: &str) -> String {
    format!("{GLOB_ARG_PREFIX}{pattern}")
}

/// Decode an encoded expanding Nushell glob argument back into its raw pattern.
pub(crate) fn decode_glob_arg(arg: &str) -> Option<&str> {
    arg.strip_prefix(GLOB_ARG_PREFIX)
}

/// Encode an expanding Nushell tilde argument for [`EffectCatalog`] resolution.
pub(crate) fn encode_tilde_arg(path: &str) -> String {
    format!("{TILDE_ARG_PREFIX}{path}")
}

/// Decode an encoded expanding Nushell tilde argument back into its raw path.
pub(crate) fn decode_tilde_arg(arg: &str) -> Option<&str> {
    arg.strip_prefix(TILDE_ARG_PREFIX)
}

/// Decode any NUL-tagged expanding Nushell external argument (`\0glob:` or `\0tilde:`) back to its raw surface text.
pub(crate) fn decode_encoded_arg(arg: &str) -> &str {
    decode_glob_arg(arg)
        .or_else(|| decode_tilde_arg(arg))
        .unwrap_or(arg)
}

/// Return `true` when a brace-containing path segment (`{..}`, `.{.}`, `{.}{.}`, `{..,a}`, `{~,a}`, `{C,D}:`, unbalanced `{/tmp,a}`, etc.) could expand to a parent-traversal, home-directory, drive, or rooted path while allowing safe workspace brace globs such as `*.{rs,toml}` or `{foo,bar}.rs`.
fn brace_segment_may_escape(seg: &str) -> bool {
    let mut depth = 0usize;
    let mut outside_only_dot_or_wild = true;
    let mut current_group = String::new();
    let mut groups: Vec<String> = Vec::new();
    for ch in seg.chars() {
        match ch {
            '{' => {
                if depth > 0 {
                    // Nested braces: conservatively treat as potentially escaping.
                    return true;
                }
                depth += 1;
                current_group.clear();
            }
            '}' => {
                if depth == 0 {
                    return true;
                }
                depth -= 1;
                groups.push(std::mem::take(&mut current_group));
            }
            _ if depth > 0 => {
                if matches!(ch, '~' | ':') {
                    return true;
                }
                current_group.push(ch);
            }
            _ => {
                if ch == ':' {
                    return true;
                }
                if !matches!(ch, '.' | '*' | '?' | '$') {
                    outside_only_dot_or_wild = false;
                }
            }
        }
    }
    if depth != 0 {
        // Unbalanced `{`/`}` inside a path segment means `/` or `\` appeared inside braces.
        return true;
    }
    if !outside_only_dot_or_wild {
        return false;
    }
    groups.iter().any(|group| {
        group
            .split(',')
            .any(|alt| alt.chars().all(|c| matches!(c, '.' | '*' | '?' | '$')))
    })
}

/// Return `true` when an expanding Nushell glob pattern (or `wax` pattern passed to the `glob` builtin) could match paths outside `workspace_root`.
///
/// Fails closed on absolute/tilde/`..`/multidot paths as well as tricky Wax / `nu-glob` metasyntax that can disguise `.`, `/`, `~`, or drive prefixes: inline flags or parentheses (`(?i)`, `(?-i)`, `(?m)`, `(`, `)`), backslash escapes (`\`), character classes (`[...]`), Wax repetitions (`<...>`), dot-anchored wildcards (`.*/`, `.?/`, `.$/`, `*./`, `?./`, `$./`), and escaping brace groups (`{..}`, `.{.}`, `{,a}/...`).
pub(crate) fn is_external_glob_pattern(pattern: &str, workspace_root: &str) -> bool {
    if is_external_fs_path(pattern, workspace_root) {
        return true;
    }
    if pattern.contains("(?")
        || pattern.contains('(')
        || pattern.contains(')')
        || pattern.contains('\\')
    {
        return true;
    }
    pattern.split(['/', '\\']).any(|seg| {
        seg.contains('[')
            || seg.contains(']')
            || seg.contains('<')
            || seg.contains('>')
            || ((seg.starts_with('.') || seg.ends_with('.'))
                && (seg.contains('*') || seg.contains('?') || seg.contains('$')))
            || ((seg.contains('{') || seg.contains('}')) && brace_segment_may_escape(seg))
    })
}

fn has_expanding_arg_before_dd(tail: &[String]) -> bool {
    for tok in tail {
        if tok == "--" {
            return false;
        }
        if tok == UNKNOWN_SPREAD_ARG || decode_glob_arg(tok).is_some() {
            return true;
        }
    }
    false
}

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
    external_subcommand_hit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DefaultSubcommandDecl {
    target: String,
    /// Direct child subcommand names and aliases declared on the parent in the spec that declared this `default_subcommand` (`None` when registered synthetically).
    /// A matching direct/alias token only skips this default route when that same spec declared the sibling.
    known_siblings: Option<BTreeSet<String>>,
    /// Flag names (`--long`, `-s`, `--no-...`) declared on the parent in the same spec.
    known_flags: Option<BTreeSet<String>>,
    default_subcommand_flags: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExternalSubcommandDecl {
    /// Direct child subcommand names and aliases declared on this command in the spec that enabled `external_subcommand #true`.
    known_siblings: BTreeSet<String>,
    /// Positional argument sigil prefixes declared on this command or its ancestors in that same spec.
    known_sigils: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SigilScopeDecl {
    /// Direct child subcommand names and aliases declared on this command in the spec that has these sigils active.
    known_siblings: BTreeSet<String>,
    /// Positional argument sigil prefixes declared on this command or its ancestors in that same spec.
    sigils: BTreeSet<String>,
}

/// Merged CLI effect, requirement, and declared-error catalog keyed by command word sequence (e.g. `["jj", "git", "fetch"]`).
#[derive(Debug, Clone, Default)]
pub struct EffectCatalog {
    entries: BTreeMap<CommandPath, EffectSpec>,
    entry_sources: BTreeMap<CommandPath, EntrySource>,
    flag_arities: BTreeMap<CommandPath, FlagArities>,
    /// Command paths whose loaded spec declares `subcommand_precedence_over_arg #true`, storing each spec's own direct subcommands/aliases so a competing spec's subcommand cannot suppress skipping to a deeper command.
    subcommand_precedence_over_arg: BTreeMap<CommandPath, Vec<BTreeSet<String>>>,
    /// Default subcommand declarations on a command path across all loaded specs.
    default_subcommands: BTreeMap<CommandPath, Vec<DefaultSubcommandDecl>>,
    /// Command paths whose loaded spec declares `default_subcommand_flags #true`.
    default_subcommand_flags: BTreeSet<CommandPath>,
    /// Command paths whose loaded spec declares `default_subcommand_on_empty #true`.
    default_subcommand_on_empty: BTreeSet<CommandPath>,
    /// Positional argument sigil prefixes declared on a command path (skipped during Usage subcommand routing without terminating subcommand lookup).
    sigil_prefixes: BTreeMap<CommandPath, BTreeSet<String>>,
    /// Per-spec active sigil scopes (including inherited ancestor sigils and that spec's own direct subcommands/aliases at each command path), so a competing spec's direct subcommand/alias never masks another spec's sigil-consuming route.
    sigil_scopes: BTreeMap<CommandPath, Vec<SigilScopeDecl>>,
    /// Command paths declaring `external_subcommand #true` (unmatched words forward externally), storing per-spec sibling and sigil ownership so a competing spec's subcommand or sigil never masks external dispatch.
    external_subcommands: BTreeMap<CommandPath, Vec<ExternalSubcommandDecl>>,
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
            let mut specs_to_index = vec![(bin_name.clone(), assembled.spec.clone(), Vec::new())];
            for view in assembled.spec.views.values() {
                if let Ok(viewed) = assembled.spec.for_view(&view.id)
                    && !viewed.bin.is_empty()
                {
                    let promoted_root: Vec<String> =
                        view.root.split_whitespace().map(str::to_string).collect();
                    specs_to_index.push((viewed.bin.clone(), viewed, promoted_root));
                }
            }

            // Propagate `raw=#true` GraphQL floors onto any promoted `view` binary too.
            if let Some(Protocol::Graphql(gql)) = &sidecar {
                for (view_bin, _, promoted_root) in specs_to_index.iter().skip(1) {
                    for (cmd_path, op) in &gql.commands {
                        if op.raw
                            && cmd_path.words().len() >= promoted_root.len()
                            && cmd_path.words()[..promoted_root.len()] == promoted_root[..]
                        {
                            let mut words = Vec::with_capacity(
                                1 + cmd_path.words().len() - promoted_root.len(),
                            );
                            words.push(view_bin.clone());
                            words.extend(cmd_path.words()[promoted_root.len()..].iter().cloned());
                            self.register_raw_graphql_cmd(CommandPath(words));
                        }
                    }
                }
            }

            for (spec_bin, spec, _) in &specs_to_index {
                let root_path = CommandPath(vec![spec_bin.clone()]);
                if let Some(default_name) = spec.default_subcommand.as_deref()
                    && !default_name.is_empty()
                {
                    let canonical = spec
                        .cmd
                        .find_subcommand(default_name)
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| default_name.to_string());
                    let mut root_siblings = BTreeSet::new();
                    for (sub_name, sub_cmd) in &spec.cmd.subcommands {
                        root_siblings.insert(sub_name.clone());
                        for alias in sub_cmd.aliases.iter().chain(&sub_cmd.hidden_aliases) {
                            root_siblings.insert(alias.clone());
                        }
                    }
                    let mut root_flags = BTreeSet::new();
                    for flag in &spec.cmd.flags {
                        for name in flag.long.iter().chain(&flag.hidden_aliases) {
                            root_flags.insert(format!("--{name}"));
                        }
                        for ch in flag.short.iter().chain(&flag.hidden_short_aliases) {
                            root_flags.insert(format!("-{ch}"));
                        }
                        if let Some(neg) = flag.negate.as_deref() {
                            root_flags.insert(neg.to_string());
                        }
                    }
                    let decl = DefaultSubcommandDecl {
                        target: canonical,
                        known_siblings: Some(root_siblings),
                        known_flags: Some(root_flags),
                        default_subcommand_flags: spec.default_subcommand_flags,
                    };
                    let entry = self
                        .default_subcommands
                        .entry(root_path.clone())
                        .or_default();
                    if !entry.contains(&decl) {
                        entry.push(decl);
                    }
                }
                if spec.default_subcommand_flags {
                    self.default_subcommand_flags.insert(root_path.clone());
                }
                if spec.default_subcommand_on_empty {
                    self.default_subcommand_on_empty.insert(root_path);
                }

                let mut stack = vec![(
                    vec![spec_bin.clone()],
                    &spec.cmd,
                    Vec::new(),
                    BTreeSet::new(),
                )];
                while let Some((words, cmd, inherited_globals, inherited_sigils)) = stack.pop() {
                    let mut arities = FlagArities::default();
                    let mut globals = inherited_globals;
                    let mut spec_sigils = inherited_sigils;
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
                    for arg in &cmd.args {
                        if let Some(sigil) = arg.sigil.as_deref()
                            && !sigil.is_empty()
                        {
                            spec_sigils.insert(sigil.to_string());
                            self.sigil_prefixes
                                .entry(cmd_path.clone())
                                .or_default()
                                .insert(sigil.to_string());
                        }
                    }
                    let siblings: BTreeSet<String> = if cmd.subcommand_precedence_over_arg
                        || cmd.external_subcommand
                        || !spec_sigils.is_empty()
                    {
                        let mut set = BTreeSet::new();
                        for (sub_name, sub_cmd) in &cmd.subcommands {
                            set.insert(sub_name.clone());
                            for alias in sub_cmd.aliases.iter().chain(&sub_cmd.hidden_aliases) {
                                set.insert(alias.clone());
                            }
                        }
                        set
                    } else {
                        BTreeSet::new()
                    };
                    if cmd.subcommand_precedence_over_arg {
                        let entry = self
                            .subcommand_precedence_over_arg
                            .entry(cmd_path.clone())
                            .or_default();
                        if !entry.contains(&siblings) {
                            entry.push(siblings.clone());
                        }
                    }
                    if !spec_sigils.is_empty() {
                        let decl = SigilScopeDecl {
                            known_siblings: siblings.clone(),
                            sigils: spec_sigils.clone(),
                        };
                        let entry = self.sigil_scopes.entry(cmd_path.clone()).or_default();
                        if !entry.contains(&decl) {
                            entry.push(decl);
                        }
                    }
                    if cmd.external_subcommand {
                        let decl = ExternalSubcommandDecl {
                            known_siblings: siblings,
                            known_sigils: spec_sigils.clone(),
                        };
                        let entry = self
                            .external_subcommands
                            .entry(cmd_path.clone())
                            .or_default();
                        if !entry.contains(&decl) {
                            entry.push(decl);
                        }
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
                        stack.push((child_words, sub_cmd, globals.clone(), spec_sigils.clone()));
                    }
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

    /// Register a `default_subcommand` edge on a command path (supports nested/chained defaults in specs and tests).
    pub fn insert_default_subcommand(&mut self, parent_words: &[&str], default_subcmd: &str) {
        if !parent_words.is_empty() && !default_subcmd.is_empty() {
            let decl = DefaultSubcommandDecl {
                target: default_subcmd.to_string(),
                known_siblings: None,
                known_flags: None,
                default_subcommand_flags: false,
            };
            let entry = self
                .default_subcommands
                .entry(CommandPath(
                    parent_words.iter().map(|s| (*s).to_string()).collect(),
                ))
                .or_default();
            if !entry.contains(&decl) {
                entry.push(decl);
            }
        }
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
        let resolved_paths = self.resolve_command_paths(bin, args);
        let mut combined: Vec<String> = Vec::new();
        let mut any_authoritative = false;
        for resolved_path in resolved_paths {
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
                any_authoritative = true;
                for tag in resolved {
                    push_unique(&mut combined, &tag);
                }
                continue;
            }
            for depth in (1..=path.words().len()).rev() {
                let prefix = CommandPath(path.words()[..depth].to_vec());
                if self.authoritative_errors.contains(&prefix) {
                    any_authoritative = true;
                    break;
                }
            }
        }
        any_authoritative.then_some(combined)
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
        let resolved_paths = self.resolve_command_paths(bin, args);
        let mut out: Vec<RequirementSpec> = Vec::new();
        for resolved_path in resolved_paths {
            let full = resolved_path
                .checkpoints
                .last()
                .map(|(k, _, _)| k.clone())
                .unwrap_or_else(|| vec![bin.to_string()]);
            for req in effective_requirements(&self.requirements, &CommandPath(full)) {
                if !out.contains(&req) {
                    out.push(req);
                }
            }
        }
        out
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
            || self.default_subcommands.keys().any(matches)
            || self.subcommand_precedence_over_arg.keys().any(matches)
            || self.external_subcommands.keys().any(matches)
    }

    fn matches_sigil_chain(&self, key: &[String], tok: &str) -> bool {
        for depth in 1..=key.len() {
            let prefix = CommandPath(key[..depth].to_vec());
            if let Some(sigils) = self.sigil_prefixes.get(&prefix)
                && sigils.iter().any(|s| tok.starts_with(s.as_str()))
            {
                return true;
            }
        }
        false
    }

    fn flag_known_on_command(&self, key: &[String], tok: &str) -> bool {
        let Some(arities) = self.flag_arities.get(&CommandPath(key.to_vec())) else {
            return false;
        };
        if tok.starts_with("--") {
            let flag_name = tok.split_once('=').map_or(tok, |(name, _)| name);
            arities.get(flag_name).is_some()
        } else if tok.starts_with('-') && tok != "-" {
            tok[1..]
                .chars()
                .next()
                .is_some_and(|ch| arities.get(&format!("-{ch}")).is_some())
        } else {
            false
        }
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
                    .contains_key(&CommandPath(key.to_vec()))
            {
                // Multi-value flags without `subcommand_precedence_over_arg #true` can stop
                // subcommand dispatch in Usage while advancing in clap/other CLIs; fail closed.
                return false;
            }
            while count < shape.min_values {
                let Some(next) = args.get(*i).map(String::as_str) else {
                    return false;
                };
                if next == UNKNOWN_SPREAD_ARG || decode_glob_arg(next).is_some() {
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

    fn push_canonical_default_target(
        &self,
        parent: &CommandPath,
        key: &[String],
        name: &str,
        targets: &mut BTreeSet<String>,
    ) {
        let mut direct = key.to_vec();
        direct.push(name.to_string());
        if self.has_subcommand_prefix(&direct) {
            targets.insert(name.to_string());
        }
        if let Some(aliased) = self.cmd_aliases.get(&(parent.clone(), name.to_string())) {
            for canon in aliased {
                targets.insert(canon.clone());
            }
        } else {
            targets.insert(name.to_string());
        }
    }

    /// Resolve declared `default_subcommand` targets for `key`, canonicalizing through any cross-spec subcommand aliases so a default declared by alias in one spec still hits the canonical child declared in another spec.
    fn default_targets_for(&self, key: &[String]) -> Vec<String> {
        let parent = CommandPath(key.to_vec());
        let Some(decls) = self.default_subcommands.get(&parent) else {
            return Vec::new();
        };
        let mut targets = BTreeSet::new();
        for decl in decls {
            self.push_canonical_default_target(&parent, key, &decl.target, &mut targets);
        }
        targets.into_iter().collect()
    }

    /// Resolve declared `default_subcommand` targets on `key` that remain reachable even when `matched_tok` matched a direct subcommand or alias (i.e. from a competing spec whose own subcommands did NOT declare `matched_tok`, or a synthetic default).
    fn competing_default_targets_for(&self, key: &[String], matched_tok: &str) -> Vec<String> {
        let parent = CommandPath(key.to_vec());
        let Some(decls) = self.default_subcommands.get(&parent) else {
            return Vec::new();
        };
        let mut targets = BTreeSet::new();
        for decl in decls {
            if decl
                .known_siblings
                .as_ref()
                .is_none_or(|siblings| !siblings.contains(matched_tok))
            {
                self.push_canonical_default_target(&parent, key, &decl.target, &mut targets);
            }
        }
        targets.into_iter().collect()
    }

    /// Resolve declared `default_subcommand` targets on `key` that can intercept `flag_tok` under `default_subcommand_flags #true` when a competing spec declared `flag_tok` on `key`.
    fn competing_default_flag_targets_for(&self, key: &[String], flag_tok: &str) -> Vec<String> {
        let parent = CommandPath(key.to_vec());
        let Some(decls) = self.default_subcommands.get(&parent) else {
            return Vec::new();
        };
        let flag_key = if flag_tok.starts_with("--") {
            flag_tok
                .split_once('=')
                .map_or(flag_tok, |(name, _)| name)
                .to_string()
        } else if flag_tok.starts_with('-') && flag_tok != "-" {
            match flag_tok[1..].chars().next() {
                Some(ch) => format!("-{ch}"),
                None => return Vec::new(),
            }
        } else {
            return Vec::new();
        };
        let mut targets = BTreeSet::new();
        for decl in decls {
            if !decl.default_subcommand_flags {
                continue;
            }
            if decl
                .known_flags
                .as_ref()
                .is_some_and(|flags| flags.contains(&flag_key))
            {
                continue;
            }
            let mut candidates = BTreeSet::new();
            self.push_canonical_default_target(&parent, key, &decl.target, &mut candidates);
            for cand in candidates {
                let mut cand_key = key.to_vec();
                cand_key.push(cand.clone());
                if self.flag_known_on_command(&cand_key, flag_tok) {
                    targets.insert(cand);
                }
            }
        }
        targets.into_iter().collect()
    }

    /// Return `true` when `key` has an `external_subcommand #true` spec that neither declared `matched_tok` as a direct child subcommand/alias nor matches `matched_tok` via its own active sigils.
    fn has_competing_external_subcommand(&self, key: &[String], matched_tok: &str) -> bool {
        self.external_subcommands
            .get(&CommandPath(key.to_vec()))
            .is_some_and(|specs| {
                specs.iter().any(|decl| {
                    !decl.known_siblings.contains(matched_tok)
                        && !decl
                            .known_sigils
                            .iter()
                            .any(|sigil| matched_tok.starts_with(sigil.as_str()))
                })
            })
    }

    /// Return `true` when a competing spec at `key` would skip `matched_tok` as a positional argument (either via an active sigil matching `matched_tok` or `subcommand_precedence_over_arg #true`) because that spec did NOT declare `matched_tok` as a direct child subcommand or alias.
    fn has_competing_arg_skip(&self, key: &[String], matched_tok: &str) -> bool {
        let path = CommandPath(key.to_vec());
        if self.sigil_scopes.get(&path).is_some_and(|decls| {
            decls.iter().any(|decl| {
                !decl.known_siblings.contains(matched_tok)
                    && decl
                        .sigils
                        .iter()
                        .any(|sigil| matched_tok.starts_with(sigil.as_str()))
            })
        }) {
            return true;
        }
        self.subcommand_precedence_over_arg
            .get(&path)
            .is_some_and(|specs| specs.iter().any(|siblings| !siblings.contains(matched_tok)))
    }

    /// Return `true` when `key` has an `external_subcommand #true` spec whose own command/ancestor sigil declarations do NOT match `tok` (so a competing spec's `arg sigil="..."` cannot suppress external dispatch).
    fn has_competing_external_subcommand_for_sigil(&self, key: &[String], tok: &str) -> bool {
        self.external_subcommands
            .get(&CommandPath(key.to_vec()))
            .is_some_and(|specs| {
                specs.iter().any(|decl| {
                    !decl
                        .known_sigils
                        .iter()
                        .any(|sigil| tok.starts_with(sigil.as_str()))
                })
            })
    }

    /// Walk command words across all Usage routing features — declared global/local flags (long, short, attached, multi-value, clustered), aliases, `subcommand_precedence_over_arg`, nested/chained `default_subcommand` (including `default_subcommand_flags` and empty-token routing), sigil-prefixed positionals, and `external_subcommand` — returning every reachable command-path candidate for conservative worst-case joining.
    fn resolve_command_paths(&self, bin: &str, args: &[String]) -> Vec<ResolvedCommandPath> {
        const MAX_BRANCHES: usize = 64;
        const MAX_DEFAULT_DEPTH: usize = 16;

        #[derive(Clone)]
        struct SearchState {
            key: Vec<String>,
            prefix_flags: Vec<String>,
            checkpoints: Vec<(Vec<String>, usize, usize)>,
            i: usize,
            visited_defaults: BTreeSet<(Vec<String>, String)>,
            /// Once `--` is reached, only terminal default-subcommand chaining is explored.
            terminal_only: bool,
        }

        let initial_key = vec![bin.to_string()];
        let mut worklist = vec![SearchState {
            checkpoints: vec![(initial_key.clone(), 0usize, 0usize)],
            key: initial_key,
            prefix_flags: Vec::new(),
            i: 0,
            visited_defaults: BTreeSet::new(),
            terminal_only: false,
        }];
        let mut results: Vec<ResolvedCommandPath> = Vec::new();
        let mut pushed_branches = 1usize;

        while let Some(mut st) = worklist.pop() {
            let mut ambiguous_before_dd = false;
            let mut external_subcommand_hit = false;
            let mut branched_out = false;

            while !st.terminal_only && st.i < args.len() {
                let raw_tok = args[st.i].as_str();
                let tok = decode_tilde_arg(raw_tok).unwrap_or(raw_tok);
                if tok == "--" {
                    if st.i + 1 < args.len()
                        && self
                            .external_subcommands
                            .contains_key(&CommandPath(st.key.clone()))
                    {
                        external_subcommand_hit = true;
                    }
                    st.terminal_only = true;
                    break;
                }
                if tok == "<unknown>"
                    || tok == UNKNOWN_SPREAD_ARG
                    || tok.starts_with('$')
                    || decode_glob_arg(tok).is_some()
                {
                    ambiguous_before_dd = true;
                    break;
                }
                if tok.starts_with("--") {
                    let arities = self.flag_arities.get(&CommandPath(st.key.clone()));
                    let (flag_name, attached_val) = match tok.split_once('=') {
                        Some((name, val)) => (name, Some(val)),
                        None => (tok, None),
                    };
                    match arities.and_then(|a| a.get(flag_name)) {
                        Some(FlagArity::Known(shape)) => {
                            for def_name in self.competing_default_flag_targets_for(&st.key, tok) {
                                if st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                                    && !st
                                        .visited_defaults
                                        .contains(&(st.key.clone(), def_name.clone()))
                                {
                                    if pushed_branches < MAX_BRANCHES {
                                        let mut def_st = st.clone();
                                        def_st
                                            .visited_defaults
                                            .insert((st.key.clone(), def_name.clone()));
                                        def_st.key.push(def_name);
                                        def_st.checkpoints.push((
                                            def_st.key.clone(),
                                            def_st.prefix_flags.len(),
                                            def_st.i,
                                        ));
                                        worklist.push(def_st);
                                        pushed_branches += 1;
                                    } else {
                                        ambiguous_before_dd = true;
                                    }
                                }
                            }
                            if ambiguous_before_dd {
                                break;
                            }
                            if self.consume_flag_values(
                                &st.key,
                                shape,
                                attached_val,
                                args,
                                &mut st.i,
                                &mut st.prefix_flags,
                            ) {
                                continue;
                            }
                            ambiguous_before_dd = true;
                            break;
                        }
                        Some(FlagArity::Ambiguous) => {
                            ambiguous_before_dd = true;
                            break;
                        }
                        None => {
                            // Under `default_subcommand_flags`, an option declared on the default
                            // subcommand (and not on the parent) routes into the default subcommand.
                            let parent_path = CommandPath(st.key.clone());
                            let defaults = self.default_targets_for(&st.key);
                            if self.default_subcommand_flags.contains(&parent_path)
                                && defaults.len() == 1
                                && let Some(def_name) = defaults.first()
                                && st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                                && !st
                                    .visited_defaults
                                    .contains(&(st.key.clone(), def_name.clone()))
                            {
                                let mut cand_key = st.key.clone();
                                cand_key.push(def_name.clone());
                                if self.flag_known_on_command(&cand_key, tok) {
                                    st.visited_defaults
                                        .insert((st.key.clone(), def_name.clone()));
                                    st.key = cand_key;
                                    st.checkpoints.push((
                                        st.key.clone(),
                                        st.prefix_flags.len(),
                                        st.i,
                                    ));
                                    continue;
                                }
                            }
                            ambiguous_before_dd = true;
                            break;
                        }
                    }
                }
                if tok.starts_with('-') && tok != "-" {
                    let arities = self.flag_arities.get(&CommandPath(st.key.clone()));
                    let Some(arities) = arities else {
                        let parent_path = CommandPath(st.key.clone());
                        let defaults = self.default_targets_for(&st.key);
                        if self.default_subcommand_flags.contains(&parent_path)
                            && defaults.len() == 1
                            && let Some(def_name) = defaults.first()
                            && st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                            && !st
                                .visited_defaults
                                .contains(&(st.key.clone(), def_name.clone()))
                        {
                            let mut cand_key = st.key.clone();
                            cand_key.push(def_name.clone());
                            if self.flag_known_on_command(&cand_key, tok) {
                                st.visited_defaults
                                    .insert((st.key.clone(), def_name.clone()));
                                st.key = cand_key;
                                st.checkpoints
                                    .push((st.key.clone(), st.prefix_flags.len(), st.i));
                                continue;
                            }
                        }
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
                                    valid = false;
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
                        for def_name in self.competing_default_flag_targets_for(&st.key, tok) {
                            if st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                                && !st
                                    .visited_defaults
                                    .contains(&(st.key.clone(), def_name.clone()))
                            {
                                if pushed_branches < MAX_BRANCHES {
                                    let mut def_st = st.clone();
                                    def_st
                                        .visited_defaults
                                        .insert((st.key.clone(), def_name.clone()));
                                    def_st.key.push(def_name);
                                    def_st.checkpoints.push((
                                        def_st.key.clone(),
                                        def_st.prefix_flags.len(),
                                        def_st.i,
                                    ));
                                    worklist.push(def_st);
                                    pushed_branches += 1;
                                } else {
                                    ambiguous_before_dd = true;
                                }
                            }
                        }
                        if ambiguous_before_dd {
                            break;
                        }
                        if let Some((shape, attached_val)) = terminal_shape {
                            if self.consume_flag_values(
                                &st.key,
                                shape,
                                attached_val,
                                args,
                                &mut st.i,
                                &mut st.prefix_flags,
                            ) {
                                continue;
                            }
                            ambiguous_before_dd = true;
                            break;
                        }
                        st.prefix_flags.push(args[st.i].clone());
                        st.i += 1;
                        continue;
                    }
                    let parent_path = CommandPath(st.key.clone());
                    let defaults = self.default_targets_for(&st.key);
                    if self.default_subcommand_flags.contains(&parent_path)
                        && defaults.len() == 1
                        && let Some(def_name) = defaults.first()
                        && st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                        && !st
                            .visited_defaults
                            .contains(&(st.key.clone(), def_name.clone()))
                    {
                        let mut cand_key = st.key.clone();
                        cand_key.push(def_name.clone());
                        if self.flag_known_on_command(&cand_key, tok) {
                            st.visited_defaults
                                .insert((st.key.clone(), def_name.clone()));
                            st.key = cand_key;
                            st.checkpoints
                                .push((st.key.clone(), st.prefix_flags.len(), st.i));
                            continue;
                        }
                    }
                    ambiguous_before_dd = true;
                    break;
                }

                let parent = CommandPath(st.key.clone());
                let mut direct_candidate = st.key.clone();
                direct_candidate.push(tok.to_string());
                let direct_matches = self.has_subcommand_prefix(&direct_candidate);

                let alias_targets: Vec<String> = self
                    .cmd_aliases
                    .get(&(parent.clone(), tok.to_string()))
                    .into_iter()
                    .flatten()
                    .filter(|canon| {
                        let mut cand = st.key.clone();
                        cand.push((*canon).clone());
                        self.has_subcommand_prefix(&cand)
                    })
                    .cloned()
                    .collect();

                match (direct_matches, alias_targets.as_slice()) {
                    (true, []) => {
                        // Explore competing `default_subcommand` routes from specs that did NOT
                        // declare `tok` as a direct sibling (so a weaker command in another spec
                        // can never mask a raw GraphQL or stricter default route).
                        for def_name in self.competing_default_targets_for(&st.key, tok) {
                            if st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                                && !st
                                    .visited_defaults
                                    .contains(&(st.key.clone(), def_name.clone()))
                            {
                                if pushed_branches < MAX_BRANCHES {
                                    let mut def_st = st.clone();
                                    def_st
                                        .visited_defaults
                                        .insert((st.key.clone(), def_name.clone()));
                                    def_st.key.push(def_name);
                                    def_st.checkpoints.push((
                                        def_st.key.clone(),
                                        def_st.prefix_flags.len(),
                                        def_st.i,
                                    ));
                                    worklist.push(def_st);
                                    pushed_branches += 1;
                                } else {
                                    ambiguous_before_dd = true;
                                }
                            }
                        }
                        if self.has_competing_arg_skip(&st.key, tok) {
                            if pushed_branches < MAX_BRANCHES {
                                let mut skip_st = st.clone();
                                skip_st.prefix_flags.push(args[skip_st.i].clone());
                                skip_st.i += 1;
                                worklist.push(skip_st);
                                pushed_branches += 1;
                            } else {
                                ambiguous_before_dd = true;
                            }
                        }
                        if self.has_competing_external_subcommand(&st.key, tok) {
                            results.push(ResolvedCommandPath {
                                checkpoints: st.checkpoints.clone(),
                                prefix_flags: st.prefix_flags.clone(),
                                ambiguous_before_dd: false,
                                external_subcommand_hit: true,
                            });
                        }
                        if ambiguous_before_dd {
                            break;
                        }
                        st.key = direct_candidate;
                        st.i += 1;
                        st.checkpoints
                            .push((st.key.clone(), st.prefix_flags.len(), st.i));
                        continue;
                    }
                    (false, [canon]) => {
                        for def_name in self.competing_default_targets_for(&st.key, tok) {
                            if st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                                && !st
                                    .visited_defaults
                                    .contains(&(st.key.clone(), def_name.clone()))
                            {
                                if pushed_branches < MAX_BRANCHES {
                                    let mut def_st = st.clone();
                                    def_st
                                        .visited_defaults
                                        .insert((st.key.clone(), def_name.clone()));
                                    def_st.key.push(def_name);
                                    def_st.checkpoints.push((
                                        def_st.key.clone(),
                                        def_st.prefix_flags.len(),
                                        def_st.i,
                                    ));
                                    worklist.push(def_st);
                                    pushed_branches += 1;
                                } else {
                                    ambiguous_before_dd = true;
                                }
                            }
                        }
                        if self.has_competing_arg_skip(&st.key, tok) {
                            if pushed_branches < MAX_BRANCHES {
                                let mut skip_st = st.clone();
                                skip_st.prefix_flags.push(args[skip_st.i].clone());
                                skip_st.i += 1;
                                worklist.push(skip_st);
                                pushed_branches += 1;
                            } else {
                                ambiguous_before_dd = true;
                            }
                        }
                        if self.has_competing_external_subcommand(&st.key, tok) {
                            results.push(ResolvedCommandPath {
                                checkpoints: st.checkpoints.clone(),
                                prefix_flags: st.prefix_flags.clone(),
                                ambiguous_before_dd: false,
                                external_subcommand_hit: true,
                            });
                        }
                        if ambiguous_before_dd {
                            break;
                        }
                        st.key.push(canon.clone());
                        st.i += 1;
                        st.checkpoints
                            .push((st.key.clone(), st.prefix_flags.len(), st.i));
                        continue;
                    }
                    (false, []) => {
                        let has_precedence =
                            self.subcommand_precedence_over_arg.contains_key(&parent);
                        let is_external = self.external_subcommands.contains_key(&parent);
                        let defaults: Vec<String> = self
                            .default_targets_for(&st.key)
                            .into_iter()
                            .filter(|def_name| {
                                st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                                    && !st
                                        .visited_defaults
                                        .contains(&(st.key.clone(), def_name.clone()))
                            })
                            .collect();

                        if !defaults.is_empty() {
                            if is_external
                                && (!self.matches_sigil_chain(&st.key, tok)
                                    || self
                                        .has_competing_external_subcommand_for_sigil(&st.key, tok))
                            {
                                results.push(ResolvedCommandPath {
                                    checkpoints: st.checkpoints.clone(),
                                    prefix_flags: st.prefix_flags.clone(),
                                    ambiguous_before_dd: false,
                                    external_subcommand_hit: true,
                                });
                            }
                            // If `subcommand_precedence_over_arg` or a sigil prefix is also enabled,
                            // explore skipping the unmatched positional at the current command too.
                            if (has_precedence || self.matches_sigil_chain(&st.key, tok))
                                && pushed_branches < MAX_BRANCHES
                            {
                                let mut skip_st = st.clone();
                                skip_st.prefix_flags.push(args[skip_st.i].clone());
                                skip_st.i += 1;
                                worklist.push(skip_st);
                                pushed_branches += 1;
                            }
                            // When multiple conflicting specs declare different defaults, preserve
                            // ambiguity as well as exploring every default branch.
                            if defaults.len() > 1 {
                                results.push(ResolvedCommandPath {
                                    checkpoints: st.checkpoints.clone(),
                                    prefix_flags: st.prefix_flags.clone(),
                                    ambiguous_before_dd: true,
                                    external_subcommand_hit: false,
                                });
                            }
                            let mut pushed_any = false;
                            for def_name in defaults {
                                if pushed_branches < MAX_BRANCHES {
                                    let mut def_st = st.clone();
                                    def_st
                                        .visited_defaults
                                        .insert((st.key.clone(), def_name.clone()));
                                    def_st.key.push(def_name);
                                    def_st.checkpoints.push((
                                        def_st.key.clone(),
                                        def_st.prefix_flags.len(),
                                        def_st.i,
                                    ));
                                    worklist.push(def_st);
                                    pushed_branches += 1;
                                    pushed_any = true;
                                } else {
                                    ambiguous_before_dd = true;
                                }
                            }
                            if pushed_any && !ambiguous_before_dd {
                                branched_out = true;
                            }
                            break;
                        }

                        // Sigil-classified positional arguments do not terminate Usage subcommand
                        // routing; continue scanning past them while preserving external dispatch
                        // whenever a competing `external_subcommand #true` spec did NOT declare
                        // that sigil.
                        if self.matches_sigil_chain(&st.key, tok) {
                            if self.has_competing_external_subcommand_for_sigil(&st.key, tok) {
                                results.push(ResolvedCommandPath {
                                    checkpoints: st.checkpoints.clone(),
                                    prefix_flags: st.prefix_flags.clone(),
                                    ambiguous_before_dd: false,
                                    external_subcommand_hit: true,
                                });
                            }
                            st.prefix_flags.push(args[st.i].clone());
                            st.i += 1;
                            continue;
                        }

                        // Under `subcommand_precedence_over_arg #true`, an unmatched positional
                        // token does NOT terminate subcommand matching: preserve the current
                        // command as a candidate (including external dispatch when
                        // `external_subcommand #true` is set!) and keep scanning subsequent tokens
                        // for matching subcommands.
                        if has_precedence {
                            results.push(ResolvedCommandPath {
                                checkpoints: st.checkpoints.clone(),
                                prefix_flags: st.prefix_flags.clone(),
                                ambiguous_before_dd: false,
                                external_subcommand_hit: is_external,
                            });
                            st.prefix_flags.push(args[st.i].clone());
                            st.i += 1;
                            continue;
                        }

                        // `external_subcommand #true` forwards any unmatched word as an external
                        // command rather than binding it to a safe parent.
                        if is_external {
                            external_subcommand_hit = true;
                            break;
                        }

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

            if branched_out {
                continue;
            }

            // When tokens ended cleanly (or hit `--`) at a command that declares
            // `default_subcommand`, recursively follow its implicit default edges with cycle
            // guards so an implicit route to a stronger command (including chained defaults and
            // `default_subcommand_on_empty #true`) cannot be bypassed with empty, flag-only, or
            // `--`-prefixed arguments.
            if !ambiguous_before_dd
                && !external_subcommand_hit
                && (st.terminal_only || st.i == args.len())
            {
                let defaults = self.default_targets_for(&st.key);
                for def_name in defaults {
                    if st.visited_defaults.len() < MAX_DEFAULT_DEPTH
                        && !st
                            .visited_defaults
                            .contains(&(st.key.clone(), def_name.clone()))
                    {
                        if pushed_branches < MAX_BRANCHES {
                            let mut def_st = st.clone();
                            def_st.terminal_only = true;
                            def_st
                                .visited_defaults
                                .insert((st.key.clone(), def_name.clone()));
                            def_st.key.push(def_name);
                            def_st.checkpoints.push((
                                def_st.key.clone(),
                                def_st.prefix_flags.len(),
                                def_st.i,
                            ));
                            worklist.push(def_st);
                            pushed_branches += 1;
                        } else {
                            ambiguous_before_dd = true;
                        }
                    }
                }
            }

            results.push(ResolvedCommandPath {
                checkpoints: st.checkpoints,
                prefix_flags: st.prefix_flags,
                ambiguous_before_dd,
                external_subcommand_hit,
            });
        }

        if results.is_empty() {
            results.push(ResolvedCommandPath {
                checkpoints: vec![(vec![bin.to_string()], 0, 0)],
                prefix_flags: Vec::new(),
                ambiguous_before_dd: true,
                external_subcommand_hit: false,
            });
        }
        results
    }

    /// Resolve a CLI invocation `(bin, args)` using longest subcommand prefix match and bind any `reads`/`writes` argument/flag selectors against concrete `args` (with an empty workspace root).
    pub fn resolve(&self, bin: &str, args: &[String]) -> ResolvedCliEffect {
        self.resolve_in(bin, args, "")
    }

    /// Resolve a single candidate command path relative to `workspace_root`.
    fn resolve_single_path(
        &self,
        bin: &str,
        args: &[String],
        workspace_root: &str,
        resolved_path: ResolvedCommandPath,
    ) -> ResolvedCliEffect {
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

                // For every built-in `git <subcmd>`, run the unified closed-world Git option
                // scanner on the post-subcommand arguments (`&args[tail_idx..]`), consuming all
                // option values BEFORE recognizing `--`, enforcing unambiguous `parse-options`
                // prefix rules, escalating any unrecognized/ambiguous/dangerous option or dynamic
                // token before `--` to `Unknown`, and collecting all external read/write paths.
                let (mut reads, writes, git_branch_mutating, used_git_scanner) = if is_git
                    && key.len() == 2
                    && let Some(git_spec) = git_subcommand_spec(&key[1])
                {
                    let scan =
                        scan_git_subcommand_tail(git_spec, &args[tail_idx..], workspace_root);
                    if let Some(esc) = scan.escalate_unknown {
                        // Preserve `external:git` priority if global flag already escalated.
                        match (git_escalate_unknown, esc) {
                            (Some("external:git"), _) => {}
                            _ => git_escalate_unknown = Some(esc),
                        }
                    }
                    (scan.reads, scan.writes, scan.branch_mutating, true)
                } else {
                    let is_usage_generate =
                        key.len() >= 2 && key[0] == "usage" && key[1] == "generate";
                    if is_usage_generate {
                        value_flags.insert("--template".into());
                    }
                    let reads = bind_io_specs(
                        &spec.reads,
                        &tail,
                        &value_flags,
                        &bool_flags,
                        workspace_root,
                    );
                    let writes = bind_io_specs(
                        &spec.writes,
                        &tail,
                        &value_flags,
                        &bool_flags,
                        workspace_root,
                    );
                    (reads, writes, false, false)
                };

                let is_usage_generate = key.len() >= 2 && key[0] == "usage" && key[1] == "generate";
                let mut kind =
                    if writes.matched && matches!(spec.kind, EffectKind::Pure | EffectKind::Read) {
                        EffectKind::Write
                    } else {
                        spec.kind
                    };
                let mut authority = spec.authority.clone();

                // When command-path resolution stopped at an unresolved flag/dynamic/glob token
                // before `--`, any reachable descendant subcommand (including a `raw=#true`
                // GraphQL runner, an `external_subcommand #true` dispatcher, or a stricter
                // subcommand effect) remains reachable at runtime.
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
                    if self.external_subcommands.keys().any(|ext_path| {
                        ext_path.words().len() >= key.len()
                            && ext_path.words()[..key.len()] == key[..]
                    }) {
                        kind = EffectKind::Unknown;
                        if authority.is_empty() || authority == "workspace" {
                            authority = format!("external:{bin}");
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

                // `external_subcommand #true` forwards unmatched words to arbitrary external bins.
                if resolved_path.external_subcommand_hit {
                    kind = EffectKind::Unknown;
                    if authority.is_empty() || authority == "workspace" {
                        authority = format!("external:{bin}");
                    }
                }

                // Escalate unrecognized/ambiguous/dangerous Git options or dynamic tokens before `--`.
                if let Some(esc_auth) = git_escalate_unknown {
                    kind = EffectKind::Unknown;
                    if authority == "workspace" || esc_auth == "external:git" {
                        authority = esc_auth.into();
                    }
                }

                // Restrict `git branch` read classification strictly to proven read-only forms.
                let is_git_branch = is_git && key.len() == 2 && key[1] == "branch";
                if is_git_branch && kind == EffectKind::Read && git_branch_mutating {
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

                // Unresolved spreads, expanding globs, or unconsumed dynamic arguments before `--`
                // on option-capable commands (including commands with write/mutating/escalating
                // flags, custom Git subcommands, or `usage generate`) can inject arbitrary flags
                // (such as `-Otrue` from `*true`) and must escalate.
                let has_expanding_before = has_expanding_arg_before_dd(&tail);
                if !used_git_scanner
                    && (has_expanding_before
                        || (has_option_capable_unknown_before_dd(&tail, &value_flags, &bool_flags)
                            && (!spec.writes.is_empty() || is_git || is_usage_generate)))
                {
                    kind = EffectKind::Unknown;
                    if authority == "workspace" {
                        authority = if is_usage_generate {
                            "external:usage".into()
                        } else if has_expanding_before {
                            format!("external:{bin}")
                        } else {
                            "external-fs".into()
                        };
                    }
                }

                // Account for Nushell's own filesystem enumeration and tilde expansion on EVERY
                // expanding external argument across ALL external commands — independently of the
                // receiving CLI's positional mode (`GitPositionalMode::None`, custom specs, etc.)
                // and regardless of whether the argument appears before or after `--`.
                for tok in args {
                    if let Some(pat) = decode_glob_arg(tok) {
                        reads.matched = true;
                        push_unique(&mut reads.values, pat);
                        if is_external_glob_pattern(pat, workspace_root) {
                            reads.has_unknown = true;
                        } else if kind == EffectKind::Pure && authority == "workspace" {
                            kind = EffectKind::Read;
                        }
                    } else if let Some(path) = decode_tilde_arg(tok) {
                        reads.matched = true;
                        reads.has_unknown = true;
                        push_unique(&mut reads.values, path);
                    } else if tok == UNKNOWN_SPREAD_ARG {
                        reads.matched = true;
                        reads.has_unknown = true;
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

    /// Resolve a CLI invocation `(bin, args)` relative to `workspace_root`, enforcing read-only flag restrictions, Usage routing semantics, and workspace containment on bound read/write paths.
    pub fn resolve_in(
        &self,
        bin: &str,
        args: &[String],
        workspace_root: &str,
    ) -> ResolvedCliEffect {
        let candidates = self.resolve_command_paths(bin, args);
        let mut iter = candidates
            .into_iter()
            .map(|cand| self.resolve_single_path(bin, args, workspace_root, cand));
        let Some(mut best) = iter.next() else {
            return ResolvedCliEffect {
                known: false,
                matched_key: None,
                kind: EffectKind::Unknown,
                authority: format!("external:{bin}"),
                reads: Vec::new(),
                writes: Vec::new(),
            };
        };
        for cand in iter {
            let best_rank = best.kind.rank(&best.authority);
            let cand_rank = cand.kind.rank(&cand.authority);
            let best_depth = best
                .matched_key
                .as_deref()
                .map_or(0, |k| k.split_whitespace().count());
            let cand_depth = cand
                .matched_key
                .as_deref()
                .map_or(0, |k| k.split_whitespace().count());
            let mut merged_reads = best.reads.clone();
            for r in &cand.reads {
                push_unique(&mut merged_reads, r);
            }
            let mut merged_writes = best.writes.clone();
            for w in &cand.writes {
                push_unique(&mut merged_writes, w);
            }
            if cand_rank > best_rank
                || (cand_rank == best_rank
                    && (cand_depth > best_depth
                        || (cand_depth == best_depth
                            && best.authority == "workspace"
                            && cand.authority != "workspace")))
            {
                best = cand;
            }
            best.reads = merged_reads;
            best.writes = merged_writes;
        }
        best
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
enum GitOptSyntax {
    /// Boolean flag (`--stat`, `-v`, `blame --reverse`); rejects attached `=value`.
    Bool,
    /// Optional value ONLY when attached (`--color[=<when>]`, `-O[=<pager>]`); never consumes the following argv token.
    OptionalEquals,
    /// Required value ONLY when attached (`--since=<date>`, `--glob=<pat>`, `--format=<fmt>`, `--min-parents=<n>`, `--filter=<spec>`, `--missing=<action>`, `--path-format=<mode>`); never consumes the following argv token, and bare usage without `=` escalates while continuing to scan the following token.
    RequiredEquals,
    /// Required value, either attached (`--opt=val`, `-fval`) or next argv token (`--opt val`, `-f val`).
    /// Consumes the next argv token BEFORE `--` is recognized as the option terminator.
    Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitOptEffect {
    /// Safe option with no external filesystem/program effect.
    Safe,
    /// Safe value/flag that also supplies a `git grep` explicit pattern (`-e`).
    GrepPattern,
    /// Safe value/flag that supplies a `git grep` pattern file (`-f`): both `ReadPath` and explicit pattern.
    GrepPatternFile,
    /// Value is a filesystem path read by Git (checked with `is_external_fs_path`).
    ReadPath,
    /// Value is a filesystem path written by Git (checked with `is_external_fs_path`).
    WritePath,
    /// Dangerous option (launches pager/editor/filter/command or touches unsafe paths); escalates to `Unknown` (`external:git`) unless negated via `--no-...`.
    Dangerous,
    /// Enables positional filesystem reads (`--no-index`, `--untracked`).
    EnablePositionalReads,
    /// `git branch --list` enables list mode (so trailing patterns stay read-only).
    BranchList,
    /// `git branch` mutation flag (`-d`, `-D`, `-m`, `-c`, `-f`, `-u`, `--edit-description`, etc.).
    BranchMutate,
    /// `git rev-parse --prefix <dir>`: prefixes subsequent pre-`--` positional path lookups (and escalates when external or dynamic).
    RevParsePrefix,
    /// `git rev-parse --git-path <path>` / `--resolve-git-dir <path>`: resolves/canonicalizes a path against the filesystem; external/`..`/home paths escalate to `Observe`/`external-fs` and dynamic values fail closed to `Unknown`/`external-fs`.
    RevParsePath,
}

#[derive(Debug, Clone, Copy)]
struct GitOptDef {
    /// Canonical long flag name with leading `--`, or `""` when short-only.
    long: &'static str,
    /// Single short option character (without `-`), if any.
    short: Option<char>,
    syntax: GitOptSyntax,
    effect: GitOptEffect,
    /// Whether `--no-<name>` is accepted as a safe negated boolean option in Git `parse-options`.
    negatable: bool,
    /// Whether this long option is registered with Git `parse-options` (and thus accepts unique prefix abbreviations on `allow_abbreviations` subcommands) vs parsed via exact `strcmp` / `setup_revisions`.
    abbreviable: bool,
}

const fn git_opt(
    long: &'static str,
    short: Option<char>,
    syntax: GitOptSyntax,
    effect: GitOptEffect,
    negatable: bool,
) -> GitOptDef {
    GitOptDef {
        long,
        short,
        syntax,
        effect,
        negatable,
        abbreviable: true,
    }
}

const fn git_opt_exact(
    long: &'static str,
    short: Option<char>,
    syntax: GitOptSyntax,
    effect: GitOptEffect,
    negatable: bool,
) -> GitOptDef {
    GitOptDef {
        long,
        short,
        syntax,
        effect,
        negatable,
        abbreviable: false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitPositionalMode {
    /// `git diff`: external paths (before or after `--`) trigger implicit `--no-index` reads; `--no-index` binds all positionals as reads; dynamic tokens after `--` escalate as external reads.
    DiffImplicitExternal,
    /// `git grep`: first non-flag positional before `--` is the pattern unless `-e`/`-f` was given; operands after genuine `--` and non-pattern operands under `--no-index`/`--untracked` are read paths.
    GrepOperands,
    /// `git apply` / `git am`: every positional operand (except `-` stdin) is a read path.
    AllReadPaths,
    /// `git init`: first positional operand is a target directory written by Git.
    FirstWritePath,
    /// `git mv`: every positional operand is a written/moved path.
    AllWritePaths,
    /// Read-oriented commands (`status`, `log`, `show`, `ls-files`, `ls-tree`, `blame`, `rev-list`, `shortlog`): external paths or dynamic tokens after `--` escalate as external reads.
    CheckExternalReads,
    /// Write-oriented commands (`add`, `commit`, `reset`, `clean`, `checkout`, `stash`, `restore`, `rm`): external paths or dynamic tokens after `--` escalate as external writes.
    CheckExternalWrites,
    /// `git branch`: any positional without `--list` mutates branches (`Write`).
    BranchOperands,
    /// `git clone`: second positional operand (destination dir) is a write path.
    CloneDest,
    /// `git rev-parse`: pre-`--` positional operands (and any active `--prefix <dir>`) are checked against the filesystem as candidate paths (`lstat`/`newfstatat`); post-`--` operands perform no filesystem lookup.
    RevParseOperands,
    /// Ref/metadata-only commands (`describe`, `cat-file`, `merge-base`, `switch`, `rebase`, `merge`, `cherry-pick`, `revert`, `tag`, `ls-remote`, `fetch`, `pull`, `push`).
    None,
}

#[derive(Debug, Clone, Copy)]
struct GitSubcommandSpec {
    options: &'static [GitOptDef],
    positionals: GitPositionalMode,
    /// Whether `-<digits>` (e.g. `-1`, `-10`, `-3`) is a valid numeric shortcut option.
    allow_numeric_short: bool,
    /// Whether this subcommand uses Git's `parse-options` (allowing unique long-option prefix abbreviations on `abbreviable` flags) vs a custom `strcmp` / `setup_revisions` / `diff_opt_parse` parser (exact long names only).
    allow_abbreviations: bool,
}

struct GitScanResult {
    reads: BoundIo,
    writes: BoundIo,
    escalate_unknown: Option<&'static str>,
    branch_mutating: bool,
}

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

enum GitLongMatch<'a> {
    Matched(&'a GitOptDef),
    Negated,
    Unrecognized,
}

fn resolve_git_long_prefix<'a>(
    raw_opt: &str,
    table: &'a [GitOptDef],
    allow_abbreviations: bool,
) -> GitLongMatch<'a> {
    if !raw_opt.starts_with("--") || raw_opt.len() < 3 {
        return GitLongMatch::Unrecognized;
    }
    for opt in table {
        if !opt.long.is_empty() && raw_opt == opt.long {
            return GitLongMatch::Matched(opt);
        }
    }
    for opt in table {
        if !opt.long.is_empty()
            && opt.negatable
            && let Some(rest) = raw_opt.strip_prefix("--no-")
            && rest == &opt.long[2..]
        {
            return GitLongMatch::Negated;
        }
    }
    if !allow_abbreviations {
        return GitLongMatch::Unrecognized;
    }
    let mut matched: Option<GitLongMatch<'a>> = None;
    let mut match_count = 0usize;
    for opt in table {
        if opt.long.is_empty() || !opt.abbreviable {
            continue;
        }
        if opt.long.starts_with(raw_opt) {
            matched = Some(GitLongMatch::Matched(opt));
            match_count += 1;
        }
        if opt.negatable {
            let neg = format!("--no-{}", &opt.long[2..]);
            if neg.starts_with(raw_opt) {
                matched = Some(GitLongMatch::Negated);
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
        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG || decode_glob_arg(tok).is_some() {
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

/// Unified closed-world Git option scanner for a cataloged built-in Git subcommand.
///
/// Consumes every value-taking option's argument BEFORE recognizing `--` as the option terminator, resolves unambiguous Git `parse-options` long prefixes, fails closed (`Unknown`) on any unrecognized flag, ambiguous prefix, dangerous option, or unconsumed dynamic/spread token before `--`, and binds read/write paths cleanly.
fn scan_git_subcommand_tail(
    spec: &GitSubcommandSpec,
    tail: &[String],
    workspace_root: &str,
) -> GitScanResult {
    let mut reads = BoundIo {
        values: Vec::new(),
        matched: false,
        has_unknown: false,
    };
    let mut writes = BoundIo {
        values: Vec::new(),
        matched: false,
        has_unknown: false,
    };
    let mut escalate_unknown: Option<&'static str> = None;
    let mut positional_reads_enabled = false;
    let mut grep_has_explicit_pattern = false;
    #[derive(Default)]
    struct RevParsePrefixState {
        prefix: Option<String>,
        used: bool,
        dynamic: bool,
    }

    let mut branch_list_mode = false;
    let mut branch_mutating = false;
    let mut rev_parse_prefix_state = RevParsePrefixState::default();
    let mut after_dd = false;
    let mut positional_idx = 0usize;

    let set_escalate = |slot: &mut Option<&'static str>, auth: &'static str| {
        if *slot != Some("external:git") {
            *slot = Some(auth);
        }
    };

    let record_opt_val = |effect: GitOptEffect,
                          val: &str,
                          reads: &mut BoundIo,
                          writes: &mut BoundIo,
                          rev_prefix: &mut RevParsePrefixState,
                          escalate: &mut Option<&'static str>| {
        if val == UNKNOWN_SPREAD_ARG || decode_glob_arg(val).is_some() {
            set_escalate(escalate, "external-fs");
            return;
        }
        let clean_val = decode_tilde_arg(val).unwrap_or(val);
        match effect {
            GitOptEffect::ReadPath | GitOptEffect::GrepPatternFile => {
                reads.matched = true;
                if clean_val.is_empty() || clean_val == "<unknown>" {
                    reads.has_unknown = true;
                } else {
                    push_unique(&mut reads.values, clean_val);
                }
            }
            GitOptEffect::WritePath => {
                writes.matched = true;
                if clean_val.is_empty() || clean_val == "<unknown>" {
                    writes.has_unknown = true;
                } else {
                    push_unique(&mut writes.values, clean_val);
                }
            }
            GitOptEffect::RevParsePrefix => {
                if let Some(ref prev) = rev_prefix.prefix
                    && !rev_prefix.used
                    && is_external_fs_path(prev, workspace_root)
                {
                    reads.matched = true;
                    push_unique(&mut reads.values, prev);
                }
                if clean_val.is_empty() || clean_val == "<unknown>" {
                    rev_prefix.prefix = None;
                    rev_prefix.used = false;
                    rev_prefix.dynamic = true;
                    reads.matched = true;
                    reads.has_unknown = true;
                } else {
                    rev_prefix.prefix = Some(clean_val.to_string());
                    rev_prefix.used = false;
                }
            }
            GitOptEffect::RevParsePath => {
                reads.matched = true;
                if clean_val.is_empty() || clean_val == "<unknown>" {
                    reads.has_unknown = true;
                    set_escalate(escalate, "external-fs");
                } else {
                    push_unique(&mut reads.values, clean_val);
                }
            }
            GitOptEffect::Dangerous => set_escalate(escalate, "external:git"),
            GitOptEffect::Safe
            | GitOptEffect::GrepPattern
            | GitOptEffect::EnablePositionalReads
            | GitOptEffect::BranchList
            | GitOptEffect::BranchMutate => {}
        }
    };

    let mut i = 0usize;
    while i < tail.len() {
        let tok = tail[i].as_str();

        if after_dd {
            let glob_pat = decode_glob_arg(tok);
            let raw_tok = decode_encoded_arg(tok);
            let is_ext_path = match glob_pat {
                Some(pat) => is_external_glob_pattern(pat, workspace_root),
                None => is_external_fs_path(raw_tok, workspace_root),
            };
            match spec.positionals {
                GitPositionalMode::DiffImplicitExternal => {
                    if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                        reads.matched = true;
                        reads.has_unknown = true;
                    } else if is_ext_path {
                        reads.matched = true;
                        if glob_pat.is_some() {
                            reads.has_unknown = true;
                        }
                        push_unique(&mut reads.values, raw_tok);
                    } else if positional_reads_enabled {
                        reads.matched = true;
                        push_unique(&mut reads.values, raw_tok);
                    }
                }
                GitPositionalMode::GrepOperands => {
                    if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                        reads.matched = true;
                        reads.has_unknown = true;
                    } else {
                        reads.matched = true;
                        if glob_pat.is_some() && is_ext_path {
                            reads.has_unknown = true;
                        }
                        push_unique(&mut reads.values, raw_tok);
                    }
                }
                GitPositionalMode::AllReadPaths => {
                    if raw_tok != "-" {
                        reads.matched = true;
                        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                            reads.has_unknown = true;
                        } else {
                            if glob_pat.is_some() && is_ext_path {
                                reads.has_unknown = true;
                            }
                            push_unique(&mut reads.values, raw_tok);
                        }
                    }
                }
                GitPositionalMode::FirstWritePath => {
                    if positional_idx == 0 {
                        writes.matched = true;
                        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                            writes.has_unknown = true;
                        } else {
                            if glob_pat.is_some() && is_ext_path {
                                writes.has_unknown = true;
                            }
                            push_unique(&mut writes.values, raw_tok);
                        }
                    }
                }
                GitPositionalMode::AllWritePaths => {
                    writes.matched = true;
                    if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                        writes.has_unknown = true;
                    } else {
                        if glob_pat.is_some() && is_ext_path {
                            writes.has_unknown = true;
                        }
                        push_unique(&mut writes.values, raw_tok);
                    }
                }
                GitPositionalMode::CheckExternalReads => {
                    if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                        reads.matched = true;
                        reads.has_unknown = true;
                    } else if is_ext_path {
                        reads.matched = true;
                        if glob_pat.is_some() {
                            reads.has_unknown = true;
                        }
                        push_unique(&mut reads.values, raw_tok);
                    }
                }
                GitPositionalMode::CheckExternalWrites => {
                    if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                        writes.matched = true;
                        writes.has_unknown = true;
                    } else if is_ext_path {
                        writes.matched = true;
                        if glob_pat.is_some() {
                            writes.has_unknown = true;
                        }
                        push_unique(&mut writes.values, raw_tok);
                    }
                }
                GitPositionalMode::BranchOperands => {
                    if !branch_list_mode || tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                        branch_mutating = true;
                    }
                }
                GitPositionalMode::CloneDest => {
                    if positional_idx == 1 || (positional_idx == 0 && glob_pat.is_some()) {
                        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG {
                            writes.matched = true;
                            writes.has_unknown = true;
                        } else if is_ext_path {
                            writes.matched = true;
                            if glob_pat.is_some() {
                                writes.has_unknown = true;
                            }
                            push_unique(&mut writes.values, raw_tok);
                        }
                    }
                }
                GitPositionalMode::RevParseOperands | GitPositionalMode::None => {}
            }
            positional_idx += 1;
            i += 1;
            continue;
        }

        if tok == "--" {
            after_dd = true;
            i += 1;
            continue;
        }

        // Unconsumed dynamic arguments, spreads, or expanding globs before the genuine `--` option
        // terminator sit in option-capable positions and can inject arbitrary escalating flags
        // (pagers like `-Otrue`, `--output`, `--exec`, `--exclude-from`, etc.), so fail closed to
        // `Unknown` on EVERY Git subcommand.
        if tok == "<unknown>" || tok == UNKNOWN_SPREAD_ARG || decode_glob_arg(tok).is_some() {
            set_escalate(&mut escalate_unknown, "external-fs");
            i += 1;
            continue;
        }

        if tok.starts_with("--") {
            let (raw_opt, attached) = match tok.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (tok, None),
            };
            match resolve_git_long_prefix(raw_opt, spec.options, spec.allow_abbreviations) {
                GitLongMatch::Negated => {
                    if attached.is_some() {
                        set_escalate(&mut escalate_unknown, "external-fs");
                    }
                    i += 1;
                }
                GitLongMatch::Matched(opt) => {
                    match opt.effect {
                        GitOptEffect::Dangerous => {
                            set_escalate(&mut escalate_unknown, "external:git");
                        }
                        GitOptEffect::EnablePositionalReads => positional_reads_enabled = true,
                        GitOptEffect::GrepPattern => grep_has_explicit_pattern = true,
                        GitOptEffect::GrepPatternFile => grep_has_explicit_pattern = true,
                        GitOptEffect::BranchList => branch_list_mode = true,
                        GitOptEffect::BranchMutate => branch_mutating = true,
                        GitOptEffect::Safe
                        | GitOptEffect::ReadPath
                        | GitOptEffect::WritePath
                        | GitOptEffect::RevParsePrefix
                        | GitOptEffect::RevParsePath => {}
                    }
                    match opt.syntax {
                        GitOptSyntax::Bool => {
                            if attached.is_some() {
                                set_escalate(&mut escalate_unknown, "external-fs");
                            }
                            i += 1;
                        }
                        GitOptSyntax::OptionalEquals => {
                            if let Some(val) = attached {
                                record_opt_val(
                                    opt.effect,
                                    val,
                                    &mut reads,
                                    &mut writes,
                                    &mut rev_parse_prefix_state,
                                    &mut escalate_unknown,
                                );
                            }
                            i += 1;
                        }
                        GitOptSyntax::RequiredEquals => {
                            if let Some(val) = attached {
                                record_opt_val(
                                    opt.effect,
                                    val,
                                    &mut reads,
                                    &mut writes,
                                    &mut rev_parse_prefix_state,
                                    &mut escalate_unknown,
                                );
                            } else {
                                // Equals-only option (`--since=`, `--glob=`, `--format=`, etc.)
                                // NEVER consumes a detached next token; fail closed while still
                                // scanning the following token!
                                set_escalate(&mut escalate_unknown, "external-fs");
                            }
                            i += 1;
                        }
                        GitOptSyntax::Value => {
                            if let Some(val) = attached {
                                record_opt_val(
                                    opt.effect,
                                    val,
                                    &mut reads,
                                    &mut writes,
                                    &mut rev_parse_prefix_state,
                                    &mut escalate_unknown,
                                );
                                i += 1;
                            } else if let Some(next) = tail.get(i + 1) {
                                // Consume the required option argument BEFORE checking `--`.
                                record_opt_val(
                                    opt.effect,
                                    next.as_str(),
                                    &mut reads,
                                    &mut writes,
                                    &mut rev_parse_prefix_state,
                                    &mut escalate_unknown,
                                );
                                i += 2;
                            } else {
                                set_escalate(&mut escalate_unknown, "external-fs");
                                i += 1;
                            }
                        }
                    }
                }
                GitLongMatch::Unrecognized => {
                    set_escalate(&mut escalate_unknown, "external-fs");
                    i += 1;
                }
            }
            continue;
        }

        if tok.starts_with('-') && tok != "-" {
            let rest = &tok[1..];
            if spec.allow_numeric_short
                && !rest.is_empty()
                && rest.bytes().all(|b| b.is_ascii_digit())
            {
                i += 1;
                continue;
            }
            let mut consumed_next = false;
            for (byte_pos, ch) in rest.char_indices() {
                let after = &rest[byte_pos + ch.len_utf8()..];
                let Some(opt) = spec.options.iter().find(|o| o.short == Some(ch)) else {
                    set_escalate(&mut escalate_unknown, "external-fs");
                    break;
                };
                match opt.effect {
                    GitOptEffect::Dangerous => set_escalate(&mut escalate_unknown, "external:git"),
                    GitOptEffect::EnablePositionalReads => positional_reads_enabled = true,
                    GitOptEffect::GrepPattern => grep_has_explicit_pattern = true,
                    GitOptEffect::GrepPatternFile => grep_has_explicit_pattern = true,
                    GitOptEffect::BranchList => branch_list_mode = true,
                    GitOptEffect::BranchMutate => branch_mutating = true,
                    GitOptEffect::Safe
                    | GitOptEffect::ReadPath
                    | GitOptEffect::WritePath
                    | GitOptEffect::RevParsePrefix
                    | GitOptEffect::RevParsePath => {}
                }
                match opt.syntax {
                    GitOptSyntax::Bool => {
                        if after.starts_with('=') {
                            set_escalate(&mut escalate_unknown, "external-fs");
                            break;
                        }
                    }
                    GitOptSyntax::OptionalEquals => {
                        if !after.is_empty() {
                            let val = after.strip_prefix('=').unwrap_or(after);
                            record_opt_val(
                                opt.effect,
                                val,
                                &mut reads,
                                &mut writes,
                                &mut rev_parse_prefix_state,
                                &mut escalate_unknown,
                            );
                        }
                        break;
                    }
                    GitOptSyntax::RequiredEquals => {
                        if !after.is_empty() {
                            let val = after.strip_prefix('=').unwrap_or(after);
                            record_opt_val(
                                opt.effect,
                                val,
                                &mut reads,
                                &mut writes,
                                &mut rev_parse_prefix_state,
                                &mut escalate_unknown,
                            );
                        } else {
                            set_escalate(&mut escalate_unknown, "external-fs");
                        }
                        break;
                    }
                    GitOptSyntax::Value => {
                        if !after.is_empty() {
                            let val = after.strip_prefix('=').unwrap_or(after);
                            record_opt_val(
                                opt.effect,
                                val,
                                &mut reads,
                                &mut writes,
                                &mut rev_parse_prefix_state,
                                &mut escalate_unknown,
                            );
                        } else if let Some(next) = tail.get(i + 1) {
                            // Consume the required option argument BEFORE checking `--`.
                            record_opt_val(
                                opt.effect,
                                next.as_str(),
                                &mut reads,
                                &mut writes,
                                &mut rev_parse_prefix_state,
                                &mut escalate_unknown,
                            );
                            consumed_next = true;
                        } else {
                            set_escalate(&mut escalate_unknown, "external-fs");
                        }
                        break;
                    }
                }
            }
            i += if consumed_next { 2 } else { 1 };
            continue;
        }

        // Positional operand before `--`.
        let pos_tok = decode_tilde_arg(tok).unwrap_or(tok);
        match spec.positionals {
            GitPositionalMode::DiffImplicitExternal => {
                if positional_reads_enabled || is_external_fs_path(pos_tok, workspace_root) {
                    reads.matched = true;
                    push_unique(&mut reads.values, pos_tok);
                }
            }
            GitPositionalMode::GrepOperands => {
                if pos_tok != "(" && pos_tok != ")" {
                    let is_pattern = !grep_has_explicit_pattern && positional_idx == 0;
                    if !is_pattern
                        && (positional_reads_enabled
                            || is_external_fs_path(pos_tok, workspace_root))
                    {
                        reads.matched = true;
                        push_unique(&mut reads.values, pos_tok);
                    }
                    positional_idx += 1;
                }
                i += 1;
                continue;
            }
            GitPositionalMode::AllReadPaths => {
                if pos_tok != "-" {
                    reads.matched = true;
                    push_unique(&mut reads.values, pos_tok);
                }
            }
            GitPositionalMode::FirstWritePath => {
                if positional_idx == 0 {
                    writes.matched = true;
                    push_unique(&mut writes.values, pos_tok);
                }
            }
            GitPositionalMode::AllWritePaths => {
                writes.matched = true;
                push_unique(&mut writes.values, pos_tok);
            }
            GitPositionalMode::CheckExternalReads => {
                if is_external_fs_path(pos_tok, workspace_root) {
                    reads.matched = true;
                    push_unique(&mut reads.values, pos_tok);
                }
            }
            GitPositionalMode::CheckExternalWrites => {
                if is_external_fs_path(pos_tok, workspace_root) {
                    writes.matched = true;
                    push_unique(&mut writes.values, pos_tok);
                }
            }
            GitPositionalMode::BranchOperands => {
                if !branch_list_mode {
                    branch_mutating = true;
                }
            }
            GitPositionalMode::CloneDest => {
                if positional_idx == 1 && is_external_fs_path(pos_tok, workspace_root) {
                    writes.matched = true;
                    push_unique(&mut writes.values, pos_tok);
                }
            }
            GitPositionalMode::RevParseOperands => {
                if rev_parse_prefix_state.dynamic {
                    reads.matched = true;
                    reads.has_unknown = true;
                }
                if is_external_fs_path(pos_tok, workspace_root) {
                    reads.matched = true;
                    push_unique(&mut reads.values, pos_tok);
                } else if let Some(ref prefix) = rev_parse_prefix_state.prefix {
                    let combined = format!("{prefix}{pos_tok}");
                    if is_external_fs_path(&combined, workspace_root) {
                        reads.matched = true;
                        push_unique(&mut reads.values, &combined);
                        rev_parse_prefix_state.used = true;
                    } else if is_external_fs_path(prefix, workspace_root) {
                        reads.matched = true;
                        push_unique(&mut reads.values, prefix);
                        rev_parse_prefix_state.used = true;
                    }
                }
            }
            GitPositionalMode::None => {}
        }
        positional_idx += 1;
        i += 1;
    }

    if let Some(ref prefix) = rev_parse_prefix_state.prefix
        && !rev_parse_prefix_state.used
        && is_external_fs_path(prefix, workspace_root)
    {
        reads.matched = true;
        push_unique(&mut reads.values, prefix);
    }

    GitScanResult {
        reads,
        writes,
        escalate_unknown,
        branch_mutating,
    }
}

use GitOptEffect as GEff;
use GitOptSyntax as GSyn;

const GIT_STATUS_OPTS: &[GitOptDef] = &[
    git_opt("--short", Some('s'), GSyn::Bool, GEff::Safe, true),
    git_opt("--branch", Some('b'), GSyn::Bool, GEff::Safe, true),
    git_opt("--show-stash", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--porcelain", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--long", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--untracked-files",
        Some('u'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--ignored", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt(
        "--ignore-submodules",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--column", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--ahead-behind", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--renames", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--find-renames",
        Some('M'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--null", Some('z'), GSyn::Bool, GEff::Safe, true),
];

const GIT_DIFF_OPTS: &[GitOptDef] = &[
    git_opt("", Some('O'), GSyn::Value, GEff::ReadPath, false),
    git_opt("--output", None, GSyn::Value, GEff::WritePath, true),
    git_opt(
        "--no-index",
        None,
        GSyn::Bool,
        GEff::EnablePositionalReads,
        false,
    ),
    git_opt("--ext-diff", None, GSyn::Bool, GEff::Dangerous, true),
    git_opt("--textconv", None, GSyn::Bool, GEff::Dangerous, true),
    git_opt("--patch", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('u'), GSyn::Bool, GEff::Safe, false),
    git_opt("--raw", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--patch-with-raw", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--patch-with-stat", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--stat", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--numstat", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--shortstat", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--compact-summary", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--dirstat", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--cumulative", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--summary", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--name-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--name-status", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--submodule", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--color", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt(
        "--color-moved",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt(
        "--color-moved-ws",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--word-diff", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--word-diff-regex", None, GSyn::Value, GEff::Safe, false),
    git_opt(
        "--color-words",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--check", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--ws-error-highlight", None, GSyn::Value, GEff::Safe, false),
    git_opt("--full-index", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--binary", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--abbrev", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt(
        "--break-rewrites",
        Some('B'),
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--find-renames",
        Some('M'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--renames", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--find-copies",
        Some('C'),
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--find-copies-harder", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--irreversible-delete",
        Some('D'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("", Some('R'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('s'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('z'), GSyn::Bool, GEff::Safe, false),
    git_opt("--relative", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--text", Some('a'), GSyn::Bool, GEff::Safe, true),
    git_opt("--ignore-cr-at-eol", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--ignore-space-at-eol", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--ignore-space-change",
        Some('b'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--ignore-all-space",
        Some('w'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--ignore-blank-lines", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--ignore-matching-lines",
        Some('I'),
        GSyn::Value,
        GEff::Safe,
        false,
    ),
    git_opt("--inter-hunk-context", None, GSyn::Value, GEff::Safe, false),
    git_opt(
        "--function-context",
        Some('W'),
        GSyn::Bool,
        GEff::Safe,
        true,
    ),
    git_opt("--exit-code", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cached", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--staged", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--merge-base", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--no-prefix", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--default-prefix", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--src-prefix", None, GSyn::Value, GEff::Safe, false),
    git_opt("--dst-prefix", None, GSyn::Value, GEff::Safe, false),
    git_opt("--line-prefix", None, GSyn::Value, GEff::Safe, false),
    git_opt("--minimal", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--patience", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--histogram", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--diff-algorithm", None, GSyn::Value, GEff::Safe, false),
    git_opt("--diff-filter", None, GSyn::Value, GEff::Safe, false),
    git_opt("", Some('S'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('G'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('l'), GSyn::Value, GEff::Safe, false),
    git_opt(
        "--unified",
        Some('U'),
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--pickaxe-all", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--pickaxe-regex", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--ignore-submodules",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--base", Some('1'), GSyn::Bool, GEff::Safe, false),
    git_opt("--ours", Some('2'), GSyn::Bool, GEff::Safe, false),
    git_opt("--theirs", Some('3'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('0'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('c'), GSyn::Bool, GEff::Safe, false),
    git_opt("--cc", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--combined-all-paths", None, GSyn::Bool, GEff::Safe, false),
];

const GIT_LOG_SHOW_OPTS: &[GitOptDef] = &[
    git_opt("", Some('O'), GSyn::Value, GEff::ReadPath, false),
    git_opt("--output", None, GSyn::Value, GEff::WritePath, true),
    git_opt("--ext-diff", None, GSyn::Bool, GEff::Dangerous, true),
    git_opt("--textconv", None, GSyn::Bool, GEff::Dangerous, true),
    git_opt("--max-count", Some('n'), GSyn::Value, GEff::Safe, false),
    git_opt("--skip", None, GSyn::Value, GEff::Safe, false),
    git_opt("--since", None, GSyn::Value, GEff::Safe, false),
    git_opt("--after", None, GSyn::Value, GEff::Safe, false),
    git_opt("--until", None, GSyn::Value, GEff::Safe, false),
    git_opt("--before", None, GSyn::Value, GEff::Safe, false),
    git_opt("--author", None, GSyn::Value, GEff::Safe, false),
    git_opt("--committer", None, GSyn::Value, GEff::Safe, false),
    git_opt("--grep", None, GSyn::Value, GEff::Safe, false),
    git_opt("--all-match", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--invert-grep", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--regexp-ignore-case",
        Some('i'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--extended-regexp",
        Some('E'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--fixed-strings", Some('F'), GSyn::Bool, GEff::Safe, false),
    git_opt("--perl-regexp", Some('P'), GSyn::Bool, GEff::Safe, false),
    git_opt("--oneline", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--format", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--pretty", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--abbrev-commit", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--graph", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--decorate", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--decorate-refs", None, GSyn::Value, GEff::Safe, true),
    git_opt(
        "--decorate-refs-exclude",
        None,
        GSyn::Value,
        GEff::Safe,
        true,
    ),
    git_opt("--patch", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('u'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('s'), GSyn::Bool, GEff::Safe, false),
    git_opt("--raw", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--stat", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--numstat", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--shortstat", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--summary", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--name-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--name-status", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--color", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--all", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--branches", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--tags", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--remotes", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--glob", None, GSyn::Value, GEff::Safe, false),
    git_opt("--exclude", None, GSyn::Value, GEff::Safe, false),
    git_opt("--first-parent", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--merges", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--reverse", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--topo-order", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--date-order", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--author-date-order", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--date", None, GSyn::Value, GEff::Safe, false),
    git_opt("--follow", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--full-diff", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--full-index", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--binary", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--abbrev", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--parents", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--children", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--left-right", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cherry-pick", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cherry-mark", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cherry", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--boundary", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--ancestry-path",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--full-history", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--dense", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--sparse", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--simplify-merges", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--simplify-by-decoration",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--diff-filter", None, GSyn::Value, GEff::Safe, false),
    git_opt("", Some('S'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('G'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('L'), GSyn::Value, GEff::Safe, false),
    git_opt(
        "--unified",
        Some('U'),
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--ignore-all-space",
        Some('w'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--ignore-space-change",
        Some('b'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--find-renames",
        Some('M'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--renames", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--find-copies",
        Some('C'),
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--notes", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--standard-notes", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--show-signature", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--use-mailmap", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--mailmap", None, GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('z'), GSyn::Bool, GEff::Safe, false),
    git_opt("--no-walk", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--do-walk", None, GSyn::Bool, GEff::Safe, false),
];

const GIT_GREP_OPTS: &[GitOptDef] = &[
    git_opt("", Some('e'), GSyn::Value, GEff::GrepPattern, false),
    git_opt("", Some('f'), GSyn::Value, GEff::GrepPatternFile, false),
    git_opt(
        "--open-files-in-pager",
        Some('O'),
        GSyn::OptionalEquals,
        GEff::Dangerous,
        true,
    ),
    git_opt("--textconv", None, GSyn::Bool, GEff::Dangerous, true),
    git_opt("--ext-grep", None, GSyn::Bool, GEff::Dangerous, true),
    git_opt(
        "--no-index",
        None,
        GSyn::Bool,
        GEff::EnablePositionalReads,
        false,
    ),
    git_opt(
        "--untracked",
        None,
        GSyn::Bool,
        GEff::EnablePositionalReads,
        true,
    ),
    git_opt("--index", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cached", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--exclude-standard", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--recurse-submodules", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--invert-match", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--ignore-case", Some('i'), GSyn::Bool, GEff::Safe, true),
    git_opt("--word-regexp", Some('w'), GSyn::Bool, GEff::Safe, true),
    git_opt("--text", Some('a'), GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('I'), GSyn::Bool, GEff::Safe, false),
    git_opt("--recursive", Some('r'), GSyn::Bool, GEff::Safe, true),
    git_opt("--max-depth", None, GSyn::Value, GEff::Safe, false),
    git_opt("--extended-regexp", Some('E'), GSyn::Bool, GEff::Safe, true),
    git_opt("--basic-regexp", Some('G'), GSyn::Bool, GEff::Safe, true),
    git_opt("--fixed-strings", Some('F'), GSyn::Bool, GEff::Safe, true),
    git_opt("--perl-regexp", Some('P'), GSyn::Bool, GEff::Safe, true),
    git_opt("--line-number", Some('n'), GSyn::Bool, GEff::Safe, true),
    git_opt("--column", None, GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('h'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('H'), GSyn::Bool, GEff::Safe, false),
    git_opt("--full-name", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--files-with-matches",
        Some('l'),
        GSyn::Bool,
        GEff::Safe,
        true,
    ),
    git_opt("--name-only", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--files-without-match",
        Some('L'),
        GSyn::Bool,
        GEff::Safe,
        true,
    ),
    git_opt("--null", Some('z'), GSyn::Bool, GEff::Safe, true),
    git_opt("--only-matching", Some('o'), GSyn::Bool, GEff::Safe, true),
    git_opt("--count", Some('c'), GSyn::Bool, GEff::Safe, true),
    git_opt("--color", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--break", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--heading", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--context", Some('C'), GSyn::Value, GEff::Safe, true),
    git_opt(
        "--before-context",
        Some('B'),
        GSyn::Value,
        GEff::Safe,
        false,
    ),
    git_opt("--after-context", Some('A'), GSyn::Value, GEff::Safe, false),
    git_opt("--threads", None, GSyn::Value, GEff::Safe, true),
    git_opt("--show-function", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--function-context",
        Some('W'),
        GSyn::Bool,
        GEff::Safe,
        true,
    ),
    git_opt("--and", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--or", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--not", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--all-match", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--max-count", Some('m'), GSyn::Value, GEff::Safe, true),
    git_opt("--debug", None, GSyn::Bool, GEff::Safe, false),
];

const GIT_LS_FILES_OPTS: &[GitOptDef] = &[
    git_opt(
        "--exclude-from",
        Some('X'),
        GSyn::Value,
        GEff::ReadPath,
        false,
    ),
    git_opt(
        "--exclude-per-directory",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("--exclude", Some('x'), GSyn::Value, GEff::Safe, false),
    git_opt("--exclude-standard", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cached", Some('c'), GSyn::Bool, GEff::Safe, true),
    git_opt("--deleted", Some('d'), GSyn::Bool, GEff::Safe, true),
    git_opt("--modified", Some('m'), GSyn::Bool, GEff::Safe, true),
    git_opt("--others", Some('o'), GSyn::Bool, GEff::Safe, true),
    git_opt("--ignored", Some('i'), GSyn::Bool, GEff::Safe, true),
    git_opt("--stage", Some('s'), GSyn::Bool, GEff::Safe, true),
    git_opt("--killed", Some('k'), GSyn::Bool, GEff::Safe, true),
    git_opt("--unmerged", Some('u'), GSyn::Bool, GEff::Safe, true),
    git_opt("--directory", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--empty-directory", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--eol", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--full-name", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--recurse-submodules", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--error-unmatch", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--with-tree", None, GSyn::Value, GEff::Safe, false),
    git_opt("--abbrev", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--debug", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--deduplicate", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--sparse", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--format", None, GSyn::Value, GEff::Safe, false),
    git_opt("--resolve-undo", None, GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('z'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('t'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('v'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('f'), GSyn::Bool, GEff::Safe, false),
];

const GIT_BLAME_OPTS: &[GitOptDef] = &[
    git_opt(
        "--ignore-revs-file",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("", Some('S'), GSyn::Value, GEff::ReadPath, false),
    git_opt("--contents", None, GSyn::Value, GEff::ReadPath, true),
    git_opt_exact("--output", None, GSyn::Value, GEff::WritePath, true),
    git_opt_exact("--textconv", None, GSyn::Bool, GEff::Dangerous, true),
    git_opt("--ignore-rev", None, GSyn::Value, GEff::Safe, false),
    git_opt("--root", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--show-stats", None, GSyn::Bool, GEff::Safe, false),
    git_opt_exact("--reverse", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--porcelain", Some('p'), GSyn::Bool, GEff::Safe, false),
    git_opt("--line-porcelain", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--incremental", None, GSyn::Bool, GEff::Safe, false),
    git_opt_exact("--encoding", None, GSyn::Value, GEff::Safe, false),
    git_opt_exact("--date", None, GSyn::Value, GEff::Safe, false),
    git_opt("--show-name", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("--show-number", Some('n'), GSyn::Bool, GEff::Safe, true),
    git_opt("--show-email", Some('e'), GSyn::Bool, GEff::Safe, true),
    git_opt_exact("--abbrev", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--score-debug", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--color-lines", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--color-by-age", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--progress", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--minimal", None, GSyn::Bool, GEff::Safe, false),
    git_opt_exact("--first-parent", None, GSyn::Bool, GEff::Safe, false),
    git_opt_exact("--blank-boundary", None, GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('L'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('M'), GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("", Some('C'), GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("", Some('b'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('l'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('t'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('w'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('h'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('c'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('s'), GSyn::Bool, GEff::Safe, false),
];

const GIT_REV_LIST_OPTS: &[GitOptDef] = &[
    git_opt("--output", None, GSyn::Value, GEff::WritePath, true),
    git_opt("--max-count", Some('n'), GSyn::Value, GEff::Safe, false),
    git_opt("--skip", None, GSyn::Value, GEff::Safe, false),
    git_opt("--since", None, GSyn::Value, GEff::Safe, false),
    git_opt("--after", None, GSyn::Value, GEff::Safe, false),
    git_opt("--until", None, GSyn::Value, GEff::Safe, false),
    git_opt("--before", None, GSyn::Value, GEff::Safe, false),
    git_opt("--max-age", None, GSyn::Value, GEff::Safe, false),
    git_opt("--min-age", None, GSyn::Value, GEff::Safe, false),
    git_opt("--author", None, GSyn::Value, GEff::Safe, false),
    git_opt("--committer", None, GSyn::Value, GEff::Safe, false),
    git_opt("--grep", None, GSyn::Value, GEff::Safe, false),
    git_opt("--all-match", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--invert-grep", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--regexp-ignore-case",
        Some('i'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--extended-regexp",
        Some('E'),
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--fixed-strings", Some('F'), GSyn::Bool, GEff::Safe, false),
    git_opt("--perl-regexp", Some('P'), GSyn::Bool, GEff::Safe, false),
    git_opt("--remove-empty", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--merges", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--min-parents",
        None,
        GSyn::RequiredEquals,
        GEff::Safe,
        true,
    ),
    git_opt(
        "--max-parents",
        None,
        GSyn::RequiredEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--first-parent", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--not", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--all", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--branches", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--tags", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--remotes", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--glob", None, GSyn::Value, GEff::Safe, false),
    git_opt("--exclude", None, GSyn::Value, GEff::Safe, false),
    git_opt("--exclude-hidden", None, GSyn::Value, GEff::Safe, false),
    git_opt("--reflog", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--indexed-objects", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--stdin", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--objects", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--objects-edge", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--objects-edge-aggressive",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--in-commit-order", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--unpacked", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--header", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--parents", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--children", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--timestamp", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--left-right", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--left-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--right-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cherry-mark", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cherry-pick", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--cherry", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--count", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--graph", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--reverse", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--topo-order", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--date-order", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--author-date-order", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--boundary", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--ancestry-path",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--full-history", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--dense", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--sparse", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--simplify-merges", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--simplify-by-decoration",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--abbrev-commit", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--oneline", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--format", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--pretty", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--abbrev", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--no-walk", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--do-walk", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--missing", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--filter", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt(
        "--filter-print-omitted",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--use-bitmap-index", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--disk-usage",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
];

const GIT_SHORTLOG_OPTS: &[GitOptDef] = &[
    git_opt_exact("--output", None, GSyn::Value, GEff::WritePath, true),
    git_opt("--numbered", Some('n'), GSyn::Bool, GEff::Safe, true),
    git_opt("--summary", Some('s'), GSyn::Bool, GEff::Safe, true),
    git_opt("--email", Some('e'), GSyn::Bool, GEff::Safe, true),
    git_opt_exact("--format", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--group", None, GSyn::Value, GEff::Safe, false),
    git_opt("--committer", Some('c'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('w'), GSyn::OptionalEquals, GEff::Safe, false),
    git_opt_exact("--max-count", None, GSyn::Value, GEff::Safe, false),
    git_opt_exact("--all", None, GSyn::Bool, GEff::Safe, false),
    git_opt_exact("--branches", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt_exact("--tags", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt_exact("--remotes", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt_exact("--since", None, GSyn::Value, GEff::Safe, false),
    git_opt_exact("--until", None, GSyn::Value, GEff::Safe, false),
    git_opt_exact("--merges", None, GSyn::Bool, GEff::Safe, true),
    git_opt_exact("--first-parent", None, GSyn::Bool, GEff::Safe, false),
];

const GIT_REV_PARSE_OPTS: &[GitOptDef] = &[
    git_opt(
        "--resolve-git-dir",
        None,
        GSyn::Value,
        GEff::RevParsePath,
        false,
    ),
    git_opt("--parseopt", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--sq-quote", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--revs-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--no-revs", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--flags", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--default", None, GSyn::Value, GEff::Safe, false),
    git_opt("--prefix", None, GSyn::Value, GEff::RevParsePrefix, false),
    git_opt("--verify", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, false),
    git_opt("--sq", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--short", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--not", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--abbrev-ref",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--symbolic", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--symbolic-full-name", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--all", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--branches", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--tags", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--remotes", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--glob", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--exclude", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt(
        "--exclude-hidden",
        None,
        GSyn::RequiredEquals,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--disambiguate",
        None,
        GSyn::RequiredEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--local-env-vars", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--path-format",
        None,
        GSyn::RequiredEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--git-dir", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--git-common-dir", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--git-path", None, GSyn::Value, GEff::RevParsePath, false),
    git_opt("--show-toplevel", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--show-superproject-working-tree",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--shared-index-path", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--absolute-git-dir", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--is-inside-git-dir", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--is-inside-work-tree", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--is-bare-repository", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--is-shallow-repository",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--show-cdup", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--show-prefix", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--show-object-format",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--show-ref-format", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--since", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--after", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--until", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--before", None, GSyn::RequiredEquals, GEff::Safe, false),
    git_opt("--end-of-options", None, GSyn::Bool, GEff::Safe, false),
];

const GIT_LS_TREE_OPTS: &[GitOptDef] = &[
    git_opt("", Some('d'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('r'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('t'), GSyn::Bool, GEff::Safe, false),
    git_opt("--long", Some('l'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('z'), GSyn::Bool, GEff::Safe, false),
    git_opt("--name-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--name-status", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--object-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--full-name", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--full-tree", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--abbrev", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--format", None, GSyn::Value, GEff::Safe, false),
];

const GIT_DESCRIBE_OPTS: &[GitOptDef] = &[
    git_opt("--dirty", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--broken", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--all", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--tags", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--contains", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--abbrev", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--candidates", None, GSyn::Value, GEff::Safe, false),
    git_opt("--exact-match", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--debug", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--long", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--match", None, GSyn::Value, GEff::Safe, false),
    git_opt("--exclude", None, GSyn::Value, GEff::Safe, true),
    git_opt("--always", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--first-parent", None, GSyn::Bool, GEff::Safe, false),
];

const GIT_CAT_FILE_OPTS: &[GitOptDef] = &[
    git_opt("--textconv", None, GSyn::Bool, GEff::Dangerous, false),
    git_opt("--filters", None, GSyn::Bool, GEff::Dangerous, false),
    git_opt("", Some('t'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('s'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('e'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('p'), GSyn::Bool, GEff::Safe, false),
    git_opt("--allow-unknown-type", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--batch", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt(
        "--batch-check",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--batch-command", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--batch-all-objects", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--buffer", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--unordered", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--follow-symlinks", None, GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('z'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('Z'), GSyn::Bool, GEff::Safe, false),
    git_opt("--use-mailmap", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--mailmap", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--path", None, GSyn::Value, GEff::Safe, true),
];

const GIT_MERGE_BASE_OPTS: &[GitOptDef] = &[
    git_opt("--all", Some('a'), GSyn::Bool, GEff::Safe, false),
    git_opt("--octopus", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--independent", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--is-ancestor", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--fork-point", None, GSyn::Bool, GEff::Safe, false),
];

const GIT_BRANCH_OPTS: &[GitOptDef] = &[
    git_opt("--list", None, GSyn::Bool, GEff::BranchList, false),
    git_opt("--show-current", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--all", Some('a'), GSyn::Bool, GEff::Safe, false),
    git_opt("--remotes", Some('r'), GSyn::Bool, GEff::Safe, false),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, false),
    git_opt("--ignore-case", Some('i'), GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--color", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--column", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--abbrev", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--merged", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--no-merged", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--contains", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt(
        "--no-contains",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--points-at", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--sort", None, GSyn::Value, GEff::Safe, false),
    git_opt("--format", None, GSyn::Value, GEff::Safe, false),
    git_opt("--omit-empty", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--delete", Some('d'), GSyn::Bool, GEff::BranchMutate, false),
    git_opt("", Some('D'), GSyn::Bool, GEff::BranchMutate, false),
    git_opt("--move", Some('m'), GSyn::Bool, GEff::BranchMutate, false),
    git_opt("", Some('M'), GSyn::Bool, GEff::BranchMutate, false),
    git_opt("--copy", Some('c'), GSyn::Bool, GEff::BranchMutate, false),
    git_opt("", Some('C'), GSyn::Bool, GEff::BranchMutate, false),
    git_opt("--force", Some('f'), GSyn::Bool, GEff::BranchMutate, true),
    git_opt(
        "--track",
        Some('t'),
        GSyn::OptionalEquals,
        GEff::BranchMutate,
        true,
    ),
    git_opt(
        "--set-upstream-to",
        Some('u'),
        GSyn::Value,
        GEff::BranchMutate,
        false,
    ),
    git_opt(
        "--unset-upstream",
        None,
        GSyn::Bool,
        GEff::BranchMutate,
        false,
    ),
    git_opt(
        "--edit-description",
        None,
        GSyn::Bool,
        GEff::BranchMutate,
        false,
    ),
    git_opt(
        "--create-reflog",
        Some('l'),
        GSyn::Bool,
        GEff::BranchMutate,
        true,
    ),
    git_opt(
        "--recurse-submodules",
        None,
        GSyn::Bool,
        GEff::BranchMutate,
        true,
    ),
];

const GIT_ADD_OPTS: &[GitOptDef] = &[
    git_opt(
        "--pathspec-from-file",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("--pathspec-file-nul", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--edit", Some('e'), GSyn::Bool, GEff::Dangerous, false),
    git_opt("--dry-run", Some('n'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("--interactive", Some('i'), GSyn::Bool, GEff::Safe, true),
    git_opt("--patch", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("--update", Some('u'), GSyn::Bool, GEff::Safe, true),
    git_opt("--all", Some('A'), GSyn::Bool, GEff::Safe, true),
    git_opt("--ignore-removal", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--intent-to-add", Some('N'), GSyn::Bool, GEff::Safe, true),
    git_opt("--refresh", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--ignore-errors", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--ignore-missing", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--renormalize", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--sparse", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--chmod", None, GSyn::Value, GEff::Safe, true),
    git_opt("--unified", Some('U'), GSyn::Value, GEff::Safe, false),
    git_opt("--inter-hunk-context", None, GSyn::Value, GEff::Safe, false),
    git_opt("--auto-advance", None, GSyn::Bool, GEff::Safe, true),
];

const GIT_COMMIT_OPTS: &[GitOptDef] = &[
    git_opt("--file", Some('F'), GSyn::Value, GEff::ReadPath, true),
    git_opt("--template", Some('t'), GSyn::Value, GEff::ReadPath, true),
    git_opt(
        "--pathspec-from-file",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("--pathspec-file-nul", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--message", Some('m'), GSyn::Value, GEff::Safe, true),
    git_opt("--reuse-message", Some('C'), GSyn::Value, GEff::Safe, false),
    git_opt(
        "--reedit-message",
        Some('c'),
        GSyn::Value,
        GEff::Safe,
        false,
    ),
    git_opt("--fixup", None, GSyn::Value, GEff::Safe, false),
    git_opt("--squash", None, GSyn::Value, GEff::Safe, false),
    git_opt("--author", None, GSyn::Value, GEff::Safe, false),
    git_opt("--date", None, GSyn::Value, GEff::Safe, false),
    git_opt("--cleanup", None, GSyn::Value, GEff::Safe, false),
    git_opt("--trailer", None, GSyn::Value, GEff::Safe, false),
    git_opt(
        "--gpg-sign",
        Some('S'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt(
        "--untracked-files",
        Some('u'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--all", Some('a'), GSyn::Bool, GEff::Safe, true),
    git_opt("--patch", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("--interactive", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--reset-author", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--short", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--branch", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--porcelain", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--long", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--null", Some('z'), GSyn::Bool, GEff::Safe, true),
    git_opt("--edit", Some('e'), GSyn::Bool, GEff::Safe, true),
    git_opt("--amend", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--post-rewrite", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--include", Some('i'), GSyn::Bool, GEff::Safe, true),
    git_opt("--only", Some('o'), GSyn::Bool, GEff::Safe, true),
    git_opt("--status", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--dry-run", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--allow-empty", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--allow-empty-message", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--verify", None, GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('n'), GSyn::Bool, GEff::Safe, false),
    git_opt("--signoff", Some('s'), GSyn::Bool, GEff::Safe, true),
    git_opt("--ahead-behind", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--unified", Some('U'), GSyn::Value, GEff::Safe, false),
    git_opt("--inter-hunk-context", None, GSyn::Value, GEff::Safe, false),
];

const GIT_APPLY_OPTS: &[GitOptDef] = &[
    git_opt(
        "--build-fake-ancestor",
        None,
        GSyn::Value,
        GEff::WritePath,
        true,
    ),
    git_opt("--directory", None, GSyn::Value, GEff::WritePath, true),
    git_opt("--unsafe-paths", None, GSyn::Bool, GEff::Dangerous, true),
    git_opt("", Some('p'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('C'), GSyn::Value, GEff::Safe, false),
    git_opt("--exclude", None, GSyn::Value, GEff::Safe, false),
    git_opt("--include", None, GSyn::Value, GEff::Safe, false),
    git_opt("--whitespace", None, GSyn::Value, GEff::Safe, false),
    git_opt("--stat", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--numstat", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--summary", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--check", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--index", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--cached", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--intent-to-add", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--3way", Some('3'), GSyn::Bool, GEff::Safe, true),
    git_opt("--reverse", Some('R'), GSyn::Bool, GEff::Safe, true),
    git_opt("--reject", None, GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('z'), GSyn::Bool, GEff::Safe, false),
    git_opt("--unidiff-zero", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--apply", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--no-add", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--binary", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--ignore-space-change", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--ignore-whitespace", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--inaccurate-eof", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--recount", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--allow-empty", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--allow-overlap", None, GSyn::Bool, GEff::Safe, true),
];

const GIT_INIT_OPTS: &[GitOptDef] = &[
    git_opt("--template", None, GSyn::Value, GEff::ReadPath, true),
    git_opt(
        "--separate-git-dir",
        None,
        GSyn::Value,
        GEff::WritePath,
        true,
    ),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--bare", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--initial-branch", Some('b'), GSyn::Value, GEff::Safe, true),
    git_opt("--object-format", None, GSyn::Value, GEff::Safe, true),
    git_opt("--ref-format", None, GSyn::Value, GEff::Safe, true),
    git_opt("--shared", None, GSyn::OptionalEquals, GEff::Safe, true),
];

const GIT_RESET_OPTS: &[GitOptDef] = &[
    git_opt(
        "--pathspec-from-file",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("--pathspec-file-nul", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--soft", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--mixed", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--hard", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--merge", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--keep", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--patch", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("--intent-to-add", Some('N'), GSyn::Bool, GEff::Safe, true),
    git_opt("--refresh", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--recurse-submodules",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
];

const GIT_CLEAN_OPTS: &[GitOptDef] = &[
    git_opt("", Some('d'), GSyn::Bool, GEff::Safe, false),
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("--interactive", Some('i'), GSyn::Bool, GEff::Safe, true),
    git_opt("--dry-run", Some('n'), GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--exclude", Some('e'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('x'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('X'), GSyn::Bool, GEff::Safe, false),
];

const GIT_REBASE_OPTS: &[GitOptDef] = &[
    git_opt("--exec", Some('x'), GSyn::Value, GEff::Dangerous, true),
    git_opt("--onto", None, GSyn::Value, GEff::Safe, false),
    git_opt("--keep-base", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--root", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--interactive", Some('i'), GSyn::Bool, GEff::Safe, false),
    git_opt("--continue", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--abort", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--skip", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quit", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--edit-todo", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--show-current-patch", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--autostash", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--autosquash", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--rebase-merges",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--update-refs", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--stat", None, GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('n'), GSyn::Bool, GEff::Safe, false),
    git_opt("--verify", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--force-rebase", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("--fork-point", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--strategy", Some('s'), GSyn::Value, GEff::Safe, false),
    git_opt(
        "--strategy-option",
        Some('X'),
        GSyn::Value,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--gpg-sign",
        Some('S'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--signoff", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--committer-date-is-author-date",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--ignore-date", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--reset-author-date", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--reschedule-failed-exec",
        None,
        GSyn::Bool,
        GEff::Safe,
        true,
    ),
    git_opt("--reapply-cherry-picks", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--empty", None, GSyn::Value, GEff::Safe, false),
    git_opt("--apply", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--merge", Some('m'), GSyn::Bool, GEff::Safe, false),
];

const GIT_CHECKOUT_OPTS: &[GitOptDef] = &[
    git_opt(
        "--pathspec-from-file",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("--pathspec-file-nul", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('b'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('B'), GSyn::Value, GEff::Safe, false),
    git_opt("--orphan", None, GSyn::Value, GEff::Safe, false),
    git_opt("--track", Some('t'), GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("", Some('l'), GSyn::Bool, GEff::Safe, false),
    git_opt("--detach", Some('d'), GSyn::Bool, GEff::Safe, true),
    git_opt("--merge", Some('m'), GSyn::Bool, GEff::Safe, true),
    git_opt("--conflict", None, GSyn::Value, GEff::Safe, false),
    git_opt("--patch", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("--ours", Some('2'), GSyn::Bool, GEff::Safe, false),
    git_opt("--theirs", Some('3'), GSyn::Bool, GEff::Safe, false),
    git_opt("--guess", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--overlay", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--recurse-submodules",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--progress", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--ignore-other-worktrees",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--ignore-skip-worktree-bits",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--unified", Some('U'), GSyn::Value, GEff::Safe, false),
    git_opt("--inter-hunk-context", None, GSyn::Value, GEff::Safe, false),
];

const GIT_SWITCH_OPTS: &[GitOptDef] = &[
    git_opt("--create", Some('c'), GSyn::Value, GEff::Safe, false),
    git_opt("--force-create", Some('C'), GSyn::Value, GEff::Safe, false),
    git_opt("--detach", Some('d'), GSyn::Bool, GEff::Safe, true),
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("--discard-changes", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--merge", Some('m'), GSyn::Bool, GEff::Safe, true),
    git_opt("--conflict", None, GSyn::Value, GEff::Safe, false),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--progress", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--track", Some('t'), GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--guess", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--orphan", None, GSyn::Value, GEff::Safe, false),
    git_opt(
        "--ignore-other-worktrees",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--recurse-submodules",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
];

const GIT_MERGE_OPTS: &[GitOptDef] = &[
    git_opt("--file", Some('F'), GSyn::Value, GEff::ReadPath, false),
    git_opt("", Some('m'), GSyn::Value, GEff::Safe, false),
    git_opt("--edit", Some('e'), GSyn::Bool, GEff::Safe, true),
    git_opt("--commit", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--ff", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--ff-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--squash", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--stat", None, GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('n'), GSyn::Bool, GEff::Safe, false),
    git_opt("--log", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--signoff", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--strategy", Some('s'), GSyn::Value, GEff::Safe, false),
    git_opt(
        "--strategy-option",
        Some('X'),
        GSyn::Value,
        GEff::Safe,
        false,
    ),
    git_opt("--verify-signatures", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--summary", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--progress", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--autostash", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--allow-unrelated-histories",
        None,
        GSyn::Bool,
        GEff::Safe,
        true,
    ),
    git_opt(
        "--gpg-sign",
        Some('S'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--abort", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quit", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--continue", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--rerere-autoupdate", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--overwrite-ignore", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--into-name", None, GSyn::Value, GEff::Safe, false),
    git_opt("--verify", None, GSyn::Bool, GEff::Safe, true),
];

const GIT_CHERRY_PICK_OPTS: &[GitOptDef] = &[
    git_opt("--edit", Some('e'), GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('x'), GSyn::Bool, GEff::Safe, false),
    git_opt("--no-commit", Some('n'), GSyn::Bool, GEff::Safe, false),
    git_opt("--signoff", Some('s'), GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--gpg-sign",
        Some('S'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--mainline", Some('m'), GSyn::Value, GEff::Safe, false),
    git_opt("--ff", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--allow-empty", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--allow-empty-message", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--keep-redundant-commits",
        None,
        GSyn::Bool,
        GEff::Safe,
        true,
    ),
    git_opt("--strategy", None, GSyn::Value, GEff::Safe, false),
    git_opt(
        "--strategy-option",
        Some('X'),
        GSyn::Value,
        GEff::Safe,
        false,
    ),
    git_opt("--continue", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--skip", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--abort", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quit", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--rerere-autoupdate", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--cleanup", None, GSyn::Value, GEff::Safe, false),
];

const GIT_REVERT_OPTS: &[GitOptDef] = &[
    git_opt("--edit", Some('e'), GSyn::Bool, GEff::Safe, true),
    git_opt("--no-commit", Some('n'), GSyn::Bool, GEff::Safe, false),
    git_opt("--signoff", Some('s'), GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--gpg-sign",
        Some('S'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--mainline", Some('m'), GSyn::Value, GEff::Safe, false),
    git_opt("--strategy", None, GSyn::Value, GEff::Safe, false),
    git_opt(
        "--strategy-option",
        Some('X'),
        GSyn::Value,
        GEff::Safe,
        false,
    ),
    git_opt("--continue", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--skip", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--abort", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quit", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--rerere-autoupdate", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--cleanup", None, GSyn::Value, GEff::Safe, false),
    git_opt("--reference", None, GSyn::Bool, GEff::Safe, true),
];

const GIT_STASH_OPTS: &[GitOptDef] = &[
    git_opt(
        "--pathspec-from-file",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("--pathspec-file-nul", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--patch", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("--staged", Some('S'), GSyn::Bool, GEff::Safe, true),
    git_opt("--keep-index", Some('k'), GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--include-untracked",
        Some('u'),
        GSyn::Bool,
        GEff::Safe,
        true,
    ),
    git_opt("--only-untracked", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--all", Some('a'), GSyn::Bool, GEff::Safe, true),
    git_opt("--message", Some('m'), GSyn::Value, GEff::Safe, false),
    git_opt("--index", None, GSyn::Bool, GEff::Safe, true),
];

const GIT_RESTORE_OPTS: &[GitOptDef] = &[
    git_opt(
        "--pathspec-from-file",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("--pathspec-file-nul", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--source", Some('s'), GSyn::Value, GEff::Safe, false),
    git_opt("--patch", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("--worktree", Some('W'), GSyn::Bool, GEff::Safe, true),
    git_opt("--staged", Some('S'), GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--progress", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--ours", Some('2'), GSyn::Bool, GEff::Safe, false),
    git_opt("--theirs", Some('3'), GSyn::Bool, GEff::Safe, false),
    git_opt("--merge", Some('m'), GSyn::Bool, GEff::Safe, true),
    git_opt("--conflict", None, GSyn::Value, GEff::Safe, false),
    git_opt("--ignore-unmerged", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--ignore-skip-worktree-bits",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--recurse-submodules",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--overlay", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--unified", Some('U'), GSyn::Value, GEff::Safe, false),
    git_opt("--inter-hunk-context", None, GSyn::Value, GEff::Safe, false),
];

const GIT_AM_OPTS: &[GitOptDef] = &[
    git_opt("--directory", None, GSyn::Value, GEff::WritePath, true),
    git_opt("--exclude", None, GSyn::Value, GEff::Safe, true),
    git_opt("--include", None, GSyn::Value, GEff::Safe, true),
    git_opt("--3way", Some('3'), GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--signoff", Some('s'), GSyn::Bool, GEff::Safe, true),
    git_opt("--keep", Some('k'), GSyn::Bool, GEff::Safe, false),
    git_opt("--keep-non-patch", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--keep-cr", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--scissors", Some('c'), GSyn::Bool, GEff::Safe, true),
    git_opt("--continue", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--skip", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--abort", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quit", None, GSyn::Bool, GEff::Safe, false),
    git_opt(
        "--show-current-patch",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt(
        "--committer-date-is-author-date",
        None,
        GSyn::Bool,
        GEff::Safe,
        false,
    ),
    git_opt("--ignore-date", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--ignore-space-change", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--ignore-whitespace", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--whitespace", None, GSyn::Value, GEff::Safe, false),
    git_opt("", Some('C'), GSyn::Value, GEff::Safe, false),
    git_opt("", Some('p'), GSyn::Value, GEff::Safe, false),
    git_opt("--rerere-autoupdate", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--empty", None, GSyn::Value, GEff::Safe, false),
    git_opt(
        "--gpg-sign",
        Some('S'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
];

const GIT_RM_OPTS: &[GitOptDef] = &[
    git_opt(
        "--pathspec-from-file",
        None,
        GSyn::Value,
        GEff::ReadPath,
        true,
    ),
    git_opt("--pathspec-file-nul", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("--dry-run", Some('n'), GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('r'), GSyn::Bool, GEff::Safe, false),
    git_opt("--cached", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--ignore-unmatch", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--sparse", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
];

const GIT_MV_OPTS: &[GitOptDef] = &[
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("", Some('k'), GSyn::Bool, GEff::Safe, false),
    git_opt("--dry-run", Some('n'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
];

const GIT_TAG_OPTS: &[GitOptDef] = &[
    git_opt("--file", Some('F'), GSyn::Value, GEff::ReadPath, true),
    git_opt("--annotate", Some('a'), GSyn::Bool, GEff::Safe, true),
    git_opt("--sign", Some('s'), GSyn::Bool, GEff::Safe, true),
    git_opt("--local-user", Some('u'), GSyn::Value, GEff::Safe, false),
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("--delete", Some('d'), GSyn::Bool, GEff::Safe, false),
    git_opt("--verify", Some('v'), GSyn::Bool, GEff::Safe, false),
    git_opt("--list", Some('l'), GSyn::Bool, GEff::Safe, false),
    git_opt("", Some('n'), GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--message", Some('m'), GSyn::Value, GEff::Safe, false),
    git_opt("--edit", Some('e'), GSyn::Bool, GEff::Safe, true),
    git_opt("--cleanup", None, GSyn::Value, GEff::Safe, false),
    git_opt("--create-reflog", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--color", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--column", None, GSyn::OptionalEquals, GEff::Safe, true),
    git_opt("--contains", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt(
        "--no-contains",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        false,
    ),
    git_opt("--merged", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--no-merged", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--points-at", None, GSyn::OptionalEquals, GEff::Safe, false),
    git_opt("--sort", None, GSyn::Value, GEff::Safe, false),
    git_opt("--format", None, GSyn::Value, GEff::Safe, false),
    git_opt("--omit-empty", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--ignore-case", Some('i'), GSyn::Bool, GEff::Safe, false),
    git_opt("--trailer", None, GSyn::Value, GEff::Safe, false),
];

const GIT_LS_REMOTE_OPTS: &[GitOptDef] = &[
    git_opt("--heads", Some('h'), GSyn::Bool, GEff::Safe, false),
    git_opt("--tags", Some('t'), GSyn::Bool, GEff::Safe, false),
    git_opt("--refs", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--exit-code", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--get-url", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--symref", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--sort", None, GSyn::Value, GEff::Safe, false),
];

const GIT_FETCH_OPTS: &[GitOptDef] = &[
    git_opt("--all", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--prune", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("--prune-tags", Some('P'), GSyn::Bool, GEff::Safe, true),
    git_opt("--tags", Some('t'), GSyn::Bool, GEff::Safe, true),
    git_opt("--depth", None, GSyn::Value, GEff::Safe, false),
    git_opt("--unshallow", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt("--dry-run", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--atomic", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--jobs", Some('j'), GSyn::Value, GEff::Safe, false),
];

const GIT_PULL_OPTS: &[GitOptDef] = &[
    git_opt(
        "--rebase",
        Some('r'),
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--ff-only", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--ff", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--autostash", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--tags", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--depth", None, GSyn::Value, GEff::Safe, false),
    git_opt("--prune", Some('p'), GSyn::Bool, GEff::Safe, true),
    git_opt("--stat", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--commit", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--edit", Some('e'), GSyn::Bool, GEff::Safe, true),
];

const GIT_CLONE_OPTS: &[GitOptDef] = &[
    git_opt("--template", None, GSyn::Value, GEff::ReadPath, true),
    git_opt(
        "--separate-git-dir",
        None,
        GSyn::Value,
        GEff::WritePath,
        true,
    ),
    git_opt("--bare", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--mirror", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--depth", None, GSyn::Value, GEff::Safe, false),
    git_opt("--branch", Some('b'), GSyn::Value, GEff::Safe, false),
    git_opt("--origin", Some('o'), GSyn::Value, GEff::Safe, false),
    git_opt("--single-branch", None, GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--recurse-submodules",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--shallow-submodules", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--filter", None, GSyn::Value, GEff::Safe, false),
    git_opt("--sparse", None, GSyn::Bool, GEff::Safe, true),
];

const GIT_PUSH_OPTS: &[GitOptDef] = &[
    git_opt("--force", Some('f'), GSyn::Bool, GEff::Safe, true),
    git_opt(
        "--force-with-lease",
        None,
        GSyn::OptionalEquals,
        GEff::Safe,
        true,
    ),
    git_opt("--force-if-includes", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--set-upstream", Some('u'), GSyn::Bool, GEff::Safe, true),
    git_opt("--tags", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--delete", Some('d'), GSyn::Bool, GEff::Safe, true),
    git_opt("--dry-run", Some('n'), GSyn::Bool, GEff::Safe, true),
    git_opt("--quiet", Some('q'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verbose", Some('v'), GSyn::Bool, GEff::Safe, true),
    git_opt("--verify", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--all", None, GSyn::Bool, GEff::Safe, false),
    git_opt("--prune", None, GSyn::Bool, GEff::Safe, true),
    git_opt("--atomic", None, GSyn::Bool, GEff::Safe, true),
];

/// Return the authoritative closed-world option & positional specification for every built-in Git subcommand in `DEFAULT_CATALOG_KDL`.
fn git_subcommand_spec(subcmd: &str) -> Option<&'static GitSubcommandSpec> {
    static STATUS: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_STATUS_OPTS,
        positionals: GitPositionalMode::CheckExternalReads,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static DIFF: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_DIFF_OPTS,
        positionals: GitPositionalMode::DiffImplicitExternal,
        allow_numeric_short: false,
        allow_abbreviations: false,
    };
    static LOG_SHOW: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_LOG_SHOW_OPTS,
        positionals: GitPositionalMode::CheckExternalReads,
        allow_numeric_short: true,
        allow_abbreviations: false,
    };
    static GREP: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_GREP_OPTS,
        positionals: GitPositionalMode::GrepOperands,
        allow_numeric_short: true,
        allow_abbreviations: true,
    };
    static LS_FILES: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_LS_FILES_OPTS,
        positionals: GitPositionalMode::CheckExternalReads,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static BLAME: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_BLAME_OPTS,
        positionals: GitPositionalMode::CheckExternalReads,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static REV_LIST: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_REV_LIST_OPTS,
        positionals: GitPositionalMode::CheckExternalReads,
        allow_numeric_short: true,
        allow_abbreviations: false,
    };
    static SHORTLOG: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_SHORTLOG_OPTS,
        positionals: GitPositionalMode::CheckExternalReads,
        allow_numeric_short: true,
        allow_abbreviations: true,
    };
    static REV_PARSE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_REV_PARSE_OPTS,
        positionals: GitPositionalMode::RevParseOperands,
        allow_numeric_short: false,
        allow_abbreviations: false,
    };
    static LS_TREE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_LS_TREE_OPTS,
        positionals: GitPositionalMode::CheckExternalReads,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static DESCRIBE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_DESCRIBE_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static CAT_FILE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_CAT_FILE_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static MERGE_BASE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_MERGE_BASE_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static BRANCH: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_BRANCH_OPTS,
        positionals: GitPositionalMode::BranchOperands,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static ADD: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_ADD_OPTS,
        positionals: GitPositionalMode::CheckExternalWrites,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static COMMIT: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_COMMIT_OPTS,
        positionals: GitPositionalMode::CheckExternalWrites,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static APPLY: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_APPLY_OPTS,
        positionals: GitPositionalMode::AllReadPaths,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static INIT: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_INIT_OPTS,
        positionals: GitPositionalMode::FirstWritePath,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static RESET: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_RESET_OPTS,
        positionals: GitPositionalMode::CheckExternalWrites,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static CLEAN: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_CLEAN_OPTS,
        positionals: GitPositionalMode::CheckExternalWrites,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static REBASE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_REBASE_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static CHECKOUT: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_CHECKOUT_OPTS,
        positionals: GitPositionalMode::CheckExternalWrites,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static SWITCH: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_SWITCH_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static MERGE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_MERGE_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static CHERRY_PICK: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_CHERRY_PICK_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static REVERT: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_REVERT_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static STASH: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_STASH_OPTS,
        positionals: GitPositionalMode::CheckExternalWrites,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static RESTORE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_RESTORE_OPTS,
        positionals: GitPositionalMode::CheckExternalWrites,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static AM: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_AM_OPTS,
        positionals: GitPositionalMode::AllReadPaths,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static RM: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_RM_OPTS,
        positionals: GitPositionalMode::CheckExternalWrites,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static MV: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_MV_OPTS,
        positionals: GitPositionalMode::AllWritePaths,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static TAG: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_TAG_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static LS_REMOTE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_LS_REMOTE_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static FETCH: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_FETCH_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static PULL: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_PULL_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static CLONE: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_CLONE_OPTS,
        positionals: GitPositionalMode::CloneDest,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };
    static PUSH: GitSubcommandSpec = GitSubcommandSpec {
        options: GIT_PUSH_OPTS,
        positionals: GitPositionalMode::None,
        allow_numeric_short: false,
        allow_abbreviations: true,
    };

    match subcmd {
        "status" => Some(&STATUS),
        "diff" => Some(&DIFF),
        "log" | "show" => Some(&LOG_SHOW),
        "grep" => Some(&GREP),
        "ls-files" => Some(&LS_FILES),
        "blame" => Some(&BLAME),
        "rev-list" => Some(&REV_LIST),
        "shortlog" => Some(&SHORTLOG),
        "rev-parse" => Some(&REV_PARSE),
        "ls-tree" => Some(&LS_TREE),
        "describe" => Some(&DESCRIBE),
        "cat-file" => Some(&CAT_FILE),
        "merge-base" => Some(&MERGE_BASE),
        "branch" => Some(&BRANCH),
        "add" => Some(&ADD),
        "commit" => Some(&COMMIT),
        "apply" => Some(&APPLY),
        "init" => Some(&INIT),
        "reset" => Some(&RESET),
        "clean" => Some(&CLEAN),
        "rebase" => Some(&REBASE),
        "checkout" => Some(&CHECKOUT),
        "switch" => Some(&SWITCH),
        "merge" => Some(&MERGE),
        "cherry-pick" => Some(&CHERRY_PICK),
        "revert" => Some(&REVERT),
        "stash" => Some(&STASH),
        "restore" => Some(&RESTORE),
        "am" => Some(&AM),
        "rm" => Some(&RM),
        "mv" => Some(&MV),
        "tag" => Some(&TAG),
        "ls-remote" => Some(&LS_REMOTE),
        "fetch" => Some(&FETCH),
        "pull" => Some(&PULL),
        "clone" => Some(&CLONE),
        "push" => Some(&PUSH),
        _ => None,
    }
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
        if tok == UNKNOWN_SPREAD_ARG || tok == "<unknown>" || decode_glob_arg(tok).is_some() {
            return true;
        }
        if tok.starts_with("--") {
            if tok.contains('=') {
                i += 1;
            } else if value_flags.contains(tok) {
                if let Some(next) = tail.get(i + 1) {
                    if next == UNKNOWN_SPREAD_ARG || decode_glob_arg(next).is_some() {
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
                    if next == UNKNOWN_SPREAD_ARG || decode_glob_arg(next).is_some() {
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
                            if next == UNKNOWN_SPREAD_ARG || decode_glob_arg(next).is_some() {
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
    workspace_root: &str,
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
            } else if let Some(pat) = decode_glob_arg(tok) {
                if positional_tainted_from.is_none() {
                    positionals.push(if is_external_glob_pattern(pat, workspace_root) {
                        None
                    } else {
                        Some(pat)
                    });
                } else {
                    saw_tainted_non_flag = true;
                }
                positional_tainted_from.get_or_insert(positionals.len());
            } else if positional_tainted_from.is_none() {
                let clean = decode_tilde_arg(tok).unwrap_or(tok.as_str());
                positionals.push((clean != "<unknown>").then_some(clean));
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
        if tok == UNKNOWN_SPREAD_ARG || decode_glob_arg(tok).is_some() {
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
                        if next == "<unknown>"
                            || next == UNKNOWN_SPREAD_ARG
                            || decode_glob_arg(next).is_some()
                        {
                            unknown_flags.insert(tok.clone());
                            i += 2;
                        } else if !next.starts_with('-') || next == "-" {
                            flag_values
                                .entry(tok.clone())
                                .or_default()
                                .push(decode_tilde_arg(next).unwrap_or(next.as_str()).to_string());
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
                    if next == "<unknown>"
                        || next == UNKNOWN_SPREAD_ARG
                        || decode_glob_arg(next).is_some()
                    {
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
                            if next == "<unknown>"
                                || next == UNKNOWN_SPREAD_ARG
                                || decode_glob_arg(next).is_some()
                            {
                                unknown_flags.insert(flag);
                                consumed_next = true;
                            } else if !next.starts_with('-') || next == "-" {
                                flag_values.entry(flag).or_default().push(
                                    decode_tilde_arg(next).unwrap_or(next.as_str()).to_string(),
                                );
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
                positionals.push(Some(decode_tilde_arg(tok).unwrap_or(tok.as_str())));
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
    cmd "rev-parse" { nusage-effect "read" authority="workspace" reads="flag:--resolve-git-dir --git-path" }
    cmd "branch" { nusage-effect "read" authority="workspace" }
    cmd "rev-list" { nusage-effect "read" authority="workspace" writes="flag:--output" }
    cmd "ls-files" { nusage-effect "read" authority="workspace" reads="flag:-X,--exclude-from,--exclude-per-directory" }
    cmd "ls-tree" { nusage-effect "read" authority="workspace" }
    cmd "blame" { nusage-effect "read" authority="workspace" reads="flag:--ignore-revs-file,-S,--contents" writes="flag:--output" }
    cmd "shortlog" { nusage-effect "read" authority="workspace" writes="flag:--output" }
    cmd "describe" { nusage-effect "read" authority="workspace" }
    cmd "cat-file" { nusage-effect "read" authority="workspace" }
    cmd "merge-base" { nusage-effect "read" authority="workspace" }
    cmd "grep" { nusage-effect "read" authority="workspace" reads="flag:-f" }
    cmd "add" { nusage-effect "write" authority="workspace" reads="flag:--pathspec-from-file" }
    cmd "commit" { nusage-effect "write" authority="workspace" reads="flag:-F,--file,-t,--template,--pathspec-from-file" }
    cmd "reset" { nusage-effect "write" authority="workspace" reads="flag:--pathspec-from-file" }
    cmd "clean" { nusage-effect "write" authority="workspace" }
    cmd "rebase" { nusage-effect "write" authority="workspace" }
    cmd "checkout" { nusage-effect "write" authority="workspace" reads="flag:--pathspec-from-file" }
    cmd "switch" { nusage-effect "write" authority="workspace" }
    cmd "merge" { nusage-effect "write" authority="workspace" reads="flag:-F,--file" }
    cmd "cherry-pick" { nusage-effect "write" authority="workspace" }
    cmd "revert" { nusage-effect "write" authority="workspace" }
    cmd "stash" { nusage-effect "write" authority="workspace" reads="flag:--pathspec-from-file" }
    cmd "restore" { nusage-effect "write" authority="workspace" reads="flag:--pathspec-from-file" }
    cmd "apply" { nusage-effect "write" authority="workspace" reads="arg:0.." writes="flag:--build-fake-ancestor,--directory" }
    cmd "am" { nusage-effect "write" authority="workspace" reads="arg:0.." writes="flag:--directory" }
    cmd "init" { nusage-effect "write" authority="workspace" reads="flag:--template" writes="arg:0,flag:--separate-git-dir" }
    cmd "rm" { nusage-effect "write" authority="workspace" reads="flag:--pathspec-from-file" }
    cmd "mv" { nusage-effect "write" authority="workspace" writes="arg:0.." }
    cmd "tag" { nusage-effect "write" authority="workspace" reads="flag:-F,--file" }
    cmd "ls-remote" { nusage-effect "observe" authority="network" }
    cmd "fetch" { nusage-effect "observe" authority="network" }
    cmd "pull" { nusage-effect "mutate" authority="network" }
    cmd "clone" { nusage-effect "mutate" authority="network" reads="flag:--template" writes="arg:1,flag:--separate-git-dir" }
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

        // Non-ASCII short options never panic on UTF-8 char boundaries and fail closed on Git.
        let non_ascii = cat.resolve_in("git", &s(&["diff", "-é"]), "/repo");
        assert_eq!(non_ascii.kind, EffectKind::Unknown);
        let non_ascii_val = cat.resolve_in("git", &s(&["diff", "-é/tmp/x"]), "/repo");
        assert_eq!(non_ascii_val.kind, EffectKind::Unknown);
        let non_ascii_mergiraf = cat.resolve_in(
            "mergiraf",
            &s(&["merge", "-é", "a.toml", "b.toml", "c.toml"]),
            "/repo",
        );
        assert_eq!(non_ascii_mergiraf.kind, EffectKind::Observe);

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

        // `diff` and `log` use custom parsers (`diff_opt_parse` / `setup_revisions`) that reject
        // long-option abbreviations in Git 2.56.1, so abbreviated flags fail closed (`Unknown`);
        // `blame` uses `parse-options` for `--ignore-revs-file` and `--contents`, so unique
        // abbreviations resolve directly to external-fs reads (`Observe`).
        for (args, expected_kind) in [
            (&["diff", "--outp=/tmp/patch"][..], EffectKind::Unknown),
            (&["diff", "--outp", "/tmp/patch"][..], EffectKind::Unknown),
            (
                &["diff", "--no-ind", "/etc/hosts", "/dev/null"][..],
                EffectKind::Unknown,
            ),
            (&["log", "--outp=/tmp/log"][..], EffectKind::Unknown),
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

                    // Blocker 1: ALL 5 multi-value flag forms + positional-before-subcommand
                    // (with and without flags) MUST keep scanning past unmatched positionals and
                    // preserve the raw GraphQL `Unknown`/`network` floor in BOTH spec load orders!
                    for prec_args in [
                        &["--pair=one", "two", "mutation { deleteAll }", "a", "query"][..],
                        &["-p=one", "two", "mutation { deleteAll }", "a", "query"][..],
                        &["-pone", "two", "mutation { deleteAll }", "a", "query"][..],
                        &[
                            "--pair",
                            "one",
                            "two",
                            "mutation { deleteAll }",
                            "a",
                            "query",
                        ][..],
                        &["-p", "one", "two", "mutation { deleteAll }", "a", "query"][..],
                        &["mutation { deleteAll }", "a", "query"][..],
                        &["mutation { deleteAll }", "--pair=one", "two", "a", "query"][..],
                    ] {
                        let res = cat.resolve("gql", &s(prec_args));
                        assert_eq!(
                            res.kind,
                            EffectKind::Unknown,
                            "{spec_name}/{order_name}: gql {prec_args:?} -> {res:?}"
                        );
                        assert_eq!(
                            res.authority, "network",
                            "{spec_name}/{order_name}: gql {prec_args:?} -> {res:?}"
                        );
                        assert_eq!(
                            res.matched_key.as_deref(),
                            Some("gql admin query"),
                            "{spec_name}/{order_name}: gql {prec_args:?} -> {res:?}"
                        );
                    }
                }
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_subcommands_chains_sigils_external_subcommands_and_views_preserve_effect_floor() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-catalog-default-subcmd-gql-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let gql_default = dir.join("gql-default.usage.kdl");
        fs::write(
            &gql_default,
            r#"
bin "gql"
default_subcommand "admin"
default_subcommand_flags #true
flag "-v --verbose" global=#true
view "gql-admin" root="admin"
cmd "viewer" {}
cmd "admin" {
    alias "a"
    flag "-f --force"
    cmd "safe" effect="read"
    cmd "query" {
        arg "<query>"
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql-default.graphql.kdl"),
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

        let weak_view_root = dir.join("gql-admin-root.usage.kdl");
        fs::write(
            &weak_view_root,
            "bin \"gql-admin\"\nnusage-effect \"read\" authority=\"workspace\"\n",
        )
        .unwrap();

        // 1. Blocker 2: `default_subcommand "admin"` resolves `^gql query "mutation { deleteAll }"`
        //    (and with interleaved global & default-subcommand flags) to `gql admin query`
        //    (`Unknown`/`network`) in BOTH spec load orders!
        for (label, order) in [
            (
                "default_then_root",
                [&gql_default, &weak_root, &weak_view_root],
            ),
            (
                "root_then_default",
                [&weak_root, &weak_view_root, &gql_default],
            ),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            for args in [
                &["query", "mutation { deleteAll }"][..],
                &["--verbose", "query", "mutation { deleteAll }"][..],
                &["-v", "query", "mutation { deleteAll }"][..],
                &["--force", "query", "mutation { deleteAll }"][..],
                &["-f", "query", "mutation { deleteAll }"][..],
                &["--verbose", "--force", "query", "mutation { deleteAll }"][..],
                &["a", "query", "mutation { deleteAll }"][..],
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

            // Explicit sibling subcommand still resolves accurately without falling through.
            let viewer = cat.resolve("gql", &s(&["viewer"]));
            assert_eq!(viewer.kind, EffectKind::Observe, "{label}: {viewer:?}");
            assert_eq!(viewer.matched_key.as_deref(), Some("gql viewer"));

            // Promoted `view "gql-admin" root="admin"` also inherits raw GraphQL floor.
            let view_res = cat.resolve("gql-admin", &s(&["query", "mutation { deleteAll }"]));
            assert_eq!(view_res.kind, EffectKind::Unknown, "{label}: {view_res:?}");
            assert_eq!(view_res.authority, "network", "{label}: {view_res:?}");

            // Chained nested `default_subcommand` (`gql -> admin -> query`) resolves directly
            // with non-matching args, empty args, flag-only args, AND `--`!
            cat.insert_default_subcommand(&["gql", "admin"], "query");
            for args in [
                &["mutation { deleteAll }"][..],
                &["--verbose", "mutation { deleteAll }"][..],
                &[][..],
                &["--verbose"][..],
                &["--", "mutation { deleteAll }"][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}/chained: gql {args:?} -> {res:?}"
                );
                assert_eq!(
                    res.authority, "network",
                    "{label}/chained: gql {args:?} -> {res:?}"
                );
                assert_eq!(
                    res.matched_key.as_deref(),
                    Some("gql admin query"),
                    "{label}/chained: gql {args:?} -> {res:?}"
                );
            }

            // Cycle guard: cyclic default subcommands terminate cleanly.
            cat.insert_default_subcommand(&["gql", "admin", "query"], "admin");
            let cyclic = cat.resolve("gql", &s(&["anything"]));
            assert_eq!(cyclic.kind, EffectKind::Unknown, "{label}/cyclic");
        }

        // 2. Multiple specs declaring DIFFERENT `default_subcommand`s fail closed / take worst-case join.
        let other_default = dir.join("gql-other-default.usage.kdl");
        fs::write(
            &other_default,
            "bin \"gql\"\ndefault_subcommand \"viewer\"\ncmd \"viewer\" effect=\"read\"\n",
        )
        .unwrap();
        for (label, order) in [
            (
                "admin_then_viewer",
                [&gql_default, &other_default, &weak_root],
            ),
            (
                "viewer_then_admin",
                [&other_default, &weak_root, &gql_default],
            ),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            let res = cat.resolve("gql", &s(&["query", "mutation { deleteAll }"]));
            assert_eq!(res.kind, EffectKind::Unknown, "{label}: {res:?}");
            assert_eq!(res.authority, "network", "{label}: {res:?}");
        }

        // 3. `sigil` positional args and `external_subcommand #true` preserve soundness.
        let gql_sigil_ext = dir.join("gql-sigil-ext.usage.kdl");
        fs::write(
            &gql_sigil_ext,
            r#"
bin "gql-sigil"
external_subcommand #true
arg "[env]" sigil="@"
cmd "admin" {
    alias "a"
    cmd "query" { arg "<query>" }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql-sigil-ext.graphql.kdl"),
            "endpoint \"https://api.example.com/graphql\"\ncmd \"admin query\" raw=#true {\n    query_arg \"query\"\n}\n",
        )
        .unwrap();
        let weak_sigil = dir.join("gql-sigil-weak.usage.kdl");
        fs::write(
            &weak_sigil,
            "bin \"gql-sigil\"\nnusage-effect \"read\" authority=\"workspace\"\n",
        )
        .unwrap();
        let mut cat_sigil = EffectCatalog::with_defaults();
        cat_sigil.load_spec_file(&weak_sigil).unwrap();
        cat_sigil.load_spec_file(&gql_sigil_ext).unwrap();
        let sigil_res = cat_sigil.resolve(
            "gql-sigil",
            &s(&["@prod", "a", "query", "mutation { deleteAll }"]),
        );
        assert_eq!(sigil_res.kind, EffectKind::Unknown, "{sigil_res:?}");
        assert_eq!(sigil_res.authority, "network", "{sigil_res:?}");
        let ext_res = cat_sigil.resolve("gql-sigil", &s(&["arbitrary-plugin", "--danger"]));
        assert_eq!(ext_res.kind, EffectKind::Unknown, "{ext_res:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn closed_world_git_scanner_blocks_option_terminator_spoofing_dynamic_flags_and_external_paths()
    {
        let cat = EffectCatalog::with_defaults();

        // Meta-check: EVERY built-in `git <subcmd>` in `DEFAULT_CATALOG_KDL` MUST have a
        // closed-world `GitSubcommandSpec` entry so no subcommand can slip past validation.
        let builtin_git_subcmds: Vec<String> = cat
            .entries
            .keys()
            .filter(|p| p.words().len() == 2 && p.words()[0] == "git")
            .map(|p| p.words()[1].clone())
            .collect();
        assert!(
            builtin_git_subcmds.len() >= 35,
            "expected all builtin git subcommands, found {}",
            builtin_git_subcmds.len()
        );
        for sub in &builtin_git_subcmds {
            assert!(
                git_subcommand_spec(sub).is_some(),
                "built-in `git {sub}` is missing from closed-world `git_subcommand_spec`"
            );
        }

        // Blocker 3: `git grep` MUST consume values for `-e`, `-f`, `-A`, `-B`, `-C`, `--threads`,
        // etc. BEFORE recognizing `--` as the end-of-options terminator.
        for args in [
            &["grep", "-e", "--", "-Otrue", "--", "mise.toml"][..],
            &["grep", "-e--", "-Otrue", "--", "mise.toml"][..],
            &["grep", "-ie", "--", "-Otrue", "--", "mise.toml"][..],
            &[
                "grep",
                "-e",
                "--",
                "--open-files-in-pager=true",
                "--",
                "mise.toml",
            ][..],
            &["grep", "-e", "--", "--open=true", "--", "mise.toml"][..],
            &["grep", "-e", "--", "--open", "--", "mise.toml"][..],
            &["grep", "-C", "--", "-Otrue", "--", "mise.toml"][..],
            &["grep", "--threads", "--", "-Otrue", "--", "mise.toml"][..],
            &["grep", "-e", "--", "--file=/etc/hosts", "--", "mise.toml"][..],
            &["grep", "--textconv", "-e", "pat", "--", "mise.toml"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
        }

        for args in [
            &["grep", "-e", "--", "-f", "/etc/hosts", "--", "mise.toml"][..],
            &["grep", "-e", "--", "-f/etc/hosts", "--", "mise.toml"][..],
            &["grep", "-e", "--", "-if", "/etc/hosts", "--", "mise.toml"][..],
            &["grep", "-e", "--", "-if/etc/hosts", "--", "mise.toml"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Observe, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            assert!(
                res.reads.contains(&"/etc/hosts".to_string()),
                "git {args:?}: expected `/etc/hosts` in {:?}",
                res.reads
            );
        }

        // Safe `git grep` forms (including `-e -Otrue` searching for literal `-Otrue` and
        // `--no-open-files-in-pager`) remain workspace reads.
        for args in [
            &["grep", "-e", "pattern", "--", "Cargo.toml"][..],
            &[
                "grep",
                "-n",
                "-i",
                "-C",
                "2",
                "-e",
                "pattern",
                "--",
                "Cargo.toml",
            ][..],
            &["grep", "-e", "-Otrue", "--", "mise.toml"][..],
            &[
                "grep",
                "--no-open-files-in-pager",
                "-e",
                "pat",
                "--",
                "mise.toml",
            ][..],
            &["grep", "/etc/hosts", "--", "Cargo.toml"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Read, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "git {args:?}: {res:?}");
        }

        // Blocker 4: dynamic args or spreads BEFORE genuine `--` escalate to `Unknown` on EVERY
        // Git subcommand (including read-only ones without write selectors), while a dynamic arg
        // strictly AFTER genuine `--` on `git grep` stays an external-fs path read (`Observe`).
        for args in [
            &["grep", "<unknown>", "-e", "pattern", "--", "Cargo.toml"][..],
            &["grep", UNKNOWN_SPREAD_ARG, "--", "Cargo.toml"][..],
            &["grep", "-e", UNKNOWN_SPREAD_ARG, "--", "Cargo.toml"][..],
            &["status", "<unknown>"][..],
            &["ls-files", "<unknown>"][..],
            &["add", "<unknown>"][..],
            &["commit", "<unknown>"][..],
            &["apply", "<unknown>"][..],
            &["blame", "<unknown>", "Cargo.toml"][..],
            &["rev-list", "<unknown>"][..],
            &["shortlog", "<unknown>"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
        }

        let grep_after_dd_dyn = cat.resolve_in(
            "git",
            &s(&["grep", "-e", "pattern", "--", "<unknown>"]),
            "/repo",
        );
        assert_eq!(grep_after_dd_dyn.kind, EffectKind::Observe);
        assert_eq!(grep_after_dd_dyn.authority, "external-fs");

        // Blocker 5: ALL 6 newly-audited external path reproducers + abbreviated forms +
        // value-before-`--` + dangerous/unrecognized flags on Git subcommands!
        for (args, expected_kind, expected_read, expected_write) in [
            (
                &["ls-files", "--exclude-from=/etc/hosts", "--", "Cargo.toml"][..],
                EffectKind::Observe,
                Some("/etc/hosts"),
                None,
            ),
            (
                &["ls-files", "--exclude-fr=/etc/hosts", "--", "Cargo.toml"][..],
                EffectKind::Observe,
                Some("/etc/hosts"),
                None,
            ),
            (
                &["ls-files", "-X", "/etc/hosts", "--", "Cargo.toml"][..],
                EffectKind::Observe,
                Some("/etc/hosts"),
                None,
            ),
            (
                &[
                    "ls-files",
                    "-x",
                    "--",
                    "-X",
                    "/etc/hosts",
                    "--",
                    "Cargo.toml",
                ][..],
                EffectKind::Observe,
                Some("/etc/hosts"),
                None,
            ),
            (
                &["add", "--pathspec-from-file=/tmp/list"][..],
                EffectKind::Mutate,
                Some("/tmp/list"),
                None,
            ),
            (
                &["add", "--pathspec-from-f=/tmp/list"][..],
                EffectKind::Mutate,
                Some("/tmp/list"),
                None,
            ),
            (
                &["commit", "-F", "/tmp/msg"][..],
                EffectKind::Mutate,
                Some("/tmp/msg"),
                None,
            ),
            (
                &["commit", "--file=/tmp/msg"][..],
                EffectKind::Mutate,
                Some("/tmp/msg"),
                None,
            ),
            (
                &["commit", "--fil=/tmp/msg"][..],
                EffectKind::Mutate,
                Some("/tmp/msg"),
                None,
            ),
            (
                &["commit", "-m", "--", "-F", "/tmp/msg"][..],
                EffectKind::Mutate,
                Some("/tmp/msg"),
                None,
            ),
            (
                &["commit", "-t", "/tmp/tpl"][..],
                EffectKind::Mutate,
                Some("/tmp/tpl"),
                None,
            ),
            (
                &["commit", "--pathspec-from-f=/tmp/list"][..],
                EffectKind::Mutate,
                Some("/tmp/list"),
                None,
            ),
            (
                &["apply", "/tmp/patch"][..],
                EffectKind::Mutate,
                Some("/tmp/patch"),
                None,
            ),
            (
                &["apply", "--", "/tmp/patch"][..],
                EffectKind::Mutate,
                Some("/tmp/patch"),
                None,
            ),
            (
                &["apply", "--build-fake-ancestor=/tmp/index", "local.patch"][..],
                EffectKind::Mutate,
                Some("local.patch"),
                Some("/tmp/index"),
            ),
            (
                &["apply", "--build-fake-anc=/tmp/index", "local.patch"][..],
                EffectKind::Mutate,
                Some("local.patch"),
                Some("/tmp/index"),
            ),
            (
                &["apply", "--directory=/tmp/out", "local.patch"][..],
                EffectKind::Mutate,
                Some("local.patch"),
                Some("/tmp/out"),
            ),
            (
                &["diff", "-S", "--", "--output=/tmp/patch"][..],
                EffectKind::Mutate,
                None,
                Some("/tmp/patch"),
            ),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, expected_kind, "git {args:?}: {res:?}");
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
        }

        // Workspace-local forms remain `workspace`.
        assert_eq!(
            cat.resolve_in(
                "git",
                &s(&["ls-files", "-x", "*.bak", "--", "Cargo.toml"]),
                "/repo"
            )
            .kind,
            EffectKind::Read
        );
        assert_eq!(
            cat.resolve_in(
                "git",
                &s(&["add", "--pathspec-from-file=files.txt"]),
                "/repo"
            )
            .authority,
            "workspace"
        );
        assert_eq!(
            cat.resolve_in("git", &s(&["commit", "-m", "msg"]), "/repo")
                .authority,
            "workspace"
        );
        assert_eq!(
            cat.resolve_in("git", &s(&["apply", "local.patch"]), "/repo")
                .authority,
            "workspace"
        );

        // Unrecognized, ambiguous, and dangerous options fail closed (`Unknown`) across ALL Git subcommands.
        for args in [
            &["ls-files", "--exclude-=/etc/hosts"][..],
            &["ls-files", "--bogus-flag"][..],
            &["add", "--bogus-flag"][..],
            &["commit", "--fi=/tmp/msg"][..],
            &["commit", "--bogus-flag"][..],
            &["apply", "--unsafe-paths", "local.patch"][..],
            &["apply", "--bogus-flag", "local.patch"][..],
            &["diff", "--ext-diff", "HEAD~", "HEAD"][..],
            &["diff", "--textconv", "HEAD~", "HEAD"][..],
            &["rebase", "--exec", "true", "HEAD~1"][..],
            &["status", "--bogus-flag"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
        }
    }

    #[test]
    fn competing_direct_command_never_masks_raw_graphql_default_route() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-catalog-competing-default-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let spec_default = dir.join("gql-default.usage.kdl");
        fs::write(
            &spec_default,
            r#"
bin "gql"
default_subcommand "admin"
default_subcommand_flags #true
cmd "viewer" effect="read"
cmd "admin" {
    flag "--raw-mode"
    cmd "query" {
        arg "<query>"
    }
}
"#,
        )
        .unwrap();
        fs::write(
            dir.join("gql-default.graphql.kdl"),
            r#"
endpoint "https://api.example.com/graphql"
cmd "admin query" raw=#true {
    query_arg "query"
}
"#,
        )
        .unwrap();

        let spec_direct = dir.join("gql-direct-query.usage.kdl");
        fs::write(
            &spec_direct,
            r#"
bin "gql"
flag "--raw-mode <val>" global=#true
cmd "query" effect="read" {
    arg "<query>"
}
"#,
        )
        .unwrap();

        let spec_alias = dir.join("gql-alias-query.usage.kdl");
        fs::write(
            &spec_alias,
            r#"
bin "gql"
cmd "read-op" effect="read" {
    alias "query"
    arg "<query>"
}
"#,
        )
        .unwrap();

        for (label, order) in [
            ("default_then_direct", [&spec_default, &spec_direct]),
            ("direct_then_default", [&spec_direct, &spec_default]),
            ("default_then_alias", [&spec_default, &spec_alias]),
            ("alias_then_default", [&spec_alias, &spec_default]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            let res = cat.resolve("gql", &s(&["query", "mutation { deleteAll }"]));
            assert_eq!(
                res.kind,
                EffectKind::Unknown,
                "{label}: competing read command must NOT mask raw GraphQL default route: {res:?}"
            );
            assert_eq!(res.authority, "network", "{label}: {res:?}");

            // Declared sibling `viewer` inside the same spec as `default_subcommand "admin"`
            // still resolves cleanly to `viewer` without spurious escalation.
            let viewer = cat.resolve("gql", &s(&["viewer"]));
            assert_eq!(viewer.kind, EffectKind::Observe, "{label}: {viewer:?}");
            assert_eq!(viewer.matched_key.as_deref(), Some("gql viewer"));
        }

        // Cross-spec flag shadowing on `default_subcommand_flags`: spec_direct declares
        // `--raw-mode <val>` on root, while spec_default only declares `--raw-mode` (bool) on
        // `admin`; `--raw-mode query "mutation { deleteAll }"` must still reach `admin query`.
        for (label, order) in [
            ("flag_default_then_direct", [&spec_default, &spec_direct]),
            ("flag_direct_then_default", [&spec_direct, &spec_default]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            let res = cat.resolve(
                "gql",
                &s(&["--raw-mode", "query", "mutation { deleteAll }"]),
            );
            assert_eq!(res.kind, EffectKind::Unknown, "{label}: {res:?}");
            assert_eq!(res.authority, "network", "{label}: {res:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_subcommands_never_inherit_read_only_parent_effect() {
        let dir =
            std::env::temp_dir().join(format!("nusage-catalog-ext-subcmd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let with_prec = dir.join("gql-ext-prec.usage.kdl");
        fs::write(
            &with_prec,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    external_subcommand #true
    subcommand_precedence_over_arg #true
    cmd "viewer" effect="read"
}
"#,
        )
        .unwrap();

        let without_prec = dir.join("gql-ext-plain.usage.kdl");
        fs::write(
            &without_prec,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    external_subcommand #true
    cmd "viewer" effect="read"
}
"#,
        )
        .unwrap();

        for (label, spec_path) in [
            ("with_subcommand_precedence", &with_prec),
            ("without_subcommand_precedence", &without_prec),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            cat.load_spec_file(spec_path).unwrap();

            for args in [
                vec![
                    "plugin".into(),
                    "arbitrary-plugin".into(),
                    "--danger".into(),
                ],
                vec!["plugin".into(), "<unknown>".into()],
                vec!["plugin".into(), UNKNOWN_SPREAD_ARG.into()],
                vec!["plugin".into(), "--danger".into()],
                vec!["plugin".into(), "--".into(), "arbitrary-plugin".into()],
                vec!["plugin".into(), encode_glob_arg("*plugin")],
            ] {
                let res = cat.resolve("gql", &args);
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}: gql {args:?} must escalate to Unknown, got {res:?}"
                );
            }

            // Known read-only child `gql plugin viewer` still preserves `read/workspace`.
            let viewer = cat.resolve("gql", &s(&["plugin", "viewer"]));
            assert_eq!(viewer.kind, EffectKind::Read, "{label}: {viewer:?}");
            assert_eq!(viewer.authority, "workspace", "{label}: {viewer:?}");
        }

        // Competing spec adding `cmd "viewer" effect="read"` must not mask external dispatch from
        // another spec whose `plugin` did not declare `viewer`.
        let ext_only = dir.join("gql-ext-only.usage.kdl");
        fs::write(
            &ext_only,
            "bin \"gql\"\ncmd \"plugin\" effect=\"read\" {\n    external_subcommand #true\n}\n",
        )
        .unwrap();
        let viewer_only = dir.join("gql-viewer-only.usage.kdl");
        fs::write(
            &viewer_only,
            "bin \"gql\"\ncmd \"plugin\" {\n    cmd \"viewer\" effect=\"read\"\n}\n",
        )
        .unwrap();
        for (label, order) in [
            ("ext_then_viewer", [&ext_only, &viewer_only]),
            ("viewer_then_ext", [&viewer_only, &ext_only]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            let res = cat.resolve("gql", &s(&["plugin", "viewer"]));
            assert_eq!(res.kind, EffectKind::Unknown, "{label}: {res:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_blame_reverse_and_equals_only_git_options_never_swallow_following_flags() {
        let cat = EffectCatalog::with_defaults();

        // Blocker 4: `git blame --reverse` is a boolean switch, never swallowing `-S`,
        // `--ignore-revs-file`, or a dynamic option token.
        for (args, expected_read) in [
            (
                &[
                    "blame",
                    "--reverse",
                    "-S/etc/hosts",
                    "HEAD~..HEAD",
                    "--",
                    "mise.toml",
                ][..],
                "/etc/hosts",
            ),
            (
                &[
                    "blame",
                    "--reverse",
                    "--ignore-revs-file=/etc/hosts",
                    "HEAD~..HEAD",
                    "--",
                    "mise.toml",
                ][..],
                "/etc/hosts",
            ),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Observe, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            assert!(
                res.reads.contains(&expected_read.to_string()),
                "git {args:?}: expected read `{expected_read}`, got {:?}",
                res.reads
            );
        }
        let blame_dyn = cat.resolve_in(
            "git",
            &s(&[
                "blame",
                "--reverse",
                "<unknown>",
                "HEAD~..HEAD",
                "--",
                "mise.toml",
            ]),
            "/repo",
        );
        assert_eq!(blame_dyn.kind, EffectKind::Unknown, "{blame_dyn:?}");
        let blame_safe = cat.resolve_in(
            "git",
            &s(&["blame", "--reverse", "HEAD~..HEAD", "--", "mise.toml"]),
            "/repo",
        );
        assert_eq!(blame_safe.kind, EffectKind::Read, "{blame_safe:?}");
        assert_eq!(blame_safe.authority, "workspace", "{blame_safe:?}");

        // Blocker 5: `git rev-parse` equals-only flags (`--since=`, `--glob=`, `--exclude=`, etc.)
        // NEVER consume a detached `--resolve-git-dir` token.
        for opt in [
            "--since",
            "--after",
            "--before",
            "--until",
            "--glob",
            "--exclude",
            "--exclude-hidden",
            "--disambiguate",
            "--path-format",
        ] {
            let res = cat.resolve_in(
                "git",
                &s(&["rev-parse", opt, "--resolve-git-dir", "/etc/hosts"]),
                "/repo",
            );
            assert_eq!(res.kind, EffectKind::Unknown, "rev-parse {opt}: {res:?}");
            assert_eq!(res.authority, "external-fs", "rev-parse {opt}: {res:?}");
            assert!(
                res.reads.contains(&"/etc/hosts".to_string()),
                "rev-parse {opt}: expected `/etc/hosts` read, got {:?}",
                res.reads
            );
        }

        // Valid `=`-attached forms stay `Read`/`workspace`.
        for args in [
            &["rev-parse", "--since=yesterday", "HEAD"][..],
            &["rev-parse", "--glob=refs/heads/*"][..],
            &["rev-parse", "--path-format=absolute", "--show-toplevel"][..],
            &["log", "--format=%H", "-1"][..],
            &["show", "--format=%H", "HEAD"][..],
            &[
                "rev-list",
                "--min-parents=1",
                "--filter=blob:none",
                "-1",
                "HEAD",
            ][..],
            &["shortlog", "--format=%s", "-1", "HEAD"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Read, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "git {args:?}: {res:?}");
        }

        // Audited equals-only flags on `log`, `show`, `rev-list`, and `shortlog` also never
        // swallow a detached `--output=/tmp/evil`.
        for args in [
            &["log", "--format", "--output=/tmp/evil", "-1"][..],
            &["show", "--format", "--output=/tmp/evil", "HEAD"][..],
            &["rev-list", "--format", "--output=/tmp/evil", "-1", "HEAD"][..],
            &[
                "rev-list",
                "--min-parents",
                "--output=/tmp/evil",
                "-1",
                "HEAD",
            ][..],
            &[
                "rev-list",
                "--max-parents",
                "--output=/tmp/evil",
                "-1",
                "HEAD",
            ][..],
            &["rev-list", "--missing", "--output=/tmp/evil", "-1", "HEAD"][..],
            &["rev-list", "--filter", "--output=/tmp/evil", "-1", "HEAD"][..],
            &["shortlog", "--format", "--output=/tmp/evil", "-1", "HEAD"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
            assert!(
                res.writes.contains(&"/tmp/evil".to_string()),
                "git {args:?}: expected `/tmp/evil` write, got {:?}",
                res.writes
            );
        }

        // Blocker 3 catalog-level checks: expanding globs before `--` escalate to `Unknown`,
        // while after `--` workspace globs stay `workspace` and escaping globs escalate.
        for args in [
            vec![
                "grep".into(),
                "-e".into(),
                "--".into(),
                encode_glob_arg("*true"),
                "--".into(),
                "mise.toml".into(),
            ],
            vec![
                "grep".into(),
                "-e".into(),
                encode_glob_arg("*true"),
                "--".into(),
                "mise.toml".into(),
            ],
        ] {
            let res = cat.resolve_in("git", &args, "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
        }
        let ls_local_glob = cat.resolve_in(
            "git",
            &["ls-files".into(), "--".into(), encode_glob_arg("*.toml")],
            "/repo",
        );
        assert_eq!(ls_local_glob.kind, EffectKind::Read, "{ls_local_glob:?}");
        assert_eq!(ls_local_glob.authority, "workspace", "{ls_local_glob:?}");

        for pat in ["../*.toml", "/*.toml", "~/*.toml", ".[.]/*"] {
            let res = cat.resolve_in(
                "git",
                &["ls-files".into(), "--".into(), encode_glob_arg(pat)],
                "/repo",
            );
            assert_eq!(res.kind, EffectKind::Observe, "glob `{pat}`: {res:?}");
            assert_eq!(res.authority, "external-fs", "glob `{pat}`: {res:?}");
        }
    }

    #[test]
    fn competing_sigil_never_suppresses_external_subcommand_dispatch() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-catalog-competing-sigil-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let spec_ext = dir.join("gql-ext.usage.kdl");
        fs::write(
            &spec_ext,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    external_subcommand #true
    cmd "viewer" effect="read"
}
"#,
        )
        .unwrap();

        let spec_sigil = dir.join("gql-sigil.usage.kdl");
        fs::write(
            &spec_sigil,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    arg "[env]" sigil="@"
    cmd "viewer" effect="read"
}
"#,
        )
        .unwrap();

        let spec_root_sigil = dir.join("gql-root-sigil.usage.kdl");
        fs::write(
            &spec_root_sigil,
            r#"
bin "gql"
arg "[env]" sigil="@"
cmd "plugin" effect="read" {
    cmd "viewer" effect="read"
}
"#,
        )
        .unwrap();

        for (label, order) in [
            ("ext_then_sigil", [&spec_ext, &spec_sigil]),
            ("sigil_then_ext", [&spec_sigil, &spec_ext]),
            ("ext_then_root_sigil", [&spec_ext, &spec_root_sigil]),
            ("root_sigil_then_ext", [&spec_root_sigil, &spec_ext]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in order {
                cat.load_spec_file(p).unwrap();
            }
            for args in [
                &["plugin", "@danger", "viewer"][..],
                &["plugin", "@danger"][..],
            ] {
                let res = cat.resolve("gql", &s(args));
                assert_eq!(
                    res.kind,
                    EffectKind::Unknown,
                    "{label}: competing sigil must NOT suppress external dispatch for {args:?}: {res:?}"
                );
            }
            // Known child declared in BOTH specs without a sigil token stays `Read`/`workspace`.
            let viewer = cat.resolve("gql", &s(&["plugin", "viewer"]));
            assert_eq!(viewer.kind, EffectKind::Read, "{label}: {viewer:?}");
            assert_eq!(viewer.authority, "workspace", "{label}: {viewer:?}");
        }

        // Single-spec precision: when the SAME spec declares both `external_subcommand #true`
        // and `arg "[env]" sigil="@"`, `@prod` binds to `[env]` and `viewer` stays `Read`/`workspace`,
        // while non-matching sigils or unknown children still escalate to `Unknown`.
        let spec_combined = dir.join("gql-combined.usage.kdl");
        fs::write(
            &spec_combined,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    external_subcommand #true
    arg "[env]" sigil="@"
    cmd "viewer" effect="read"
}
"#,
        )
        .unwrap();
        let mut combined = EffectCatalog::with_defaults();
        combined.load_spec_file(&spec_combined).unwrap();
        let ok = combined.resolve("gql", &s(&["plugin", "@prod", "viewer"]));
        assert_eq!(ok.kind, EffectKind::Read, "{ok:?}");
        assert_eq!(ok.authority, "workspace", "{ok:?}");
        for args in [
            &["plugin", "@prod", "arbitrary"][..],
            &["plugin", "#other", "viewer"][..],
        ] {
            let esc = combined.resolve("gql", &s(args));
            assert_eq!(esc.kind, EffectKind::Unknown, "combined {args:?}: {esc:?}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_rev_parse_and_custom_parsers_reject_abbreviations_and_audit_post_dd_globs() {
        let cat = EffectCatalog::with_defaults();

        // Blocker 3: `git rev-parse` uses exact `strcmp` matching (no abbreviations), so
        // `--pref`, `--def`, `--git-p` NEVER swallow `--resolve-git-dir /etc/hosts`.
        for opt in ["--pref", "--def", "--git-p"] {
            let res = cat.resolve_in(
                "git",
                &s(&["rev-parse", opt, "--resolve-git-dir", "/etc/hosts"]),
                "/repo",
            );
            assert_eq!(res.kind, EffectKind::Unknown, "rev-parse {opt}: {res:?}");
            assert_eq!(res.authority, "external-fs", "rev-parse {opt}: {res:?}");
            assert!(
                res.reads.contains(&"/etc/hosts".to_string()),
                "rev-parse {opt}: expected `/etc/hosts` read, got {:?}",
                res.reads
            );
        }
        // `=`-attached forms on `rev-parse` detached flags also never swallow `--resolve-git-dir`.
        for opt in ["--prefix=/tmp", "--default=HEAD", "--git-path=HEAD"] {
            let res = cat.resolve_in(
                "git",
                &s(&["rev-parse", opt, "--resolve-git-dir", "/etc/hosts"]),
                "/repo",
            );
            assert_eq!(res.kind, EffectKind::Observe, "rev-parse {opt}: {res:?}");
            assert_eq!(res.authority, "external-fs", "rev-parse {opt}: {res:?}");
            assert!(res.reads.contains(&"/etc/hosts".to_string()));
        }
        // Exact `rev-parse` forms remain `Read`/`workspace`.
        for args in [
            &["rev-parse", "--short", "HEAD"][..],
            &["rev-parse", "--prefix", "sub", "HEAD"][..],
            &["rev-parse", "--default", "HEAD"][..],
            &["rev-parse", "--git-path", "info/exclude"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Read, "rev-parse {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "rev-parse {args:?}: {res:?}");
        }

        // Custom parsers (`diff`, `log`, `show`, `rev-list`) and hybrid `setup_revisions` flags
        // on `shortlog`/`blame` reject abbreviations and never swallow following path flags.
        for (args, expected_path, is_write) in [
            (
                &["diff", "--src-prefi", "--output=/tmp/evil"][..],
                "/tmp/evil",
                true,
            ),
            (
                &["log", "--autho", "--output=/tmp/evil", "-1"][..],
                "/tmp/evil",
                true,
            ),
            (
                &["show", "--autho", "--output=/tmp/evil", "HEAD"][..],
                "/tmp/evil",
                true,
            ),
            (
                &["rev-list", "--max-coun", "--output=/tmp/evil", "-1", "HEAD"][..],
                "/tmp/evil",
                true,
            ),
            (
                &["shortlog", "--sinc", "--output=/tmp/evil", "-1", "HEAD"][..],
                "/tmp/evil",
                true,
            ),
            (
                &[
                    "blame",
                    "--dat",
                    "--ignore-revs-file=/etc/hosts",
                    "-L",
                    "1,1",
                    "mise.toml",
                ][..],
                "/etc/hosts",
                false,
            ),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
            if is_write {
                assert!(
                    res.writes.contains(&expected_path.to_string()),
                    "git {args:?}: expected write `{expected_path}`, got {:?}",
                    res.writes
                );
            } else {
                assert!(
                    res.reads.contains(&expected_path.to_string()),
                    "git {args:?}: expected read `{expected_path}`, got {:?}",
                    res.reads
                );
            }
        }

        // Blocker 4 + Blocker 5 tilde: Nu's own filesystem glob/tilde expansion is audited
        // independently of `GitPositionalMode::None` (even after `--` on `git rev-parse`)!
        for pat in ["/etc/hos*", "../*", "/*", "~root/*", "~/*", ".[.]/*"] {
            let res = cat.resolve_in(
                "git",
                &["rev-parse".into(), "--".into(), encode_glob_arg(pat)],
                "/repo",
            );
            assert_eq!(
                res.kind,
                EffectKind::Observe,
                "rev-parse glob `{pat}`: {res:?}"
            );
            assert_eq!(
                res.authority, "external-fs",
                "rev-parse glob `{pat}`: {res:?}"
            );
            assert!(
                res.reads.contains(&pat.to_string()),
                "rev-parse glob `{pat}`: expected `{pat}` in {:?}",
                res.reads
            );
            assert!(res.reads.iter().all(|r| !r.contains('\0')));
        }
        for tilde in ["~root/foo", "~/foo", "~"] {
            let res = cat.resolve_in(
                "git",
                &["rev-parse".into(), "--".into(), encode_tilde_arg(tilde)],
                "/repo",
            );
            assert_eq!(
                res.kind,
                EffectKind::Observe,
                "rev-parse tilde `{tilde}`: {res:?}"
            );
            assert_eq!(
                res.authority, "external-fs",
                "rev-parse tilde `{tilde}`: {res:?}"
            );
            assert!(res.reads.contains(&tilde.to_string()));
            assert!(res.reads.iter().all(|r| !r.contains('\0')));
        }
        let rev_parse_local_glob = cat.resolve_in(
            "git",
            &["rev-parse".into(), "--".into(), encode_glob_arg("*.toml")],
            "/repo",
        );
        assert_eq!(rev_parse_local_glob.kind, EffectKind::Read);
        assert_eq!(rev_parse_local_glob.authority, "workspace");
        assert!(rev_parse_local_glob.reads.contains(&"*.toml".to_string()));

        // Type-erased / potentially-glob arg after `--` on `rev-parse` escalates to `Observe`/`external-fs`,
        // while a pre-`--` potentially-glob/spread arg on non-Git `jj log` escalates to `Unknown`.
        let rev_parse_spread = cat.resolve_in(
            "git",
            &["rev-parse".into(), "--".into(), UNKNOWN_SPREAD_ARG.into()],
            "/repo",
        );
        assert_eq!(rev_parse_spread.kind, EffectKind::Observe);
        assert_eq!(rev_parse_spread.authority, "external-fs");

        let jj_pre_dd_spread = cat.resolve_in(
            "jj",
            &["log".into(), "-r".into(), UNKNOWN_SPREAD_ARG.into()],
            "/repo",
        );
        assert_eq!(jj_pre_dd_spread.kind, EffectKind::Unknown);
    }

    #[test]
    fn git_rev_parse_pre_dd_operands_and_prefix_enforce_workspace_containment() {
        let cat = EffectCatalog::with_defaults();

        // Bare pre-`--` external operand and `--prefix` (space or `=`) escalate to
        // `Observe`/`external-fs` with concrete reads recorded.
        for (args, expected_read) in [
            (
                &["rev-parse", "/tmp/nusage-probe/foo"][..],
                "/tmp/nusage-probe/foo",
            ),
            (&["rev-parse", "../outside"][..], "../outside"),
            (&["rev-parse", "~/secret"][..], "~/secret"),
            (
                &["rev-parse", "--prefix", "/tmp/nusage-probe/", "foo"][..],
                "/tmp/nusage-probe/foo",
            ),
            (
                &["rev-parse", "--prefix=/tmp/nusage-probe/", "foo"][..],
                "/tmp/nusage-probe/foo",
            ),
            (
                &["rev-parse", "--prefix=/tmp/nusage-probe/"][..],
                "/tmp/nusage-probe/",
            ),
            (&["rev-parse", "--prefix", "../", "foo"][..], "../foo"),
            (&["rev-parse", "--prefix", "..", "foo"][..], ".."),
            (
                &["rev-parse", "--prefix", "sub/", "../outside"][..],
                "../outside",
            ),
            (
                &["rev-parse", "--prefix", "/repo", "2/foo"][..],
                "/repo2/foo",
            ),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Observe, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            assert!(
                res.reads.contains(&expected_read.to_string()),
                "git {args:?}: expected `{expected_read}` in {:?}",
                res.reads
            );
        }

        // Dynamic pre-`--` operand or spread/glob `--prefix` fails closed to `Unknown`, while a
        // single dynamic string consumed by `--prefix` escalates to `Observe`/`external-fs`.
        for args in [
            &["rev-parse", "<unknown>"][..],
            &["rev-parse", "--prefix", UNKNOWN_SPREAD_ARG, "foo"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
        }
        let dyn_prefix = cat.resolve_in(
            "git",
            &s(&["rev-parse", "--prefix", "<unknown>", "foo"]),
            "/repo",
        );
        assert_eq!(dyn_prefix.kind, EffectKind::Observe, "{dyn_prefix:?}");
        assert_eq!(dyn_prefix.authority, "external-fs", "{dyn_prefix:?}");

        // Post-`--` literal operands (no Git `lstat`) and workspace-contained revisions stay `Read`/`workspace`.
        for args in [
            &["rev-parse", "--short", "HEAD"][..],
            &["rev-parse", "HEAD~1..HEAD"][..],
            &["rev-parse", "--prefix", "sub/", "foo"][..],
            &["rev-parse", "--prefix", "/repo/sub/", "foo"][..],
            &["rev-parse", "--", "/tmp/nusage-probe/foo"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Read, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "git {args:?}: {res:?}");
        }
    }

    #[test]
    fn competing_direct_subcommand_never_suppresses_sigil_route_to_external_dispatch() {
        let dir = std::env::temp_dir().join(format!(
            "nusage-catalog-competing-direct-sigil-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let spec_a = dir.join("gql-sigil-ext.usage.kdl");
        fs::write(
            &spec_a,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    arg "[env]" sigil="@"
    cmd "viewer" effect="read" { external_subcommand #true }
}
"#,
        )
        .unwrap();

        let spec_b = dir.join("gql-direct-at.usage.kdl");
        fs::write(
            &spec_b,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    cmd "@item" effect="read" { arg "[name]…" }
}
"#,
        )
        .unwrap();

        let spec_b_alias = dir.join("gql-alias-at.usage.kdl");
        fs::write(
            &spec_b_alias,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    cmd "item" effect="read" {
        alias "@item"
        arg "[name]…"
    }
}
"#,
        )
        .unwrap();

        // Spec A alone, (A, B), (B, A), and alias variants ALL resolve `plugin @item viewer other`
        // to `Unknown` by exploring Spec A's sigil-consuming route!
        for (label, specs) in [
            ("only_a", vec![&spec_a]),
            ("a_then_b", vec![&spec_a, &spec_b]),
            ("b_then_a", vec![&spec_b, &spec_a]),
            ("a_then_alias_b", vec![&spec_a, &spec_b_alias]),
            ("alias_b_then_a", vec![&spec_b_alias, &spec_a]),
        ] {
            let mut cat = EffectCatalog::with_defaults();
            for p in specs {
                cat.load_spec_file(p).unwrap();
            }
            let res = cat.resolve("gql", &s(&["plugin", "@item", "viewer", "other"]));
            assert_eq!(
                res.kind,
                EffectKind::Unknown,
                "{label}: competing direct/alias subcommand must not suppress sigil route: {res:?}"
            );
            // Known safe viewer invocation without extra external subcommand stays `Read`/`workspace`.
            let safe = cat.resolve("gql", &s(&["plugin", "@item", "viewer"]));
            assert_eq!(safe.kind, EffectKind::Read, "{label}: {safe:?}");
            assert_eq!(safe.authority, "workspace", "{label}: {safe:?}");
        }

        // Single-spec direct-over-sigil precedence: when ONE spec declares both `arg sigil="@"`
        // and `cmd "@item"`, direct `@item` takes precedence (`Read`/`workspace`), while another
        // sigil token `@prod` still skips to `viewer` and hits external dispatch (`Unknown`).
        let spec_single = dir.join("gql-single-direct-sigil.usage.kdl");
        fs::write(
            &spec_single,
            r#"
bin "gql"
cmd "plugin" effect="read" {
    arg "[env]" sigil="@"
    cmd "@item" effect="read" { arg "[name]…" }
    cmd "viewer" effect="read" { external_subcommand #true }
}
"#,
        )
        .unwrap();
        let mut single = EffectCatalog::with_defaults();
        single.load_spec_file(&spec_single).unwrap();
        let direct = single.resolve("gql", &s(&["plugin", "@item", "viewer", "other"]));
        assert_eq!(direct.kind, EffectKind::Read, "single direct: {direct:?}");
        assert_eq!(direct.authority, "workspace", "single direct: {direct:?}");
        let sigil_ext = single.resolve("gql", &s(&["plugin", "@prod", "viewer", "other"]));
        assert_eq!(
            sigil_ext.kind,
            EffectKind::Unknown,
            "single sigil external: {sigil_ext:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_glob_and_typed_glob_paths_enforce_workspace_containment() {
        // `glob` builtin ALWAYS evaluates patterns with `is_external_glob_pattern`, even when
        // passed as quoted string literals!
        for pat in [
            ".[.] /foo".replace(' ', ""),
            "../*".into(),
            "/tmp/*".into(),
            "{..}/foo".into(),
            ".{.}/foo".into(),
            "{.}{.}/foo".into(),
            "<.:2>/foo".into(),
            ".*/foo".into(),
            "~/*".into(),
        ] {
            let eff = lookup_builtin_effect("glob", Some(&pat), "/repo");
            assert_eq!(eff.kind, EffectKind::Observe, "glob `{pat}`: {eff:?}");
            assert_eq!(eff.authority, "external-fs", "glob `{pat}`: {eff:?}");
        }
        for safe in ["*.toml", "src/*.rs", "src/**/*.{rs,toml}", "{foo,bar}.rs"] {
            let eff = lookup_builtin_effect("glob", Some(safe), "/repo");
            assert_eq!(eff.kind, EffectKind::Read, "glob `{safe}`: {eff:?}");
            assert_eq!(eff.authority, "workspace", "glob `{safe}`: {eff:?}");
        }

        // Typed `BuiltinPath::Glob` catches escaping globs on read and write builtins alike,
        // while `BuiltinPath::Literal` keeps literal non-escaping strings in `workspace`.
        let open_glob = lookup_builtin_effect_typed(
            "open",
            &[BuiltinPath::Glob(".[.]/foo")],
            &[],
            &[],
            "/repo",
        );
        assert_eq!(open_glob.kind, EffectKind::Observe);
        assert_eq!(open_glob.authority, "external-fs");
        assert_eq!(open_glob.reads, vec![".[.] /foo".replace(' ', "")]);

        let ls_glob =
            lookup_builtin_effect_typed("ls", &[BuiltinPath::Glob(".[.]/foo")], &[], &[], "/repo");
        assert_eq!(ls_glob.kind, EffectKind::Observe);
        assert_eq!(ls_glob.authority, "external-fs");

        let cp_glob = lookup_builtin_effect_typed(
            "cp",
            &[
                BuiltinPath::Glob(".[.]/foo"),
                BuiltinPath::Literal("dst.txt"),
            ],
            &[],
            &[],
            "/repo",
        );
        assert_eq!(cp_glob.kind, EffectKind::Mutate);
        assert_eq!(cp_glob.authority, "external-fs");
    }

    #[test]
    fn git_rev_parse_git_path_and_resolve_git_dir_enforce_workspace_containment() {
        let cat = EffectCatalog::with_defaults();

        // Detached and attached `--git-path` and `--resolve-git-dir` with parent traversal,
        // absolute external paths, or home paths escalate to `Observe`/`external-fs`.
        for (args, expected_read) in [
            (
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "../../file",
                ][..],
                "../../file",
            ),
            (
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path=../../file",
                ][..],
                "../../file",
            ),
            (&["rev-parse", "--git-path", "../file"][..], "../file"),
            (
                &["rev-parse", "--git-path", "/etc/passwd"][..],
                "/etc/passwd",
            ),
            (&["rev-parse", "--git-path=/etc/passwd"][..], "/etc/passwd"),
            (&["rev-parse", "--git-path", "~/secret"][..], "~/secret"),
            (
                &["rev-parse", "--git-path", "a/../../file"][..],
                "a/../../file",
            ),
            (
                &["rev-parse", "--resolve-git-dir", "../../file"][..],
                "../../file",
            ),
            (
                &["rev-parse", "--resolve-git-dir=../../file"][..],
                "../../file",
            ),
            (
                &["rev-parse", "--resolve-git-dir", "/etc/hosts"][..],
                "/etc/hosts",
            ),
            (
                &["rev-parse", "--resolve-git-dir=/etc/hosts"][..],
                "/etc/hosts",
            ),
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Observe, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
            assert!(
                res.reads.contains(&expected_read.to_string()),
                "git {args:?}: expected `{expected_read}` in {:?}",
                res.reads
            );
        }

        // Dynamic, empty, spread, or glob values for `--git-path` and `--resolve-git-dir`
        // fail closed to `Unknown`/`external-fs` so strict mode exits 1.
        for args in [
            s(&["rev-parse", "--git-path", "<unknown>"]),
            s(&["rev-parse", "--git-path=<unknown>"]),
            s(&["rev-parse", "--git-path="]),
            vec![
                "rev-parse".into(),
                "--git-path".into(),
                UNKNOWN_SPREAD_ARG.into(),
            ],
            vec![
                "rev-parse".into(),
                "--git-path".into(),
                encode_glob_arg("*"),
            ],
            s(&["rev-parse", "--resolve-git-dir", "<unknown>"]),
            s(&["rev-parse", "--resolve-git-dir=<unknown>"]),
            s(&["rev-parse", "--resolve-git-dir="]),
            vec![
                "rev-parse".into(),
                "--resolve-git-dir".into(),
                UNKNOWN_SPREAD_ARG.into(),
            ],
        ] {
            let res = cat.resolve_in("git", &args, "/repo");
            assert_eq!(res.kind, EffectKind::Unknown, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "external-fs", "git {args:?}: {res:?}");
        }

        // Workspace-internal `--git-path` and `--resolve-git-dir` stay `Read`/`workspace`.
        for args in [
            &["rev-parse", "--git-path", "objects"][..],
            &["rev-parse", "--git-path", "hooks/pre-commit"][..],
            &["rev-parse", "--git-path=hooks/pre-commit"][..],
            &["rev-parse", "--git-path", "info/exclude"][..],
            &["rev-parse", "--resolve-git-dir", ".git"][..],
            &["rev-parse", "--resolve-git-dir=.git"][..],
        ] {
            let res = cat.resolve_in("git", &s(args), "/repo");
            assert_eq!(res.kind, EffectKind::Read, "git {args:?}: {res:?}");
            assert_eq!(res.authority, "workspace", "git {args:?}: {res:?}");
        }
    }

    #[test]
    fn wax_inline_flags_and_tricky_metasyntax_fail_closed_in_glob_containment() {
        for pat in [
            "(?i)../file",
            "(?-i)../file",
            "(?i)/tmp/nusage-probe/*",
            ".(?i)./file",
            "..(?i)/file",
            "(?m)../file",
            "[.][.]/file",
            ".[.]/file",
            "[/]tmp/*",
            "[~]/foo",
            "[^a]/file",
            "[!a]/file",
            r"\.\./file",
            r"\/tmp/*",
            r"\x2e\x2e/file",
            r"\u{2e}\u{2e}/file",
            ".$/file",
            "$./file",
            "*./file",
            "?./file",
            "{,a}/tmp",
            "{C,D}:/foo",
            "<.:2>/file",
        ] {
            let eff = lookup_builtin_effect("glob", Some(pat), "/repo");
            assert_eq!(eff.kind, EffectKind::Observe, "glob `{pat}`: {eff:?}");
            assert_eq!(eff.authority, "external-fs", "glob `{pat}`: {eff:?}");
        }

        for safe in [
            "*.rs",
            "src/**/*.rs",
            "*.{rs,toml}",
            "crates/*/Cargo.toml",
            "dir/sub/*.nu",
            "file?.txt",
            "/repo/src/*.rs",
        ] {
            let eff = lookup_builtin_effect("glob", Some(safe), "/repo");
            assert_eq!(eff.kind, EffectKind::Read, "glob `{safe}`: {eff:?}");
            assert_eq!(eff.authority, "workspace", "glob `{safe}`: {eff:?}");
        }
    }
}
