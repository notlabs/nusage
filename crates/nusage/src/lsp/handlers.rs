//! Resolve member requests using the original Nu AST and the type of the selected export.
//! Keep the editor's source intact, including signatures and byte offsets.

use super::*;
use nu_protocol::Type;
use nusage_model::HandlerView;

impl State {
    fn views(&self) -> impl Iterator<Item = &HandlerView> {
        self.documents
            .values()
            .filter_map(|doc| doc.analysis.as_ref())
            .flat_map(|a| &a.handlers)
    }

    pub(super) fn has_handler(&self, path: &Path) -> bool {
        self.views().any(|v| v.handler.file == path)
    }

    /// A sidecar or re-export can change after the declaring script was opened.
    pub(super) fn refresh_handlers(&mut self, changed: &str, messages: &mut Vec<Json>) {
        let texts = self.texts("");
        for (uri, document) in &mut self.documents {
            if uri != changed
                && document
                    .analysis
                    .as_ref()
                    .is_some_and(|a| !a.handlers.is_empty() || a.header.is_some())
            {
                document.analysis = prelude::analyze(&document.path, &document.text, &texts).ok();
            }
        }
        for (uri, document) in &self.documents {
            if document
                .analysis
                .as_ref()
                .is_some_and(|a| uri == changed || !a.handlers.is_empty() || a.header.is_some())
                || self.has_handler(&document.path)
            {
                messages.push(self.publish(uri));
            }
        }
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
                analysis: None,
            };
            &saved
        };
        document.text.get(span.clone())?;
        Some(json!({"uri":uri,"range":document.range(span,self.encoding)}))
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
        if method != "textDocument/completion" {
            return None;
        }
        // A trailing dot has no member in a complete AST. Give Nu a member to
        // parse in a disposable buffer, preserving the cursor's original offset.
        let empty = document.text.get(..offset)?.ends_with('.');
        if empty {
            let mut texts = self.texts("");
            texts.get_mut(&document.path)?.insert(offset, '_');
            for root in self.documents.values().filter(|d| d.analysis.is_some()) {
                let (base, path) = crate::calls::place_in_tree(&root.path).ok()?;
                let mut views = Vec::new();
                let _ = crate::declared(
                    &base,
                    &path,
                    &texts,
                    &crate::SpecContext::default(),
                    &mut views,
                );
                if let Some(items) = complete(views.iter(), document, offset, true, self.encoding) {
                    return Some(items);
                }
            }
            return None;
        }
        complete(self.views(), document, offset, false, self.encoding)
    }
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
            routed.to_nu.is_none(),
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
}
