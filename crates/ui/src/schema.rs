//! What a cluster's JSON schema says about a manifest: completions, documentation, mistakes.
//!
//! Positions come from a line scanner rather than a YAML parser, because a manifest is mostly
//! looked at while it is half typed and a parser has nothing to say about those.

use std::{
    collections::{HashMap, HashSet},
    ops::{Range, RangeInclusive},
    rc::Rc,
    sync::Arc,
};

use editor::{Assist, Completion, Diagnostic, Hover, Severity};
use gpui::{App, Task};
use ropey::Rope;
use serde_json::Value;

use crate::picker::score;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    Key(String),
    Item(usize),
}

#[derive(Debug)]
struct Node {
    path: Vec<Step>,
    /// Empty for a plain list item.
    key: Range<usize>,
    value: Range<usize>,
}

enum Frame {
    Mapping { indent: usize, key: String },
    Sequence { indent: usize, index: usize },
}

impl Frame {
    fn indent(&self) -> usize {
        match self {
            Self::Mapping { indent, .. } | Self::Sequence { indent, .. } => *indent,
        }
    }
}

#[derive(Default)]
struct Scanner {
    frames: Vec<Frame>,
    nodes: Vec<Node>,
    problems: Vec<Diagnostic>,
    /// The indentation of the key whose block text is being skipped.
    block: Option<usize>,
    /// The indentation of the last key or item with a plain value, which may span lines.
    plain: Option<usize>,
    /// Brackets or quotes still open from an earlier line.
    open: Option<Flow>,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Flow {
    depth: usize,
    quote: Option<char>,
}

impl Flow {
    fn is_open(self) -> bool {
        self.depth > 0 || self.quote.is_some()
    }

    fn scan(mut self, text: &str) -> Self {
        let mut characters = text.chars().peekable();
        while let Some(character) = characters.next() {
            match (self.quote, character) {
                (Some('"'), '\\') => {
                    characters.next();
                }
                (Some('\''), '\'') if characters.peek() == Some(&'\'') => {
                    characters.next();
                }
                (Some(quote), _) if quote == character => self.quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => self.quote = Some(character),
                (None, '[' | '{') => self.depth += 1,
                (None, ']' | '}') => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
        }
        self
    }
}

impl Scanner {
    fn path(&self) -> Vec<Step> {
        self.frames
            .iter()
            .map(|frame| match frame {
                Frame::Mapping { key, .. } => Step::Key(key.clone()),
                Frame::Sequence { index, .. } => Step::Item(*index),
            })
            .collect()
    }

    fn enter_item(&mut self, at: usize) {
        while self.frames.last().is_some_and(|frame| frame.indent() > at) {
            self.frames.pop();
        }
        match self.frames.last_mut() {
            Some(Frame::Sequence { indent, index }) if *indent == at => *index += 1,
            _ => self.frames.push(Frame::Sequence {
                indent: at,
                index: 0,
            }),
        }
    }

    fn enter_key(&mut self, at: usize, name: &str) {
        while self.frames.last().is_some_and(|frame| {
            frame.indent() > at || matches!(frame, Frame::Sequence { indent, .. } if *indent == at)
        }) {
            self.frames.pop();
        }
        match self.frames.last_mut() {
            Some(Frame::Mapping { indent, key }) if *indent == at => *key = name.to_string(),
            _ => self.frames.push(Frame::Mapping {
                indent: at,
                key: name.to_string(),
            }),
        }
    }

    /// Consumes `- ` markers, returning where the rest of the line starts.
    fn enter_items(&mut self, line: &str, mut at: usize) -> usize {
        while line[at..].starts_with("- ") || &line[at..] == "-" {
            self.enter_item(at);
            at += 1;
            at += line[at..].len() - line[at..].trim_start_matches(' ').len();
        }
        at
    }

