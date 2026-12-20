# Writing an extension

An extension adds tabs and actions to kinds of objects, and pages of its own. It never draws
anything: it answers with a tree of parts (`UiNode`), and kubeslop draws them with its own
components. The parts are text, statuses, banners, tables, key-value lists, YAML, diffs, logs,
charts, buttons, forms with text, checkbox and editor fields, and links to objects and pages. So
an extension looks at home, and works the same on the desktop and in the browser.

It reaches the cluster only through the host, which makes every request as the person looking,
and only as far as the extension's manifest allows.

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
[`argocd/`](argocd) for a whole one; it is the same code as the Argo CD extension built into
kubeslop, in [`crates/extension-argocd`](../crates/extension-argocd).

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
limits:
  memory: 32Mi
  timeout: 20s
```

Discovery (`/api`, `/apis/...`), `/version` and OpenAPI documents can always be read. `*` doesn't
cover exec, attach, port-forward, proxy or token subresources: those have to be named. Naming one
makes the extension privileged, as does reading Secrets, writing to everything or to RBAC, or
impersonating. A privileged extension has to be signed to be listed in a store.

## Building and trying it

```bash
script/build-extension argocd          # writes target/extensions/argocd/
KUBESLOP_EXTENSIONS_DIR=target/extensions cargo run -p app-desktop
```

Each folder in `KUBESLOP_EXTENSIONS_DIR` is a package: `extension.wasm`, its
`kubeslop-extension.yaml`, and optionally `config.json`, the settings handed to the extension.
The server takes the same variable.

## Publishing

Tag `extension/NAME/vX.Y.Z`. The *Publish an extension* workflow builds the package, pushes it to
ghcr.io, signs its digest with the `EXTENSION_SIGNING_KEY` secret, and writes the entry to add to
the store's listing into the run's summary. Then open a pull request to
[the store](https://github.com/LaSpruca/kubeslop-extensions).
