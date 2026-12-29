use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use anyhow::{Context as _, ensure};
use axum::http::HeaderName;
use clap::{Parser, ValueEnum};
use serde_json::Value;
use services::{Extensions, KubeServices, Loaded};
use services_api::Capabilities;
use services_server::{Options, SignIn, router};
use tokio::{net::TcpListener, runtime::Handle, signal};

#[derive(Clone, Copy, Debug, PartialEq, ValueEnum)]
enum SignInMode {
    /// Everybody who can reach the server gets the server's own permissions.
    None,
    /// A proxy on the same host signs people in, and the server acts as each of them.
    Proxy,
    /// An installed extension says who sent each request, such as from the token Cloudflare
    /// Access adds, and the server acts as each of them.
    Extension,
}

/// Serves kubeslop to browsers.
#[derive(Parser)]
#[command(version)]
struct Arguments {
    #[arg(long, env = "KUBESLOP_LISTEN", default_value = "127.0.0.1:8080")]
    listen: SocketAddr,

    /// The directory made by script/build-web.
    #[arg(long, env = "KUBESLOP_WEB", default_value = "dist")]
    web: PathBuf,

    /// A host name the page is opened under, besides localhost. May be repeated.
    #[arg(long = "host", env = "KUBESLOP_HOSTS", value_delimiter = ',')]
    hosts: Vec<String>,

    /// Use the contexts of this file instead of the cluster the server runs in.
    #[arg(long)]
    kubeconfig: Vec<PathBuf>,

    /// What to call the cluster the server runs in.
    #[arg(long, env = "KUBESLOP_CLUSTER_NAME", default_value = "in-cluster")]
    cluster_name: String,

    #[arg(long, env = "KUBESLOP_SIGN_IN", value_enum, default_value = "none")]
    sign_in: SignInMode,