    fn line(&mut self, line: &str, offset: usize) {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let content = line.trim();
        if let Some(block) = self.block {
            if content.is_empty() || indent > block {
                return;
            }
            self.block = None;
        }
        if let Some(open) = self.open {
            let open = open.scan(content);
            self.open = open.is_open().then_some(open);
            return;
        }
        if content.is_empty() || content.starts_with('#') || content.starts_with('%') {
            return;
        }
        if content == "---" || content == "..." {
            self.frames.clear();
            return;
        }
        let trimmed = line.trim_end();
        let start = self.enter_items(trimmed, indent);
        let is_item = start > indent;
        let rest = &trimmed[start..];
        let value = match split_key(rest) {
            Some((name, key, value)) => {
                self.enter_key(start, name);
                let value = strip_comment(rest, value);
                self.nodes.push(Node {
                    path: self.path(),
                    key: offset + start + key.start..offset + start + key.end,
                    value: offset + start + value.start..offset + start + value.end,
                });
                value
            }
            None if is_item => {
                let value = strip_comment(rest, 0..rest.len());
                self.nodes.push(Node {
                    path: self.path(),
                    key: 0..0,
                    value: offset + start + value.start..offset + start + value.end,
                });
                value
            }
            None if self.plain.is_some_and(|plain| indent > plain) => return,
            None => {
                self.problems.push(Diagnostic {
                    range: offset + start..offset + trimmed.len(),
                    severity: Severity::Error,
                    message: "Expected `key: value` or a list item".into(),
                });
                return;
            }
        };
        let text = &rest[value];
        let owner = if is_item && split_key(rest).is_none() {
            indent
        } else {
            start
        };
        self.plain = None;
        match text.chars().next() {
            Some('|' | '>') => self.block = Some(owner),
            Some('[' | '{' | '"' | '\'') => {
                let open = Flow::default().scan(text);
                self.open = open.is_open().then_some(open);
            }
            Some(_) => self.plain = Some(owner),
            None => {}
        }
    }

    fn scan(text: &str) -> Self {
        let mut scanner = Self::default();
        let mut offset = 0;
        for line in text.split('\n') {
            scanner.line(line, offset);
            offset += line.len() + 1;
        }
        scanner
    }
}

/// Splits `key: value`, returning the key's name and where both are.
fn split_key(text: &str) -> Option<(&str, Range<usize>, Range<usize>)> {
    let quote = text
        .chars()
        .next()
        .filter(|first| matches!(first, '"' | '\''));
    let end = match quote {
        Some(quote) => 1 + text[1..].find(quote)? + 1,
        None => {
            if text.starts_with(['[', '{', '&', '*', '#', '|', '>']) {
                return None;
            }
            text.match_indices(':')
                .map(|(index, _)| index)
                .find(|index| matches!(text.as_bytes().get(index + 1), None | Some(b' ')))?
        }
    };
    let after = text[end..].trim_start_matches(' ');
    if !after.starts_with(':') || !matches!(after.as_bytes().get(1), None | Some(b' ')) {
        return None;
    }
    let colon = text.len() - after.len();
    let name = if quote.is_some() {
        &text[1..end - 1]
    } else {
        &text[..end]
    };
    let rest = &text[colon + 1..];
    let start = colon + 1 + (rest.len() - rest.trim_start().len());
    Some((name, 0..end, start..text.len().max(start)))
}

fn strip_comment(text: &str, range: Range<usize>) -> Range<usize> {
    let value = &text[range.clone()];
    if value.starts_with('#') {
        return range.start..range.start;
    }
    if value.starts_with(['"', '\'']) {
        return range;
    }
    match value.find(" #") {
        Some(index) => range.start..range.start + value[..index].trim_end().len(),
        None => range,
    }
}

pub struct Schema {
    root: Arc<Value>,
}

/// What the schema says about a place in the document.
enum Found<'a> {
    Schema(&'a Value),
    /// The place belongs to a mapping that has no such field.
    Missing,
    /// The schema leaves this part open, or doesn't describe it.
    Open,
}

impl Schema {
    pub fn new(root: Arc<Value>) -> Self {
        Self { root }
    }

    /// Knows nothing about any field, so it only suggests keys the document already uses.
    pub fn empty() -> Self {
        Self::new(Arc::new(Value::Null))
    }

    /// Follows references. Kubernetes wraps most of them in an `allOf` to attach a description.
    fn resolve<'a>(&'a self, mut schema: &'a Value) -> &'a Value {
        // Bounded, so a schema that refers to itself can't hang the editor.
        for _ in 0..8 {
            let reference = schema["$ref"]
                .as_str()
                .or_else(|| schema["allOf"][0]["$ref"].as_str());
            let Some(target) = reference
                .and_then(|reference| reference.strip_prefix('#'))
                .and_then(|pointer| self.root.pointer(pointer))
            else {
                break;
            };
            schema = target;
        }
        schema
    }

