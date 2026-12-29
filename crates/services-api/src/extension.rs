//! What an extension adds to the interface, and the screens it describes as data.
//!
//! Extensions never draw anything themselves. They return a [`UiNode`] tree built from a fixed
//! set of components, and the interface draws it with its own look, so an extension's screens
//! work the same on the desktop and in the browser.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ContextId, KindId, ObjectRef, Tone};

/// An extension the backend has loaded, and where it adds to the interface.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtensionInfo {
    /// Reverse DNS, such as `nz.laspruca.kubeslop.argocd`.
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub contributions: Vec<Contribution>,
}

impl ExtensionInfo {
    /// The tabs it adds to objects of `kind`.
    pub fn object_tabs<'a>(&'a self, kind: &'a KindId) -> impl Iterator<Item = &'a ObjectTab> {
        self.contributions
            .iter()
            .filter_map(move |contribution| match contribution {
                Contribution::ObjectTab(tab) if tab.kind.matches(kind) => Some(tab),
                _ => None,
            })
    }

    /// The actions it adds to objects of `kind`.
    pub fn object_actions<'a>(
        &'a self,
        kind: &'a KindId,
    ) -> impl Iterator<Item = &'a ObjectAction> {
        self.contributions
            .iter()
            .filter_map(move |contribution| match contribution {
                Contribution::Action(action) if action.kind.matches(kind) => Some(action),
                _ => None,
            })
    }

    /// Whether it finds usage history for the charts.
    pub fn has_metrics(&self) -> bool {
        self.contributions
            .iter()
            .any(|contribution| matches!(contribution, Contribution::Metrics(_)))
    }

    /// Whether it can decide who is signed in to a server, with its `authenticate`.
    pub fn authenticates(&self) -> bool {
        self.contributions
            .iter()
            .any(|contribution| matches!(contribution, Contribution::Authenticator(_)))
    }

    /// The pages it adds to each cluster in the sidebar.
    pub fn sidebar_pages(&self) -> impl Iterator<Item = &SidebarPage> {
        self.contributions
            .iter()
            .filter_map(|contribution| match contribution {
                Contribution::SidebarPage(page) => Some(page),
                _ => None,
            })
    }
}

/// A place in the interface an extension adds to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Contribution {
    ObjectTab(ObjectTab),
    Action(ObjectAction),
    SidebarPage(SidebarPage),
    /// Usage history for the charts, answered by the extension's `metrics`.
    Metrics(MetricsContribution),
    /// Says who is signed in to a kubeslop server, answered by the extension's `authenticate`.
    /// Only a server asks, only the extension its settings name, and only if the manifest
    /// allows it.
    Authenticator(AuthenticatorContribution),
}

/// Who signs people in, such as `Cloudflare Access`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthenticatorContribution {
    pub name: String,
}

/// Usage history an extension can find for clusters, asked before kubeslop looks for a
/// Prometheus.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MetricsContribution {
    /// Where the history comes from, such as `Google Cloud Monitoring`.
    pub name: String,
}

/// Helm releases: built in, installed unless it is taken away.
pub const HELM_EXTENSION: &str = "nz.laspruca.kubeslop.helm";

/// Kinds by group and plural, whatever their version.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct KindMatch {
    /// Empty for the core group.
    #[serde(default)]
    pub group: String,
    pub plural: String,
}

impl KindMatch {
    pub fn new(group: &str, plural: &str) -> Self {
        Self {
            group: group.into(),
            plural: plural.into(),
        }
    }

    pub fn matches(&self, kind: &KindId) -> bool {
        kind.is(&self.group, &self.plural)
    }
}

/// A tab on every object of a kind, showing the view the extension renders as `view`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObjectTab {
    pub kind: KindMatch,
    pub title: String,
    pub view: String,
}

/// A button on every object of a kind.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObjectAction {
    pub kind: KindMatch,
    pub title: String,
    pub action: String,
    /// Asked before it runs, when set.
    #[serde(default)]
    pub confirm: Option<String>,
    /// Whether it changes the cluster, and so is hidden where changes are turned off.
    #[serde(default = "yes")]
    pub mutates: bool,
}

