//! Select a reader from the active task's Usage declaration.
//! Mise handles freshness, dependency expansion and stderr.
use crate::task::{self, TaskUsage};
use nusage_model::Decoder;
use serde_json::{Value, json};
use std::path::Path;

pub(crate) fn module(nus: &Path) -> String {
    format!(
        "const __nus_reader = {}\n{}",
        json!(nus.to_string_lossy()),
        include_str!("mise-run.nu")
    )
}

/// Negotiate output for a single task.
/// Pass through runner modes with different output or discovery rules and leave syntax diagnostics to Mise.
fn select(words: Vec<String>) -> Result<Option<Value>, String> {
    if words.iter().any(|w| w == ":::") {
        return Ok(None);
    }
    let mut context = Vec::new();
    let mut quiet = false;
    let mut skip_deps = false;
    let mut iter = words.iter().enumerate();
    let index = loop {
        let Some((index, word)) = iter.next() else {
            return Ok(None);
        };
        match word.as_str() {
            "-q" | "--quiet" => quiet = true,
            "-C" | "--cd" | "-E" | "--env" | "-P" | "--profile" => {
                let Some((_, value)) = iter.next() else {
                    return Ok(None);
                };
                context.extend([word.as_str(), value.as_str()]);
            }
            w if w.starts_with("--cd=") || w.starts_with("--env=") => context.push(w),
            "--no-deps" | "--skip-deps" => skip_deps = true,
            "-f" | "--force" | "--skip-tools" | "--raw" => (),
            w if w.starts_with('-') => return Ok(None),
            _ => break index,
        }
    };
    let Ok(task) = task::query(Path::new(&words[index]), Path::new("."), &context) else {
        return Ok(None);
    };
    let Ok(call) = TaskUsage::new(&task, &words[index + 1..]) else {
        return Ok(None);
    };
    let Ok(parsed) = call.parser(&Default::default()).parse(&call.argv) else {
        return Ok(None);
    };
    let effective_outputs = usage::effective_outputs(&call.spec, &parsed.cmds);
    let output = match nusage_model::invocation_output(&call.spec, &parsed)? {
        Some(output) => output,
        None if !skip_deps && effective_outputs.is_empty() => {
            let Some(dep_out) = resolve_depends_facade(&task, &context)? else {
                return Ok(None);
            };
            dep_out
        }
        None => return Ok(None),
    };
    let Decoder::From { format, objects } = output.decoder else {
        return Ok(None);
    };
    let mut argv = words;
    // A selector belongs after the selected subcommand and before any literal tail.
    let at = argv
        .iter()
        .enumerate()
        .skip(index + 1)
        .find(|(_, s)| *s == "--")
        .map_or(argv.len(), |(i, _)| i);
    if let Some(first) = output.args.first() {
        let flag = first.split('=').next().unwrap();
        let Some(selector) = parsed.available_flags.get(flag) else {
            return Ok(None);
        };
        argv.splice(at..at, output.args.iter().cloned());
        // A selector may conflict with, override or be swallowed by other
        // arguments. Ask Usage about the proposed call before changing it.
        let mut proposed = vec![call.argv[0].clone()];
        proposed.extend_from_slice(&argv[index + 1..]);
        let Ok(next) = call.parser(&Default::default()).parse(&proposed) else {
            return Ok(None);
        };
        let key = nusage_model::identifier(&selector.name).key;
        let comparable = |out| {
            let mut fields = call.bound(out, &Default::default()).ok()?;
            if let Some(Value::Object(flags)) = fields.get_mut("flags") {
                flags.remove(&key);
            }
            Some(fields)
        };
        let Some(original) = comparable(&parsed) else {
            return Ok(None);
        };
        // Usage lists even absent flags as overridden. Losing an actual
        // occurrence matters, including a supplied false equal to omission.
        if parsed
            .flags
            .keys()
            .any(|flag| !next.flags.contains_key(flag))
            || comparable(&next) != Some(original)
            || !nusage_model::invocation_output(&call.spec, &next)?
                .is_some_and(|resolved| resolved.name == output.name && resolved.args.is_empty())
        {
            return Ok(None);
        }
    }
    if !quiet {
        argv.insert(0, "--quiet".into());
    }
    Ok(Some(
        json!({"argv":argv,"format":format,"objects":objects,"schema":output.schema}),
    ))
}

/// Follow a pure single-dependency `depends` facade (no `run`, `file`, `depends_post`, or `wait_for`) to its target task's already-active structured output (`args.is_empty()`).
fn resolve_depends_facade(
    initial: &nusage_nu::plan::MiseTaskContext,
    context: &[&str],
) -> Result<Option<nusage_model::Structured>, String> {
    let mut visited = std::collections::BTreeSet::new();
    visited.insert(initial.name.clone());
    let mut current = initial.clone();
    for _ in 0..8 {
        if !current.run.is_empty()
            || current.file.is_some()
            || !current.depends_post.is_empty()
            || !current.wait_for.is_empty()
            || current.depends.len() != 1
        {
            return Ok(None);
        }
        let Some((dep_name, dep_args)) = current.depends[0].split() else {
            return Ok(None);
        };
        if dep_name.contains("{{") || !visited.insert(dep_name.to_string()) {
            return Ok(None);
        }
        let Ok(dep_task) = task::query(Path::new(dep_name), Path::new("."), context) else {
            return Ok(None);
        };
        let has_tera = dep_args.iter().any(|a| a.contains("{{"));
        if has_tera {
            return Ok(None);
        }
        if let Ok(dep_call) = TaskUsage::new(&dep_task, dep_args)
            && let Ok(dep_parsed) = dep_call.parser(&Default::default()).parse(&dep_call.argv)
        {
            let dep_outputs = usage::effective_outputs(&dep_call.spec, &dep_parsed.cmds);
            if !dep_outputs.is_empty() {
                return Ok(
                    nusage_model::invocation_output(&dep_call.spec, &dep_parsed)?
                        .filter(|output| output.args.is_empty()),
                );
            }
        }
        current = dep_task;
    }
    Ok(None)
}

pub(crate) fn run(decode: bool, words: Vec<String>) -> Result<(), String> {
    if !decode {
        println!("{}", select(words)?.unwrap_or(Value::Null));
        return Ok(());
    }
    let input = std::io::stdin().lock();
    let input: Value = serde_json::from_reader(input).map_err(|e| e.to_string())?;
    let schema = input["schema"].as_str().ok_or("missing output schema")?;
    let text = input["text"].as_str().ok_or("expected JSON output")?;
    let shape = nushell_schema::shape(schema).map_err(|e| e.to_string())?;
    let document = serde_json::from_str(schema).map_err(|e| e.to_string())?;
    let validator = nushell_schema::validate::Schema::new(&document).map_err(|e| e.to_string())?;
    let read = |s: &str| {
        let value = serde_json::from_str(s).map_err(|e| e.to_string())?;
        if let Some(first) = validator.findings(&value).first() {
            return Err(format!(
                "invalid task output at {}: {}",
                first.path, first.what
            ));
        }
        nusage_plugin::value::decode_document(value, &shape)
    };
    let result = if input["lines"] == true {
        let rows = text
            .lines()
            .filter(|s| !s.trim().is_empty())
            .map(read)
            .collect::<Result<Vec<_>, _>>()?;
        nu_protocol::Value::list(rows, nu_protocol::Span::unknown())
    } else {
        read(text)?
    };
    println!("{}", nusage_nu::nuon(&result));
    Ok(())
}
