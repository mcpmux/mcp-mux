//! Optional declarative servers. Keep the CLI's own space file independent.
use crate::control::ControlState;
use anyhow::{ensure, Context, Result};
use mcpmux_gateway::server::{GatewayPolicy, LivePolicy};
use mcpmux_runtime::Runtime;
use serde::Deserialize;
use std::sync::Arc;
use std::{collections::BTreeMap, path::Path};
use zeroize::Zeroize;

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Grant {
    servers: Vec<String>,
}

fn expand(template: &str) -> Result<String> {
    let mut output = String::new();
    let mut rest = template;
    while let Some((prefix, reference)) = rest.split_once("${") {
        output.push_str(prefix);
        let (name, suffix) = reference
            .split_once('}')
            .context("unfinished secret reference")?;
        let value = zeroize::Zeroizing::new(if let Some(path) = name.strip_prefix("file:") {
            ensure!(
                Path::new(path).is_absolute(),
                "secret file must be absolute"
            );
            std::fs::read_to_string(path).context("reading secret file")?
        } else {
            ensure!(
                !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
                "invalid environment reference"
            );
            std::env::var(name).context("missing environment variable")?
        });
        let value = value.trim_end_matches(['\r', '\n']);
        ensure!(!value.is_empty(), "empty secret");
        output.push_str(value);
        rest = suffix;
    }
    output.push_str(rest);
    ensure!(
        !output.contains("${input:") && !output.contains(['\n', '\r', '\0']),
        "invalid secret value"
    );
    Ok(output)
}

#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub registry: bool,
    clients: Option<BTreeMap<String, Grant>>,
    servers: BTreeMap<String, Server>,
}

#[derive(Deserialize, serde::Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Server {
    command: Option<String>,
    args: Option<Vec<String>>,
    url: Option<String>,
    alias: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

impl Drop for Server {
    fn drop(&mut self) {
        for v in self.headers.values_mut().chain(self.env.values_mut()) {
            v.zeroize();
        }
    }
}
impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).context("reading gateway config")?;
        Self::parse(&raw)
    }

    fn parse(raw: &str) -> Result<Self> {
        let mut cfg: Self = toml::from_str(raw)
            .map_err(|e| anyhow::anyhow!("invalid gateway config: {}", e.message()))?;
        for (id, s) in &mut cfg.servers {
            ensure!(
                (s.url.is_some() || s.headers.is_empty())
                    && (s.command.is_some() || s.env.is_empty()),
                "wrong transport settings for {id}"
            );
            for value in s.headers.values_mut().chain(s.env.values_mut()) {
                *value = expand(value)?;
            }
            ensure!(
                id.starts_with(|c: char| c.is_ascii_lowercase())
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
                "invalid server id {id}"
            );
            match (&s.command, &s.url) {
                (Some(cmd), None) if !cmd.trim().is_empty() => (),
                (None, Some(raw)) if s.args.is_none() => {
                    let url = url::Url::parse(raw).context("invalid MCP URL")?;
                    ensure!(
                        matches!(url.scheme(), "http" | "https")
                            && url.has_host()
                            && url.username().is_empty()
                            && url.password().is_none()
                            && url.query().is_none()
                            && url.fragment().is_none(),
                        "expected HTTP(S) URL without credentials, query or fragment for {id}"
                    );
                }
                _ => anyhow::bail!("{id} needs either command and optional args or url"),
            }
        }
        Ok(cfg)
    }

    pub async fn sync(&self, runtime: &Runtime) -> Result<GatewayPolicy> {
        let space = runtime
            .repositories
            .space
            .get_default()
            .await?
            .context("missing default space")?
            .id;
        let path = runtime.data_dir.join("managed-servers.json");
        let repo = &runtime.repositories.installed_server;
        let managed = repo.list_by_source_file(&path).await?;
        // Keep existing installations tied to their space across a default
        // space change. Otherwise the next reload can silently move secrets.
        let space = match managed.first() {
            Some(row) => row.space_id.parse()?,
            None => space,
        };
        for (id, next) in &self.servers {
            if let Some(row) = repo.get_by_server_id(&space.to_string(), id).await? {
                ensure!(
                    managed.iter().any(|m| m.id == row.id),
                    "{id} already installed outside TOML"
                );
                if let Some(definition) = row.get_definition() {
                    let old_url = match definition.transport {
                        mcpmux_core::TransportConfig::Http { url, .. } => Some(url),
                        _ => None,
                    };
                    ensure!(
                        next.url == old_url,
                        "use a new server ID when changing the destination of {id}"
                    );
                }
            }
        }
        let mut doc = serde_json::json!({"mcpServers": self.servers});
        let inputs = mcpmux_core::move_literal_values_to_inputs(&mut doc);
        let content = serde_json::to_vec(&doc)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, content)?;
        std::fs::rename(tmp, &path)?;
        mcpmux_core::application::UserSpaceSyncService::new(repo.clone())
            .sync_from_file(&space.to_string(), &path)
            .await?;
        for item in inputs {
            let installed = repo
                .get_by_server_id(&space.to_string(), &item.server_id)
                .await?
                .context("missing managed server")?;
            let mut values = installed.input_values;
            values.extend(item.values);
            repo.update_inputs(&installed.id, values).await?;
        }
        Ok(GatewayPolicy {
            endpoints: self.servers.keys().map(|id| (id.clone(), space)).collect(),
            clients: self.clients.as_ref().map(|map| {
                map.iter()
                    .map(|(k, v)| (k.clone(), v.servers.clone()))
                    .collect()
            }),
        })
    }
}

