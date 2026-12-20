use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use anyhow::{Context as _, ensure};
use axum::http::HeaderName;
use clap::{Parser, ValueEnum};
use serde_json::json;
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

    /// Where Argo CD's own interface is, for links from Applications to it.
    #[arg(long, env = "KUBESLOP_ARGOCD_URL")]
    argocd_url: Option<String>,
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
    };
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
    };
    let mut hosts = arguments.hosts;
    hosts.extend(["localhost", "127.0.0.1", "::1"].map(String::from));

    // Shared by everybody signed in, so a change to them reaches every session.
    let extensions = Extensions::default();
    let built_in = vec![Loaded::new(
        kubeslop_argocd::ArgoCd,
        json!({ "url": arguments.argocd_url }),
    )];
    let installed = match &arguments.extensions_dir {
        Some(directory) => {
            let directory = directory.clone();
            tokio::task::spawn_blocking(move || {
                services::wasm::load_directory(&directory, Default::default())
            })
            .await?
        }
        None => Vec::new(),
    };
    extensions.set(services::extensions::merge(built_in, installed));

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
                    .with_metrics_source(kubeslop_gcp::CloudMonitoring)
                    .with_extensions(extensions.clone()),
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
