//! Canonical declaration resolution across Usage's `SpecCommand` chain, model `CommandTree`, and KDL `Header` map.
//!
//! Shared by runtime binding (`interpret`), static diagnostics (`explain::diagnostics`), and wrapper validation so visible commands, hidden binary subcommands, inherited/hidden globals, and reused short flags always resolve to their exact declaring command and KDL type annotation.

use std::collections::BTreeMap;

use nusage_model::{Command, CommandTree, NuType, Param, ParamKind, identifier};
use nusage_spec::{CommandPath, Header, HeaderNode};
use usage::{SpecArg, SpecCommand, SpecFlag};

/// Resolved declaration metadata for a typed parameter, hidden flag, ancestor field, or hidden subcommand field.
pub(crate) struct ResolvedField<'a> {
    pub param: Option<&'a Param>,
    pub ty: NuType,
    pub is_task_type: bool,
    pub is_scalar_valued: bool,
    pub args_override_self: bool,
}

/// Command paths from `selected` up to the root, innermost first.
pub(crate) fn path_chain(selected: &CommandPath) -> Vec<CommandPath> {
    let words = selected.words();
    (0..=words.len())
        .rev()
        .map(|len| CommandPath(words[..len].to_vec()))
        .collect()
}

/// Canonical command path for `cmds[idx]` in a `ParseOutput::cmds` chain (`[root, sub1, ...]`).
pub(crate) fn command_path_at(cmds: &[SpecCommand], idx: usize) -> CommandPath {
    CommandPath(
        cmds.iter()
            .skip(1)
            .take(idx)
            .map(|cmd| cmd.name.clone())
            .collect(),
    )
}

/// Whether a raw KDL type annotation names (or includes in `oneof<...>`) a Mise task type (`scope:task`).
pub(crate) fn is_task_type_annotation(raw: &str) -> bool {
    if nusage_spec::is_task_type_name(raw) {
        return true;
    }
    let Some(inner) = raw.strip_prefix("oneof<").and_then(|s| s.strip_suffix('>')) else {
        return false;
    };
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in inner.char_indices() {
        match ch {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                if nusage_spec::is_task_type_name(inner[start..i].trim()) {
                    return true;
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    nusage_spec::is_task_type_name(inner[start..].trim())
}

/// Match a `flag` header node against `flag` by canonical `SpecFlag` identity (`name` or shared `--long` alias).
///
/// Never matches two distinct flags solely because they share a `-s` short alias (e.g. `-p --port` vs `-p --path`).
fn header_flag_matches(node: &HeaderNode, flag: &SpecFlag) -> bool {
    if node.name != "flag" {
        return false;
    }
    let Some(first) = node.first.as_deref() else {
        return false;
    };
    let Ok(decl) = first.parse::<SpecFlag>() else {
        return false;
    };
    if decl.name == flag.name {
        return true;
    }
    !decl.long.is_empty()
        && decl
            .long
            .iter()
            .any(|long| flag.long.iter().any(|candidate| candidate == long))
}

fn header_arg_matches(node: &HeaderNode, arg: &SpecArg) -> bool {
    node.name == "arg"
        && node.first.as_deref().is_some_and(|first| {
            first
                .trim()
                .trim_end_matches("...")
                .trim_matches(|c| matches!(c, '<' | '>' | '[' | ']'))
                .trim_start_matches("-- ")
                .trim()
                == arg.name
        })
}

/// Find the KDL `flag` [`HeaderNode`] in `header` matching `flag`, scoped to top-level vs clause declarations.
pub(crate) fn flag_header_node<'a>(
    header: &'a Header,
    flag: &SpecFlag,
    is_clause: bool,
) -> Option<&'a HeaderNode> {
    if is_clause {
        header
            .nodes
            .iter()
            .chain(&header.extra_nodes)
            .filter(|node| node.name == "clause")
            .flat_map(|node| &node.members)
            .find(|node| header_flag_matches(node, flag))
    } else {
        header
            .nodes
            .iter()
            .chain(&header.extra_nodes)
            .find(|node| header_flag_matches(node, flag))
    }
}

/// Find the KDL `arg` [`HeaderNode`] in `header` matching `arg`, scoped to top-level vs clause declarations.
pub(crate) fn arg_header_node<'a>(
    header: &'a Header,
    arg: &SpecArg,
    is_clause: bool,
) -> Option<&'a HeaderNode> {
    if is_clause {
        header
            .nodes
            .iter()
            .chain(&header.extra_nodes)
            .filter(|node| node.name == "clause")
            .flat_map(|node| &node.members)
            .find(|node| header_arg_matches(node, arg))
    } else {
        header
            .nodes
            .iter()
            .chain(&header.extra_nodes)
            .find(|node| header_arg_matches(node, arg))
    }
}

