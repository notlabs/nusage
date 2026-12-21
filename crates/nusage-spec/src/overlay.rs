//! An overlay: a usage KDL document merged onto a spec's document before usage reads it, so a spec one does not own, such as what a binary prints for `tool usage`, can be given what it lacks: `output` declarations, a `select`, type annotations on arguments, a `nusage-decode` pipeline on an output.
//!
//! usage itself has no merge: a redeclared `cmd` replaces the earlier one, and a `select` naming a flag the overlay does not repeat is rejected.
//! Merging at the node level, before usage parses, keeps the overlay in usage's grammar and lets usage validate the whole.

use usage::kdl::{KdlDocument, KdlDocumentFormat, KdlNode, KdlNodeFormat};

/// Merge `overlay` into `base`.
/// A node merges into the base node with the same Usage identity: the overlay's arguments, annotations included, replace (or enrich) the base's, its properties go over the base's, and its children merge recursively; a node with no counterpart is added, and an `include` always is.
/// So an overlay that states only a type on an output keeps the output's framing and selector, and an overlay targeting `--limit` merges cleanly into `-l --limit <n>`.
pub(crate) fn merge(base: &mut KdlDocument, overlay: &KdlDocument) {
    merge_nodes(base.nodes_mut(), overlay.nodes());
}

fn same_node(candidate: &KdlNode, incoming: &KdlNode) -> bool {
    let name = incoming.name().value();
    if candidate.name().value() != name {
        return false;
    }
    match name {
        "include" => false,
        "flag" => match (first_arg(candidate), first_arg(incoming)) {
            (Some(a), Some(b)) => {
                match (a.parse::<usage::SpecFlag>(), b.parse::<usage::SpecFlag>()) {
                    (Ok(fa), Ok(fb)) => {
                        fa.name == fb.name
                            || fa.long.iter().any(|l| fb.long.contains(l))
                            || fa.short.iter().any(|s| fb.short.contains(s))
                    }
                    _ => a == b,
                }
            }
            (a, b) => a == b,
        },
        "arg" => match (first_arg(candidate), first_arg(incoming)) {
            (Some(a), Some(b)) => {
                match (a.parse::<usage::SpecArg>(), b.parse::<usage::SpecArg>()) {
                    (Ok(aa), Ok(ab)) => aa.name == ab.name,
                    _ => a == b,
                }
            }
            (a, b) => a == b,
        },
        "complete" => match (first_arg(candidate), first_arg(incoming)) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
            (a, b) => a == b,
        },
        "mount" => {
            candidate.get("run").and_then(|v| v.as_string())
                == incoming.get("run").and_then(|v| v.as_string())
        }
        "cmd"
        | "output"
        | "choice"
        | "example"
        | "alias"
        | "clause"
        | "group"
        | "flagset"
        | "use"
        | "env"
        | "view"
        | crate::errors::NODE
        | crate::require::NODE => first_arg(candidate) == first_arg(incoming),
        // Reserve singleton replacement for known Usage and nusage singleton directives so
        // repeatable rules (`requires_if`, `default_if`, `conflicts_with`, `required_if*`, etc.)
        // append cleanly instead of overwriting earlier rules on the same declaration.
        "conflicts"
        | "requires"
        | "overrides"
        | "required_if"
        | "required_unless"
        | "required_unless_all"
        | "name"
        | "bin"
        | "version"
        | "about"
        | "long_about"
        | "usage"
        | "min_usage_version"
        | "author"
        | "license"
        | "before_help"
        | "before_long_help"
        | "after_help"
        | "after_long_help"
        | "default_subcommand"
        | "default_subcommand_on_empty"
        | "default_subcommand_flags"
        | "subcommand_required"
        | "hide"
        | "disable_help_flag"
        | "disable_help_subcommand"
        | "disable_version_flag"
        | "external_subcommand"
        | "args_conflicts_with_subcommands"
        | "subcommand_precedence_over_arg"
        | "unknown_flags"
        | "unknown_env"
        | "source_code_link_template"
        | "help"
        | "long_help"
        | "choices"
        | "schema"
        | "select"
        | "framing"
        | "media_type"
        | "default"
        | "validate"
        | "validate_error"
        | "negate"
        | "count"
        | "global"
        | "required"
        | "var"
        | "var_min"
        | "var_max"
        | "double_dash"
        | "delimiter"
        | "bool_value"
        | "value_optional"
        | "default_missing"
        | "exclusive"
        | "deprecated"
        | "sigil"
        | "effect"
        | crate::effect::NODE
        | crate::input::NODE
        | crate::args::NODE
        | crate::header::DECODE
        | crate::input::ENCODE
        | crate::input::VIA => true,
        _ => false,
    }
}

