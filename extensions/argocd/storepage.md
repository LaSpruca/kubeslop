---
screenshots:
  - src: ./img/sync-tab.png
    alt: The Sync tab on an Application, with one resource out of sync
---

Sync, refresh and inspect Argo CD Applications without leaving kubeslop. Everything goes through
the Kubernetes API as whoever is looking, never through Argo CD's own server, so your cluster's
RBAC decides who may sync what.

## On every Application

- **Sync**, **Refresh** and **Hard refresh** actions. Sync asks first, then starts a plain sync
  to the target revision, with the Application's own sync options.
- A **Sync** tab: whether it matches Git and is healthy, its sources, its resources linked to the
  objects they are, its last syncs, and a form to sync to a revision, with pruning, or as a dry run.
- Multi-source Applications sync each source to its own target revision.

While a sync is running, or asked for and not yet picked up by Argo CD, Sync isn't offered again.
The tab says how far the running one has got, and afterwards how it went.

## Settings

`url` is where Argo CD's web interface is, for an *Open in Argo CD* link:

```yaml
config:
  url: https://argocd.example.com
```
