//! Resolve member requests, hover, code actions, and handler diagnostics using the original Nu AST and the type of the selected export.
//! Keep the editor's source intact, including signatures and byte offsets.

use std::collections::BTreeMap;

use nu_protocol::Type;
use nu_protocol::ast::PathMember;
use nusage_model::{Command, Completer, HandlerView, Param, ParamKind};

use super::*;

pub(super) enum CompletionPlan {
    Immediate(Json),
    DotWork(Box<EditorWork>),
    Forward,
}

pub(super) struct DotCandidate {
    pub root_path: PathBuf,
    pub root_text: String,
    pub header_matches: bool,
    pub cached_types: BTreeMap<(PathBuf, String), Type>,
}

impl State {
    fn views(&self) -> impl Iterator<Item = &HandlerView> {
        self.documents
            .values()
            .filter_map(|doc| doc.analysis.as_ref())
            .flat_map(|a| &a.handlers)
    }

    fn all_commands(&self) -> impl Iterator<Item = &Command> {
        self.documents
            .values()
            .filter_map(|doc| doc.analysis.as_ref())
            .flat_map(|a| &a.commands)
    }

    pub(super) fn has_handler(&self, path: &Path) -> bool {
        self.views().any(|v| v.handler.file == path)
            || self.documents.values().any(|doc| {
                doc.last_handlers.iter().any(|v| v.handler.file == path)
                    || doc
                        .analysis
                        .as_ref()
                        .and_then(|a| a.header.as_ref())
                        .is_some_and(|e| e.span.is_some() && e.path == path)
            })
    }

    pub(super) fn handler_diagnostics(&self, document: &Document, diagnostics: &mut Vec<Json>) {
        for root in self.documents.values() {
            let Some(error) = root.analysis.as_ref().and_then(|a| a.header.as_ref()) else {
                continue;
            };
            let Some(span) = &error.span else { continue };
            let (range, message) = if error.path == document.path {
                (document.range(span, self.encoding), error.message.clone())
            } else if root.path == document.path
                && !self.documents.contains_key(&file_uri(&error.path))
            {
                (document.line_0_range(self.encoding), error.to_string())
            } else {
                continue;
            };
            let diagnostic =
                json!({"range": range, "severity": 1, "source": "nus", "message": message});
            if !diagnostics.contains(&diagnostic) {
                diagnostics.push(diagnostic);
            }
        }
    }

    fn location(&self, path: &Path, span: &std::ops::Range<usize>) -> Option<Json> {
        let uri = file_uri(path);
        let saved;
        let document = if let Some(open) = self.documents.get(&uri) {
            open
        } else {
            saved = Document {
                path: path.to_path_buf(),
                text: std::fs::read_to_string(path).ok()?,
                nu_version: 1,
                revision: 1,
                is_nu: true,
                analysis: None,
                last_handlers: Vec::new(),
                last_header_hash: 0,
            };
            &saved
        };
        document.text.get(span.clone())?;
        Some(json!({"uri": uri, "range": document.range(span, self.encoding)}))
    }

    fn definition(&self, file: &Path, offset: usize) -> Option<Json> {
        for view in self.views() {
            let Some(declaration) = &view.declaration else {
                continue;
            };
            let handler = &view.handler;
            if file == declaration.file
                && (declaration.name.contains(&offset)
                    || declaration
                        .aliases
                        .iter()
                        .any(|alias| alias.contains(&offset)))
            {
                return self.location(&handler.file, &handler.definition_span);
            }
            if file == handler.file && handler.definition_span.contains(&offset) {
                return self.location(&declaration.file, &declaration.name);
            }
        }
        None
    }

    pub(super) fn handler_request(&self, method: &str, uri: &str, position: &Json) -> Option<Json> {
        let document = self.documents.get(uri)?;
        let offset = document.offset(position, self.encoding)?;
        if matches!(
            method,
            "textDocument/definition" | "textDocument/declaration" | "textDocument/implementation"
        ) {
            return self.definition(&document.path, offset);
        }
        None
    }

    /// Plan a `textDocument/completion` request: answer immediately from cached handler views, skip unrelated roots on trailing `.`, or schedule off-lock work only for owning roots.
    pub(super) fn prepare_completion_request(
        &self,
        uri: &str,
        position: &Json,
        id: &Json,
        original_message: &Json,
    ) -> CompletionPlan {
        let Some(document) = self.documents.get(uri) else {
            return CompletionPlan::Forward;
        };
        let Some(offset) = document.offset(position, self.encoding) else {
            return CompletionPlan::Forward;
        };
        let empty = document
            .text
            .get(..offset)
            .is_some_and(|s| s.ends_with('.'));
        if !empty {
            return match complete(self.views(), document, offset, false, self.encoding) {
                Some(items) => CompletionPlan::Immediate(items),
                None => CompletionPlan::Forward,
            };
        }

        let doc_text_hash = text_hash(&document.text);
        if let Some(((cached_uri, cached_hash, cached_off), cached_items)) =
            &self.dot_completion_cache
            && cached_uri == uri
            && *cached_hash == doc_text_hash
            && *cached_off == offset
        {
            return match cached_items {
                Some(items) => CompletionPlan::Immediate(items.clone()),
                None => CompletionPlan::Forward,
            };
        }

        // Only inspect roots that actually own handlers in `document.path` (never scan unrelated open roots).
        let mut candidates = Vec::new();
        for root in self.documents.values().filter(|d| d.analysis.is_some()) {
            let analysis = root.analysis.as_ref().expect("filtered");
            let active_views = if !analysis.handlers.is_empty() {
                &analysis.handlers
            } else {
                &root.last_handlers
            };
            let owns_doc = active_views.iter().any(|v| v.handler.file == document.path)
                || analysis
                    .header
                    .as_ref()
                    .is_some_and(|err| err.path == document.path)
                || (root.path == document.path
                    && (analysis.header.is_some()
                        || root.text.contains("export def ")
                        || root.text.contains("export use ")));
            if !owns_doc {
                continue;
            }
            let current_header = header_hash(&root.text);
            let header_matches =
                !active_views.is_empty() && current_header == root.last_header_hash;
            let cached_types: BTreeMap<(PathBuf, String), Type> = active_views
                .iter()
                .map(|v| {
                    (
                        (v.handler.file.clone(), v.handler.definition.clone()),
                        v.ty.clone(),
                    )
                })
                .collect();
            candidates.push(DotCandidate {
                root_path: root.path.clone(),
                root_text: root.text.clone(),
                header_matches,
                cached_types,
            });
        }
        if candidates.is_empty() {
            return CompletionPlan::Forward;
        }
        let texts = self.texts("");
        CompletionPlan::DotWork(Box::new(EditorWork::DotCompletion {
            id: id.clone(),
            uri: uri.to_string(),
            original_message: original_message.clone(),
            doc_path: document.path.clone(),
            doc_text: document.text.clone(),
            doc_text_hash,
            offset,
            encoding: self.encoding,
            texts,
            candidates,
        }))
    }

    /// Answer `textDocument/hover` for handler `$request.*`/`$usage.*` fields, plain-script `$usage.*` fields, and `#USAGE`/`#NUSAGE` header nodes.
    pub(super) fn hover_request(&self, uri: &str, position: &Json) -> Option<Json> {
        let document = self.documents.get(uri)?;
        let line_idx = position.get("line")?.as_u64()? as usize;
        let offset = document.offset(position, self.encoding)?;

        // 1. Handler `$request.*` / `$usage.*` field accesses and handler parameter.
        if let Some(hover) = self.hover_handler_field(document, offset) {
            return Some(hover);
        }

        // 2. `#USAGE` / `#NUSAGE` header nodes (and `.usage.kdl` files).
        if let Some(hover) = self.hover_header_line(document, line_idx, offset) {
            return Some(hover);
        }

        // 3. Plain-script `$usage.<section>.<field>` field accesses (leaving bare `$usage` to `nu --lsp`).
        if let Some(hover) = self.hover_script_usage_field(document, line_idx, offset) {
            return Some(hover);
        }

        None
    }

