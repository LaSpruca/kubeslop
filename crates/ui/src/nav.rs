//! What the sidebar offers: the built-in kinds in familiar sections, and whatever else the
//! selected clusters serve.

use std::{collections::BTreeMap, sync::Arc};

use services_api::Kind;

use crate::{
    assets::IconName,
    stores::{resources::ListKey, settings::GroupIcon},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Clusters,
    Extensions,
    List(ListKey),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub label: Arc<str>,
    pub destination: Destination,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub label: Arc<str>,
    pub icon: IconName,
    pub open_by_default: bool,
    pub entries: Vec<Entry>,
    pub folders: Vec<Folder>,
}

type Section = (
    &'static str,
    IconName,
    &'static [(&'static str, &'static str, &'static str)],
);

const SECTIONS: &[Section] = &[
    (
        "Cluster",
        IconName::Cluster,
        &[
            ("Nodes", "", "nodes"),
            ("Namespaces", "", "namespaces"),
            ("Events", "", "events"),
        ],
    ),
    (
        "Workloads",
        IconName::Workloads,
        &[
            ("Pods", "", "pods"),
            ("Deployments", "apps", "deployments"),
            ("StatefulSets", "apps", "statefulsets"),
            ("DaemonSets", "apps", "daemonsets"),
            ("ReplicaSets", "apps", "replicasets"),
            ("Jobs", "batch", "jobs"),
            ("CronJobs", "batch", "cronjobs"),
        ],
    ),
    (
        "Network",
        IconName::Network,
        &[
            ("Services", "", "services"),
            ("Ingresses", "networking.k8s.io", "ingresses"),
            ("Gateways", "gateway.networking.k8s.io", "gateways"),
            ("HTTPRoutes", "gateway.networking.k8s.io", "httproutes"),
            ("NetworkPolicies", "networking.k8s.io", "networkpolicies"),
            ("EndpointSlices", "discovery.k8s.io", "endpointslices"),
        ],
    ),
    (
        "Config",
        IconName::Config,
        &[
            ("ConfigMaps", "", "configmaps"),
            ("Secrets", "", "secrets"),
            (
                "HorizontalPodAutoscalers",
                "autoscaling",
                "horizontalpodautoscalers",
            ),
            ("PodDisruptionBudgets", "policy", "poddisruptionbudgets"),
            ("ResourceQuotas", "", "resourcequotas"),
            ("LimitRanges", "", "limitranges"),
        ],
    ),
    (
        "Storage",
        IconName::Storage,
        &[
            ("PersistentVolumeClaims", "", "persistentvolumeclaims"),
            ("PersistentVolumes", "", "persistentvolumes"),
            ("StorageClasses", "storage.k8s.io", "storageclasses"),
        ],
    ),
    (
        "Helm",
        IconName::Helm,
        &[("Releases", "helm.sh", "releases")],
    ),
    (
        "Access control",
        IconName::AccessControl,
        &[
            ("ServiceAccounts", "", "serviceaccounts"),
            ("Roles", "rbac.authorization.k8s.io", "roles"),
            ("RoleBindings", "rbac.authorization.k8s.io", "rolebindings"),
            ("ClusterRoles", "rbac.authorization.k8s.io", "clusterroles"),
            (
                "ClusterRoleBindings",
                "rbac.authorization.k8s.io",
                "clusterrolebindings",
            ),
        ],
    ),
];