    fn step<'a>(&'a self, schema: &'a Value, step: &Step) -> Found<'a> {
        let schema = self.resolve(schema);
        let next = match step {
            Step::Item(_) => schema.get("items"),
            Step::Key(key) => match schema["properties"].get(key) {
                Some(property) => Some(property),
                None => match schema.get("additionalProperties") {
                    Some(Value::Bool(_)) | None => {
                        let closed = schema["properties"].is_object()
                            && schema["additionalProperties"] != Value::Bool(true)
                            && !is_open(schema);
                        return if closed { Found::Missing } else { Found::Open };
                    }
                    additional => additional,
                },
            },
        };
        next.map_or(Found::Open, Found::Schema)
    }

    fn at(&self, path: &[Step]) -> Found<'_> {
        let mut schema = &*self.root;
        for step in path {
            match self.step(schema, step) {
                Found::Schema(next) => schema = next,
                other => return other,
            }
        }
        Found::Schema(schema)
    }

    pub fn diagnostics(&self, text: &str) -> Vec<Diagnostic> {
        let scanner = Scanner::scan(text);
        let mut problems = scanner.problems;
        let mut mappings: HashMap<&[Step], Vec<(&str, &Node)>> = HashMap::new();
        for node in &scanner.nodes {
            let mut report = |range: &Range<usize>, message: String| {
                problems.push(Diagnostic {
                    range: range.clone(),
                    severity: Severity::Error,
                    message: message.into(),
                })
            };
            if let Some((Step::Key(name), parent)) = node.path.split_last() {
                let siblings = mappings.entry(parent).or_default();
                if siblings.iter().any(|(sibling, _)| sibling == name) {
                    report(&node.key, format!("`{name}` is already set here"));
                }
                siblings.push((name, node));
                // Only the first unknown field on a path is the mistake.
                if let Found::Schema(parent) = self.at(parent)
                    && let Found::Missing = self.step(parent, &node.path[node.path.len() - 1])
                {
                    report(&node.key, format!("Unknown field `{name}`"));
                    continue;
                }
            }
            if let Found::Schema(schema) = self.at(&node.path)
                && let Some(problem) = self.check(schema, &text[node.value.clone()])
            {
                report(&node.value, problem);
            }
        }
        for (path, children) in &mappings {
            let Found::Schema(schema) = self.at(path) else {
                continue;
            };
            let required = self.resolve(schema)["required"].as_array();
            for name in required.into_iter().flatten().filter_map(Value::as_str) {
                if !children.iter().any(|(child, _)| *child == name) {
                    problems.push(Diagnostic {
                        range: children[0].1.key.clone(),
                        severity: Severity::Warning,
                        message: format!("`{name}` is required here").into(),
                    });
                }
            }
        }
        problems.sort_by_key(|problem| (problem.range.start, problem.range.end));
        problems
    }

    fn check(&self, schema: &Value, value: &str) -> Option<String> {
        let schema = self.resolve(schema);
        // Nothing, null, references and tags say too little to judge.
        if matches!(value, "" | "null" | "~") || value.starts_with(['&', '*', '!']) {
            return None;
        }
        let first = value.chars().next();
        let quoted = matches!(first, Some('"' | '\''));
        let block = matches!(first, Some('|' | '>'));
        let plain = !quoted && !block && !matches!(first, Some('[' | '{'));
        let is_bool = plain && matches!(value, "true" | "false");
        let is_integer = plain && value.parse::<i64>().is_ok();
        let is_number = plain && value.parse::<f64>().is_ok();
        if schema["x-kubernetes-int-or-string"] == Value::Bool(true) {
            return None;
        }
        let wrong = match schema["type"].as_str()? {
            "integer" => (!is_integer).then_some("Expected a whole number"),
            "number" => (!is_number).then_some("Expected a number"),
            "boolean" => (!is_bool).then_some("Expected `true` or `false`"),
            "string" if is_bool || is_number => {
                Some("Expected text. Put quotes around it to keep it as text")
            }
            "string" => (matches!(first, Some('[' | '{'))).then_some("Expected text"),
            "object" => (first != Some('{')).then_some("Expected a set of fields"),
            "array" => (first != Some('[')).then_some("Expected a list"),
            _ => None,
        };
        if let Some(wrong) = wrong {
            return Some(wrong.into());
        }
        let options: Vec<_> = schema["enum"]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let bare = if quoted {
            value.trim_matches(['"', '\''])
        } else {
            value
        };
        (!options.is_empty() && !options.contains(&bare))
            .then(|| format!("Expected one of {}", options.join(", ")))
    }

