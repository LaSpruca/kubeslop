//! The subset of JSONPath that Kubernetes allows in printer columns.

use serde_json::Value;

/// Everything `path` selects, such as `.status.conditions[?(@.type=="Ready")].status`.
pub fn select<'a>(value: &'a Value, path: &str) -> Vec<&'a Value> {
    let path = path
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .trim_start_matches('$');
    let mut current = vec![value];
    let mut rest = path;
    while !rest.is_empty() {
        if let Some(inside) = rest.strip_prefix('[') {
            let Some(end) = closing(inside) else {
                return Vec::new();
            };
            current = index(current, inside[..end].trim());
            rest = &inside[end + 1..];
        } else {
            rest = rest.trim_start_matches('.');
            let (name, after) = field(rest);
            current = match name.as_str() {
                "" => return current,
                "*" => current.into_iter().flat_map(children).collect(),
                name => current
                    .into_iter()
                    .filter_map(|value| value.get(name))
                    .collect(),
            };
            rest = after;
        }
    }
    current
}

pub fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// A field name, in which a backslash keeps the next character from ending it.
fn field(path: &str) -> (String, &str) {
    let mut name = String::new();
    let mut characters = path.char_indices();
    while let Some((at, character)) = characters.next() {
        match character {
            '\\' => name.extend(characters.next().map(|(_, escaped)| escaped)),
            '.' | '[' => return (name, &path[at..]),
            character => name.push(character),
        }
    }
    (name, "")
}

fn closing(text: &str) -> Option<usize> {
    let mut quote = None;
    for (at, character) in text.char_indices() {
        match (quote, character) {
            (Some(open), _) if open == character => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(character),
            (None, ']') => return Some(at),
            _ => {}
        }
    }
    None
}

fn children(value: &Value) -> Vec<&Value> {
    match value {
        Value::Array(items) => items.iter().collect(),
        Value::Object(fields) => fields.values().collect(),
        _ => Vec::new(),
    }
}

fn index<'a>(values: Vec<&'a Value>, inside: &str) -> Vec<&'a Value> {
    if inside == "*" {
        return values.into_iter().flat_map(children).collect();
    }
    if let Some(condition) = inside
        .strip_prefix("?(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return values
            .into_iter()
            .flat_map(children)
            .filter(|value| matches(value, condition))
            .collect();
    }
    if inside.starts_with(['\'', '"']) {
        let name = inside.trim_matches(['\'', '"']);
        return values
            .into_iter()
            .filter_map(|value| value.get(name))
            .collect();
    }
    let Ok(position) = inside.parse::<i64>() else {
        return Vec::new();
    };
    values
        .into_iter()
        .filter_map(|value| {
            let items = value.as_array()?;
            let position = match position {
                0.. => position as usize,
                _ => items.len().checked_sub(position.unsigned_abs() as usize)?,
            };
            items.get(position)
        })
        .collect()
}

fn matches(value: &Value, condition: &str) -> bool {
    for (operator, wanted) in [("==", true), ("!=", false)] {
        if let Some((path, expected)) = condition.split_once(operator) {
            let path = path.trim().trim_start_matches('@');
            let expected = expected.trim().trim_matches(['"', '\'']);
            let found = select(value, path)
                .first()
                .is_some_and(|found| text(found) == expected);
            return found == wanted;
        }
    }
    !select(value, condition.trim().trim_start_matches('@')).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn selects_what_kubectl_would() {
        let object = json!({
            "metadata": {"annotations": {"example.com/team": "shop"}},
            "spec": {"hosts": ["a", "b"], "replicas": 3},
            "status": {"conditions": [
                {"type": "Synced", "status": "False"},
                {"type": "Ready", "status": "True"}
            ]}
        });
        let find = |path: &str| {
            select(&object, path)
                .into_iter()
                .map(text)
                .collect::<Vec<_>>()
        };
        assert_eq!(find(".spec.replicas"), ["3"]);
        assert_eq!(
            find(".status.conditions[?(@.type==\"Ready\")].status"),
            ["True"]
        );
        assert_eq!(
            find(".status.conditions[?(@.type=='Synced')].status"),
            ["False"]
        );
        assert_eq!(find(".spec.hosts[*]"), ["a", "b"]);
        assert_eq!(find(".spec.hosts[-1]"), ["b"]);
        assert_eq!(find(r".metadata.annotations.example\.com/team"), ["shop"]);
        assert_eq!(find(".metadata.annotations['example.com/team']"), ["shop"]);
        assert_eq!(find(".spec.missing.deeper"), Vec::<String>::new());
        assert_eq!(find(".spec.hosts["), Vec::<String>::new());
    }
}
