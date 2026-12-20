# Local web console

The optional console runs inside `mcpmuxd`. Its HTML, JavaScript and CSS are
embedded in the binary. It listens on **127.0.0.1:45820** separately from MCP.
An administrator can launch commands as the daemon user. Only give the token
to trusted operators. MCP API keys cannot sign in to the console.

Build with `cargo build --locked --release -p mcpmuxd`. Start with a private token file.

```sh
umask 077
mkdir -p "$HOME/.config/mcpmux"
export MCPMUX_ADMIN_TOKEN_FILE="$HOME/.config/mcpmux/admin.token"
test -e "$MCPMUX_ADMIN_TOKEN_FILE" || openssl rand -hex 32 > "$MCPMUX_ADMIN_TOKEN_FILE"
export MCPMUX_WEB_CALLBACK=1
target/release/mcpmuxd --key-provider file
```

Open [the console](http://127.0.0.1:45820) and paste the token from the file.
The browser keeps it in memory until sign-out or reload. Replace the file
and recreate the container or restart the daemon to rotate it. Omit
`MCPMUX_ADMIN_TOKEN_FILE` to disable the console. Native installations can
set `MCPMUX_ADMIN_PORT` to change the listener port.

- **Servers, Catalog, Library and Built-ins** manage installations, features,
  credentials, restarts and upstream sign-in.
- **Clients, Credentials and Approvals** manage keys, space locks,
  reusable credential profiles, tool requests and incoming OAuth consent.
  Review the client ID and callback before approving a request you initiated.
  Follow the return link in the browser on the client machine. The web
  console supports HTTPS and loopback HTTP callbacks.
- **Spaces, Feature sets and Workspaces** manage routing and grants.
  **Logs, Configuration and Diagnostics** cover troubleshooting, retention,
  import and export. Paste JSON to preview changes before applying them, or
  supply a path on the daemon host or inside its container.

Desktop tray, native file dialogs, OS integration and desktop updates remain
in Tauri. Manage process startup, deployment secrets and listener settings
on the host. This is a single-operator console with no per-admin roles.

### Browser sign-in and notifications

Select **Authenticate** or open `/auth/linear` on the console. With
`MCPMUX_WEB_CALLBACK=1` the upstream redirect is
`http://127.0.0.1:45820/oauth2redirect`. The daemon reconnects after
authorization and refreshes expiring tokens when the provider permits it.
Providers may require registering the exact callback. For a remote host
forward port 45820, or put the console behind a private HTTPS reverse proxy
and set `MCPMUX_ADMIN_ORIGIN` to its exact origin, e.g.
`https://admin.example.com` without a trailing slash. Preserve the browser
Origin header, keep query strings out of access logs and restrict access to
operators. Keep the management listener separate from the public MCP proxy.

Set `MCPMUX_AUTH_WEBHOOK` to an HTTPS or loopback receiver to get JSON POSTs
with `event` (`auth_required`), `space_id`, `server_id` and `url` (null without
the console). The daemon polls every 15 seconds, retries failed delivery
and suppresses repeat alerts during the same observed sign-in episode.
Restarting resets deduplication. The signal depends on the server entering
the auth-required state. It cannot predict provider revocations.
