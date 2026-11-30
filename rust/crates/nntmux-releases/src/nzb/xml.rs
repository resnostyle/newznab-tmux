//! An XML writer that reproduces libxml's `XMLWriter` output with indentation, the way
//! `NzbService::createNzbForRelease()` produces it. The escaping and layout rules were
//! checked against PHP 8.5 output; see `tests/fixtures/nzb/`.

use std::fmt::Write as _;

const INDENT: &str = "  ";

#[derive(Debug)]
struct Element {
    name: String,
    /// The start tag is still open: attributes may be added, and `>` is not written yet.
    start_open: bool,
    has_children: bool,
    /// The last thing written inside the element was text, so its end tag stays inline.
    last_was_text: bool,
}

#[derive(Debug, Default)]
pub struct XmlOut {
    buffer: String,
    open: Vec<Element>,
}

impl XmlOut {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// `<?xml version="1.0" encoding="UTF-8"?>` followed by a newline.
    pub fn start_document(&mut self) {
        self.buffer
            .push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    }

    /// The NZB DOCTYPE. libxml breaks a PUBLIC + SYSTEM pair over three lines, with the
    /// system identifier indented to line up after `PUBLIC `.
    pub fn doctype(&mut self, name: &str, public: &str, system: &str) {
        let _ = writeln!(
            self.buffer,
            "<!DOCTYPE {name}\nPUBLIC \"{public}\"\n       \"{system}\">"
        );
    }

    pub fn comment(&mut self, text: &str) {
        self.begin_child();
        self.buffer.push_str("<!--");
        self.buffer.push_str(text);
        self.buffer.push_str("-->");
        self.end_top_level();
    }

    pub fn start_element(&mut self, name: &str) {
        self.begin_child();
        self.buffer.push('<');
        self.buffer.push_str(name);
        self.open.push(Element {
            name: name.to_owned(),
            start_open: true,
            has_children: false,
            last_was_text: false,
        });
    }

    /// Adds an attribute to the element just started.
    pub fn attribute(&mut self, name: &str, value: &str) {
        let element = self.open.last();
        debug_assert!(
            element.is_some_and(|open| open.start_open),
            "attribute outside a start tag"
        );
        self.buffer.push(' ');
        self.buffer.push_str(name);
        self.buffer.push_str("=\"");
        escape_attribute(value, &mut self.buffer);
        self.buffer.push('"');
    }

    pub fn text(&mut self, value: &str) {
        self.close_start_tag();
        if let Some(element) = self.open.last_mut() {
            element.last_was_text = true;
        }
        escape_text(value, &mut self.buffer);
    }

    pub fn end_element(&mut self) {
        let Some(element) = self.open.pop() else {
            return;
        };
        if element.start_open {
            self.buffer.push_str("/>");
        } else {
            if element.has_children && !element.last_was_text {
                self.newline_indent(self.open.len());
            }
            self.buffer.push_str("</");
            self.buffer.push_str(&element.name);
            self.buffer.push('>');
        }
        if self.open.is_empty() {
            self.buffer.push('\n');
        }
    }

    /// Takes the text written so far, so a caller can stream it to a file.
    pub fn take(&mut self) -> String {
        std::mem::take(&mut self.buffer)
    }

    /// Writes the start of a child: closes the parent's start tag, then the newline (skipped
    /// right after text, which libxml leaves alone) and the indent.
    fn begin_child(&mut self) {
        let depth = self.open.len();
        let after_text = self.open.last().is_some_and(|parent| parent.last_was_text);
        if let Some(parent) = self.open.last_mut() {
            parent.has_children = true;
            parent.last_was_text = false;
        }
        self.close_start_tag();
        if depth > 0 {
            if !after_text {
                self.buffer.push('\n');
            }
            self.push_indent(depth);
        }
    }

    fn close_start_tag(&mut self) {
        if let Some(element) = self.open.last_mut()
            && element.start_open
        {
            element.start_open = false;
            self.buffer.push('>');
        }
    }

    fn newline_indent(&mut self, depth: usize) {
        self.buffer.push('\n');
        self.push_indent(depth);
    }

    fn push_indent(&mut self, depth: usize) {
        for _ in 0..depth {
            self.buffer.push_str(INDENT);
        }
    }

    fn end_top_level(&mut self) {
        if self.open.is_empty() {
            self.buffer.push('\n');
        }
    }
}

/// libxml text escaping: `&`, `<`, `>`, `"` and carriage return. Tabs, newlines and
/// apostrophes stay as they are.
fn escape_text(value: &str, out: &mut String) {
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#13;"),
            other => out.push(other),
        }
    }
}

/// libxml attribute escaping: the text rules plus tab and newline as character references.
fn escape_attribute(value: &str, out: &mut String) {
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            other => out.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_and_attribute_escaping_match_libxml() {
        let mut out = XmlOut::new();
        out.start_document();
        out.start_element("r");
        out.attribute("a", "x\t\n\r'\"&<>y");
        out.text("t\r'\"&<>\t\n");
        out.start_element("e");
        out.end_element();
        out.end_element();
        assert_eq!(
            out.take(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <r a=\"x&#9;&#10;&#13;'&quot;&amp;&lt;&gt;y\">t&#13;'&quot;&amp;&lt;&gt;\t\n  <e/>\n</r>\n"
        );
    }

    #[test]
    fn children_are_indented_and_text_stays_inline() {
        let mut out = XmlOut::new();
        out.start_element("a");
        out.start_element("b");
        out.text("v");
        out.end_element();
        out.end_element();
        assert_eq!(out.take(), "<a>\n  <b>v</b>\n</a>\n");
    }
}
