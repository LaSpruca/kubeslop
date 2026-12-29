---
screenshots:
  - src: ./img/usage.png
    alt: CPU and memory charts on a Deployment
---

CPU and memory history on GKE, straight from Google Cloud Monitoring: no Prometheus to run.
kubeslop draws the same usage charts it draws from Prometheus, with each container's requests and
limits beside what it used.

## How it signs in

kubeslop signs its requests to Google for it. On the desktop it uses your Google sign-in (the one
`gcloud` uses); in a cluster, the server's workload identity. The extension never sees a token, and
it can reach only `monitoring.googleapis.com` and the metadata server.

## When it's used

On clusters it recognises as GKE. Where a cluster also has Prometheus, kubeslop asks this first and
falls back to Prometheus when it has nothing to say.