/// A page under each cluster in the sidebar.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SidebarPage {
    pub title: String,
    pub view: String,
}

fn yes() -> bool {
    true
}

/// Something asked of an extension.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtensionCall {
    pub extension: String,
    /// The cluster the call is about.
    pub context: ContextId,
    /// The object, for tabs and actions on objects.
    #[serde(default)]
    pub object: Option<ObjectRef>,
    pub kind: CallKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CallKind {
    /// Draw a view.
    Render {
        view: String,
        #[serde(default)]
        input: Value,
    },
    /// Do something: a button was pressed or a form sent. `input` holds the button's own input,
    /// with the values of the form's fields by their ids.
    Invoke {
        action: String,
        #[serde(default)]
        input: Value,
    },
}

/// What an extension answers a call with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CallAnswer {
    View(UiNode),
    Done(ActionResult),
}

/// The outcome of an action.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    /// Said in a notification, when set.
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub tone: Tone,
    /// Replaces the view the action came from, when set. Otherwise it is drawn again.
    #[serde(default)]
    pub view: Option<UiNode>,
}

impl ActionResult {
    pub fn said(tone: Tone, message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            tone,
            view: None,
        }
    }
}

/// One part of a screen an extension describes. Each is drawn with the interface's own
/// components; nothing an extension sends can draw outside them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UiNode {
    /// Parts one above another.
    Stack(Vec<UiNode>),
    /// Parts side by side, sharing the width.
    Columns(Vec<UiNode>),
    /// Parts under a heading.
    Section {
        title: String,
        children: Vec<UiNode>,
    },
    Text(String),
    /// Quieter text, for explanations and empty states.
    Note(String),
    /// A word or two coloured by how worrying it is.
    Status {
        tone: Tone,
        text: String,
    },
    /// A message across the width.
    Banner {
        tone: Tone,
        text: String,
    },
    /// Labels and their values, one pair to a line.
    KeyValue(Vec<(String, UiNode)>),
    Table {
        columns: Vec<String>,
        rows: Vec<Vec<UiNode>>,
    },
    /// YAML, read-only, with highlighting and folding.
    Yaml(String),
    /// Two versions of a text, with the lines that differ marked.
    Diff {
        left: String,
        right: String,
        #[serde(default)]
        left_title: Option<String>,
        #[serde(default)]
        right_title: Option<String>,
    },
    /// Lines in a monospaced font, as a log shows them.
    Log(Vec<String>),
    /// A line chart of one series.
    Chart {
        title: String,
        #[serde(default)]
        unit: Option<String>,
        /// Points as (x, y), in order of x.
        points: Vec<(f64, f64)>,
    },
    Buttons(Vec<Button>),
    /// Fields whose values go with the action of whichever of its buttons is pressed.
    Form {
        fields: Vec<Field>,
        buttons: Vec<Button>,
    },
    /// A link to an object, which opens it.
    ObjectLink {
        text: String,
        object: ObjectRef,
    },
    /// A link to a page outside, which the browser opens.
    Url {
        text: String,
        url: String,
    },
}

impl UiNode {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub fn note(text: impl Into<String>) -> Self {
        Self::Note(text.into())
    }

    pub fn status(tone: Tone, text: impl Into<String>) -> Self {
        Self::Status {
            tone,
            text: text.into(),
        }
    }

    pub fn section(title: impl Into<String>, children: Vec<UiNode>) -> Self {
        Self::Section {
            title: title.into(),
            children,
        }
    }

    /// Every button in the tree, in order, with forms' buttons included.
    pub fn buttons(&self) -> Vec<&Button> {
        let mut found = Vec::new();
        self.walk(&mut |node| match node {
            Self::Buttons(buttons) | Self::Form { buttons, .. } => found.extend(buttons),
            _ => {}
        });
        found
    }

