//! nusage's commands as a Nushell plugin ([`Commands`]): each the CLI's command of the same words, with the same parameters, by the CLI's own usage spec, which `usage-rs` derives from the CLI and the plugin reads at startup.
//! A call of those words (such as `nus rpc call` or `nus grpc call` in protocol wrappers) reaches the plugin when it is registered and the `nus` binary when it is not; one written `^nus`, as generated modules call `^nus validate`, reaches the binary.
//! Where the CLI prints and exits, a plugin command returns structured Nushell data (such as validation findings as a table rather than a line each on standard error and an exit code).

use nusage::commands::Commands;
use nusage_plugin::nu_plugin::{Plugin, PluginCommand};

pub struct NusagePlugin {
    commands: Commands,
}

impl NusagePlugin {
    /// The plugin, from the CLI's own spec.
    pub fn new() -> Result<Self, String> {
        Ok(NusagePlugin {
            commands: Commands::new()?,
        })
    }

    /// The plugin backed by an explicit [`nusage_client::ClientPool`].
    pub fn with_pool(pool: nusage_client::ClientPool) -> Result<Self, String> {
        Ok(NusagePlugin {
            commands: Commands::with_pool(pool)?,
        })
    }
}

impl Plugin for NusagePlugin {
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }

    fn commands(&self) -> Vec<Box<dyn PluginCommand<Plugin = Self>>> {
        self.commands.adapters()
    }
}
