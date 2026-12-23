//! The modules a project makes available to its scripts, which a script gets by calling them rather than importing them.
//! They are those of the packages on PATH, which [`crate::packages`] finds, and those that `NUS_MODULES` names, which come first, such as one built here and not released yet.
//! `NUS_MODULES` is a NUON record from a command's first word to the absolute path of the module exporting it; `NUS_TOOLS`, from each tool the project has to the version it resolves to.
//!
//! A call Nushell cannot resolve, `jj log ...` where nothing defines `jj`, whose first word is a module's, is that module's: the interpreter puts `use <module> *` before the script, by the module's absolute path, so nothing is searched, and the line the editor checks opens with the same.
//! `^jj` is still the binary.
//!
//! A module that `NUS_MODULES` names can have a `package.nuon` beside it, which records the tool and version its wrappers were generated from.
//! Its wrappers run that tool's binary from PATH: a project whose own version of the tool differs cannot have the module, since its types describe another binary.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nu_protocol::Value;

/// Memoized result of reading `package.nuon` -> optional `(tool_name, tool_version)`.
type PackageCache = BTreeMap<PathBuf, Result<Option<(String, String)>, String>>;

/// Outcome of checking a module directory and its optional `package.nuon` tool pin.
enum CheckOutcome {
    Ok,
    /// The module is not on disk.
    Missing(String),
    /// A package tool pin mismatch or malformed `package.nuon`.
    Error(String),
}

/// The variable naming the modules, by the first word of the commands they export.
pub const MODULES: &str = "NUS_MODULES";
/// The variable naming the project's tools' versions.
pub const TOOLS: &str = "NUS_TOOLS";

/// The project's packages and tools, read once for the preparation of a script and all its calls.
/// Passed explicitly to the definition writer: exported modules must not pick up paths from the machine generating them.
#[derive(Debug, Default)]
pub struct Context {
    modules: BTreeMap<String, String>,
    tools: Option<BTreeMap<String, String>>,
    packages: RefCell<PackageCache>,
}

impl Context {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    pub fn from_env_map(env: &BTreeMap<String, String>) -> Result<Self, String> {
        Self::from_lookup(|name| env.get(name).cloned())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        // Windows spells it `Path`, and a map of the environment keeps the spelling.
        let path = get("PATH").or_else(|| get("Path")).unwrap_or_default();
        let mut modules = crate::packages::modules(&path);
        let mut tools = None;
        if let Some(named) = record_from(MODULES, &get)? {
            modules.extend(named);
            tools = record_from(TOOLS, &get)?;
        }
        Ok(Self {
            modules,
            tools,
            packages: RefCell::new(BTreeMap::new()),
        })
    }

    /// Whether a script with this text can call one of the modules, and so has to be parsed for its calls.
    pub fn may_call(&self, source: &str) -> bool {
        self.modules
            .keys()
            .any(|word| source.contains(word.as_str()))
    }

    /// The modules these parsed calls name, with their tool versions checked.
    pub fn implicit_from_calls(
        &self,
        calls: &[nusage_nu::ScriptCall],
    ) -> Result<Vec<PathBuf>, String> {
        if self.modules.is_empty() {
            return Ok(Vec::new());
        }
        let mut cache = self.packages.borrow_mut();
        select_from_calls(calls, &self.modules, self.tools.as_ref(), &mut cache)
    }
}

/// Every module there is, for an interactive session, which has no calls to read beforehand; and why any is left out.
pub fn every() -> (Vec<PathBuf>, Vec<String>) {
    let Context { modules, tools, .. } = match Context::from_env() {
        Ok(context) => context,
        Err(why) => return (Vec::new(), vec![why]),
    };
    let mut cache = PackageCache::new();
    let mut found: Vec<PathBuf> = Vec::new();
    let mut left = Vec::new();
    for (word, dir) in &modules {
        let dir = PathBuf::from(dir);
        if found.contains(&dir) {
            continue;
        }
        match check(word, &dir, tools.as_ref(), &mut cache) {
            CheckOutcome::Ok => found.push(dir),
            CheckOutcome::Missing(why) | CheckOutcome::Error(why) => left.push(why),
        }
    }
    (found, left)
}

/// The lines that give a script its modules: `use <module> *`, by absolute path.
pub fn uses(modules: &[PathBuf]) -> Vec<String> {
    lines("use", modules)
}

/// The lines of a module that exports the modules' commands, for `overlay use`: `export use <module> *`, by absolute path.
pub fn exports(modules: &[PathBuf]) -> Vec<String> {
    lines("export use", modules)
}

fn lines(keyword: &str, modules: &[PathBuf]) -> Vec<String> {
    modules
        .iter()
        .map(|dir| format!("{keyword} {} *", nusage_nu::word(&dir.to_string_lossy())))
        .collect()
}

