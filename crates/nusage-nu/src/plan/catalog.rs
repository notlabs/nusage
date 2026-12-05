//! Effect lattice, Nushell builtin effect table, and CLI effect catalog resolution.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use nusage_spec::effect::parse_catalog_kdl;
use nusage_spec::{CommandPath, EffectKind, EffectSpec};

/// Monotone classification derived from a set of effect entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    pub verdict: String,
    pub cell_kind: String,
    pub cacheable: bool,
    pub auto_converge: bool,
}

/// Map a set of `(kind, authority)` pairs onto the top-level verdict & `cell` classification.
pub fn classify_effects<'a>(effects: impl IntoIterator<Item = (EffectKind, &'a str)>) -> Classification {
    let mut max_rank = 0u8;
    for (kind, auth) in effects {
        let r = kind.rank(auth);
        if r > max_rank {
            max_rank = r;
        }
    }
    match max_rank {
        0 => Classification {
            verdict: "pure".into(),
            cell_kind: "derivation".into(),
            cacheable: true,
            auto_converge: true,
        },
        1 | 2 => Classification {
            verdict: "workspace".into(),
            cell_kind: "derivation".into(),
            cacheable: true,
            auto_converge: true,
        },
        3 => Classification {
            verdict: "observe".into(),
            cell_kind: "observation".into(),
            cacheable: false,
            auto_converge: false,
        },
        4 => Classification {
            verdict: "mutate".into(),
            cell_kind: "impure".into(),
            cacheable: false,
            auto_converge: false,
        },
        _ => Classification {
            verdict: "unknown".into(),
            cell_kind: "unknown".into(),
            cacheable: false,
            auto_converge: false,
        },
    }
}

