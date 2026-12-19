//! Colours for Apache's configuration files, such as `.htaccess`. No tree-sitter grammar for them
//! is published, and they are simple enough to read a line at a time: a directive and its
//! arguments, `<Section>` tags around groups of them, and comments on lines of their own.

use std::ops::Range;

use ropey::Rope;

use crate::syntax::Highlight;

/// Highlights overlapping `range`, in order and without overlaps.
pub fn highlights(text: &Rope, range: Range<usize>) -> Vec<(Range<usize>, Highlight)> {
    let end = range.end.min(text.len_bytes());
    if range.start >= end {
        return Vec::new();
    }
    let mut result = Vec::new();
    for row in text.byte_to_line(range.start)..=text.byte_to_line(end) {
        if row >= text.len_lines() {
            break;
        }
        let start = text.line_to_byte(row);
        let line = text.line(row).to_string();
        let line = line.trim_end_matches(['\n', '\r']);
        for (span, highlight) in line_highlights(line) {
            let span = (start + span.start).max(range.start)..(start + span.end).min(end);
            if !span.is_empty() {
                result.push((span, highlight));
            }
        }
    }
    result
}

fn line_highlights(line: &str) -> Vec<(Range<usize>, Highlight)> {
    let mut spans = Vec::new();
    let start = line.len() - line.trim_start().len();
    let rest = &line[start..];
    if rest.is_empty() {
        return spans;
    }
    // Apache only takes comments on lines of their own.
    if rest.starts_with('#') {
        spans.push((start..line.len(), Highlight::Comment));
        return spans;
    }
    let mut at = start;
    if rest.starts_with('<') {
        let name = at + if rest.starts_with("</") { 2 } else { 1 };
        spans.push((at..name, Highlight::Punctuation));
        let end = word_end(line, name);
        spans.push((name..end, Highlight::Keyword));
        at = end;
    } else {
        let end = word_end(line, at);
        spans.push((at..end, Highlight::Key));
        at = end;
    }
    arguments(line, at, &mut spans);
    spans
}

fn word_end(line: &str, from: usize) -> usize {
    line[from..]
        .find(|c: char| c.is_whitespace() || c == '>')
        .map_or(line.len(), |end| from + end)
}

fn arguments(line: &str, mut at: usize, spans: &mut Vec<(Range<usize>, Highlight)>) {
    while at < line.len() {
        let rest = &line[at..];
        let Some(first) = rest.chars().next() else {
            break;
        };
        if first.is_whitespace() {
            at += first.len_utf8();
            continue;
        }
        if first == '"' || first == '\'' {
            let mut end = line.len();
            let mut escaped = false;
            for (offset, c) in rest.char_indices().skip(1) {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == first {
                    end = at + offset + 1;
                    break;
                }
            }
            spans.push((at..end, Highlight::String));
            at = end;
            continue;
        }
        if first == '>' {
            spans.push((at..at + 1, Highlight::Punctuation));
            at += 1;
            continue;
        }
        let mut end = at + rest.find(char::is_whitespace).unwrap_or(rest.len());
        // The `>` closing a section tag is not part of its last argument.
        if line[at..end].ends_with('>') && line[end..].trim().is_empty() && end - at > 1 {
            end -= 1;
        }
        let word = &line[at..end];
        if first == '[' && word.ends_with(']') {
            // Flags, as in `[L,R=301]`.
            spans.push((at..end, Highlight::Tag));
        } else if word.eq_ignore_ascii_case("on") || word.eq_ignore_ascii_case("off") {
            spans.push((at..end, Highlight::Boolean));
        } else if word.chars().all(|c| c.is_ascii_digit()) {
            spans.push((at..end, Highlight::Number));
        } else {
            variables(line, at, end.min(line.len()), spans);
        }
        at = end;
    }
}

/// `%{HTTP_HOST}`, `${NAME}` and back-references such as `$1` inside a word.
fn variables(line: &str, start: usize, end: usize, spans: &mut Vec<(Range<usize>, Highlight)>) {
    let bytes = line.as_bytes();
    let mut at = start;
    while at < end {
        let opens = matches!(bytes[at], b'%' | b'$') && bytes.get(at + 1) == Some(&b'{');
        if opens {
            let close = line[at..end].find('}').map_or(end, |close| at + close + 1);
            spans.push((at..close, Highlight::Variable));
            at = close;
        } else if matches!(bytes[at], b'%' | b'$')
            && bytes.get(at + 1).is_some_and(u8::is_ascii_digit)
        {
            spans.push((at..at + 2, Highlight::Variable));
            at += 2;
        } else {
            at += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(line: &str) -> Vec<(&str, Highlight)> {
        line_highlights(line)
            .into_iter()
            .map(|(range, highlight)| (&line[range], highlight))
            .collect()
    }

    #[test]
    fn reads_directives_sections_and_variables() {
        use Highlight::*;
        assert_eq!(
            kinds("RewriteRule ^(.*)$ https://%{HTTP_HOST}/$1 [L,R=301]"),
            [
                ("RewriteRule", Key),
                ("%{HTTP_HOST}", Variable),
                ("$1", Variable),
                ("[L,R=301]", Tag),
            ]
        );
        assert_eq!(
            kinds("  <IfModule mod_rewrite.c>"),
            [
                ("<", Punctuation),
                ("IfModule", Keyword),
                (">", Punctuation)
            ]
        );
        assert_eq!(
            kinds("</IfModule>"),
            [
                ("</", Punctuation),
                ("IfModule", Keyword),
                (">", Punctuation)
            ]
        );
        assert_eq!(
            kinds("Header set X-Frame-Options \"DENY\""),
            [("Header", Key), ("\"DENY\"", String)]
        );
        assert_eq!(
            kinds("RewriteEngine On"),
            [("RewriteEngine", Key), ("On", Boolean)]
        );
        assert_eq!(
            kinds("ErrorDocument 404 /missing.html"),
            [("ErrorDocument", Key), ("404", Number)]
        );
        assert_eq!(kinds("  # a note"), [("# a note", Comment)]);
        assert_eq!(kinds(""), []);
    }

    #[test]
    fn highlights_only_the_range_asked_for() {
        let text = Rope::from_str("# top\nRewriteEngine On\n");
        let spans = highlights(&text, 8..text.len_bytes());
        assert_eq!(spans[0], (8..19, Highlight::Key), "clipped to the range");
        assert_eq!(spans[1], (20..22, Highlight::Boolean));
    }
}
