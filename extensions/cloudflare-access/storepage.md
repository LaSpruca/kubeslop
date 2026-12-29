Put a kubeslop server behind [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/policies/access/)
and have it act as each person Access lets through, instead of as its own service account. Your
cluster's role bindings then decide what each of them may do.

## How it works

Access adds a token it signed to every request it lets through. The extension checks that token
against your team's published keys (its signature, which team issued it, which Access application
it's for, and that it hasn't run out) and tells the server who it names and their groups. The
server then acts as that person in the cluster, with Kubernetes impersonation.

- Requests without a good token are refused, the page included, so nothing that gets around Access
  reaches the cluster.
- You can narrow who may use kubeslop at all, by email or group. Everybody else gets a page saying
  they aren't allowed.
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
  # Role bindings name cf:you@example.com and cf:admin. Only these groups are acted as.
  identityPrefix: "cf:"
  allowedGroups: ["cf:admin"]
extensions:
  - id: nz.laspruca.kubeslop.cloudflare-access
    version: 0.1.0
    config:
      teamDomain: your-team.cloudflareaccess.com
      # The Access application's Application Audience (AUD) tag.
      audience: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
      # Optional: who may use kubeslop at all.
      allowedGroups: [admin]
      allowedEmails: ["you@example.com"]
```

- **In Cloudflare Zero Trust**, the team domain is in *Settings*, and the AUD tag on the Access
  application's *Overview*. Groups reach the token through your identity provider's custom OIDC
  claims, as `custom.groups`; set `groupsClaim` if they are somewhere else.
- **In the cluster**, bind roles to the prefixed names. For example, everybody in `admin` may do
  anything:

  ```sh
  kubectl create clusterrolebinding kubeslop-cf-admin --clusterrole=cluster-admin --group=cf:admin
  ```

## Settings

| Setting | What it does |
|---|---|
| `teamDomain` | Your team's domain, such as `your-team.cloudflareaccess.com`. Required. |
| `audience` | The Access application's AUD tag, or a list of them. Required. |
| `allowedEmails` | Only these people may use kubeslop. An entry starting with `@`, such as `@example.com`, lets in a whole domain. |
| `allowedGroups` | Only people in these groups may use kubeslop. Without this or `allowedEmails`, everybody Access lets through gets in, and can still do only what their role bindings allow. |
| `groupsClaim` | Where the token keeps groups, as a dotted path. By default `custom.groups`, then `groups`. |

Service tokens sign in as their `common_name`.
