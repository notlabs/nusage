//! `nus activate <shell>`: what activates nusage in a shell, as `mise activate` does for mise, in mise's place.
//! The script, `activate.nu`, says how.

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
