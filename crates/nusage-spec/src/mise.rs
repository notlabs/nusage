//! Reading mise task templates and task declarations from an enclosing workspace.
//!
//! Used by `#MISE extends="..."` header assembly and colon-scoped task type annotations
//! such as `(env:bin)` or `(forge:issue)` without shelling out to `mise` on every parse.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// A `[task_templates.<name>]` entry parsed from mise configuration.
#[derive(Debug, Clone)]
pub struct TemplateSpec {
    /// Raw usage KDL text (with `{{config_root}}` expanded).
    pub usage: Option<String>,
    /// Optional backing script/module file (`file = "..."` or `run` referencing a `.nu` script).
    pub file: Option<PathBuf>,
    /// Tags declared on the template.
    pub tags: Vec<String>,
    /// Directory of the config file that defined this template (base for relative `include`s).
    pub source_dir: PathBuf,
}

/// A `[tasks.<name>]` entry parsed from mise configuration.
#[derive(Debug, Clone)]
pub struct TaskSpec {
    pub extends: Option<String>,
    pub usage: Option<String>,
    pub file: Option<PathBuf>,
    pub tags: Vec<String>,
    pub source_dir: PathBuf,
}

/// How a colon-scoped task name (e.g. `env:bin`, `forge:issue`) resolves to its `.nu` module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTask {
    /// A file-backed `.nu` task script (exporting `parse`, `render`, `choices` directly).
    File { path: PathBuf },
    /// A declarative TOML task extending a template whose backing `.nu` module implements
    /// `parse <kind> <raw>`, `render <kind> <val>`, and `choices <kind>`.
    Template {
        task: String,
        template: String,
        module: PathBuf,
        usage: Option<String>,
        source_dir: PathBuf,
    },
}

/// Discovered mise configuration root and its task templates, tasks, tools, vars, and task directories.
#[derive(Debug, Clone)]
pub struct MiseWorkspace {
    pub root: PathBuf,
    pub templates: BTreeMap<String, TemplateSpec>,
    pub tasks: BTreeMap<String, TaskSpec>,
    pub task_dirs: Vec<PathBuf>,
    /// Normalized binary names declared in workspace `[tools]` tables.
    pub tools: Vec<String>,
    /// Mapping from normalized binary name (e.g. `jj`, `nus`, `mergiraf`) to `(mise_tool_key, version)`.
    pub tool_specs: BTreeMap<String, (String, String)>,
    /// Static `[env]` entries declared across workspace mise configs (non-template values).
    pub env: BTreeMap<String, String>,
    /// Template `[vars]` declared across workspace mise configs.
    pub vars: BTreeMap<String, String>,
    /// Discovered Nushell module library directories (`NU_LIB_DIRS` + `.config/nu/lib`).
    pub nu_lib_dirs: Vec<PathBuf>,
    /// Canonical `.usage.kdl` files discovered under `.config/mise/conf.d/` and `.mise/conf.d/`.
    pub usage_specs: Vec<PathBuf>,
}

impl MiseWorkspace {
    /// Walk up from `from` (a file or directory) to find the nearest mise workspace root.
    pub fn discover(from: &Path) -> Option<Self> {
        let abs = std::path::absolute(from).ok()?;
        let start = if abs.is_file() || abs.extension().is_some() {
            abs.parent()?
        } else {
            abs.as_path()
        };
        let root = find_root(start)?;
        Some(Self::load(&root))
    }

