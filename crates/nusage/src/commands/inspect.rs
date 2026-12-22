//! Interactive and agent inspection commands served in-process by `nu_plugin_nus`: `nus explain`, `nus plan`, `nus model`, `nus parse`, `nus inspect`, and `nus search`.
//!
//! Each returns native structured Nushell values directly (preserving native `datetime`, `duration`, `filesize`, and `binary` values on `nus parse` and `nus search`) with zero JSON/NUON round-trips.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nusage_plugin::nu_plugin::{Plugin, PluginCommand};
use nusage_plugin::nu_protocol::{LabeledError, PipelineData, Span, Value};
use nusage_plugin::{Adapter, Args, CommandTree, Context, Declared, Run, value};

fn err_at(msg: impl Into<String>, span: Span) -> LabeledError {
    LabeledError::new(msg.into()).with_label("this call", span)
}

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

/// Resolve a target that may be either a file/directory path relative to `cwd` or an active Mise task name.
fn resolve_target(cwd: &Path, raw: &str) -> PathBuf {
    if raw.starts_with("//") {
        return PathBuf::from(raw);
    }
    let p = Path::new(raw);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let joined = cwd.join(p);
    if joined.exists()
        || p.components().count() > 1
        || raw.ends_with(".nu")
        || raw.ends_with(".kdl")
    {
        joined
    } else {
        PathBuf::from(raw)
    }
}

fn read_invocation_input(
    cwd: &Path,
    args: &Args,
    tail: &[String],
) -> Result<(Option<crate::explain::Draft>, Option<crate::MiseContext>), LabeledError> {
    let span = args.head;
    let draft_path = args
        .get_flag::<String>("draft")?
        .map(|p| resolve_path(cwd, &p));
    let draft_json = args.get_flag::<String>("draft-json")?;
    let draft = crate::explain::Draft::read(draft_path.as_deref(), draft_json.as_deref())
        .map_err(|e| err_at(e, span))?;
    if draft.is_some() && !tail.is_empty() {
        return Err(err_at("supply either draft fields or arguments", span));
    }
    let context_path = args
        .get_flag::<String>("context")?
        .map(|p| resolve_path(cwd, &p));
    let context_json = args.get_flag::<String>("context-json")?;
    let context = crate::cli::read_context(context_path.as_deref(), context_json.as_deref())
        .map_err(|e| err_at(e, span))?;
    Ok((draft, context))
}

/// All interactive/agent inspection plugin commands.
#[derive(Clone)]
pub struct InspectionCommands {
    pub explain: Explain,
    pub plan: Plan,
    pub model: Model,
    pub parse: Parse,
    pub inspect: Inspect,
    pub search: Search,
}

impl InspectionCommands {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self {
            explain: Explain::new(tree)?,
            plan: Plan::new(tree)?,
            model: Model::new(tree)?,
            parse: Parse::new(tree)?,
            inspect: Inspect::new(tree)?,
            search: Search::new(tree)?,
        })
    }

    pub fn adapters<P: Plugin + 'static>(&self) -> Vec<Box<dyn PluginCommand<Plugin = P>>> {
        vec![
            Box::new(Adapter::new(self.explain.clone())),
            Box::new(Adapter::new(self.plan.clone())),
            Box::new(Adapter::new(self.model.clone())),
            Box::new(Adapter::new(self.parse.clone())),
            Box::new(Adapter::new(self.inspect.clone())),
            Box::new(Adapter::new(self.search.clone())),
        ]
    }
}

/// In-process `nus explain` returning a native structured Nu record.
#[derive(Clone)]
pub struct Explain(Declared);

impl Explain {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::from_spec(tree, &["explain"])?))
    }
}

