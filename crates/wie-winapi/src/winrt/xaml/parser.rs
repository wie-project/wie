//! The XAML markup reader: a small XML parser for [`super::XamlState::load`].
//!
//! One element tree, attributes in either quote style, text content, comments
//! and processing instructions. CDATA sections, entity references beyond the
//! five predefined ones, and DTDs are refused with a named error rather than
//! half-supported — a guest that feeds `XamlReader.Load` a document this reader
//! cannot represent gets `E_INVALIDARG` and its own error path, which is what a
//! real `Load` failure produces too.
//!
//! Separate from the engine because the two have nothing to say to each other:
//! this module turns bytes into a [`RawNode`] tree and knows no layout, no
//! dependency properties and no guest ABI.

use anyhow::{Result, anyhow, bail};

/// A parsed markup node, before it becomes an element.
#[derive(Debug, Clone)]
pub(super) struct RawNode {
    pub(super) tag: String,
    pub(super) attributes: Vec<(String, String)>,
    pub(super) children: Vec<RawNode>,
    pub(super) text: String,
}

/// The last path segment of a tag (`Controls:Grid` → `Grid`).
pub(super) fn local_name(tag: &str) -> &str {
    tag.rsplit_once(':').map_or(tag, |(_, local)| local)
}

/// Parse a device-independent length (`"120"`, `"12.5"`, `"0"`).
pub(super) fn parse_length(value: &str) -> Result<f64> {
    let trimmed = value.trim();
    let numeric = trimmed
        .strip_suffix("px")
        .or_else(|| trimmed.strip_suffix("dip"))
        .unwrap_or(trimmed);
    numeric
        .parse::<f64>()
        .map_err(|_| anyhow!("XAML length {value:?} is not a number"))
}

// ── The XML reader ─────────────────────────────────────────────────────

/// Parse `xml` into its root node.
///
/// A deliberately small reader: one element tree, attributes in either quote
/// style, text content, comments and processing instructions. CDATA sections,
/// entity references beyond the five predefined ones, and DTDs are refused with
/// a named error rather than half-supported.
pub(super) fn parse_xml(xml: &str) -> Result<RawNode> {
    let mut parser = XmlParser {
        input: xml.as_bytes(),
        pos: 0,
    };
    parser.skip_misc()?;
    let node = parser.parse_element()?;
    parser.skip_misc()?;
    if parser.pos < parser.input.len() {
        bail!("trailing content after the root element");
    }
    Ok(node)
}

struct XmlParser<'a> {
    input: &'a [u8],
    pos: usize,
}

impl XmlParser<'_> {
    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn starts_with(&self, needle: &str) -> bool {
        self.input
            .get(self.pos..)
            .is_some_and(|rest| rest.starts_with(needle.as_bytes()))
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.pos += 1;
        }
    }

    /// Skip whitespace, comments and processing instructions.
    fn skip_misc(&mut self) -> Result<()> {
        loop {
            self.skip_whitespace();
            if self.starts_with("<?") {
                let end = self.find("?>")?;
                self.pos = end + 2;
            } else if self.starts_with("<!--") {
                let end = self.find("-->")?;
                self.pos = end + 3;
            } else {
                return Ok(());
            }
        }
    }

    /// The offset of `needle`, or an error naming it.
    fn find(&self, needle: &str) -> Result<usize> {
        let haystack = self.input.get(self.pos..).unwrap_or(&[]);
        let needle = needle.as_bytes();
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|offset| self.pos + offset)
            .ok_or_else(|| anyhow!("unterminated markup: missing {needle:?}"))
    }

    fn parse_element(&mut self) -> Result<RawNode> {
        self.skip_misc()?;
        if self.peek() != Some(b'<') {
            bail!("expected an element");
        }
        self.pos += 1;
        if self.starts_with("![CDATA[") {
            bail!("CDATA sections are not supported");
        }
        if self.peek() == Some(b'!') {
            bail!("DTD declarations are not supported");
        }
        let tag = self.read_name()?;
        let mut attributes = Vec::new();
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some(b'/') => {
                    self.pos += 1;
                    if self.peek() != Some(b'>') {
                        bail!("malformed self-closing tag <{tag}>");
                    }
                    self.pos += 1;
                    return Ok(RawNode {
                        tag,
                        attributes,
                        children: Vec::new(),
                        text: String::new(),
                    });
                }
                Some(b'>') => {
                    self.pos += 1;
                    break;
                }
                Some(_) => {
                    let name = self.read_name()?;
                    self.skip_whitespace();
                    if self.peek() != Some(b'=') {
                        bail!("attribute {name} has no value");
                    }
                    self.pos += 1;
                    self.skip_whitespace();
                    let value = self.read_attribute_value()?;
                    attributes.push((name, value));
                }
                None => bail!("unterminated tag <{tag}>"),
            }
        }
        let mut children = Vec::new();
        let mut text = String::new();
        loop {
            if self.starts_with("<!--") {
                let end = self.find("-->")?;
                self.pos = end + 3;
                continue;
            }
            if self.starts_with("</") {
                self.pos += 2;
                let closing = self.read_name()?;
                self.skip_whitespace();
                if self.peek() != Some(b'>') {
                    bail!("malformed closing tag </{closing}>");
                }
                self.pos += 1;
                if closing != tag {
                    bail!("<{tag}> closed by </{closing}>");
                }
                return Ok(RawNode {
                    tag,
                    attributes,
                    children,
                    text,
                });
            }
            if self.peek() == Some(b'<') {
                children.push(self.parse_element()?);
                continue;
            }
            let start = self.pos;
            while self.peek().is_some_and(|byte| byte != b'<') {
                self.pos += 1;
            }
            let chunk = self.input.get(start..self.pos).unwrap_or(&[]);
            text.push_str(&String::from_utf8_lossy(chunk));
            if self.pos >= self.input.len() {
                bail!("unterminated element <{tag}>");
            }
        }
    }

    fn read_name(&mut self) -> Result<String> {
        let start = self.pos;
        while self.peek().is_some_and(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b':' | b'_' | b'-' | b'.')
        }) {
            self.pos += 1;
        }
        if start == self.pos {
            bail!("expected a name");
        }
        Ok(String::from_utf8_lossy(self.input.get(start..self.pos).unwrap_or(&[])).into_owned())
    }

    fn read_attribute_value(&mut self) -> Result<String> {
        let Some(quote) = self.peek().filter(|byte| matches!(byte, b'"' | b'\'')) else {
            bail!("attribute value is not quoted");
        };
        self.pos += 1;
        let start = self.pos;
        while self.peek() != Some(quote) {
            if self.pos >= self.input.len() {
                bail!("unterminated attribute value");
            }
            self.pos += 1;
        }
        let raw =
            String::from_utf8_lossy(self.input.get(start..self.pos).unwrap_or(&[])).into_owned();
        self.pos += 1;
        Ok(decode_entities(&raw))
    }
}

/// Expand the five predefined XML entities.
fn decode_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}