    fn load(root: &Path) -> Self {
        let mut templates = BTreeMap::new();
        let mut tasks = BTreeMap::new();
        let mut extra_task_dirs = Vec::new();
        let mut tools: Vec<String> = vec!["mise".into(), "nu".into()];
        let mut tool_specs: BTreeMap<String, (String, String)> = BTreeMap::new();
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        let mut vars = BTreeMap::new();
        let mut nu_lib_dirs: Vec<PathBuf> = Vec::new();

        for cfg in config_files(root) {
            let Ok(text) = fs::read_to_string(&cfg) else {
                continue;
            };
            let Ok(val) = toml::from_str::<toml::Value>(&text) else {
                continue;
            };
            let source_dir = cfg.parent().unwrap_or(root).to_path_buf();

            if let Some(includes) = val
                .get("task_config")
                .and_then(|t| t.get("includes"))
                .and_then(|v| v.as_array())
            {
                for item in includes {
                    if let Some(s) = item.as_str() {
                        extra_task_dirs.push(resolve_rel(root, s));
                    }
                }
            }

            if let Some(table) = val.get("task_templates").and_then(|v| v.as_table()) {
                for (name, entry) in table {
                    let Some(t) = entry.as_table() else {
                        continue;
                    };
                    let usage = t
                        .get("usage")
                        .and_then(|v| v.as_str())
                        .map(|u| expand_config_root(u, root));
                    let file = t
                        .get("file")
                        .and_then(|v| v.as_str())
                        .map(|f| resolve_rel(root, &expand_config_root(f, root)));
                    let tags = string_list(t.get("tags"));
                    templates.insert(
                        name.clone(),
                        TemplateSpec {
                            usage,
                            file,
                            tags,
                            source_dir: source_dir.clone(),
                        },
                    );
                }
            }

            if let Some(table) = val.get("tools").and_then(|v| v.as_table()) {
                for (key, spec_val) in table {
                    let version = extract_tool_version(spec_val);
                    for bin in normalize_mise_tool(key) {
                        if !tools.contains(&bin) {
                            tools.push(bin.clone());
                        }
                        if let Some(ref ver) = version {
                            tool_specs.insert(bin, (key.clone(), ver.clone()));
                        }
                    }
                }
            }

            if let Some(table) = val.get("vars").and_then(|v| v.as_table()) {
                for (k, v) in table {
                    if let Some(s) = v.as_str() {
                        vars.insert(k.clone(), expand_config_root(s, root));
                    } else if let Some(b) = v.as_bool() {
                        vars.insert(k.clone(), b.to_string());
                    } else if let Some(n) = v.as_integer() {
                        vars.insert(k.clone(), n.to_string());
                    }
                }
            }

            if let Some(env_table) = val.get("env").and_then(|v| v.as_table()) {
                for (k, v) in env_table {
                    if let Some(raw_val) = v.as_str() {
                        let expanded = expand_config_root(raw_val, root);
                        if !expanded.contains("{{") {
                            env.insert(k.clone(), expanded);
                        }
                    } else if let Some(b) = v.as_bool() {
                        env.insert(k.clone(), b.to_string());
                    } else if let Some(n) = v.as_integer() {
                        env.insert(k.clone(), n.to_string());
                    }
                }
                if let Some(raw_dirs) = env_table.get("NU_LIB_DIRS").and_then(|v| v.as_str()) {
                    let expanded = expand_config_root(raw_dirs, root);
                    for part in expanded.split([':', ';']) {
                        let trimmed = part.trim();
                        if !trimmed.is_empty() && !trimmed.contains("{{") {
                            let p = resolve_rel(root, trimmed);
                            if !nu_lib_dirs.contains(&p) {
                                nu_lib_dirs.push(p);
                            }
                        }
                    }
                }
            }

            if let Some(table) = val.get("tasks").and_then(|v| v.as_table()) {
                for (name, entry) in table {
                    let Some(t) = entry.as_table() else {
                        continue;
                    };
                    let extends = t
                        .get("extends")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let usage = t
                        .get("usage")
                        .and_then(|v| v.as_str())
                        .map(|u| expand_config_root(u, root));
                    let file = t
                        .get("file")
                        .and_then(|v| v.as_str())
                        .map(|f| resolve_rel(root, &expand_config_root(f, root)));
                    let tags = string_list(t.get("tags"));
                    tasks.insert(
                        name.clone(),
                        TaskSpec {
                            extends,
                            usage,
                            file,
                            tags,
                            source_dir: source_dir.clone(),
                        },
                    );
                }
            }
        }

        let mut task_dirs = vec![
            root.join(".config").join("mise").join("tasks"),
            root.join(".mise").join("tasks"),
            root.join("mise-tasks"),
        ];
        task_dirs.extend(extra_task_dirs);

        let default_lib = root.join(".config").join("nu").join("lib");
        if default_lib.is_dir() && !nu_lib_dirs.contains(&default_lib) {
            nu_lib_dirs.push(default_lib);
        }
        tools.sort();
        tools.dedup();
        let usage_specs = discover_usage_specs(root);

        MiseWorkspace {
            root: root.to_path_buf(),
            templates,
            tasks,
            task_dirs,
            tools,
            tool_specs,
            env,
            vars,
            nu_lib_dirs,
            usage_specs,
        }
    }

    /// Look up a template by name.
    pub fn template(&self, name: &str) -> Option<&TemplateSpec> {
        self.templates.get(name)
    }

