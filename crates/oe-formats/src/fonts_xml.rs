//! Android's font list, `/system/etc/fonts.xml`, with Inter as its sans-serif.
//!
//! Android draws its own UI, and every app that asks for no typeface of its own, in the family
//! named `sans-serif`, which is also the first fallback behind any other family. Stock, that is
//! Roboto. Our ROMs make it Inter, the typeface of the app's window (`design/openemu-os.md`,
//! Phase 1), so Android and the shell around it read as one product.
//!
//! Inter comes in three weights, 400, 500 and 600. Android takes the closest for any other, which
//! draws ordinary bold text in SemiBold rather than thickening Regular, and slants the upright
//! for italics.
//! Roboto stays, as an unnamed family right behind Inter: an unnamed family is a fallback, so a
//! glyph Inter lacks is still drawn as it was.
//!
//! The file is edited as text, not parsed and written back, so everything outside that one family
//! stays byte for byte Google's: every other family, alias and comment, and the whitespace.

use std::ops::Range;

use crate::fonts::Inter;
use crate::{fail, Result};

/// The family apps get by default, and the first fallback behind every other.
const SANS_SERIF: &str = "sans-serif";

/// Marks the old family where it now stands. XML comments cannot contain `--`.
const FALLBACK_NOTE: &str = "open-emulator: the stock sans-serif, now the first fallback for what Inter does not draw";

/// `stock` with Inter as `sans-serif`, and the family that was `sans-serif` kept right after it
/// without a name, its own attributes and fonts untouched. A list whose `sans-serif` is Inter
/// already comes back as it was, so running this twice does no more than running it once.
pub fn inter_as_sans_serif(stock: &[u8]) -> Result<Vec<u8>> {
    let Ok(text) = std::str::from_utf8(stock) else {
        fail!("the font list is not UTF-8 text");
    };
    let Some(family) = find_family(text, SANS_SERIF)? else {
        fail!("the font list has no family named {SANS_SERIF}");
    };
    if text[family.tag_end..family.end].contains(Inter::Regular.file_name()) {
        return Ok(stock.to_vec());
    }

    let line_start = text[..family.start].rfind('\n').map_or(0, |at| at + 1);
    let indent = &text[line_start..family.start];
    let indent = if indent.chars().all(|c| c == ' ' || c == '\t') { indent } else { "" };
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };

    let tag = &text[family.start..family.tag_end];
    let mut out = String::with_capacity(text.len() + 512);
    out.push_str(&text[..family.start]);
    out.push_str(&format!("<family name=\"{SANS_SERIF}\">{newline}"));
    for face in Inter::ALL {
        out.push_str(&format!(
            "{indent}    <font weight=\"{}\" style=\"normal\">{}</font>{newline}",
            face.weight(),
            face.file_name()
        ));
    }
    out.push_str(&format!("{indent}</family>{newline}"));
    out.push_str(&format!("{indent}<!-- {FALLBACK_NOTE} -->{newline}"));
    out.push_str(indent);
    out.push_str(&tag[..family.name.start]);
    out.push_str(&tag[family.name.end..]);
    out.push_str(&text[family.tag_end..]);
    Ok(out.into_bytes())
}

/// Where a `<family>` element is: its start tag runs from `start` to `tag_end`, and the element,
/// closing tag included, to `end`. `name` is the name attribute's range within the start tag.
struct Family {
    start: usize,
    tag_end: usize,
    end: usize,
    name: Range<usize>,
}

/// The first `<family>` whose `name` is exactly `wanted`, skipping comments.
fn find_family(text: &str, wanted: &str) -> Result<Option<Family>> {
    const CLOSE: &str = "</family>";
    let mut at = 0;
    while let Some(offset) = text[at..].find('<') {
        let start = at + offset;
        let rest = &text[start..];
        if rest.starts_with("<!--") {
            let Some(close) = rest.find("-->") else {
                fail!("the font list has a comment that never ends");
            };
            at = start + close + "-->".len();
            continue;
        }
        let Some(length) = tag_length(rest) else {
            fail!("the font list has a tag that never ends");
        };
        let tag = &rest[..length];
        at = start + length;
        let element = tag[1..].split(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/').next();
        if element != Some("family") {
            continue;
        }
        let Some((_, _, name)) = attributes(tag).into_iter().find(|(key, value, _)| *key == "name" && *value == wanted)
        else {
            continue;
        };
        if tag.ends_with("/>") {
            fail!("the font list's {wanted} family has no fonts");
        }
        let Some(close) = text[at..].find(CLOSE) else {
            fail!("the font list's {wanted} family never ends");
        };
        return Ok(Some(Family { start, tag_end: at, end: at + close + CLOSE.len(), name }));
    }
    Ok(None)
}

/// The length of the tag `text` starts with, up to and including its `>`, which does not count
/// inside a quoted value.
fn tag_length(text: &str) -> Option<usize> {
    let mut quote = None;
    for (at, c) in text.char_indices().skip(1) {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(open), _) if c == open => quote = None,
            (None, '>') => return Some(at + 1),
            _ => {}
        }
    }
    None
}

