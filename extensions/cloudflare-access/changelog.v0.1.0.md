---
date: 2026-12-29
---

The first version.

- Signs people in to a kubeslop server from the token Cloudflare Access adds to each request, and
  the server acts as each of them in the cluster.
- Checks the token's RS256 signature against the team's keys (fetched again for a key it hasn't
  seen), its issuer, its audience and its expiry, with a minute's leeway.
- Optional `claims`: lets in only people whose token has them, such as `custom: {groups: admin}`.
- `identity` says which claims name the user and their groups, so roles can be bound to groups.
