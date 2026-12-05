# Connect an external MCP client to Factory

An externally started Warpforge daemon can serve owner-authenticated Streamable HTTP on a loopback port. This build exposes four read-only tools `health`, `get_quotas`, `list_tasks` and `get_task`. The external catalog and OAuth discovery advertise only the configured read scope. Native Factory and the internal agent bridge keep their usual connections.

## Configure the listener

Keep the configuration in a private directory with mode `0700` and use mode `0600` for the file. The OAuth application client ID pins the Auth0 access token's `azp` claim, alongside the exact issuer, API audience and owner subject. The `audience` defaults to `resource` when omitted.

```json
{
  "port": 8787,
  "resource": "https://your-canonical-resource.example/mcp",
  "issuer": "https://your-auth0-domain.example/",
  "jwks": "https://your-auth0-domain.example/.well-known/jwks.json",
  "owner_subject": "auth0|your-owner-subject",
  "oauth_client_id": "your-existing-auth0-application-client-id",
  "read_scope": "paos:read",
  "repository": "owner/repository",
  "project": "exact-registered-project-name",
  "project_path": "/absolute/canonical/path/to/pilot-checkout",
  "base": "main",
  "checks": []
}
```

For a pilot, set `WARPFORGE_HOME` to a separate private state directory and start `warpforge daemon --owner external --external-mcp /absolute/private/config.json`. Use a free loopback port first. A read-only pilot can start without registering a Git checkout. Keep GitHub and provider API overrides out of the daemon environment.

Check the protected-resource metadata at `http://127.0.0.1:8787/.well-known/oauth-protected-resource/mcp`. An unauthenticated POST to `/mcp` must return HTTP 401 with the metadata URL in `WWW-Authenticate`. The daemon also supports the configured Secure MCP Tunnel resource path of the form `/v1/mcp/tunnel_<id>` and the corresponding well-known discovery path.

## Reuse a PAOS Secure MCP Tunnel

1. Copy the existing PAOS resource URI, issuer, JWKS URI, API audience, owner subject and read scope into the Warpforge config. Use the existing Auth0 application's Client ID. The daemon needs no OAuth client secret or tunnel key. Keep the existing Auth0 callback and delegated API settings.
2. Confirm PAOS is idle and take an online backup of its SQLite database and a private copy of its configuration. Keep the tunnel client connected. It continues forwarding the same loopback URL, typically `http://127.0.0.1:8787/mcp`.
3. Stop the PAOS controller, then run Warpforge on the previously occupied port. Compare live discovery and the 401 challenge through the existing tunnel. Use `health` from the existing ChatGPT connection and refresh its OAuth authorization if needed. Confirm that there are four read-only tools.
4. To roll back, stop the Warpforge instance and restart the original PAOS controller on the same port. Use the existing PAOS database and settings. The backup is available for separate recovery if needed.

See the [Secure MCP Tunnel guide](https://developers.openai.com/api/docs/guides/secure-mcp-tunnels) and the [OpenAI OAuth guide](https://developers.openai.com/plugins/build/auth).

## External verification and publication

Previously stored approvals cannot authorize a remote push or Draft PR in this build. External agent dispatch and remote publication are held pending enforceable agent isolation and verified repository protection. Retain any existing local candidate and use the native interface to inspect the worktree.

Local verification rejects missing or changed authority, requires a candidate commit matching the complete reviewed tree and restricts candidate changes to owner-configured paths. Checks run from a detached checkout with a private home and temporary directory on macOS, with network access blocked. Any dependency setup must be an explicit, offline step. Configure Node tests directly as `node --test --test-reporter=tap` with trusted selection. Remote service installation and browser verification that needs a listening socket cannot run in this sandbox. Check logs remain local.
