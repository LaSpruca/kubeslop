//! The keys of a ConfigMap or Secret as text to edit, rather than as they are stored: Secrets
//! keep their values in base64, and ConfigMaps keep bytes that aren't text apart.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataValue {
    Text(String),
    /// Bytes that aren't UTF-8, kept as the cluster stores them since they can't be edited here.
    Binary {
        encoded: String,
        size: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataEntry {
    pub key: String,
    pub value: DataValue,
}

/// The keys of the object in `manifest`, in the order they are written.
pub fn read(manifest: &str, secret: bool) -> Result<Vec<DataEntry>, String> {
    let object: Value = serde_yaml::from_str(manifest).map_err(|error| error.to_string())?;
    let mut entries = Vec::new();
    let fields = |name: &str| {
        object[name]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_string()))
    };
    for (key, value) in fields("data") {
        let value = if secret {
            decode(&value)?
        } else {
            DataValue::Text(value)
        };
        entries.push(DataEntry { key, value });
    }
    for (key, value) in fields("binaryData") {
        let value = decode(&value)?;
        entries.push(DataEntry { key, value });
    }
    // Only ever seen in a manifest that hasn't been applied yet: the cluster moves it to `data`.
    for (key, value) in fields("stringData") {
        entries.retain(|entry| entry.key != key);
        let value = DataValue::Text(value);
        entries.push(DataEntry { key, value });
    }
    Ok(entries)
}

/// `manifest` with its keys replaced by `entries`. Everything else stays as it was.
pub fn write(manifest: &str, secret: bool, entries: &[DataEntry]) -> Result<String, String> {
    let mut object: Value = serde_yaml::from_str(manifest).map_err(|error| error.to_string())?;
    let fields = object
        .as_object_mut()
        .ok_or("The manifest must be a set of fields")?;
    let mut data = Map::new();
    let mut binary = Map::new();
    for entry in entries {
        let (map, value) = match &entry.value {
            DataValue::Text(text) if secret => (&mut data, STANDARD.encode(text)),
            DataValue::Text(text) => (&mut data, text.clone()),
            DataValue::Binary { encoded, .. } if secret => (&mut data, encoded.clone()),
            DataValue::Binary { encoded, .. } => (&mut binary, encoded.clone()),
        };
        map.insert(entry.key.clone(), Value::String(value));
    }
    fields.remove("stringData");
    for (name, map) in [("data", data), ("binaryData", binary)] {
        if map.is_empty() {
            fields.shift_remove(name);
        } else {
            // In place, so the field doesn't move to the end.
            fields.insert(name.into(), Value::Object(map));
        }
    }
    serde_yaml::to_string(&object).map_err(|error| error.to_string())
}

fn decode(encoded: &str) -> Result<DataValue, String> {
    let bytes = STANDARD
        .decode(encoded.trim())
        .map_err(|error| format!("A value isn't valid base64: {error}"))?;
    let size = bytes.len();
    Ok(match String::from_utf8(bytes) {
        Ok(text) => DataValue::Text(text),
        Err(_) => DataValue::Binary {
            encoded: encoded.to_string(),
            size,
        },
    })
}

/// What is wrong with a key's name, if anything. Kubernetes allows letters, digits, `-`, `_` and
/// `.`, up to 253 characters.
pub fn key_problem(key: &str) -> Option<&'static str> {
    if key.is_empty() {
        Some("The key needs a name")
    } else if key.len() > 253 {
        Some("The name is longer than 253 characters")
    } else if key == "." || key == ".." {
        Some("The name can't be `.` or `..`")
    } else if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        Some("Use only letters, digits, `-`, `_` and `.`")
    } else {
        None
    }
}

/// A size as people say it.
pub fn size_text(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(key: &str, value: &str) -> DataEntry {
        DataEntry {
            key: key.into(),
            value: DataValue::Text(value.into()),
        }
    }

    #[test]
    fn reads_and_writes_secrets_as_text() {
        let manifest = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: a\ndata:\n  password: aHVudGVyMg==\n  blob: /w==\ntype: Opaque\n";
        let entries = read(manifest, true).unwrap();
        assert_eq!(entries[0], text("password", "hunter2"));
        assert_eq!(
            entries[1].value,
            DataValue::Binary {
                encoded: "/w==".into(),
                size: 1
            }
        );

        let mut changed = entries.clone();
        changed[0] = text("password", "correct horse\n");
        changed.push(text("user", "admin"));
        let written = write(manifest, true, &changed).unwrap();
        let object: Value = serde_yaml::from_str(&written).unwrap();
        assert_eq!(object["data"]["password"], "Y29ycmVjdCBob3JzZQo=");
        assert_eq!(object["data"]["blob"], "/w==");
        assert_eq!(object["data"]["user"], "YWRtaW4=");
        assert_eq!(object["type"], "Opaque");
        assert_eq!(read(&written, true).unwrap(), changed);
        // `data` stays where it was rather than moving to the end.
        assert!(written.find("data:") < written.find("type:"));
    }

    #[test]
    fn reads_and_writes_config_maps() {
        let manifest = "kind: ConfigMap\ndata:\n  run.sh: |\n    echo hi\n  port: '8080'\nbinaryData:\n  logo: iVBORw0KGgo=\n";
        let entries = read(manifest, false).unwrap();
        assert_eq!(entries[0], text("run.sh", "echo hi\n"));
        assert_eq!(entries[1], text("port", "8080"));
        assert!(matches!(
            entries[2].value,
            DataValue::Binary { size: 8, .. }
        ));

        let written = write(manifest, false, &entries[1..]).unwrap();
        let object: Value = serde_yaml::from_str(&written).unwrap();
        assert_eq!(object["data"], serde_json::json!({"port": "8080"}));
        assert_eq!(object["binaryData"]["logo"], "iVBORw0KGgo=");

        let written = write(manifest, false, &[]).unwrap();
        let object: Value = serde_yaml::from_str(&written).unwrap();
        assert!(object.get("data").is_none() && object.get("binaryData").is_none());
    }

    #[test]
    fn checks_key_names() {
        assert_eq!(key_problem("app.properties"), None);
        assert_eq!(key_problem("TLS_CERT-2"), None);
        assert!(key_problem("").is_some());
        assert!(key_problem("..").is_some());
        assert!(key_problem("a/b").is_some());
        assert!(key_problem("with space").is_some());
    }
}
