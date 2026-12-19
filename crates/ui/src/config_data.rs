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
    put(&mut object, secret, entries, false)?;
    serde_yaml::to_string(&object).map_err(|error| error.to_string())
}

/// Replaces the keys of `object` with `entries`. With `plain`, a Secret's text goes in
/// `stringData` as written, which reads better in a manifest that hasn't been sent yet; the
/// cluster encodes it into `data` when it stores it.
fn put(object: &mut Value, secret: bool, entries: &[DataEntry], plain: bool) -> Result<(), String> {
    let fields = object
        .as_object_mut()
        .ok_or("The manifest must be a set of fields")?;
    let mut data = Map::new();
    let mut binary = Map::new();
    let mut strings = Map::new();
    for entry in entries {
        let (map, value) = match &entry.value {
            DataValue::Text(text) if secret && plain => (&mut strings, text.clone()),
            DataValue::Text(text) if secret => (&mut data, STANDARD.encode(text)),
            DataValue::Text(text) => (&mut data, text.clone()),
            DataValue::Binary { encoded, .. } if secret => (&mut data, encoded.clone()),
            DataValue::Binary { encoded, .. } => (&mut binary, encoded.clone()),
        };
        map.insert(entry.key.clone(), Value::String(value));
    }
    for (name, map) in [
        ("data", data),
        ("binaryData", binary),
        ("stringData", strings),
    ] {
        if map.is_empty() {
            fields.shift_remove(name);
        } else {
            // In place, so the field doesn't move to the end.
            fields.insert(name.into(), Value::Object(map));
        }
    }
    Ok(())
}

/// The types of Secret people usually make, with the keys each one expects.
pub const SECRET_TYPES: &[(&str, &[&str])] = &[
    ("Opaque", &[]),
    ("kubernetes.io/basic-auth", &["username", "password"]),
    ("kubernetes.io/ssh-auth", &["ssh-privatekey"]),
    ("kubernetes.io/tls", &["tls.crt", "tls.key"]),
    ("kubernetes.io/dockerconfigjson", &[".dockerconfigjson"]),
];

/// What a form shows of a new ConfigMap or Secret.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigForm {
    pub name: String,
    pub namespace: String,
    /// As written in the form: `key=value`, separated by commas.
    pub labels: String,
    /// Secrets only.
    pub secret_type: String,
    pub immutable: bool,
    pub entries: Vec<DataEntry>,
    /// The whole manifest as it was read, so that what the form doesn't show survives.
    pub rest: Value,
}

impl ConfigForm {
    pub fn read(manifest: &str, secret: bool) -> Result<Self, String> {
        let rest: Value = serde_yaml::from_str(manifest).map_err(|error| error.to_string())?;
        if !rest.is_object() {
            return Err("The manifest must be a set of fields".into());
        }
        let text = |pointer: &str| {
            rest.pointer(pointer)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let labels = rest["metadata"]["labels"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, value)| format!("{key}={}", value.as_str().unwrap_or_default()))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(Self {
            name: text("/metadata/name"),
            namespace: text("/metadata/namespace"),
            labels,
            secret_type: text("/type"),
            immutable: rest["immutable"] == Value::Bool(true),
            entries: read(manifest, secret)?,
            rest,
        })
    }

    /// The manifest the form describes, in the order people expect to read it.
    pub fn write(&self, api_version: &str, kind: &str, secret: bool) -> Result<String, String> {
        let mut rest = self.rest.clone();
        let mut metadata = match rest.get_mut("metadata").map(Value::take) {
            Some(Value::Object(metadata)) => metadata,
            _ => Map::new(),
        };
        let mut ordered = Map::new();
        for (field, value) in [
            ("name", self.name.trim()),
            ("namespace", self.namespace.trim()),
        ] {
            metadata.shift_remove(field);
            if !value.is_empty() {
                ordered.insert(field.into(), value.into());
            }
        }
        metadata.shift_remove("labels");
        let labels = parse_labels(&self.labels)?;
        if !labels.is_empty() {
            ordered.insert("labels".into(), Value::Object(labels));
        }
        ordered.append(&mut metadata);

        let mut object = Map::new();
        object.insert("apiVersion".into(), api_version.into());
        object.insert("kind".into(), kind.into());
        object.insert("metadata".into(), Value::Object(ordered));
        if secret && !self.secret_type.trim().is_empty() {
            object.insert("type".into(), self.secret_type.trim().into());
        }
        if self.immutable {
            object.insert("immutable".into(), true.into());
        }
        let mut object = Value::Object(object);
        put(&mut object, secret, &self.entries, true)?;
        // Whatever else the manifest held comes after, as it was.
        if let (Some(fields), Value::Object(others)) = (object.as_object_mut(), rest) {
            for (field, value) in others {
                let shown = [
                    "apiVersion",
                    "kind",
                    "metadata",
                    "type",
                    "immutable",
                    "data",
                    "binaryData",
                    "stringData",
                ];
                if !shown.contains(&field.as_str()) {
                    fields.insert(field, value);
                }
            }
        }
        serde_yaml::to_string(&object).map_err(|error| error.to_string())
    }
}

/// Labels as written in a form: `app=web, tier=front`.
pub fn parse_labels(text: &str) -> Result<Map<String, Value>, String> {
    let mut labels = Map::new();
    for part in text
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let (key, value) = part
            .split_once('=')
            .ok_or_else(|| format!("Write labels as key=value, separated by commas: `{part}`"))?;
        labels.insert(key.trim().to_string(), value.trim().into());
    }
    Ok(labels)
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
    fn forms_and_manifests_turn_into_each_other() {
        let manifest = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: db\n  namespace: shop\n  labels:\n    app: web\n  annotations:\n    note: kept\ntype: kubernetes.io/basic-auth\nstringData:\n  username: admin\ndata:\n  password: aHVudGVyMg==\n";
        let mut form = ConfigForm::read(manifest, true).unwrap();
        assert_eq!(
            (
                &*form.name,
                &*form.namespace,
                &*form.labels,
                &*form.secret_type
            ),
            ("db", "shop", "app=web", "kubernetes.io/basic-auth")
        );
        assert!(form.entries.contains(&text("password", "hunter2")));
        assert!(form.entries.contains(&text("username", "admin")));

        form.name = "credentials".into();
        form.labels = "app=web, tier = db".into();
        form.immutable = true;
        let written = form.write("v1", "Secret", true).unwrap();
        let object: Value = serde_yaml::from_str(&written).unwrap();
        assert_eq!(object["metadata"]["name"], "credentials");
        assert_eq!(object["metadata"]["labels"]["tier"], "db");
        assert_eq!(
            object["metadata"]["annotations"]["note"], "kept",
            "{written}"
        );
        assert_eq!(object["immutable"], true);
        // Written as text, for the cluster to encode.
        assert_eq!(object["stringData"]["password"], "hunter2");
        assert!(object.get("data").is_none());
        assert!(
            written.starts_with("apiVersion: v1\nkind: Secret\nmetadata:\n  name: credentials\n")
        );
        assert_eq!(ConfigForm::read(&written, true).unwrap().entries.len(), 2);

        form.labels = "oops".into();
        assert!(form.write("v1", "Secret", true).is_err());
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
