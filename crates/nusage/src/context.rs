//! What the caller says of a Mise task and of the host, with `--context` or `--context-json`, in place of asking Mise.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::Value;

/// An unexpanded entry in Mise's `run` list, with the template expressions that only Mise can resolve.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum MiseRunEntry {
    Script(String),
    Task {
        task: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Group {
        tasks: Vec<String>,
    },
    /// Scripts that Mise runs at the same time.
    Parallel {
        parallel: Vec<String>,
    },
}

/// A dependency in `mise tasks info --json`: `"task"`, `["task", "arg1", ...]`, or `{"task": "name", "args": [...]}`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum MiseTaskDep {
    Name(String),
    WithArgs(Vec<String>),
    Object {
        task: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        optional: bool,
    },
    Other(serde_json::Value),
}

impl MiseTaskDep {
    /// Split into `(task_name, args)`. Returns `None` for unrecognized or empty entries.
    pub fn split(&self) -> Option<(&str, &[String])> {
        match self {
            Self::Name(name) => Some((name.as_str(), &[])),
            Self::WithArgs(words) => words.split_first().map(|(h, t)| (h.as_str(), t)),
            Self::Object { task, args, .. } => Some((task.as_str(), args.as_slice())),
            Self::Other(_) => None,
        }
    }

    /// Whether Mise goes on when there is no such task.
    pub fn is_optional(&self) -> bool {
        matches!(self, Self::Object { optional: true, .. })
    }
}

/// What nusage reads of a task as `mise tasks info --json` prints it.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MiseTaskContext {
    /// Public task name (e.g. `"nusage:mise:capture"`, `"review:architecture:criterion:findings"`).
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// Primary config fragment defining the task (`source` in `mise tasks info --json`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// All active config fragments contributing to this task (`config_sources`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_sources: Vec<String>,
    /// Task working directory (`dir`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Backing script file when the task is file-backed (`file`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run: Vec<MiseRunEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends: Vec<MiseTaskDep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_post: Vec<MiseTaskDep>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wait_for: Vec<MiseTaskDep>,
    /// The keys that Mise resolves for the task, see [`Self::task_secrets`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Vec<String>>,
    /// The task's variables as `NAME=value`, before Mise expands the values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<String>>,
    /// Resolved Usage spec JSON emitted by Mise (`usage_spec`), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_spec: Option<serde_json::Value>,
}

impl MiseTaskContext {
    /// The variables that hold secrets in the task.
    /// The script it runs gets them, and so does every script that one calls.
    pub fn task_secrets(&self) -> nusage_spec::TaskSecrets {
        nusage_spec::TaskSecrets::new(
            self.secrets.as_deref().unwrap_or_default(),
            self.env.as_deref().unwrap_or_default(),
        )
    }
}

/// What the caller supplies in place of asking Mise. Nothing that it leaves out is looked up.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MiseContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<MiseTaskContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub templates: BTreeMap<String, nusage_spec::SuppliedTemplate>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub task_types: BTreeMap<String, nusage_spec::SuppliedTaskType>,
    /// Environment for Usage argument binding only. Supply an empty map to ignore host values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_env: Option<BTreeMap<String, String>>,
    /// Pre-resolved Usage mounts, keyed by their `run` strings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mount_outputs: BTreeMap<String, String>,
}

impl MiseContext {
    /// Extract declaration and binding facts from this context.
    pub fn spec_context(&self) -> nusage_spec::SpecContext {
        nusage_spec::SpecContext {
            usage_env: self.usage_env.clone(),
            mount_outputs: self.mount_outputs.clone(),
            templates: self.templates.clone(),
            task_types: self.task_types.clone(),
        }
    }
}

const TASK_INFO_KEYS: &[&str] = &[
    "name",
    "aliases",
    "tags",
    "description",
    "source",
    "config_sources",
    "depends",
    "depends_post",
    "daemons",
    "mise_env",
    "secrets",
    "wait_for",
    "env",
    "dir",
    "hide",
    "global",
    "raw",
    "interactive",
    "sources",
    "outputs",
    "cache",
    "shell",
    "skip_if",
    "lock",
    "retry",
    "quiet",
    "silent",
    "tools",
    "usage",
    "timeout",
    "run",
    "args",
    "file",
    "usage_spec",
    "history",
    "template",
];

fn validate_task_info(obj: &serde_json::Map<String, Value>) -> Result<(), String> {
    match obj.get("name").and_then(Value::as_str) {
        Some(name) if !name.trim().is_empty() => {}
        _ => return Err("Mise task info `name` must be a non-empty string".into()),
    }
    match obj.keys().find(|k| !TASK_INFO_KEYS.contains(&k.as_str())) {
        Some(key) => Err(format!("unsupported field `{key}` in Mise task info JSON")),
        None => Ok(()),
    }
}

/// Parse a host context: what `mise tasks info --json <task>` prints, which has a `name`, or an object with the fields of [`MiseContext`].
///
/// An empty object, an unknown field and a mix of the two are errors.
pub fn parse_context_json(raw: &str) -> Result<MiseContext, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|err| format!("invalid context JSON: {err}"))?;
    let Some(obj) = val.as_object() else {
        return Err("context JSON must be an object".into());
    };
    if obj.is_empty() {
        return Err(
            "context JSON object is empty; supply a native Mise task info (`name`) or context fields"
                .into(),
        );
    }

    if obj.contains_key("name") {
        validate_task_info(obj)?;
        let task = serde_json::from_value(val)
            .map_err(|err| format!("invalid Mise task info JSON: {err}"))?;
        return Ok(MiseContext {
            task: Some(task),
            ..MiseContext::default()
        });
    }

    if let Some(task) = obj.get("task").filter(|v| !v.is_null()) {
        let Some(task) = task.as_object() else {
            return Err("context `task` must be a JSON object".into());
        };
        validate_task_info(task)?;
    }
    // An explicit null must never silently resume reading the host environment.
    if obj.get("usage_env").is_some_and(Value::is_null) {
        return Err("usage_env must be an object mapping environment names to strings".into());
    }
    serde_json::from_value(val).map_err(|err| format!("invalid context JSON: {err}"))
}
