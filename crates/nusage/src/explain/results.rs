//! Inspect the selected format and available readers without running decoders.

use nusage_model::Command;
use serde_json::{Value, json};
use usage::parse::ParseOutput;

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
    let selected = command.selected_output(parsed).map(|o| o.name.as_str());
    let automatic = command
        .automatic_output(parsed)
        .ok()
        .flatten()
        .map(|reader| json!({"name": reader.name, "args": reader.args}));
    json!({"selected": selected, "automatic": automatic, "alternatives": alternatives,
           "errors": command.errors})
}
