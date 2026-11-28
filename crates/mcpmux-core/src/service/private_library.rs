//! Private Library service — local, reusable server definitions.
//!
//! Stores user-authored `ServerDefinition` templates in `<data_dir>/private-library.json`
//! so they appear in Discover ("My Library") and can be installed across any
//! number of Spaces with per-Space encrypted credentials and overrides.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::info;

use crate::domain::config::{discover_transport_inputs, UserServerEntry, UserSpaceConfig};
use crate::domain::{AuthConfig, HostingType, ServerDefinition, ServerSource, TransportConfig};

const LIBRARY_FILENAME: &str = "private-library.json";
const LIBRARY_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PrivateLibraryDocument {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    servers: Vec<ServerDefinition>,
}

fn default_version() -> u32 {
    LIBRARY_SCHEMA_VERSION
}

impl Default for PrivateLibraryDocument {
    fn default() -> Self {
        Self {
            version: LIBRARY_SCHEMA_VERSION,
            servers: Vec::new(),
        }
    }
}

/// Manages local private server definitions stored in `private-library.json`.
pub struct PrivateLibraryService {
    file_path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl PrivateLibraryService {
    /// Create a service storing definitions in `<data_dir>/private-library.json`.
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            file_path: data_dir.join(LIBRARY_FILENAME),
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Path to `private-library.json`.
    pub fn file_path(&self) -> &PathBuf {
        &self.file_path
    }

    /// Normalize a private server ID for MCP tool prefixing compatibility.
    /// Keeps lowercase alphanumeric, `-`, `.`, and `/`; converts `_` to `-`.
    pub fn normalize_id(raw: &str) -> String {
        raw.chars()
            .filter_map(|c| {
                if c.is_ascii_alphanumeric() {
                    Some(c.to_ascii_lowercase())
                } else if c == '-' || c == '.' || c == '/' {
                    Some(c)
                } else if c == '_' {
                    Some('-')
                } else {
                    None
                }
            })
            .collect()
    }

    /// Load all private library definitions. Returns empty list when the file
    /// does not exist yet.
    pub async fn list(&self) -> Result<Vec<ServerDefinition>> {
        let doc = self.read_doc().await?;
        Ok(doc
            .servers
            .into_iter()
            .map(Self::hydrate_definition)
            .collect())
    }

    /// Get one private library definition by ID.
    pub async fn get(&self, id: &str) -> Result<Option<ServerDefinition>> {
        let servers = self.list().await?;
        Ok(servers.into_iter().find(|s| s.id == id))
    }

    /// Create or update a private library server definition.
    pub async fn save(&self, definition: ServerDefinition) -> Result<ServerDefinition> {
        let normalized = Self::prepare_definition(definition)?;

        let _guard = self.write_lock.lock().await;
        let mut doc = self.read_doc().await?;

        if let Some(existing) = doc.servers.iter_mut().find(|s| s.id == normalized.id) {
            *existing = normalized.clone();
        } else {
            doc.servers.push(normalized.clone());
        }

        self.write_doc(&doc).await?;
        info!(server_id = %normalized.id, "[PrivateLibrary] Saved server definition");
        Ok(normalized)
    }

    /// Delete a private library server definition by ID. Returns `true` if one existed.
    pub async fn delete(&self, id: &str) -> Result<bool> {
        let _guard = self.write_lock.lock().await;
        let mut doc = self.read_doc().await?;
        let before = doc.servers.len();
        doc.servers.retain(|s| s.id != id);
        if doc.servers.len() == before {
            return Ok(false);
        }
        self.write_doc(&doc).await?;
        info!(server_id = %id, "[PrivateLibrary] Deleted server definition");
        Ok(true)
    }

    /// Export the private library as pretty-printed JSON.
    pub async fn export_json(&self) -> Result<String> {
        let servers = self.list().await?;
        let doc = PrivateLibraryDocument {
            version: LIBRARY_SCHEMA_VERSION,
            servers,
        };
        serde_json::to_string_pretty(&doc).context("Failed to serialize private library")
    }

    /// Import server definitions from JSON (`PrivateLibraryDocument`,
    /// `Vec<ServerDefinition>`, single `ServerDefinition`, or `UserSpaceConfig`
    /// `{"mcpServers": {...}}`).
    pub async fn import_json(&self, raw: &str, overwrite: bool) -> Result<Vec<ServerDefinition>> {
        let candidates = self.parse_import_payload(raw)?;
        if candidates.is_empty() {
            return Err(anyhow!("No server definitions found in JSON"));
        }

        let _guard = self.write_lock.lock().await;
        let mut doc = self.read_doc().await?;
        let mut imported = Vec::new();

        for candidate in candidates {
            let prepared = Self::prepare_definition(candidate)?;
            if let Some(existing) = doc.servers.iter_mut().find(|s| s.id == prepared.id) {
                if overwrite {
                    *existing = prepared.clone();
                    imported.push(prepared);
                }
            } else {
                doc.servers.push(prepared.clone());
                imported.push(prepared);
            }
        }

        self.write_doc(&doc).await?;
        info!(
            count = imported.len(),
            "[PrivateLibrary] Imported server definitions"
        );
        Ok(imported)
    }

    fn parse_import_payload(&self, raw: &str) -> Result<Vec<ServerDefinition>> {
        let value: serde_json::Value =
            serde_json::from_str(raw).context("Invalid JSON in private library import")?;

        if value.get("mcpServers").is_some() {
            let space_cfg: UserSpaceConfig =
                serde_json::from_value(value).context("Invalid mcpServers document")?;
            return Ok(space_cfg
                .servers
                .into_iter()
                .map(|(id, entry)| {
                    let mut def = entry.to_server_definition(&id, "private", PathBuf::new());
                    def.source = ServerSource::PrivateLibrary;
                    def
                })
                .collect());
        }

        if value.get("servers").is_some() {
            let doc: PrivateLibraryDocument =
                serde_json::from_value(value).context("Invalid private library document")?;
            return Ok(doc.servers);
        }

        if value.is_array() {
            let list: Vec<ServerDefinition> =
                serde_json::from_value(value).context("Invalid server definitions array")?;
            return Ok(list);
        }

        if value.is_object() {
            let single: ServerDefinition =
                serde_json::from_value(value).context("Invalid server definition object")?;
            return Ok(vec![single]);
        }

        Err(anyhow!(
            "Expected a server definition object, array, or mcpServers document"
        ))
    }

    fn hydrate_definition(mut def: ServerDefinition) -> ServerDefinition {
        def.source = ServerSource::PrivateLibrary;
        discover_transport_inputs(&mut def.transport);
        def
    }

    fn prepare_definition(mut def: ServerDefinition) -> Result<ServerDefinition> {
        let raw_id = def.id.trim().to_string();
        let normalized_id = Self::normalize_id(&raw_id);
        if raw_id.is_empty()
            || normalized_id.is_empty()
            || !normalized_id.chars().any(|c| c.is_ascii_alphanumeric())
        {
            return Err(anyhow!(
                "Server ID must contain at least one letter or digit (underscores/spaces are not allowed)"
            ));
        }

        def.id = normalized_id;
        if def.name.trim().is_empty() {
            def.name = if raw_id.is_empty() {
                def.id.clone()
            } else {
                raw_id
            };
        } else {
            def.name = def.name.trim().to_string();
        }
        def.alias = def
            .alias
            .take()
            .map(|a| UserServerEntry::normalize_alias(a.trim()))
            .filter(|a| !a.is_empty());

        match &mut def.transport {
            TransportConfig::Stdio { command, .. } => {
                let trimmed = command.trim().to_string();
                if trimmed.is_empty() {
                    return Err(anyhow!("Stdio command cannot be empty"));
                }
                *command = trimmed;
            }
            TransportConfig::Http { url, .. } => {
                let trimmed = url.trim().to_string();
                if trimmed.is_empty() {
                    return Err(anyhow!("HTTP URL cannot be empty"));
                }
                if !trimmed.contains("${input:") {
                    let parsed = url::Url::parse(&trimmed)
                        .with_context(|| format!("Invalid HTTP URL '{trimmed}'"))?;
                    if !matches!(parsed.scheme(), "http" | "https") {
                        return Err(anyhow!(
                            "URL scheme must be http or https, got '{}'",
                            parsed.scheme()
                        ));
                    }
                }
                *url = trimmed;
                if def.hosting_type == HostingType::Local {
                    def.hosting_type = HostingType::Remote;
                }
            }
        }

        discover_transport_inputs(&mut def.transport);

        if def.auth.is_none() {
            let inputs = &def.transport.metadata().inputs;
            let has_required_secret = inputs.iter().any(|i| i.required && i.secret);
            let has_optional_secret = inputs.iter().any(|i| !i.required && i.secret);
            def.auth = Some(if has_required_secret {
                AuthConfig::ApiKey { instructions: None }
            } else if has_optional_secret {
                AuthConfig::OptionalApiKey { instructions: None }
            } else {
                AuthConfig::None
            });
        }

        def.source = ServerSource::PrivateLibrary;
        Ok(def)
    }

    async fn read_doc(&self) -> Result<PrivateLibraryDocument> {
        if !tokio::fs::try_exists(&self.file_path)
            .await
            .unwrap_or(false)
        {
            return Ok(PrivateLibraryDocument::default());
        }
        let raw = tokio::fs::read_to_string(&self.file_path)
            .await
            .with_context(|| format!("Failed to read {}", self.file_path.display()))?;
        if raw.trim().is_empty() {
            return Ok(PrivateLibraryDocument::default());
        }
        serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse {}", self.file_path.display()))
    }

    async fn write_doc(&self, doc: &PrivateLibraryDocument) -> Result<()> {
        if let Some(parent) = self.file_path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut json = serde_json::to_string_pretty(doc)
            .context("Failed to serialize private library document")?;
        json.push('\n');

        let tmp_path = self
            .file_path
            .with_extension(format!("json.tmp.{}", std::process::id()));
        tokio::fs::write(&tmp_path, json.as_bytes())
            .await
            .with_context(|| format!("Failed to write {}", tmp_path.display()))?;
        tokio::fs::rename(&tmp_path, &self.file_path)
            .await
            .with_context(|| format!("Failed to replace {}", self.file_path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::TransportMetadata;
    use std::collections::HashMap;

    fn sample_stdio(id: &str) -> ServerDefinition {
        ServerDefinition {
            id: id.to_string(),
            name: "Brevo MCP".to_string(),
            description: Some("Private Brevo server".to_string()),
            alias: Some("brevo_dev".to_string()),
            auth: None,
            icon: Some("📧".to_string()),
            transport: TransportConfig::Stdio {
                command: "npx".to_string(),
                args: vec!["-y".to_string(), "@acme/brevo-mcp".to_string()],
                env: HashMap::from([(
                    "BREVO_API_KEY".to_string(),
                    "${input:BREVO_API_KEY}".to_string(),
                )]),
                metadata: TransportMetadata::default(),
            },
            categories: vec!["email".to_string()],
            publisher: None,
            source: ServerSource::Bundled,
            badges: vec![],
            hosting_type: HostingType::Local,
            license: None,
            license_url: None,
            installation: None,
            capabilities: None,
            sponsored: None,
            media: None,
            changelog_url: None,
        }
    }

    #[tokio::test]
    async fn save_list_update_and_delete_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let svc = PrivateLibraryService::new(dir.path().to_path_buf());

        assert!(svc.list().await.unwrap().is_empty());

        let saved = svc.save(sample_stdio("My Brevo_MCP")).await.unwrap();
        assert_eq!(saved.id, "mybrevo-mcp");
        assert_eq!(saved.alias.as_deref(), Some("brevo-dev"));
        assert_eq!(saved.source, ServerSource::PrivateLibrary);
        assert!(matches!(saved.auth, Some(AuthConfig::ApiKey { .. })));

        // Auto-discovered input placeholder
        let inputs = &saved.transport.metadata().inputs;
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].id, "BREVO_API_KEY");
        assert!(inputs[0].secret);

        // Update existing
        let mut updated_def = saved.clone();
        updated_def.description = Some("Updated description".to_string());
        svc.save(updated_def).await.unwrap();

        let all = svc.list().await.unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].description.as_deref(), Some("Updated description"));