impl Run for Explain {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        _input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let cwd = PathBuf::from(cx.cwd()?);
        let env = super::hotpaths::env_map(cx)?;
        let script_raw: String = args.req(0)?;
        let tail = args.rest_strings(1)?;
        let (draft, context) = read_invocation_input(&cwd, args, &tail)?;
        let script = resolve_target(&cwd, &script_raw);
        let overlays: Vec<PathBuf> = args
            .get_flag_strings("overlay")?
            .into_iter()
            .map(|p| resolve_path(&cwd, &p))
            .collect();
        let http = args
            .get_flag::<String>("http")?
            .map(|p| resolve_path(&cwd, &p));
        let protocol = args
            .get_flag::<String>("protocol")?
            .map(|p| resolve_path(&cwd, &p));
        let mapping = protocol.as_deref().or(http.as_deref());
        let mut facts = context
            .as_ref()
            .map(crate::MiseContext::spec_context)
            .unwrap_or_default();
        if facts.usage_env.is_none() {
            facts.usage_env = Some(env.clone());
        }

        let mut report = if script.extension().is_some_and(|ext| ext == "kdl") {
            let explain = |words: &[String]| {
                crate::explain::wrapper::wrapper(&script, &overlays, mapping, words, &facts)
            };
            if let Some(draft) = &draft {
                let tree = crate::explain::wrapper::model_declarations(
                    &script, &overlays, mapping, &facts,
                )
                .and_then(|assembled| nusage_model::task_model(&assembled, &facts))
                .map_err(|e| err_at(e.to_string(), span))?;
                draft.preview(&tree, &[], explain)
            } else {
                explain(&tail)
            }
        } else if mapping.is_some() || !overlays.is_empty() {
            return Err(err_at(
                "overlays and protocol mappings require a spec file",
                span,
            ));
        } else {
            let task = crate::task_surface::Surface::resolve_in_env(
                &script,
                context.as_ref(),
                &cwd,
                Some(&env),
            )
            .map_err(|e| err_at(e.to_string(), span))?;
            match (&draft, task) {
                (Some(draft), task) => {
                    draft.for_target_in_env(&script, context.as_ref(), task, Some(&env))
                }
                (None, Some(task)) => task.explain(&tail),
                (None, None) => crate::explain::script(&script, &tail, &facts),
            }
        }
        .map_err(|e| err_at(e.to_string(), span))?;

        if draft.is_none() {
            crate::explain::attach(&mut report);
        }
        let json = serde_json::to_value(&report).map_err(|e| err_at(e.to_string(), span))?;
        Ok(PipelineData::value(value::from_json(json, span), None))
    }
}

/// In-process `nus plan` returning a native structured Nu record (or residual script string with `--residual`).
#[derive(Clone)]
pub struct Plan(Declared);

impl Plan {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::from_spec(tree, &["plan"])?))
    }
}