/// A start tag's attributes: each name, its value without the quotes, and the range of the whole
/// attribute with the whitespace before it, so that cutting the range out leaves a tidy tag.
fn attributes(tag: &str) -> Vec<(&str, &str, Range<usize>)> {
    let bytes = tag.as_bytes();
    let is_space = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_whitespace);
    let mut found = Vec::new();
    let mut at = 1;
    while at < bytes.len() && !is_space(at) && !matches!(bytes[at], b'>' | b'/') {
        at += 1;
    }
    loop {
        let start = at;
        while is_space(at) {
            at += 1;
        }
        let key_start = at;
        while at < bytes.len() && !is_space(at) && !matches!(bytes[at], b'=' | b'>' | b'/') {
            at += 1;
        }
        let key = &tag[key_start..at];
        while is_space(at) {
            at += 1;
        }
        if key.is_empty() || bytes.get(at) != Some(&b'=') {
            return found;
        }
        at += 1;
        while is_space(at) {
            at += 1;
        }
        let Some(&quote) = bytes.get(at).filter(|q| matches!(**q, b'"' | b'\'')) else {
            return found;
        };
        let Some(length) = tag[at + 1..].find(char::from(quote)) else {
            return found;
        };
        let value = &tag[at + 1..at + 1 + length];
        at += length + 2;
        found.push((key, value, start..at));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stock() -> String {
        let path = format!("{}/testdata/fonts.xml", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    fn edit(text: &str) -> String {
        String::from_utf8(inter_as_sans_serif(text.as_bytes()).unwrap()).unwrap()
    }

    /// On Google's own file, the one start tag becomes Inter's family and the old one renamed to
    /// nothing; every other byte is the stock file's.
    #[test]
    fn inter_becomes_sans_serif_and_roboto_its_first_fallback() {
        let stock = stock();
        let inter = format!(
            "    <family name=\"sans-serif\">\n\
             \x20       <font weight=\"400\" style=\"normal\">Inter-Regular.ttf</font>\n\
             \x20       <font weight=\"500\" style=\"normal\">Inter-Medium.ttf</font>\n\
             \x20       <font weight=\"600\" style=\"normal\">Inter-SemiBold.ttf</font>\n\
             \x20   </family>\n\
             \x20   <!-- {FALLBACK_NOTE} -->\n\
             \x20   <family>\n"
        );
        let expected = stock.replacen("    <family name=\"sans-serif\">\n", &inter, 1);
        assert_ne!(expected, stock, "the fixture has the stock sans-serif family");
        assert_eq!(edit(&stock), expected);
        assert!(edit(&stock).contains("    <family>\n        <font weight=\"100\" style=\"normal\">Roboto-Thin.ttf</font>\n"));
    }

    #[test]
    fn running_it_twice_changes_nothing_more() {
        let once = edit(&stock());
        assert_eq!(edit(&once), once);
    }

    #[test]
    fn only_a_family_named_exactly_sans_serif_and_not_in_a_comment() {
        let text = "<familyset>\n\
            <!-- <family name=\"sans-serif\"><font>Old.ttf</font></family> -->\n\
            <family name=\"sans-serif-condensed\">\n<font>Condensed.ttf</font>\n</family>\n\
            <family name='sans-serif' lang=\"und\">\n<font>Roboto.ttf</font>\n</family>\n\
            <family name=\"sans-serif\">\n<font>Second.ttf</font>\n</family>\n\
            </familyset>\n";
        let out = edit(text);
        assert!(out.contains("<!-- <family name=\"sans-serif\"><font>Old.ttf</font></family> -->\n"), "{out}");
        assert!(out.contains("<family name=\"sans-serif-condensed\">\n<font>Condensed.ttf</font>"), "{out}");
        assert!(out.contains(&format!("<!-- {FALLBACK_NOTE} -->\n<family lang=\"und\">\n<font>Roboto.ttf</font>")), "{out}");
        assert!(out.contains("<family name=\"sans-serif\">\n<font>Second.ttf</font>"), "only the first: {out}");
        assert_eq!(out.matches("Inter-Regular.ttf").count(), 1);
    }

    /// Android 12 and later describe Roboto as one variable font with axes on the family; those
    /// stay with it.
    #[test]
    fn the_old_family_keeps_its_other_attributes_and_line_endings() {
        let text = "<familyset>\r\n  <family supportedAxes=\"wght,ital\" name=\"sans-serif\">\r\n    <font>Roboto-Regular.ttf</font>\r\n  </family>\r\n</familyset>\r\n";
        let out = edit(text);
        assert!(out.contains("  <family name=\"sans-serif\">\r\n      <font weight=\"400\" style=\"normal\">Inter-Regular.ttf</font>\r\n"), "{out}");
        assert!(out.contains("  </family>\r\n  <!-- "), "{out}");
        assert!(out.contains(" -->\r\n  <family supportedAxes=\"wght,ital\">\r\n    <font>Roboto-Regular.ttf</font>"), "{out}");
    }

    #[test]
    fn a_list_it_cannot_edit_is_refused() {
        let refused = |text: &[u8]| inter_as_sans_serif(text).unwrap_err().0;
        assert!(refused(b"<familyset><family name=\"serif\"></family></familyset>").contains("no family named sans-serif"));
        assert!(refused(b"<familyset><family name=\"sans-serif\"/></familyset>").contains("has no fonts"));
        assert!(refused(b"<familyset><family name=\"sans-serif\"><font>").contains("never ends"));
        assert!(refused(b"<familyset><!-- <family name=\"sans-serif\">").contains("comment that never ends"));
        assert!(refused(b"\xff\xfe<").contains("not UTF-8"));
    }
}
