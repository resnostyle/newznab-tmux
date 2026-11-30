//! The NZB document, element by element, as `NzbService::createNzbForRelease()` and
//! `writeBinaryBatch()` build it. Mirrors `NZB_DTD_*` and `NZB_XML_NS` there.

use super::xml::XmlOut;

const DTD_NAME: &str = "nzb";
const DTD_PUBLIC: &str = "-//newzBin//DTD NZB 1.1//EN";
const DTD_SYSTEM: &str = "http://www.newzbin.com/DTD/nzb/nzb-1.1.dtd";
const XML_NAMESPACE: &str = "http://www.newzbin.com/DTD/2003/nzb";

/// What the NZB head says about the release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    /// `Parent >Child`, or `Other > Misc` when the release has no category parent.
    pub category: String,
    pub name: String,
}

/// Document start, DOCTYPE, the generation comment, and the `<head>`.
pub fn write_header(out: &mut XmlOut, generated_comment: &str, head: &Head) {
    out.start_document();
    out.doctype(DTD_NAME, DTD_PUBLIC, DTD_SYSTEM);
    out.comment(generated_comment);
    out.start_element("nzb");
    out.attribute("xmlns", XML_NAMESPACE);
    out.start_element("head");
    out.start_element("meta");
    out.attribute("type", "category");
    out.text(&head.category);
    out.end_element();
    out.start_element("meta");
    out.attribute("type", "name");
    out.text(&head.name);
    out.end_element();
    out.end_element();
}

/// The opening of one `<file>` entry, with its `<groups>` filled in.
pub fn write_file_start(
    out: &mut XmlOut,
    poster: &str,
    date: &str,
    subject: &str,
    groups: &[String],
) {
    out.start_element("file");
    out.attribute("poster", poster);
    out.attribute("date", date);
    out.attribute("subject", subject);
    out.start_element("groups");
    for group in groups {
        out.start_element("group");
        out.text(group);
        out.end_element();
    }
    out.end_element();
    out.start_element("segments");
}

pub fn write_segment(out: &mut XmlOut, bytes: u64, number: u32, message_id: &str) {
    out.start_element("segment");
    out.attribute("bytes", &bytes.to_string());
    out.attribute("number", &number.to_string());
    out.text(message_id);
    out.end_element();
}

pub fn write_file_end(out: &mut XmlOut) {
    out.end_element(); // segments
    out.end_element(); // file
}

/// The site comment and the closing `</nzb>`.
pub fn write_footer(out: &mut XmlOut, site_comment: &str) {
    out.comment(site_comment);
    out.end_element();
}

/// `buildBinarySubject()`: the name with trailing whitespace removed, then `(1/N)`.
#[must_use]
pub fn binary_subject(name: &str, total_parts: u32) -> String {
    format!("{} (1/{total_parts})", php_rtrim(name))
}

/// `normalizeSegmentMessageId()`: trims, strips one pair of matching quotes, trims, then
/// strips one pair of angle brackets. An empty result is an error for the caller.
#[must_use]
pub fn normalize_message_id(raw: &str) -> String {
    let mut id = php_trim(raw);
    if id.is_empty() {
        return String::new();
    }
    let quoted = |quote: char| id.len() >= 2 && id.starts_with(quote) && id.ends_with(quote);
    if quoted('"') || quoted('\'') {
        id = id[1..id.len() - 1].to_owned();
    }
    let mut id = php_trim(&id);
    if id.starts_with('<') && id.ends_with('>') {
        id = id[1..id.len() - 1].to_owned();
    }
    php_trim(&id)
}

/// `groupsFromXref()`: the group of each `group:article` token, first occurrences kept in
/// order. With no such token, every whitespace-separated token counts as a group.
#[must_use]
pub fn groups_from_xref(xref: &str) -> Vec<String> {
    let with_article: Vec<String> = xref
        .split_whitespace()
        .filter_map(|token| {
            let colon = token.rfind(':')?;
            (colon > 0 && colon + 1 < token.len()).then(|| token[..colon].to_owned())
        })
        .collect();
    let groups = if with_article.is_empty() {
        xref.split_whitespace().map(str::to_owned).collect()
    } else {
        with_article
    };
    unique_in_order(groups)
}

fn unique_in_order(values: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

/// PHP's default trim set: space, tab, newline, carriage return, NUL and vertical tab.
const PHP_WHITESPACE: [char; 6] = [' ', '\t', '\n', '\r', '\0', '\x0B'];

#[must_use]
pub fn php_trim(value: &str) -> String {
    value.trim_matches(&PHP_WHITESPACE[..]).to_owned()
}

#[must_use]
pub fn php_rtrim(value: &str) -> String {
    value.trim_end_matches(&PHP_WHITESPACE[..]).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_ids_lose_one_quote_pair_then_one_bracket_pair() {
        assert_eq!(normalize_message_id("  <a@b>  "), "a@b");
        assert_eq!(normalize_message_id("\"<a@b>\""), "a@b");
        assert_eq!(normalize_message_id("'a@b'"), "a@b");
        assert_eq!(normalize_message_id("a@b"), "a@b");
        assert_eq!(normalize_message_id("   "), "");
    }

    #[test]
    fn subjects_keep_leading_space_and_drop_trailing_whitespace() {
        assert_eq!(
            binary_subject("  spaced name.par2 \t", 1),
            "  spaced name.par2 (1/1)"
        );
    }

    #[test]
    fn groups_come_from_the_article_tokens_in_order_once() {
        assert_eq!(
            groups_from_xref("srv alt.a.b:12 alt.c:3 alt.a.b:14"),
            vec!["alt.a.b".to_owned(), "alt.c".to_owned()]
        );
        assert_eq!(
            groups_from_xref("alt.x alt.y"),
            vec!["alt.x".to_owned(), "alt.y".to_owned()]
        );
        assert!(groups_from_xref("   ").is_empty());
    }

    #[test]
    fn php_trim_uses_the_default_character_set() {
        assert_eq!(php_trim("\0\x0B a \t"), "a");
        assert_eq!(php_rtrim("a\x0B\0 "), "a");
    }
}