impl Run for Plan {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        _input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let cwd = PathBuf::from(cx.cwd()?);
        let env = super::hotpaths::env_map(cx)?;
        let script_raw: String = args.req(0)?;
        let tail = args.rest_strings(1)?;
        let (draft, context) = read_invocation_input(&cwd, args, &tail)?;
        let script = resolve_target(&cwd, &script_raw);
        let specs: Vec<PathBuf> = args
            .get_flag_strings("spec")?
            .into_iter()
            .map(|p| resolve_path(&cwd, &p))
            .collect();
        let tools = args.get_flag_strings("tool")?;
        let capabilities = args.get_flag_strings("capability")?;
        let mut vars = BTreeMap::new();
        for raw in args.get_flag_strings("var")? {
            let (k, v) = crate::plan::parse_kv(&raw).map_err(|e| err_at(e, span))?;
            vars.insert(k, v);
        }
        let args_json = match args.get_flag::<String>("args-json")? {
            Some(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(serde_json::Value::Object(map)) => Some(map),
                Ok(_) => return Err(err_at("--args-json must be a JSON object", span)),
                Err(err) => return Err(err_at(format!("invalid --args-json: {err}"), span)),
            },
            None => None,
        };
        if draft.is_some() && args_json.is_some() {
            return Err(err_at(
                "supply either a draft, --args-json or arguments",
                span,
            ));
        }
        let pipeline_input = match args.get_flag::<String>("input-json")? {
            Some(raw) => {
                let value = serde_json::from_str::<serde_json::Value>(&raw)
                    .map_err(|err| err_at(format!("invalid --input-json: {err}"), span))?;
                crate::PipelineInput::Present { value }
            }
            None => crate::PipelineInput::Absent,
        };
        let workspace_root = args
            .get_flag::<String>("workspace")?
            .map(|p| resolve_path(&cwd, &p));
        let options = crate::PlanOptions {
            specs,
            tools,
            vars,
            capabilities,
            args_json,
            pipeline_input,
            cli_args: tail,
            workspace_root,
            context,
            mise: false,
        };
        let report = crate::plan::plan_with_draft_in(
            &script,
            &options,
            draft.as_ref(),
            Some(&cwd),
            Some(&env),
        )
        .map_err(|e| err_at(e.to_string(), span))?;
        if args.has_flag("strict") {
            let has_err = report.diagnostics.iter().any(|d| d.level == "error");
            let has_undeclared = !report.static_audit.tools.undeclared.is_empty();
            let is_unsupported = report.analysis.kind == crate::AnalysisKind::Unsupported;
            let is_unknown = report.analysis.effect_status == crate::EffectStatus::Unknown
                || report.partial_eval.verdict == "unknown";
            let unparseable = !report.partial_eval.residual_parses;
            if has_err || has_undeclared || is_unsupported || is_unknown || unparseable {
                return Err(err_at(
                    "strict plan check failed (error diagnostics, undeclared tools, unsupported/unknown analysis, or unparseable residual)",
                    span,
                ));
            }
        }
        if args.has_flag("residual") {
            return Ok(PipelineData::value(
                Value::string(report.partial_eval.residual_script, span),
                None,
            ));
        }
        let json = serde_json::to_value(&report).map_err(|e| err_at(e.to_string(), span))?;
        Ok(PipelineData::value(value::from_json(json, span), None))
    }
}

/// In-process `nus model` returning the command tree model as a native structured Nu record.
#[derive(Clone)]
pub struct Model(Declared);

impl Model {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::from_spec(tree, &["model"])?))
    }
}

impl Run for Model {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        _input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let cwd = PathBuf::from(cx.cwd()?);
        let env = super::hotpaths::env_map(cx)?;
        let source_raw: String = args.req(0)?;
        let source = resolve_target(&cwd, &source_raw);
        let context_path = args
            .get_flag::<String>("context")?
            .map(|p| resolve_path(&cwd, &p));
        let context_json = args.get_flag::<String>("context-json")?;
        let context = crate::cli::read_context(context_path.as_deref(), context_json.as_deref())
            .map_err(|e| err_at(e, span))?;
        let overlays: Vec<PathBuf> = args
            .get_flag_strings("overlay")?
            .into_iter()
            .map(|p| resolve_path(&cwd, &p))
            .collect();
        let http = args
            .get_flag::<String>("http")?
            .map(|p| resolve_path(&cwd, &p));
        let protocol = args
            .get_flag::<String>("protocol")?
            .map(|p| resolve_path(&cwd, &p));
        let mapping = protocol.as_deref().or(http.as_deref());

        let doc = if let Some(task) = crate::task_surface::Surface::resolve_in_env(
            &source,
            context.as_ref(),
            &cwd,
            Some(&env),
        )
        .map_err(|e| err_at(e.to_string(), span))?
        {
            if !overlays.is_empty() || mapping.is_some() {
                return Err(err_at(
                    "overlays and protocol mappings require a spec file",
                    span,
                ));
            }
            task.model_value()
        } else {
            let mut spec_ctx = context.unwrap_or_default().spec_context();
            if spec_ctx.usage_env.is_none() {
                spec_ctx.usage_env = Some(env);
            }
            crate::model_value_with_context(&source, &overlays, mapping, &spec_ctx)
        }
        .map_err(|e| err_at(e.to_string(), span))?;

        Ok(PipelineData::value(value::from_json(doc, span), None))
    }
}

/// In-process `nus parse` returning the native `$usage` record directly, preserving native `datetime`, `duration`, `filesize`, and `binary` values.
#[derive(Clone)]
pub struct Parse(Declared);

impl Parse {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::from_spec(tree, &["parse"])?))
    }
}