pub async fn watch(
    path: std::path::PathBuf,
    mut current: Config,
    policy: LivePolicy,
    state: Arc<ControlState>,
) {
    let mut failed = false;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        let result: Result<()> = async {
            let next = Config::load(&path)?;
            if next == current {
                return Ok(());
            }
            ensure!(
                next.registry == current.registry,
                "registry changes require a restart"
            );
            let updated = next.sync(&state.runtime).await?;
            let previous = {
                let mut guard = policy.write().expect("gateway policy");
                std::mem::replace(&mut *guard, updated.clone())
            };
            for (id, space) in &previous.endpoints {
                if next.servers.get(id) != current.servers.get(id) {
                    state.pool_service.oauth_manager().cancel_flow(*space, id);
                    if next.servers.get(id).and_then(|s| s.url.as_ref())
                        != current.servers.get(id).and_then(|s| s.url.as_ref())
                    {
                        let _ = state.pool_service.disconnect_server(*space, id).await;
                    } else {
                        state.pool_service.remove_instance(*space, id);
                    }
                }
            }
            for (id, space) in updated.endpoints {
                if next.servers.get(&id) != current.servers.get(&id) {
                    if let Some(server) = state
                        .runtime
                        .repositories
                        .installed_server
                        .get_by_server_id(&space.to_string(), &id)
                        .await?
                    {
                        if server.enabled {
                            let _ = crate::control::handlers::enable_and_connect_server(
                                &state, space, &server,
                            )
                            .await;
                        }
                    }
                }
            }
            current = next;
            tracing::info!("Applied gateway configuration");
            Ok(())
        }
        .await;
        if result.is_err() && !failed {
            tracing::warn!("Configuration reload failed. Check TOML, secret references and restart-only settings. Use a new ID when changing a server URL.");
        }
        failed = result.is_err();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_before_sync() {
        let cfg = Config::parse("[servers.linear]\nurl='https://example.org/mcp'\n[servers.local]\ncommand='tool'\nargs=['run']").unwrap();
        assert!(!cfg.registry);
        assert_eq!(cfg.servers.len(), 2);
        for bad in [
            "[servers.'../a']\ncommand='x'",
            "[servers.a]\nurl='https://user:pass@example.org'",
            "[servers.a]\ncommand='x'\nurl='https://example.org'",
            "[servers.a]\ncommand='x'\narg=['x']",
            "registry=true",
        ] {
            assert!(Config::parse(bad).is_err());
        }
    }
}
