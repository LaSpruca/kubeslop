//! Keeps a YAML syntax tree in step with the buffer.

use std::{ops::Range, sync::LazyLock};

use ropey::Rope;
use tree_sitter::{
    InputEdit, Language, Node, ParseOptions, Parser, Query, QueryCursor, StreamingIterator as _,
    TextProvider, Tree,
};

use crate::buffer::{Edit, Point};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Highlight {
    Key,
    String,
    Number,
    Boolean,
    Null,
    Comment,
    Anchor,
    Tag,
    Punctuation,
}

static LANGUAGE: LazyLock<Language> = LazyLock::new(|| tree_sitter_yaml::LANGUAGE.into());

/// Later patterns win, so keys come last: they are also strings, numbers or booleans.
const HIGHLIGHTS: &str = r#"
[(double_quote_scalar) (single_quote_scalar) (block_scalar) (string_scalar)] @string
[(integer_scalar) (float_scalar)] @number
(boolean_scalar) @boolean
(null_scalar) @null
(comment) @comment
[(anchor_name) (alias_name)] @anchor
[(tag) (yaml_directive) (tag_directive) (reserved_directive)] @tag
["," "-" ":" ">" "?" "|" "[" "]" "{" "}" "*" "&" "---" "..."] @punctuation
(block_mapping_pair key: (_) @key)
(flow_pair key: (_) @key)
"#;

static QUERY: LazyLock<Option<(Query, Vec<Highlight>)>> = LazyLock::new(|| {
    let query = Query::new(&LANGUAGE, HIGHLIGHTS)
        .inspect_err(|error| log::error!("invalid highlight query: {error}"))
        .ok()?;
    let highlights = query
        .capture_names()
        .iter()
        .map(|name| match *name {
            "string" => Highlight::String,
            "number" => Highlight::Number,
            "boolean" => Highlight::Boolean,
            "null" => Highlight::Null,
            "comment" => Highlight::Comment,
            "anchor" => Highlight::Anchor,
            "tag" => Highlight::Tag,
            "key" => Highlight::Key,
            _ => Highlight::Punctuation,
        })
        .collect();
    Some((query, highlights))
});

#[derive(Clone, Default)]
pub struct Syntax {
    tree: Option<Tree>,
}

impl Syntax {
    /// Shifts the existing tree so that highlights stay in place until the next parse lands.
    pub fn interpolate(&mut self, edit: &Edit) {
        if let Some(tree) = &mut self.tree {
            tree.edit(&InputEdit {
                start_byte: edit.start,
                old_end_byte: edit.old_end,
                new_end_byte: edit.new_end,
                start_position: ts_point(edit.start_point),
                old_end_position: ts_point(edit.old_end_point),
                new_end_position: ts_point(edit.new_end_point),
            });
        }
    }

    /// Parses `text`, reusing whatever the interpolated tree still describes.
    pub fn parse(&self, text: &Rope) -> Self {
        let mut parser = Parser::new();
        if let Err(error) = parser.set_language(&LANGUAGE) {
            log::error!("could not load the YAML grammar: {error}");
            return self.clone();
        }
        let tree = parser.parse_with_options(
            &mut |offset, _| {
                if offset >= text.len_bytes() {
                    return &[] as &[u8];
                }
                let (chunk, start, _, _) = text.chunk_at_byte(offset);
                &chunk.as_bytes()[offset - start..]
            },
            self.tree.as_ref(),
            None::<ParseOptions>,
        );
        Self { tree }
    }