/// Resolve the declaring command index in `cmds` (`ParseOutput::cmds`) for `flag`.
fn declaring_flag_index(
    cmds: &[SpecCommand],
    flag: &SpecFlag,
    is_clause: bool,
    explicit_owner: Option<&CommandPath>,
) -> Option<usize> {
    if is_clause {
        let last = cmds.len().checked_sub(1)?;
        return cmds[last]
            .clause
            .as_ref()
            .is_some_and(|clause| clause.flags.iter().any(|f| f.name == flag.name))
            .then_some(last);
    }
    if let Some(owner) = explicit_owner {
        return (0..cmds.len()).find(|&idx| {
            command_path_at(cmds, idx) == *owner
                && cmds[idx].flags.iter().any(|f| f.name == flag.name)
        });
    }
    if flag.global {
        (0..cmds.len())
            .rev()
            .find(|&idx| {
                cmds[idx]
                    .flags
                    .iter()
                    .any(|f| f.name == flag.name && f.global)
            })
            .or_else(|| {
                (0..cmds.len())
                    .rev()
                    .find(|&idx| cmds[idx].flags.iter().any(|f| f.name == flag.name))
            })
    } else {
        (0..cmds.len())
            .rev()
            .find(|&idx| {
                cmds[idx]
                    .flags
                    .iter()
                    .any(|f| f.name == flag.name && !f.global)
            })
            .or_else(|| {
                (0..cmds.len())
                    .rev()
                    .find(|&idx| cmds[idx].flags.iter().any(|f| f.name == flag.name))
            })
    }
}

/// Resolve the declaring command index in `cmds` (`ParseOutput::cmds`) for `arg`.
fn declaring_arg_index(
    cmds: &[SpecCommand],
    arg: &SpecArg,
    is_clause: bool,
    explicit_owner: Option<&CommandPath>,
) -> Option<usize> {
    if is_clause {
        let last = cmds.len().checked_sub(1)?;
        return cmds[last]
            .clause
            .as_ref()
            .is_some_and(|clause| clause.args.iter().any(|a| a.name == arg.name))
            .then_some(last);
    }
    if let Some(owner) = explicit_owner {
        return (0..cmds.len()).find(|&idx| {
            command_path_at(cmds, idx) == *owner
                && cmds[idx].args.iter().any(|a| a.name == arg.name)
        });
    }
    (0..cmds.len())
        .rev()
        .find(|&idx| cmds[idx].args.iter().any(|a| a.name == arg.name))
}

