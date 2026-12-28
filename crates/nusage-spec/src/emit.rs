//! Shared KDL emission, naming, header parsing, and output-bundle writing helpers for spec extractors.
//!
//! Used across `openapi-usage`, `graphql-usage`, `openrpc-usage`, `mcp-usage`, and `proto-usage` so every extractor formats canonical Usage KDL, protocol sidecars, overlays, and bundled JSON Schemas identically.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

/// A KDL argument or property value emitted by [`Node`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A double-quoted KDL string literal.
    Str(String),
    /// A type-annotated KDL string literal, e.g. `(int)"<LIMIT>"`.
    Typed(String, String),
    /// A KDL v2 boolean literal (`#true` or `#false`).
    Bool(bool),
    /// A KDL integer literal.
    Int(i64),
}

impl Value {
    fn write(&self, out: &mut String) {
        match self {
            Value::Str(text) => out.push_str(&kdl_str(text)),
            Value::Typed(ty, text) => {
                out.push('(');
                if ty.contains('<') {
                    out.push_str(&kdl_str(ty));
                } else {
                    out.push_str(ty);
                }
                out.push(')');
                out.push_str(&kdl_str(text));
            }
            Value::Bool(true) => out.push_str("#true"),
            Value::Bool(false) => out.push_str("#false"),
            Value::Int(n) => out.push_str(&n.to_string()),
        }
    }
}

/// A minimal KDL node builder shared by all spec extractors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Node identifier (e.g. `cmd`, `flag`, `arg`, `output`).
    pub name: String,
    /// Positional arguments on the node.
    pub args: Vec<Value>,
    /// Key-value properties on the node.
    pub props: Vec<(String, Value)>,
    /// Nested child nodes rendered inside `{ ... }`.
    pub children: Vec<Node>,
    pending_ty: Option<String>,
}

impl Node {
    /// Create a new KDL node with the given identifier.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            args: Vec::new(),
            props: Vec::new(),
            children: Vec::new(),
            pending_ty: None,
        }
    }

    /// Annotate the node's first argument with a KDL type annotation such as `(int)`.
    ///
    /// Works identically whether called before or after [`Self::arg`].
    pub fn ty(mut self, ty: impl Into<String>) -> Self {
        let ty = ty.into();
        if let Some(first) = self.args.first_mut() {
            if let Value::Str(text) = first {
                *first = Value::Typed(ty, std::mem::take(text));
            } else if let Value::Typed(existing, _) = first {
                *existing = ty;
            }
        } else {
            self.pending_ty = Some(ty);
        }
        self
    }

    /// Append a string positional argument.
    pub fn arg(mut self, value: impl Into<String>) -> Self {
        let text = value.into();
        if self.args.is_empty()
            && let Some(ty) = self.pending_ty.take()
        {
            self.args.push(Value::Typed(ty, text));
        } else {
            self.args.push(Value::Str(text));
        }
        self
    }

    /// Append multiple string positional arguments.
    pub fn args<T: Into<String>>(mut self, values: impl IntoIterator<Item = T>) -> Self {
        for value in values {
            self = self.arg(value);
        }
        self
    }

    /// Append an optionally type-annotated string positional argument.
    pub fn typed_arg(mut self, ty: Option<&str>, value: impl Into<String>) -> Self {
        let text = value.into();
        match ty {
            Some(ty) => self.args.push(Value::Typed(ty.to_string(), text)),
            None => return self.arg(text),
        }
        self
    }

    /// Append a boolean positional argument (`#true` / `#false`).
    pub fn arg_bool(mut self, value: bool) -> Self {
        self.args.push(Value::Bool(value));
        self
    }

    /// Append an integer positional argument.
    pub fn arg_int(mut self, value: i64) -> Self {
        self.args.push(Value::Int(value));
        self
    }

    /// Append a string property `key="value"`.
    pub fn prop(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.props.push((key.into(), Value::Str(value.into())));
        self
    }

    /// Append a boolean property `key=#true` or `key=#false`.
    pub fn prop_bool(mut self, key: impl Into<String>, value: bool) -> Self {
        self.props.push((key.into(), Value::Bool(value)));
        self
    }

    /// Shorthand for `prop_bool(key, true)`.
    pub fn flag(self, key: impl Into<String>) -> Self {
        self.prop_bool(key, true)
    }

    /// Append an integer property `key=123`.
    pub fn prop_int(mut self, key: impl Into<String>, value: i64) -> Self {
        self.props.push((key.into(), Value::Int(value)));
        self
    }

    /// Append a child node by value (builder style).
    pub fn child(mut self, child: Node) -> Self {
        self.children.push(child);
        self
    }

    /// Append a child node in place.
    pub fn push(&mut self, child: Node) {
        self.children.push(child);
    }

    /// Render this node and its descendants into `out` at the given indentation depth.
    pub fn write(&self, indent: usize, out: &mut String) {
        for _ in 0..indent {
            out.push_str("    ");
        }
        out.push_str(&self.name);
        if let Some(ty) = &self.pending_ty {
            out.push(' ');
            out.push('(');
            out.push_str(ty);
            out.push(')');
        }
        for arg in &self.args {
            out.push(' ');
            arg.write(out);
        }
        for (key, value) in &self.props {
            out.push(' ');
            out.push_str(key);
            out.push('=');
            value.write(out);
        }
        if !self.children.is_empty() {
            out.push_str(" {\n");
            for child in &self.children {
                child.write(indent + 1, out);
            }
            for _ in 0..indent {
                out.push_str("    ");
            }
            out.push('}');
        }
        out.push('\n');
    }
}

