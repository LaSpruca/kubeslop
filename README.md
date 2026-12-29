<p align="center"><img src="assets/icon/kubeslop-512.png" width="128" alt=""></p>
<h1 align="center">kubeslop</h1>

A Kubernetes client for your desktop or your browser. It is written in Rust with
[GPUI](https://www.gpui.rs), so there is no Electron and no web view.

![Workloads of several clusters in one list](assets/screenshots/workloads.png)

## What it does

- Shows several clusters at once, in one list. Contexts come from your kubeconfig and can be
  grouped. Changes to the file are picked up while kubeslop runs.
- Lists every kind the cluster serves, custom resources included, and keeps the lists up to date.
- Follows the logs of a pod or a whole deployment, with colours and a filter.
- Opens shells in containers and on nodes, using [Ghostty](https://ghostty.org)'s terminal core.
  A node's shell comes from a short-lived privileged pod in `kube-system`; if the cluster can't
  pull `busybox`, set `node_shell_image` in the settings file to an image that has `nsenter`.
- Charts CPU and memory against requests and limits. On GKE, with the Google Cloud Monitoring
  extension installed, the charts reach back through Cloud Monitoring, signed in the way the
  context's `gke-gcloud-auth-plugin` is (or, in a pod, as the node's service account), which
  needs the Monitoring Viewer role. Elsewhere, if the cluster runs Prometheus, they reach back a
  week; kubeslop finds it through the API server, and
  you can name it per context as `"prometheus": "namespace/service:port"` in the settings file,
  or `"off"` for neither. Without them, the metrics server's readings are recorded while you
  watch.
- Lists Helm releases across clusters, with their values, manifest, notes, history and what
  they made, read from the Secrets Helm keeps them in. Rolls them back and uninstalls them by
  running `helm`, which has to be installed where kubeslop runs for that. It doesn't install or
  upgrade them.
- Edits YAML and shows you the changes before applying them.
- Scales, restarts and deletes, also several objects at a time. Drains nodes and runs CronJobs
  on demand.
- Splits into panes and tabs, with a command palette on <kbd>⌘K</kbd> or <kbd>Ctrl K</kbd>.
- Light and dark themes. It follows the system until you pick one from the command palette
  ("Theme: light", "Theme: dark" or "Theme: match the system").

| | |
|---|---|
| ![A deployment with its usage and pods](assets/screenshots/deployment.png) | ![Logs beside a shell](assets/screenshots/logs-and-shell.png) |
| ![Editing YAML](assets/screenshots/yaml.png) | |

The screenshots show made-up data. To look around without a cluster, try the demo in your browser at
<https://kubeslop-demo.laspruca.nz>, or start kubeslop with `--demo`.

## Install on your computer

Every release has downloads for Macs with Apple silicon, and for Linux and Windows on x86-64 and
ARM, on the [releases page](https://github.com/LaSpruca/kubeslop/releases). `SHA256SUMS` lists
their checksums. On an Intel Mac, [build it yourself](#build-it-yourself).

| System | Download | Install |
|---|---|---|
| macOS | `kubeslop-*-macos-aarch64.zip` | Unzip it and drag `kubeslop.app` into Applications, then see [below](#opening-it-on-macos) |
| Debian 13, Ubuntu 24.04 and later | `kubeslop_*_amd64.deb` or `_arm64.deb` | `sudo apt install ./kubeslop_*.deb` |
| Fedora | `kubeslop-*.x86_64.rpm` or `.aarch64.rpm` | `sudo dnf install ./kubeslop-*.rpm` |
| Flatpak | `kubeslop-*-linux-*.flatpak` | `flatpak install --user ./kubeslop-*.flatpak` |
| Other Linux | `kubeslop-*-linux-*.tar.gz` | `tar -xzf kubeslop-*.tar.gz --strip-components=1 -C ~/.local` |
| Windows | `kubeslop-*-windows-*.zip` | Unzip it anywhere and start `kubeslop.exe` |

Windows doesn't know the program, as it isn't signed. If SmartScreen says "Windows protected
your PC", choose **More info**, then **Run anyway**. The Windows downloads are new, so please open
an issue if they don't work.

### Opening it on macOS

kubeslop isn't signed with an Apple Developer ID or notarised by Apple. Both need a paid Apple
Developer account, which this project doesn't pay for. So the first time you open the app,
macOS says "Apple could not verify kubeslop is free of malware" and won't open it. To open it
anyway, do one of these, once:

- Choose **Done**. Then open **System Settings**, go to **Privacy & Security**, and scroll down
  to Security. Next to "kubeslop was blocked to protect your Mac", choose **Open Anyway** and
  confirm with your password or Touch ID.
- Or remove the mark the browser put on the download, which is what makes macOS check it:

  ```bash
  xattr -dr com.apple.quarantine /Applications/kubeslop.app
  ```

Right-clicking the app and choosing Open no longer gets past this, as of macOS 15. Each new
version has to be allowed again. Because it has no certificate, macOS may also ask again for
permissions it was given before, such as the keychain.

If you'd rather not do that, build it yourself, as below. What you build on your own Mac opens
without any of this.

## Build it yourself

Build it from a clone of this repository. Everything ends up in `target/packages/`.

### macOS

Needs [Rust](https://rustup.rs), Xcode's command line tools and Zig 0.17 (`brew install zig`).

```bash
script/build-macos --install
```

This builds `kubeslop.app` and puts it in `/Applications`. It is signed without a certificate,
which is enough to run it on the Mac that built it. Set `CODESIGN_IDENTITY` to use a certificate
from your keychain instead.

### Linux

Needs Docker. The packages are built in a container and fit the architecture you build on; choose
another with `--arch x86_64` or `--arch aarch64`.

```bash
script/build-linux            # all of them
script/build-linux deb        # or only some: tar, deb, rpm, flatpak
```

| System | Install |
|---|---|
| Debian 13, Ubuntu 24.04 and later | `sudo apt install ./target/packages/kubeslop_*.deb` |
| Fedora | `sudo dnf install ./target/packages/kubeslop-*.rpm` |
| Flatpak | `flatpak install --user ./target/packages/kubeslop-*.flatpak` |
| Anything else | `tar -xzf target/packages/kubeslop-*.tar.gz --strip-components=1 -C ~/.local` |

Drawing needs a Vulkan driver. On Debian 12 the window stayed black with its software renderer. The Flatpak runs sign-in helpers such as `gke-gcloud-auth-plugin`
outside its sandbox, because that is where they are installed.

### Windows

Needs [Rust](https://rustup.rs), [Zig 0.17](https://ziglang.org/download/) and Visual Studio or its
Build Tools with "Desktop development with C++".

```powershell
powershell -ExecutionPolicy Bypass -File script\build-windows.ps1
```

Unpack the zip anywhere and start `kubeslop.exe`.

## Install in a cluster

In a cluster, kubeslop is a small server that you open in the browser.

```bash
helm install kubeslop oci://ghcr.io/laspruca/charts/kubeslop --namespace kubeslop --create-namespace
kubectl --namespace kubeslop port-forward service/kubeslop 8080:80
```

Then open <http://localhost:8080>. Installed like this it can only read, and never reads Secrets, but
everybody who can reach the service sees the rest, so keep it behind the port-forward.

To share it, turn on `signIn`. People then sign in through your OpenID Connect provider, and
kubeslop acts as each of them, so your own role bindings decide what they can see and change. An
ingress can only be enabled together with it. The options are described in
[`values.yaml`](deploy/helm/kubeslop/values.yaml).

If something in front of it already decides who gets in, such as Cloudflare Access or a VPN, it can
be shared without `signIn` instead. List the names it is opened under in `hosts`, and set
`allowWithoutSignIn`. It then reads as its own service account, the same for everyone.

```yaml
hosts: [kubeslop.example.com]
allowWithoutSignIn: true
```

### Behind Cloudflare Access

Behind [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/policies/access/),
kubeslop can act as each person Access lets through instead, with the Cloudflare Access extension.
Access adds a token it signed to every request; the extension checks it against your team's keys,
and the server acts as whoever it names, so your role bindings decide what each of them may do.
Requests without a good token are refused, the page included, so nothing that gets around Access,
such as another pod, reaches the cluster.

```yaml
signIn:
  enabled: true
  method: extension
  extension: nz.laspruca.kubeslop.cloudflare-access
  host: kubeslop.example.com
  # Role bindings name cf:you@example.com and cf:admin. Only these groups are acted as.
  identityPrefix: "cf:"
  allowedGroups: ["cf:admin"]
extensions:
  - id: nz.laspruca.kubeslop.cloudflare-access
    version: 0.1.0
    config:
      teamDomain: your-team.cloudflareaccess.com
      # The application's Application Audience (AUD) tag.
      audience: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
      # Who may use kubeslop at all, by their token's claims. Without it, everybody Access lets
      # through; they can still do only what their role bindings allow.
      claims:
        custom:
          groups: admin
        country: [AU, NZ]
      # Which claims name who the server acts as: the user, and their groups.
      identity:
        user: email
        group: custom.groups
```

- **In Cloudflare Zero Trust**, the team domain is in *Settings* (it is also the `iss` of a
  token), and the AUD tag on the Access application's *Overview*. `claims` nests as the token
  does (keys can also be paths, as `custom.groups`); groups your identity provider adds as custom
  OIDC claims are under `custom`. A claim matches when it equals the value or, being a list, holds
  it; a list of values lets in any of them. Every claim named has to match.
- **`identity`** says which claims name the user (`email` unless it says otherwise, then
  `common_name` for service tokens) and their groups. Without `group`, no groups are acted as.
- **In the cluster**, bind roles to the prefixed names. With the values above, everybody in the
  `admin` group may do anything, without a binding for each of them:

  ```bash
  kubectl create clusterrolebinding kubeslop-cf-admin --clusterrole=cluster-admin --group=cf:admin
  ```

  or, read-only for one person: `--clusterrole=view --user=cf:you@example.com`. Somebody in several
  groups gets what all of their bindings allow. The chart lets the service account impersonate only
  the users and groups in `signIn.allowedUsers` and `signIn.allowedGroups` (all of them when
  empty); groups not named there are left out. With `actAsGroups: false` it may act as no group.

A connection ends when the token it was opened with runs out, and the page connects again with the
token Access gives it next.

### Extensions

Extensions add tabs and actions to objects, such as syncing an Argo CD Application, and sources of
usage history, such as Google Cloud Monitoring. They come from
[stores](https://github.com/LaSpruca/kubeslop-extensions). Helm releases are shown by an extension
too: it is built in and installed unless you take it away. On the desktop, install and uninstall
them from the **Extensions** page. A server installs only what its values list:

```yaml
builtinExtensions:
  nz.laspruca.kubeslop.helm: {}   # the default; set it to null to take Helm away
extensions:
  - id: nz.laspruca.kubeslop.argocd
    version: 0.1.0
    config:
      url: https://argocd.example.com
  - id: nz.laspruca.kubeslop.gcp
    version: 0.1.0
```

The chart turns the lists into a ConfigMap that the server watches, so a `helm upgrade` applies in
seconds without restarting it. Pulled packages are kept on a volume. Each extension acts as
whoever is looking, and its manifest limits that further, so an extension can never do more than
the person using it. To write one, see [`extensions/`](extensions/README.md).

To build the image yourself:

```bash
docker build --tag kubeslop .
```

## Development

```bash
cargo run -p app-desktop -- --demo     # the desktop app
script/build-web                       # the browser app, into dist/
script/build-web --demo                # the demo, which needs no server, into dist-demo/
cargo run -p services-server -- --kubeconfig ~/.kube/config   # serves it on localhost:8080
cargo test --workspace
```

Without Zig, add `--no-default-features` to use a simpler terminal core. On Linux, the packages that
building needs are listed in [`packaging/linux/Dockerfile`](packaging/linux/Dockerfile).

| Crate | |
|---|---|
| `services-api` | What the interface and the backend say to each other |
| `services` | The backend, which talks to clusters |
| `services-server` | Serves the backend and the browser app |
| `ui`, `editor` | The interface |
| `app-desktop`, `app-browser` | The two ways to run it |
| `extension-sdk` | Writes extensions |
| `extension-store` | Reads stores and installs extensions from them |
| `extension-argocd`, `extension-gcp`, `extension-cloudflare-access` | Argo CD, usage from Google Cloud Monitoring, and signing in with Cloudflare Access, published to the store from `extensions/` |

### Hosting the demo

Built with `--demo`, the browser app shows only the made-up clusters and never looks for a server,
so `dist-demo/` can be served by anything that serves files. Adding `?demo` to the address of a
real kubeslop server shows the same thing. To put it on Cloudflare:

```bash
script/build-web --demo
npx wrangler deploy --config deploy/cloudflare/wrangler.jsonc
```

It is served at kubeslop-demo.laspruca.nz, so set `CLOUDFLARE_ACCOUNT_ID` to the account that holds
that domain if Wrangler can see more than one. The module is about 15 MB, under Cloudflare's 25 MiB
limit for a file, and Cloudflare compresses it on the way out.

### Releasing

| Tag | Publishes |
|---|---|
| `app/v1.2.3` | `ghcr.io/laspruca/kubeslop:1.2.3` and `latest`, for x86-64 and ARM, and a GitHub release with the desktop app for every platform |
| `chart/v1.2.3` | `oci://ghcr.io/laspruca/charts/kubeslop`, version 1.2.3 |

The app's tag has to match `version` in `Cargo.toml`. A version with a suffix, such as
`1.2.3-rc.1`, becomes a pre-release. To try the desktop builds without releasing, start the
"Publish the downloads" workflow by hand. Its packages are kept with the run. Until the Windows
builds have worked once, a failed Windows build leaves those files out of the release rather than
stopping it. The chart installs the image named by
`appVersion` in `Chart.yaml`, so release the app first.

## Licence

[MIT](LICENSE). The bundled fonts, IBM Plex Sans and Lilex, have
[their](crates/ui/assets/fonts/IBMPlexSans-license.txt)
[own](crates/ui/assets/fonts/Lilex-license.txt).