    fn hover_handler_field(&self, document: &Document, offset: usize) -> Option<Json> {
        for analysis in self
            .documents
            .values()
            .filter_map(|doc| doc.analysis.as_ref())
        {
            for view in analysis
                .handlers
                .iter()
                .filter(|v| v.handler.file == document.path)
            {
                let command = analysis.commands.iter().find(|c| c.path == view.command);

                // Check field accesses first (final member and any earlier dot-chain segments, including `$request` / aliases).
                for (field, span) in view.handler.fields.iter().zip(&view.handler.field_spans) {
                    if let Some((prefix_members, seg_span)) =
                        match_handler_path_segment(&document.text, &field.members, span, offset)
                    {
                        let ty = if prefix_members.is_empty() {
                            view.ty.clone()
                        } else {
                            let Some(ty) = resolve_handler_field_type(view, prefix_members) else {
                                continue;
                            };
                            ty
                        };
                        let mut md = if prefix_members.is_empty() {
                            let var_name = document.text.get(seg_span.clone()).unwrap_or("$usage");
                            format!("```nu\n{var_name}: {ty}\n```")
                        } else {
                            let col_path = members_to_column_name(prefix_members);
                            format!("```nu\n$usage.{col_path}: {ty}\n```")
                        };
                        if let Some(cmd) = command {
                            if prefix_members.is_empty() {
                                if !cmd.path.is_root() {
                                    md.push_str(&format!(
                                        "\n\nHandler for command `{}`.",
                                        cmd.path
                                    ));
                                }
                                if let Some(about) = &cmd.about {
                                    md.push_str(&format!("\n\n{about}"));
                                }
                            } else {
                                append_field_metadata(&mut md, cmd, prefix_members);
                            }
                        }
                        return Some(json!({
                            "contents": {"kind": "markdown", "value": md},
                            "range": document.range(&seg_span, self.encoding),
                        }));
                    }
                }

                // Check handler parameter declaration (`export def show [request]`).
                let param_span = &view.handler.parameter_span;
                if (param_span.start..=param_span.end).contains(&offset) {
                    let param_name = document.text.get(param_span.clone()).unwrap_or("usage");
                    let mut md = format!("```nu\n${param_name}: {}\n```", view.ty);
                    if let Some(cmd) = command {
                        if !cmd.path.is_root() {
                            md.push_str(&format!("\n\nHandler for command `{}`.", cmd.path));
                        }
                        if let Some(about) = &cmd.about {
                            md.push_str(&format!("\n\n{about}"));
                        }
                    }
                    return Some(json!({
                        "contents": {"kind": "markdown", "value": md},
                        "range": document.range(param_span, self.encoding),
                    }));
                }
            }
        }
        None
    }

    fn hover_script_usage_field(
        &self,
        document: &Document,
        line_idx: usize,
        offset: usize,
    ) -> Option<Json> {
        let analysis = document.analysis.as_ref()?;
        if !analysis.alone {
            return None;
        }
        let cmd = analysis.commands.first()?;
        let line = document.line(line_idx);
        let line_start = document
            .text
            .split_inclusive('\n')
            .take(line_idx)
            .map(str::len)
            .sum::<usize>();
        let col = offset.checked_sub(line_start)?;
        if col > line.len() {
            return None;
        }

        // Find the `$usage.<path>` chain enclosing `col`.
        let bytes = line.as_bytes();
        let is_path_char =
            |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'$');
        let mut start = col.min(bytes.len());
        while start > 0 && is_path_char(bytes[start - 1]) {
            start -= 1;
        }
        let mut end = col.min(bytes.len());
        while end < bytes.len() && is_path_char(bytes[end]) {
            end += 1;
        }
        let token = line.get(start..end)?;
        let rest = token.strip_prefix("$usage.")?;
        let dot_pos = start + "$usage.".len();
        // Only intercept when cursor is strictly past `$usage.` (leave `$usage` itself to `nu --lsp`).
        if col < dot_pos {
            return None;
        }

        // Walk `.`-separated segments up to the segment containing `col`.
        let mut cursor = dot_pos;
        let mut segments = Vec::new();
        let mut hovered_span = None;
        for part in rest.split('.') {
            if part.is_empty() {
                break;
            }
            let seg_end = cursor + part.len();
            segments.push(part);
            if (cursor..=seg_end).contains(&col) {
                hovered_span = Some((line_start + cursor)..(line_start + seg_end));
                break;
            }
            cursor = seg_end + 1;
        }
        let hovered_span = hovered_span?;
        let members: Vec<PathMember> = segments
            .iter()
            .map(|seg| {
                if let Ok(idx) = seg.parse::<usize>() {
                    PathMember::int(idx, false, nu_protocol::Span::unknown())
                } else {
                    PathMember::string(
                        (*seg).to_string(),
                        false,
                        nu_protocol::casing::Casing::Sensitive,
                        nu_protocol::Span::unknown(),
                    )
                }
            })
            .collect();
        let usage_ty =
            nusage_model::nu_type(&nusage_model::NuType(prelude::usage_type(cmd))).ok()?;
        let field_ty = usage_ty.follow_cell_path(&members)?;
        let path_str = segments.join(".");
        let mut md = format!("```nu\n$usage.{path_str}: {field_ty}\n```");
        append_field_metadata(&mut md, cmd, &members);
        Some(json!({
            "contents": {"kind": "markdown", "value": md},
            "range": document.range(&hovered_span, self.encoding),
        }))
    }

    fn hover_header_line(
        &self,
        document: &Document,
        line_idx: usize,
        offset: usize,
    ) -> Option<Json> {
        let line = document.line(line_idx);
        let is_kdl_file = document
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext == "kdl");
        let (prefix_len, is_nusage, body) = if let Some(rest) = strip_usage_prefix(line) {
            (line.len() - rest.len(), false, rest)
        } else if let Some(rest) = strip_nusage_prefix(line) {
            (line.len() - rest.len(), true, rest)
        } else if is_kdl_file {
            (0, false, line)
        } else {
            return None;
        };

        let line_start = document
            .text
            .split_inclusive('\n')
            .take(line_idx)
            .map(str::len)
            .sum::<usize>();
        let col = offset.saturating_sub(line_start);

        // Hovering on the `#USAGE` or `#NUSAGE` directive marker itself.
        if !is_kdl_file && col < prefix_len {
            let md = if is_nusage {
                "**`#NUSAGE`** — nusage extension header block.\n\nDeclares typed script contracts outside `#USAGE` (`nusage-error`, `nusage-input`, `nusage-effect`, `nusage-require`) so Mise and raw `usage` parse `#USAGE` cleanly."
            } else {
                "**`#USAGE`** — Usage KDL interface header.\n\nDeclares CLI arguments, flags, subcommands, clauses, and typed outputs; nusage derives `$usage`'s static Nushell type and argument parser from these nodes."
            };
            return Some(json!({
                "contents": {"kind": "markdown", "value": md},
                "range": document.range(&(line_start..line_start + prefix_len), self.encoding),
            }));
        }

        let trimmed_start = prefix_len + (body.len() - body.trim_start().len());
        let trimmed = body.trim_start();
        let node_name = first_kdl_token(trimmed)?;
        let node_end = trimmed_start + node_name.len();
        let first_arg = first_kdl_quoted_arg(trimmed.get(node_name.len()..).unwrap_or(""));

        let commands: Vec<&Command> = if let Some(analysis) = &document.analysis {
            analysis.commands.iter().collect()
        } else {
            let doc_abs =
                std::path::absolute(&document.path).unwrap_or_else(|_| document.path.clone());
            let owning: Vec<&Command> = self
                .documents
                .values()
                .filter_map(|doc| {
                    let analysis = doc.analysis.as_ref()?;
                    let owns = doc_depends_on_path(doc, analysis, &doc_abs)
                        || analysis.handlers.iter().any(|v| {
                            v.handler.file == doc_abs
                                || v.declaration.as_ref().is_some_and(|d| d.file == doc_abs)
                        });
                    owns.then_some(analysis.commands.iter())
                })
                .flatten()
                .collect();
            if owning.is_empty() {
                self.all_commands().collect()
            } else {
                owning
            }
        };

        let md = describe_header_node(node_name, first_arg.as_deref(), &commands)?;
        Some(json!({
            "contents": {"kind": "markdown", "value": md},
            "range": document.range(&(line_start + trimmed_start..line_start + node_end), self.encoding),
        }))
    }

    /// Generate `textDocument/codeAction` quick-fixes for the requested range and diagnostics.
    pub(super) fn code_actions(&self, uri: &str, params: &Json) -> Vec<Json> {
        if let Some(only) = params.pointer("/context/only").and_then(Json::as_array) {
            let wants_quickfix = only
                .iter()
                .filter_map(Json::as_str)
                .any(|kind| kind == "quickfix" || kind.starts_with("quickfix."));
            if !wants_quickfix {
                return Vec::new();
            }
        }
        let Some((document, analysis)) = self.analysed(uri) else {
            return Vec::new();
        };
        let req_start_line = params
            .pointer("/range/start/line")
            .and_then(Json::as_u64)
            .unwrap_or(0) as usize;
        let req_end_line = params
            .pointer("/range/end/line")
            .and_then(Json::as_u64)
            .unwrap_or(req_start_line as u64) as usize;
        let context_diags: Vec<Json> = params
            .pointer("/context/diagnostics")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();

        let mut actions = Vec::new();

        // 1 & 2. Quick-fixes from static typed-error diagnostics (`non_exhaustive_result_match`, `undeclared_propagated_error`).
        for diag in &analysis.error_diagnostics {
            let diag_line = diag.line.saturating_sub(1);
            match diag.code.as_str() {
                "non_exhaustive_result_match" => {
                    if let Some(action) = quickfix_non_exhaustive_match(
                        uri,
                        document,
                        diag,
                        diag_line,
                        req_start_line,
                        req_end_line,
                        &context_diags,
                        self.encoding,
                    ) {
                        actions.push(action);
                    }
                }
                "undeclared_propagated_error" => {
                    let overlaps = (diag_line >= req_start_line && diag_line <= req_end_line)
                        || context_diags.iter().any(|d| {
                            d.get("code").and_then(Json::as_str)
                                == Some("undeclared_propagated_error")
                        });
                    if overlaps
                        && let Some(action) = quickfix_undeclared_propagated_error(
                            uri,
                            document,
                            diag,
                            &context_diags,
                            self.encoding,
                        )
                    {
                        actions.push(action);
                    }
                }
                _ => {}
            }
        }

        // 3. Scaffold missing `export def <cmd> [usage]` handler.
        if let Some(header) = &analysis.header
            && let Some(action) = quickfix_missing_handler(
                uri,
                document,
                header,
                req_start_line,
                req_end_line,
                &context_diags,
                self.encoding,
            )
        {
            actions.push(action);
        }

        // 4. Rewrite `run x.nu` -> `./x.nu` for `calls::Finding`.
        for finding in &analysis.calls.findings {
            let start_pos = document.position(finding.span.start, self.encoding);
            let end_pos = document.position(finding.span.end, self.encoding);
            let f_start_line = start_pos["line"].as_u64().unwrap_or(0) as usize;
            let f_end_line = end_pos["line"].as_u64().unwrap_or(f_start_line as u64) as usize;
            let overlaps = f_start_line <= req_end_line && f_end_line >= req_start_line;
            if overlaps
                && let Some(action) =
                    quickfix_run_call(uri, document, finding, &context_diags, self.encoding)
            {
                actions.push(action);
            }
        }

        actions
    }
}

