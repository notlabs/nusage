//! `nus lsp`: Nushell's language server for the scripts nusage runs.
//! It stands between an editor and the `nu --lsp` it starts.
//! A document whose shebang names `nus` reaches Nushell with its first line replaced by the line `nus prelude` writes ([`crate::prelude`]), which imports the modules its calls name, binds `$usage` with its type and defines the shadows of the scripts it calls, so Nushell checks the script as nusage runs it.
//! Every other line is the editor's own, so a position there means the same on both sides.
//! Line 0 is the editor's, and what Nushell says about it is about the prelude: a request there is answered here, a result there is dropped, or, for a definition, led to what the prelude stands for, a shadow to its script and `$usage` to the header.
//! What the header and the calls get wrong joins Nushell's diagnostics.
//! Any other document passes as it is.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use nusage_model::HandlerView;
use nusage_spec::Texts;
use serde_json::{Value as Json, json};

use crate::prelude::{self, Analysis, AnalysisCache};

mod handlers;
#[cfg(test)]
mod navigation_tests;

/// Serve on standard input and output, with `nu --lsp` and `args` behind; the exit code is Nushell's.
pub fn serve(args: &[String]) -> io::Result<i32> {
    serve_with_specs(args, &[])
}

/// Like [`serve`], pre-loading additional `.usage.kdl` spec files into the static error catalog.
pub fn serve_with_specs(args: &[String], specs: &[PathBuf]) -> io::Result<i32> {
    let mut nu = Command::new(crate::nu::real_nu())
        .arg("--lsp")
        .args(args)
        .env(crate::nu::SERVING, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|err| io::Error::new(err.kind(), format!("cannot start `nu --lsp`: {err}")))?;
    let mut to_nu = nu.stdin.take().expect("piped");
    let from_nu = nu.stdout.take().expect("piped");
    let state = Arc::new(Mutex::new(State::with_specs(specs)));
    let editor = Arc::new(Mutex::new(io::stdout()));

    let answers = {
        let state = Arc::clone(&state);
        let editor = Arc::clone(&editor);
        std::thread::spawn(move || -> io::Result<()> {
            let mut from_nu = BufReader::new(from_nu);
            while let Some(message) = read_message(&mut from_nu)? {
                if let Some(message) = state.lock().expect("state").nu_says(message) {
                    write_message(&mut *editor.lock().expect("editor"), &message)?;
                }
            }
            Ok(())
        })
    };

    // Whether the editor said `exit`.
    let exited = (|| -> io::Result<bool> {
        let mut stdin = BufReader::new(io::stdin().lock());
        while let Some(message) = read_message(&mut stdin)? {
            // An editor may keep its end open until the server is gone.
            let exit = message.get("method").and_then(Json::as_str) == Some("exit");
            let step = state.lock().expect("state").prepare_editor_message(message);
            let routed = match step {
                EditorStep::Immediate(routed) => routed,
                EditorStep::Work(work) => {
                    // Run heavy parsing and static analysis outside `Mutex<State>` so `nu --lsp` replies never block.
                    let completed = run_editor_work(work);
                    state.lock().expect("state").finish_editor_work(completed)
                }
            };
            for message in routed.to_editor {
                write_message(&mut *editor.lock().expect("editor"), &message)?;
            }
            for message in routed.to_nu {
                write_message(&mut to_nu, &message)?;
            }
            if exit {
                return Ok(true);
            }
        }
        Ok(false)
    })();
    drop(to_nu);
    // Nushell's server waits for `exit` however its input ends, so one the editor left
    // without saying it is stopped here.
    if !matches!(exited, Ok(true)) {
        // One that is gone already is as good.
        nu.kill().ok();
    }
    let answered = answers.join().expect("the answering thread");
    let code = nu.wait()?.code().unwrap_or(1);
    exited?;
    answered?;
    Ok(code)
}

/// Where messages go once read from the editor.
#[derive(Default)]
struct Routed {
    to_nu: Vec<Json>,
    to_editor: Vec<Json>,
}

/// A document the editor has open.
struct Document {
    path: PathBuf,
    /// The editor's text.
    text: String,
    /// Strictly monotonic version sent to `nu --lsp` (including synthetic cross-file `didChange` updates).
    nu_version: i64,
    /// Internal edit counter incremented on each open/change so stale background work is discarded.
    revision: u64,
    /// Whether this document is a Nushell file that `nu --lsp` publishes diagnostics for.
    is_nu: bool,
    /// While its shebang names `nus`, what Nushell sees in place of the first line.
    analysis: Option<Analysis>,
    /// Last successfully resolved static handler views, retained across transient syntax errors (e.g. trailing `.`).
    last_handlers: Vec<HandlerView>,
    /// Hash of the document's `#USAGE`/`#NUSAGE` header lines when `last_handlers` was captured.
    last_header_hash: u64,
}

struct PendingRequest {
    method: String,
    uri: Option<String>,
    previous_result_id: Option<String>,
}

