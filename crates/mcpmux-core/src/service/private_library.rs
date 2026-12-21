//! Private Library service — local, reusable server definitions.
//!
//! Stores user-authored `ServerDefinition` templates in `<data_dir>/private-library.json`
//! so they appear in Discover ("My Library") and can be installed across any
//! number of Spaces with per-Space encrypted credentials and overrides.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::info;
use uuid::Uuid;

use crate::domain::config::{discover_transport_inputs, UserServerEntry, UserSpaceConfig};
use crate::domain::{AuthConfig, HostingType, ServerDefinition, ServerSource, TransportConfig};

const LIBRARY_FILENAME: &str = "private-library.json";
const LIBRARY_SCHEMA_VERSION: u32 = 1;

/// Maximum serialized size of `private-library.json` or an import payload (4 MiB).
pub const MAX_LIBRARY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum size of a single server icon string or raster data URI (128 KiB).
pub const MAX_ICON_BYTES: usize = 128 * 1024;
/// Maximum number of definitions stored in `private-library.json`.
pub const MAX_SERVERS: usize = 256;
/// Maximum normalized server ID length.
pub const MAX_SERVER_ID_LEN: usize = 128;

const ALLOWED_DATA_IMAGE_PREFIXES: &[&str] = &[
    "data:image/png;base64,",
    "data:image/jpeg;base64,",
    "data:image/jpg;base64,",
    "data:image/webp;base64,",
    "data:image/gif;base64,",
    "data:image/x-icon;base64,",
    "data:image/vnd.microsoft.icon;base64,",
];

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

/// Refuse to read or overwrite a symbolic link.
pub(crate) fn refuse_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!("Refusing to access symlink at {}", path.display());
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("Failed to inspect {}", path.display())),
    }
}

/// Read a private UTF-8 file while refusing symlinks and enforcing a hard byte cap.
pub(crate) fn read_private_file_capped(path: &Path, max_bytes: usize) -> Result<Option<String>> {
    refuse_symlink(path)?;
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("Failed to stat {}", path.display())),
    };
    if !meta.is_file() {
        bail!("Expected a regular file at {}", path.display());
    }
    if meta.len() as usize > max_bytes {
        bail!(
            "{} exceeds maximum allowed size ({} bytes)",
            path.display(),
            max_bytes
        );
    }
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    if content.len() > max_bytes {
        bail!(
            "{} exceeds maximum allowed size ({} bytes)",
            path.display(),
            max_bytes
        );
    }
    Ok(Some(content))
}

/// Atomically write a private JSON file with `0600` permissions on Unix, refusing
/// symlinks at the target path, using an exclusive random temp file (`create_new`),
/// `sync_all()`, and cleanup on error.
pub(crate) fn write_private_json_atomic(path: &Path, content: &[u8]) -> Result<()> {
    if content.len() > MAX_LIBRARY_BYTES {
        bail!(
            "Refusing to write {} ({} bytes exceeds {} byte limit)",
            path.display(),
            content.len(),
            MAX_LIBRARY_BYTES
        );
    }
    refuse_symlink(path)?;

    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("File path has no parent directory: {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        if !parent.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("private.json");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", Uuid::new_v4()));

    let write_result = (|| -> Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&tmp_path)
            .with_context(|| format!("Failed to create temp file {}", tmp_path.display()))?;
        file.write_all(content)
            .with_context(|| format!("Failed to write {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to sync {}", tmp_path.display()))?;
        drop(file);

        // Re-check target immediately before replacing.
        refuse_symlink(path)?;
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("Failed to replace {}", path.display()))?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_result
}