        assert!(svc.delete("mybrevo-mcp").await.unwrap());
        assert!(!svc.delete("mybrevo-mcp").await.unwrap());
        assert!(svc.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn http_infers_remote_hosting_and_validates_url() {
        let dir = tempfile::tempdir().unwrap();
        let svc = PrivateLibraryService::new(dir.path().to_path_buf());

        let mut http_def = sample_stdio("drive-remote");
        http_def.transport = TransportConfig::Http {
            url: "https://mcp.internal.test/drive".to_string(),
            headers: HashMap::new(),
            metadata: TransportMetadata::default(),
        };
        http_def.auth = Some(AuthConfig::Oauth);

        let saved = svc.save(http_def).await.unwrap();
        assert_eq!(saved.hosting_type, HostingType::Remote);
        assert!(matches!(saved.auth, Some(AuthConfig::Oauth)));

        let mut bad_def = saved.clone();
        bad_def.id = "bad-url".to_string();
        bad_def.transport = TransportConfig::Http {
            url: "ftp://invalid.test".to_string(),
            headers: HashMap::new(),
            metadata: TransportMetadata::default(),
        };
        assert!(svc.save(bad_def).await.is_err());
    }

    #[tokio::test]
    async fn import_supports_mcp_servers_and_export_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let svc = PrivateLibraryService::new(dir.path().to_path_buf());

        let imported = svc
            .import_json(
                r#"{"mcpServers":{"drive":{"command":"uvx","args":["drive-mcp"],"env":{"TOKEN":"${input:DRIVE_TOKEN}"}}}}"#,
                false,
            )
            .await
            .unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].id, "drive");
        assert_eq!(imported[0].source, ServerSource::PrivateLibrary);

        let exported = svc.export_json().await.unwrap();
        let svc2_dir = tempfile::tempdir().unwrap();
        let svc2 = PrivateLibraryService::new(svc2_dir.path().to_path_buf());
        let reimported = svc2.import_json(&exported, true).await.unwrap();
        assert_eq!(reimported.len(), 1);
        assert_eq!(reimported[0].id, "drive");
    }
}