#[derive(Default)]
struct State {
    documents: HashMap<String, Document>,
    /// The editor's requests Nushell has yet to answer, by id: their method, document, and optional delta baseline id.
    pending: HashMap<String, PendingRequest>,
    /// Precomputed `nus` code actions waiting to be merged if `nu --lsp` also supports `textDocument/codeAction`.
    pending_code_actions: HashMap<String, Vec<Json>>,
    /// What Nushell last said of each document, as the editor is to see it.
    diagnostics: HashMap<String, Vec<Json>>,
    /// Normalized Nu pull-diagnostic baselines keyed by `(uri, result_id)` so `unchanged` replies never lose cached Nu diagnostics.
    diagnostic_baselines: HashMap<(String, String), Vec<Json>>,
    /// Unfiltered semantic tokens data last returned by `nu --lsp` keyed by `(uri, result_id)` (for `full/delta`).
    raw_semantic_tokens: HashMap<(String, String), Vec<u64>>,
    /// How a position counts characters on a line, as Nushell agreed with the editor.
    encoding: Encoding,
    /// Error-catalog spec paths passed via `nus lsp --spec`.
    cli_specs: Vec<PathBuf>,
    /// Error-catalog spec paths supplied via `initializationOptions` or `workspace/didChangeConfiguration`.
    config_specs: Vec<PathBuf>,
    /// Workspace root directories announced during `initialize`.
    workspace_roots: Vec<PathBuf>,
    /// Whether `nu --lsp` advertised `codeActionProvider`.
    nu_supports_code_action: bool,
    /// Whether `nu --lsp` advertised `diagnosticProvider`.
    nu_supports_pull_diagnostics: bool,
    /// Memoized sibling script specs, bindings, and loaded spec catalogs.
    cache: Arc<Mutex<AnalysisCache>>,
    /// Single-entry cache for trailing-`.` handler completion at `(uri, text_hash, offset)`.
    dot_completion_cache: Option<((String, u64, usize), Option<Json>)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Encoding {
    Utf8,
    #[default]
    Utf16,
    Utf32,
}

enum EditorStep {
    Immediate(Routed),
    Work(Box<EditorWork>),
}

struct RefreshTarget {
    uri: String,
    path: PathBuf,
    text: String,
    revision: u64,
    incoming_version: Option<i64>,
}

enum EditorWork {
    AnalyzeAndRefresh {
        message: Json,
        primary: Option<RefreshTarget>,
        dependents: Vec<RefreshTarget>,
        texts: Texts,
        specs: Vec<PathBuf>,
        cache: Arc<Mutex<AnalysisCache>>,
        was_analysed: bool,
        kind: RefreshKind,
        /// Pre-built editor notifications to emit before work results (e.g. clearing a closed doc's diagnostics).
        early_to_editor: Vec<Json>,
    },
    DotCompletion {
        id: Json,
        uri: String,
        original_message: Json,
        doc_path: PathBuf,
        doc_text: String,
        doc_text_hash: u64,
        offset: usize,
        encoding: Encoding,
        texts: Texts,
        candidates: Vec<handlers::DotCandidate>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RefreshKind {
    DidOpen,
    DidChange,
    DidClose,
    ExternalChange,
}

struct PrimaryAnalyzed {
    uri: String,
    revision: u64,
    text: String,
    incoming_version: Option<i64>,
    analysis: Option<Analysis>,
}

struct AnalyzedWork {
    message: Json,
    primary: Option<PrimaryAnalyzed>,
    dependents: Vec<(String, u64, Option<Analysis>)>,
    was_analysed: bool,
    kind: RefreshKind,
    early_to_editor: Vec<Json>,
}

struct DotCompletionWork {
    id: Json,
    uri: String,
    original_message: Json,
    cache_key: (String, u64, usize),
    items: Option<Json>,
}

enum CompletedWork {
    Analyzed(Box<AnalyzedWork>),
    DotCompletion(Box<DotCompletionWork>),
}

fn run_editor_work(work: Box<EditorWork>) -> CompletedWork {
    match *work {
        EditorWork::AnalyzeAndRefresh {
            message,
            primary,
            dependents,
            texts,
            specs,
            cache,
            was_analysed,
            kind,
            early_to_editor,
        } => {
            let mut cache_guard = cache.lock().expect("analysis cache");
            let offline = crate::SpecContext::default();
            let primary_out = primary.map(|target| {
                let analysis = prelude::analyze_with_cache(
                    &target.path,
                    &target.text,
                    &texts,
                    &specs,
                    None,
                    Some(&offline),
                    Some(&mut cache_guard),
                )
                .ok();
                PrimaryAnalyzed {
                    uri: target.uri,
                    revision: target.revision,
                    text: target.text,
                    incoming_version: target.incoming_version,
                    analysis,
                }
            });
            let mut dep_out = Vec::with_capacity(dependents.len());
            for target in dependents {
                let analysis = prelude::analyze_with_cache(
                    &target.path,
                    &target.text,
                    &texts,
                    &specs,
                    None,
                    Some(&offline),
                    Some(&mut cache_guard),
                )
                .ok();
                dep_out.push((target.uri, target.revision, analysis));
            }
            CompletedWork::Analyzed(Box::new(AnalyzedWork {
                message,
                primary: primary_out,
                dependents: dep_out,
                was_analysed,
                kind,
                early_to_editor,
            }))
        }
        EditorWork::DotCompletion {
            id,
            uri,
            original_message,
            doc_path,
            doc_text,
            doc_text_hash,
            offset,
            encoding,
            texts,
            candidates,
        } => {
            let items = handlers::compute_dot_completion(
                &doc_path,
                &doc_text,
                offset,
                encoding,
                texts,
                &candidates,
            );
            let cache_key = (uri.clone(), doc_text_hash, offset);
            CompletedWork::DotCompletion(Box::new(DotCompletionWork {
                id,
                uri,
                original_message,
                cache_key,
                items,
            }))
        }
    }
}

impl State {
    fn with_specs(specs: &[PathBuf]) -> Self {
        Self {
            cli_specs: specs.to_vec(),
            ..Self::default()
        }
    }

    #[cfg(test)]
    fn editor_says(&mut self, message: Json) -> Routed {
        match self.prepare_editor_message(message) {
            EditorStep::Immediate(routed) => routed,
            EditorStep::Work(work) => {
                let completed = run_editor_work(work);
                self.finish_editor_work(completed)
            }
        }
    }

    fn effective_specs(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let resolve_spec = |raw: &Path| -> PathBuf {
            if raw.is_absolute() {
                raw.to_path_buf()
            } else if let Some(root) = self.workspace_roots.first() {
                root.join(raw)
            } else {
                raw.to_path_buf()
            }
        };
        for p in self.cli_specs.iter().chain(&self.config_specs) {
            let resolved = resolve_spec(p);
            if !out.contains(&resolved) {
                out.push(resolved);
            }
        }
        out
    }

    fn prepare_editor_message(&mut self, mut message: Json) -> EditorStep {
        let method = message
            .get("method")
            .and_then(Json::as_str)
            .map(str::to_string);
        let uri = message
            .pointer("/params/textDocument/uri")
            .and_then(Json::as_str)
            .map(str::to_string);
        let Some(method) = method else {
            // The editor answering Nushell.
            return EditorStep::Immediate(Routed {
                to_nu: vec![message],
                to_editor: Vec::new(),
            });
        };

        if let Some(id) = message.get("id").cloned() {
            if method == "initialize" {
                self.capture_initialize_params(&message);
                self.pending.insert(
                    id.to_string(),
                    PendingRequest {
                        method,
                        uri,
                        previous_result_id: None,
                    },
                );
                return EditorStep::Immediate(Routed {
                    to_nu: vec![message],
                    to_editor: Vec::new(),
                });
            }
            if method == "textDocument/codeAction"
                && let Some(uri_str) = uri.as_deref()
            {
                let actions = self.code_actions(uri_str, &message["params"]);
                if !self.nu_supports_code_action {
                    return EditorStep::Immediate(Routed {
                        to_nu: Vec::new(),
                        to_editor: vec![json!({"jsonrpc": "2.0", "id": id, "result": actions})],
                    });
                }
                if !actions.is_empty() {
                    self.pending_code_actions.insert(id.to_string(), actions);
                }
                self.pending.insert(
                    id.to_string(),
                    PendingRequest {
                        method,
                        uri,
                        previous_result_id: None,
                    },
                );
                return EditorStep::Immediate(Routed {
                    to_nu: vec![message],
                    to_editor: Vec::new(),
                });
            }
            if method == "textDocument/diagnostic"
                && let Some(uri_str) = uri.as_deref()
            {
                if !self.nu_supports_pull_diagnostics {
                    let items = self.current_diagnostics(uri_str);
                    return EditorStep::Immediate(Routed {
                        to_nu: Vec::new(),
                        to_editor: vec![json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"kind": "full", "items": items},
                        })],
                    });
                }
                let mut previous_result_id = message
                    .pointer("/params/previousResultId")
                    .and_then(Json::as_str)
                    .map(str::to_string);
                if let Some(ref rid) = previous_result_id
                    && !self
                        .diagnostic_baselines
                        .contains_key(&(uri_str.to_string(), rid.clone()))
                {
                    // Fall back to a full upstream report whenever we lack the baseline for `previousResultId`.
                    if let Some(params) = message.get_mut("params").and_then(Json::as_object_mut) {
                        params.remove("previousResultId");
                    }
                    previous_result_id = None;
                }
                self.pending.insert(
                    id.to_string(),
                    PendingRequest {
                        method,
                        uri,
                        previous_result_id,
                    },
                );
                return EditorStep::Immediate(Routed {
                    to_nu: vec![message],
                    to_editor: Vec::new(),
                });
            }
            if method == "textDocument/semanticTokens/full/delta"
                && let Some(uri_str) = uri.as_deref()
            {
                let mut previous_result_id = message
                    .pointer("/params/previousResultId")
                    .and_then(Json::as_str)
                    .map(str::to_string);
                let mut forwarded_method = method;
                if self.analysed(uri_str).is_some()
                    && previous_result_id.as_ref().is_none_or(|rid| {
                        !self
                            .raw_semantic_tokens
                            .contains_key(&(uri_str.to_string(), rid.clone()))
                    })
                {
                    if let Some(params) = message.get_mut("params").and_then(Json::as_object_mut) {
                        params.remove("previousResultId");
                    }
                    message["method"] = Json::String("textDocument/semanticTokens/full".into());
                    forwarded_method = "textDocument/semanticTokens/full".into();
                    previous_result_id = None;
                }
                self.pending.insert(
                    id.to_string(),
                    PendingRequest {
                        method: forwarded_method,
                        uri,
                        previous_result_id,
                    },
                );
                return EditorStep::Immediate(Routed {
                    to_nu: vec![message],
                    to_editor: Vec::new(),
                });
            }
            if method == "textDocument/semanticTokens/range"
                && let Some(uri_str) = uri.as_deref()
                && self.analysed(uri_str).is_some()
                && message
                    .pointer("/params/range/end/line")
                    .and_then(Json::as_u64)
                    == Some(0)
            {
                return EditorStep::Immediate(Routed {
                    to_nu: Vec::new(),
                    to_editor: vec![json!({"jsonrpc": "2.0", "id": id, "result": {"data": []}})],
                });
            }
            let on_line_0 = message
                .pointer("/params/position/line")
                .and_then(Json::as_u64)
                == Some(0);
            if on_line_0
                && uri
                    .as_deref()
                    .is_some_and(|uri| self.analysed(uri).is_some())
            {
                return EditorStep::Immediate(Routed {
                    to_nu: Vec::new(),
                    to_editor: vec![json!({"jsonrpc": "2.0", "id": id, "result": null})],
                });
            }
            if let Some(uri_str) = uri.as_deref()
                && let Some(position) = message.pointer("/params/position")
            {
                if method == "textDocument/hover"
                    && let Some(hover) = self.hover_request(uri_str, position)
                {
                    return EditorStep::Immediate(Routed {
                        to_nu: Vec::new(),
                        to_editor: vec![json!({"jsonrpc": "2.0", "id": id, "result": hover})],
                    });
                }
                if method == "textDocument/completion" {
                    match self.prepare_completion_request(uri_str, position, &id, &message) {
                        handlers::CompletionPlan::Immediate(result) => {
                            return EditorStep::Immediate(Routed {
                                to_nu: Vec::new(),
                                to_editor: vec![
                                    json!({"jsonrpc": "2.0", "id": id, "result": result}),
                                ],
                            });
                        }
                        handlers::CompletionPlan::DotWork(work) => {
                            return EditorStep::Work(work);
                        }
                        handlers::CompletionPlan::Forward => {}
                    }
                } else if let Some(result) = self.handler_request(&method, uri_str, position) {
                    return EditorStep::Immediate(Routed {
                        to_nu: Vec::new(),
                        to_editor: vec![json!({"jsonrpc": "2.0", "id": id, "result": result})],
                    });
                }
            }
            self.pending.insert(
                id.to_string(),
                PendingRequest {
                    method,
                    uri,
                    previous_result_id: None,
                },
            );
            return EditorStep::Immediate(Routed {
                to_nu: vec![message],
                to_editor: Vec::new(),
            });
        }

