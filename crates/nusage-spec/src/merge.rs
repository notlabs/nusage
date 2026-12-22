//! Three-way merge for Usage KDL. Unlike an overlay, neither edit takes precedence.
//! Work on the syntax tree only.
//! A merge can involve fragments, and reading a spec as an executable command tree could expand includes or run mounts.

use indexmap::IndexMap;
use usage::kdl::{KdlDocument, KdlEntry, KdlNode, KdlNodeFormat};

/// Merge two edits of the same KDL document, preserving the spelling of untouched nodes.
/// Reject conflicts and ambiguous identities without producing partial KDL.
pub fn merge_kdl(base: &str, left: &str, right: &str) -> Result<String, String> {
    let parse = |side: &str, text: &str| {
        text.parse::<KdlDocument>()
            .map_err(|e| format!("{side}: invalid KDL: {e}"))
    };
    let ancestor = parse("base", base)?;
    let first = parse("left", left)?;
    let second = parse("right", right)?;
    if let Some(text) = pick(base, left, right) {
        return Ok(text.to_owned());
    }
    let merged = document(&ancestor, &first, &second)?;
    let text = merged.to_string();
    // In particular, a last node with no terminator cannot simply be followed
    // by another node. Never accept a rendering that joins two declarations.
    if parse("result", &text)? != merged {
        return Err("merged KDL does not round-trip".into());
    }
    Ok(text)
}

// T can itself be optional. Removal on one side and an edit on the other
// is a conflict, whereas removal against an unchanged node is a deletion.
fn pick<T: PartialEq>(base: T, left: T, right: T) -> Option<T> {
    if left == right || right == base {
        Some(left)
    } else if left == base {
        Some(right)
    } else {
        None
    }
}

// Use Usage's own interpretation of a flag declaration. A short spelling or
// placeholder can change without turning --limit into a different flag.
// In singleton directives like version, the value isn't part of the identity.
fn key(node: &KdlNode) -> Result<String, String> {
    let kind = node.name().value();
    match kind {
        "include" => {
            if let Some(file) = node
                .get("file")
                .or_else(|| node.get(0))
                .and_then(|v| v.as_string())
            {
                return Ok(format!("include {file}"));
            }
            return Ok(kind.to_owned());
        }
        "mount" => {
            if let Some(run) = node.get("run").and_then(|v| v.as_string()) {
                return Ok(format!("mount {run}"));
            }
            return Ok(kind.to_owned());
        }
        _ => {}
    }
    let Some(value) = node.get(0).and_then(|v| v.as_string()) else {
        return Ok(kind.to_owned());
    };
    match kind {
        "flag" => {
            let flag = value
                .parse::<usage::SpecFlag>()
                .map_err(|e| e.to_string())?;
            Ok(format!("flag {}", flag.name))
        }
        "arg" => {
            let arg = value.parse::<usage::SpecArg>().map_err(|e| e.to_string())?;
            Ok(format!("arg {}", arg.name))
        }
        "complete" => Ok(format!("complete {}", value.to_lowercase())),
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
        | crate::errors::NODE
        | crate::require::NODE => Ok(format!("{kind} {value}")),
        _ => Ok(kind.to_owned()),
    }
}

type Nodes<'a> = IndexMap<String, &'a KdlNode>;

fn index(doc: &KdlDocument) -> Result<Nodes<'_>, String> {
    let mut nodes = Nodes::new();
    for node in doc.nodes() {
        let id = key(node)?;
        if nodes.contains_key(&id) {
            return Err(format!("ambiguous duplicate {id}"));
        }
        nodes.insert(id, node);
    }
    Ok(nodes)
}

fn document(
    base: &KdlDocument,
    left: &KdlDocument,
    right: &KdlDocument,
) -> Result<KdlDocument, String> {
    let mut result = KdlDocument::new();
    if let Some(format) = pick(base.format(), left.format(), right.format())
        .ok_or("both sides changed document comments or spacing")?
    {
        result.set_format(format.clone());
    }
    let (b, l, r) = (index(base)?, index(left)?, index(right)?);
    let args = |nodes: &Nodes| {
        nodes
            .keys()
            .filter(|k| k.starts_with("arg "))
            .cloned()
            .collect::<Vec<_>>()
    };
    if pick(args(&b), args(&l), args(&r)).is_none() {
        return Err("both sides changed positional argument order or membership".into());
    }

    // Shared names anchor both sequences. Keep additions where each author
    // placed them and refuse incompatible orders instead of sorting by key.
    let mut order = Vec::new();
    let mut remaining = r.keys();
    for id in l.keys() {
        if r.contains_key(id) {
            for earlier in remaining.by_ref().take_while(|k| *k != id) {
                if l.contains_key(earlier) {
                    return Err(format!("conflicting order of {earlier} and {id}"));
                }
                order.push(earlier);
            }
        }
        order.push(id);
    }
    order.extend(remaining);

    for id in order {
        let (old, a, b) = (b.get(id).copied(), l.get(id).copied(), r.get(id).copied());
        if let Some(selected) = pick(old, a, b) {
            result.nodes_mut().extend(selected.cloned());
        } else if let (Some(old), Some(a), Some(b)) = (old, a, b) {
            result
                .nodes_mut()
                .push(node(old, a, b).map_err(|e| format!("{id}: {e}"))?);
        } else {
            return Err(format!("{id}: conflicting addition or deletion"));
        }
    }
    Ok(result)
}