    fn describe(&self, schema: &Value) -> (String, String) {
        let resolved = self.resolve(schema);
        let kind = if resolved["x-kubernetes-int-or-string"] == Value::Bool(true) {
            "number or text".into()
        } else {
            match resolved["type"].as_str() {
                Some("array") => format!("list of {}", self.describe(&resolved["items"]).0),
                Some("object") if resolved["additionalProperties"].is_object() => "map".into(),
                Some("string") => "text".into(),
                Some(kind) => kind.into(),
                None => "any".into(),
            }
        };
        let text = schema["description"]
            .as_str()
            .or(resolved["description"].as_str());
        (kind, text.unwrap_or_default().into())
    }

    #[cfg(test)]
    pub fn complete(&self, text: &str, offset: usize, explicit: bool) -> Vec<Completion> {
        self.complete_with(text, offset, explicit, &|_| None)
    }

    /// Like [`Self::complete`], with values the schema can't know, such as the namespaces a
    /// cluster has, taken from `values` for the paths it answers.
    pub fn complete_with(
        &self,
        text: &str,
        offset: usize,
        explicit: bool,
        values: &dyn Fn(&[Step]) -> Option<KnownValues>,
    ) -> Vec<Completion> {
        let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
        let mut scanner = Scanner::default();
        let mut start = 0;
        for line in text[..line_start].split_terminator('\n') {
            scanner.line(line, start);
            start += line.len() + 1;
        }
        let before = &text[line_start..offset];
        let indent = before.len() - before.trim_start_matches(' ').len();
        let inside = scanner
            .block
            .is_some_and(|block| indent > block || before.trim().is_empty());
        if inside || scanner.open.is_some() || before.trim_start().starts_with('#') {
            return Vec::new();
        }
        let start = scanner.enter_items(before, indent);
        let typed = &before[start..];
        let mut options = Vec::new();

        if let Some((name, _, value)) = split_key(typed) {
            scanner.enter_key(start, name);
            let typed = &typed[value];
            let replace = offset - typed.len()..offset;
            // `key:` needs its space before a value.
            let lead = if before.ends_with(':') { " " } else { "" };
            if let Some(known) = values(&scanner.path()) {
                return known.complete(typed, replace, lead, explicit);
            }
            let Found::Schema(schema) = self.at(&scanner.path()) else {
                return Vec::new();
            };
            let resolved = self.resolve(schema);
            let values: Vec<&str> = match (resolved["enum"].as_array(), resolved["type"].as_str()) {
                (Some(values), _) => values.iter().filter_map(Value::as_str).collect(),
                (None, Some("boolean")) => vec!["true", "false"],
                _ => return Vec::new(),
            };
            for value in values {
                if let Some(rank) = rank(value, typed).filter(|_| value != typed) {
                    options.push((
                        rank,
                        Completion {
                            label: value.to_string().into(),
                            detail: "value".into(),
                            documentation: self.describe(schema).1.into(),
                            replace: replace.clone(),
                            insert: format!("{lead}{value}"),
                        },
                    ));
                }
            }
            options.sort_by_key(|option| std::cmp::Reverse(option.0));
            return options.into_iter().map(|option| option.1).collect();
        }

        if (typed.is_empty() && !explicit) || typed.contains(' ') {
            return Vec::new();
        }
        scanner.enter_key(start, "");
        let mut parent = scanner.path();
        parent.pop();
        let outline = Scanner::scan(text);
        let line_end = text[offset..]
            .find('\n')
            .map_or(text.len(), |index| offset + index);
        let line = line_start..=line_end;
        let taken: Vec<&str> = outline
            .nodes
            .iter()
            .filter(|node| !line.contains(&node.key.start))
            .filter_map(|node| match node.path.split_last() {
                Some((Step::Key(key), ancestors)) if ancestors == parent => Some(key.as_str()),
                _ => None,
            })
            .collect();
        let place = KeyPlace {
            typed,
            replace: offset - typed.len()..offset,
            // Renaming a key shouldn't add a second colon.
            has_value: text[offset..line_end].trim_start().starts_with(':'),
            inner: " ".repeat(start + 2),
        };
        let properties = match self.at(&parent) {
            Found::Schema(schema) => {
                let resolved = self.resolve(schema);
                match resolved["properties"].as_object() {
                    Some(properties) => properties,
                    // Text, numbers and lists have no keys to suggest.
                    None if !matches!(resolved["type"].as_str(), None | Some("object")) => {
                        return Vec::new();
                    }
                    None => return document_keys(&outline, &parent, line, &taken, &place),
                }
            }
            Found::Missing | Found::Open => {
                return document_keys(&outline, &parent, line, &taken, &place);
            }
        };
        for (name, property) in properties {
            if taken.contains(&name.as_str()) || name == typed {
                continue;
            }
            let Some(rank) = rank(name, typed) else {
                continue;
            };
            let (kind, documentation) = self.describe(property);
            let holds = match self.resolve(property)["type"].as_str() {
                Some("object") => Holds::Fields,
                Some("array") => Holds::List,
                _ => Holds::Value,
            };
            options.push((
                rank,
                Completion {
                    label: name.clone().into(),
                    detail: kind.into(),
                    documentation: documentation.into(),
                    replace: place.replace.clone(),
                    insert: place.insert(name, holds),
                },
            ));
        }
        options.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.label.cmp(&b.1.label)));
        options.into_iter().map(|option| option.1).collect()
    }

    pub fn hover(&self, text: &str, offset: usize) -> Option<Hover> {
        let scanner = Scanner::scan(text);
        let node = scanner
            .nodes
            .iter()
            .find(|node| node.key.contains(&offset))?;
        let Found::Schema(schema) = self.at(&node.path) else {
            return None;
        };
        let (kind, description) = self.describe(schema);
        let name = text[node.key.clone()].to_string();
        Some(Hover {
            range: node.key.clone(),
            title: format!("{name}: {kind}").into(),
            text: description.into(),
        })
    }
}