/// Render a slice of top-level KDL nodes into a complete KDL document string.
pub fn render_nodes(nodes: &[Node]) -> String {
    let mut out = String::new();
    for node in nodes {
        node.write(0, &mut out);
    }
    out
}

/// Wire bindings for the login schemes supplied by the extractor.
pub fn auth_nodes(schemes: &[String]) -> impl Iterator<Item = Node> {
    schemes.iter().map(|scheme| match scheme.split_once(':') {
        Some((kind, name)) => Node::new("auth").arg(kind).prop("name", name),
        None => Node::new("auth").arg(scheme),
    })
}

/// Default output for a command returning a single JSON value.
pub fn json_output() -> Node {
    Node::new("output")
        .arg("json")
        .prop("framing", "json")
        .flag("default")
}

/// Give a generated schema a dialect, preserving any explicit declaration.
pub fn set_dialect(schema: &mut serde_json::Map<String, serde_json::Value>) {
    schema
        .entry("$schema")
        .or_insert_with(|| "https://json-schema.org/draft/2020-12/schema".into());
}

/// What the authentication of a client needs from the environment, where the generated module reads it: `<BIN>_TOKEN`, or `<BIN>_USER` and `<BIN>_PASSWORD`.
/// Each scheme is written as `--auth` takes it: `bearer`, `basic`, `header:<Name>` or `query:<Name>`.
/// `api` is what the help calls the service.
pub fn auth_requirements(
    bin: &str,
    api: &str,
    schemes: impl IntoIterator<Item = impl AsRef<str>>,
) -> Vec<Node> {
    let (mut token, mut basic) = (false, false);
    for scheme in schemes {
        let scheme = scheme.as_ref();
        let kind = scheme.split_once(':').map_or(scheme, |(kind, _)| kind);
        match kind.to_ascii_lowercase().as_str() {
            "bearer" | "header" | "query" => token = true,
            "basic" => basic = true,
            _ => {}
        }
    }
    let prefix = bin.to_ascii_uppercase().replace('-', "_");
    let require = |capability: String, variable: &str, secret: bool, help: &str| {
        let node = Node::new("nusage-require")
            .arg(capability)
            .prop("env", format!("{prefix}_{variable}"));
        let node = if secret { node.flag("secret") } else { node };
        node.prop("help", format!("{bin} {api} {help}"))
    };
    let mut nodes = Vec::new();
    if token {
        let help = "authentication token";
        nodes.push(require(format!("credential:{bin}"), "TOKEN", true, help));
    }
    if basic {
        // Each has a capability of its own, as a second requirement of the same one replaces the first.
        let user = if token {
            format!("credential:{bin}:basic")
        } else {
            format!("credential:{bin}")
        };
        let password = format!("credential:{bin}:password");
        let help = "basic authentication username";
        nodes.push(require(user, "USER", false, help));
        let help = "basic authentication password";
        nodes.push(require(password, "PASSWORD", true, help));
    }
    nodes
}

