//! `nus activate <shell>`: what activates nusage in a shell, as `mise activate` does for mise, in mise's place.
//! For Nushell the environment mise resolves for the working directory and `MISE_ENV` is an overlay, and the typed commands of the packages it names another, so that a hook before each prompt changes environments by hiding one's overlays and using another's.
//! The script, `activate.nu`, says how.
//! It names no path of this nus or of this machine, so it is one file for every nusage and every machine: saved once, or linked into place.

#[derive(usage_rs::ValueEnum)]
pub enum Shell {
    /// Nushell
    Nu,
}

impl Shell {
    pub fn script(self) -> &'static str {
        match self {
            Self::Nu => include_str!("activate.nu"),
        }
    }
}