/// Run trailing-`.` completion outside `Mutex<State>`.
/// Uses the cached `HandlerView` types directly (via a single fast `handlers_with_texts` parse) when the root's header has not changed, falling back to `crate::declared` only for that owning root when needed.
pub(super) fn compute_dot_completion(
    doc_path: &Path,
    doc_text: &str,
    offset: usize,
    encoding: Encoding,
    mut texts: Texts,
    candidates: &[DotCandidate],
) -> Option<Json> {
    if let Some(entry) = texts.get_mut(doc_path) {
        if offset <= entry.len() && entry.is_char_boundary(offset) {
            entry.insert(offset, '_');
        }
    } else {
        let mut patched = doc_text.to_string();
        if offset <= patched.len() && patched.is_char_boundary(offset) {
            patched.insert(offset, '_');
        }
        texts.insert(doc_path.to_path_buf(), patched);
    }

    let doc_view = Document {
        path: doc_path.to_path_buf(),
        text: doc_text.to_string(),
        nu_version: 1,
        revision: 1,
        is_nu: true,
        analysis: None,
        last_handlers: Vec::new(),
        last_header_hash: 0,
    };

    for candidate in candidates {
        // Fast path: header hash matches cached handler types, so parse only the Nu handler module without calling `crate::declared`.
        if candidate.header_matches {
            let root_source = texts
                .get(&candidate.root_path)
                .map(String::as_str)
                .unwrap_or(&candidate.root_text);
            if let Ok(parsed_handlers) =
                nusage_nu::handlers_with_texts(&candidate.root_path, root_source, &texts)
            {
                let views: Vec<HandlerView> = parsed_handlers
                    .into_values()
                    .filter_map(|handler| {
                        let ty = candidate
                            .cached_types
                            .get(&(handler.file.clone(), handler.definition.clone()))?
                            .clone();
                        Some(HandlerView {
                            command: nusage_spec::CommandPath::root(),
                            declaration: None,
                            handler,
                            ty,
                        })
                    })
                    .collect();
                if let Some(items) = complete(views.iter(), &doc_view, offset, true, encoding) {
                    return Some(items);
                }
            }
        }

        // Fallback: header changed or no cached handler views yet; call `crate::declared` ONLY for this single owning root.
        let Ok((base, path)) = crate::calls::place_in_tree_in(&candidate.root_path, &texts) else {
            continue;
        };
        let mut views = Vec::new();
        let _ = crate::declared(
            &base,
            &path,
            &texts,
            Some(&crate::SpecContext::default()),
            &mut views,
        );
        if let Some(items) = complete(views.iter(), &doc_view, offset, true, encoding) {
            return Some(items);
        }
    }
    None
}

fn complete<'a>(
    views: impl Iterator<Item = &'a HandlerView>,
    document: &Document,
    offset: usize,
    empty: bool,
    encoding: Encoding,
) -> Option<Json> {
    for view in views.filter(|v| v.handler.file == document.path) {
        for (field, span) in view.handler.fields.iter().zip(&view.handler.field_spans) {
            if !(span.start..=span.end).contains(&offset) {
                continue;
            }
            let (_, parent) = field.members.split_last()?;
            let ty = view.field_type(parent)?;
            let (columns, projected) = match ty.as_ref() {
                Type::Record(columns) => (columns, false),
                Type::Table(columns) => (columns, true),
                Type::List(row) => {
                    let Type::Record(columns) = row.as_ref() else {
                        return None;
                    };
                    (columns, true)
                }
                _ => return None,
            };
            let prefix = document.text.get(span.start..offset)?;
            let range = document.range(
                &(span.start..if empty { offset } else { span.end }),
                encoding,
            );
            return Some(Json::Array(
                columns
                    .iter()
                    .filter(|(name, _)| name.starts_with(prefix))
                    .map(|(name, ty)| {
                        let detail = if projected {
                            Type::list(ty.clone()).to_string()
                        } else {
                            ty.to_string()
                        };
                        json!({
                            "label": name, "kind": 5, "detail": detail,
                            "textEdit": {"range": range, "newText": name}
                        })
                    })
                    .collect(),
            ));
        }
    }
    None
}

/// Match `offset` against the final member span or any earlier dot-chain segment (including `$request` or an immutable alias variable) leading into it.
fn match_handler_path_segment<'a>(
    source: &str,
    members: &'a [PathMember],
    last_span: &std::ops::Range<usize>,
    offset: usize,
) -> Option<(&'a [PathMember], std::ops::Range<usize>)> {
    if (last_span.start..=last_span.end).contains(&offset) {
        return Some((members, last_span.clone()));
    }
    if offset > last_span.start || members.is_empty() {
        return None;
    }
    let mut cursor = last_span.start;
    let mut depth = members.len();
    while depth > 0 {
        // Expect `.` immediately before the current segment.
        let before = source.get(..cursor)?;
        let dot_pos = before.len().checked_sub(1)?;
        if before.as_bytes().get(dot_pos) != Some(&b'.') {
            return None;
        }
        let seg_end = dot_pos;
        let bytes = source.as_bytes();
        let mut seg_start = seg_end;
        while seg_start > 0 {
            let b = bytes[seg_start - 1];
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'$') {
                seg_start -= 1;
            } else {
                break;
            }
        }
        if seg_start == seg_end {
            return None;
        }
        depth -= 1;
        let seg = source.get(seg_start..seg_end)?;
        if (seg_start..=seg_end).contains(&offset) {
            return Some((&members[..depth], seg_start..seg_end));
        }
        if seg.starts_with('$') {
            // Reached the root variable (`$request` or an immutable alias like `$args`).
            return None;
        }
        cursor = seg_start;
    }
    None
}