/// Where a key is being typed.
struct KeyPlace<'a> {
    typed: &'a str,
    replace: Range<usize>,
    has_value: bool,
    /// The indentation of anything inside the key.
    inner: String,
}

/// What a key holds, which decides what follows its name.
#[derive(Clone, Copy)]
enum Holds {
    Value,
    Fields,
    List,
}

impl KeyPlace<'_> {
    fn insert(&self, name: &str, holds: Holds) -> String {
        let inner = &self.inner;
        match holds {
            _ if self.has_value => name.to_string(),
            Holds::Value => format!("{name}: "),
            Holds::Fields => format!("{name}:\n{inner}"),
            Holds::List => format!("{name}:\n{inner}- "),
        }
    }
}

/// Keys written elsewhere in the document, for places the schema doesn't describe. Those from the
/// same kind of place come first: the same path apart from list positions, then a parent of the
/// same name, as with labels. Keys from anywhere else need to contain what was typed.
fn document_keys(
    outline: &Scanner,
    parent: &[Step],
    line: RangeInclusive<usize>,
    taken: &[&str],
    place: &KeyPlace,
) -> Vec<Completion> {
    let shape = |path: &[Step]| -> Vec<Step> {
        path.iter()
            .map(|step| match step {
                Step::Item(_) => Step::Item(0),
                key => key.clone(),
            })
            .collect()
    };
    let last_key = |path: &[Step]| {
        path.iter().rev().find_map(|step| match step {
            Step::Key(key) => Some(key.clone()),
            Step::Item(_) => None,
        })
    };
    let here = shape(parent);
    let here_name = last_key(parent);
    let mut options = Vec::new();
    for (index, node) in outline.nodes.iter().enumerate() {
        let Some((Step::Key(name), ancestors)) = node.path.split_last() else {
            continue;
        };
        if line.contains(&node.key.start)
            || name.is_empty()
            || name == place.typed
            || taken.contains(&name.as_str())
        {
            continue;
        }
        let closeness = if shape(ancestors) == here {
            2
        } else if here_name.is_some() && last_key(ancestors) == here_name {
            1
        } else {
            0
        };
        // A loose match on a key from somewhere unrelated is mostly noise.
        let contains = name.to_lowercase().contains(&place.typed.to_lowercase());
        if closeness == 0 && (place.typed.is_empty() || !contains) {
            continue;
        }
        let Some(rank) = rank(name, place.typed) else {
            continue;
        };
        // The line after a key shows what it holds.
        let holds = match outline
            .nodes
            .get(index + 1)
            .filter(|next| next.path.len() > node.path.len() && next.path.starts_with(&node.path))
            .map(|next| &next.path[node.path.len()])
        {
            Some(Step::Key(_)) => Holds::Fields,
            Some(Step::Item(_)) => Holds::List,
            None => Holds::Value,
        };
        options.push((
            closeness,
            rank,
            Completion {
                label: name.clone().into(),
                detail: "in this document".into(),
                documentation: "".into(),
                replace: place.replace.clone(),
                insert: place.insert(name, holds),
            },
        ));
    }
    options.sort_by(|a, b| {
        (b.0, b.1)
            .cmp(&(a.0, a.1))
            .then_with(|| a.2.label.cmp(&b.2.label))
    });
    let mut seen = HashSet::new();
    options
        .into_iter()
        .map(|option| option.2)
        .filter(|option| seen.insert(option.label.clone()))
        .collect()
}

