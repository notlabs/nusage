//! The errors that commands declare with `nusage-error`, which `nus check` looks up for each call.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use nusage_spec::errors::{effective_errors, parse_catalog_kdl};
use nusage_spec::{CommandErrors, CommandPath, ErrorSpec};

/// The declared errors by command words, such as `["jj", "git", "fetch"]`.
#[derive(Debug, Clone, Default)]
pub struct ErrorCatalog {
    errors: CommandErrors,
    /// Command paths whose declared error set has been authoritatively resolved (for example from an editor buffer shadow), even when empty.
    authoritative: BTreeSet<CommandPath>,
}

impl ErrorCatalog {
    /// Add the `nusage-error` declarations of a `.usage.kdl` file.
    /// Other files declare none here, and a file that can't be read or parsed adds nothing.
    pub fn load_spec_file(&mut self, path: &Path) {
        if path.extension().and_then(|e| e.to_str()) != Some("kdl") {
            return;
        }
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        for (command, specs) in parse_catalog_kdl(&text, path).unwrap_or_default() {
            self.errors.entry(command).or_default().extend(specs);
        }
    }

    /// Insert declared error tags for a command path directly (useful in tests).
    #[cfg(test)]
    pub(crate) fn insert_errors(&mut self, words: &[&str], tags: &[&str]) {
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
        self.authoritative.insert(path.clone());
        self.errors.insert(path, specs);
    }

    /// Resolve declared `nusage-error` tags for `(bin, args)`, returning `Some(tags)` (possibly empty) whenever the command path is present in the catalog or marked authoritative via [`Self::set_errors`], and `None` when unknown.
    pub fn lookup_errors(&self, bin: &str, args: &[String]) -> Option<Vec<String>> {
        if self.errors.is_empty() && self.authoritative.is_empty() {
            return None;
        }
        let path = self.match_error_command_path(bin, args);
        let resolved: Vec<String> =
            match effective_errors(&self.errors, &path, Path::new("<catalog>")) {
                Ok(specs) => specs.into_iter().map(|e| e.tag).collect(),
                Err(_) => Vec::new(),
            };
        if !resolved.is_empty() {
            return Some(resolved);
        }
        for depth in (1..=path.words().len()).rev() {
            let prefix = CommandPath(path.words()[..depth].to_vec());
            if self.authoritative.contains(&prefix) {
                return Some(Vec::new());
            }
        }
        None
    }

    fn has_error_path_prefix(&self, prefix: &[String]) -> bool {
        self.errors
            .keys()
            .chain(self.authoritative.iter())
            .any(|p| p.words().starts_with(prefix))
    }

    fn match_error_command_path(&self, bin: &str, args: &[String]) -> CommandPath {
        let mut path = vec![bin.to_string()];
        let mut i = 0;
        let mut matched_subwords = 0usize;
        while i < args.len() && matched_subwords < 4 {
            let tok = &args[i];
            if tok == "--" || tok == "<unknown>" || tok.starts_with('$') {
                break;
            }
            if tok.starts_with('-') && tok != "-" {
                if tok.contains('=') {
                    i += 1;
                    continue;
                }
                if let Some(next) = args.get(i + 1)
                    && next != "--"
                    && next != "<unknown>"
                    && !next.starts_with('-')
                    && !next.starts_with('$')
                {
                    let mut candidate = path.clone();
                    candidate.push(next.clone());
                    if self.has_error_path_prefix(&candidate) {
                        i += 1;
                    } else {
                        i += 2;
                    }
                } else {
                    i += 1;
                }
                continue;
            }
            let mut candidate = path.clone();
            candidate.push(tok.clone());
            if self.has_error_path_prefix(&candidate) {
                path = candidate;
                matched_subwords += 1;
                i += 1;
            } else {
                break;
            }
        }
        CommandPath(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn lookup_errors_resolves_across_leading_flags_and_spaced_script_paths() {
        let mut cat = ErrorCatalog::default();
        cat.set_errors(&["./tool/mod.nu", "deploy"], &["DeployFailed"]);
        cat.set_errors(&["nu", "./my script.nu"], &["SpacedFailed"]);

        assert_eq!(
            cat.lookup_errors("./tool/mod.nu", &s(&["-v", "deploy", "prod"])),
            Some(s(&["DeployFailed"]))
        );
        assert_eq!(
            cat.lookup_errors("./tool/mod.nu", &s(&["-c", "prod.toml", "deploy", "prod"])),
            Some(s(&["DeployFailed"]))
        );
        assert_eq!(
            cat.lookup_errors("./tool/mod.nu", &s(&["--config=prod.toml", "deploy"])),
            Some(s(&["DeployFailed"]))
        );
        // After `--`, tokens are positionals and never match subcommands.
        assert_eq!(
            cat.lookup_errors("./tool/mod.nu", &s(&["--", "deploy"])),
            None
        );
        assert_eq!(
            cat.lookup_errors("nu", &s(&["./my script.nu", "world"])),
            Some(s(&["SpacedFailed"]))
        );
    }
}