fn merge_header(base: &KdlNode, left: &KdlNode, right: &KdlNode) -> Result<KdlNode, String> {
    let strip = |node: &KdlNode| {
        let mut header = node.clone();
        header.clear_children();
        if let Some(fmt) = header.format_mut() {
            fmt.before_children.clear();
        }
        header
    };
    let (b_hdr, l_hdr, r_hdr) = (strip(base), strip(left), strip(right));
    if let Some(selected) = pick(b_hdr, l_hdr, r_hdr) {
        return Ok(selected);
    }

    let name = pick(base.name(), left.name(), right.name())
        .ok_or("conflicting node names")?
        .clone();
    let ty = pick(base.ty(), left.ty(), right.ty())
        .ok_or("conflicting node type annotations")?
        .cloned();

    fn pos(node: &KdlNode) -> Vec<&KdlEntry> {
        node.entries()
            .iter()
            .filter(|e| e.name().is_none())
            .collect()
    }
    let (b_pos, l_pos, r_pos) = (pos(base), pos(left), pos(right));
    let merged_pos: Vec<KdlEntry> = if let Some(selected) = pick(&b_pos, &l_pos, &r_pos) {
        selected.iter().map(|e| (*e).clone()).collect()
    } else if b_pos.len() == l_pos.len() && l_pos.len() == r_pos.len() {
        let mut out = Vec::with_capacity(b_pos.len());
        for ((be, le), re) in b_pos.iter().zip(&l_pos).zip(&r_pos) {
            if let Some(selected) = pick(*be, *le, *re) {
                out.push(selected.clone());
                continue;
            }
            let merged_ty = pick(be.ty(), le.ty(), re.ty())
                .ok_or("conflicting argument type annotations")?
                .cloned();
            let merged_val = pick(be.value(), le.value(), re.value())
                .ok_or("conflicting positional arguments")?;
            let mut entry = if merged_val == le.value() {
                (*le).clone()
            } else {
                (*re).clone()
            };
            match merged_ty {
                Some(ty) => entry.set_ty(ty),
                None => {
                    let fmt = entry.format().cloned();
                    entry = KdlEntry::new(merged_val.clone());
                    if let Some(fmt) = fmt {
                        entry.set_format(fmt);
                    }
                }
            }
            out.push(entry);
        }
        out
    } else {
        return Err("conflicting positional arguments".into());
    };

    fn props_of(node: &KdlNode) -> Result<IndexMap<&str, &KdlEntry>, String> {
        let mut map = IndexMap::new();
        for entry in node.entries() {
            if let Some(prop) = entry.name() {
                let k = prop.value();
                if map.insert(k, entry).is_some() {
                    return Err(format!("ambiguous duplicate property `{k}`"));
                }
            }
        }
        Ok(map)
    }
    let (b_props, l_props, r_props) = (props_of(base)?, props_of(left)?, props_of(right)?);
    let mut prop_order = Vec::new();
    let mut remaining = r_props.keys();
    for k in l_props.keys() {
        if r_props.contains_key(k) {
            for earlier in remaining.by_ref().take_while(|other| *other != k) {
                if l_props.contains_key(earlier) {
                    return Err(format!(
                        "conflicting property order of `{earlier}` and `{k}`"
                    ));
                }
                prop_order.push(*earlier);
            }
        }
        prop_order.push(*k);
    }
    prop_order.extend(remaining.copied());

    let mut merged_props = Vec::new();
    for k in prop_order {
        let selected = pick(
            b_props.get(k).copied(),
            l_props.get(k).copied(),
            r_props.get(k).copied(),
        )
        .ok_or_else(|| format!("conflicting property `{k}`"))?;
        if let Some(entry) = selected {
            merged_props.push(entry.clone());
        }
    }

    let mut merged = KdlNode::new(name);
    if let Some(ty) = ty {
        merged.set_ty(ty);
    }
    let fmt_of = |node: &KdlNode| node.format().cloned().unwrap_or_default();
    let (bf, lf, rf) = (fmt_of(base), fmt_of(left), fmt_of(right));
    let merged_fmt = KdlNodeFormat {
        leading: pick(bf.leading, lf.leading, rf.leading)
            .ok_or("conflicting leading comments or indentation")?,
        before_ty_name: pick(bf.before_ty_name, lf.before_ty_name, rf.before_ty_name)
            .ok_or("conflicting formatting")?,
        after_ty_name: pick(bf.after_ty_name, lf.after_ty_name, rf.after_ty_name)
            .ok_or("conflicting formatting")?,
        after_ty: pick(bf.after_ty, lf.after_ty, rf.after_ty).ok_or("conflicting formatting")?,
        before_children: String::new(),
        before_terminator: pick(
            bf.before_terminator,
            lf.before_terminator,
            rf.before_terminator,
        )
        .ok_or("conflicting formatting")?,
        terminator: pick(bf.terminator, lf.terminator, rf.terminator)
            .ok_or("conflicting node terminators")?,
        trailing: pick(bf.trailing, lf.trailing, rf.trailing)
            .ok_or("conflicting trailing comments")?,
    };
    merged.set_format(merged_fmt);

    for mut entry in merged_pos.into_iter().chain(merged_props) {
        if let Some(fmt) = entry.format_mut()
            && fmt.leading.is_empty()
        {
            fmt.leading = " ".into();
        }
        merged.push(entry);
    }
    Ok(merged)
}

