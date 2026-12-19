# Run McpMux headless

This setup uses two Rust executables. The daemon owns SQLite and the gateway.
The CLI uses a local control socket. You can run both without Tauri, Node, a
desktop keyring or a registry account.

## Linux with Docker Compose

```sh
cp gateway.example.toml gateway.toml
# Edit gateway.toml and uncomment the servers you use.
docker compose up -d --build
docker compose exec gateway mcpmux-cli health
docker compose exec gateway mcpmux-cli servers list
docker compose exec gateway mcpmux-cli clients create "My laptop"
```

Save the printed API key in your client's secret store. Each client gets its
own key. Revoke one with `mcpmux-cli clients delete <client-id>`.

Compose uses Linux host networking so the gateway and its OAuth callback
stay on host loopback. The image runs as UID 10001. Its named volume holds
the database **and** encryption keys. Protect backups of the entire volume.
Use only trusted stdio commands. They run with the daemon's permissions and
network access. The image includes no JS or Python runtime. Extend the image
with any stdio binaries you need. Use absolute paths for stdio commands in the service.

## Native installation

```sh
cargo build --release --locked -p mcpmuxd -p mcpmux-cli
export PATH="$PWD/target/release:$PATH"
export MCPMUX_DATA_DIR="$HOME/.local/state/mcpmux-headless"
mcpmuxd --config "$PWD/gateway.toml" --key-provider file
```

Use the same data directory for CLI commands. On Linux you can append
`service install` to the daemon command to install a systemd user service.
See the [operations guide](manual/headless-daemon-operations.md).

## Configuration and access

```toml
registry = false

[servers.linear]
url = "https://mcp.linear.app/mcp"

[servers.local]
command = "/usr/local/bin/my-mcp-server"
args = ["--stdio"]
env = { KEY = "${file:/run/secrets/local_key}" }

[clients.mcp_abcd1234]
servers = ["linear"]
```

Use lowercase ASCII IDs starting with a letter, followed by letters, digits
or hyphens. Each server accepts an optional tool prefix via `alias`.
Keep credentials out of the file and command arguments. Use OAuth for
protected remote servers. URLs must be HTTP(S) without user info, query or
fragment. Use HTTPS outside loopback.

Use `${NAME}` or `${file:/absolute/path}` inside header and environment values.
Make those variables and files available to the daemon. File contents have
trailing line endings stripped. Resolved values go into the encrypted input
store. The daemon checks TOML and referenced files every three seconds.
Invalid syntax or missing secrets skip the reload. Restart to change registry
mode or process environment. If an editor replaces a single bind-mounted
file by renaming it, recreate the container to pick up the new inode.
Use a new server ID when switching providers to avoid reusing credentials.

At startup the daemon syncs these definitions to the default Space. Removing
an entry uninstalls that managed server. Use an empty `[servers]` table to
remove all managed servers. CLI-created entries are separate. Keep the
configuration path and default Space stable. Starting without `--config`
keeps installed definitions, restores upstream registry defaults and serves
only the aggregate route. Set `registry = true`
to enable catalog discovery with a config file.

Send `Authorization: Bearer <client-key>` on every Streamable HTTP request.

| Path | Visible features |
| --- | --- |
| `/mcp` | All features granted by the resolved workspace |
| `/servers/linear/mcp` | Granted Linear tools, prompts and resources |
| `/servers/local/mcp` | Granted local features |

Paths have independent MCP sessions and retain qualified tool names. A path
restricts the request, **not the key**. The same key can use other paths
within its grants unless you set client limits.

Use the exact client ID from `mcpmux-cli clients list`. With a `[clients]` table, unlisted
clients have no servers, `servers = []` denies all and `servers = ["*"]`
preserves normal grants. Removing the entire table lifts that restriction.
Limits apply to existing sessions on both types of URL.
Server IDs apply across spaces, so pin a client to a space when needed.

Check the Starter feature set before sharing a key.
New profiles may include every tool automatically. For manual grants, run
`mcpmux-cli feature-sets list` and then
`mcpmux-cli feature-sets include <set-id> --server linear` after discovery.

## CLI OAuth

From your workstation, connect to the Linux host with both loopback forwards.

```sh
ssh -o ExitOnForwardFailure=yes -L 45818:127.0.0.1:45818 -L 45819:127.0.0.1:45819 user@host
# In that remote shell, from the Compose directory
docker compose exec gateway mcpmux-cli servers auth linear
```

Open the printed authorization link locally while SSH stays connected.
Check the URL's redirect_uri. If the daemon chose a different callback port
because 45819 was busy, forward that port on both sides before opening the link.
The client can now use `http://127.0.0.1:45818/servers/linear/mcp` over SSH.
The daemon stores upstream credentials and uses refresh tokens when available.
When consent is revoked or the provider refuses refresh, run the auth command
again. Treat the printed URL as sensitive.

## Verification

```sh
cargo test --locked -p tests --test oauth
cargo test --locked -p mcpmuxd -p mcpmux-cli -p mcpmux-gateway -p mcpmux-runtime
python3 scripts/headless-smoke.py
```

The smoke test starts two local stdio servers and changes client permissions during an open session.
