use std::fmt;
use std::path::{Path, PathBuf};

/// A problem in one script, named by file and, when known, the header line it came from.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct Diagnostic {
    pub path: PathBuf,
    /// 1-based line in the script, when the problem points at one.
    pub line: Option<usize>,
    /// End-exclusive UTF-8 bytes in the original file, when known.
    pub span: Option<std::ops::Range<usize>>,
    pub message: String,
    /// The handler that `path` lacks, when that is the problem.
    pub missing_handler: Option<Box<MissingHandler>>,
}

/// A command that a script declares without defining its handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingHandler {
    /// The name to export, such as `main` or `remote add`.
    pub name: String,
    /// The file and the bytes of the `cmd` name that declares it.
    pub declared: Option<(PathBuf, std::ops::Range<usize>)>,
}

impl Diagnostic {
    pub fn new(path: impl AsRef<Path>, message: impl Into<String>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
            line: None,
            span: None,
            message: message.into(),
            missing_handler: None,
        }
    }

    pub fn at_line(mut self, line: usize) -> Self {
        self.line = Some(line);
        self
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{}: {}", self.path.display(), line, self.message),
            None => write!(f, "{}: {}", self.path.display(), self.message),
        }
    }
}
