# Argo CD

Syncs, refreshes and inspects Argo CD Applications, through the Kubernetes API as whoever is
looking, never through Argo CD's own server: the cluster's RBAC decides who may do what. Built
from [`crates/extension-argocd`](../../crates/extension-argocd).

On every Application:

- **Sync**, **Refresh** and **Hard refresh** actions. Sync asks first, then starts a plain sync
  to the target revision, with the Application's own sync options.
- A **Sync** tab with whether it matches Git and is healthy, its sources, its resources linked to
  the objects they are, its last syncs, and a form to sync with a revision, pruning or as a dry
  run. Multi-source Applications sync each source to its own target revision, so the form asks
  for no revision.

A sync is a patch to the Application's `operation` field, as `argocd app sync` writes it, started
by `kubeslop`. While one is running, or asked for and not yet picked up by Argo CD, Sync isn't
offered again; the tab says how far the running one has got, and afterwards how it went.

Its one setting, `url`, is where Argo CD's web interface is, for an *Open in Argo CD* link:

```yaml
config:
  url: https://argocd.example.com
```
