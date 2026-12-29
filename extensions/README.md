# Writing an extension

An extension adds tabs and actions to kinds of objects, pages of its own, and usage history for
the charts. It never draws
anything: it answers with a tree of parts (`UiNode`), and kubeslop draws them with its own
components. The parts are text, statuses, banners, tables, key-value lists, YAML, diffs, logs,
charts, buttons, forms with text, checkbox and editor fields, and links to objects and pages. So
an extension looks at home, and works the same on the desktop and in the browser.

It reaches the cluster only through the host, which makes every request as the person looking,
and only as far as the extension's manifest allows. Outside the cluster it reaches only the hosts
its manifest names, with `host.fetch`; the host can sign those requests with credentials, such as
Google Cloud's, which the extension never sees.

## A minimal extension

```rust
use kubeslop_extension::*;

#[derive(Default)]
struct Hello;

impl Extension for Hello {
    fn info(&self) -> ExtensionInfo {
        ExtensionInfo {
            id: "io.github.you.hello".into(),
            name: "Hello".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contributions: vec![Contribution::ObjectTab(ObjectTab {
                kind: KindMatch::new("apps", "deployments"),
                title: "Hello".into(),
                view: "hello".into(),
            })],
        }
    }

    fn render(&self, host: &dyn Host, target: &Target, view: &str, _: &Value) -> Result<UiNode, Error> {
        let object = host.get_object(target.object()?)?;
        match view {
            "hello" => Ok(UiNode::text(format!("Hello, {}", object["metadata"]["name"]))),
            view => Err(unknown("view", view)),
        }
    }

    fn invoke(&self, _: &dyn Host, _: &Target, action: &str, _: &Value) -> Result<ActionResult, Error> {
        Err(unknown("action", action))
    }
}

export_extension!(Hello);
```

The crate is a `cdylib` that depends on `kubeslop-extension` with the `guest` feature. See
[`argocd/`](argocd) for a whole one, built from
[`crates/extension-argocd`](../crates/extension-argocd), where it is tested natively.

## Usage history

An extension that contributes `Contribution::Metrics` answers `metrics`: asked `Find`, it says
whether it knows where a cluster's usage history is, with whatever it needs to ask again as
`source`; asked `Queries`, `Allotted` or `Range`, it gets that `source` back, since an extension
keeps nothing between calls. Its history is asked for before kubeslop looks for a Prometheus. See
[`gcp/`](gcp), built from [`crates/extension-gcp`](../crates/extension-gcp).

## Signing people in

On a server, an extension can decide who is signed in. One that contributes
`Contribution::Authenticator` answers `authenticate`: it is handed the headers of each request and
says who sent it (`Verdict::SignedIn`, with their user and groups and when that runs out), that
nobody it trusts did (`Unauthenticated`, a 401), or that they may not come in (`Forbidden`, a 403).
The server then acts as them, through Kubernetes impersonation, so the cluster decides what they may
do. While it answers, the host offers its settings and `fetch`, but no cluster. What it answers
with as `keep`, such as signing keys, is handed back as `kept` with the next request.

Only a server asks, only the extension `signIn.extension` names, and only if its manifest says
`authenticate: true`. See [`cloudflare-access/`](cloudflare-access), built from
[`crates/extension-cloudflare-access`](../crates/extension-cloudflare-access).

## The manifest

Every package carries a `kubeslop-extension.yaml`, and kubeslop holds the extension to it:

```yaml
id: io.github.you.hello
name: Hello
version: 0.1.0
owner: you            # your GitHub account
description: Says hello.
permissions:
  kubernetes:         # written as RBAC rules are
    - apiGroups: [apps]
      resources: [deployments]
      verbs: [get]
  secrets: false      # Secrets need saying so, whatever the rules say
  http:               # hosts host.fetch may reach; nothing else outside the cluster
    - api.example.com
    - "*.example.org" # every host under example.org
  credentials: []     # `google`: sign requests as whoever is signed in to Google Cloud
  authenticate: false # whether a server may let it decide who is signed in
limits:
  memory: 32Mi
  timeout: 20s
```

Discovery (`/api`, `/apis/...`), `/version` and OpenAPI documents can always be read. `*` doesn't
cover exec, attach, port-forward, proxy or token subresources: those have to be named. Naming one
makes the extension privileged, as does reading Secrets, signing requests with credentials,
deciding who is signed in, writing to everything or to RBAC, or impersonating. A privileged
extension has to be signed to be listed in a store. The metadata server's tokens count as
credentials, however they are asked for.

## Versions of the interface

The interface is `kubeslop:extension@0.3.0`, in [`wit/`](../crates/extension-sdk/wit). It added
`authenticate`. kubeslop still loads extensions built against 0.2.0, which can't sign people in.

## Building and trying it

```bash
script/build-extension argocd          # writes target/extensions/argocd/
KUBESLOP_EXTENSIONS_DIR=target/extensions cargo run -p app-desktop
```

Each folder in `KUBESLOP_EXTENSIONS_DIR` is a package: `extension.wasm`, its
`kubeslop-extension.yaml`, and optionally `config.json`, the settings handed to the extension.
The server takes the same variable.

## Publishing

Beside its manifest, an extension here has a `listing.yaml`: what the store says about it, such as
its keywords and the kinds that suggest it. Its page on the store's site comes from beside it too:

- `storepage.md`, the page itself, in Markdown. Its front matter can name screenshots, which open
  the page and give the store's grid its picture, and an icon:

  ```markdown
  ---
  icon: ./img/icon.png
  screenshots:
    - src: ./img/sync-tab.png
      alt: The Sync tab on an Application
  ---
  ```

- `changelog.vX.Y.Z.md`, what changed in that version, with an optional `date: 2026-12-31` in
  its front matter. The store shows them on the version's entry.
- `img/`, the images: PNG, JPEG, WebP or GIF, at most 2 MiB each. No SVG.

Raw HTML in the Markdown is dropped, as are links that aren't http(s), mailto or relative.

Tag `extension/NAME/vX.Y.Z`, where the version is the manifest's, once
`extensions/NAME/changelog.vX.Y.Z.md` says what changed in it: without it the tag publishes
nothing. The *Publish an extension* workflow then:

1. builds the package and pushes it to `ghcr.io/laspruca/kubeslop-NAME`;
2. signs its digest with the `EXTENSION_SIGNING_KEY` secret;
3. checks the package can be pulled without signing in. A new package on ghcr.io starts out
   private: make it public in its settings once, then re-run the job;
4. opens a pull request to [the store](https://github.com/LaSpruca/kubeslop-extensions), as the
   `STORE_TOKEN` secret's account, adding the version to the listing and bringing the page's
   files with it, and sets it to merge itself once the store's checks pass. The store's index is published again when it merges.

```bash
git tag extension/gcp/v0.1.0 && git push origin extension/gcp/v0.1.0
```

Between versions, changes to a page (`storepage.md`, a changelog, an image) reach the store when
they reach `main`: the *Update store pages* workflow opens a pull request to the store for each
extension whose page changed, on the branch `pages/<id>`, kept up to date by later pushes and
merged once the store's checks pass. It sends the changelogs of versions the store lists, and
nothing for an extension the store doesn't list yet. Run it by hand to send every page.