        match method.as_str() {
            "textDocument/didOpen" => {
                let opened = message.pointer("/params/textDocument").cloned();
                if let Some(opened) = opened
                    && let (Some(uri_str), Some(text)) = (
                        opened.get("uri").and_then(Json::as_str),
                        opened.get("text").and_then(Json::as_str),
                    )
                    && let Some(path) = path_of(uri_str)
                {
                    let version = opened.get("version").and_then(Json::as_i64).unwrap_or(1);
                    let language_id = opened
                        .get("languageId")
                        .and_then(Json::as_str)
                        .unwrap_or("");
                    let is_nu = path.extension().and_then(|e| e.to_str()) == Some("nu")
                        || matches!(language_id, "nu" | "nushell");
                    let document = Document {
                        path: path.clone(),
                        text: text.to_string(),
                        nu_version: version,
                        revision: 1,
                        is_nu,
                        analysis: None,
                        last_handlers: Vec::new(),
                        last_header_hash: 0,
                    };
                    self.documents.insert(uri_str.to_string(), document);
                    self.diagnostics.remove(uri_str);
                    self.dot_completion_cache = None;
                    let texts = self.texts("");
                    let dependents =
                        self.collect_dependent_targets(Some(uri_str), std::slice::from_ref(&path));
                    let primary = RefreshTarget {
                        uri: uri_str.to_string(),
                        path,
                        text: text.to_string(),
                        revision: 1,
                        incoming_version: Some(version),
                    };
                    return EditorStep::Work(Box::new(EditorWork::AnalyzeAndRefresh {
                        message,
                        primary: Some(primary),
                        dependents,
                        texts,
                        specs: self.effective_specs(),
                        cache: Arc::clone(&self.cache),
                        was_analysed: false,
                        kind: RefreshKind::DidOpen,
                        early_to_editor: Vec::new(),
                    }));
                }
            }
            "textDocument/didChange" => {
                if let Some(uri_str) = uri.as_deref()
                    && let Some(changes) = message
                        .pointer("/params/contentChanges")
                        .and_then(Json::as_array)
                        .cloned()
                {
                    let encoding = self.encoding;
                    let incoming_ver = message
                        .pointer("/params/textDocument/version")
                        .and_then(Json::as_i64);
                    // Stage the new text without mutating `document.text` until analysis finishes,
                    // keeping `document.text` and `document.analysis` consistent for concurrent `nu_says` calls.
                    let target_info = if let Some(document) = self.documents.get_mut(uri_str) {
                        let mut staged = document.text.clone();
                        for change in &changes {
                            apply_change_to_text(&mut staged, change, encoding);
                        }
                        document.revision = document.revision.wrapping_add(1);
                        Some((
                            document.path.clone(),
                            staged,
                            document.revision,
                            document.analysis.is_some(),
                        ))
                    } else {
                        None
                    };
                    if let Some((path, text, revision, was_analysed)) = target_info {
                        let mut texts = self.texts(uri_str);
                        texts.insert(path.clone(), text.clone());
                        let dependents = self
                            .collect_dependent_targets(Some(uri_str), std::slice::from_ref(&path));
                        let primary = RefreshTarget {
                            uri: uri_str.to_string(),
                            path,
                            text,
                            revision,
                            incoming_version: incoming_ver,
                        };
                        return EditorStep::Work(Box::new(EditorWork::AnalyzeAndRefresh {
                            message,
                            primary: Some(primary),
                            dependents,
                            texts,
                            specs: self.effective_specs(),
                            cache: Arc::clone(&self.cache),
                            was_analysed,
                            kind: RefreshKind::DidChange,
                            early_to_editor: Vec::new(),
                        }));
                    }
                }
            }
            "textDocument/didClose" => {
                if let Some(uri_str) = uri.as_deref()
                    && let Some(document) = self.documents.remove(uri_str)
                {
                    self.diagnostics.remove(uri_str);
                    self.diagnostic_baselines.retain(|(u, _), _| u != uri_str);
                    self.raw_semantic_tokens.retain(|(u, _), _| u != uri_str);
                    self.dot_completion_cache = None;
                    let mut early_to_editor = Vec::new();
                    if document.analysis.is_some() || self.has_handler(&document.path) {
                        early_to_editor.push(self.publish(uri_str));
                    }
                    self.cache
                        .lock()
                        .expect("analysis cache")
                        .invalidate_path(&document.path);
                    let dependents = self.collect_dependent_targets(
                        Some(uri_str),
                        std::slice::from_ref(&document.path),
                    );
                    if dependents.is_empty() {
                        return EditorStep::Immediate(Routed {
                            to_nu: vec![message],
                            to_editor: early_to_editor,
                        });
                    }
                    let texts = self.texts("");
                    return EditorStep::Work(Box::new(EditorWork::AnalyzeAndRefresh {
                        message,
                        primary: None,
                        dependents,
                        texts,
                        specs: self.effective_specs(),
                        cache: Arc::clone(&self.cache),
                        was_analysed: false,
                        kind: RefreshKind::DidClose,
                        early_to_editor,
                    }));
                }
            }
            "workspace/didChangeWatchedFiles" => {
                let changed_paths: Vec<PathBuf> = message
                    .pointer("/params/changes")
                    .and_then(Json::as_array)
                    .map(|changes| {
                        changes
                            .iter()
                            .filter_map(|c| c.get("uri").and_then(Json::as_str))
                            .filter_map(path_of)
                            .collect()
                    })
                    .unwrap_or_default();
                let relevant: Vec<PathBuf> = changed_paths
                    .into_iter()
                    .filter(|p| {
                        let abs = std::path::absolute(p).unwrap_or_else(|_| p.clone());
                        let is_open = self.documents.values().any(|doc| {
                            std::path::absolute(&doc.path).unwrap_or_else(|_| doc.path.clone())
                                == abs
                        });
                        (is_watched_dependency(p) && !is_open) || is_workspace_config_or_spec(p)
                    })
                    .collect();
                if !relevant.is_empty() {
                    {
                        let mut cache = self.cache.lock().expect("analysis cache");
                        for p in &relevant {
                            cache.invalidate_path(p);
                        }
                    }
                    self.dot_completion_cache = None;
                    let dependents = self.collect_dependent_targets(None, &relevant);
                    if !dependents.is_empty() {
                        let texts = self.texts("");
                        return EditorStep::Work(Box::new(EditorWork::AnalyzeAndRefresh {
                            message,
                            primary: None,
                            dependents,
                            texts,
                            specs: self.effective_specs(),
                            cache: Arc::clone(&self.cache),
                            was_analysed: false,
                            kind: RefreshKind::ExternalChange,
                            early_to_editor: Vec::new(),
                        }));
                    }
                }
            }
            "workspace/didChangeConfiguration" => {
                if let Some(specs) = extract_specs_from_settings(&message["params"]["settings"])
                    && specs != self.config_specs
                {
                    self.config_specs = specs;
                    self.cache.lock().expect("analysis cache").invalidate();
                    self.dot_completion_cache = None;
                    let dependents = self.all_analysed_targets();
                    if !dependents.is_empty() {
                        let texts = self.texts("");
                        return EditorStep::Work(Box::new(EditorWork::AnalyzeAndRefresh {
                            message,
                            primary: None,
                            dependents,
                            texts,
                            specs: self.effective_specs(),
                            cache: Arc::clone(&self.cache),
                            was_analysed: false,
                            kind: RefreshKind::ExternalChange,
                            early_to_editor: Vec::new(),
                        }));
                    }
                }
            }
            _ => {}
        }

        EditorStep::Immediate(Routed {
            to_nu: vec![message],
            to_editor: Vec::new(),
        })
    }

    fn finish_editor_work(&mut self, completed: CompletedWork) -> Routed {
        match completed {
            CompletedWork::DotCompletion(work) => {
                let DotCompletionWork {
                    id,
                    uri,
                    original_message,
                    cache_key,
                    items,
                } = *work;
                self.dot_completion_cache = Some((cache_key, items.clone()));
                if let Some(result) = items {
                    Routed {
                        to_nu: Vec::new(),
                        to_editor: vec![json!({"jsonrpc": "2.0", "id": id, "result": result})],
                    }
                } else {
                    self.pending.insert(
                        id.to_string(),
                        PendingRequest {
                            method: "textDocument/completion".into(),
                            uri: Some(uri),
                            previous_result_id: None,
                        },
                    );
                    Routed {
                        to_nu: vec![original_message],
                        to_editor: Vec::new(),
                    }
                }
            }
            CompletedWork::Analyzed(analyzed) => {
                let AnalyzedWork {
                    mut message,
                    primary,
                    dependents,
                    was_analysed,
                    kind,
                    early_to_editor,
                } = *analyzed;
                let mut to_nu = Vec::new();
                let mut to_editor = early_to_editor;
                let mut sent_to_nu: BTreeSet<String> = BTreeSet::new();

                // 1. Commit primary document text + version + analysis atomically under lock and rewrite outgoing message text for `nu --lsp`.
                if let Some(PrimaryAnalyzed {
                    uri,
                    revision: rev,
                    text: new_text,
                    incoming_version: incoming_ver,
                    analysis,
                }) = primary
                    && let Some(doc) = self.documents.get_mut(&uri)
                    && doc.revision == rev
                {
                    doc.text = new_text;
                    self.dot_completion_cache = None;
                    if kind == RefreshKind::DidChange {
                        let next_ver = match incoming_ver {
                            Some(v) => (doc.nu_version + 1).max(v),
                            None => doc.nu_version + 1,
                        };
                        doc.nu_version = next_ver;
                        message["params"]["textDocument"]["version"] = json!(next_ver);
                        self.diagnostics.remove(&uri);
                    }
                    doc.set_analysis(analysis);
                    match kind {
                        RefreshKind::DidOpen => {
                            if doc.analysis.is_some() {
                                message["params"]["textDocument"]["text"] =
                                    Json::String(doc.seen());
                            }
                            if doc.is_nu {
                                sent_to_nu.insert(uri.clone());
                            }
                        }
                        RefreshKind::DidChange => {
                            if was_analysed || doc.analysis.is_some() {
                                message["params"]["contentChanges"] = json!([{"text": doc.seen()}]);
                                if doc.analysis.is_none() {
                                    self.diagnostics.remove(&uri);
                                }
                            }
                            if doc.is_nu {
                                sent_to_nu.insert(uri.clone());
                            }
                        }
                        RefreshKind::DidClose | RefreshKind::ExternalChange => {}
                    }
                }
                to_nu.push(message);

                // 2. Commit cross-file dependent updates; push synthetic `didChange` to `nu --lsp`
                // whenever another open document's `seen()` prelude changed!
                let mut publish_uris: BTreeSet<String> = BTreeSet::new();
                for (dep_uri, rev, analysis) in dependents {
                    let Some(doc) = self.documents.get_mut(&dep_uri) else {
                        continue;
                    };
                    if doc.revision != rev {
                        continue;
                    }
                    let old_seen = doc.seen();
                    doc.set_analysis(analysis);
                    let new_seen = doc.seen();
                    if doc.is_nu && new_seen != old_seen {
                        doc.nu_version += 1;
                        let version = doc.nu_version;
                        to_nu.push(json!({
                            "jsonrpc": "2.0",
                            "method": "textDocument/didChange",
                            "params": {
                                "textDocument": {"uri": dep_uri, "version": version},
                                "contentChanges": [{"text": new_seen}],
                            },
                        }));
                        self.diagnostics.remove(&dep_uri);
                        sent_to_nu.insert(dep_uri);
                    } else {
                        publish_uris.insert(dep_uri);
                    }
                }

                // Also publish handler-backing files whose declaring root was refreshed, unless
                // `nu --lsp` is already receiving an open/change for them (avoiding flicker).
                let handler_uris: Vec<String> = self
                    .documents
                    .iter()
                    .filter(|(uri, doc)| {
                        !sent_to_nu.contains(uri.as_str()) && self.has_handler(&doc.path)
                    })
                    .map(|(uri, _)| uri.clone())
                    .collect();
                for uri in handler_uris {
                    publish_uris.insert(uri);
                }

                for uri in publish_uris {
                    if !sent_to_nu.contains(&uri) && self.documents.contains_key(&uri) {
                        to_editor.push(self.publish(&uri));
                    }
                }

                Routed { to_nu, to_editor }
            }
        }
    }