impl Run for Parse {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        _input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let cwd = PathBuf::from(cx.cwd()?);
        let env = super::hotpaths::env_map(cx)?;
        let script_raw: String = args.req(0)?;
        let script = resolve_path(&cwd, &script_raw);
        let tail = args.rest_strings(1)?;
        let context_json = args.get_flag::<String>("context-json")?;
        let mut context =
            crate::cli::facts(context_json.as_deref()).map_err(|e| err_at(e, span))?;
        if context.usage_env.is_none() {
            context.usage_env = Some(env);
        }
        match crate::parse_with_context(&script, &tail, Some(&context))
            .map_err(|e| err_at(e.to_string(), span))?
        {
            crate::Parsed::Record(record) => Ok(PipelineData::value(record, None)),
            crate::Parsed::Help(page) => Ok(PipelineData::value(Value::string(page, span), None)),
            crate::Parsed::Rejected(why) => Err(err_at(why, span)),
        }
    }
}

/// In-process `nus inspect` returning the script's resolved calls and findings as a native Nu record.
#[derive(Clone)]
pub struct Inspect(Declared);

impl Inspect {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::from_spec(tree, &["inspect"])?))
    }
}

impl Run for Inspect {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        _input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let cwd = PathBuf::from(cx.cwd()?);
        let env = super::hotpaths::env_map(cx)?;
        let script_raw: String = args.req(0)?;
        let script = resolve_path(&cwd, &script_raw);
        let specs: Vec<PathBuf> = args
            .get_flag_strings("spec")?
            .into_iter()
            .map(|p| resolve_path(&cwd, &p))
            .collect();
        let context_path = args
            .get_flag::<String>("context")?
            .map(|p| resolve_path(&cwd, &p));
        let context_json = args.get_flag::<String>("context-json")?;
        let mut context =
            crate::cli::read_context(context_path.as_deref(), context_json.as_deref())
                .map_err(|e| err_at(e, span))?
                .unwrap_or_default()
                .spec_context();
        if context.usage_env.is_none() {
            context.usage_env = Some(env.clone());
        }
        let inspection = crate::inspect::with_context_in(&script, &context, &specs, Some(&env))
            .map_err(|e| err_at(e.to_string(), span))?;
        Ok(PipelineData::value(
            value::from_json(inspection, span),
            None,
        ))
    }
}

/// In-process `nus search` returning a task type's search suggestions directly as native Nu values.
#[derive(Clone)]
pub struct Search(Declared);

impl Search {
    pub fn new(tree: &CommandTree) -> Result<Self, String> {
        Ok(Self(Declared::from_spec(tree, &["search"])?))
    }
}

impl Run for Search {
    fn declared(&self) -> &Declared {
        &self.0
    }

    fn run(
        &self,
        cx: &dyn Context,
        args: &Args,
        _input: PipelineData,
    ) -> Result<PipelineData, LabeledError> {
        let span = args.head;
        let cwd = PathBuf::from(cx.cwd()?);
        let env = super::hotpaths::env_map(cx)?;
        let task: String = args.req(0)?;
        let prefix = args.opt::<String>(1)?.unwrap_or_default();
        if !nusage_spec::is_task_type_name(&task) {
            return Err(err_at("expected a colon-scoped task type", span));
        }
        let context_json = args.get_flag::<String>("context-json")?;
        let mut providers = if let Some(raw) = context_json.as_deref() {
            crate::cli::facts(Some(raw))
                .map_err(|e| err_at(e, span))?
                .task_types
        } else {
            crate::mise_host::search_provider_in_env(&task, &cwd, Some(&env))
                .map_err(|e| err_at(e, span))?
        };
        let supplied = providers.remove(&task).ok_or_else(|| {
            err_at(
                format!("task type {task} missing from supplied context"),
                span,
            )
        })?;
        let tt =
            nusage_model::TaskType::from_module(&task, &supplied).map_err(|e| err_at(e, span))?;
        let rows = crate::interpret::search_value_in(&tt, &prefix, Some(&cwd), Some(&env))
            .map_err(|e| err_at(e, span))?;
        Ok(PipelineData::value(rows, None))
    }
}