    fn walk<'a>(&'a self, visit: &mut impl FnMut(&'a UiNode)) {
        visit(self);
        match self {
            Self::Stack(children) | Self::Columns(children) | Self::Section { children, .. } => {
                for child in children {
                    child.walk(visit);
                }
            }
            Self::KeyValue(pairs) => {
                for (_, value) in pairs {
                    value.walk(visit);
                }
            }
            Self::Table { rows, .. } => {
                for cell in rows.iter().flatten() {
                    cell.walk(visit);
                }
            }
            _ => {}
        }
    }
}

/// A button that runs one of the extension's actions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Button {
    pub label: String,
    pub action: String,
    /// Sent with the action.
    #[serde(default)]
    pub input: Value,
    /// Asked before the action runs, when set.
    #[serde(default)]
    pub confirm: Option<String>,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub danger: bool,
    /// Whether it changes the cluster, and so is disabled where changes are turned off.
    #[serde(default = "yes")]
    pub mutates: bool,
}

impl Button {
    pub fn new(label: impl Into<String>, action: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            action: action.into(),
            mutates: true,
            ..Self::default()
        }
    }

    pub fn input(mut self, input: Value) -> Self {
        self.input = input;
        self
    }

    pub fn confirm(mut self, question: impl Into<String>) -> Self {
        self.confirm = Some(question.into());
        self
    }

    pub fn primary(mut self) -> Self {
        self.primary = true;
        self
    }

    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    /// For buttons that only look, such as one that draws the view again.
    pub fn read_only(mut self) -> Self {
        self.mutates = false;
        self
    }
}

/// A field of a form. Its value is sent under its `id`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub id: String,
    pub label: String,
    pub kind: FieldKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FieldKind {
    /// One line of text.
    Text {
        #[serde(default)]
        value: String,
        #[serde(default)]
        placeholder: String,
    },
    /// Sent as true or false.
    Checkbox {
        #[serde(default)]
        value: bool,
    },
    /// The code editor, for a whole document. Everything typed stays in the interface until
    /// the form is sent.
    Editor {
        #[serde(default)]
        value: String,
        /// Such as `yaml`, `json` or `toml`; plain text when unknown.
        #[serde(default)]
        language: String,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn trees_read_the_way_extensions_write_them() {
        let tree: UiNode = serde_json::from_value(json!({"stack": [
            {"status": {"tone": "Warning", "text": "OutOfSync"}},
            {"keyValue": [["Revision", {"text": "a1b2c3"}]]},
            {"buttons": [{"label": "Sync", "action": "sync", "confirm": "Sync 12 resources?"}]}
        ]}))
        .unwrap();
        let UiNode::Stack(parts) = &tree else {
            panic!("not a stack: {tree:?}");
        };
        assert_eq!(parts[0], UiNode::status(Tone::Warning, "OutOfSync"));
        let buttons = tree.buttons();
        assert_eq!(buttons.len(), 1);
        // Buttons change things unless they say otherwise.
        assert!(buttons[0].mutates);
        assert_eq!(buttons[0].confirm.as_deref(), Some("Sync 12 resources?"));
    }

    #[test]
    fn contributions_find_their_kinds() {
        let info: ExtensionInfo = serde_json::from_value(json!({
            "id": "nz.laspruca.kubeslop.argocd",
            "name": "Argo CD",
            "version": "0.1.0",
            "contributions": [
                {"objectTab": {"kind": {"group": "argoproj.io", "plural": "applications"}, "title": "Sync", "view": "sync"}},
                {"action": {"kind": {"group": "argoproj.io", "plural": "applications"}, "title": "Refresh", "action": "refresh", "mutates": false}}
            ]
        }))
        .unwrap();
        let applications = KindId::new("argoproj.io", "v1alpha1", "applications");
        assert_eq!(info.object_tabs(&applications).count(), 1);
        assert!(!info.object_actions(&applications).next().unwrap().mutates);
        let pods = KindId::new("", "v1", "pods");
        assert_eq!(info.object_tabs(&pods).count(), 0);
    }
}