    fn capture_initialize_params(&mut self, message: &Json) {
        if let Some(folders) = message
            .pointer("/params/workspaceFolders")
            .and_then(Json::as_array)
        {
            for folder in folders {
                if let Some(path) = folder.get("uri").and_then(Json::as_str).and_then(path_of)
                    && !self.workspace_roots.contains(&path)
                {
                    self.workspace_roots.push(path);
                }
            }
        }
        if self.workspace_roots.is_empty() {
            if let Some(path) = message
                .pointer("/params/rootUri")
                .and_then(Json::as_str)
                .and_then(path_of)
            {
                self.workspace_roots.push(path);
            } else if let Some(path) = message.pointer("/params/rootPath").and_then(Json::as_str) {
                self.workspace_roots.push(PathBuf::from(path));
            }
        }
        if let Some(specs) =
            extract_specs_from_settings(&message["params"]["initializationOptions"])
        {
            self.config_specs = specs;
        }
    }

    fn all_analysed_targets(&self) -> Vec<RefreshTarget> {
        self.documents
            .iter()
            .filter(|(_, doc)| doc.analysis.is_some())
            .map(|(uri, doc)| RefreshTarget {
                uri: uri.clone(),
                path: doc.path.clone(),
                text: doc.text.clone(),
                revision: doc.revision,
                incoming_version: None,
            })
            .collect()
    }

    /// Identify all open documents (excluding `changed_uri`) whose analysis may be affected by changes to `changed_paths`.
    fn collect_dependent_targets(
        &self,
        changed_uri: Option<&str>,
        changed_paths: &[PathBuf],
    ) -> Vec<RefreshTarget> {
        let global_refresh = changed_paths.iter().any(|p| {
            is_workspace_config_or_spec(p)
                || p.file_name().and_then(|n| n.to_str()) == Some("mod.nu")
        });
        let changed_abs: Vec<PathBuf> = changed_paths
            .iter()
            .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()))
            .collect();
        let mut out = Vec::new();
        for (uri, doc) in &self.documents {
            if changed_uri == Some(uri.as_str()) {
                continue;
            }
            let Some(analysis) = doc.analysis.as_ref() else {
                continue;
            };
            let affected = global_refresh
                || !analysis.handlers.is_empty()
                || analysis.header.is_some()
                || !doc.last_handlers.is_empty()
                || changed_abs
                    .iter()
                    .any(|changed| doc_depends_on_path(doc, analysis, changed));
            if affected {
                out.push(RefreshTarget {
                    uri: uri.clone(),
                    path: doc.path.clone(),
                    text: doc.text.clone(),
                    revision: doc.revision,
                    incoming_version: None,
                });
            }
        }
        out
    }

    fn nu_says(&mut self, mut message: Json) -> Option<Json> {
        if message.get("method").and_then(Json::as_str) == Some("textDocument/publishDiagnostics") {
            let uri = message
                .pointer("/params/uri")
                .and_then(Json::as_str)
                .map(str::to_string);
            if let Some(uri) = uri
                && let Some(document) = self.documents.get(&uri)
            {
                if let Some(ver) = message.pointer("/params/version").and_then(Json::as_i64)
                    && ver < document.nu_version
                {
                    return None;
                }
                if document.analysis.is_some() || self.has_handler(&document.path) {
                    let raw = message
                        .pointer("/params/diagnostics")
                        .and_then(Json::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let said = normalize_nu_diagnostics(document, raw, self.encoding);
                    self.diagnostics.insert(uri.clone(), said);
                    return Some(self.publish(&uri));
                }
            }
            return Some(message);
        }
        let Some(id) = message.get("id") else {
            return Some(message);
        };
        if message.get("method").is_some() {
            // Nushell asking the editor.
            return Some(message);
        }
        let Some(PendingRequest {
            method,
            uri,
            previous_result_id,
        }) = self.pending.remove(&id.to_string())
        else {
            return Some(message);
        };
        let extra_code_actions = self.pending_code_actions.remove(&id.to_string());
        if method == "initialize" {
            self.encoding = match message
                .pointer("/result/capabilities/positionEncoding")
                .and_then(Json::as_str)
            {
                Some("utf-8") => Encoding::Utf8,
                Some("utf-32") => Encoding::Utf32,
                _ => Encoding::Utf16,
            };
            if let Some(caps) = message
                .pointer_mut("/result/capabilities")
                .and_then(Json::as_object_mut)
            {
                self.nu_supports_code_action = caps
                    .get("codeActionProvider")
                    .is_some_and(|v| !v.is_null() && *v != Json::Bool(false));
                if !self.nu_supports_code_action {
                    caps.insert(
                        "codeActionProvider".into(),
                        json!({"codeActionKinds": ["quickfix"]}),
                    );
                }
                let has_hover = caps
                    .get("hoverProvider")
                    .is_some_and(|v| !v.is_null() && *v != Json::Bool(false));
                if !has_hover {
                    caps.insert("hoverProvider".into(), Json::Bool(true));
                }
                self.nu_supports_pull_diagnostics = caps
                    .get("diagnosticProvider")
                    .is_some_and(|v| !v.is_null() && *v != Json::Bool(false));
            }
            return Some(message);
        }
        if let Some(result) = message.get_mut("result") {
            self.revise(
                &method,
                uri.as_deref(),
                previous_result_id.as_deref(),
                result,
            );
            if method == "textDocument/codeAction"
                && let Some(extra) = extra_code_actions
            {
                match result {
                    Json::Array(items) => items.extend(extra),
                    Json::Null => *result = Json::Array(extra),
                    _ => {}
                }
            }
        }
        Some(message)
    }

    /// Nushell's answer to a request, with what it says of the prelude dropped or led to what the prelude stands for.
    fn revise(
        &mut self,
        method: &str,
        uri: Option<&str>,
        previous_result_id: Option<&str>,
        result: &mut Json,
    ) {
        let analysed = uri.is_some_and(|uri| self.analysed(uri).is_some());
        match method {
            "textDocument/definition"
            | "textDocument/declaration"
            | "textDocument/typeDefinition"
            | "textDocument/implementation" => {
                let found: Vec<Json> = match result.take() {
                    Json::Null => Vec::new(),
                    Json::Array(items) => items,
                    one => vec![one],
                };
                *result = Json::Array(
                    found
                        .into_iter()
                        .filter_map(|location| self.lead(location))
                        .collect(),
                );
            }
            "textDocument/references" | "workspace/symbol" => {
                if let Some(items) = result.as_array_mut() {
                    items.retain(|item| {
                        let location = item.get("location").unwrap_or(item);
                        !self.on_line_0(location.get("uri"), location.get("range"))
                    });
                }
            }
            "textDocument/documentHighlight" | "textDocument/documentSymbol" => {
                if analysed && let Some(items) = result.as_array_mut() {
                    drop_line_0(items);
                }
            }
            "textDocument/inlayHint" => {
                if analysed && let Some(hints) = result.as_array_mut() {
                    hints.retain(|hint| {
                        hint.pointer("/position/line").and_then(Json::as_u64) != Some(0)
                    });
                }
            }
            "textDocument/semanticTokens/full" => {
                if analysed
                    && let Some(uri) = uri
                    && result.get("data").is_some()
                {
                    let rid = result
                        .get("resultId")
                        .and_then(Json::as_str)
                        .map(str::to_string);
                    let data = result.get_mut("data").expect("checked");
                    let raw = parse_u64_array(data);
                    let filtered = tokens_after_line_0_slice(&raw);
                    *data = Json::from(filtered);
                    if let Some(rid) = rid {
                        self.store_semantic_token_baseline(uri, &rid, raw);
                    }
                }
            }
            "textDocument/semanticTokens/range" => {
                if analysed && let Some(data) = result.get_mut("data") {
                    *data = Json::from(tokens_after_line_0(data));
                }
            }
            "textDocument/semanticTokens/full/delta" => {
                if analysed && let Some(uri) = uri {
                    if result.get("data").is_some() {
                        let rid = result
                            .get("resultId")
                            .and_then(Json::as_str)
                            .map(str::to_string);
                        let data = result.get_mut("data").expect("checked");
                        let raw = parse_u64_array(data);
                        let filtered = tokens_after_line_0_slice(&raw);
                        *data = Json::from(filtered);
                        if let Some(rid) = rid {
                            self.store_semantic_token_baseline(uri, &rid, raw);
                        }
                    } else if let Some(edits) = result.get("edits").and_then(Json::as_array) {
                        let mut raw = previous_result_id
                            .and_then(|rid| {
                                self.raw_semantic_tokens
                                    .get(&(uri.to_string(), rid.to_string()))
                                    .cloned()
                            })
                            .unwrap_or_default();
                        apply_semantic_token_edits(&mut raw, edits);
                        let filtered = tokens_after_line_0_slice(&raw);
                        let mut obj = serde_json::Map::new();
                        if let Some(result_id) = result.get("resultId").cloned() {
                            if let Some(rid) = result_id.as_str() {
                                self.store_semantic_token_baseline(uri, rid, raw);
                            }
                            obj.insert("resultId".into(), result_id);
                        }
                        obj.insert("data".into(), Json::from(filtered));
                        *result = Json::Object(obj);
                    }
                }
            }
            "textDocument/diagnostic" => {
                if let Some(uri) = uri {
                    self.revise_diagnostic_report(uri, result, previous_result_id);
                }
                if let Some(related) = result
                    .get_mut("relatedDocuments")
                    .and_then(Json::as_object_mut)
                {
                    let rel_uris: Vec<String> = related.keys().cloned().collect();
                    for rel_uri in rel_uris {
                        if let Some(report) = related.get_mut(&rel_uri) {
                            self.revise_diagnostic_report(&rel_uri, report, None);
                        }
                    }
                }
            }
            "textDocument/rename" => {
                if let Some(changes) = result.get_mut("changes").and_then(Json::as_object_mut) {
                    for (uri, edits) in changes.iter_mut() {
                        if self.analysed(uri).is_some()
                            && let Some(edits) = edits.as_array_mut()
                        {
                            edits.retain(|edit| line_of(&edit["range"]) != Some(0));
                        }
                    }
                }
                if let Some(edits) = result
                    .get_mut("documentChanges")
                    .and_then(Json::as_array_mut)
                {
                    for edit in edits {
                        let uri = edit.pointer("/textDocument/uri").and_then(Json::as_str);
                        if uri.is_some_and(|uri| self.analysed(uri).is_some())
                            && let Some(edits) = edit.get_mut("edits").and_then(Json::as_array_mut)
                        {
                            edits.retain(|edit| line_of(&edit["range"]) != Some(0));
                        }
                    }
                }
            }
            "textDocument/prepareRename" => {
                let range = result.get("range").unwrap_or(result);
                if analysed && line_of(range) == Some(0) {
                    *result = Json::Null;
                }
            }
            _ => {}
        }
    }

    fn store_diagnostic_baseline(&mut self, uri: &str, result_id: &str, items: Vec<Json>) {
        // Keep only the latest baselines per URI so the map stays bounded.
        if self
            .diagnostic_baselines
            .keys()
            .filter(|(u, _)| u == uri)
            .count()
            >= 8
        {
            self.diagnostic_baselines.retain(|(u, _), _| u != uri);
        }
        self.diagnostic_baselines
            .insert((uri.to_string(), result_id.to_string()), items);
    }

    fn store_semantic_token_baseline(&mut self, uri: &str, result_id: &str, data: Vec<u64>) {
        if self
            .raw_semantic_tokens
            .keys()
            .filter(|(u, _)| u == uri)
            .count()
            >= 8
        {
            self.raw_semantic_tokens.retain(|(u, _), _| u != uri);
        }
        self.raw_semantic_tokens
            .insert((uri.to_string(), result_id.to_string()), data);
    }

    fn revise_diagnostic_report(
        &mut self,
        uri: &str,
        report: &mut Json,
        req_previous_result_id: Option<&str>,
    ) {
        let Some(document) = self.documents.get(uri) else {
            return;
        };
        if document.analysis.is_none() && !self.has_handler(&document.path) {
            return;
        }
        let kind = report.get("kind").and_then(Json::as_str);
        let result_id = report
            .get("resultId")
            .and_then(Json::as_str)
            .map(str::to_string);
        if kind == Some("full")
            && let Some(items) = report.get("items").and_then(Json::as_array).cloned()
        {
            let normalized = normalize_nu_diagnostics(document, items, self.encoding);
            self.diagnostics.insert(uri.to_string(), normalized.clone());
            if let Some(ref rid) = result_id {
                self.store_diagnostic_baseline(uri, rid, normalized);
            }
        } else if kind == Some("unchanged") {
            let baseline = result_id
                .as_deref()
                .and_then(|rid| {
                    self.diagnostic_baselines
                        .get(&(uri.to_string(), rid.to_string()))
                        .cloned()
                })
                .or_else(|| {
                    req_previous_result_id.and_then(|rid| {
                        self.diagnostic_baselines
                            .get(&(uri.to_string(), rid.to_string()))
                            .cloned()
                    })
                });
            if let Some(baseline) = baseline {
                self.diagnostics.insert(uri.to_string(), baseline.clone());
                if let Some(ref rid) = result_id {
                    self.store_diagnostic_baseline(uri, rid, baseline);
                }
            }
        }
        let merged = self.current_diagnostics(uri);
        if let Some(obj) = report.as_object_mut() {
            obj.insert("kind".into(), Json::String("full".into()));
            obj.insert("items".into(), Json::Array(merged));
        }
    }

    /// A location as the editor is to see it: one in a prelude led to what it stands for, a shadow to its script and `$usage` to the header, or none.
    fn lead(&self, mut location: Json) -> Option<Json> {
        let link = location.get("targetUri").is_some();
        let (uri_key, range_key) = if link {
            ("targetUri", "targetSelectionRange")
        } else {
            ("uri", "range")
        };
        let uri = location.get(uri_key)?.as_str()?.to_string();
        let Some((document, analysis)) = self.analysed(&uri) else {
            return Some(location);
        };
        if line_of(&location[range_key]) != Some(0) {
            return Some(location);
        }
        let character = location[range_key]
            .pointer("/start/character")
            .and_then(Json::as_u64)? as usize;
        let at = byte_at(&analysis.line, character, self.encoding);
        let shadow = analysis.shadows.iter().find(|(span, _)| span.contains(&at));
        let (target, range) = match shadow {
            Some((_, script)) => (file_uri(script), zero_range()),
            None if analysis.usage_span.contains(&at) => {
                let line = document.header_line()?;
                let width = units(document.line(line), self.encoding);
                (
                    uri.clone(),
                    json!({"start": {"line": line, "character": 0}, "end": {"line": line, "character": width}}),
                )
            }
            None => return None,
        };
        location[uri_key] = Json::String(target);
        location[range_key] = range.clone();
        if link {
            location["targetRange"] = range;
        }
        Some(location)
    }

    fn on_line_0(&self, uri: Option<&Json>, range: Option<&Json>) -> bool {
        uri.and_then(Json::as_str)
            .is_some_and(|uri| self.analysed(uri).is_some())
            && range.is_some_and(|range| line_of(range) == Some(0))
    }

    /// The document and its analysis, while Nushell sees it with a prelude.
    fn analysed(&self, uri: &str) -> Option<(&Document, &Analysis)> {
        let document = self.documents.get(uri)?;
        Some((document, document.analysis.as_ref()?))
    }

    /// The editor's open documents, as they are and not as saved, for what another one reads of them.
    fn texts(&self, except: &str) -> Texts {
        self.documents
            .iter()
            .filter(|(uri, _)| uri.as_str() != except)
            .map(|(_, document)| (document.path.clone(), document.text.clone()))
            .collect()
    }

    /// Combined diagnostics for `uri`: normalized Nushell diagnostics plus `nus` header, call, error, and handler diagnostics.
    fn current_diagnostics(&self, uri: &str) -> Vec<Json> {
        let mut diagnostics = self.diagnostics.get(uri).cloned().unwrap_or_default();
        if let Some((document, analysis)) = self.analysed(uri) {
            diagnostics.extend(document.findings(analysis, self.encoding));
        }
        if let Some(document) = self.documents.get(uri) {
            self.handler_diagnostics(document, &mut diagnostics);
        }
        diagnostics
    }

    /// The diagnostics of a document: Nushell's last, and, while it has a prelude, what the header and the calls get wrong.
    fn publish(&self, uri: &str) -> Json {
        let diagnostics = self.current_diagnostics(uri);
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": uri, "diagnostics": diagnostics},
        })
    }
}