/// Format a string as a double-quoted KDL v2 string literal.
pub fn kdl_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Convert an arbitrary API identifier or title into canonical CLI kebab-case.
pub fn kebab_case(s: &str) -> String {
    let mut out = String::new();
    let mut prev_lower = false;
    for ch in s.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
            prev_lower = false;
        } else if ch.is_ascii_uppercase() {
            if prev_lower && !out.ends_with('-') {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
            prev_lower = false;
        } else {
            out.push(ch);
            prev_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        }
    }
    out.trim_matches('-').to_string()
}

/// Collapse non-empty lines into a single space-separated line for CLI `help=` strings.
pub fn one_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Collapse the first paragraph (before any blank line) into a single space-separated line.
pub fn first_paragraph_line(s: &str) -> String {
    s.trim()
        .split("\n\n")
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Start each command with the flag Nushell reserves for its own help.
pub fn reserved_flags() -> BTreeSet<String> {
    BTreeSet::from(["help".into()])
}

/// Pick a unique name from `base`, appending `-2`, `-3`, ... when already present in `used`.
pub fn unique_name(base: String, used: &mut BTreeSet<String>) -> String {
    if used.insert(base.clone()) {
        return base;
    }
    let mut idx = 2usize;
    loop {
        let candidate = format!("{base}-{idx}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        idx += 1;
    }
}

/// Parse a single `Key: Value` HTTP or gRPC metadata header string.
pub fn parse_header(raw: &str) -> Result<(String, String), String> {
    let (key, value) = raw
        .split_once(':')
        .ok_or_else(|| format!("invalid --header `{raw}` (expected `Key: Value`)"))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(format!(
            "invalid --header `{raw}` (header name cannot be empty)"
        ));
    }
    Ok((key.to_string(), value.trim().to_string()))
}

/// Parse a slice of `Key: Value` header strings into a deterministic map.
pub fn parse_headers(raw: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut headers = BTreeMap::new();
    for entry in raw {
        let (key, value) = parse_header(entry)?;
        headers.insert(key, value);
    }
    Ok(headers)
}

/// Write raw bytes to `path`, creating parent directories as needed.
pub fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
    }
    replace_file(path, bytes)
}

/// Write raw bytes to `path` in one step: whoever reads it, or stops this program, finds the old contents or the new ones, never a part.
///
/// The bytes go to a temporary file in the same folder, which then takes the name.
/// A file that exists keeps its permissions, and a link still points to its target, which gets the new contents.
/// Something other than a regular file, such as `/dev/stdout`, is written to directly.
pub fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    replace(path, bytes).map_err(|err| format!("{}: {err}", path.display()))
}

fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // A name for a file that is already open, where `/dev/stdout` leads: whoever redirected it may write on.
    let descriptor = path.starts_with("/proc") || path.starts_with("/dev/fd");
    let permissions = match std::fs::metadata(path) {
        Ok(found) if descriptor || !found.is_file() => return std::fs::write(path, bytes),
        Ok(found) => {
            // A rename only asks for the folder, so a file that is protected from writing is found here.
            std::fs::OpenOptions::new().write(true).open(path)?;
            Some(found.permissions())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    if let Ok(target) = std::fs::read_link(path) {
        return replace(&folder.join(target), bytes);
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix(".nusage-").suffix(".partial");
    // From the start no more open than the file it replaces, or as any new file.
    #[cfg(unix)]
    builder.permissions(
        permissions
            .clone()
            .unwrap_or_else(|| std::os::unix::fs::PermissionsExt::from_mode(0o666)),
    );
    let mut partial = builder.tempfile_in(folder)?;
    partial.write_all(bytes)?;
    if let Some(permissions) = permissions {
        partial.as_file().set_permissions(permissions)?;
    }
    // Unlike `persist`, this also replaces a file that someone is reading on Windows.
    let partial = partial.into_temp_path().keep()?;
    std::fs::rename(&partial, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&partial);
    })
}

