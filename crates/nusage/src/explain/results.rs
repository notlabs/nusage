//! Inspect the selected format and available readers without running decoders.

use nusage_model::Command;
use serde_json::{Value, json};
use usage::parse::{ParseOutput, TokenRole};

/// A custom `nusage-args` selector has no Usage flag dedicated to its output.
/// Recognize the declared sequence only at a flag, never in a forwarded tail.
fn custom<'a>(cmd: &'a Command, parsed: &ParseOutput) -> Option<&'a str> {
    let mut matched = cmd.usage.output_hints.iter().filter_map(|(name, hints)| {
        let args = hints.args.as_ref().filter(|args| !args.is_empty())?;
        parsed
            .tokens
            .windows(args.len())
            .any(|words| {
                words[0]
                    .roles
                    .iter()
                    .any(|r| matches!(r, TokenRole::Flag { .. }))
                    && words.iter().map(|t| &t.word).eq(args)
            })
            .then_some(name.as_str())
    });
    let name = matched.next()?;
    matched.next().is_none().then_some(name)
}

pub(super) fn inspect(command: &Command, parsed: &ParseOutput) -> Value {
    if command.usage.outputs.is_empty() && command.errors.is_empty() {
        return Value::Null;
    }
    let alternatives: Vec<_> = command
        .usage
        .outputs
        .iter()
        .map(|output| {
            let details = command.output_details(output, parsed);
            json!({
                "name": output.name,
                "default": output.default,
                "help": output.help,
                "media_type": output.media_type,
                "framing": output.framing,
                "schema": output.schema,
                "ty": details.ty,
                "decoder": details.decoder,
                "args": details.args,
            })
        })
        .collect();
    let custom = custom(command, parsed);
    let selected = custom.or_else(|| command.selected_output(parsed).map(|o| o.name.as_str()));
    let automatic = match custom {
        Some(_) => None,
        None => command
            .automatic_output(parsed)
            .ok()
            .flatten()
            .map(|reader| json!({"name": reader.name, "args": reader.args})),
    };
    json!({"selected": selected, "automatic": automatic, "alternatives": alternatives,
           "errors": command.errors})
}