impl Document {
    fn set_analysis(&mut self, analysis: Option<Analysis>) {
        if let Some(ref a) = analysis {
            if !a.handlers.is_empty() {
                self.last_handlers = a.handlers.clone();
                self.last_header_hash = header_hash(&self.text);
            } else if a
                .header
                .as_ref()
                .is_some_and(|h| h.path.extension().and_then(|e| e.to_str()) == Some("kdl"))
            {
                self.last_header_hash = 0;
            }
        } else {
            self.last_handlers.clear();
            self.last_header_hash = 0;
        }
        self.analysis = analysis;
    }

    /// The text Nushell sees: the prelude in place of the first line, while there is one.
    fn seen(&self) -> String {
        let Some(analysis) = &self.analysis else {
            return self.text.clone();
        };
        match self.text.split_once('\n') {
            Some((_, rest)) => format!("{}\n{rest}", analysis.line),
            None => analysis.line.clone(),
        }
    }

    fn line(&self, index: usize) -> &str {
        self.text.split('\n').nth(index).unwrap_or("")
    }

    /// The first line's range, the editor's.
    fn line_0_range(&self, encoding: Encoding) -> Json {
        let width = units(self.line(0), encoding);
        json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": width}})
    }

    /// The line of the header's first node, from 0.
    fn header_line(&self) -> Option<usize> {
        self.text.split('\n').position(|line| {
            [
                "#USAGE",
                "#[USAGE]",
                "# [USAGE]",
                "#NUSAGE",
                "#[NUSAGE]",
                "# [NUSAGE]",
            ]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        })
    }

    fn findings(&self, analysis: &Analysis, encoding: Encoding) -> Vec<Json> {
        let mut found = Vec::new();
        if let Some(header) = &analysis.header
            && header.span.is_none()
        {
            let line = header.line.map_or(0, |line| line.saturating_sub(1));
            let width = units(self.line(line), encoding);
            found.push(json!({
                "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": width}},
                "severity": 1,
                "source": "nus",
                "message": header.message,
            }));
        }
        if let Some(why) = &analysis.modules {
            let width = units(self.line(0), encoding);
            found.push(json!({
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": width}},
                "severity": 1,
                "source": "nus",
                "message": why,
            }));
        }
        for finding in &analysis.calls.findings {
            found.push(json!({
                "range": {
                    "start": self.position(finding.span.start, encoding),
                    "end": self.position(finding.span.end, encoding),
                },
                "severity": 1,
                "source": "nus",
                "message": finding.message,
            }));
        }
        for diag in &analysis.error_diagnostics {
            let line = diag.line.saturating_sub(1);
            let width = units(self.line(line), encoding);
            let severity = if diag.level == "error" { 1 } else { 2 };
            found.push(json!({
                "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": width}},
                "severity": severity,
                "code": diag.code,
                "source": "nus",
                "message": diag.message,
            }));
        }
        found
    }

    /// A byte offset of the editor's text as a position.
    fn position(&self, offset: usize, encoding: Encoding) -> Json {
        let clamped = floor_char_boundary(&self.text, offset);
        let before = &self.text[..clamped];
        let line = before.matches('\n').count();
        let start = before.rfind('\n').map_or(0, |at| at + 1);
        json!({"line": line, "character": units(&before[start..], encoding)})
    }

    fn offset(&self, position: &Json, encoding: Encoding) -> Option<usize> {
        offset_in_text(&self.text, position, encoding)
    }

    fn range(&self, span: &std::ops::Range<usize>, encoding: Encoding) -> Json {
        json!({"start": self.position(span.start, encoding), "end": self.position(span.end, encoding)})
    }

    /// Apply one of the editor's changes: a range and its new text, or the whole text.
    #[cfg(test)]
    fn apply(&mut self, change: &Json, encoding: Encoding) {
        apply_change_to_text(&mut self.text, change, encoding);
    }
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn offset_in_text(text: &str, position: &Json, encoding: Encoding) -> Option<usize> {
    let line = position.get("line")?.as_u64()? as usize;
    let character = position.get("character")?.as_u64()? as usize;
    let start = text
        .split_inclusive('\n')
        .take(line)
        .map(str::len)
        .sum::<usize>();
    let line_text = text.split('\n').nth(line).unwrap_or("");
    Some(start + byte_at(line_text, character, encoding))
}