/// Imports in a generated script scope, before its nested definitions and `run`.
pub fn statements(modules: &[PathBuf]) -> Vec<nusage_nu::Stmt> {
    modules
        .iter()
        .map(|dir| nusage_nu::Stmt::Use {
            path: dir.to_string_lossy().into_owned(),
            member: None,
        })
        .collect()
}

#[cfg(test)]
fn select(
    script: &Path,
    source: &str,
    modules: &BTreeMap<String, String>,
    tools: Option<&BTreeMap<String, String>>,
) -> Result<Vec<PathBuf>, String> {
    let calls = nusage_nu::script_calls(source, script);
    let mut cache = PackageCache::new();
    select_from_calls(&calls, modules, tools, &mut cache)
}

fn select_from_calls(
    calls: &[nusage_nu::ScriptCall],
    modules: &BTreeMap<String, String>,
    tools: Option<&BTreeMap<String, String>>,
    cache: &mut PackageCache,
) -> Result<Vec<PathBuf>, String> {
    let mut found: Vec<PathBuf> = Vec::new();
    for call in calls {
        let nusage_nu::ScriptCall::External { head, .. } = call else {
            continue;
        };
        let Some(dir) = modules.get(&head.text) else {
            continue;
        };
        let dir = PathBuf::from(dir);
        if found.contains(&dir) {
            continue;
        }
        match check(&head.text, &dir, tools, cache) {
            CheckOutcome::Ok => found.push(dir),
            CheckOutcome::Missing(why) => {
                eprintln!("nus: {why}");
            }
            CheckOutcome::Error(why) => return Err(why),
        }
    }
    Ok(found)
}

/// Read and parse a package's optional `tool` pin from `package.nuon`, memoized per invocation.
fn read_package_tool(
    file: &Path,
    cache: &mut PackageCache,
) -> Result<Option<(String, String)>, String> {
    if let Some(cached) = cache.get(file) {
        return cached.clone();
    }
    let parsed = (|| {
        let text = std::fs::read_to_string(file)
            .map_err(|err| format!("cannot read {}: {err}", file.display()))?;
        let package = nuon::from_nuon(&text, None)
            .map_err(|err| format!("{} does not read as NUON: {err}", file.display()))?;
        let field = |value: &Value, name: &str| -> Option<String> {
            Some(
                value
                    .as_record()
                    .ok()?
                    .get(name)?
                    .as_str()
                    .ok()?
                    .to_string(),
            )
        };
        let Some(tool) = package
            .as_record()
            .ok()
            .and_then(|record| record.get("tool"))
        else {
            return Ok(None);
        };
        let (Some(name), Some(version)) = (field(tool, "name"), field(tool, "version")) else {
            return Err(format!(
                "{}: `tool` names no `name` and `version`",
                file.display()
            ));
        };
        Ok(Some((name, version)))
    })();
    cache.insert(file.to_path_buf(), parsed.clone());
    parsed
}

/// Whether the module directory exists and the project's own version of the tool the module's package wraps matches the version the package was generated from.
/// A module with no package record, or a package that pins no tool, has nothing to hold.
fn check(
    word: &str,
    dir: &Path,
    tools: Option<&BTreeMap<String, String>>,
    cache: &mut PackageCache,
) -> CheckOutcome {
    if !dir.exists() {
        return CheckOutcome::Missing(format!(
            "the module of `{word}` does not exist: {} (its package was installed without it, \
             or {MODULES} is out of date)",
            dir.display()
        ));
    }
    let Some(file) = dir
        .parent()
        .map(|parent| parent.join("package.nuon"))
        .filter(|file| file.is_file())
    else {
        return CheckOutcome::Ok;
    };
    let (name, version) = match read_package_tool(&file, cache) {
        Ok(Some(pair)) => pair,
        Ok(None) => return CheckOutcome::Ok,
        Err(why) => return CheckOutcome::Error(why),
    };
    let Some(tools) = tools else {
        return CheckOutcome::Error(format!(
            "`{word}` is from a package generated from {name} {version}, and {TOOLS} is not \
             set, so the project's {name} cannot be held to it"
        ));
    };
    match tools.get(&name) {
        Some(have) if *have == version => CheckOutcome::Ok,
        Some(have) => CheckOutcome::Error(format!(
            "`{word}` is from a package generated from {name} {version}, and this project \
             has {name} {have}: pin {name} {version}, or use a package generated from {have}"
        )),
        None => CheckOutcome::Error(format!(
            "`{word}` is from a package generated from {name} {version}, which this project \
             does not install: pin {name} {version}"
        )),
    }
}

/// A record variable as names to strings: none when it is unset or empty.
fn record_from(
    var: &str,
    get: impl Fn(&str) -> Option<String>,
) -> Result<Option<BTreeMap<String, String>>, String> {
    let Some(text) = get(var).filter(|text| !text.trim().is_empty()) else {
        return Ok(None);
    };
    strings(var, &text).map(Some)
}