fn flag_overlay_is_subset(base: &KdlNode, overlay: &KdlNode) -> bool {
    let (Some(a), Some(b)) = (first_arg(base), first_arg(overlay)) else {
        return false;
    };
    let (Ok(fa), Ok(fb)) = (a.parse::<usage::SpecFlag>(), b.parse::<usage::SpecFlag>()) else {
        return false;
    };
    let longs_subset = fb.long.iter().all(|l| fa.long.contains(l));
    let shorts_subset = fb.short.iter().all(|s| fa.short.contains(s));
    let arg_compatible = match (&fa.arg, &fb.arg) {
        (_, None) => true,
        (Some(aa), Some(ab)) => {
            aa.name == ab.name && aa.required == ab.required && aa.var == ab.var
        }
        (None, Some(_)) => false,
    };
    longs_subset && shorts_subset && arg_compatible && a != b
}

fn merge_nodes(base: &mut Vec<KdlNode>, overlay: &[KdlNode]) {
    for node in overlay {
        let name = node.name().value();
        let target = if name == "include" {
            None
        } else {
            base.iter_mut().find(|candidate| same_node(candidate, node))
        };
        let Some(target) = target else {
            base.push(node.clone());
            continue;
        };
        // Arguments as a whole from the overlay, when it gives any: that is where a type
        // annotation sits. Properties one by one over the base's.
        let (mut args, props): (Vec<_>, Vec<_>) = node
            .entries()
            .iter()
            .cloned()
            .partition(|entry| entry.name().is_none());
        if !args.is_empty() {
            let base_args: Vec<_> = target
                .entries()
                .iter()
                .filter(|entry| entry.name().is_none())
                .cloned()
                .collect();
            // When an overlay writes a shorthand spelling of a base flag (e.g. `flag (int)"--limit"`
            // or `flag (int)"--limit <n>"` over `flag "-l --limit <n>"`), keep the base's full
            // flag spelling while adopting the overlay's KDL type annotation.
            if matches!(
                name,
                "conflicts"
                    | "requires"
                    | "overrides"
                    | "required_if"
                    | "required_unless"
                    | "required_unless_all"
            ) {
                let mut merged = base_args;
                for entry in args {
                    if !merged.iter().any(|e| e.value() == entry.value()) {
                        merged.push(entry);
                    }
                }
                args = merged;
            } else if name == "flag"
                && args.len() == 1
                && base_args.len() == 1
                && flag_overlay_is_subset(target, node)
            {
                let mut merged_entry = base_args[0].clone();
                if let Some(ty) = args[0].ty() {
                    merged_entry.set_ty(ty.clone());
                }
                args[0] = merged_entry;
            } else if let (Some(overlay_first), Some(base_first)) =
                (args.first_mut(), base_args.first())
                && overlay_first.ty().is_none()
                && let Some(base_ty) = base_first.ty()
            {
                overlay_first.set_ty(base_ty.clone());
            }
            let mut entries = args;
            entries.extend(
                target
                    .entries()
                    .iter()
                    .filter(|entry| entry.name().is_some())
                    .cloned(),
            );
            *target.entries_mut() = entries;
        }
        for entry in props {
            let key = entry
                .name()
                .map(|k| k.value().to_string())
                .unwrap_or_default();
            match target.entry_mut(key.as_str()) {
                Some(existing) => *existing = entry,
                None => target.push(entry),
            }
        }
        if let Some(children) = node.children() {
            let opened = target.children().is_none();
            merge_nodes(target.ensure_children().nodes_mut(), children.nodes());
            if opened {
                open_block(target);
            }
        }
    }
}

/// Lay out a block the overlay opened on a node that had none, as it would be written: a space before `{`, each child on its own line indented by four, `}` on its own.
/// The node's text is what a module carries as an attribute, and the children brought the whitespace of the overlay file with them.
fn open_block(node: &mut KdlNode) {
    if let Some(format) = node.format_mut() {
        format.before_children = " ".into();
    }
    let children = node.ensure_children();
    for child in children.nodes_mut() {
        child.set_format(KdlNodeFormat {
            leading: "    ".into(),
            terminator: "\n".into(),
            ..Default::default()
        });
    }
    children.set_format(KdlDocumentFormat {
        leading: "\n".into(),
        trailing: String::new(),
    });
}

