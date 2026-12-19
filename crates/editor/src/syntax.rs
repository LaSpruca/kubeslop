//! Keeps a syntax tree in step with the buffer.

use std::{ops::Range, sync::LazyLock};

use ropey::Rope;
use tree_sitter::{
    InputEdit, Node, ParseOptions, Parser, Query, QueryCursor, StreamingIterator as _,
    TextProvider, Tree,
};

use crate::{
    Language,
    buffer::{Edit, Point},
};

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
    Keyword,
    Function,
    Variable,
    Punctuation,
}

/// Each language's highlight query, compiled once, in the order of [`Language::ALL`].
static QUERIES: LazyLock<Vec<Option<(Query, Vec<Highlight>)>>> = LazyLock::new(|| {
    Language::ALL
        .iter()
        .map(|language| {
            let grammar = language.grammar()?;
            let query = Query::new(&grammar, language.highlights())
                .inspect_err(|error| {
                    log::error!("invalid {} highlight query: {error}", language.name())
                })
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
                    "keyword" => Highlight::Keyword,
                    "function" => Highlight::Function,
                    "variable" => Highlight::Variable,
                    _ => Highlight::Punctuation,
                })
                .collect();
            Some((query, highlights))
        })
        .collect()
});

#[derive(Clone, Default)]
pub struct Syntax {
    language: Language,
    tree: Option<Tree>,
}

impl Syntax {
    pub fn new(language: Language) -> Self {
        Self {
            language,
            tree: None,
        }
    }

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
        let Some(grammar) = self.language.grammar() else {
            return self.clone();
        };
        let mut parser = Parser::new();
        if let Err(error) = parser.set_language(&grammar) {
            log::error!(
                "could not load the {} grammar: {error}",
                self.language.name()
            );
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
        Self {
            language: self.language,
            tree,
        }
    }

    /// Highlights overlapping `range`, in order and without overlaps.
    pub fn highlights(&self, text: &Rope, range: Range<usize>) -> Vec<(Range<usize>, Highlight)> {
        if self.language == Language::Apache {
            return crate::apache::highlights(text, range);
        }
        let query = QUERIES.get(self.language.index()).and_then(Option::as_ref);
        let (Some(tree), Some((query, names))) = (&self.tree, query) else {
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
    fn every_language_has_a_working_query() {
        for language in Language::ALL {
            let compiled = QUERIES[language.index()].is_some();
            assert_eq!(compiled, language.grammar().is_some(), "{language:?}");
        }
    }

    #[test]
    fn highlights_other_languages() {
        let check = |language: Language, text: &str, expected: &[(&str, Highlight)]| {
            let text = Rope::from_str(text);
            let syntax = Syntax::new(language).parse(&text);
            for (needle, highlight) in expected {
                assert_eq!(
                    highlight_at(&syntax, &text, needle),
                    Some(*highlight),
                    "{needle:?} in {language:?}"
                );
            }
        };
        check(
            Language::Json,
            "{\"enabled\": true, \"count\": 3, \"name\": \"web\"}",
            &[
                ("enabled", Highlight::Key),
                ("true", Highlight::Boolean),
                ("3", Highlight::Number),
                ("web", Highlight::String),
            ],
        );
        check(
            Language::Toml,
            "# top\n[server]\nport = 8080\nname = \"web\"\n",
            &[
                ("# top", Highlight::Comment),
                ("server", Highlight::Tag),
                ("port", Highlight::Key),
                ("8080", Highlight::Number),
                ("web", Highlight::String),
            ],
        );
        check(
            Language::Ini,
            "; note\n[db]\nhost = example\n",
            &[
                ("; note", Highlight::Comment),
                ("db", Highlight::Tag),
                ("host", Highlight::Key),
                ("example", Highlight::String),
            ],
        );
        check(
            Language::Properties,
            "# note\nserver.port=8080\n",
            &[("# note", Highlight::Comment), ("server", Highlight::Key)],
        );
        check(
            Language::Nginx,
            "# note\nserver {\n    listen 80;\n    location / {\n        proxy_pass http://app;\n    }\n}\n",
            &[
                ("# note", Highlight::Comment),
                ("listen", Highlight::Key),
                ("location", Highlight::Keyword),
            ],
        );
        check(
            Language::Shell,
            "#!/bin/sh\nset -e\nif [ -n \"$HOME\" ]; then\n  echo \"hi $USER\"\nfi\n",
            &[
                ("#!/bin/sh", Highlight::Comment),
                ("set", Highlight::Function),
                ("-e", Highlight::Tag),
                ("if", Highlight::Keyword),
                ("echo", Highlight::Function),
                ("hi", Highlight::String),
                ("$USER", Highlight::Variable),
                ("fi", Highlight::Keyword),
            ],
        );
        check(
            Language::Php,
            "<?php\n// note\nreturn ['debug' => false, 'port' => 8080];\nfunction greet($name) { echo strtoupper($name); }\n",
            &[
                ("<?php", Highlight::Tag),
                ("// note", Highlight::Comment),
                ("return", Highlight::Keyword),
                ("'debug'", Highlight::Key),
                ("false", Highlight::Boolean),
                ("8080", Highlight::Number),
                ("greet", Highlight::Function),
                ("$name", Highlight::Variable),
                ("strtoupper", Highlight::Function),
            ],
        );
        check(
            Language::Apache,
            "RewriteEngine On\n",
            &[
                ("RewriteEngine", Highlight::Key),
                ("On", Highlight::Boolean),
            ],
        );
        let text = Rope::from_str("anything: at all");
        assert!(
            Syntax::new(Language::PlainText)
                .parse(&text)
                .highlights(&text, 0..5)
                .is_empty()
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