/// Write UTF-8 text to `path`, creating parent directories as needed.
pub fn write_text(path: &Path, text: &str) -> Result<(), String> {
    write_file(path, text.as_bytes())
}

/// Write pretty-printed JSON Schema files under `out_dir` with trailing newlines.
pub fn write_schemas(
    out_dir: &Path,
    schemas: &BTreeMap<String, serde_json::Value>,
) -> Result<(), String> {
    for (rel_path, schema) in schemas {
        let text = serde_json::to_string_pretty(schema).map_err(|err| err.to_string())?;
        write_text(&out_dir.join(rel_path), &format!("{text}\n"))?;
    }
    Ok(())
}

/// Files produced by a spec extractor ready to be written into an `--out` directory.
#[derive(Debug, Clone)]
pub struct OutputBundle<'a> {
    /// Resolved spec name used as filename stem (`<name>.usage.kdl`, `<name>.<sidecar>.kdl`).
    pub name: &'a str,
    /// Canonical `.usage.kdl` document.
    pub spec: &'a str,
    /// Sidecar kind without dots (e.g. `"http"`, `"graphql"`, `"rpc"`, `"mcp"`, `"grpc"`).
    pub sidecar_ext: &'a str,
    /// Companion protocol mapping KDL document.
    pub sidecar: &'a str,
    /// Optional overlay with the requirements (`<name>.overlay.kdl`).
    pub overlay: Option<&'a str>,
    /// Optional typed-error overlay (`<name>.errors.overlay.kdl`).
    pub errors_overlay: Option<&'a str>,
    /// Bundled Draft 2020-12 JSON Schemas keyed by relative path (`schemas/...`).
    pub schemas: &'a BTreeMap<String, serde_json::Value>,
    /// Additional binary or text files relative to `--out` (e.g. `descriptors.binpb`).
    pub extra_files: Vec<(&'a str, &'a [u8])>,
}