    /// Resolve a task name (such as `env:bin`, `fs:file`, or `forge:issue`) to its `.nu` module.
    pub fn resolve_task(&self, name: &str) -> Option<ResolvedTask> {
        let rel: PathBuf = name.split(':').collect();
        for dir in &self.task_dirs {
            let with_ext = dir.join(&rel).with_extension("nu");
            if with_ext.is_file() {
                return Some(ResolvedTask::File { path: with_ext });
            }
            let bare = dir.join(&rel);
            if bare.is_file() {
                return Some(ResolvedTask::File { path: bare });
            }
        }
        let task = self.tasks.get(name)?;
        if let Some(file) = &task.file
            && file.is_file()
        {
            return Some(ResolvedTask::File { path: file.clone() });
        }
        let template_name = task.extends.as_deref()?;
        let template = self.templates.get(template_name)?;
        let module = template.file.as_ref().filter(|p| p.is_file())?;
        Some(ResolvedTask::Template {
            task: name.to_string(),
            template: template_name.to_string(),
            module: module.clone(),
            usage: task.usage.clone(),
            source_dir: task.source_dir.clone(),
        })
    }
}

fn find_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if has_mise_config(dir) {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn has_mise_config(dir: &Path) -> bool {
    dir.join("mise.toml").is_file()
        || dir.join(".mise.toml").is_file()
        || dir
            .join(".config")
            .join("mise")
            .join("config.toml")
            .is_file()
        || dir.join(".config").join("mise").join("conf.d").is_dir()
        || dir.join(".mise").join("conf.d").is_dir()
}

fn config_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for candidate in [
        root.join(".config").join("mise").join("config.toml"),
        root.join(".mise.toml"),
        root.join("mise.toml"),
    ] {
        if candidate.is_file() {
            out.push(candidate);
        }
    }
    for conf_dir in [
        root.join(".config").join("mise").join("conf.d"),
        root.join(".mise").join("conf.d"),
    ] {
        if let Ok(entries) = fs::read_dir(&conf_dir) {
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "toml"))
                .collect();
            files.sort();
            out.extend(files);
        }
    }
    let local = root.join("mise.local.toml");
    if local.is_file() {
        out.push(local);
    }
    out
}

fn expand_config_root(text: &str, root: &Path) -> String {
    let r = root.to_string_lossy();
    text.replace("{{config_root}}", &r)
        .replace("{{ config_root }}", &r)
}

fn resolve_rel(root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

fn string_list(val: Option<&toml::Value>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn extract_tool_version(val: &toml::Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    if let Some(tbl) = val.as_table() {
        return tbl
            .get("version")
            .and_then(|v| v.as_str())
            .map(str::to_string);
    }
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(ver) = extract_tool_version(item) {
                return Some(ver);
            }
        }
    }
    None
}

/// Normalize a mise `[tools]` key (e.g. `github:notlabs/nusage`, `npm:rulesync`, `jujutsu`)
/// into candidate binary names that scripts may invoke.
pub fn normalize_mise_tool(raw: &str) -> Vec<String> {
    let base = raw
        .rsplit_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(raw)
        .rsplit_once('/')
        .map(|(_, name)| name)
        .unwrap_or_else(|| raw.rsplit_once(':').map(|(_, r)| r).unwrap_or(raw))
        .trim()
        .to_string();
    let mut out = Vec::new();
    if !base.is_empty() {
        out.push(base.clone());
    }
    for alias in match base.as_str() {
        "jujutsu" => &["jj"][..],
        "ripgrep" => &["rg"][..],
        "nodejs" | "node" => &["node", "npm", "npx"][..],
        "nushell" => &["nu"][..],
        "nusage" => &["nus"][..],
        "maven" => &["mvn"][..],
        "rust" => &["cargo", "rustc", "rustfmt"][..],
        "mr-boxington" => &["mbx"][..],
        "python" => &["python3", "python"][..],
        _ => &[][..],
    } {
        if !out.iter().any(|s| s == alias) {
            out.push((*alias).to_string());
        }
    }
    out
}

fn discover_usage_specs(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for base in [
        root.join(".config").join("mise").join("conf.d"),
        root.join(".mise").join("conf.d"),
    ] {
        collect_usage_kdl(&base, &mut out);
    }
    out.sort();
    out
}

fn collect_usage_kdl(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_usage_kdl(&p, out);
        } else if p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".usage.kdl"))
        {
            out.push(p);
        }
    }
}