fn members_to_column_name(members: &[PathMember]) -> String {
    members
        .iter()
        .map(|m| match m {
            PathMember::String { val, .. } => val.clone(),
            PathMember::Int { val, .. } => val.to_string(),
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn resolve_handler_field_type(view: &HandlerView, members: &[PathMember]) -> Option<Type> {
    if let Some(ty) = view.field_type(members) {
        return Some(ty.into_owned());
    }
    let (last, parent) = members.split_last()?;
    let PathMember::String { val, .. } = last else {
        return None;
    };
    let parent_ty = view.field_type(parent)?;
    let cols = match parent_ty.as_ref() {
        Type::Table(cols) => cols,
        Type::List(inner) => match inner.as_ref() {
            Type::Record(cols) => cols,
            _ => return None,
        },
        _ => return None,
    };
    cols.iter()
        .find(|(name, _)| name == val)
        .map(|(_, ty)| Type::list(ty.clone()))
}

fn append_field_metadata(md: &mut String, cmd: &Command, members: &[PathMember]) {
    let names: Vec<&str> = members
        .iter()
        .filter_map(|m| match m {
            PathMember::String { val, .. } => Some(val.as_str()),
            _ => None,
        })
        .collect();
    let param: Option<&Param> = match names.as_slice() {
        ["args", key] => cmd.positionals.iter().find(|p| !p.clause && p.key == *key),
        ["flags", key] => cmd.flags.iter().find(|p| !p.clause && p.key == *key),
        ["clauses", _, "args", key] => cmd.positionals.iter().find(|p| p.clause && p.key == *key),
        ["clauses", _, "flags", key] => cmd.flags.iter().find(|p| p.clause && p.key == *key),
        _ => None,
    };
    if let Some(param) = param {
        append_param_doc(md, param);
        return;
    }
    match names.as_slice() {
        ["cmd"] => md.push_str("\n\nSelected subcommand path words bound by Usage."),
        ["args"] => md.push_str("\n\nPositional arguments declared in `#USAGE`."),
        ["flags"] => md.push_str("\n\nFlags declared in `#USAGE`."),
        ["clauses"] => md.push_str("\n\nRepeatable clause groups declared in `#USAGE`."),
        _ => {}
    }
}

fn append_param_doc(md: &mut String, param: &Param) {
    if let Some(doc) = &param.doc {
        md.push_str(&format!("\n\n{doc}"));
    }
    let mut details = Vec::new();
    details.push(format!("Usage: `{}`", param.usage_name));
    let kind_label = match param.kind {
        ParamKind::Required => "required positional",
        ParamKind::Optional => "optional positional",
        ParamKind::Rest => "variadic positional",
        ParamKind::Switch => "switch flag",
        ParamKind::Valued => "valued flag",
        ParamKind::Repeated => "repeated flag",
        ParamKind::Count => "counted flag",
    };
    details.push(kind_label.to_string());
    if let Some(default) = &param.default {
        details.push(format!("default: `{}`", nusage_nu::nuon(default)));
    }
    if let Some(Completer::Inline(choices)) = &param.completer
        && !choices.is_empty()
    {
        details.push(format!("choices: `{}`", choices.join("`, `")));
    }
    if !param.task_types.is_empty() {
        let tasks: Vec<&str> = param.task_types.iter().map(|t| t.task.as_str()).collect();
        details.push(format!("task types: `{}`", tasks.join("`, `")));
    }
    md.push_str(&format!("\n\n{}", details.join(" · ")));
}

fn strip_usage_prefix(line: &str) -> Option<&str> {
    line.strip_prefix("#USAGE")
        .or_else(|| line.strip_prefix("#[USAGE]"))
        .or_else(|| line.strip_prefix("# [USAGE]"))
}

fn strip_nusage_prefix(line: &str) -> Option<&str> {
    line.strip_prefix("#NUSAGE")
        .or_else(|| line.strip_prefix("#[NUSAGE]"))
        .or_else(|| line.strip_prefix("# [NUSAGE]"))
}

fn first_kdl_token(text: &str) -> Option<&str> {
    let end = text
        .find(|c: char| c.is_whitespace() || matches!(c, '{' | '}' | ';' | '(' | ')' | '='))
        .unwrap_or(text.len());
    let tok = &text[..end];
    (!tok.is_empty()).then_some(tok)
}

fn first_kdl_quoted_arg(rest: &str) -> Option<String> {
    let rest = rest.trim_start();
    // Skip optional KDL type annotation `(type)` before the string argument.
    let rest = if let Some(after_paren) = rest.strip_prefix('(') {
        let close = after_paren.find(')')?;
        after_paren[close + 1..].trim_start()
    } else {
        rest
    };
    if let Some(after_q) = rest.strip_prefix('"') {
        let end = after_q.find('"')?;
        return Some(after_q[..end].to_string());
    }
    first_kdl_token(rest).map(str::to_string)
}

fn describe_header_node(
    node_name: &str,
    first_arg: Option<&str>,
    commands: &[&Command],
) -> Option<String> {
    match node_name {
        "arg" => {
            if let Some(arg_spec) = first_arg {
                let raw_name = arg_spec
                    .trim_matches(|c| matches!(c, '<' | '>' | '[' | ']' | '.'));
                let key = nusage_model::identifier(raw_name).key;
                if let Some(param) = commands
                    .iter()
                    .flat_map(|c| &c.positionals)
                    .find(|p| p.key == key || p.usage_name == raw_name)
                {
                    let mut md = format!(
                        "```nu\n$usage.args.{}: {}\n```",
                        param.key,
                        param.bound_type()
                    );
                    append_param_doc(&mut md, param);
                    return Some(md);
                }
            }
            Some("**`arg`** — Declares a positional argument bound under `$usage.args.<name>`.".into())
        }
        "flag" => {
            if let Some(flag_spec) = first_arg {
                let long_token = flag_spec
                    .split_whitespace()
                    .find_map(|w| w.strip_prefix("--"))
                    .or_else(|| flag_spec.split_whitespace().find_map(|w| w.strip_prefix('-')));
                if let Some(raw_name) = long_token {
                    let key = nusage_model::identifier(raw_name).key;
                    if let Some(param) = commands
                        .iter()
                        .flat_map(|c| &c.flags)
                        .find(|p| p.key == key || p.usage_name == raw_name)
                    {
                        let mut md = format!(
                            "```nu\n$usage.flags.{}: {}\n```",
                            param.key,
                            param.bound_type()
                        );
                        append_param_doc(&mut md, param);
                        return Some(md);
                    }
                }
            }
            Some("**`flag`** — Declares a CLI flag bound under `$usage.flags.<name>`.".into())
        }
        "cmd" => {
            if let Some(name) = first_arg
                && let Some(cmd) = commands
                    .iter()
                    .find(|c| c.path.words().last().map(String::as_str) == Some(name))
            {
                let mut md = format!("**`cmd \"{name}\"`**");
                if let Some(about) = &cmd.about {
                    md.push_str(&format!(" — {about}"));
                }
                md.push_str(&format!("\n\n```nu\n{}\n```", prelude::usage_type(cmd)));
                if let Some(handler) = cmd.execution.handler() {
                    md.push_str(&format!("\n\nHandler: `export def {} [usage]`", nusage_nu::word(handler)));
                }
                return Some(md);
            }
            Some("**`cmd`** — Declares a subcommand backed by an exported Nu handler (`export def <name> [usage]`) or child script.".into())
        }
        "output" => {
            if let Some(cmd) = commands.first()
                && let Some(ty) = cmd.result_type()
            {
                return Some(format!(
                    "**`output`** — Declares a typed command output.\n\n```nu\n-> {}\n```",
                    ty.as_str()
                ));
            }
            Some("**`output`** — Declares a typed output format, framing, or JSON Schema contract.".into())
        }
        "nusage-error" => {
            if let Some(tag) = first_arg
                && let Some(variant) = commands
                    .iter()
                    .flat_map(|c| &c.errors)
                    .find(|e| e.tag == tag)
            {
                let mut md = format!(
                    "**`nusage-error \"{tag}\"`** — Declared expected failure variant.\n\n```nu\n{{ _tag: \"Err\", error: {{ _tag: \"{tag}\", data: {} }} }}\n```",
                    variant.payload_type.as_str()
                );
                if let Some(doc) = &variant.doc {
                    md.push_str(&format!("\n\n{doc}"));
                }
                return Some(md);
            }
            Some("**`nusage-error`** — Declares a typed expected failure variant returned as `{ _tag: \"Err\", error: { _tag, data } }` and checked for exhaustive `match` handling.".into())
        }
        "nusage-input" => {
            if let Some(cmd) = commands.iter().find(|c| c.input.is_some())
                && let Some(inp) = &cmd.input
            {
                return Some(format!(
                    "**`nusage-input \"{}\"`** — Declares typed pipeline input (`$in`).\n\n```nu\n$in: {}\n```",
                    inp.name,
                    cmd.input_type().as_str()
                ));
            }
            Some("**`nusage-input`** — Declares the typed pipeline (`$in`) contract accepted by this command.".into())
        }
        "nusage-effect" => Some(
            "**`nusage-effect`** — Declares the static effect kind (`pure`, `read`, `write`, `observe`, `mutate`, `delegate`) and authority for `nus plan`."
                .into(),
        ),
        "nusage-require" => Some(
            "**`nusage-require`** — Declares a host capability or environment variable required by this command. `nus plan` lists it for the command and its callers, and a script does not start without the variable in `env=`. With `secret=#true`, no parameter may take that variable."
                .into(),
        ),
        "nusage-args" => Some(
            "**`nusage-args`** — Specifies extra CLI arguments selecting a structured `output` when Usage's `select=` cannot express them."
                .into(),
        ),
        "nusage-decode" => Some(
            "**`nusage-decode`** — Specifies a custom Nushell pipeline to decode raw command output into a typed value."
                .into(),
        ),
        "nusage-encode" => Some(
            "**`nusage-encode`** — Specifies a custom Nushell pipeline to encode typed `$in` input before sending to a binary."
                .into(),
        ),
        "nusage-via" => Some(
            "**`nusage-via`** — Specifies extra CLI words (such as `-`) passed when piping `nusage-input` on stdin."
                .into(),
        ),
        "subcommand_required" => Some(
            "**`subcommand_required`** — Marks a command as a namespace requiring a subcommand rather than a root `main` handler."
                .into(),
        ),
        "clause" => Some(
            "**`clause`** — Declares a repeatable group of positional args and flags bound as a table/list under `$usage.clauses.<name>`."
                .into(),
        ),
        "alias" => Some("**`alias`** — Declares an alternate command name in Usage.".into()),
        "about" | "long_about" => Some(format!("**`{node_name}`** — Command documentation shown in `--help` and generated Nu doc comments.")),
        "complete" => Some("**`complete`** — Configures dynamic or static shell completions for an argument or flag.".into()),
        "mount" => Some("**`mount`** — Dynamically mounts subcommands produced by a Usage KDL provider command.".into()),
        "include" => Some("**`include`** — Includes shared Usage KDL declarations from another file.".into()),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn quickfix_non_exhaustive_match(
    uri: &str,
    document: &Document,
    diag: &nusage_nu::plan::PlanDiagnostic,
    diag_line: usize,
    req_start_line: usize,
    req_end_line: usize,
    context_diags: &[Json],
    encoding: Encoding,
) -> Option<Json> {
    let block = find_match_block_span(&document.text, diag_line)?;
    let close_pos = document.position(block.close_brace, encoding);
    let close_line = close_pos["line"].as_u64().unwrap_or(diag_line as u64) as usize;
    let overlaps = (req_start_line <= close_line && req_end_line >= diag_line)
        || context_diags.iter().any(|d| {
            d.get("code").and_then(Json::as_str) == Some("non_exhaustive_result_match")
                && line_of(&d["range"]) == Some(diag_line as u64)
        });
    if !overlaps {
        return None;
    }

    let block_body = document.text.get(block.open_brace..block.close_brace)?;
    let missing = parse_missing_match_arms(&diag.message, block_body, document.line(diag_line));
    if missing.arms.is_empty() {
        return None;
    }

    let (insert_offset, new_text) = format_match_arm_insertion(
        &document.text,
        block.open_brace,
        block.close_brace,
        diag_line,
        &missing.arms,
    );
    let pos = document.position(insert_offset, encoding);
    let matched_diags: Vec<Json> = context_diags
        .iter()
        .filter(|d| {
            d.get("code").and_then(Json::as_str) == Some("non_exhaustive_result_match")
                && line_of(&d["range"]) == Some(diag_line as u64)
        })
        .cloned()
        .collect();

    let title = format!("Insert missing match arms ({})", missing.labels.join(", "));
    let mut action = json!({
        "title": title,
        "kind": "quickfix",
        "isPreferred": true,
        "edit": {
            "changes": {
                uri: [{
                    "range": {"start": pos, "end": pos},
                    "newText": new_text,
                }]
            }
        }
    });
    if !matched_diags.is_empty() {
        action["diagnostics"] = Json::Array(matched_diags);
    }
    Some(action)
}

struct MatchBlockSpan {
    open_brace: usize,
    close_brace: usize,
}

fn find_match_block_span(source: &str, match_line: usize) -> Option<MatchBlockSpan> {
    let line_start: usize = source
        .split_inclusive('\n')
        .take(match_line)
        .map(str::len)
        .sum();
    let tail = source.get(line_start..)?;
    let line_end = tail.find('\n').unwrap_or(tail.len());
    let line = &tail[..line_end];

    // Locate all `match` keywords on `match_line` (outside strings and comments).
    // Withhold edits when there are zero or multiple `match` expressions on the same line.
    let match_offsets = find_match_keywords_in_line(line);
    if match_offsets.len() != 1 {
        return None;
    }

    // Advance past `match` and its scrutinee expression to locate the actual match body `{`.
    let mut i = match_offsets[0] + "match".len();
    let bytes = tail.as_bytes();
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i >= bytes.len() || matches!(bytes[i], b'\n' | b'\r' | b'#' | b';') {
        return None;
    }

    // Skip one scrutinee expression: parenthesized/bracketed/record literal, string, or variable/word path.
    i = skip_scrutinee(bytes, i)?;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    let open_brace = line_start + i;
    let close_rel = find_matching_close_brace(bytes, i)?;
    let close_brace = line_start + close_rel;
    let body = source.get(open_brace + 1..close_brace)?;
    // Sanity check: a match block is either empty or contains at least one `=>` arm.
    if !body.trim().is_empty() && !body.contains("=>") {
        return None;
    }
    Some(MatchBlockSpan {
        open_brace,
        close_brace,
    })
}

fn find_match_keywords_in_line(line: &str) -> Vec<usize> {
    let bytes = line.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => break,
            b'"' | b'\'' | b'`' => {
                i = skip_quoted(bytes, i);
            }
            b'm' if bytes[i..].starts_with(b"match") => {
                let before_ok =
                    i == 0 || (!is_ident(bytes[i - 1]) && !matches!(bytes[i - 1], b'$' | b'.'));
                let after = i + 5;
                let after_ok = after == bytes.len() || !is_ident(bytes[after]);
                if before_ok && after_ok {
                    found.push(i);
                    i = after;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    found
}

fn skip_quoted(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if quote == b'"' && bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_balanced(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' | b'\'' | b'`' => {
                i = skip_quoted(bytes, i);
            }
            b if b == open => {
                depth += 1;
                i += 1;
            }
            b if b == close => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn skip_scrutinee(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = match bytes.get(start)? {
        b'(' => skip_balanced(bytes, start, b'(', b')')?,
        b'[' => skip_balanced(bytes, start, b'[', b']')?,
        b'{' => skip_balanced(bytes, start, b'{', b'}')?,
        b'"' | b'\'' | b'`' => skip_quoted(bytes, start),
        _ => {
            let mut j = start;
            while j < bytes.len()
                && !matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r' | b'{' | b';' | b'#')
            {
                j += 1;
            }
            if j == start {
                return None;
            }
            j
        }
    };
    // Consume any trailing cell-path suffix (e.g. `(gate check).error._tag`).
    while bytes.get(i) == Some(&b'.') {
        i += 1;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-' | b'?'))
        {
            i += 1;
        }
    }
    Some(i)
}

fn find_matching_close_brace(bytes: &[u8], open_idx: usize) -> Option<usize> {
    skip_balanced(bytes, open_idx, b'{', b'}').map(|end| end - 1)
}

struct MissingMatchArms {
    labels: Vec<String>,
    arms: Vec<String>,
}

fn parse_missing_match_arms(
    message: &str,
    block_body: &str,
    match_line_text: &str,
) -> MissingMatchArms {
    let mut labels = Vec::new();
    let mut arms = Vec::new();

    if message.starts_with("non-exhaustive match on Result `_tag`") {
        let missing_section = message
            .split_once(": missing ")
            .map(|(_, r)| r)
            .unwrap_or("");
        if missing_section.starts_with("Ok") {
            labels.push("Ok".into());
            arms.push("\"Ok\" => null".into());
        }
        if missing_section.contains("Err") {
            labels.push("Err".into());
            arms.push("\"Err\" => { error make {msg: \"unhandled Err\"} }".into());
        }
        return MissingMatchArms { labels, arms };
    }

    if message.starts_with("non-exhaustive match on error from ") {
        let tags = extract_bracketed_tags(message);
        let is_tag_string = match_line_text.contains("._tag")
            || (!block_body.contains("_tag:")
                && block_body.contains("=>")
                && block_body.contains('"'));
        for tag in tags {
            labels.push(tag.clone());
            if is_tag_string {
                arms.push(format!(
                    "{tag:?} => {{ error make {{msg: \"unhandled {tag}\"}} }}"
                ));
            } else {
                arms.push(format!(
                    "{{ _tag: {tag:?}, data: $data }} => {{ error make {{msg: \"unhandled {tag}\"}} }}"
                ));
            }
        }
        return MissingMatchArms { labels, arms };
    }

    // Standard `match $r { ... }` on full Result record.
    let missing_section = message
        .split_once(": missing ")
        .map(|(_, r)| r)
        .unwrap_or("");
    if missing_section.starts_with("Ok") {
        labels.push("Ok".into());
        arms.push("{ _tag: \"Ok\", value: $value } => $value".into());
    }
    for tag in extract_bracketed_tags(missing_section) {
        labels.push(tag.clone());
        arms.push(format!(
            "{{ _tag: \"Err\", error: {{ _tag: {tag:?}, data: $data }} }} => {{ error make {{msg: \"unhandled {tag}\"}} }}"
        ));
    }
    MissingMatchArms { labels, arms }
}

fn format_match_arm_insertion(
    source: &str,
    open_brace: usize,
    close_brace: usize,
    match_line: usize,
    arms: &[String],
) -> (usize, String) {
    let match_line_text = source.split('\n').nth(match_line).unwrap_or("");
    let match_indent: String = match_line_text
        .chars()
        .take_while(|c| *c == ' ' || *c == '\t')
        .collect();
    let inside = &source[open_brace + 1..close_brace];
    let is_multiline = inside.contains('\n');

    if is_multiline {
        let arm_indent = inside
            .lines()
            .skip(1)
            .find(|l| !l.trim().is_empty())
            .map(|l| {
                l.chars()
                    .take_while(|c| *c == ' ' || *c == '\t')
                    .collect::<String>()
            })
            .unwrap_or_else(|| format!("{match_indent}    "));

        // Insert at the start of the line holding `}` (right before `}`'s leading whitespace).
        let before_close = &source[..close_brace];
        let close_line_start = before_close.rfind('\n').map_or(0, |at| at + 1);
        let close_prefix = &source[close_line_start..close_brace];
        if close_prefix.trim().is_empty() {
            let mut insertion = String::new();
            for arm in arms {
                insertion.push_str(&arm_indent);
                insertion.push_str(arm);
                insertion.push('\n');
            }
            (close_line_start, insertion)
        } else {
            let mut insertion = String::from("\n");
            for arm in arms {
                insertion.push_str(&arm_indent);
                insertion.push_str(arm);
                insertion.push('\n');
            }
            insertion.push_str(&match_indent);
            (close_brace, insertion)
        }
    } else {
        let arm_indent = format!("{match_indent}    ");
        let mut insertion = String::from("\n");
        for arm in arms {
            insertion.push_str(&arm_indent);
            insertion.push_str(arm);
            insertion.push('\n');
        }
        insertion.push_str(&match_indent);
        (close_brace, insertion)
    }
}

fn quickfix_undeclared_propagated_error(
    uri: &str,
    document: &Document,
    diag: &nusage_nu::plan::PlanDiagnostic,
    context_diags: &[Json],
    encoding: Encoding,
) -> Option<Json> {
    let tags = extract_bracketed_tags(&diag.message);
    if tags.is_empty() {
        return None;
    }

    // Place `#NUSAGE nusage-error "<Tag>"` after existing `#NUSAGE` or `#USAGE` header lines
    // (never interleaved inside a `#USAGE` block!).
    let mut last_nusage: Option<usize> = None;
    let mut last_usage: Option<usize> = None;
    let mut has_shebang = false;
    for (idx, line) in document.text.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0 && trimmed.starts_with("#!") {
            has_shebang = true;
            continue;
        }
        if strip_nusage_prefix(line).is_some() {
            last_nusage = Some(idx);
        } else if strip_usage_prefix(line).is_some() {
            last_usage = Some(idx);
        } else if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        } else {
            break;
        }
    }
    let insert_line = last_nusage
        .or(last_usage)
        .map(|l| l + 1)
        .unwrap_or(usize::from(has_shebang));

    let line_count = document.text.split('\n').count();
    let mut lines_text = String::new();
    for tag in &tags {
        lines_text.push_str(&format!("#NUSAGE nusage-error {tag:?}\n"));
    }
    let (range, new_text) = if insert_line < line_count {
        let pos = json!({"line": insert_line, "character": 0});
        (json!({"start": pos, "end": pos}), lines_text)
    } else {
        let last_idx = line_count.saturating_sub(1);
        let end_char = units(document.line(last_idx), encoding);
        let pos = json!({"line": last_idx, "character": end_char});
        (json!({"start": pos, "end": pos}), format!("\n{lines_text}"))
    };

    let title = if tags.len() == 1 {
        format!("Add `#NUSAGE nusage-error {:?}`", tags[0])
    } else {
        format!("Add `#NUSAGE nusage-error` ({})", tags.join(", "))
    };
    let matched_diags: Vec<Json> = context_diags
        .iter()
        .filter(|d| d.get("code").and_then(Json::as_str) == Some("undeclared_propagated_error"))
        .cloned()
        .collect();
    let mut action = json!({
        "title": title,
        "kind": "quickfix",
        "isPreferred": true,
        "edit": {
            "changes": {
                uri: [{
                    "range": range,
                    "newText": new_text,
                }]
            }
        }
    });
    if !matched_diags.is_empty() {
        action["diagnostics"] = Json::Array(matched_diags);
    }
    Some(action)
}

fn quickfix_missing_handler(
    uri: &str,
    document: &Document,
    header: &nusage_spec::Diagnostic,
    req_start_line: usize,
    req_end_line: usize,
    context_diags: &[Json],
    encoding: Encoding,
) -> Option<Json> {
    let rest = header.message.strip_prefix("missing handler `")?;
    let (name, _) = rest.split_once("`: define `export def ")?;
    let diag_line = header.line.map_or(0, |l| l.saturating_sub(1));
    let cmd_decl_line = find_cmd_declaration_line(&document.text, name);
    let overlaps = (diag_line >= req_start_line && diag_line <= req_end_line)
        || cmd_decl_line.is_some_and(|l| l >= req_start_line && l <= req_end_line)
        || context_diags.iter().any(|d| {
            d.get("message")
                .and_then(Json::as_str)
                .is_some_and(|m| m.starts_with("missing handler `"))
        });
    if !overlaps {
        return None;
    }

    let word = nusage_nu::word(name);
    let target_uri = if header.path == document.path {
        uri.to_string()
    } else {
        file_uri(&header.path)
    };
    let target_text = if header.path == document.path {
        document.text.clone()
    } else {
        std::fs::read_to_string(&header.path).unwrap_or_default()
    };
    let target_doc = Document {
        path: header.path.clone(),
        text: target_text,
        nu_version: 1,
        revision: 1,
        is_nu: true,
        analysis: None,
        last_handlers: Vec::new(),
        last_header_hash: 0,
    };
    let end_pos = target_doc.position(target_doc.text.len(), encoding);
    let leading = if target_doc.text.is_empty() || target_doc.text.ends_with("\n\n") {
        ""
    } else if target_doc.text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let snippet = format!("{leading}export def {word} [usage] {{\n    $usage\n}}\n");
    Some(json!({
        "title": format!("Scaffold `export def {word} [usage]`"),
        "kind": "quickfix",
        "isPreferred": true,
        "edit": {
            "changes": {
                target_uri: [{
                    "range": {"start": end_pos, "end": end_pos},
                    "newText": snippet,
                }]
            }
        }
    }))
}

fn find_cmd_declaration_line(source: &str, handler_name: &str) -> Option<usize> {
    let leaf = handler_name
        .split_whitespace()
        .last()
        .unwrap_or(handler_name);
    let quoted = format!("\"{leaf}\"");
    source.lines().enumerate().find_map(|(idx, line)| {
        let rest = strip_usage_prefix(line)?;
        (rest.contains("cmd ")
            && (rest.contains(&quoted) || rest.split_whitespace().any(|w| w == leaf)))
        .then_some(idx)
    })
}

fn quickfix_run_call(
    uri: &str,
    document: &Document,
    finding: &crate::calls::Finding,
    context_diags: &[Json],
    encoding: Encoding,
) -> Option<Json> {
    if !finding.message.starts_with("`run ") {
        return None;
    }
    let (_, after) = finding.message.split_once("; call it as `")?;
    let (target_path, _) = after.split_once("` instead")?;
    let prefix = document.text.get(..finding.span.start)?;
    let trimmed = prefix.trim_end_matches([' ', '\t']);
    let run_prefix = trimmed.strip_suffix("run")?;
    if run_prefix
        .chars()
        .last()
        .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-'))
    {
        return None;
    }
    let run_start = run_prefix.len();
    let replace_span = run_start..finding.span.end;
    let replacement = format_nu_command_path(target_path)?;
    let matched_diags: Vec<Json> = context_diags
        .iter()
        .filter(|d| d.get("message").and_then(Json::as_str) == Some(finding.message.as_str()))
        .cloned()
        .collect();
    let mut action = json!({
        "title": format!("Replace `run` with `{replacement}`"),
        "kind": "quickfix",
        "isPreferred": true,
        "edit": {
            "changes": {
                uri: [{
                    "range": document.range(&replace_span, encoding),
                    "newText": replacement,
                }]
            }
        }
    });
    if !matched_diags.is_empty() {
        action["diagnostics"] = Json::Array(matched_diags);
    }
    Some(action)
}

fn format_nu_command_path(path: &str) -> Option<String> {
    if path.is_empty() || path.contains(['`', '\n', '\r']) {
        return None;
    }
    let needs_backticks = path.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                ';' | '|'
                    | '#'
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '"'
                    | '\''
                    | '$'
                    | '&'
                    | '<'
                    | '>'
                    | ','
                    | '='
            )
    });
    Some(if needs_backticks {
        format!("`{path}`")
    } else {
        path.to_string()
    })
}

fn extract_bracketed_tags(message: &str) -> Vec<String> {
    let Some((_, after_open)) = message.split_once('[') else {
        return Vec::new();
    };
    let Some((inside, _)) = after_open.split_once(']') else {
        return Vec::new();
    };
    inside
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(state: &mut State, path: &Path, text: &str) -> String {
        let uri = file_uri(path);
        state.editor_says(json!({"method":"textDocument/didOpen", "params":{
            "textDocument":{"uri":uri,"languageId":"nushell","text":text,"version":1}
        }}));
        uri
    }

    fn items(state: &mut State, uri: &str, through: &str) -> Json {
        let document = &state.documents[uri];
        let offset = document.text.find(through).unwrap() + through.len();
        let position = document.position(offset, state.encoding);
        let routed = state.editor_says(json!({
            "id":1, "method":"textDocument/completion",
            "params":{"textDocument":{"uri":uri}, "position":position},
        }));
        assert!(
            routed.to_nu.is_empty(),
            "forwarded for {through}: {:?}",
            state.publish(uri)
        );
        routed.to_editor[0]["result"].clone()
    }

    #[test]
    fn completion_uses_the_export_and_immutable_alias_owning_the_cursor() {
        let path = std::env::temp_dir().join("nusage-handler-completion.nu");
        let source = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" { arg (int)"<id>"; flag "--env <name>" }
#USAGE cmd "list" { flag "--all" }
export def show [request] {
    let args = $request.args
    $args.typo
    $request.flags.e
}
export def list [request] { $request.flags.all }
"#;
        let mut state = State::default();
        let uri = open(&mut state, &path, source);
        let diag = &state.publish(&uri)["params"]["diagnostics"][0];
        assert_eq!(
            diag["range"],
            json!({
                "start":{"line":6,"character":10}, "end":{"line":6,"character":14}
            }),
            "{diag:?}"
        );
        let fields = items(&mut state, &uri, "$request.flags.e");
        assert_eq!(fields.as_array().unwrap().len(), 1);
        assert_eq!(fields[0]["label"], "env");
        let edited = source
            .replace("$args.typo", "$args.")
            .replace("flags.e", "flags.env");
        state.editor_says(json!({"method":"textDocument/didChange","params":{
            "textDocument":{"uri":uri, "version":2},"contentChanges":[{"text":edited}]
        }}));
        let fields = items(&mut state, &uri, "$args.");
        assert_eq!(fields[0]["label"], "id");
        assert_eq!(fields[0]["detail"], "int");
        assert_eq!(
            fields[0]["textEdit"]["range"]["start"],
            fields[0]["textEdit"]["range"]["end"]
        );
    }

    #[test]
    fn clause_completion_follows_rows_and_projected_columns() {
        let path = std::env::temp_dir().join("nusage-clause-completion.nu");
        let source = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "tag" {
#USAGE     clause "loras" {
#USAGE         arg "<lora>"
#USAGE         flag (float)"--strength <strength>" default="1.0"
#USAGE     }
#USAGE }
export def tag [request] {
    let rows = $request.clauses.loras
    let first = $rows.0
    $first.flags.st
    $rows.flags.st
}
"#;
        let mut state = State::default();
        let uri = open(&mut state, &path, source);
        for (through, expected) in [
            ("$first.flags.st", "float"),
            ("$rows.flags.st", "list<float>"),
        ] {
            let fields = items(&mut state, &uri, through);
            assert_eq!(fields[0]["label"], "strength");
            assert_eq!(fields[0]["detail"], expected);
        }
    }

    #[test]
    fn a_reexport_uses_the_open_implementation_for_diagnostics_and_completion() {
        let root =
            std::env::temp_dir().join(format!("nusage-handler-split-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let child = root.join("show.nu");
        std::fs::write(&child, "export def main [u] { $u.args.id }").unwrap();
        let mut state = State::default();
        let source = "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE cmd show { arg (int)\"<id>\" }\nexport use show.nu\n";
        let parent = open(&mut state, &root.join("items.nu"), source);
        let uri = open(
            &mut state,
            &child,
            "export def main [u] {\n  let args = $u.args\n  $args.i\n}",
        );
        let diag = &state.publish(&uri)["params"]["diagnostics"][0];
        assert_eq!(
            diag["range"]["start"],
            json!({"line":2,"character":8}),
            "{:?}",
            state.publish(&parent)
        );
        assert_eq!(items(&mut state, &uri, "$args.i")[0]["label"], "id");
        state.editor_says(json!({"method":"textDocument/didChange","params":{
            "textDocument":{"uri":uri, "version":2},"contentChanges":[{"text":"export def main [u] { $u.args.id }"}]
        }}));
        assert_eq!(state.publish(&uri)["params"]["diagnostics"], json!([]));
        std::fs::remove_dir_all(root).unwrap();
    }

    fn apply_text_edits(text: &str, edits: &[Json], encoding: Encoding) -> String {
        let mut doc = Document {
            path: PathBuf::from("/tmp/edit.nu"),
            text: text.to_string(),
            nu_version: 1,
            revision: 1,
            is_nu: true,
            analysis: None,
            last_handlers: Vec::new(),
            last_header_hash: 0,
        };
        for edit in edits {
            doc.apply(
                &json!({"range": edit["range"], "text": edit["newText"]}),
                encoding,
            );
        }
        doc.text
    }

    #[test]
    fn hover_provides_types_and_metadata_for_handler_fields_and_header_nodes() {
        let path = std::env::temp_dir().join(format!("nusage-lsp-hover-{}.nu", std::process::id()));
        let source = r#"#!/usr/bin/env nus
#USAGE subcommand_required #true
#USAGE cmd "show" help="Inspect an item" {
#USAGE   arg (int)"<id>" help="Numeric identifier"
#USAGE   flag "--env <name>" default="dev" help="Target environment"
#USAGE }
#NUSAGE nusage-error "Missing" help="Item was not found"
export def show [request] {
    let args = $request.args
    [$args.id $request.flags.env]
}
"#;
        let mut state = State::default();
        let uri = open(&mut state, &path, source);
        let analysis = state.documents[&uri].analysis.as_ref().unwrap();
        assert!(analysis.header.is_none(), "{:?}", analysis.header);

        let hover_at = |state: &mut State, needle: &str, into: usize| -> String {
            let doc = &state.documents[&uri];
            let offset = doc.text.find(needle).unwrap() + into;
            let pos = doc.position(offset, state.encoding);
            let routed = state.editor_says(json!({
                "id": 1,
                "method": "textDocument/hover",
                "params": {"textDocument": {"uri": uri}, "position": pos},
            }));
            assert!(
                routed.to_nu.is_empty(),
                "expected handled hover for {needle}"
            );
            routed.to_editor[0]["result"]["contents"]["value"]
                .as_str()
                .unwrap()
                .to_string()
        };

        // Handler `$request.flags.env` and aliased `$args.id` include type + Usage metadata.
        let id_hover = hover_at(&mut state, "$args.id", "$args.".len());
        assert!(id_hover.contains("$usage.args.id: int"), "{id_hover}");
        assert!(id_hover.contains("Numeric identifier"), "{id_hover}");

        let env_hover = hover_at(&mut state, "$request.flags.env", "$request.flags.".len());
        assert!(
            env_hover.contains("$usage.flags.env: string"),
            "{env_hover}"
        );
        assert!(env_hover.contains("Target environment"), "{env_hover}");
        assert!(env_hover.contains("default: `\"dev\"`"), "{env_hover}");

        // Handler parameter `[request]` shows full `$usage` record type.
        let param_hover = hover_at(&mut state, "[request]", 2);
        assert!(
            param_hover.contains("args: record<id: int>"),
            "{param_hover}"
        );

        // `#USAGE` and `#NUSAGE` header nodes return structured hover docs.
        let arg_node = hover_at(&mut state, "arg (int)", 1);
        assert!(arg_node.contains("$usage.args.id: int"), "{arg_node}");
        let err_node = hover_at(&mut state, "nusage-error \"Missing\"", 2);
        assert!(err_node.contains("nusage-error \"Missing\""), "{err_node}");
        assert!(err_node.contains("Item was not found"), "{err_node}");
    }

    #[test]
    fn code_actions_provide_all_four_quickfixes_and_edits_resolve_diagnostics() {
        let dir = std::env::temp_dir().join(format!("nusage-lsp-actions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let spec = dir.join("gate.usage.kdl");
        std::fs::write(
            &spec,
            "name \"gate\"\nbin \"gate\"\ncmd \"check\" {\n    nusage-error \"Missing\" code=2 channel=\"none\"\n    nusage-error \"Denied\" code=3 channel=\"none\"\n}\n",
        )
        .unwrap();
        let callee = dir.join("my helper.nu");
        std::fs::write(&callee, "#!/usr/bin/env nus\n1\n").unwrap();

        let actions_at = |state: &mut State, uri: &str, line: usize| -> Vec<Json> {
            let routed = state.editor_says(json!({
                "id": 1,
                "method": "textDocument/codeAction",
                "params": {
                    "textDocument": {"uri": uri},
                    "range": {
                        "start": {"line": line, "character": 0},
                        "end": {"line": line, "character": 0}
                    },
                    "context": {"diagnostics": []}
                }
            }));
            assert!(routed.to_nu.is_empty());
            routed.to_editor[0]["result"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        };

        // 1. Insert missing match arms for `non_exhaustive_result_match`.
        let mut state = State::with_specs(std::slice::from_ref(&spec));
        let match_path = dir.join("match_fix.nu");
        let match_src =
            "#!/usr/bin/env nus\nmatch (gate check) {\n    { _tag: \"Ok\", value: $v } => $v\n}\n";
        let uri = open(&mut state, &match_path, match_src);
        let actions = actions_at(&mut state, &uri, 1);
        let fix = actions
            .iter()
            .find(|a| {
                a["title"]
                    .as_str()
                    .is_some_and(|t| t.contains("Insert missing match arms"))
            })
            .expect("expected match quickfix");
        let edits = fix["edit"]["changes"][&uri].as_array().unwrap();
        let patched = apply_text_edits(match_src, edits, state.encoding);
        assert!(
            patched.contains("\"Missing\"") && patched.contains("\"Denied\""),
            "{patched}"
        );
        let reanalyzed = prelude::analyze_with_context(
            &match_path,
            &patched,
            &Texts::new(),
            std::slice::from_ref(&spec),
            Some(&[]),
            None,
        )
        .unwrap();
        assert!(
            reanalyzed.error_diagnostics.is_empty(),
            "patched match still had errors: {:?}",
            reanalyzed.error_diagnostics
        );

        // 2. Insert `#NUSAGE nusage-error "<Tag>"` for `undeclared_propagated_error`.
        let prop_path = dir.join("prop_fix.nu");
        let prop_src = "#!/usr/bin/env nus\n#USAGE flag \"--dry-run\"\ngate check\n";
        let uri = open(&mut state, &prop_path, prop_src);
        let actions = actions_at(&mut state, &uri, 2);
        let fix = actions
            .iter()
            .find(|a| {
                a["title"]
                    .as_str()
                    .is_some_and(|t| t.contains("#NUSAGE nusage-error"))
            })
            .expect("expected propagated error quickfix");
        let edits = fix["edit"]["changes"][&uri].as_array().unwrap();
        let patched = apply_text_edits(prop_src, edits, state.encoding);
        assert!(
            patched.contains("#USAGE flag \"--dry-run\"\n#NUSAGE nusage-error \"Denied\"\n#NUSAGE nusage-error \"Missing\"\n"),
            "{patched}"
        );
        let reanalyzed = prelude::analyze_with_context(
            &prop_path,
            &patched,
            &Texts::new(),
            std::slice::from_ref(&spec),
            Some(&[]),
            None,
        )
        .unwrap();
        assert!(
            reanalyzed.error_diagnostics.is_empty(),
            "patched propagation still had errors: {:?}",
            reanalyzed.error_diagnostics
        );

        // 3. Scaffold missing `export def <cmd> [usage]` handler.
        let handler_path = dir.join("handler_fix.nu");
        let handler_src = "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE cmd \"deploy\" { arg \"<env>\" }\n";
        let uri = open(&mut state, &handler_path, handler_src);
        let actions = actions_at(&mut state, &uri, 2);
        let fix = actions
            .iter()
            .find(|a| {
                a["title"]
                    .as_str()
                    .is_some_and(|t| t.contains("Scaffold `export def deploy [usage]`"))
            })
            .expect("expected handler scaffold quickfix");
        let edits = fix["edit"]["changes"][&uri].as_array().unwrap();
        let patched = apply_text_edits(handler_src, edits, state.encoding);
        assert!(patched.contains("export def deploy [usage]"), "{patched}");
        let reanalyzed = prelude::analyze(&handler_path, &patched, &Texts::new()).unwrap();
        assert!(
            reanalyzed.header.is_none(),
            "scaffolded handler still had header error: {:?}",
            reanalyzed.header
        );

        // 4. Rewrite `run x.nu` -> `./x.nu` (and quoted path -> backticked path).
        let run_path = dir.join("run_fix.nu");
        let simple_callee = dir.join("x.nu");
        std::fs::write(&simple_callee, "#!/usr/bin/env nus\n1\n").unwrap();
        let run_src = "#!/usr/bin/env nus\nrun x.nu\nrun \"./my helper.nu\"\n";
        let uri = open(&mut state, &run_path, run_src);
        let actions_simple = actions_at(&mut state, &uri, 1);
        let fix1 = actions_simple
            .iter()
            .find(|a| a["title"] == "Replace `run` with `./x.nu`")
            .expect("expected simple run quickfix");
        let patched1 = apply_text_edits(
            run_src,
            fix1["edit"]["changes"][&uri].as_array().unwrap(),
            state.encoding,
        );
        assert!(patched1.contains("\n./x.nu\n"), "{patched1}");

        let actions_quoted = actions_at(&mut state, &uri, 2);
        let fix2 = actions_quoted
            .iter()
            .find(|a| {
                a["title"] == "Replace `run` with ``./my helper.nu``"
                    || a["title"]
                        .as_str()
                        .is_some_and(|t| t.contains("./my helper.nu"))
            })
            .expect("expected quoted run quickfix");
        let patched2 = apply_text_edits(
            run_src,
            fix2["edit"]["changes"][&uri].as_array().unwrap(),
            state.encoding,
        );
        assert!(patched2.contains("\n`./my helper.nu`\n"), "{patched2}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quickfixes_do_not_corrupt_preceding_braces_ambiguous_matches_or_metachar_paths() {
        let dir =
            std::env::temp_dir().join(format!("nusage-lsp-safe-fixes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let spec = dir.join("gate.usage.kdl");
        std::fs::write(
            &spec,
            "name \"gate\"\nbin \"gate\"\ncmd \"check\" {\n    nusage-error \"Missing\" code=2 channel=\"none\"\n}\n",
        )
        .unwrap();
        let semi_callee = dir.join("a;b.nu");
        std::fs::write(&semi_callee, "#!/usr/bin/env nus\n1\n").unwrap();

        let actions_at = |state: &mut State, uri: &str, line: usize| -> Vec<Json> {
            let routed = state.editor_says(json!({
                "id": 1,
                "method": "textDocument/codeAction",
                "params": {
                    "textDocument": {"uri": uri},
                    "range": {"start": {"line": line, "character": 0}, "end": {"line": line, "character": 0}},
                    "context": {"diagnostics": []}
                }
            }));
            routed.to_editor[0]["result"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        };

        let mut state = State::with_specs(std::slice::from_ref(&spec));

        // 1. Preceding `{foo: 1}; match ...` inserts inside the actual `match` block, NOT `{foo: 1}`.
        let brace_path = dir.join("brace.nu");
        let brace_src = "#!/usr/bin/env nus\nlet s = {foo: 1}; match (gate check) {\n    { _tag: \"Ok\", value: $v } => $v\n}\n";
        let uri = open(&mut state, &brace_path, brace_src);
        let actions = actions_at(&mut state, &uri, 1);
        let fix = actions
            .iter()
            .find(|a| {
                a["title"]
                    .as_str()
                    .is_some_and(|t| t.contains("Insert missing match arms"))
            })
            .expect("expected match quickfix");
        let patched = apply_text_edits(
            brace_src,
            fix["edit"]["changes"][&uri].as_array().unwrap(),
            state.encoding,
        );
        assert!(patched.contains("let s = {foo: 1}; match"), "{patched}");
        assert!(patched.contains("\"Missing\""), "{patched}");
        let reanalyzed = prelude::analyze_with_context(
            &brace_path,
            &patched,
            &Texts::new(),
            std::slice::from_ref(&spec),
            Some(&[]),
            None,
        )
        .unwrap();
        assert!(
            reanalyzed.syntax_errors.is_empty() && reanalyzed.error_diagnostics.is_empty(),
            "patched code must parse cleanly and resolve error: syntax={:?} errors={:?}",
            reanalyzed.syntax_errors,
            reanalyzed.error_diagnostics
        );

        // 2. Two `match` expressions on one line are ambiguous -> withhold quickfix.
        let ambig_path = dir.join("ambig.nu");
        let ambig_src = "#!/usr/bin/env nus\nlet a = (match (gate check) { { _tag: \"Ok\", value: $v } => $v }); let b = (match (gate check) { { _tag: \"Ok\", value: $v } => $v })\n";
        let uri = open(&mut state, &ambig_path, ambig_src);
        let ambig_actions = actions_at(&mut state, &uri, 1);
        assert!(
            ambig_actions.iter().all(|a| !a["title"]
                .as_str()
                .is_some_and(|t| t.contains("Insert missing match arms"))),
            "ambiguous multi-match line must withhold quickfix: {ambig_actions:?}"
        );

        // 3. `run "a;b.nu"` preserves safe backtick quoting instead of emitting `./a;b.nu`.
        let semi_path = dir.join("semi.nu");
        let semi_src = "#!/usr/bin/env nus\nrun \"a;b.nu\"\n";
        let uri = open(&mut state, &semi_path, semi_src);
        let semi_actions = actions_at(&mut state, &uri, 1);
        let fix = semi_actions
            .iter()
            .find(|a| a["title"].as_str().is_some_and(|t| t.contains("./a;b.nu")))
            .expect("expected run quickfix");
        let patched = apply_text_edits(
            semi_src,
            fix["edit"]["changes"][&uri].as_array().unwrap(),
            state.encoding,
        );
        assert!(patched.contains("\n`./a;b.nu`\n"), "{patched}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hover_scopes_command_metadata_to_owning_root() {
        let dir =
            std::env::temp_dir().join(format!("nusage-lsp-hover-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.nu");
        let b = dir.join("b.nu");
        let src_a = "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE cmd \"show\" { arg (int)\"<id>\" help=\"Alpha id\" }\nexport def show [req] { $req.args.id }\n";
        let src_b = "#!/usr/bin/env nus\n#USAGE subcommand_required #true\n#USAGE cmd \"show\" { arg (string)\"<id>\" help=\"Beta id\" }\nexport def show [req] { $req.args.id }\n";
        let mut state = State::default();
        let uri_a = open(&mut state, &a, src_a);
        let uri_b = open(&mut state, &b, src_b);

        for (uri, expected_doc) in [(&uri_a, "Alpha id"), (&uri_b, "Beta id")] {
            let doc = &state.documents[uri];
            let offset = doc.text.find("$req.args.id").unwrap() + "$req.args.".len();
            let pos = doc.position(offset, state.encoding);
            let routed = state.editor_says(json!({
                "id": 1,
                "method": "textDocument/hover",
                "params": {"textDocument": {"uri": uri}, "position": pos},
            }));
            let md = routed.to_editor[0]["result"]["contents"]["value"]
                .as_str()
                .unwrap();
            assert!(
                md.contains(expected_doc),
                "expected {expected_doc} for {uri}, got: {md}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
