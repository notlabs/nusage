//! An overlay for a CLI whose commands share a switch that selects a framed output, such as `--json`, and whose spec declares no `output`: for every command with the switch, one framed output the switch selects.

use usage::kdl::{KdlDocument, KdlEntry, KdlNode};
use usage::{Spec, SpecCommand};

/// The overlay as usage KDL.
/// A command already declaring an output the switch selects is left alone; the root's output goes at the top level, a subcommand's inside its `cmd`.
pub fn switch_overlay(spec: &Spec, switch: &str, framing: &str) -> String {
    let mut doc = KdlDocument::new();
    let root_chain = [&spec.cmd];
    if wants_output(spec, &root_chain, switch) {
        doc.nodes_mut().push(output_node(switch, framing));
    }
    for (name, sub) in &spec.cmd.subcommands {
        if let Some(node) = command_node(spec, &root_chain, name, sub, switch, framing) {
            doc.nodes_mut().push(node);
        }
    }
    doc.autoformat();
    doc.to_string()
}

/// `cmd "name" { ... }` with the output and any subcommands that want one; `None` when nothing below wants one.
fn command_node(
    spec: &Spec,
    ancestors: &[&SpecCommand],
    name: &str,
    cmd: &SpecCommand,
    switch: &str,
    framing: &str,
) -> Option<KdlNode> {
    let mut chain = ancestors.to_vec();
    chain.push(cmd);
    let mut children = Vec::new();
    if wants_output(spec, &chain, switch) {
        children.push(output_node(switch, framing));
    }
    for (sub_name, sub) in &cmd.subcommands {
        children.extend(command_node(spec, &chain, sub_name, sub, switch, framing));
    }
    if children.is_empty() {
        return None;
    }
    let mut node = KdlNode::new("cmd");
    node.push(KdlEntry::new(name));
    node.ensure_children().nodes_mut().extend(children);
    Some(node)
}

fn flag_matches_switch(flag: &usage::SpecFlag, switch: &str) -> bool {
    if flag.arg.is_some() {
        return false;
    }
    let bare = switch.trim_start_matches('-');
    let single = (bare.chars().count() == 1).then(|| bare.chars().next().unwrap());
    flag.long
        .iter()
        .chain(&flag.hidden_aliases)
        .any(|long| long == bare)
        || single.is_some_and(|c| {
            flag.short
                .iter()
                .chain(&flag.hidden_short_aliases)
                .any(|&short| short == c)
        })
}

fn wants_output(spec: &Spec, chain: &[&SpecCommand], switch: &str) -> bool {
    let available = usage::available_flags(chain);
    let matching: Vec<_> = available
        .iter()
        .filter(|flag| flag_matches_switch(flag, switch))
        .collect();
    if matching.is_empty() {
        return false;
    }
    let effective_outputs = usage::effective_outputs_ref(spec, chain.iter().copied());
    let declared = effective_outputs.iter().any(|output| {
        output.select.as_deref().is_some_and(|sel| {
            sel == switch || matching.iter().any(|flag| flag_matches_switch(flag, sel))
        })
    });
    !declared
}

fn output_node(switch: &str, framing: &str) -> KdlNode {
    let mut node = KdlNode::new("output");
    node.push(KdlEntry::new(framing));
    node.push(KdlEntry::new_prop("framing", framing));
    node.push(KdlEntry::new_prop("select", switch));
    node
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_with_the_switch_gets_an_output() {
        let spec: Spec = r#"
name "tool"
bin "tool"
flag "-J --json"
cmd "ls" { flag "-J --json" }
cmd "rm" { flag "--force" }
cmd "tasks" { cmd "ls" { flag "--json" } }
cmd "done" { flag "--json"; output "json" framing="json" select="--json" }
"#
        .parse()
        .unwrap();
        let overlay = switch_overlay(&spec, "--json", "json");
        let expected = r#"output json framing=json select=--json
cmd ls {
    output json framing=json select=--json
}
cmd tasks {
    cmd ls {
        output json framing=json select=--json
    }
}
"#;
        assert_eq!(overlay, expected);
    }

    #[test]
    fn handles_short_only_switches_and_inherited_global_flags() {
        let spec: Spec = r#"
name "tool"
bin "tool"
flag "-J" global=#true
cmd "ls"
cmd "done" { output "json" framing="json" select="-J" }
"#
        .parse()
        .unwrap();
        let overlay = switch_overlay(&spec, "-J", "json");
        let expected = r#"output json framing=json select=-J
cmd ls {
    output json framing=json select=-J
}
"#;
        assert_eq!(overlay, expected);
    }
}