/// The folders for a set of served kinds. Kinds nobody serves are left out, except that the
/// sections show in full while nothing is connected yet.
pub fn folders(kinds: &[Kind]) -> Vec<Folder> {
    let served = |group: &str, plural: &str| {
        // Before discovery, every familiar section shows; but Helm's only once its extension
        // has added its kind, and Gateway API's only where a cluster serves it.
        kinds.is_empty() && group != "gateway.networking.k8s.io" && group != "helm.sh"
            || kinds.iter().any(|kind| kind.id.is(group, plural))
    };
    let mut folders: Vec<_> = SECTIONS
        .iter()
        .map(|(label, icon, entries)| {
            let mut entries: Vec<_> = entries
                .iter()
                .filter(|(_, group, plural)| served(group, plural))
                .map(|(label, group, plural)| Entry {
                    label: (*label).into(),
                    destination: Destination::List(ListKey::kind(group, plural)),
                })
                .collect();
            let first = match *label {
                "Cluster" => Some(("Overview", Destination::Clusters)),
                "Workloads" => Some(("All workloads", Destination::List(ListKey::Workloads))),
                _ => None,
            };
            if *label == "Cluster" {
                entries.push(Entry {
                    label: "Extensions".into(),
                    destination: Destination::Extensions,
                });
            }
            if let Some((label, destination)) = first {
                entries.insert(
                    0,
                    Entry {
                        label: label.into(),
                        destination,
                    },
                );
            }
            Folder {
                label: (*label).into(),
                icon: *icon,
                open_by_default: true,
                entries,
                folders: Vec::new(),
            }
        })
        .collect();

    let mut groups: BTreeMap<Arc<str>, Vec<Entry>> = BTreeMap::new();
    let mut other = Vec::new();
    for kind in kinds {
        let listed = SECTIONS
            .iter()
            .flat_map(|(_, _, entries)| entries.iter())
            .any(|(_, group, plural)| kind.id.is(group, plural));
        if listed {
            continue;
        }
        let entry = Entry {
            label: plural_label(&kind.name, &kind.id.plural).into(),
            destination: Destination::List(ListKey::kind(&kind.id.group, &kind.id.plural)),
        };
        let entries = if kind.custom {
            groups.entry(kind.id.group.clone()).or_default()
        } else {
            &mut other
        };
        // Two clusters can serve the same kind at different versions.
        if !entries.contains(&entry) {
            entries.push(entry);
        }
    }
    let sort = |entries: &mut Vec<Entry>| entries.sort_by(|a, b| a.label.cmp(&b.label));
    if !groups.is_empty() {
        folders.push(Folder {
            label: "Custom resources".into(),
            icon: IconName::CustomResources,
            open_by_default: true,
            entries: Vec::new(),
            folders: groups
                .into_iter()
                .map(|(group, mut entries)| {
                    sort(&mut entries);
                    Folder {
                        icon: group_icon(&group),
                        label: group,
                        open_by_default: false,
                        entries,
                        folders: Vec::new(),
                    }
                })
                .collect(),
        });
    }
    if !other.is_empty() {
        sort(&mut other);
        folders.push(Folder {
            label: "Other".into(),
            icon: IconName::Folder,
            open_by_default: false,
            entries: other,
            folders: Vec::new(),
        });
    }
    folders.retain(|folder| !folder.entries.is_empty() || !folder.folders.is_empty());
    folders
}

/// "NetworkPolicy" and "networkpolicies" make "NetworkPolicies".
pub fn plural_label(name: &str, plural: &str) -> String {
    let shared = name
        .bytes()
        .zip(plural.bytes())
        .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
        .count();
    match (name.get(..shared), plural.get(shared..)) {
        (Some(start), Some(end)) if shared > 1 => format!("{start}{end}"),
        _ => name.to_string(),
    }
}

/// The name for a list's tab and heading.
pub fn list_label(key: &ListKey, kinds: &[Kind]) -> String {
    match key {
        ListKey::Workloads => "All workloads".into(),
        ListKey::Kind { group, plural } => SECTIONS
            .iter()
            .flat_map(|(_, _, entries)| entries.iter())
            .find(|entry| entry.1 == &**group && entry.2 == &**plural)
            .map(|entry| entry.0.to_string())
            .or_else(|| {
                let kind = kinds.iter().find(|kind| kind.id.is(group, plural))?;
                Some(plural_label(&kind.name, plural))
            })
            .unwrap_or_else(|| plural.to_string()),
    }
}