/// Resolve a flag's canonical declaration and KDL type against Usage's routed `cmds` chain.
///
/// Works identically for visible commands, hidden binary subcommands, nested hidden subcommands, hidden/global flags, and reused short flags.
pub(crate) fn resolve_flag<'a>(
    cmds: &[SpecCommand],
    flag: &SpecFlag,
    is_clause: bool,
    explicit_owner: Option<&CommandPath>,
    tree: Option<&'a CommandTree>,
    headers: Option<&BTreeMap<CommandPath, Header>>,
) -> Option<ResolvedField<'a>> {
    if flag.arg.is_none() || flag.count {
        return None;
    }
    let owner_idx = declaring_flag_index(cmds, flag, is_clause, explicit_owner)?;
    let owner_path = command_path_at(cmds, owner_idx);
    let override_cmd = if explicit_owner.is_some() {
        &cmds[owner_idx]
    } else {
        cmds.last()?
    };
    let args_override_self = override_cmd.args_override_self;

    if let Some(param) = tree
        .and_then(|t| t.commands.iter().find(|c| c.path == owner_path))
        .and_then(|c| {
            c.flags
                .iter()
                .find(|p| p.clause == is_clause && p.usage_name == flag.name)
        })
    {
        if matches!(param.kind, ParamKind::Count | ParamKind::Switch) {
            return None;
        }
        return Some(ResolvedField {
            param: Some(param),
            ty: param.ty.clone(),
            is_task_type: !param.task_types.is_empty(),
            is_scalar_valued: !param.clause && param.kind == ParamKind::Valued,
            args_override_self,
        });
    }

    let raw_ty = headers
        .and_then(|h| h.get(&owner_path))
        .and_then(|header| flag_header_node(header, flag, is_clause))
        .and_then(HeaderNode::value_type)?
        .trim();
    if raw_ty.is_empty() {
        return None;
    }
    Some(ResolvedField {
        param: None,
        ty: NuType(raw_ty.to_string()),
        is_task_type: is_task_type_annotation(raw_ty),
        is_scalar_valued: !is_clause && !flag.var && !flag.arg.as_ref().is_some_and(|a| a.var),
        args_override_self,
    })
}

/// Resolve a positional argument's canonical declaration and KDL type against Usage's routed `cmds` chain.
pub(crate) fn resolve_arg<'a>(
    cmds: &[SpecCommand],
    arg: &SpecArg,
    is_clause: bool,
    explicit_owner: Option<&CommandPath>,
    tree: Option<&'a CommandTree>,
    headers: Option<&BTreeMap<CommandPath, Header>>,
) -> Option<ResolvedField<'a>> {
    let owner_idx = declaring_arg_index(cmds, arg, is_clause, explicit_owner)?;
    let owner_path = command_path_at(cmds, owner_idx);

    if let Some(param) = tree
        .and_then(|t| t.commands.iter().find(|c| c.path == owner_path))
        .and_then(|c| {
            c.positionals
                .iter()
                .find(|p| p.clause == is_clause && p.usage_name == arg.name)
        })
    {
        return Some(ResolvedField {
            param: Some(param),
            ty: param.ty.clone(),
            is_task_type: !param.task_types.is_empty(),
            is_scalar_valued: false,
            args_override_self: false,
        });
    }

    let raw_ty = headers
        .and_then(|h| h.get(&owner_path))
        .and_then(|header| arg_header_node(header, arg, is_clause))
        .and_then(HeaderNode::value_type)?
        .trim();
    if raw_ty.is_empty() {
        return None;
    }
    Some(ResolvedField {
        param: None,
        ty: NuType(raw_ty.to_string()),
        is_task_type: is_task_type_annotation(raw_ty),
        is_scalar_valued: false,
        args_override_self: false,
    })
}

/// Find a flag declaration in `cmds` by normalized `$usage` key when no token role is attached.
pub(crate) fn find_flag_in_chain<'a>(
    cmds: &'a [SpecCommand],
    is_clause: bool,
    explicit_owner: Option<&CommandPath>,
    key: &str,
) -> Option<&'a SpecFlag> {
    if is_clause {
        return cmds
            .last()?
            .clause
            .as_ref()?
            .flags
            .iter()
            .find(|f| identifier(&f.name).key == key);
    }
    if let Some(owner) = explicit_owner {
        return (0..cmds.len())
            .find(|&idx| command_path_at(cmds, idx) == *owner)
            .and_then(|idx| {
                cmds[idx]
                    .flags
                    .iter()
                    .find(|f| identifier(&f.name).key == key)
            });
    }
    let last = cmds.len().checked_sub(1)?;
    if let Some(local) = cmds[last]
        .flags
        .iter()
        .find(|f| identifier(&f.name).key == key)
    {
        return Some(local);
    }
    cmds[..last].iter().rev().find_map(|cmd| {
        cmd.flags
            .iter()
            .find(|f| f.global && identifier(&f.name).key == key)
    })
}