    #[arg(
        long,
        env = "KUBESLOP_USER_HEADER",
        default_value = "x-forwarded-email"
    )]
    user_header: HeaderName,

    #[arg(
        long,
        env = "KUBESLOP_GROUPS_HEADER",
        default_value = "x-forwarded-groups"
    )]
    groups_header: HeaderName,

    /// The password the sign-in proxy proves itself with.
    #[arg(
        long,
        env = "KUBESLOP_PROXY_SECRET",
        default_value = "",
        hide_env_values = true
    )]
    proxy_secret: String,

    /// The extension that signs people in, by id, with `--sign-in extension`. It has to be
    /// installed, contribute an authenticator, and have a manifest that allows it.
    #[arg(long, env = "KUBESLOP_AUTHENTICATOR", default_value = "")]
    authenticator: String,

    /// Put before user and group names, where the cluster's own sign-in does the same.
    #[arg(long, env = "KUBESLOP_IDENTITY_PREFIX", default_value = "")]
    identity_prefix: String,

    /// The only groups to act as, prefix included. Without any, all of them.
    #[arg(long, env = "KUBESLOP_ALLOWED_GROUPS", value_delimiter = ',')]
    allowed_groups: Vec<String>,

    /// Offer changes such as editing and scaling. The cluster still has to permit them.
    #[arg(long, env = "KUBESLOP_ALLOW_EDIT")]
    allow_edit: bool,

    /// Offer shells in containers. The cluster still has to permit them.
    #[arg(long, env = "KUBESLOP_ALLOW_SHELL")]
    allow_shell: bool,

    /// A directory of extension packages, one to a folder: `extension.wasm`, its manifest
    /// `kubeslop-extension.yaml`, and its settings in `config.json` if it has any.
    #[arg(long, env = "KUBESLOP_EXTENSIONS_DIR")]
    extensions_dir: Option<PathBuf>,

    /// The ConfigMap that lists the extensions to install, one key each, in the namespace the
    /// server runs in. It is watched, so changes apply without a restart.
    #[arg(long, env = "KUBESLOP_EXTENSIONS_CONFIGMAP")]
    extensions_configmap: Option<String>,

    /// Where packages pulled from stores are kept.
    #[arg(
        long,
        env = "KUBESLOP_EXTENSIONS_CACHE",
        default_value = "/var/lib/kubeslop/extensions"
    )]
    extensions_cache: PathBuf,

    /// The stores to install from, as a JSON list of `{name, url, publicKey}`. Without it, the
    /// kubeslop store.
    #[arg(long, env = "KUBESLOP_EXTENSION_STORES")]
    extension_stores: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let arguments = Arguments::parse();
    ensure!(
        arguments.web.join("index.html").is_file(),
        "{} holds no web page; run script/build-web",
        arguments.web.display()
    );
    let capabilities = Capabilities {
        edit: arguments.allow_edit,
        shell: arguments.allow_shell,
        // A port would open on the server, not on the computer of whoever is using the page.
        port_forward: false,
        // Set by the backend, from whether it installs extensions itself.
        install_extensions: false,
    };
    let mut hosts = arguments.hosts;
    hosts.extend(["localhost", "127.0.0.1", "::1"].map(String::from));

    // Shared by everybody signed in, so a change to them reaches every session.
    let extensions = Extensions::default();
    // Helm, unless the ConfigMap leaves it out. Everything else comes from the stores.
    let built_in = vec![Loaded::new(services::Helm, Value::Null)];
    let development = match &arguments.extensions_dir {
        Some(directory) => {
            let directory = directory.clone();
            tokio::task::spawn_blocking(move || {
                services::wasm::load_directory(&directory, Default::default())
            })
            .await?
        }
        None => Vec::new(),
    };
    let sources = match &arguments.extension_stores {
        Some(text) => serde_json::from_str(text).context("reading KUBESLOP_EXTENSION_STORES")?,
        None => vec![services_api::store::StoreSource::default_store()],
    };
    let stores = Arc::new(
        kubeslop_store::Stores::new(sources).map_err(|error| anyhow::anyhow!(error.message))?,
    );
    let reloader = kubeslop_store::reloader::Reloader::new(
        stores,
        kubeslop_store::Cache::new(arguments.extensions_cache.clone()),
        extensions.clone(),
        built_in,
        development,
    );
    if let Some(name) = arguments.extensions_configmap.clone() {
        let client = kube::Client::try_default()
            .await
            .context("connecting to the cluster to watch the extensions ConfigMap")?;
        let namespace = namespace();
        log::info!("installing the extensions listed in {namespace}/{name}");
        tokio::spawn(reloader.clone().watch(client, namespace, name));
    }

    let sign_in = match arguments.sign_in {
        SignInMode::None => SignIn::None,
        SignInMode::Proxy => {
            ensure!(
                arguments.listen.ip().is_loopback(),
                "signing in through a proxy needs a loopback address to listen on"
            );
            ensure!(
                arguments.kubeconfig.is_empty(),
                "signing in works only for the cluster the server runs in"
            );
            ensure!(
                arguments.proxy_secret.len() >= 16,
                "signing in through a proxy needs a proxy secret of at least 16 characters"
            );
            SignIn::Proxy {
                secret: arguments.proxy_secret,
                user: arguments.user_header,
                groups: arguments.groups_header,
                prefix: arguments.identity_prefix,
                allowed_groups: arguments.allowed_groups,
            }
        }
        SignInMode::Extension => {
            ensure!(
                arguments.kubeconfig.is_empty(),
                "signing in works only for the cluster the server runs in"
            );
            ensure!(
                !arguments.authenticator.is_empty(),
                "signing in with an extension needs --authenticator, the extension's id"
            );
            log::info!("{} signs people in", arguments.authenticator);
            SignIn::Extension {
                authenticator: services::Authenticator::new(
                    extensions.clone(),
                    arguments.authenticator,
                    Handle::current(),
                ),
                prefix: arguments.identity_prefix,
                allowed_groups: arguments.allowed_groups,
            }
        }
    };
    let runtime = Handle::current();
    let (kubeconfig, cluster_name) = (arguments.kubeconfig, arguments.cluster_name);
    let options = Options {
        web: arguments.web,
        hosts,
        sign_in,
        connect: Box::new(move |identity| {
            let services = if kubeconfig.is_empty() {
                KubeServices::in_cluster(&cluster_name, identity, capabilities, runtime.clone())
            } else {
                KubeServices::from_kubeconfig(kubeconfig.clone(), runtime.clone())
                    .with_capabilities(capabilities)
            };
            Arc::new(
                services
                    .with_extensions(extensions.clone())
                    .with_manager(reloader.clone()),
            )
        }),
    };
    let listener = TcpListener::bind(arguments.listen)
        .await
        .with_context(|| format!("listening on {}", arguments.listen))?;
    log::info!("listening on http://{}", listener.local_addr()?);
    tokio::select! {
        served = axum::serve(listener, router(options)).into_future() => served.context("serving"),
        // Browsers reconnect by themselves, so there is nothing to wait for.
        () = stopped() => Ok(()),
    }
}

/// The namespace the server runs in.
fn namespace() -> String {
    std::env::var("KUBESLOP_NAMESPACE")
        .ok()
        .or_else(|| {
            std::fs::read_to_string("/var/run/secrets/kubernetes.io/serviceaccount/namespace").ok()
        })
        .map(|namespace| namespace.trim().to_string())
        .unwrap_or_else(|| "default".into())
}

async fn stopped() {
    #[cfg(unix)]
    let terminated = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut terminate) => {
                terminate.recv().await;
            }
            Err(error) => {
                log::error!("can't listen for the signal to stop: {error}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminated = std::future::pending::<()>();
    tokio::select! {
        _ = signal::ctrl_c() => {}
        () = terminated => {}
    }
}