fn apply_change_to_text(buf: &mut String, change: &Json, encoding: Encoding) {
    let Some(text) = change.get("text").and_then(Json::as_str) else {
        return;
    };
    let Some(range) = change.get("range") else {
        *buf = text.to_string();
        return;
    };
    if let (Some(start), Some(end)) = (
        offset_in_text(buf, &range["start"], encoding),
        offset_in_text(buf, &range["end"], encoding),
    ) && start <= end
        && end <= buf.len()
        && buf.is_char_boundary(start)
        && buf.is_char_boundary(end)
    {
        buf.replace_range(start..end, text);
    }
}

/// Filter/rewrite line-0 diagnostics returned by `nu --lsp` so synthetic prelude hints never leak and prelude errors stay bounded to line 0.
fn normalize_nu_diagnostics(document: &Document, raw: Vec<Json>, encoding: Encoding) -> Vec<Json> {
    let first = document.line_0_range(encoding);
    raw.into_iter()
        .filter_map(|mut diagnostic| {
            if document.analysis.is_some() && line_of(&diagnostic["range"]) == Some(0) {
                let severity = diagnostic
                    .get("severity")
                    .and_then(Json::as_u64)
                    .unwrap_or(1);
                if severity > 1 {
                    // Drop non-error hints/warnings generated for the synthetic prelude line.
                    return None;
                }
                // About the prelude: a mistake of nusage's, shown where it stands.
                let text = diagnostic["message"].as_str().unwrap_or("").to_string();
                diagnostic["message"] =
                    Json::String(format!("in the line nusage puts here for Nushell: {text}"));
                diagnostic["range"] = first.clone();
            }
            Some(diagnostic)
        })
        .collect()
}

fn doc_depends_on_path(doc: &Document, analysis: &Analysis, changed_abs: &Path) -> bool {
    if analysis
        .calls
        .dependencies
        .iter()
        .any(|dep| dep == changed_abs)
        || analysis
            .calls
            .shadows
            .iter()
            .any(|shadow| shadow.target == changed_abs)
    {
        return true;
    }
    if let Some(name) = changed_abs.file_name().and_then(|n| n.to_str()) {
        if doc.text.contains(name) {
            return true;
        }
        // A sibling `.foo.nu.usage.kdl` sidecar affects `foo.nu` and its callers.
        if let Some(stem_nu) = name
            .strip_prefix('.')
            .and_then(|n| n.strip_suffix(".usage.kdl"))
            && (doc.path.file_name().and_then(|n| n.to_str()) == Some(stem_nu)
                || doc.text.contains(stem_nu))
        {
            return true;
        }
    }
    // Same directory as a `mod.nu` tree member.
    if let (Some(doc_dir), Some(changed_dir)) = (doc.path.parent(), changed_abs.parent())
        && doc_dir == changed_dir
        && doc_dir.join("mod.nu").is_file()
    {
        return true;
    }
    false
}

fn is_workspace_config_or_spec(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    name.ends_with(".kdl")
        || name.ends_with(".json")
        || matches!(name, "mise.toml" | ".mise.toml" | "mise.local.toml")
}

fn is_watched_dependency(path: &Path) -> bool {
    is_workspace_config_or_spec(path) || path.extension().and_then(|e| e.to_str()) == Some("nu")
}

fn extract_specs_from_settings(value: &Json) -> Option<Vec<PathBuf>> {
    let specs_val = value
        .pointer("/specs")
        .or_else(|| value.pointer("/nusage/specs"))
        .or_else(|| value.pointer("/nus/specs"))?;
    let arr = specs_val.as_array()?;
    let specs = arr
        .iter()
        .filter_map(Json::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .collect();
    Some(specs)
}

pub(super) fn header_hash(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 && trimmed.starts_with("#!") {
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            for &b in line.as_bytes() {
                hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
            hash = (hash ^ u64::from(b'\n')).wrapping_mul(0x0100_0000_01b3);
        } else {
            break;
        }
    }
    hash
}

pub(super) fn text_hash(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in text.as_bytes() {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// How many of the encoding's units a line's text counts.
fn units(text: &str, encoding: Encoding) -> usize {
    match encoding {
        Encoding::Utf8 => text.len(),
        Encoding::Utf16 => text.encode_utf16().count(),
        Encoding::Utf32 => text.chars().count(),
    }
}

/// The byte offset in a line's text that a position's character, in the encoding's units, stands for; past the end is the end.
fn byte_at(text: &str, character: usize, encoding: Encoding) -> usize {
    let mut counted = 0;
    for (at, c) in text.char_indices() {
        if counted >= character {
            return at;
        }
        counted += match encoding {
            Encoding::Utf8 => c.len_utf8(),
            Encoding::Utf16 => c.len_utf16(),
            Encoding::Utf32 => 1,
        };
    }
    text.len()
}

fn line_of(range: &Json) -> Option<u64> {
    range.pointer("/start/line").and_then(Json::as_u64)
}

fn zero_range() -> Json {
    json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}})
}

/// Highlights or symbols, without those on line 0, a symbol's children included.
fn drop_line_0(items: &mut Vec<Json>) {
    items.retain(|item| {
        let range = item
            .get("range")
            .or_else(|| item.pointer("/location/range"));
        range.and_then(line_of) != Some(0)
    });
    for item in items {
        if let Some(children) = item.get_mut("children").and_then(Json::as_array_mut) {
            drop_line_0(children);
        }
    }
}

fn parse_u64_array(data: &Json) -> Vec<u64> {
    data.as_array()
        .map(|items| items.iter().filter_map(Json::as_u64).collect())
        .unwrap_or_default()
}

fn apply_semantic_token_edits(raw: &mut Vec<u64>, edits: &[Json]) {
    let mut parsed: Vec<(usize, usize, Vec<u64>)> = edits
        .iter()
        .filter_map(|edit| {
            let start = edit.get("start")?.as_u64()? as usize;
            let delete_count = edit.get("deleteCount")?.as_u64()? as usize;
            let data = edit.get("data").map(parse_u64_array).unwrap_or_default();
            Some((start, delete_count, data))
        })
        .collect();
    // Apply from highest `start` to lowest so earlier indices stay valid across multiple edits.
    parsed.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (start, delete_count, data) in parsed {
        let clamped_start = start.min(raw.len());
        let clamped_end = clamped_start.saturating_add(delete_count).min(raw.len());
        raw.splice(clamped_start..clamped_end, data);
    }
}

/// Semantic tokens without those on line 0.
/// Each token is five numbers, its line and start counted from the token before it, so the first one kept counts its line afresh.
fn tokens_after_line_0(data: &Json) -> Vec<u64> {
    let numbers = parse_u64_array(data);
    tokens_after_line_0_slice(&numbers)
}

fn tokens_after_line_0_slice(numbers: &[u64]) -> Vec<u64> {
    let mut out = Vec::with_capacity(numbers.len());
    let mut line = 0;
    let mut kept_line = 0;
    let mut kept_start = 0;
    let mut start = 0;
    for token in numbers.as_chunks::<5>().0 {
        if token[0] > 0 {
            line += token[0];
            start = token[1];
        } else {
            start += token[1];
        }
        if line == 0 {
            continue;
        }
        let delta_line = line - kept_line;
        let delta_start = if delta_line == 0 {
            start - kept_start
        } else {
            start
        };
        out.extend([delta_line, delta_start, token[2], token[3], token[4]]);
        kept_line = line;
        kept_start = start;
    }
    out
}

/// The path a `file:` URI names, its escapes decoded.
fn path_of(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%'
            && let Some(byte) = rest
                .get(at + 1..at + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            decoded.push(byte);
            at += 3;
            continue;
        }
        decoded.push(bytes[at]);
        at += 1;
    }
    let path = String::from_utf8(decoded).ok()?;
    // `file:///C:/x.nu` names `C:/x.nu`.
    let path = match path.strip_prefix('/') {
        Some(rest) if cfg!(windows) && rest.get(1..2) == Some(":") => rest.to_string(),
        _ => path,
    };
    Some(PathBuf::from(path))
}