/// Find an arg declaration in `cmds` by normalized `$usage` key when no token role is attached.
pub(crate) fn find_arg_in_chain<'a>(
    cmds: &'a [SpecCommand],
    is_clause: bool,
    explicit_owner: Option<&CommandPath>,
    key: &str,
) -> Option<&'a SpecArg> {
    if is_clause {
        return cmds
            .last()?
            .clause
            .as_ref()?
            .args
            .iter()
            .find(|a| identifier(&a.name).key == key);
    }
    if let Some(owner) = explicit_owner {
        return (0..cmds.len())
            .find(|&idx| command_path_at(cmds, idx) == *owner)
            .and_then(|idx| {
                cmds[idx]
                    .args
                    .iter()
                    .find(|a| identifier(&a.name).key == key)
            });
    }
    cmds.last()?
        .args
        .iter()
        .find(|a| identifier(&a.name).key == key)
}

/// Model-only declaration fallback used when no `ParseOutput` exists (e.g. draft pre-checks before parsing).
pub(crate) fn resolve_from_model<'a>(
    selected: &'a Command,
    is_clause: bool,
    section: &str,
    key: &str,
    explicit_owner: Option<&CommandPath>,
    tree: Option<&'a CommandTree>,
    headers: Option<&BTreeMap<CommandPath, Header>>,
) -> Option<ResolvedField<'a>> {
    let owner_path = explicit_owner
        .cloned()
        .unwrap_or_else(|| selected.path.clone());
    let owner_cmd = if owner_path == selected.path {
        Some(selected)
    } else {
        tree.and_then(|t| t.commands.iter().find(|c| c.path == owner_path))
    };

    if let Some(cmd) = owner_cmd {
        let params = match section {
            "args" => &cmd.positionals,
            "flags" => &cmd.flags,
            _ => return None,
        };
        if let Some(p) = params
            .iter()
            .find(|p| p.clause == is_clause && p.key == key)
        {
            if matches!(p.kind, ParamKind::Count | ParamKind::Switch) {
                return None;
            }
            return Some(ResolvedField {
                param: Some(p),
                ty: p.ty.clone(),
                is_task_type: !p.task_types.is_empty(),
                is_scalar_valued: !p.clause && p.kind == ParamKind::Valued,
                args_override_self: cmd.usage.args_override_self,
            });
        }
    }

    if !is_clause && section == "flags" {
        let flag = owner_cmd
            .and_then(|cmd| {
                cmd.usage
                    .hidden_flags
                    .iter()
                    .find(|f| identifier(&f.name).key == key)
            })
            .or_else(|| {
                selected
                    .usage
                    .ancestors
                    .iter()
                    .find(|a| a.path == owner_path)
                    .and_then(|a| a.flags.iter().find(|f| identifier(&f.name).key == key))
            })?;
        if flag.arg.is_none() || flag.count {
            return None;
        }
        let search_paths = if flag.global {
            path_chain(&owner_path)
        } else {
            vec![owner_path.clone()]
        };
        let raw_ty = search_paths
            .iter()
            .find_map(|p| {
                headers
                    .and_then(|h| h.get(p))
                    .and_then(|header| flag_header_node(header, flag, false))
                    .and_then(HeaderNode::value_type)
            })?
            .trim();
        if raw_ty.is_empty() {
            return None;
        }
        return Some(ResolvedField {
            param: None,
            ty: NuType(raw_ty.to_string()),
            is_task_type: is_task_type_annotation(raw_ty),
            is_scalar_valued: !flag.var && !flag.arg.as_ref().is_some_and(|a| a.var),
            args_override_self: owner_cmd.is_some_and(|c| c.usage.args_override_self),
        });
    }

    if !is_clause && section == "args" {
        let arg = selected
            .usage
            .ancestors
            .iter()
            .find(|a| a.path == owner_path)
            .and_then(|a| a.args.iter().find(|a| identifier(&a.name).key == key))?;
        let raw_ty = headers
            .and_then(|h| h.get(&owner_path))
            .and_then(|header| arg_header_node(header, arg, false))
            .and_then(HeaderNode::value_type)?
            .trim();
        if raw_ty.is_empty() {
            return None;
        }
        return Some(ResolvedField {
            param: None,
            ty: NuType(raw_ty.to_string()),
            is_task_type: is_task_type_annotation(raw_ty),
            is_scalar_valued: false,
            args_override_self: false,
        });
    }

    None
}