fn strings(var: &str, text: &str) -> Result<BTreeMap<String, String>, String> {
    let value =
        nuon::from_nuon(text, None).map_err(|err| format!("{var} does not read as NUON: {err}"))?;
    let record = value
        .as_record()
        .map_err(|_| format!("{var} is not a record"))?;
    record
        .iter()
        .map(|(name, value)| {
            value
                .as_str()
                .map(|text| (name.clone(), text.to_string()))
                .map_err(|_| format!("{var}.{name} is not a string"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty directory of the test's own.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nusage-modules-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A package at `root`: its module `greet`, and the tool it records.
    fn package(root: &Path, tool: Option<&str>) -> PathBuf {
        let module = root.join("greet");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("mod.nu"), "export def greet [] { 'hi' }\n").unwrap();
        let tool = tool.map_or(String::new(), |version| {
            format!(", tool: {{name: greeter, bin: greet, version: \"{version}\"}}")
        });
        std::fs::write(
            root.join("package.nuon"),
            format!("{{name: greet, version: \"0.1.0\", module: greet{tool}}}"),
        )
        .unwrap();
        module
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn a_call_nothing_defines_gets_the_module_its_word_names() {
        let root = scratch("calls");
        let module = package(&root, None);
        let modules = map(&[("greet", &module.to_string_lossy())]);
        let script = root.join("script.nu");
        let source = "greet | str length\ngreet\ndef other [] { ^greet }\nprint ok\n";
        let found = select(&script, source, &modules, None).unwrap();
        assert_eq!(found, std::slice::from_ref(&module));
        // The binary itself, `^greet`, and a word of the script's own are not the module's.
        let own = "def greet [] { 'mine' }\ngreet\n^greet\n";
        assert!(select(&script, own, &modules, None).unwrap().is_empty());
        assert_eq!(
            uses(&found),
            [format!(
                "use {} *",
                nusage_nu::word(&module.to_string_lossy())
            )]
        );
        assert_eq!(
            exports(&found),
            [format!(
                "export use {} *",
                nusage_nu::word(&module.to_string_lossy())
            )]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_projects_tool_must_be_the_version_the_package_was_generated_from() {
        let root = scratch("tools");
        let module = package(&root, Some("1.2.0"));
        let modules = map(&[("greet", &module.to_string_lossy())]);
        let script = root.join("script.nu");
        let same = map(&[("greeter", "1.2.0")]);
        assert!(select(&script, "greet\n", &modules, Some(&same)).is_ok());
        let other = map(&[("greeter", "1.3.0")]);
        let why = select(&script, "greet\n", &modules, Some(&other)).unwrap_err();
        assert!(
            why.contains("greeter 1.2.0") && why.contains("greeter 1.3.0"),
            "{why}"
        );
        let none = map(&[]);
        let why = select(&script, "greet\n", &modules, Some(&none)).unwrap_err();
        assert!(why.contains("does not install"), "{why}");
        assert!(select(&script, "greet\n", &modules, None).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_variables_are_records_of_strings() {
        assert_eq!(
            strings(MODULES, "{jj: '/a/jj', gh: '/b/gh', }").unwrap(),
            map(&[("jj", "/a/jj"), ("gh", "/b/gh")])
        );
        assert!(strings(MODULES, "[1 2]").is_err());
        assert!(strings(MODULES, "{jj: 1}").is_err());
    }

    #[test]
    fn stale_missing_module_dirs_are_skipped_without_crashing_and_package_reads_memoize() {
        let root = scratch("stale");
        let existing = package(&root, Some("1.0.0"));
        let missing = root.join("deleted/ghost");
        let modules = map(&[
            ("greet", &existing.to_string_lossy()),
            ("greet2", &existing.to_string_lossy()),
            ("ghost", &missing.to_string_lossy()),
        ]);
        let tools = map(&[("greeter", "1.0.0")]);
        let script = root.join("script.nu");

        // Stale missing dir is skipped cleanly instead of returning a broken path for `use`.
        let found = select(&script, "ghost\ngreet\n", &modules, Some(&tools)).unwrap();
        assert_eq!(found, std::slice::from_ref(&existing));

        // Direct `check` reports a missing module as `Missing`, and memoizes `package.nuon`.
        let mut cache = PackageCache::new();
        assert!(matches!(
            check("ghost", &missing, Some(&tools), &mut cache),
            CheckOutcome::Missing(ref msg) if msg.contains("does not exist")
        ));
        assert!(matches!(
            check("greet", &existing, Some(&tools), &mut cache),
            CheckOutcome::Ok
        ));
        assert_eq!(cache.len(), 1);
        // Overwrite `package.nuon` with invalid NUON after first read; second check hits the per-invocation memo cache instead of re-reading from disk.
        std::fs::write(root.join("package.nuon"), "not valid nuon {{{").unwrap();
        assert!(matches!(
            check("greet2", &existing, Some(&tools), &mut cache),
            CheckOutcome::Ok
        ));

        std::fs::remove_dir_all(&root).unwrap();
    }
}