impl OutputBundle<'_> {
    /// Write the entire extracted bundle into `out_dir`.
    pub fn write_to(&self, out_dir: &Path) -> Result<(), String> {
        let stem = self.name;
        write_text(&out_dir.join(format!("{stem}.usage.kdl")), self.spec)?;
        write_text(
            &out_dir.join(format!("{stem}.{}.kdl", self.sidecar_ext)),
            self.sidecar,
        )?;
        // Written even when nothing is required, so that a command line can always name it and no old one stays.
        write_text(
            &out_dir.join(format!("{stem}.overlay.kdl")),
            self.overlay.unwrap_or_default(),
        )?;
        if let Some(errors) = self.errors_overlay {
            write_text(&out_dir.join(format!("{stem}.errors.overlay.kdl")), errors)?;
        }
        for (rel, bytes) in &self.extra_files {
            write_file(&out_dir.join(rel), bytes)?;
        }
        write_schemas(out_dir, self.schemas)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Read;

    #[test]
    fn a_reader_of_the_old_file_never_sees_a_part_of_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mod.nu");
        replace_file(&file, b"old").unwrap();
        let mut reader = std::fs::File::open(&file).unwrap();

        replace_file(&file, b"new and longer").unwrap();

        let mut seen = String::new();
        reader.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "old");
        assert_eq!(std::fs::read(&file).unwrap(), b"new and longer");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_file_that_cannot_be_written_stays_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mod.nu");
        std::fs::write(&file, "old").unwrap();
        let writable = std::fs::metadata(&file).unwrap().permissions();
        let mut protected = writable.clone();
        protected.set_readonly(true);
        std::fs::set_permissions(&file, protected).unwrap();

        // Root may write to it all the same.
        let refused = std::fs::OpenOptions::new().write(true).open(&file).is_err();
        assert_eq!(replace_file(&file, b"new").is_err(), refused);
        assert_eq!(std::fs::read(&file).unwrap() == b"old", refused);

        let missing = dir.path().join("missing/mod.nu");
        assert!(replace_file(&missing, b"new").is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        std::fs::set_permissions(&file, writable).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_file_keeps_its_permissions_and_a_link_its_target() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let mode = |file: &Path| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
        let plain = dir.path().join("plain");
        std::fs::write(&plain, "").unwrap();
        let file = dir.path().join("mod.nu");
        replace_file(&file, b"old").unwrap();
        assert_eq!(mode(&file), mode(&plain), "a new file has the usual mode");

        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o750)).unwrap();
        let link = dir.path().join("link.nu");
        symlink("mod.nu", &link).unwrap();
        replace_file(&link, b"new").unwrap();

        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("mod.nu"));
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(mode(&file), 0o750);

        let ahead = dir.path().join("ahead.nu");
        symlink("later.nu", &ahead).unwrap();
        replace_file(&ahead, b"first").unwrap();
        assert_eq!(std::fs::read_link(&ahead).unwrap(), Path::new("later.nu"));
        assert_eq!(
            std::fs::read(dir.path().join("later.nu")).unwrap(),
            b"first"
        );

        replace_file(Path::new("/dev/null"), b"new").unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_open_file_is_written_to_directly_whatever_link_names_it() {
        use std::os::{fd::AsRawFd, unix::fs::symlink};

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let link = dir.path().join("link");
        let mut open = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap();
        let descriptor = open.as_raw_fd();
        symlink(format!("/dev/fd/{descriptor}"), &link).unwrap();
        for path in [
            format!("/proc/self/fd/{descriptor}").into(),
            format!("/dev/fd/{descriptor}").into(),
            link,
        ] {
            replace_file(&path, b"module\n").unwrap();
            open.write_all(b"trailer\n").unwrap();
            assert_eq!(
                std::fs::read(&log).unwrap(),
                b"module\ntrailer\n",
                "{path:?}"
            );
        }
    }

    #[test]
    fn renders_typed_nodes_in_either_builder_order() {
        let before = Node::new("flag")
            .ty("int")
            .arg("--limit <limit>")
            .prop("help", "Max items")
            .prop_bool("required", true);
        let after = Node::new("flag")
            .arg("--limit <limit>")
            .ty("int")
            .prop("help", "Max items")
            .flag("required");
        let explicit = Node::new("flag")
            .typed_arg(Some("int"), "--limit <limit>")
            .prop("help", "Max items")
            .flag("required");

        let rendered = render_nodes(&[before]);
        assert_eq!(
            rendered,
            "flag (int)\"--limit <limit>\" help=\"Max items\" required=#true\n"
        );
        assert_eq!(render_nodes(&[after]), rendered);
        assert_eq!(render_nodes(&[explicit]), rendered);
    }

    #[test]
    fn renders_nested_children_ints_bools_and_escapes() {
        let mut cmd = Node::new("cmd")
            .arg("list-items")
            .prop("help", "Line 1\n\"quoted\"\\t");
        cmd.push(
            Node::new("nusage-error")
                .arg("NotFound")
                .prop_int("status", 404),
        );
        cmd.push(Node::new("omit_jsonrpc").arg_bool(true));
        let text = render_nodes(&[cmd]);
        assert_eq!(
            text,
            concat!(
                "cmd \"list-items\" help=\"Line 1\\n\\\"quoted\\\"\\\\t\" {\n",
                "    nusage-error \"NotFound\" status=404\n",
                "    omit_jsonrpc #true\n",
                "}\n",
            )
        );
    }

    #[test]
    fn authentication_requires_each_variable_that_a_client_reads() {
        let token = r#"nusage-require "credential:my-api" env="MY_API_TOKEN" secret=#true help="my-api API authentication token""#;
        let user = |capability: &str| {
            format!(
                r#"nusage-require "{capability}" env="MY_API_USER" help="my-api API basic authentication username""#
            )
        };
        let password = r#"nusage-require "credential:my-api:password" env="MY_API_PASSWORD" secret=#true help="my-api API basic authentication password""#;
        let lines = |schemes: &[&str]| {
            let text = render_nodes(&auth_requirements("my-api", "API", schemes));
            text.lines().map(str::to_string).collect::<Vec<_>>()
        };
        for scheme in ["bearer", "Bearer", "header:X-Key", "query:key"] {
            assert_eq!(lines(&[scheme]), [token], "{scheme}");
        }
        let alone = user("credential:my-api");
        assert_eq!(lines(&["basic"]), [alone.as_str(), password]);
        let beside = user("credential:my-api:basic");
        assert_eq!(
            lines(&["basic", "bearer", "header:X-Key"]),
            [token, beside.as_str(), password]
        );
        assert!(lines(&[]).is_empty());
    }

    #[test]
    fn converts_kebab_case_and_unique_names() {
        assert_eq!(kebab_case("listPets"), "list-pets");
        assert_eq!(kebab_case("repos/get-content"), "repos-get-content");
        assert_eq!(kebab_case("Swagger Petstore"), "swagger-petstore");
        assert_eq!(kebab_case("per_page"), "per-page");
        assert_eq!(kebab_case("X-GitHub-Api-Version"), "x-git-hub-api-version");
        assert_eq!(kebab_case("v2Beta"), "v2-beta");
        assert_eq!(kebab_case("__leading__"), "leading");

        let mut used = BTreeSet::new();
        assert_eq!(unique_name("item".into(), &mut used), "item");
        assert_eq!(unique_name("item".into(), &mut used), "item-2");
        assert_eq!(unique_name("item".into(), &mut used), "item-3");
    }

    #[test]
    fn collapses_one_line_and_first_paragraph() {
        assert_eq!(one_line("  hello\n\n  world  \n"), "hello world");
        assert_eq!(
            first_paragraph_line("  List all\n  pets.\n\nThe long story."),
            "List all pets."
        );
    }

    #[test]
    fn parses_headers_strictly() {
        let parsed = parse_headers(&[
            "Authorization: Bearer tok:123".into(),
            " X-Tenant : acme ".into(),
        ])
        .unwrap();
        assert_eq!(parsed["Authorization"], "Bearer tok:123");
        assert_eq!(parsed["X-Tenant"], "acme");
        assert!(parse_header("no-colon").is_err());
        assert!(parse_header(": value").is_err());
    }

    #[test]
    fn writes_complete_output_bundle() {
        let dir = std::env::temp_dir().join(format!("nusage-emit-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut schemas = BTreeMap::new();
        schemas.insert(
            "schemas/demo.schema.json".into(),
            json!({ "type": "object" }),
        );
        let bundle = OutputBundle {
            name: "demo",
            spec: "name \"demo\"\n",
            sidecar_ext: "grpc",
            sidecar: "descriptor \"descriptors.binpb\"\n",
            overlay: Some("cmd \"ping\"\n"),
            errors_overlay: Some("cmd \"ping\" {\n    nusage-error \"Fail\" status=500\n}\n"),
            schemas: &schemas,
            extra_files: vec![("descriptors.binpb", b"\x0a\x00")],
        };
        bundle.write_to(&dir).unwrap();

        assert_eq!(
            std::fs::read_to_string(dir.join("demo.usage.kdl")).unwrap(),
            "name \"demo\"\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("demo.grpc.kdl")).unwrap(),
            "descriptor \"descriptors.binpb\"\n"
        );
        assert!(dir.join("demo.overlay.kdl").is_file());
        assert!(dir.join("demo.errors.overlay.kdl").is_file());
        assert_eq!(
            std::fs::read(dir.join("descriptors.binpb")).unwrap(),
            b"\x0a\x00"
        );
        assert!(dir.join("schemas/demo.schema.json").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