fn node(base: &KdlNode, left: &KdlNode, right: &KdlNode) -> Result<KdlNode, String> {
    // Whitespace before the opening brace belongs to the block. Adding a
    // completer to a leaf can coincide with an upstream help text change.
    let mut merged = merge_header(base, left, right)?;
    let before = |node: &KdlNode| node.format().map(|f| f.before_children.clone());
    if let Some(fmt) = merged.format_mut() {
        fmt.before_children = pick(before(base), before(left), before(right))
            .ok_or("conflicting comments before children")?
            .unwrap_or_default();
    }
    let (old, a, b) = (base.children(), left.children(), right.children());
    *merged.children_mut() = if let Some(selected) = pick(old, a, b) {
        selected.cloned()
    } else if let (Some(a), Some(b)) = (a, b) {
        Some(document(old.unwrap_or(&KdlDocument::new()), a, b)?)
    } else {
        return Err("one side removed a block edited by the other".into());
    };
    Ok(merged)
}

#[cfg(test)]
mod tests {
    use super::merge_kdl;

    #[test]
    fn identity_and_one_sided_edits_are_byte_exact() {
        let base = "complete foo run=\"a\"\ncomplete bar run=\"b\"\n";
        let edited = "// first\r\ncomplete foo run=\"a\"\r\ncomplete bar run=\"c\"";
        assert_eq!(merge_kdl(base, base, base).unwrap(), base);
        assert_eq!(merge_kdl(base, base, edited).unwrap(), edited);
        assert_eq!(merge_kdl(base, edited, base).unwrap(), edited);
        assert_eq!(merge_kdl(base, edited, edited).unwrap(), edited);
        assert_eq!(merge_kdl(base, base, "").unwrap(), "");
    }

    #[test]
    fn independent_completers_keep_both_edits_and_comments() {
        let base = "// tools\ncomplete foo run=\"a\"\n// second\ncomplete bar run=\"b\"\n";
        let left = base.replace("\"a\"", "\"one\"");
        let right = base.replace("\"b\"", "\"two\"");
        assert_eq!(
            merge_kdl(base, &left, &right).unwrap(),
            left.replace("\"b\"", "\"two\"")
        );
    }

    #[test]
    fn generated_flags_and_local_outputs_share_the_command() {
        let base = r#"name demo
cmd list help="List items" {
    flag "--limit <n>" help="Max items"
}
"#;
        let upstream = base
            .replace("List items", "List records")
            .replace("}\n", "    flag \"--sort <col>\" help=\"Sort column\"\n}\n");
        let annotate = |spec: &str| {
            spec.replace(
                "}\n",
                "    output (int)json framing=json { nusage-args \"--json\" }\n}\n",
            )
        };
        let merged = merge_kdl(base, &upstream, &annotate(base)).unwrap();
        assert_eq!(merged, annotate(&upstream));
        crate::assemble_text("demo", &merged).unwrap();
    }

    #[test]
    fn flag_spelling_and_local_children_merge_at_the_same_flag() {
        let base = "cmd list { flag \"--limit <n>\" help=\"old\"; }\n";
        let left = base.replace("--limit", "-l --limit").replace("old", "new");
        let edit = |s: &str| s.replace(";", " { complete run=\"echo 2\" };");
        assert_eq!(merge_kdl(base, &left, &edit(base)).unwrap(), edit(&left));
    }

