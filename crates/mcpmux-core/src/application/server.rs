//! Server Application Service
//!
//! Manages server installation and configuration with automatic event emission.

use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::{info, warn};
use uuid::Uuid;

use crate::domain::{
    DomainEvent, InstallationSource, InstalledServer, ServerDefinition, ServerSource,
    TransportConfig,
};
use crate::event_bus::EventSender;
use crate::repository::{
    CredentialRepository, InstalledServerRepository, OutboundOAuthRepository,
    ServerFeatureRepository,
};

/// Application service for server installation and management
pub struct ServerAppService {
    server_repo: Arc<dyn InstalledServerRepository>,
    feature_repo: Option<Arc<dyn ServerFeatureRepository>>,
    credential_repo: Option<Arc<dyn CredentialRepository>>,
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
            outbound_oauth_repo: None,
            event_sender,
        }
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
            if let Err(e) = Self::remove_from_config_file(file_path, server_id) {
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
    pub async fn update_config(
        &self,
        space_id: Uuid,
        server_id: &str,
        input_values: HashMap<String, String>,
        env_overrides: Option<HashMap<String, String>>,
        args_append: Option<Vec<String>>,
        extra_headers: Option<HashMap<String, String>>,
    ) -> Result<InstalledServer> {
        let space_id_str = space_id.to_string();

        let mut server = self
            .server_repo
            .get_by_server_id(&space_id_str, server_id)
            .await?
            .ok_or_else(|| anyhow!("Server not installed"))?;

        server.input_values = input_values;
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
        let all = self.server_repo.list().await?;
        Ok(all
            .into_iter()
            .filter(|s| s.server_id == server_id && s.is_from_private_library())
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

        let definition = server
            .get_definition()
            .ok_or_else(|| anyhow!("Server {} has no cached definition", server_id))?;

        let space_config_path = crate::get_space_config_path(spaces_dir, &space_id_str)
            .map_err(|e| anyhow!("Invalid space id: {e}"))?;

        let mut doc = if space_config_path.is_file() {
            let raw = std::fs::read_to_string(&space_config_path)
                .with_context(|| format!("Failed to read {}", space_config_path.display()))?;
            serde_json::from_str::<serde_json::Value>(&raw)
                .with_context(|| format!("Invalid JSON in {}", space_config_path.display()))?
        } else {
            serde_json::json!({ "mcpServers": {} })
        };

        let obj = doc
            .as_object_mut()
            .ok_or_else(|| anyhow!("Space config root must be a JSON object"))?;
        if !obj.contains_key("mcpServers") {
            obj.insert("mcpServers".to_string(), serde_json::json!({}));
        }
        let servers_map = obj
            .get_mut("mcpServers")
            .and_then(|v| v.as_object_mut())
            .ok_or_else(|| anyhow!("Space config mcpServers must be an object"))?;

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
        if let Some(parent) = space_config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut pretty = serde_json::to_string_pretty(&doc)?;
        pretty.push('\n');
        std::fs::write(&space_config_path, pretty)?;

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
}
