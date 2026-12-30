# Start mcpmuxd at boot on macOS

A system LaunchDaemon can start before the first GUI login. It runs the
gateway as the chosen account. FileVault still requires disk unlock.
Use one daemon per data directory. Avoid sharing a port with the desktop app.

Build the daemon and CLI, then copy them outside the source checkout.

```sh
cargo build --locked --release -p mcpmuxd -p mcpmux-cli
root="$HOME/Library/Application Support/McpMuxHeadless"
mkdir -p "$root/bin" "$root/logs"
chmod 700 "$root"
install -m 755 target/release/mcpmuxd target/release/mcpmux-cli "$root/bin/"
```

Save the following as `org.mcpmux.daemon.plist`. Replace `alice` and
`/Users/alice` with the account and absolute home directory. Include any
directories your stdio commands need in PATH. The daemon inherits the
service environment and skips interactive shell startup files.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>Label</key><string>org.mcpmux.daemon</string>
  <key>UserName</key><string>alice</string>
  <key>ProgramArguments</key><array>
    <string>/Users/alice/Library/Application Support/McpMuxHeadless/bin/mcpmuxd</string>
    <string>--data-dir</string><string>/Users/alice/Library/Application Support/McpMuxHeadless/state</string>
    <string>--key-provider</string><string>file</string>
    <string>--log-dir</string><string>/Users/alice/Library/Application Support/McpMuxHeadless/logs</string>
  </array>
  <key>EnvironmentVariables</key><dict>
    <key>HOME</key><string>/Users/alice</string>
    <key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>Umask</key><integer>63</integer>
</dict></plist>
```

The file provider works without unlocking a login keychain. Protect the
entire state directory, which contains both the database and its keys.
Only install a plist you trust. Confirm UserName is an unprivileged account.

```sh
job=/Library/LaunchDaemons/org.mcpmux.daemon.plist
plutil -lint org.mcpmux.daemon.plist
sudo install -o root -g wheel -m 644 org.mcpmux.daemon.plist "$job"
sudo launchctl bootstrap system "$job"
launchctl print system/org.mcpmux.daemon
"$root/bin/mcpmux-cli" --data-dir "$root/state" health
```

To stop and remove automatic startup while keeping the data, run

```sh
sudo launchctl bootout system/org.mcpmux.daemon
sudo rm /Library/LaunchDaemons/org.mcpmux.daemon.plist
```
