//! Inspect the selected format and available readers without running decoders.

use nusage_model::{Command, Decoder, ErrorVariant, NuType};
use serde::Serialize;
use usage::Framing;
use usage::parse::ParseOutput;

/// Result contract summary for an explained invocation.
#[derive(Debug, Clone, Serialize)]
pub struct ExplainResult {
    pub selected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub select: Option<String>,
    pub automatic: Option<ExplainAutomatic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automatic_error: Option<String>,
    pub alternatives: Vec<ExplainAlternative>,
    pub errors: Vec<ErrorVariant>,
}

/// Automatic structured output reader negotiated for an invocation.
#[derive(Debug, Clone, Serialize)]
pub struct ExplainAutomatic {
    pub name: String,
    pub args: Vec<String>,
}

/// One declared output alternative on an explained command.
#[derive(Debug, Clone, Serialize)]
pub struct ExplainAlternative {
    pub name: String,
    pub default: bool,
    pub hide: bool,
    pub select: Option<String>,
    pub help: Option<String>,
    pub media_type: Option<String>,
    pub framing: Framing,
    pub schema: Option<String>,
    pub ty: Option<NuType>,
    pub decoder: Option<Decoder>,
    pub args: Option<Vec<String>>,
}

pub(super) fn inspect(
    command: &Command,
    parsed: &ParseOutput,
) -> (Option<ExplainResult>, Option<String>) {
    if command.usage.outputs.is_empty() && command.errors.is_empty() {
        return (None, None);
    }
    let alternatives: Vec<_> = command
        .usage
        .outputs
        .iter()
        .map(|output| {
            let details = command.output_details(output, parsed);
            ExplainAlternative {
                name: output.name.clone(),
                default: output.default,
                hide: output.hide,
                select: output.select.clone(),
                help: output.help.clone(),
                media_type: output.media_type.clone(),
                framing: output.framing,
                schema: output.schema.clone(),
                ty: details.ty,
                decoder: details.decoder,
                args: details.args,
            }
        })
        .collect();
    let selected = command.selected_output(parsed).map(|o| o.name.clone());
    let (automatic, automatic_error) = match command.automatic_output(parsed) {
        Ok(Some(reader)) => (
            Some(ExplainAutomatic {
                name: reader.name,
                args: reader.args,
            }),
            None,
        ),
        Ok(None) => (None, None),
        Err(why) => (None, Some(why)),
    };
    let result = ExplainResult {
        selected,
        select: command.usage.select.clone(),
        automatic,
        automatic_error: automatic_error.clone(),
        alternatives,
        errors: command.errors.clone(),
    };
    (Some(result), automatic_error)
}
