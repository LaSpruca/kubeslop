Put a kubeslop server behind [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/policies/access/)
and have it act as each person Access lets through, instead of as its own service account. Your
cluster's role bindings then decide what each of them may do.

## How it works

Access adds a token it signed to every request it lets through. The extension checks that token
against your team's published keys (its signature, which team issued it, which Access application
it's for, and that it hasn't run out) and tells the server who it names and, if you say which
claim holds them, their groups. The server then acts as that person in the cluster, with
Kubernetes impersonation, so a role bound to a group reaches everybody in it.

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
      # Optional: who may use kubeslop at all, by their token's claims.
      claims:
        custom:
          groups: admin
        country: [AU, NZ]
      # Which claims name the user and their groups.
      identity:
        user: email
        group: custom.groups
```

- **In Cloudflare Zero Trust**, the team domain is in *Settings*, and the AUD tag on the Access
  application's *Overview*. Claims your identity provider adds, such as groups, are under
  `custom`.
- **In the cluster**, bind roles to the prefixed names, of groups or people. For example, everybody
  in `admin` may do anything, without a binding for each of them:

  ```sh
  kubectl create clusterrolebinding kubeslop-cf-admin --clusterrole=cluster-admin --group=cf:admin
  ```

  Somebody in several groups gets what all of their bindings allow.

## Settings

| Setting | What it does |
|---|---|
| `teamDomain` | Your team's domain, such as `your-team.cloudflareaccess.com`. Required. |
| `audience` | The Access application's AUD tag, or a list of them. Required. |
| `claims` | Only people whose token has these claims may use kubeslop. Nest them as the token does, or write a key as a path such as `custom.groups`. A claim matches when it equals the value or, being a list, holds it; a list of values lets in any of them. Every claim named has to match. Without it, everybody Access lets through gets in, and can still do only what their role bindings allow. |
| `identity.user` | The claim naming who the server acts as, as a path. By default `email`, then `common_name` for service tokens. |
| `identity.group` | The claim holding their groups, one or a list, as a path such as `custom.groups`. Without it, no groups are acted as. |