/// Recognises well-known projects by the domain of their API group, subdomains included.
pub fn group_icon(group: &str) -> IconName {
    const KNOWN: &[(&str, IconName)] = &[
        ("cert-manager.io", IconName::CrdCertManager),
        ("monitoring.coreos.com", IconName::CrdMonitoring),
        ("argoproj.io", IconName::CrdArgoproj),
        ("fluxcd.io", IconName::Branch),
        ("external-secrets.io", IconName::CrdExternalSecrets),
        ("keda.sh", IconName::CrdKeda),
        ("karpenter.sh", IconName::CrdKarpenter),
        ("istio.io", IconName::CrdIstio),
        ("traefik.io", IconName::CrdTraefik),
        ("cnpg.io", IconName::Storage),
        ("zalan.do", IconName::Storage),
        ("strimzi.io", IconName::CrdStrimzi),
        ("velero.io", IconName::CrdVelero),
        ("knative.dev", IconName::CrdKnative),
        ("crossplane.io", IconName::CrdCrossplane),
    ];
    KNOWN
        .iter()
        .find(|(domain, _)| {
            group
                .strip_suffix(domain)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        })
        .map_or(IconName::Folder, |(_, icon)| *icon)
}

pub const GROUP_ICONS: [(GroupIcon, &str, IconName); 9] = [
    (GroupIcon::Globe, "Globe", IconName::Globe),
    (GroupIcon::Flask, "Flask", IconName::Flask),
    (GroupIcon::Laptop, "Laptop", IconName::Laptop),
    (GroupIcon::Cloud, "Cloud", IconName::CrdCrossplane),
    (GroupIcon::Server, "Server", IconName::Cluster),
    (GroupIcon::Database, "Database", IconName::Storage),
    (GroupIcon::Shield, "Shield", IconName::AccessControl),
    (GroupIcon::Bolt, "Bolt", IconName::CrdKnative),
    (GroupIcon::Folder, "Folder", IconName::Folder),
];

pub fn context_group_icon(icon: GroupIcon) -> IconName {
    GROUP_ICONS
        .iter()
        .find(|(candidate, ..)| *candidate == icon)
        .map_or(IconName::Folder, |(_, _, name)| *name)
}

#[cfg(test)]
mod tests {
    use services_api::KindId;

    use super::*;

    #[test]
    fn makes_readable_plurals() {
        assert_eq!(
            plural_label("NetworkPolicy", "networkpolicies"),
            "NetworkPolicies"
        );
        assert_eq!(
            plural_label("ScaledObject", "scaledobjects"),
            "ScaledObjects"
        );
        assert_eq!(plural_label("Kafka", "kafkas"), "Kafkas");
        assert_eq!(plural_label("Foo", "xyz"), "Foo");
    }

    #[test]
    fn recognises_groups_by_domain() {
        assert_eq!(group_icon("networking.istio.io"), IconName::CrdIstio);
        assert_eq!(group_icon("notistio.io"), IconName::Folder);
    }

    #[test]
    fn sorts_kinds_into_folders() {
        let kind = |group: &str, plural: &str, name: &str, custom| Kind {
            id: KindId::new(group, "v1", plural),
            name: name.into(),
            namespaced: true,
            custom,
        };
        let folders = folders(&[
            kind("", "pods", "Pod", false),
            kind("coordination.k8s.io", "leases", "Lease", false),
            kind("cert-manager.io", "issuers", "Issuer", true),
            kind("cert-manager.io", "issuers", "Issuer", true),
        ]);
        let labels: Vec<_> = folders.iter().map(|folder| &*folder.label).collect();
        assert_eq!(
            labels,
            ["Cluster", "Workloads", "Custom resources", "Other"]
        );
        assert_eq!(folders[1].entries.len(), 2);
        assert_eq!(folders[2].folders[0].entries.len(), 1);

        // Before discovery Helm's folder waits for its extension to add the kind.
        let before: Vec<_> = super::folders(&[])
            .into_iter()
            .map(|folder| folder.label)
            .collect();
        assert!(before.iter().any(|label| &**label == "Workloads"));
        assert!(!before.iter().any(|label| &**label == "Helm"));
    }
}
