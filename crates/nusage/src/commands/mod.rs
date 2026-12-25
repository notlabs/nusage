//! The commands nusage serves inside Nushell, as the plugin's: each written once as a [`nusage_plugin::Run`], with its signature from the CLI's own spec.

use nusage_plugin::nu_plugin::{Plugin, PluginCommand};
use nusage_plugin::nu_protocol::{LabeledError, Span};
use nusage_plugin::{Adapter, CommandTree};

mod clients;
mod hotpaths;
mod inspect;
mod validate;

pub use clients::ClientCommands;
pub use hotpaths::{HotPathCommands, MiseContext, MiseOutput, SchemaValue};
pub use inspect::{Explain, Inspect, InspectionCommands, Model, Parse, Plan, Search};
pub use validate::Validate;

fn err_at(msg: impl Into<String>, span: Span) -> LabeledError {
    LabeledError::new(msg.into()).with_label("this call", span)
}

/// The commands, built from the CLI's spec.
#[derive(Clone)]
pub struct Commands {
    pub validate: Validate,
    pub hotpaths: HotPathCommands,
    pub inspection: InspectionCommands,
    pub clients: ClientCommands,
}

impl Commands {
    /// The commands from the CLI's own spec.
    pub fn new() -> Result<Self, String> {
        let tree = tree()?;
        Ok(Commands {
            validate: Validate::new(&tree)?,
            hotpaths: HotPathCommands::new(&tree)?,
            inspection: InspectionCommands::new(&tree)?,
            clients: ClientCommands::new(&tree)?,
        })
    }

    /// The commands backed by an explicit [`nusage_client::ClientPool`].
    pub fn with_pool(pool: nusage_client::ClientPool) -> Result<Self, String> {
        let tree = tree()?;
        Ok(Commands {
            validate: Validate::new(&tree)?,
            hotpaths: HotPathCommands::new(&tree)?,
            inspection: InspectionCommands::new(&tree)?,
            clients: ClientCommands::with_pool(&tree, pool)?,
        })
    }

    /// The commands as a plugin's.
    pub fn adapters<P: Plugin + 'static>(&self) -> Vec<Box<dyn PluginCommand<Plugin = P>>> {
        let mut out: Vec<Box<dyn PluginCommand<Plugin = P>>> =
            vec![Box::new(Adapter::new(self.validate.clone()))];
        out.extend(self.hotpaths.adapters());
        out.extend(self.inspection.adapters());
        out.extend(self.clients.adapters());
        out
    }
}

/// The CLI's own spec as the command model, where the commands take their signatures.
pub fn tree() -> Result<CommandTree, String> {
    nusage_plugin::commands("nus", &crate::cli::Nusage::to_kdl()).map_err(|err| err.to_string())
}
