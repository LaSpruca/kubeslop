use std::borrow::Cow;

use gpui::{App, AssetSource, SharedString};

/// Icons and fonts, built into the binary so the browser has nothing more to fetch.
pub struct Assets;

macro_rules! icons {
    ($($name:ident => $file:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum IconName {
            $($name,)*
        }

        impl IconName {
            pub fn path(self) -> &'static str {
                match self {
                    $(Self::$name => concat!("icons/", $file, ".svg"),)*
                }
            }
        }

        fn icon_data(path: &str) -> Option<&'static [u8]> {
            match path {
                $(concat!("icons/", $file, ".svg") => {
                    Some(include_bytes!(concat!("../assets/icons/", $file, ".svg")))
                })*
                _ => None,
            }
        }
    };
}

icons! {
    AccessControl => "access-control",
    ArrowDown => "arrow-down",
    ArrowUp => "arrow-up",
    Bell => "bell",
    Branch => "branch",
    Check => "check",
    Chevron => "chevron",
    ChevronDown => "chevron-down",
    Close => "close",
    Cluster => "cluster",
    Config => "config",
    Contexts => "contexts",
    Copy => "copy",
    CrdArgoproj => "crd-argoproj",
    CrdCertManager => "crd-cert-manager",
    CrdCrossplane => "crd-crossplane",
    CrdExternalSecrets => "crd-external-secrets",
    CrdIstio => "crd-istio",
    CrdKarpenter => "crd-karpenter",
    CrdKeda => "crd-keda",
    CrdKnative => "crd-knative",
    CrdMonitoring => "crd-monitoring",
    CrdStrimzi => "crd-strimzi",
    CrdTraefik => "crd-traefik",
    CrdVelero => "crd-velero",
    CustomResources => "custom-resources",
    Dash => "dash",
    Download => "download",
    Drain => "drain",
    Edit => "edit",
    Eye => "eye",
    EyeOff => "eye-off",
    File => "file",
    Flask => "flask",
    Folder => "folder",
    Globe => "globe",
    Grip => "grip",
    Helm => "helm",
    Laptop => "laptop",
    Moon => "moon",
    More => "more",
    Network => "network",
    Pause => "pause",
    Play => "play",
    Plus => "plus",
    Power => "power",
    Restart => "restart",
    Search => "search",
    Spinner => "spinner",
    SplitDown => "split-down",
    SplitRight => "split-right",
    Stop => "stop",
    Storage => "storage",
    Sun => "sun",
    Terminal => "terminal",
    Trash => "trash",
    Undo => "undo",
    Warning => "warning",
    Workloads => "workloads",
}

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(icon_data(path).map(Cow::Borrowed))
    }

    fn list(&self, _: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

pub(crate) fn load_fonts(cx: &App) {
    let fonts: [&'static [u8]; 3] = [
        include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf"),
        include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf"),
        include_bytes!("../assets/fonts/Lilex-Regular.ttf"),
    ];
    if let Err(error) = cx
        .text_system()
        .add_fonts(fonts.map(Cow::Borrowed).to_vec())
    {
        log::error!("could not load fonts: {error:#}");
    }
}