/// The `file:` URI of a path, with what a URI cannot hold escaped.
fn file_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file://");
    if !text.starts_with('/') {
        uri.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// One message of the base protocol: headers, a blank line, and as many bytes of JSON as `Content-Length` says.
/// `None` at the end of the stream.
fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Json>> {
    let mut length = None;
    let mut headers = false;
    let length = loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line.trim_end();
        if line.is_empty() {
            match length {
                Some(length) => break length,
                // Without a length there is no telling where the body ends and the next
                // message starts, so the stream can be read no further.
                None if headers => return Ok(None),
                None => continue,
            }
        }
        headers = true;
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    };
    let mut body = vec![0; length];
    // A stream may end partway through a message: `nu` that is told to exit can go before
    // its answer to `shutdown` is all written. That is the stream's end too.
    match reader.read_exact(&mut body) {
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        read => read?,
    }
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn write_message(writer: &mut impl Write, message: &Json) -> io::Result<()> {
    let body = serde_json::to_vec(message)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document {
            path: PathBuf::from("/x.nu"),
            text: text.into(),
            nu_version: 1,
            revision: 1,
            is_nu: true,
            analysis: None,
            last_handlers: Vec::new(),
            last_header_hash: 0,
        }
    }

    #[test]
    fn positions_count_the_agreed_units() {
        let text = "aé😀b";
        assert_eq!(units(text, Encoding::Utf8), 8);
        assert_eq!(units(text, Encoding::Utf16), 5);
        assert_eq!(units(text, Encoding::Utf32), 4);
        assert_eq!(byte_at(text, 4, Encoding::Utf16), 7);
        assert_eq!(byte_at(text, 3, Encoding::Utf32), 7);
        assert_eq!(byte_at(text, 99, Encoding::Utf16), text.len());
    }

    #[test]
    fn tokens_on_line_0_are_dropped_and_the_rest_recounted() {
        // Two tokens on line 0, at 2 and 7, then two on line 2, at 4 and 7.
        let data = json!([0, 2, 3, 0, 0, 0, 5, 1, 0, 0, 2, 4, 2, 0, 0, 0, 3, 1, 0, 0]);
        assert_eq!(tokens_after_line_0(&data), [2, 4, 2, 0, 0, 0, 3, 1, 0, 0]);
    }

    #[test]
    fn an_edit_lands_where_the_editor_says() {
        let mut document = doc("#!/usr/bin/env nus\nlet é = 1\nprint $é\n");
        document.apply(
            &json!({"range": {"start": {"line": 2, "character": 7}, "end": {"line": 2, "character": 8}}, "text": "e"}),
            Encoding::Utf16,
        );
        assert_eq!(document.text, "#!/usr/bin/env nus\nlet é = 1\nprint $e\n");
        document.apply(&json!({"text": "whole"}), Encoding::Utf16);
        assert_eq!(document.text, "whole");
    }

    #[test]
    fn uris_and_paths() {
        let path = PathBuf::from("/a b/ç.nu");
        assert_eq!(file_uri(&path), "file:///a%20b/%C3%A7.nu");
        assert_eq!(path_of(&file_uri(&path)), Some(path));
    }

    #[test]
    fn a_message_without_a_length_ends_the_stream() {
        for headers in ["Content-Type: x", "Content-Length: many"] {
            let mut stream = io::Cursor::new(format!(
                "{headers}\r\n\r\n{{}}\r\nContent-Length: 2\r\n\r\n{{}}"
            ));
            assert_eq!(read_message(&mut stream).unwrap(), None, "{headers}");
        }
        // Blank lines before a message are not its headers.
        let mut stream = io::Cursor::new("\r\nContent-Length: 2\r\n\r\n{}");
        assert_eq!(read_message(&mut stream).unwrap(), Some(json!({})));
    }

    #[test]
    fn a_stream_that_ends_partway_through_a_message_has_ended() {
        let whole = "Content-Length: 2\r\n\r\n{}";
        let mut stream = io::Cursor::new(format!("{whole}Content-Length: 40\r\n\r\n{{\"id\""));
        assert_eq!(read_message(&mut stream).unwrap(), Some(json!({})));
        assert_eq!(read_message(&mut stream).unwrap(), None);
    }

    #[test]
    fn header_line_recognizes_usage_and_nusage_prefixes() {
        for prefix in [
            "#USAGE",
            "#[USAGE]",
            "# [USAGE]",
            "#NUSAGE",
            "#[NUSAGE]",
            "# [NUSAGE]",
        ] {
            let document = doc(&format!(
                "#!/usr/bin/env nus\n# ordinary comment\n{prefix} arg \"<id>\"\n"
            ));
            assert_eq!(document.header_line(), Some(2), "prefix {prefix}");
        }
        let no_header = doc("#!/usr/bin/env nus\n# just a comment\n1\n");
        assert_eq!(no_header.header_line(), None);
    }

    #[test]
    fn kakehashi_queries_cover_nusage_and_nus_run() {
        let nu_q = include_str!("kakehashi/queries/nu/injections.scm");
        assert!(nu_q.contains("^#NUSAGE"), "{nu_q}");
        assert!(
            nu_q.contains("(#offset! @injection.content 0 7 0 1)"),
            "{nu_q}"
        );
        assert!(nu_q.contains("^#\\\\[NUSAGE\\\\]"), "{nu_q}");
        assert!(
            nu_q.contains("(#offset! @injection.content 0 9 0 1)"),
            "{nu_q}"
        );
        assert!(nu_q.contains("^# \\\\[NUSAGE\\\\]"), "{nu_q}");
        assert!(
            nu_q.contains("(#offset! @injection.content 0 10 0 1)"),
            "{nu_q}"
        );

        let kdl_q = include_str!("kakehashi/queries/kdl/injections.scm");
        assert!(kdl_q.contains("(nus( +nu)?|nu)( +-n)?"), "{kdl_q}");
        assert!(!kdl_q.contains("(nusage|nu)"), "{kdl_q}");
    }

    #[test]
    fn cross_file_callee_edit_pushes_synthetic_did_change_with_monotonic_version() {
        let dir =
            std::env::temp_dir().join(format!("nusage-lsp-cross-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let callee = dir.join("callee.nu");
        let caller = dir.join("caller.nu");
        let callee_v1 =
            "#!/usr/bin/env nus\n#USAGE flag (int)\"--times <n>\"\n$usage.flags.times\n";
        let caller_src = "#!/usr/bin/env nus\n./callee.nu --times 2\n";
        std::fs::write(&callee, callee_v1).unwrap();
        std::fs::write(&caller, caller_src).unwrap();

        let mut state = State::default();
        let callee_uri = file_uri(&callee);
        let caller_uri = file_uri(&caller);
        state.editor_says(json!({"method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": callee_uri, "languageId": "nushell", "version": 1, "text": callee_v1}
        }}));
        state.editor_says(json!({"method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": caller_uri, "languageId": "nushell", "version": 1, "text": caller_src}
        }}));
        assert!(state.documents[&caller_uri].seen().contains("--times: int"));

        // Edit `callee.nu` to rename `--times` -> `--count` and add `#NUSAGE nusage-error "Fail"`.
        let callee_v2 = "#!/usr/bin/env nus\n#USAGE flag (int)\"--count <n>\"\n#NUSAGE nusage-error \"Fail\"\n{_tag: \"Ok\", value: $usage.flags.count}\n";
        let routed = state.editor_says(json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": callee_uri, "version": 2},
            "contentChanges": [{"text": callee_v2}],
        }}));

        // `to_nu` must contain BOTH `callee.nu`'s didChange AND a synthetic `didChange` for `caller.nu`!
        let synthetic = routed
            .to_nu
            .iter()
            .find(|m| {
                m["method"] == "textDocument/didChange"
                    && m["params"]["textDocument"]["uri"] == caller_uri
            })
            .expect("expected synthetic didChange for open caller");
        assert_eq!(synthetic["params"]["textDocument"]["version"], json!(2));
        let seen = synthetic["params"]["contentChanges"][0]["text"]
            .as_str()
            .unwrap();
        assert!(seen.contains("--count: int"), "{seen}");
        assert!(!seen.contains("--times: int"), "{seen}");

        // Subsequent editor `didChange` on `caller.nu` with editor version 2 is bumped monotonically to 3.
        let caller_edit = state.editor_says(json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": caller_uri, "version": 2},
            "contentChanges": [{"text": "#!/usr/bin/env nus\n./callee.nu --count 2\n"}],
        }}));
        assert_eq!(
            caller_edit.to_nu[0]["params"]["textDocument"]["version"],
            json!(3)
        );
        // Anti-flicker: editing `caller.nu` does not push premature `publishDiagnostics` before `nu --lsp` replies.
        assert!(
            caller_edit.to_editor.is_empty(),
            "{:?}",
            caller_edit.to_editor
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watched_files_and_workspace_config_refresh_open_documents() {
        let dir =
            std::env::temp_dir().join(format!("nusage-lsp-watched-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let spec = dir.join("gate.usage.kdl");
        std::fs::write(
            &spec,
            "name \"gate\"\nbin \"gate\"\ncmd \"check\" {\n    nusage-error \"Denied\" code=2 channel=\"none\"\n}\n",
        )
        .unwrap();
        let callee = dir.join("callee.nu");
        std::fs::write(&callee, "#!/usr/bin/env nus\n#USAGE flag \"--old\"\n1\n").unwrap();
        let caller = dir.join("caller.nu");
        let caller_src = "#!/usr/bin/env nus\n./callee.nu\nmatch (gate check) {\n    { _tag: \"Ok\", value: $v } => $v\n}\n";
        std::fs::write(&caller, caller_src).unwrap();

        let mut state = State::default();
        let caller_uri = file_uri(&caller);
        state.editor_says(json!({
            "id": 1,
            "method": "initialize",
            "params": {
                "rootUri": file_uri(&dir),
                "initializationOptions": {"specs": ["gate.usage.kdl"]},
                "capabilities": {},
            }
        }));
        state.editor_says(json!({"method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": caller_uri, "languageId": "nushell", "version": 1, "text": caller_src}
        }}));
        let diags = state.current_diagnostics(&caller_uri);
        assert!(
            diags
                .iter()
                .any(|d| d["code"] == "non_exhaustive_result_match"
                    && d["message"].as_str().is_some_and(|m| m.contains("Denied"))),
            "expected Denied from initializationOptions.specs: {diags:?}"
        );

        // Update closed sibling `callee.nu` on disk and fire `workspace/didChangeWatchedFiles`.
        std::fs::write(&callee, "#!/usr/bin/env nus\n#USAGE flag \"--fresh\"\n1\n").unwrap();
        let watched = state.editor_says(json!({
            "method": "workspace/didChangeWatchedFiles",
            "params": {"changes": [{"uri": file_uri(&callee), "type": 2}]}
        }));
        assert!(
            watched.to_nu.iter().any(|m| {
                m["method"] == "textDocument/didChange"
                    && m["params"]["textDocument"]["uri"] == caller_uri
                    && m["params"]["contentChanges"][0]["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("--fresh"))
            }),
            "expected synthetic didChange after watched callee change: {:?}",
            watched.to_nu
        );

        // Update configuration specs via `workspace/didChangeConfiguration` to clear specs.
        let cfg = state.editor_says(json!({
            "method": "workspace/didChangeConfiguration",
            "params": {"settings": {"nusage": {"specs": []}}}
        }));
        assert!(
            cfg.to_editor
                .iter()
                .any(|m| m["method"] == "textDocument/publishDiagnostics"),
            "expected refreshed diagnostics on config change: {:?}",
            cfg.to_editor
        );
        assert!(
            state
                .current_diagnostics(&caller_uri)
                .iter()
                .all(|d| d["code"] != "non_exhaustive_result_match"),
            "expected spec error cleared after config update"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn semantic_tokens_range_delta_and_pull_diagnostics_filter_line_0() {
        let mut state = State::default();
        let path = std::env::temp_dir().join("nusage-lsp-tokens.nu");
        let uri = file_uri(&path);
        let src = "#!/usr/bin/env nus\n#USAGE arg \"<x>\"\n$usage.args.x\n";

        // `initialize` advertises `codeActionProvider` and `hoverProvider`.
        state.editor_says(json!({"id": 0, "method": "initialize", "params": {"capabilities": {}}}));
        let init_resp = state
            .nu_says(json!({
                "jsonrpc": "2.0",
                "id": 0,
                "result": {"capabilities": {"hoverProvider": true}}
            }))
            .unwrap();
        assert_eq!(
            init_resp["result"]["capabilities"]["codeActionProvider"],
            json!({"codeActionKinds": ["quickfix"]})
        );

        state.editor_says(json!({"method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": uri, "languageId": "nushell", "version": 1, "text": src}
        }}));

        // Range solely on line 0 is answered directly with empty tokens.
        let r0 = state.editor_says(json!({
            "id": 10,
            "method": "textDocument/semanticTokens/range",
            "params": {
                "textDocument": {"uri": uri},
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 10}}
            }
        }));
        assert!(r0.to_nu.is_empty());
        assert_eq!(r0.to_editor[0]["result"], json!({"data": []}));

        // Range spanning lines 0..2 strips line-0 tokens from `nu --lsp`'s response.
        state.editor_says(json!({
            "id": 11,
            "method": "textDocument/semanticTokens/range",
            "params": {
                "textDocument": {"uri": uri},
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 2, "character": 5}}
            }
        }));
        let range_resp = state
            .nu_says(json!({
                "jsonrpc": "2.0",
                "id": 11,
                "result": {"data": [0, 2, 3, 0, 0, 2, 4, 2, 0, 0]}
            }))
            .unwrap();
        assert_eq!(range_resp["result"]["data"], json!([2, 4, 2, 0, 0]));

        // Full + full/delta: delta edits apply against raw tokens and return line-0-stripped data.
        state.editor_says(json!({
            "id": 12,
            "method": "textDocument/semanticTokens/full",
            "params": {"textDocument": {"uri": uri}}
        }));
        let full_resp = state
            .nu_says(json!({
                "jsonrpc": "2.0",
                "id": 12,
                "result": {"resultId": "1", "data": [0, 2, 3, 0, 0, 2, 4, 2, 0, 0]}
            }))
            .unwrap();
        assert_eq!(full_resp["result"]["data"], json!([2, 4, 2, 0, 0]));

        state.editor_says(json!({
            "id": 13,
            "method": "textDocument/semanticTokens/full/delta",
            "params": {"textDocument": {"uri": uri}, "previousResultId": "1"}
        }));
        let delta_resp = state
            .nu_says(json!({
                "jsonrpc": "2.0",
                "id": 13,
                "result": {
                    "resultId": "2",
                    "edits": [{"start": 5, "deleteCount": 5, "data": [2, 6, 5, 0, 0]}]
                }
            }))
            .unwrap();
        assert_eq!(delta_resp["result"]["resultId"], json!("2"));
        assert_eq!(delta_resp["result"]["data"], json!([2, 6, 5, 0, 0]));

        // Pull diagnostics when `nu --lsp` does not advertise `diagnosticProvider`.
        let pull = state.editor_says(json!({
            "id": 14,
            "method": "textDocument/diagnostic",
            "params": {"textDocument": {"uri": uri}}
        }));
        assert!(pull.to_nu.is_empty());
        assert_eq!(pull.to_editor[0]["result"]["kind"], json!("full"));

        // Pull diagnostics response from `nu --lsp`: drops line-0 non-error hints and merges `nus` diagnostics.
        state.nu_supports_pull_diagnostics = true;
        state.editor_says(json!({
            "id": 15,
            "method": "textDocument/diagnostic",
            "params": {"textDocument": {"uri": uri}}
        }));
        let pull_nu = state
            .nu_says(json!({
                "jsonrpc": "2.0",
                "id": 15,
                "result": {
                    "kind": "full",
                    "items": [
                        {"range": {"start": {"line": 0, "character": 50}, "end": {"line": 0, "character": 60}}, "severity": 4, "message": "unused __nus_mise"},
                        {"range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 5}}, "severity": 1, "message": "real error"}
                    ]
                }
            }))
            .unwrap();
        let items = pull_nu["result"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["message"], json!("real error"));
    }

    #[test]
    fn concurrent_multibyte_edit_does_not_panic_and_discards_stale_diagnostics() {
        let dir = std::env::temp_dir().join(format!("nusage-lsp-utf8-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let callee = dir.join("callee.nu");
        std::fs::write(&callee, "#!/usr/bin/env nus\n1\n").unwrap();
        let caller = dir.join("caller.nu");
        let v1 = "#!/usr/bin/env nus\nrun ./callee.nu\n";
        let v2 = "#!/usr/bin/env nus\n# 😀😀😀😀😀\nrun ./callee.nu\n";
        std::fs::write(&caller, v1).unwrap();

        let mut state = State::default();
        let uri = file_uri(&caller);
        state.editor_says(json!({"method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": uri, "languageId": "nushell", "version": 1, "text": v1}
        }}));

        // Mid-codepoint offset directly on `Document::position` must never panic.
        let emoji_doc = doc("a😀b");
        assert_eq!(
            emoji_doc.position(2, Encoding::Utf16),
            json!({"line": 0, "character": 1})
        );

        // Stage a multi-byte UTF-8 didChange (work in flight before `finish_editor_work`).
        let step =
            state.prepare_editor_message(json!({"method": "textDocument/didChange", "params": {
                "textDocument": {"uri": uri, "version": 2},
                "contentChanges": [{"text": v2}]
            }}));
        let EditorStep::Work(work) = step else {
            panic!("expected async work for didChange");
        };

        // While analysis is in flight, `nu --lsp` replies for version 1: text & analysis stay consistent (no panic).
        let mid_flight = state
            .nu_says(json!({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {"uri": uri, "version": 1, "diagnostics": []}
            }))
            .expect("version 1 is still current while v2 is in flight");
        assert_eq!(
            mid_flight["params"]["diagnostics"][0]["range"]["start"]["line"],
            json!(1)
        );

        // Commit v2 atomically.
        let completed = run_editor_work(work);
        state.finish_editor_work(completed);
        assert_eq!(state.documents[&uri].nu_version, 2);
        assert_eq!(state.documents[&uri].text, v2);

        // A stale version-1 `publishDiagnostics` arriving after v2 committed is discarded.
        assert!(
            state
                .nu_says(json!({
                    "jsonrpc": "2.0",
                    "method": "textDocument/publishDiagnostics",
                    "params": {"uri": uri, "version": 1, "diagnostics": [{"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}}, "severity": 1, "message": "stale"}]}
                }))
                .is_none()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pull_diagnostic_baselines_preserve_cached_nu_diags_on_unchanged_and_fallback_when_missing() {
        let mut state = State {
            nu_supports_pull_diagnostics: true,
            ..State::default()
        };
        let path = std::env::temp_dir().join("nusage-lsp-diag-baseline.nu");
        let uri = file_uri(&path);
        let src = "#!/usr/bin/env nus\n#USAGE arg \"<x>\"\n$usage.args.x\n";

        state.editor_says(json!({"method": "textDocument/didOpen", "params": {
            "textDocument": {"uri": uri, "languageId": "nushell", "version": 1, "text": src}
        }}));

        // 1. Upstream returns full report with `resultId = "diag-1"`.
        state.editor_says(json!({
            "id": 20,
            "method": "textDocument/diagnostic",
            "params": {"textDocument": {"uri": uri}}
        }));
        let full = state
            .nu_says(json!({
                "jsonrpc": "2.0",
                "id": 20,
                "result": {
                    "kind": "full",
                    "resultId": "diag-1",
                    "items": [{"range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 5}}, "severity": 1, "message": "nu diag"}]
                }
            }))
            .unwrap();
        assert_eq!(full["result"]["items"].as_array().unwrap().len(), 1);

        // 2. A didChange clears push-cache `self.diagnostics`, but `diagnostic_baselines` retains `"diag-1"`.
        state.editor_says(json!({"method": "textDocument/didChange", "params": {
            "textDocument": {"uri": uri, "version": 2},
            "contentChanges": [{"text": src}]
        }}));
        let req_known = state.editor_says(json!({
            "id": 21,
            "method": "textDocument/diagnostic",
            "params": {"textDocument": {"uri": uri}, "previousResultId": "diag-1"}
        }));
        assert_eq!(
            req_known.to_nu[0]["params"]["previousResultId"],
            json!("diag-1")
        );
        let unchanged = state
            .nu_says(json!({
                "jsonrpc": "2.0",
                "id": 21,
                "result": {"kind": "unchanged", "resultId": "diag-1"}
            }))
            .unwrap();
        let items = unchanged["result"]["items"].as_array().unwrap();
        assert_eq!(
            items.len(),
            1,
            "cached nu diag must not be dropped: {items:?}"
        );
        assert_eq!(items[0]["message"], json!("nu diag"));

        // 3. Unknown `previousResultId` strips `previousResultId` so upstream returns full results.
        let req_missing = state.editor_says(json!({
            "id": 22,
            "method": "textDocument/diagnostic",
            "params": {"textDocument": {"uri": uri}, "previousResultId": "missing-id"}
        }));
        assert!(
            req_missing.to_nu[0]["params"]
                .get("previousResultId")
                .is_none(),
            "missing baseline must fall back to full request: {:?}",
            req_missing.to_nu[0]
        );
    }
}
