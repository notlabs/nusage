//! The mark on a generated command that hands its binary whatever the module does not define.
//!
//! In a shell that is the point: `jj --version` and an alias from the user's own config reach the real `jj`.
//! In a script a misspelled `jj stauts` would then fail only when it runs, so the generator writes the words the spec knows on the command, and the static check reports any other.

use usage::kdl::KdlDocument;

use crate::emit::Node;

pub const NODE: &str = "nusage-forward";

/// What a command that forwards says about itself: `nusage-forward "--version" "-V" bin="jj"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    /// The binary that gets the words.
    pub bin: String,
    /// The words its spec accepts first and the module does not define.
    pub words: Vec<String>,
}

impl Forward {
    pub fn attr_text(&self) -> String {
        let mut text = String::new();
        Node::new(NODE)
            .args(self.words.iter().cloned())
            .prop("bin", self.bin.clone())
            .write(0, &mut text);
        text.trim_end().to_string()
    }

    /// Reads an attribute [`Forward::attr_text`] wrote. Any other attribute is `None`.
    pub fn parse_attr(text: &str) -> Option<Self> {
        let text = text.trim();
        if !text.starts_with(NODE) {
            return None;
        }
        let doc: KdlDocument = text.parse().ok()?;
        let node = doc.nodes().first()?;
        if node.name().value() != NODE {
            return None;
        }
        Some(Self {
            bin: node.get("bin")?.as_string()?.to_string(),
            words: node
                .entries()
                .iter()
                .filter(|entry| entry.name().is_none())
                .filter_map(|entry| entry.value().as_string())
                .map(str::to_string)
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribute_text_reads_back() {
        for words in [vec![], vec!["--version", "-V", r#"odd "word""#]] {
            let forward = Forward {
                bin: "jj".into(),
                words: words.into_iter().map(str::to_string).collect(),
            };
            assert_eq!(Forward::parse_attr(&forward.attr_text()), Some(forward));
        }
        assert_eq!(Forward::parse_attr(r#"nusage-error "NotFound""#), None);
        assert_eq!(Forward::parse_attr(r#"nusage-forwarded bin="jj""#), None);
    }
}
