# Runbook: register a sandbox's WorkOS redirect URI

Signing in to a sandboxed stack goes through **preprod WorkOS**. WorkOS only redirects back to a
URI registered on the environment, so a new sandbox cannot complete a login until somebody
registers its hostname. This is a **once-per-workspace human step**, and it is the new manual step
[ADR 0002](../decisions/0002-runtime-daytona.md) §14 names.

Once per *workspace*, not once per launch: the sandbox is long-lived and its preview hostname is
stable across stop/start. You repeat this only if the sandbox is deleted and recreated, because a
new sandbox id means a new hostname.

## Steps

1. Get the sandbox id from the launch record or from `repobox stack status --json`.
2. Compose the URI. The frontend is on port 8080:

   ```
   https://8080-<sandboxId>.daytonaproxy01.net/auth/workos/callback
   ```

   Confirm the path against the frontend's own `NEXT_PUBLIC_WORKOS_REDIRECT_URI` rather than
   trusting this line if the route has since moved.
3. In the WorkOS dashboard, on the **preprod** environment, add that exact URI to the redirect
   URIs list. Exact string, no trailing slash, `https` only.
4. Sign in against the sandbox. A `redirect_uri` mismatch error means step 3 did not match byte for
   byte; nothing else in the stack produces it.

## Do not use a wildcard

`daytonaproxy01.net` is a **shared proxy domain**: every Daytona sandbox in every organization
lives under it. A wildcard redirect URI on that parent domain would let any sandbox anyone runs
receive our preprod authorization codes. Register the exact host, one at a time.

The fix that removes the per-sandbox step is a **custom preview domain** we control, which makes a
wildcard safe because the parent domain is ours. Until that exists, this runbook is the price of a
new sandbox identity.

## Related

- A signed preview URL is **not** usable here. It is opaque, expiring and port-scoped, and a
  callback that expires with a token is worse than none (ADR 0002 §13).
- `--public` changes who can reach the hostname; it does not change what WorkOS will redirect to.
