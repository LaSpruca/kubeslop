Put a kubeslop server behind [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/policies/access/)
and have it act as each person Access lets through, instead of as its own service account. Your
cluster's role bindings then decide what each of them may do.

## How it works

Access adds a token it signed to every request it lets through. The extension checks that token
against your team's published keys (its signature, which team issued it, which Access application
it's for, and that it hasn't run out) and tells the server who it names. The server then acts as
that person in the cluster, with Kubernetes impersonation: only the person, never the token's
groups, so role bindings name people.

- Requests without a good token are refused, the page included, so nothing that gets around Access
  reaches the cluster.
- You can narrow who may use kubeslop at all by the claims in their token, such as a group or a
  country. Everybody else gets a page saying they aren't allowed.
- A connection ends when its token runs out, and the page connects again with the next one.

It only runs on a server: the desktop app never asks it anything.

## Setting it up

In the server's Helm values:

```yaml
signIn:
  enabled: true
  method: extension
  extension: nz.laspruca.kubeslop.cloudflare-access
  host: kubeslop.example.com
  # Role bindings name people, as cf:you@example.com. Only they are acted as, and no groups.
  identityPrefix: "cf:"
  allowedUsers: ["cf:you@example.com"]
  actAsGroups: false
extensions:
  - id: nz.laspruca.kubeslop.cloudflare-access
    version: 0.1.0
    config:
      teamDomain: your-team.cloudflareaccess.com
      # The Access application's Application Audience (AUD) tag.
      audience: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
      # Optional: who may use kubeslop at all, by their token's claims.
      claims:
        custom.groups: admin
```

- **In Cloudflare Zero Trust**, the team domain is in *Settings*, and the AUD tag on the Access
  application's *Overview*. Claims your identity provider adds, such as groups, are under
  `custom`.
- **In the cluster**, bind roles to each person's prefixed name. For example, to let one person do
  anything:

  ```sh
  kubectl create clusterrolebinding kubeslop-you --clusterrole=cluster-admin --user=cf:you@example.com
  ```

## Settings

| Setting | What it does |
|---|---|
| `teamDomain` | Your team's domain, such as `your-team.cloudflareaccess.com`. Required. |
| `audience` | The Access application's AUD tag, or a list of them. Required. |
| `claims` | Only people whose token has these claims may use kubeslop. Each key is a dotted path into the token, such as `custom.groups` or `country`. A claim matches when it equals the value or, being a list, holds it; a list of values lets in any of them. Every claim named has to match. Without it, everybody Access lets through gets in, and can still do only what their role bindings allow. |

Service tokens sign in as their `common_name`.