fn rank(name: &str, typed: &str) -> Option<i32> {
    score(&name.to_lowercase(), &typed.to_lowercase())
}

fn is_open(schema: &Value) -> bool {
    schema["x-kubernetes-preserve-unknown-fields"] == Value::Bool(true)
        || schema["x-kubernetes-embedded-resource"] == Value::Bool(true)
}

/// Every mistake that can be found without a schema.
pub fn structural_problems(text: &str) -> Vec<Diagnostic> {
    Schema::empty().diagnostics(text)
}

/// Values for one place in a manifest that come from the cluster rather than the schema.
pub struct KnownValues {
    pub values: Vec<String>,
    /// What they are, shown beside each, as "namespace".
    pub detail: &'static str,
}

impl KnownValues {
    /// Suggestions for `typed`, to replace `replace`, each written after `lead`.
    pub fn complete(
        self,
        typed: &str,
        replace: Range<usize>,
        lead: &str,
        explicit: bool,
    ) -> Vec<Completion> {
        let typed = typed.trim_matches(['"', '\'']);
        let exact = self.values.iter().any(|value| value == typed);
        // A value typed out in full needs no list, unless the list is asked for to swap it.
        if exact && !explicit {
            return Vec::new();
        }
        let needle = if exact { "" } else { typed };
        let mut options: Vec<(i32, String)> = self
            .values
            .into_iter()
            .filter_map(|value| rank(&value, needle).map(|rank| (rank, value)))
            .collect();
        options.sort_by(|a, b| {
            (b.1 == typed)
                .cmp(&(a.1 == typed))
                .then(b.0.cmp(&a.0))
                .then_with(|| a.1.cmp(&b.1))
        });
        options
            .into_iter()
            .map(|(_, value)| Completion {
                label: value.clone().into(),
                detail: self.detail.into(),
                documentation: "".into(),
                replace: replace.clone(),
                insert: format!("{lead}{value}"),
            })
            .collect()
    }
}

/// Where the value at `path` is written, and what it says without quotes.
pub fn value_at(text: &str, path: &[Step]) -> Option<(Range<usize>, String)> {
    let scanner = Scanner::scan(text);
    let node = scanner.nodes.iter().find(|node| node.path == path)?;
    let value = text[node.value.clone()]
        .trim_matches(['"', '\''])
        .to_string();
    Some((node.value.clone(), value))
}

type ValueSource = Rc<dyn Fn(&[Step], &App) -> Option<KnownValues>>;

pub struct SchemaAssist {
    schema: Rc<Schema>,
    values: Option<ValueSource>,
}