fn first_arg(node: &KdlNode) -> Option<String> {
    node.entries()
        .iter()
        .find(|entry| entry.name().is_none())
        .and_then(|entry| entry.value().as_string().map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_the_overlay_opens_reads_as_written() {
        let mut base: KdlDocument = "cmd \"ls\" {\n    output \"text\" default=#true\n}\n"
            .parse()
            .unwrap();
        let overlay: KdlDocument = r#"
cmd "ls" {
    output ("table<name: string>")"text" default=#true {
        nusage-decode "lines | parse \"{name}\""
    }
}
"#
        .parse()
        .unwrap();
        merge(&mut base, &overlay);
        let output = base.nodes()[0].children().unwrap().nodes()[0].to_string();
        assert_eq!(
            output.trim(),
            "output (\"table<name: string>\")\"text\" default=#true {\n    nusage-decode \"lines | parse \\\"{name}\\\"\"\n}"
        );
    }

    #[test]
    fn commands_merge_and_other_nodes_replace_by_name_and_first_argument() {
        let mut base: KdlDocument = r#"
name "tool"
about "Old"
cmd "ls" help="List" {
    flag "-J --json"
    arg "[name]" help="Only this"
}
"#
        .parse()
        .unwrap();
        let overlay: KdlDocument = r#"
about "New"
cmd "ls" help="List things" {
    arg ("string")"[name]" help="Only this, by name"
    output "json" framing="json" select="--json"
}
cmd "rm" {
    arg "<name>"
}
"#
        .parse()
        .unwrap();
        merge(&mut base, &overlay);
        let spec: usage::Spec = base.to_string().parse().unwrap();
        assert_eq!(spec.about.as_deref(), Some("New"));
        let ls = &spec.cmd.subcommands["ls"];
        assert_eq!(ls.help.as_deref(), Some("List things"));
        assert_eq!(ls.flags.len(), 1, "the base flag survives");
        assert_eq!(ls.args.len(), 1, "the argument is replaced, not duplicated");
        assert_eq!(ls.args[0].help.as_deref(), Some("Only this, by name"));
        assert_eq!(ls.outputs.len(), 1);
        assert!(spec.cmd.subcommands.contains_key("rm"));
    }

    #[test]
    fn an_overlay_that_states_only_a_type_keeps_the_rest_of_the_node() {
        let mut base: KdlDocument = r#"
cmd "ls" {
    flag "-J --json"
    output "json" framing="json" select="--json" help="Rows"
}
"#
        .parse()
        .unwrap();
        let overlay: KdlDocument = r#"
cmd "ls" {
    output ("table<name: string>")"json"
}
"#
        .parse()
        .unwrap();
        merge(&mut base, &overlay);
        let text = base.to_string();
        assert!(
            text.contains(
                r#"output ("table<name: string>")"json" framing="json" select="--json" help="Rows""#
            ),
            "{text}"
        );
    }

    #[test]
    fn merges_flags_and_singleton_extensions_by_usage_identity() {
        let mut base: KdlDocument = r#"
name "tool"
about "Old"
nusage-effect "read" authority="workspace"
nusage-input "text" framing="text"
cmd "ls" {
    flag "-l --limit <n>" help="Max items"
    arg "<target>" help="Target"
}
"#
        .parse()
        .unwrap();
        let overlay: KdlDocument = r#"
about "New"
nusage-effect "write" authority="network"
nusage-input ("record<id: int>")"json" framing="json"
cmd "ls" {
    flag (int)"--limit <n>"
    arg (path)"[target]"
}
"#
        .parse()
        .unwrap();
        merge(&mut base, &overlay);
        let text = base.to_string();
        assert_eq!(
            base.nodes()
                .iter()
                .filter(|n| n.name().value() == "about")
                .count(),
            1
        );
        assert_eq!(
            base.nodes()
                .iter()
                .filter(|n| n.name().value() == crate::effect::NODE)
                .count(),
            1
        );
        assert_eq!(
            base.nodes()
                .iter()
                .filter(|n| n.name().value() == crate::input::NODE)
                .count(),
            1
        );
        let ls_nodes = base
            .nodes()
            .iter()
            .find(|n| n.name().value() == "cmd")
            .unwrap()
            .children()
            .unwrap()
            .nodes();
        assert_eq!(
            ls_nodes
                .iter()
                .filter(|n| n.name().value() == "flag")
                .count(),
            1,
            "flag should merge instead of duplicating: {text}"
        );
        assert_eq!(
            ls_nodes
                .iter()
                .filter(|n| n.name().value() == "arg")
                .count(),
            1,
            "arg should merge instead of duplicating: {text}"
        );
        // Preserves `-l` short flag and adds `(int)` annotation.
        let flag_text = ls_nodes[0].to_string();
        assert!(flag_text.contains("(int)"), "{flag_text}");
        assert!(flag_text.contains("-l --limit <n>"), "{flag_text}");
        assert!(flag_text.contains("help=\"Max items\""), "{flag_text}");
    }

    #[test]
    fn preserves_repeatable_conditional_rules_on_same_flag() {
        let mut base: KdlDocument = r#"
name "tool"
flag "--json"
flag "--yaml"
flag "--indent <n>"
flag "--width <n>"
flag "--raw"
flag "--quiet"
flag "--style <style>" {
    default_if "--json" "pretty"
    requires_if "pretty" "--indent"
    conflicts "--raw"
}
"#
        .parse()
        .unwrap();
        let overlay: KdlDocument = r#"
flag "--style <style>" {
    default_if "--yaml" "block"
    requires_if "compact" "--width"
    conflicts "--quiet"
}
"#
        .parse()
        .unwrap();
        merge(&mut base, &overlay);
        let spec: usage::Spec = base.to_string().parse().unwrap();
        let style = spec
            .cmd
            .flags
            .iter()
            .find(|f| f.name == "style")
            .expect("style flag");
        assert_eq!(style.default_if.len(), 2, "{:?}", style.default_if);
        assert_eq!(style.requires_if.len(), 2, "{:?}", style.requires_if);
        assert_eq!(style.conflicts.len(), 2, "{:?}", style.conflicts);
    }
}