    #[test]
    fn raw_strings_are_data_and_a_deletion_is_preserved() {
        let base = "cmd show {\n    flag --old\n    arg <name>\n}\n";
        let left = base.replace("    flag --old\n", "");
        let right = base.replace(
            "    arg <name>",
            r##"    arg <name>
    complete name run=#"""
echo '}'
# not a node {
"""#"##,
        );
        assert_eq!(
            merge_kdl(base, &left, &right).unwrap(),
            right.replace("    flag --old\n", "")
        );
    }

    #[test]
    fn conflict_in_a_nested_command_names_the_declaration() {
        let base = "cmd list { complete foo run=\"old\" }";
        let err =
            merge_kdl(base, &base.replace("old", "a"), &base.replace("old", "b")).unwrap_err();
        assert!(err.contains("cmd list: complete foo"), "{err}");
    }

    #[test]
    fn ambiguous_merges_and_malformed_inputs_are_rejected() {
        let duplicates = "complete foo run=\"a\"\ncomplete foo run=\"b\"\n";
        assert_eq!(
            merge_kdl(duplicates, duplicates, duplicates).unwrap(),
            duplicates
        );
        assert!(
            merge_kdl(
                duplicates,
                &duplicates.replace("\"a\"", "\"x\""),
                &duplicates.replace("\"b\"", "\"y\"")
            )
            .is_err()
        );
        assert!(merge_kdl("version v1", "version v2", "version v3").is_err());
        assert!(merge_kdl("cmd a\n", "", "cmd a hide=#true\n").is_err());
        assert!(merge_kdl("", "flag --x\n", "flag \"-x --x\"\n").is_err());
        assert!(merge_kdl("", "arg <x>\n", "arg <y>\n").is_err());
        assert!(
            merge_kdl(
                "cmd a\ncmd b\n",
                "cmd b\ncmd a\n",
                "cmd a hide=#true\ncmd b\n"
            )
            .is_err()
        );
        assert!(merge_kdl("", "cmd a", "cmd b").is_err());
        assert!(merge_kdl("", "", "cmd a {").is_err());
    }

    #[test]
    fn merges_multiple_errors_requires_groups_includes_and_mounts() {
        let base = r#"name "demo"
include file="a.kdl"
include file="b.kdl"
mount run="tool tasks"
mount run="tool plugins"
group "fmt" "--json" "--yaml"
group "mode" "--fast" "--safe"
nusage-require "network"
nusage-require "credential:github" env="GH_TOKEN"
nusage-error "NotFound" code=2
nusage-error "Denied" code=3
"#;
        let left = base.replace("code=2", "code=2 channel=\"stderr\"").replace(
            "include file=\"b.kdl\"\n",
            "include file=\"b.kdl\"\ninclude file=\"c.kdl\"\n",
        );
        let right = base
            .replace("env=\"GH_TOKEN\"", "env=\"GITHUB_TOKEN\"")
            .replace(
                "group \"mode\" \"--fast\" \"--safe\"",
                "group \"mode\" \"--fast\" \"--safe\" required=#true",
            );
        let merged = merge_kdl(base, &left, &right).unwrap();
        assert!(merged.contains("code=2 channel=\"stderr\""), "{merged}");
        assert!(merged.contains("include file=\"c.kdl\""), "{merged}");
        assert!(merged.contains("env=\"GITHUB_TOKEN\""), "{merged}");
        assert!(
            merged.contains("group \"mode\" \"--fast\" \"--safe\" required=#true"),
            "{merged}"
        );
    }

    #[test]
    fn merges_independent_header_edits_on_same_node() {
        let base = "cmd \"list\" help=\"Old\" {\n    flag \"--limit <n>\" help=\"Max\" default=\"10\"\n}\n";
        let left = "cmd \"list\" help=\"New\" {\n    flag \"-l --limit <n>\" help=\"Max items\" default=\"10\"\n}\n";
        let right = "cmd \"list\" help=\"Old\" effect=\"read\" {\n    flag (int)\"--limit <n>\" help=\"Max\" default=\"20\"\n}\n";
        let merged = merge_kdl(base, left, right).unwrap();
        assert!(
            merged.contains("cmd \"list\" help=\"New\" effect=\"read\""),
            "{merged}"
        );
        assert!(
            merged.contains("flag (int)\"-l --limit <n>\" help=\"Max items\" default=\"20\""),
            "{merged}"
        );

        // Conflicting edits to the same property are still rejected.
        let conflict = merge_kdl(
            base,
            &base.replace("default=\"10\"", "default=\"20\""),
            &base.replace("default=\"10\"", "default=\"30\""),
        );
        assert!(conflict.is_err());
    }
}