impl SchemaAssist {
    pub fn new(schema: Rc<Schema>) -> Self {
        Self {
            schema,
            values: None,
        }
    }

    /// Takes the values for some paths from `values` rather than the schema.
    pub fn with_values(
        mut self,
        values: impl Fn(&[Step], &App) -> Option<KnownValues> + 'static,
    ) -> Self {
        self.values = Some(Rc::new(values));
        self
    }
}

impl Assist for SchemaAssist {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        explicit: bool,
        cx: &mut App,
    ) -> Task<Vec<Completion>> {
        let cx: &App = cx;
        let known = |path: &[Step]| self.values.as_ref().and_then(|values| values(path, cx));
        Task::ready(
            self.schema
                .complete_with(&text.to_string(), offset, explicit, &known),
        )
    }

    fn hover(&self, text: &Rope, offset: usize, _: &mut App) -> Option<Hover> {
        self.schema.hover(&text.to_string(), offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Schema {
        Schema::new(Arc::new(json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string"},
                "spec": {"allOf": [{"$ref": "#/components/schemas/Spec"}], "description": "What you want."}
            },
            "components": {"schemas": {"Spec": {"type": "object", "properties": {
                "replicas": {"type": "integer"},
                "paused": {"type": "boolean"},
                "labels": {"type": "object", "additionalProperties": {"type": "string"}},
                "containers": {"type": "array", "items": {"type": "object", "required": ["name"], "properties": {
                    "name": {"type": "string"},
                    "pullPolicy": {"type": "string", "enum": ["Always", "Never"]},
                    "args": {"type": "array", "items": {"type": "string"}}
                }}}
            }}}}
        })))
    }

    fn messages(text: &str) -> Vec<String> {
        schema()
            .diagnostics(text)
            .into_iter()
            .map(|problem| problem.message.to_string())
            .collect()
    }

    #[test]
    fn accepts_a_correct_manifest() {
        let text = "kind: Thing # why\nspec:\n  replicas: 2\n  labels:\n    a.b/c: \"1\"\n  containers:\n  - name: web\n    args:\n      - |\n        echo: hi\n      - --flag\n      - \"multi\n        line: text\"\n    pullPolicy: Always\n  - name: other\n  paused: true\n";
        assert_eq!(messages(text), Vec::<String>::new());
    }

    #[test]
    fn finds_mistakes() {
        assert_eq!(
            messages("spec:\n  replica: 2\n"),
            ["Unknown field `replica`"]
        );
        assert_eq!(
            messages("spec:\n  replicas: two\n"),
            ["Expected a whole number"]
        );
        assert_eq!(
            messages("spec:\n  labels:\n    on: true\n"),
            ["Expected text. Put quotes around it to keep it as text"]
        );
        assert_eq!(
            messages("spec:\n  paused: true\n  paused: false\n"),
            ["`paused` is already set here"]
        );
        assert_eq!(
            messages("spec:\n  containers:\n    - pullPolicy: Sometimes\n"),
            ["`name` is required here", "Expected one of Always, Never"]
        );
        assert_eq!(
            messages("spec:\n  oops\n"),
            ["Expected `key: value` or a list item"]
        );
    }

    fn labels(text: &str) -> Vec<String> {
        let offset = text.find('^').unwrap();
        schema()
            .complete(&text.replace('^', ""), offset, true)
            .into_iter()
            .map(|option| option.label.to_string())
            .collect()
    }

    #[test]
    fn completes_keys_and_values() {
        assert_eq!(labels("spec:\n  re^\n"), ["replicas"]);
        assert_eq!(
            labels("spec:\n  replicas: 1\n  ^\n"),
            ["containers", "labels", "paused"]
        );
        assert_eq!(
            labels("spec:\n  containers:\n    - name: a\n      pull^"),
            ["pullPolicy"]
        );
        assert_eq!(
            labels("spec:\n  containers:\n    - ^\n"),
            ["args", "name", "pullPolicy"]
        );
        assert_eq!(
            labels("spec:\n  containers:\n    - pullPolicy: ^\n"),
            ["Always", "Never"]
        );
        assert_eq!(
            labels("spec:\n  containers:\n    - args:\n        - |\n          re^"),
            Vec::<String>::new()
        );
    }

    fn document_labels(text: &str) -> Vec<(String, String)> {
        let offset = text.find('^').unwrap();
        Schema::empty()
            .complete(&text.replace('^', ""), offset, true)
            .into_iter()
            .map(|option| (option.label.to_string(), option.insert))
            .collect()
    }

    #[test]
    fn without_a_schema_suggests_keys_from_the_document() {
        let text = "metadata:\n  labels:\n    app: web\n    tier: front\nspec:\n  containers:\n  - name: web\n    ports:\n    - containerPort: 80\n    env:\n      a: 1\n  - na^\n";
        assert_eq!(
            document_labels(text),
            [("name".to_string(), "name: ".to_string())]
        );
        // The same place in another list item comes first, and keeps its shape.
        let text = "spec:\n  containers:\n  - name: web\n    ports:\n    - containerPort: 80\n    env:\n      a: 1\n  - name: db\n    ^\n";
        let labels = document_labels(text);
        assert_eq!(
            labels
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["env", "ports"]
        );
        assert_eq!(labels[0].1, "env:\n      ");
        assert_eq!(labels[1].1, "ports:\n      - ");
        // Labels written under one parent are offered under another of the same name.
        let text = "metadata:\n  labels:\n    app: web\nspec:\n  template:\n    metadata:\n      labels:\n        ^\n";
        assert_eq!(
            document_labels(text),
            [("app".to_string(), "app: ".to_string())]
        );
        // Keys from unrelated places only once something is typed.
        let text = "metadata:\n  name: a\nspec:\n  ^\n";
        assert!(document_labels(text).is_empty());
        let text = "metadata:\n  name: a\nspec:\n  na^\n";
        assert_eq!(document_labels(text)[0].0, "name");
    }

    #[test]
    fn a_schema_that_leaves_a_place_open_falls_back_to_the_document() {
        // `labels` is a map, so its keys come from the document; `replicas` is a number.
        let text = "metadata:\n  labels:\n    app: a\nspec:\n  labels:\n    ^\n";
        assert_eq!(labels(text), ["app"]);
        assert_eq!(
            labels("spec:\n  replicas:\n    re^\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn values_can_come_from_outside_the_schema() {
        let namespaces = |path: &[Step]| {
            (path == [Step::Key("metadata".into()), Step::Key("namespace".into())]).then(|| {
                KnownValues {
                    values: vec!["default".into(), "shop".into(), "kube-system".into()],
                    detail: "namespace",
                }
            })
        };
        let labels = |text: &str, explicit| {
            let offset = text.find('^').unwrap();
            schema()
                .complete_with(&text.replace('^', ""), offset, explicit, &namespaces)
                .into_iter()
                .map(|option| option.label.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(labels("metadata:\n  namespace: sh^\n", false), ["shop"]);
        assert_eq!(
            labels("metadata:\n  namespace: shop^\n", false),
            Vec::<String>::new()
        );
        // Asked for, the whole list, the one written first.
        assert_eq!(
            labels("metadata:\n  namespace: shop^\n", true),
            ["shop", "default", "kube-system"]
        );
        let options = schema().complete_with("metadata:\n  namespace:", 22, true, &namespaces);
        assert_eq!(options[0].insert, " default", "a space after the colon");
        // Elsewhere the schema still answers.
        assert_eq!(
            labels("spec:\n  containers:\n    - pullPolicy: ^\n", false),
            ["Always", "Never"]
        );

        let (range, value) = value_at(
            "metadata:\n  namespace: \"shop\"\n",
            &[Step::Key("metadata".into()), Step::Key("namespace".into())],
        )
        .unwrap();
        assert_eq!((range, value.as_str()), (23..29, "shop"));
    }

    #[test]
    fn inserting_a_key_leads_to_its_value() {
        let options = schema().complete("spec:\n  con", 11, false);
        assert_eq!(options[0].insert, "containers:\n    - ");
        assert_eq!(options[0].replace, 8..11);
    }

    #[test]
    fn explains_fields() {
        let hover = schema().hover("spec:\n  replicas: 1\n", 1).unwrap();
        assert_eq!(
            (&*hover.title, &*hover.text),
            ("spec: object", "What you want.")
        );
    }
}