fn is_windows_reserved_name(id: &str) -> bool {
    let stem = id.split('.').next().unwrap_or(id).to_ascii_lowercase();
    matches!(
        stem.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

fn validate_https_link(field: &str, raw: Option<String>) -> Result<Option<String>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = url::Url::parse(trimmed)
        .with_context(|| format!("Invalid URL for {field}: '{trimmed}'"))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none_or(str::is_empty) {
        bail!("{field} must be a valid https:// URL");
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_icon(raw: Option<String>) -> Result<Option<String>> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > MAX_ICON_BYTES {
        bail!("Icon exceeds maximum allowed size ({MAX_ICON_BYTES} bytes)");
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("data:") {
        let Some(prefix) = ALLOWED_DATA_IMAGE_PREFIXES
            .iter()
            .find(|p| lower.starts_with(*p))
        else {
            bail!(
                "Icon data URI must be a base64 raster image (png, jpeg, webp, gif, or ico); SVG data URIs are not allowed"
            );
        };
        let payload = &trimmed[prefix.len()..];
        if payload.is_empty()
            || !payload.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'\n' | b'\r')
            })
        {
            bail!("Icon data URI contains invalid base64 content");
        }
        return Ok(Some(trimmed.to_string()));
    }

    if lower.contains("://")
        || lower.starts_with("http:")
        || lower.starts_with("javascript:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("file:")
    {
        let parsed =
            url::Url::parse(trimmed).with_context(|| format!("Invalid icon URL '{trimmed}'"))?;
        if parsed.scheme() != "https" || parsed.host_str().is_none_or(str::is_empty) {
            bail!("Icon URL must use https:// (got '{}')", parsed.scheme());
        }
        return Ok(Some(trimmed.to_string()));
    }

    // Short text/emoji fallback
    if trimmed.chars().count() > 16 || trimmed.chars().any(char::is_control) {
        bail!("Text/emoji icon must be at most 16 printable characters");
    }
    Ok(Some(trimmed.to_string()))
}

fn validate_http_url(trimmed: &str) -> Result<()> {
    let placeholder_re = Regex::new(r"\$\{input:[A-Z_][A-Z0-9_]*\}").unwrap();
    let probe = placeholder_re.replace_all(trimmed, "placeholder");
    let parsed =
        url::Url::parse(&probe).with_context(|| format!("Invalid HTTP URL '{trimmed}'"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!(
            "URL scheme must be http or https, got '{}'",
            parsed.scheme()
        );
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        bail!("HTTP URL must include a host");
    }
    Ok(())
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

    /// Normalize a private server ID for MCP tool prefixing and filesystem safety.
    /// Keeps lowercase ASCII alphanumeric, `-`, and `.`; converts `_` to `-`;
    /// strips path separators (`/`, `\`) and spaces so IDs always round-trip
    /// through [`UserServerEntry::normalize_server_id`].
    pub fn normalize_id(raw: &str) -> String {
        raw.chars()
            .filter_map(|c| {
                if c.is_ascii_alphanumeric() {
                    Some(c.to_ascii_lowercase())
                } else if c == '-' || c == '.' {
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
            if doc.servers.len() >= MAX_SERVERS {
                bail!("Private library cannot exceed {MAX_SERVERS} servers");
            }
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
        if raw.len() > MAX_LIBRARY_BYTES {
            bail!("Import payload exceeds maximum allowed size ({MAX_LIBRARY_BYTES} bytes)");
        }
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
                if doc.servers.len() >= MAX_SERVERS {
                    bail!("Private library cannot exceed {MAX_SERVERS} servers");
                }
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
        def.badges.clear();
        def.sponsored = None;
        def.media = None;
        discover_transport_inputs(&mut def.transport);
        def
    }

    fn prepare_definition(mut def: ServerDefinition) -> Result<ServerDefinition> {
        let raw_id = def.id.trim().to_string();
        if raw_id.contains('/') || raw_id.contains('\\') || raw_id.contains("..") {
            return Err(anyhow!(
                "Server ID cannot contain '/', '\\', or '..' segments"
            ));
        }
        let normalized_id = Self::normalize_id(&raw_id);
        if raw_id.is_empty()
            || normalized_id.is_empty()
            || normalized_id.len() > MAX_SERVER_ID_LEN
            || !normalized_id
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            || !normalized_id
                .chars()
                .last()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            || normalized_id.contains("..")
            || is_windows_reserved_name(&normalized_id)
            || UserServerEntry::normalize_server_id(&normalized_id) != normalized_id
        {
            return Err(anyhow!(
                "Server ID must start and end with a letter or digit, contain only lowercase letters, digits, '-' or '.', avoid '..' and reserved device names, and be at most {MAX_SERVER_ID_LEN} characters"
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

        // Validate icon & link URLs and strip registry-only metadata.
        def.icon = validate_icon(def.icon.take())?;
        def.license_url = validate_https_link("license_url", def.license_url.take())?;
        def.changelog_url = validate_https_link("changelog_url", def.changelog_url.take())?;
        def.badges.clear();
        def.sponsored = None;
        def.media = None;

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
                validate_http_url(&trimmed)?;
                *url = trimmed;
                if def.hosting_type == HostingType::Local {
                    def.hosting_type = HostingType::Remote;
                }
            }
        }

        discover_transport_inputs(&mut def.transport);
        for input in &mut def.transport.metadata_mut().inputs {
            input.obtain_url = validate_https_link("obtain_url", input.obtain_url.take())?;
        }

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
        let path = self.file_path.clone();
        let raw =
            tokio::task::spawn_blocking(move || read_private_file_capped(&path, MAX_LIBRARY_BYTES))
                .await
                .context("Failed to join private library reader task")??;

        let Some(raw) = raw else {
            return Ok(PrivateLibraryDocument::default());
        };
        if raw.trim().is_empty() {
            return Ok(PrivateLibraryDocument::default());
        }
        serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse {}", self.file_path.display()))
    }

    async fn write_doc(&self, doc: &PrivateLibraryDocument) -> Result<()> {
        let mut json = serde_json::to_string_pretty(doc)
            .context("Failed to serialize private library document")?;
        json.push('\n');

        let path = self.file_path.clone();
        tokio::task::spawn_blocking(move || write_private_json_atomic(&path, json.as_bytes()))
            .await
            .context("Failed to join private library writer task")??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Badge, TransportMetadata};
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
    async fn rejects_path_traversal_and_reserved_ids() {
        let dir = tempfile::tempdir().unwrap();
        let svc = PrivateLibraryService::new(dir.path().to_path_buf());

        for bad_id in [
            "../pwn",
            "../../keys/a",
            "/tmp/pwn",
            "acme/brevo-mcp",
            "foo\\bar",
            "foo..bar",
            "..",
            ".",
            "-leading",
            "trailing-",
            "con",
            "NUL",
            "com1.txt",
        ] {
            assert!(
                svc.save(sample_stdio(bad_id)).await.is_err(),
                "expected ID '{bad_id}' to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn http_infers_remote_hosting_and_validates_url_even_with_placeholders() {
        let dir = tempfile::tempdir().unwrap();
        let svc = PrivateLibraryService::new(dir.path().to_path_buf());

        let mut http_def = sample_stdio("drive-remote");
        http_def.transport = TransportConfig::Http {
            url: "https://mcp.internal.test/${input:TENANT}/drive".to_string(),
            headers: HashMap::new(),
            metadata: TransportMetadata::default(),
        };
        http_def.auth = Some(AuthConfig::Oauth { instructions: None });

        let saved = svc.save(http_def).await.unwrap();
        assert_eq!(saved.hosting_type, HostingType::Remote);
        assert!(matches!(saved.auth, Some(AuthConfig::Oauth { .. })));

        for bad_url in [
            "ftp://invalid.test",
            "file:///etc/passwd#${input:X}",
            "javascript:alert(1)//${input:X}",
            "https://",
        ] {
            let mut bad_def = saved.clone();
            bad_def.id = "bad-url".to_string();
            bad_def.transport = TransportConfig::Http {
                url: bad_url.to_string(),
                headers: HashMap::new(),
                metadata: TransportMetadata::default(),
            };
            assert!(
                svc.save(bad_def).await.is_err(),
                "expected URL '{bad_url}' to be rejected"
            );
        }
    }

    #[tokio::test]
    async fn validates_icons_links_and_strips_registry_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let svc = PrivateLibraryService::new(dir.path().to_path_buf());

        // Reject SVG data URI, http:// icon, and javascript: links
        let mut svg_def = sample_stdio("svg-icon");
        svg_def.icon = Some("data:image/svg+xml;base64,PHN2Zy8+".to_string());
        assert!(svc.save(svg_def).await.is_err());

        let mut http_icon = sample_stdio("http-icon");
        http_icon.icon = Some("http://example.com/logo.png".to_string());
        assert!(svc.save(http_icon).await.is_err());

        let mut bad_link = sample_stdio("bad-link");
        bad_link.license_url = Some("javascript:alert(1)".to_string());
        assert!(svc.save(bad_link).await.is_err());

        // Valid raster PNG data URI + stripped registry badges
        let mut good = sample_stdio("good-server");
        good.icon = Some("data:image/png;base64,iVBORw0KGgo=".to_string());
        good.badges = vec![Badge::Official, Badge::Verified];
        good.license_url = Some("https://example.com/license".to_string());
        let saved = svc.save(good).await.unwrap();
        assert!(saved.badges.is_empty());
        assert!(saved.sponsored.is_none());
        assert!(saved.media.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn writes_owner_only_and_refuses_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let svc = PrivateLibraryService::new(dir.path().to_path_buf());
        svc.save(sample_stdio("perm-test")).await.unwrap();

        let mode = std::fs::metadata(svc.file_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "private-library.json must be mode 0600");

        // Replace with a symlink and verify read/write both refuse it.
        let target = dir.path().join("outside.json");
        std::fs::write(&target, b"{}").unwrap();
        std::fs::remove_file(svc.file_path()).unwrap();
        symlink(&target, svc.file_path()).unwrap();

        assert!(svc.list().await.is_err());
        assert!(svc.save(sample_stdio("symlink-write")).await.is_err());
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