    /// Highlights overlapping `range`, in order and without overlaps.
    pub fn highlights(&self, text: &Rope, range: Range<usize>) -> Vec<(Range<usize>, Highlight)> {
        let (Some(tree), Some((query, names))) = (&self.tree, &*QUERY) else {
            return Vec::new();
        };
        let mut cursor = QueryCursor::new();
        cursor.set_byte_range(range.clone());
        let mut captures = Vec::new();
        let mut matches = cursor.matches(query, tree.root_node(), RopeText(text));
        while let Some(found) = matches.next() {
            for capture in found.captures() {
                let node = capture.node.byte_range();
                let clipped = node.start.max(range.start)..node.end.min(range.end);
                if !clipped.is_empty() {
                    let highlight = names[capture.index as usize];
                    captures.push((found.pattern_index, clipped, highlight));
                }
            }
        }
        captures.sort_by_key(|(pattern, range, _)| (*pattern, range.start));
        let mut painted: Vec<Option<Highlight>> = vec![None; range.len()];
        for (_, span, highlight) in captures {
            painted[span.start - range.start..span.end - range.start].fill(Some(highlight));
        }
        let mut result: Vec<(Range<usize>, Highlight)> = Vec::new();
        for (index, highlight) in painted.into_iter().enumerate() {
            let offset = range.start + index;
            let Some(highlight) = highlight else { continue };
            match result.last_mut() {
                Some((last, kind)) if last.end == offset && *kind == highlight => last.end += 1,
                _ => result.push((offset..offset + 1, highlight)),
            }
        }
        result
    }
}

fn ts_point(point: Point) -> tree_sitter::Point {
    tree_sitter::Point::new(point.row, point.column)
}

struct RopeText<'a>(&'a Rope);

impl<'a> TextProvider<&'a [u8]> for RopeText<'a> {
    type I = Box<dyn Iterator<Item = &'a [u8]> + 'a>;

    fn text(&mut self, node: Node) -> Self::I {
        match self.0.get_byte_slice(node.byte_range()) {
            Some(slice) => Box::new(slice.chunks().map(str::as_bytes)),
            None => Box::new(std::iter::empty()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{Buffer, Selection};

    fn highlight_at(syntax: &Syntax, text: &Rope, needle: &str) -> Option<Highlight> {
        let offset = text.to_string().find(needle).unwrap();
        syntax
            .highlights(text, 0..text.len_bytes())
            .into_iter()
            .find(|(range, _)| range.contains(&offset))
            .map(|(_, highlight)| highlight)
    }

    #[test]
    fn highlights_kubernetes_yaml() {
        let text = Rope::from_str(
            "# note\nspec:\n  replicas: 3\n  paused: false\n  443: \"port\"\n  image: nginx:1.2\n  script: |\n    echo hi\n",
        );
        let syntax = Syntax::default().parse(&text);
        assert_eq!(
            highlight_at(&syntax, &text, "# note"),
            Some(Highlight::Comment)
        );
        assert_eq!(highlight_at(&syntax, &text, "spec"), Some(Highlight::Key));
        assert_eq!(highlight_at(&syntax, &text, "3\n"), Some(Highlight::Number));
        assert_eq!(
            highlight_at(&syntax, &text, "false"),
            Some(Highlight::Boolean)
        );
        assert_eq!(highlight_at(&syntax, &text, "443"), Some(Highlight::Key));
        assert_eq!(
            highlight_at(&syntax, &text, "nginx"),
            Some(Highlight::String)
        );
        assert_eq!(
            highlight_at(&syntax, &text, "echo"),
            Some(Highlight::String)
        );
    }

    #[test]
    fn incremental_parse_matches_a_fresh_one() {
        let mut buffer = Buffer::new("metadata:\n  name: web\nspec:\n  replicas: 2\n");
        let mut syntax = Syntax::default().parse(buffer.text());
        for (range, text) in [(16..16, "x: 1\n  "), (0..0, "# top\n"), (30..34, "true")] {
            let caret = Selection::default();
            let edit = buffer.edit(range, text, caret, caret, false);
            syntax.interpolate(&edit);
            syntax = syntax.parse(buffer.text());
            let fresh = Syntax::default().parse(buffer.text());
            let all = 0..buffer.len();
            assert_eq!(
                syntax.highlights(buffer.text(), all.clone()),
                fresh.highlights(buffer.text(), all)
            );
        }
    }
}