/// Check whether a concrete path escapes the workspace (e.g. `~`, `/etc/`, `/home/...` outside root).
pub fn is_external_fs_path(path: &str, workspace_root: &str) -> bool {
    if path.starts_with('~') {
        return true;
    }
    for prefix in ["/etc/", "/var/", "/proc/", "/sys/", "/home/", "/Users/"] {
        if path.starts_with(prefix) {
            if !workspace_root.is_empty() && path.starts_with(workspace_root) {
                return false;
            }
            return true;
        }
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

/// Static effect table for Nushell built-in commands.
pub fn lookup_builtin_effect(
    cmd_name: &str,
    concrete_path: Option<&str>,
    workspace_root: &str,
) -> BuiltinEffect {
    let impure = match cmd_name {
        "http get" | "http head" | "http options" => Some((EffectKind::Observe, "network")),
        "http post" | "http put" | "http patch" | "http delete" => {
            Some((EffectKind::Mutate, "network"))
        }
        "date now" | "sleep" => Some((EffectKind::Observe, "clock")),
        "random" | "random uuid" | "random int" | "random float" | "random chars"
        | "random bool" | "random binary" | "random dice" => Some((EffectKind::Observe, "rng")),
        "sys" | "sys host" | "sys cpu" | "sys mem" | "sys disks" | "sys net" | "sys users"
        | "ps" | "whoami" | "uname" => Some((EffectKind::Observe, "host")),
        "which" => Some((EffectKind::Read, "workspace")),
        "input" | "input list" | "input listen" => Some((EffectKind::Observe, "stdin")),
        "run-external" => Some((EffectKind::Unknown, "external:dynamic")),
        _ if cmd_name.starts_with("http ") => Some((EffectKind::Observe, "network")),
        _ if cmd_name.starts_with("random ") => Some((EffectKind::Observe, "rng")),
        _ if cmd_name.starts_with("sys ") => Some((EffectKind::Observe, "host")),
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
        "open" | "glob" | "ls" | "path exists" | "path type" | "du" | "stat"
    ) {
        let ext = concrete_path.is_some_and(|p| is_external_fs_path(p, workspace_root));
        return BuiltinEffect {
            kind: if ext {
                EffectKind::Observe
            } else {
                EffectKind::Read
            },
            authority: if ext { "external-fs" } else { "workspace" }.into(),
            reads: concrete_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
            writes: Vec::new(),
        };
    }

    if matches!(cmd_name, "save" | "mkdir" | "rm" | "mv" | "cp" | "touch") {
        let ext = concrete_path.is_some_and(|p| is_external_fs_path(p, workspace_root));
        return BuiltinEffect {
            kind: if ext {
                EffectKind::Mutate
            } else {
                EffectKind::Write
            },
            authority: if ext { "external-fs" } else { "workspace" }.into(),
            reads: Vec::new(),
            writes: concrete_path.map(|p| vec![p.to_string()]).unwrap_or_default(),
        };
    }

    BuiltinEffect {
        kind: EffectKind::Pure,
        authority: "workspace".into(),
        reads: Vec::new(),
        writes: Vec::new(),
    }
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

/// Merged CLI effect catalog keyed by command word sequence (e.g. `["jj", "git", "fetch"]`).
#[derive(Debug, Clone, Default)]
pub struct EffectCatalog {
    entries: BTreeMap<CommandPath, EffectSpec>,
}

impl EffectCatalog {
    /// Create a catalog pre-seeded with standard workspace & core CLI effects.
    pub fn with_defaults() -> Self {
        let mut cat = Self::default();
        let _ = cat.load_kdl(DEFAULT_CATALOG_KDL, Path::new("<builtin-catalog.usage.kdl>"));
        cat
    }

    /// Merge `nusage-effect` declarations from a KDL string (either a multi-tool catalog or a
    /// single binary's `.usage.kdl`).
    pub fn load_kdl(&mut self, kdl: &str, file: &Path) -> Result<(), nusage_spec::Diagnostic> {
        let parsed = parse_catalog_kdl(kdl, file)?;
        self.entries.extend(parsed);
        Ok(())
    }

    /// Load a `.usage.kdl` file (and its sibling `<stem>.http.kdl`, if present) into the catalog.
    pub fn load_spec_file(&mut self, path: &Path) {
        if let Ok(text) = fs::read_to_string(path) {
            let _ = self.load_kdl(&text, path);
            if let Some(stem) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".usage.kdl"))
            {
                let http_path = path.with_file_name(format!("{stem}.http.kdl"));
                if http_path.is_file()
                    && let Ok(http) = nusage_spec::http::read_http(&http_path)
                {
                    let bin = stem.to_string();
                    for (cmd_path, req) in http.commands {
                        let mut words = vec![bin.clone()];
                        words.extend(cmd_path.words().iter().cloned());
                        self.entries
                            .entry(CommandPath(words))
                            .or_insert_with(|| EffectSpec::from_http_method(&req.method));
                    }
                }
            }
        }
    }

    /// Insert a single entry directly (useful in tests).
    pub fn insert(&mut self, words: &[&str], spec: EffectSpec) {
        self.entries.insert(
            CommandPath(words.iter().map(|s| (*s).to_string()).collect()),
            spec,
        );
    }

    /// Check whether a root binary name is known in this catalog.
    pub fn has_bin(&self, bin: &str) -> bool {
        self.entries
            .keys()
            .any(|p| p.words().first().is_some_and(|w| w == bin))
    }

    /// Resolve a CLI invocation `(bin, args)` using longest subcommand prefix match and bind any
    /// `reads`/`writes` argument/flag selectors against concrete `args`.
    pub fn resolve(&self, bin: &str, args: &[String]) -> ResolvedCliEffect {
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
                let reads = bind_io_specs(&spec.reads, tail);
                let writes = bind_io_specs(&spec.writes, tail);
                return ResolvedCliEffect {
                    known: true,
                    matched_key: Some(key.join(" ")),
                    kind: spec.kind,
                    authority: spec.authority.clone(),
                    reads,
                    writes,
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

/// Bind `arg:<n>` and `flag:<name>` selectors against concrete post-subcommand CLI args.
fn bind_io_specs(selectors: &[String], tail: &[String]) -> Vec<String> {
    if selectors.is_empty() || tail.is_empty() {
        return Vec::new();
    }
    let mut positionals: Vec<&str> = Vec::new();
    let mut flag_values: BTreeMap<String, Vec<String>> = BTreeMap::new();

    let mut i = 0;
    while i < tail.len() {
        let tok = &tail[i];
        if tok == "<unknown>" {
            i += 1;
            continue;
        }
        if let Some((k, v)) = tok.split_once('=')
            && k.starts_with('-')
        {
            if !v.is_empty() && v != "<unknown>" {
                flag_values
                    .entry(k.to_string())
                    .or_default()
                    .push(v.to_string());
            }
            i += 1;
        } else if tok.starts_with('-') {
            if i + 1 < tail.len() && !tail[i + 1].starts_with('-') && tail[i + 1] != "<unknown>" {
                flag_values
                    .entry(tok.clone())
                    .or_default()
                    .push(tail[i + 1].clone());
                i += 2;
            } else {
                i += 1;
            }
        } else {
            positionals.push(tok.as_str());
            i += 1;
        }
    }

    // Group flag aliases: e.g. `["flag:-o", "--output"]` treats `--output` as a flag alias too.
    let mut bound = Vec::new();
    let mut in_flag_group = false;
    for sel in selectors {
        if let Some(idx_str) = sel.strip_prefix("arg:") {
            in_flag_group = false;
            if let Ok(idx) = idx_str.parse::<usize>()
                && let Some(val) = positionals.get(idx)
            {
                push_unique(&mut bound, val);
            }
        } else if let Some(flag_name) = sel.strip_prefix("flag:") {
            in_flag_group = true;
            if let Some(vals) = flag_values.get(flag_name) {
                for v in vals {
                    push_unique(&mut bound, v);
                }
            }
        } else if in_flag_group && sel.starts_with('-') {
            if let Some(vals) = flag_values.get(sel) {
                for v in vals {
                    push_unique(&mut bound, v);
                }
            }
        }
    }
    bound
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
    nusage-effect "read" authority="workspace"
    cmd "fetch" { nusage-effect "observe" authority="network" }
    cmd "pull" { nusage-effect "observe" authority="network" }
    cmd "push" { nusage-effect "mutate" authority="network" }
}

cmd "mergiraf" {
    cmd "merge" {
        nusage-effect "pure" authority="workspace" reads="arg:0,arg:1,arg:2" writes="flag:-o,--output"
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
    nusage-effect "pure" authority="workspace"
    cmd "generate" { nusage-effect "pure" authority="workspace" reads="arg:0" writes="flag:-o,--out" }
    cmd "model" { nusage-effect "pure" authority="workspace" reads="arg:0" }
    cmd "inspect" { nusage-effect "pure" authority="workspace" reads="arg:0" }
    cmd "validate" { nusage-effect "pure" authority="workspace" reads="arg:0,arg:1" }
    cmd "plan" { nusage-effect "pure" authority="workspace" reads="arg:0" }
}

cmd "usage" {
    nusage-effect "pure" authority="workspace"
    cmd "lint" { nusage-effect "pure" authority="workspace" reads="arg:0" }
    cmd "diff" { nusage-effect "pure" authority="workspace" reads="arg:0,arg:1" }
    cmd "generate" { nusage-effect "pure" authority="workspace" }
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
cmd "mktemp" { nusage-effect "write" authority="workspace" }
cmd "node" { nusage-effect "read" authority="workspace" reads="arg:0" }
cmd "nu" { nusage-effect "read" authority="workspace" }
cmd "rg" { nusage-effect "read" authority="workspace" }
cmd "fd" { nusage-effect "read" authority="workspace" }
"#;
