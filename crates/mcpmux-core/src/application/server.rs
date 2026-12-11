//! Server Application Service
//!
//! Manages server installation and configuration with automatic event emission.

use anyhow::{anyhow, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;

use crate::domain::{
    config::UserServerEntry, DomainEvent, InstallationSource, InstalledServer, ServerDefinition,
    ServerSource, TransportConfig,
};
use crate::event_bus::EventSender;
use crate::repository::{
    CredentialProfileRepository, CredentialRepository, InstalledServerRepository,
    OutboundOAuthRepository, ServerFeatureRepository,
};
use crate::service::private_library::{
    read_private_file_capped, write_private_json_atomic, MAX_LIBRARY_BYTES,
};

/// Application service for server installation and management
pub struct ServerAppService {
    server_repo: Arc<dyn InstalledServerRepository>,
    feature_repo: Option<Arc<dyn ServerFeatureRepository>>,
    credential_repo: Option<Arc<dyn CredentialRepository>>,
    credential_profile_repo: Option<Arc<dyn CredentialProfileRepository>>,
    outbound_oauth_repo: Option<Arc<dyn OutboundOAuthRepository>>,
    event_sender: EventSender,
}

impl ServerAppService {
    pub fn new(
        server_repo: Arc<dyn InstalledServerRepository>,
        feature_repo: Option<Arc<dyn ServerFeatureRepository>>,
        credential_repo: Option<Arc<dyn CredentialRepository>>,
        event_sender: EventSender,
    ) -> Self {
        Self {
            server_repo,
            feature_repo,
            credential_repo,
            credential_profile_repo: None,
            outbound_oauth_repo: None,
            event_sender,
        }
    }

    /// Wire the central credential profile repository to validate profile links
    /// and prevent duplicating profile-managed secrets into `installed_servers`.
    pub fn with_credential_profile_repo(
        mut self,
        repo: Arc<dyn CredentialProfileRepository>,
    ) -> Self {
        self.credential_profile_repo = Some(repo);
        self
    }

    /// Also delete the server's OAuth client registration on uninstall. It may
    /// hold a client secret the authorization server still accepts.
    pub fn with_outbound_oauth_repo(mut self, repo: Arc<dyn OutboundOAuthRepository>) -> Self {
        self.outbound_oauth_repo = Some(repo);
        self
    }

    /// List all installed servers
    pub async fn list(&self) -> Result<Vec<InstalledServer>> {
        self.server_repo.list().await
    }

    /// List servers for a specific space
    pub async fn list_for_space(&self, space_id: &str) -> Result<Vec<InstalledServer>> {
        self.server_repo.list_for_space(space_id).await
    }

    /// Get a server by space and server ID
    pub async fn get(&self, space_id: &str, server_id: &str) -> Result<Option<InstalledServer>> {
        self.server_repo.get_by_server_id(space_id, server_id).await
    }

    /// Install a server from registry
    ///
    /// Emits: `ServerInstalled`
    pub async fn install(
        &self,
        space_id: Uuid,
        server_id: &str,
        definition: &ServerDefinition,
        input_values: HashMap<String, String>,
    ) -> Result<InstalledServer> {
        let space_id_str = space_id.to_string();

        // Check if already installed
        if self
            .server_repo
            .get_by_server_id(&space_id_str, server_id)
            .await?
            .is_some()
        {
            return Err(anyhow!("Server already installed in this space"));
        }

        // Create installation (disabled by default, user must enable)
        // Cache the definition for offline use
        let source = match &definition.source {
            ServerSource::PrivateLibrary => InstallationSource::PrivateLibrary,
            _ => InstallationSource::Registry,
        };
        let server = InstalledServer::new(&space_id_str, server_id)
            .with_inputs(input_values)
            .with_definition(definition)
            .with_source(source)
            .with_enabled(false);

        self.server_repo.install(&server).await?;

        info!(
            space_id = %space_id,
            server_id = server_id,
            "[ServerAppService] Installed server"
        );

        // Emit event
        self.event_sender.emit(DomainEvent::ServerInstalled {
            space_id,
            server_id: server_id.to_string(),
            server_name: definition.name.clone(),
        });

        Ok(server)
    }

    /// Uninstall a server
    ///
    /// For UserConfig servers, this also removes the entry from the source JSON file.
    /// For Registry/ManualEntry servers, this only removes the database record.
    ///
    /// Emits: `ServerUninstalled`
    pub async fn uninstall(&self, space_id: Uuid, server_id: &str) -> Result<()> {
        let space_id_str = space_id.to_string();

        let server = self
            .server_repo
            .get_by_server_id(&space_id_str, server_id)
            .await?
            .ok_or_else(|| anyhow!("Server not installed"))?;

        // Source-aware cleanup: remove from config file if UserConfig
        if let InstallationSource::UserConfig { file_path } = &server.source {
            // The Space files live in one directory; another process may be
            // editing this one (see `lock_space_files`), so the edit holds
            // the lock. Busy: fail before anything is removed, and let the
            // user retry. Not lockable at all (a read-only directory): the
            // file cannot be edited either, so the row goes with a warning,
            // as a failed edit always did. A missing file needs no lock.
            let locked = match file_path.parent().filter(|_| file_path.exists()) {
                Some(dir) => match crate::lock_space_files(dir).await {
                    Ok(lock) => Some(lock),
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                        return Err(anyhow!(
                            "cannot remove {server_id} from {} now: {e}",
                            file_path.display()
                        ));
                    }
                    Err(e) => {
                        warn!(
                            server_id = server_id,
                            file = %file_path.display(),
                            error = %e,
                            "Cannot lock the config file; leaving it unchanged"
                        );
                        None
                    }
                },
                None => None,
            };
            let edit = if locked.is_some() || !file_path.exists() {
                Self::remove_from_config_file(file_path, server_id)
            } else {
                Err(anyhow!("the config file could not be locked"))
            };
            drop(locked);
            if let Err(e) = edit {
                warn!(
                    server_id = server_id,
                    file = %file_path.display(),
                    error = %e,
                    "Failed to remove server from config file"
                );
                // Continue with uninstall anyway - don't fail the whole operation
            } else {
                info!(
                    server_id = server_id,
                    file = %file_path.display(),
                    "Removed server from config file"
                );
            }
        }

        // Delete discovered features
        if let Some(ref feature_repo) = self.feature_repo {
            if let Err(e) = feature_repo
                .delete_for_server(&space_id_str, server_id)
                .await
            {
                warn!(
                    server_id = server_id,
                    error = %e,
                    "Failed to delete server features"
                );
            }
        }

        // Delete all credentials for this server
        if let Some(ref cred_repo) = self.credential_repo {
            if let Err(e) = cred_repo.delete_all(&space_id, server_id).await {
                warn!(
                    server_id = server_id,
                    error = %e,
                    "Failed to delete server credentials"
                );
            }
        }

        // Delete the OAuth client registration. Logout keeps it so the next sign-in
        // can reuse the client; uninstalling shouldn't leave its client secret behind.
        if let Some(ref oauth_repo) = self.outbound_oauth_repo {
            if let Err(e) = oauth_repo.delete(&space_id, server_id).await {
                warn!(
                    server_id = server_id,
                    error = %e,
                    "Failed to delete OAuth client registration"
                );
            }
        }

        // Uninstall from database
        self.server_repo.uninstall(&server.id).await?;

        info!(
            space_id = %space_id,
            server_id = server_id,
            source = ?server.source,
            "[ServerAppService] Uninstalled server"
        );

        // Emit event
        self.event_sender.emit(DomainEvent::ServerUninstalled {
            space_id,
            server_id: server_id.to_string(),
        });

        Ok(())
    }

    /// Remove a server entry from a JSON config file
    fn remove_from_config_file(file_path: &std::path::Path, server_id: &str) -> Result<()> {
        // Read current config
        let content = std::fs::read_to_string(file_path)
            .map_err(|e| anyhow!("Failed to read config file: {}", e))?;

        // Parse as JSON
        let mut config: serde_json::Value =
            serde_json::from_str(&content).map_err(|e| anyhow!("Failed to parse config: {}", e))?;

        // Get mcpServers object
        let servers = config
            .get_mut("mcpServers")
            .and_then(|v| v.as_object_mut())
            .ok_or_else(|| anyhow!("Config file missing mcpServers object"))?;

        // Remove server
        if servers.remove(server_id).is_none() {
            // Server not found in file - this is fine, might already be removed
            return Ok(());
        }

        // Write back the modified config
        let new_content = serde_json::to_string_pretty(&config)
            .map_err(|e| anyhow!("Failed to serialize config: {}", e))?;

        std::fs::write(file_path, new_content)
            .map_err(|e| anyhow!("Failed to write config file: {}", e))?;

        Ok(())
    }

    /// Update server configuration (inputs, env overrides, args, headers)
    ///
    /// Emits: `ServerConfigUpdated`
    #[allow(clippy::too_many_arguments)]
    pub async fn update_config(
        &self,
        space_id: Uuid,
        server_id: &str,
        input_values: HashMap<String, String>,
        env_overrides: Option<HashMap<String, String>>,
        args_append: Option<Vec<String>>,
        extra_headers: Option<HashMap<String, String>>,
        credential_profile_id: Option<Option<Uuid>>,
    ) -> Result<InstalledServer> {
        let space_id_str = space_id.to_string();

        let mut server = self
            .server_repo
            .get_by_server_id(&space_id_str, server_id)
            .await?
            .ok_or_else(|| anyhow!("Server not installed"))?;

        let effective_profile_id = match credential_profile_id {
            Some(profile_ref) => profile_ref,
            None => server.credential_profile_id,
        };

        let mut cleaned_input_values = input_values;

        // Validate profile link (exists + matches server_id) and ensure keys owned
        // by the profile are not duplicated into `installed_servers.input_values`.
        if let Some(pid) = effective_profile_id {
            if let Some(ref profile_repo) = self.credential_profile_repo {
                let summary = profile_repo
                    .get_summary(&pid)
                    .await?
                    .ok_or_else(|| anyhow!("Credential profile not found: {pid}"))?;
                if summary.server_id != server.server_id {
                    return Err(anyhow!(
                        "Credential profile '{}' belongs to server '{}' and cannot be linked to '{}'",
                        summary.name,
                        summary.server_id,
                        server.server_id
                    ));
                }
                for key in &summary.input_keys {
                    cleaned_input_values.remove(key);
                }
            }
        }

        server.input_values = cleaned_input_values;
        if let Some(profile_ref) = credential_profile_id {
            server.credential_profile_id = profile_ref;
        }
        if let Some(env) = env_overrides {
            server.env_overrides = env;
        }
        if let Some(args) = args_append {
            server.args_append = args;
        }
        if let Some(headers) = extra_headers {
            server.extra_headers = headers;
        }
        server.updated_at = chrono::Utc::now();

        self.server_repo.update(&server).await?;

        info!(
            space_id = %space_id,
            server_id = server_id,
            "[ServerAppService] Updated server config"
        );

        // Emit event
        self.event_sender.emit(DomainEvent::ServerConfigUpdated {
            space_id,
            server_id: server_id.to_string(),
        });

        Ok(server)
    }

    /// Enable a server
    ///
    /// Emits: `ServerEnabled`
    pub async fn enable(&self, space_id: Uuid, server_id: &str) -> Result<()> {
        let space_id_str = space_id.to_string();

        let server = self
            .server_repo
            .get_by_server_id(&space_id_str, server_id)
            .await?
            .ok_or_else(|| anyhow!("Server not installed"))?;

        self.server_repo.set_enabled(&server.id, true).await?;

        info!(
            space_id = %space_id,
            server_id = server_id,
            "[ServerAppService] Enabled server"
        );

        // Emit event
        self.event_sender.emit(DomainEvent::ServerEnabled {
            space_id,
            server_id: server_id.to_string(),
        });

        Ok(())
    }

    /// Disable a server
    ///
    /// Emits: `ServerDisabled`
    pub async fn disable(&self, space_id: Uuid, server_id: &str) -> Result<()> {
        let space_id_str = space_id.to_string();

        let server = self
            .server_repo
            .get_by_server_id(&space_id_str, server_id)
            .await?
            .ok_or_else(|| anyhow!("Server not installed"))?;

        self.server_repo.set_enabled(&server.id, false).await?;

        info!(
            space_id = %space_id,
            server_id = server_id,
            "[ServerAppService] Disabled server"
        );

        // Emit event
        self.event_sender.emit(DomainEvent::ServerDisabled {
            space_id,
            server_id: server_id.to_string(),
        });

        Ok(())
    }

    /// Update OAuth connected status
    pub async fn set_oauth_connected(
        &self,
        space_id: Uuid,
        server_id: &str,
        connected: bool,
    ) -> Result<()> {
        let space_id_str = space_id.to_string();

        let server = self
            .server_repo
            .get_by_server_id(&space_id_str, server_id)
            .await?
            .ok_or_else(|| anyhow!("Server not installed"))?;

        self.server_repo
            .set_oauth_connected(&server.id, connected)
            .await?;

        info!(
            space_id = %space_id,
            server_id = server_id,
            connected = connected,
            "[ServerAppService] Updated OAuth status"
        );

        Ok(())
    }

    /// List all installations across Spaces linked to a Private Library server ID.
    pub async fn list_private_installations(
        &self,
        server_id: &str,
    ) -> Result<Vec<InstalledServer>> {
        let matching = self.server_repo.list_by_server_id(server_id).await?;
        Ok(matching
            .into_iter()
            .filter(|s| s.is_from_private_library())
            .collect())
    }

    /// Propagate an updated Private Library `ServerDefinition` to all Spaces
    /// installed from it, preserving each Space's inputs, overrides, and enabled state.
    pub async fn propagate_private_definition(
        &self,
        definition: &ServerDefinition,
    ) -> Result<Vec<InstalledServer>> {
        let targets = self.list_private_installations(&definition.id).await?;
        if targets.is_empty() {
            return Ok(Vec::new());
        }

        let cached_def = serde_json::to_string(definition)?;
        let mut updated = Vec::with_capacity(targets.len());

        for mut server in targets {
            self.server_repo
                .update_cached_definition(
                    &server.id,
                    Some(definition.name.clone()),
                    Some(cached_def.clone()),
                )
                .await?;
            server.server_name = Some(definition.name.clone());
            server.cached_definition = Some(cached_def.clone());

            if let Ok(space_uuid) = Uuid::parse_str(&server.space_id) {
                self.event_sender.emit(DomainEvent::ServerConfigUpdated {
                    space_id: space_uuid,
                    server_id: server.server_id.clone(),
                });
            }
            updated.push(server);
        }

        info!(
            server_id = %definition.id,
            spaces = updated.len(),
            "[ServerAppService] Propagated private library definition"
        );

        Ok(updated)
    }

    /// Detach an installed server into `<spaces_dir>/<space_id>.json` (`UserConfig`)
    /// so it can be customized structurally for this Space alone without receiving
    /// future Private Library / Registry updates. Preserves all inputs and overrides.
    pub async fn detach_to_user_config(
        &self,
        space_id: Uuid,
        server_id: &str,
        spaces_dir: &std::path::Path,
    ) -> Result<InstalledServer> {
        let space_id_str = space_id.to_string();
        let mut server = self
            .server_repo
            .get_by_server_id(&space_id_str, server_id)
            .await?
            .ok_or_else(|| anyhow!("Server not installed"))?;

        if server.is_from_user_config() {
            return Ok(server);
        }

        // UserSpaceSyncService normalizes JSON map keys with
        // `UserServerEntry::normalize_server_id` (which strips `/`, `_`, etc.).
        // If `server_id` does not round-trip unchanged, the next file-watcher
        // sync would treat the existing DB row as deleted and permanently wipe
        // its encrypted credentials.
        if UserServerEntry::normalize_server_id(server_id) != server_id {
            return Err(anyhow!(
                "Cannot detach server '{}' to a Space config file because its ID contains characters that cannot round-trip in Space JSON",
                server_id
            ));
        }

        let definition = server
            .get_definition()
            .ok_or_else(|| anyhow!("Server {} has no cached definition", server_id))?;

        let space_config_path = crate::get_space_config_path(spaces_dir, &space_id_str)
            .map_err(|e| anyhow!("Invalid space id: {e}"))?;

        // Read, change and write under the lock other processes edit it with.
        let _files = crate::lock_space_files(spaces_dir).await?;
        let mut doc = read_space_config_doc(&space_config_path)?;
        let servers_map = ensure_mcp_servers_object_mut(&mut doc)?;

        let mut entry = serde_json::Map::new();
        entry.insert("name".into(), serde_json::json!(definition.name));
        if let Some(desc) = &definition.description {
            entry.insert("description".into(), serde_json::json!(desc));
        }
        if let Some(alias) = &definition.alias {
            entry.insert("alias".into(), serde_json::json!(alias));
        }
        if let Some(icon) = &definition.icon {
            entry.insert("icon".into(), serde_json::json!(icon));
        }
        if let Some(auth) = &definition.auth {
            entry.insert("auth".into(), serde_json::to_value(auth)?);
        }
        match &definition.transport {
            TransportConfig::Stdio {
                command,
                args,
                env,
                metadata,
            } => {
                entry.insert("command".into(), serde_json::json!(command));
                if !args.is_empty() {
                    entry.insert("args".into(), serde_json::json!(args));
                }
                if !env.is_empty() {
                    entry.insert("env".into(), serde_json::json!(env));
                }
                if !metadata.inputs.is_empty() {
                    entry.insert(
                        "metadata".into(),
                        serde_json::json!({ "inputs": metadata.inputs }),
                    );
                }
            }
            TransportConfig::Http {
                url,
                headers,
                metadata,
            } => {
                entry.insert("url".into(), serde_json::json!(url));
                if !headers.is_empty() {
                    entry.insert("headers".into(), serde_json::json!(headers));
                }
                if !metadata.inputs.is_empty() {
                    entry.insert(
                        "metadata".into(),
                        serde_json::json!({ "inputs": metadata.inputs }),
                    );
                }
            }
        }

        servers_map.insert(server_id.to_string(), serde_json::Value::Object(entry));
        write_space_config_doc(&space_config_path, &doc)?;

        server.source = InstallationSource::UserConfig {
            file_path: space_config_path,
        };
        server.updated_at = chrono::Utc::now();
        self.server_repo.update(&server).await?;

        self.event_sender.emit(DomainEvent::ServerConfigUpdated {
            space_id,
            server_id: server_id.to_string(),
        });

        Ok(server)
    }

    /// Promote a Space custom server (`UserConfig`) into a Private Library-backed
    /// installation, updating SQLite **before** removing its entry from
    /// `<spaces_dir>/<space_id>.json` so `UserSpaceSyncService` cannot race and
    /// delete the row, while preserving all Space inputs, extracted literal
    /// secrets, and overrides.
    pub async fn promote_user_config_to_private_library(
        &self,
        space_id: Uuid,
        original_server_id: &str,
        definition: &ServerDefinition,
        extracted_inputs: &BTreeMap<String, String>,
        spaces_dir: &std::path::Path,
    ) -> Result<Option<InstalledServer>> {
        if original_server_id != definition.id {
            return Err(anyhow!(
                "Cannot link Space server '{}' to renamed library ID '{}'; keep the same ID or import as a separate copy",
                original_server_id,
                definition.id
            ));
        }

        let space_id_str = space_id.to_string();
        let space_config_path = crate::get_space_config_path(spaces_dir, &space_id_str)
            .map_err(|e| anyhow!("Invalid space id: {e}"))?;

        // 1. Update SQLite FIRST so that if the file watcher triggers as soon as
        //    we edit `<space_id>.json`, the row is already `PrivateLibrary` and
        //    will not be uninstalled by `UserSpaceSyncService`.
        let updated_server = if let Some(mut server) = self
            .server_repo
            .get_by_server_id(&space_id_str, original_server_id)
            .await?
        {
            for (k, v) in extracted_inputs {
                server
                    .input_values
                    .entry(k.clone())
                    .or_insert_with(|| v.clone());
            }
            let cached_def = serde_json::to_string(definition)?;
            server.source = InstallationSource::PrivateLibrary;
            server.server_name = Some(definition.name.clone());
            server.cached_definition = Some(cached_def);
            server.updated_at = chrono::Utc::now();
            self.server_repo.update(&server).await?;
            Some(server)
        } else {
            None
        };

        // 2. Remove the old UserConfig entry from `<space_id>.json` atomically,
        //    under the lock other processes edit it with.
        let _files = crate::lock_space_files(spaces_dir).await?;
        if space_config_path.is_file() {
            let mut doc = read_space_config_doc(&space_config_path)?;
            if let Some(servers_map) = doc.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
                let keys_to_remove: Vec<String> = servers_map
                    .keys()
                    .filter(|k| {
                        k.as_str() == original_server_id
                            || UserServerEntry::normalize_server_id(k) == original_server_id
                    })
                    .cloned()
                    .collect();

                if !keys_to_remove.is_empty() {
                    for key in keys_to_remove {
                        servers_map.remove(&key);
                    }
                    write_space_config_doc(&space_config_path, &doc)?;
                }
            }
        }

        if let Some(ref server) = updated_server {
            self.event_sender.emit(DomainEvent::ServerConfigUpdated {
                space_id,
                server_id: server.server_id.clone(),
            });
        }

        Ok(updated_server)
    }
}

fn read_space_config_doc(path: &std::path::Path) -> Result<serde_json::Value> {
    if let Some(raw) = read_private_file_capped(path, MAX_LIBRARY_BYTES)? {
        serde_json::from_str::<serde_json::Value>(&raw)
            .with_context(|| format!("Invalid JSON in {}", path.display()))
    } else {
        Ok(serde_json::json!({ "mcpServers": {} }))
    }
}

fn ensure_mcp_servers_object_mut(
    doc: &mut serde_json::Value,
) -> Result<&mut serde_json::Map<String, serde_json::Value>> {
    let obj = doc
        .as_object_mut()
        .ok_or_else(|| anyhow!("Space config root must be a JSON object"))?;
    if !obj.contains_key("mcpServers") {
        obj.insert("mcpServers".to_string(), serde_json::json!({}));
    }
    obj.get_mut("mcpServers")
        .and_then(|v| v.as_object_mut())
        .ok_or_else(|| anyhow!("Space config mcpServers must be an object"))
}

fn write_space_config_doc(path: &std::path::Path, doc: &serde_json::Value) -> Result<()> {
    let mut pretty = serde_json::to_string_pretty(doc)?;
    pretty.push('\n');
    write_private_json_atomic(path, pretty.as_bytes())
}
