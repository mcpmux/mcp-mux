//! Transport configuration resolution
//!
//! Handles building the actual runtime transport configuration from
//! the static registry definition and user-specific installation settings.

use super::ResolvedTransport;
use mcpmux_core::{
    CredentialProfile, CredentialProfileRepository, InstalledServer,
    TransportConfig as RegistryConfig,
};
use std::collections::HashMap;
use std::path::Path;

const MCP_STATE_DIR_ENV: &str = "MCP_STATE_DIR";

/// Combine per-install input values with an optional linked [`CredentialProfile`].
///
/// Profile values take precedence over per-install values for any key managed by
/// the profile so single-point rotation always wins and cannot be shadowed by
/// stale per-install entries. Profiles whose `server_id` does not match
/// `installed.server_id` are ignored as defense-in-depth.
pub fn combine_profile_inputs(
    installed: &InstalledServer,
    profile: Option<&CredentialProfile>,
) -> HashMap<String, String> {
    let mut combined = installed.input_values.clone();
    if let Some(p) = profile {
        if p.server_id == installed.server_id {
            for (k, v) in &p.values {
                combined.insert(k.clone(), v.clone());
            }
        } else {
            tracing::warn!(
                profile_id = %p.id,
                profile_server_id = %p.server_id,
                installed_server_id = %installed.server_id,
                "[TransportResolution] Refusing to apply credential profile belonging to a different server"
            );
        }
    }
    combined
}

/// Resolve an installed server's effective inputs (per-install + linked profile)
/// from storage when a `credential_profile_id` is configured.
pub async fn resolve_linked_profile(
    installed: &InstalledServer,
    profile_repo: Option<&dyn CredentialProfileRepository>,
) -> anyhow::Result<Option<CredentialProfile>> {
    let (Some(profile_id), Some(repo)) = (installed.credential_profile_id, profile_repo) else {
        return Ok(None);
    };
    let Some(profile) = repo.get(&profile_id).await? else {
        tracing::warn!(
            profile_id = %profile_id,
            space_id = %installed.space_id,
            server_id = %installed.server_id,
            "[TransportResolution] Linked credential profile no longer exists"
        );
        return Ok(None);
    };
    if profile.server_id != installed.server_id {
        tracing::warn!(
            profile_id = %profile.id,
            profile_server_id = %profile.server_id,
            installed_server_id = %installed.server_id,
            "[TransportResolution] Ignoring mismatched credential profile"
        );
        return Ok(None);
    }
    Ok(Some(profile))
}

/// Returns `true` if any required input declared by `registry_transport` has no
/// non-empty value after merging per-install inputs, linked profile values, and
/// registry input defaults.
pub fn missing_required_inputs(
    registry_transport: &RegistryConfig,
    installed: &InstalledServer,
    profile: Option<&CredentialProfile>,
) -> bool {
    let combined = combine_profile_inputs(installed, profile);
    let effective = merge_input_defaults(registry_transport, &combined);
    registry_transport.metadata().inputs.iter().any(|input| {
        input.required
            && effective
                .get(&input.id)
                .map(|v| v.trim().is_empty())
                .unwrap_or(true)
    })
}

/// Build a merged input_values map that includes defaults for any inputs
/// not explicitly provided by the user.
fn merge_input_defaults(
    registry_transport: &RegistryConfig,
    user_values: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut merged = user_values.clone();
    let metadata = registry_transport.metadata();
    for input in &metadata.inputs {
        if !merged.contains_key(&input.id) {
            if let Some(ref default_val) = input.default {
                tracing::debug!(
                    "[TransportResolution] Using default for input '{}': '{}'",
                    input.id,
                    default_val
                );
                merged.insert(input.id.clone(), default_val.clone());
            }
        }
    }
    merged
}

/// Resolve linked credential profile (if any) and build the runtime transport config.
pub async fn resolve_transport_config(
    registry_transport: &RegistryConfig,
    installed: &InstalledServer,
    profile_repo: Option<&dyn CredentialProfileRepository>,
    base_state_dir: Option<&Path>,
) -> anyhow::Result<ResolvedTransport> {
    let profile = resolve_linked_profile(installed, profile_repo).await?;
    Ok(build_transport_config_with_profile(
        registry_transport,
        installed,
        profile.as_ref(),
        base_state_dir,
    ))
}

/// Build transport config from registry transport and installed server (without a credential profile).
pub fn build_transport_config(
    registry_transport: &RegistryConfig,
    installed: &InstalledServer,
    base_state_dir: Option<&Path>,
) -> ResolvedTransport {
    build_transport_config_with_profile(registry_transport, installed, None, base_state_dir)
}

/// Build transport config from registry transport, installed server, and optional linked credential profile.
pub fn build_transport_config_with_profile(
    registry_transport: &RegistryConfig,
    installed: &InstalledServer,
    profile: Option<&CredentialProfile>,
    base_state_dir: Option<&Path>,
) -> ResolvedTransport {
    let matching_profile = profile.filter(|p| p.server_id == installed.server_id);
    let combined_values = combine_profile_inputs(installed, profile);

    tracing::debug!(
        "[TransportResolution] Building config for {}/{} with {} effective input values (profile_linked={})",
        installed.space_id,
        installed.server_id,
        combined_values.len(),
        matching_profile.is_some()
    );

    // Merge user-provided + profile values with defaults from input definitions
    let effective_values = merge_input_defaults(registry_transport, &combined_values);

    match registry_transport {
        RegistryConfig::Stdio {
            command, args, env, ..
        } => {
            let resolved_command = resolve_placeholders(command, &effective_values);
            let mut resolved_args: Vec<String> = args
                .iter()
                .map(|arg| resolve_placeholders(arg, &effective_values))
                .collect();

            // Append user's extra args
            resolved_args.extend(installed.args_append.clone());

            // Build env from registry + input values + env_overrides
            let mut resolved_env = HashMap::new();

            // 1. Start with registry env
            for (k, v) in env {
                let resolved_value = resolve_placeholders(v, &effective_values);
                // Log only the key: a literal env value is itself the secret,
                // and the resolved value may be an API key or token. These
                // logs can persist.
                tracing::debug!("[TransportResolution] Registry env: {} (resolved)", k);
                resolved_env.insert(k.clone(), resolved_value);
            }

            // 2. Add input values (user-provided + profile + defaults) directly as env vars
            tracing::debug!(
                "[TransportResolution] Adding {} input values as direct env vars",
                effective_values.len()
            );
            resolved_env.extend(effective_values.clone());

            // 3. Apply user's env overrides
            resolved_env.extend(installed.env_overrides.clone());

            // 4. Inject MCP_STATE_DIR if not already set
            apply_state_dir_env(&mut resolved_env, base_state_dir, installed);

            tracing::debug!(
                "[TransportResolution] Final env has {} variables",
                resolved_env.len()
            );

            ResolvedTransport::Stdio {
                command: resolved_command,
                args: resolved_args,
                env: resolved_env,
                redact: secret_values(
                    registry_transport,
                    &effective_values,
                    installed,
                    matching_profile,
                ),
            }
        }
        RegistryConfig::Http { url, headers, .. } => {
            let resolved_url = resolve_placeholders(url, &effective_values);

            // Resolve headers from registry
            let mut resolved_headers: HashMap<String, String> = headers
                .iter()
                .map(|(k, v)| (k.clone(), resolve_placeholders(v, &effective_values)))
                .collect();

            // Add user's extra headers
            resolved_headers.extend(installed.extra_headers.clone());

            ResolvedTransport::Http {
                url: resolved_url,
                headers: resolved_headers,
            }
        }
    }
}

/// Values a stdio server's log lines are scrubbed of, longest first:
/// - inputs marked secret (from 4 bytes);
/// - values from a linked credential profile (all arbitrary keys, plus secret-named keys);
/// - undeclared `input_values` and `env_overrides` whose name looks like a secret
///   (`*KEY*`, `*TOKEN*`, `*SECRET*`, `*PASS*`, `*AUTH*`, `*CRED*`, `*COOKIE*`,
///   `*SESSION*`, `*PAT*`);
/// - in appended args, the value of such a flag: `--api-key=VALUE`, or the
///   argument after `--token`.
///
/// Each multi-line value (a PEM key) also contributes its lines. Plain
/// settings (`NODE_ENV=production`, directories, `--verbose`) are left
/// alone, so the log stays readable.
fn secret_values(
    registry_transport: &RegistryConfig,
    effective_values: &HashMap<String, String>,
    installed: &InstalledServer,
    profile: Option<&CredentialProfile>,
) -> Vec<String> {
    const MIN_LEN: usize = 8;
    const MIN_SECRET_INPUT_LEN: usize = 4;

    fn looks_secret(name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        let words = [
            "key", "token", "secret", "pass", "auth", "cred", "cookie", "session",
        ];
        // "pat" (personal access token) only as a whole word: PATH and
        // PATTERN aren't secrets.
        words.iter().any(|word| name.contains(word))
            || name
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|part| part == "pat")
    }

    fn add(values: &mut Vec<String>, value: &str, min: usize) {
        if value.len() >= min {
            values.push(value.to_string());
        }
        if value.contains('\n') {
            values.extend(
                value
                    .lines()
                    .map(str::trim)
                    .filter(|line| line.len() >= MIN_LEN)
                    .map(str::to_string),
            );
        }
    }

    let declared_inputs: HashMap<&str, bool> = registry_transport
        .metadata()
        .inputs
        .iter()
        .map(|input| (input.id.as_str(), input.secret))
        .collect();

    let mut values = Vec::new();
    for (&input_id, &is_secret) in &declared_inputs {
        if is_secret {
            if let Some(value) = effective_values.get(input_id) {
                add(&mut values, value, MIN_SECRET_INPUT_LEN);
            }
        }
    }

    // Scrub values sourced from a linked CredentialProfile:
    // - explicitly non-secret declared inputs are left unredacted unless their name looks secret
    // - declared-secret or secret-looking keys use MIN_SECRET_INPUT_LEN
    // - arbitrary custom profile keys use MIN_LEN so they never leak to stderr logs
    if let Some(profile) = profile {
        for (name, value) in &profile.values {
            match declared_inputs.get(name.as_str()) {
                Some(&false) if !looks_secret(name) => {}
                Some(&true) => add(&mut values, value, MIN_SECRET_INPUT_LEN),
                _ if looks_secret(name) => add(&mut values, value, MIN_SECRET_INPUT_LEN),
                _ => add(&mut values, value, MIN_LEN),
            }
        }
    }

    // Also scrub undeclared per-install input_values whose names look like secrets.
    for (name, value) in &installed.input_values {
        if !declared_inputs.contains_key(name.as_str()) && looks_secret(name) {
            add(&mut values, value, MIN_LEN);
        }
    }

    for (name, value) in &installed.env_overrides {
        if looks_secret(name) {
            add(&mut values, value, MIN_LEN);
        }
    }
    let mut after_secret_flag = false;
    for arg in &installed.args_append {
        if after_secret_flag {
            add(&mut values, arg, MIN_LEN);
            after_secret_flag = false;
            continue;
        }
        if !arg.starts_with('-') {
            continue;
        }
        match arg.split_once('=') {
            Some((flag, value)) if looks_secret(flag) => add(&mut values, value, MIN_LEN),
            Some(_) => {}
            None => after_secret_flag = looks_secret(arg),
        }
    }
    values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    values.dedup();
    values
}

fn apply_state_dir_env(
    resolved_env: &mut HashMap<String, String>,
    base_state_dir: Option<&Path>,
    installed: &InstalledServer,
) {
    if resolved_env.contains_key(MCP_STATE_DIR_ENV) {
        return;
    }

    let Some(base_state_dir) = base_state_dir else {
        return;
    };

    let safe_space = mcpmux_core::ServerLogManager::sanitize_server_id(&installed.space_id);
    let safe_server = mcpmux_core::ServerLogManager::sanitize_server_id(&installed.server_id);
    let state_dir = base_state_dir
        .join("stdio")
        .join(safe_space)
        .join(safe_server);

    resolved_env.insert(
        MCP_STATE_DIR_ENV.to_string(),
        state_dir.to_string_lossy().to_string(),
    );
}

/// Resolve placeholders like ${input:INPUT_NAME} in a string
fn resolve_placeholders(template: &str, input_values: &HashMap<String, String>) -> String {
    let mut result = template.to_string();
    for (key, value) in input_values {
        result = result.replace(&format!("${{input:{}}}", key), value);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcpmux_core::{InputDefinition, TransportMetadata};

    fn make_installed(input_values: HashMap<String, String>) -> InstalledServer {
        InstalledServer::new("test-space", "test-server").with_inputs(input_values)
    }

    fn make_input(id: &str, default: Option<&str>) -> InputDefinition {
        InputDefinition {
            id: id.to_string(),
            label: id.to_string(),
            r#type: "text".to_string(),
            required: default.is_none(),
            secret: false,
            description: None,
            default: default.map(|s| s.to_string()),
            placeholder: None,
            obtain_url: None,
            obtain_instructions: None,
        }
    }

    #[test]
    fn secret_inputs_and_overrides_are_marked_for_redaction() {
        let mut api_key = make_input("API_KEY", None);
        api_key.secret = true;
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec!["server.js".to_string()],
            env: HashMap::new(),
            metadata: TransportMetadata {
                inputs: vec![api_key, make_input("REGION", None)],
            },
        };
        let mut installed = make_installed(HashMap::from([
            ("API_KEY".to_string(), "sk-live-0123456789".to_string()),
            ("REGION".to_string(), "eu-central-1".to_string()),
        ]));
        installed
            .env_overrides
            .insert("TOKEN".to_string(), "override-token-value".to_string());
        installed
            .env_overrides
            .insert("DEBUG".to_string(), "1".to_string());
        installed
            .env_overrides
            .insert("PATH".to_string(), "/usr/local/bin:/usr/bin".to_string());
        installed.env_overrides.insert(
            "GITHUB_PAT".to_string(),
            "github_pat_0123456789".to_string(),
        );
        installed
            .env_overrides
            .insert("NODE_ENV".to_string(), "production".to_string());
        installed.env_overrides.insert(
            "TLS_KEY".to_string(),
            "-----BEGIN KEY-----\nMIIEvQIBADANBgkqhkiG9w0B\n-----END KEY-----".to_string(),
        );
        installed.args_append.extend([
            "--password=hunter2hunter2".to_string(),
            "--token".to_string(),
            "separate-token-value".to_string(),
            "--verbose".to_string(),
            "/home/me/projects".to_string(),
        ]);

        let ResolvedTransport::Stdio { redact, .. } =
            build_transport_config(&transport, &installed, None)
        else {
            panic!("Expected Stdio transport");
        };
        for secret in [
            "sk-live-0123456789",
            "override-token-value",
            // The value alone, so a server printing just the value is caught.
            "hunter2hunter2",
            "separate-token-value",
            "github_pat_0123456789",
            // Each line of a multi-line key.
            "MIIEvQIBADANBgkqhkiG9w0B",
        ] {
            assert!(
                redact.contains(&secret.to_string()),
                "{secret} not redacted: {redact:?}"
            );
        }
        // Not secret, or too short to scrub safely.
        for kept in [
            "eu-central-1",
            "1",
            "production",
            "/usr/local/bin:/usr/bin",
            "--verbose",
            "/home/me/projects",
        ] {
            assert!(!redact.contains(&kept.to_string()), "{kept} redacted");
        }
        // Longest first, without duplicates.
        assert!(redact
            .windows(2)
            .all(|w| w[0].len() >= w[1].len() && w[0] != w[1]));
    }

    #[test]
    fn test_default_used_when_user_provides_no_value() {
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec!["server.js".to_string()],
            env: HashMap::from([("LOG_LEVEL".to_string(), "${input:LOG_LEVEL}".to_string())]),
            metadata: TransportMetadata {
                inputs: vec![make_input("LOG_LEVEL", Some("info"))],
            },
        };

        let installed = make_installed(HashMap::new()); // No user values

        let resolved = build_transport_config(&transport, &installed, None);

        match resolved {
            ResolvedTransport::Stdio { env, .. } => {
                // Default should be used for placeholder resolution
                assert_eq!(env.get("LOG_LEVEL"), Some(&"info".to_string()));
            }
            _ => panic!("Expected Stdio transport"),
        }
    }

    #[test]
    fn test_user_value_overrides_default() {
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec![],
            env: HashMap::from([("LOG_LEVEL".to_string(), "${input:LOG_LEVEL}".to_string())]),
            metadata: TransportMetadata {
                inputs: vec![make_input("LOG_LEVEL", Some("info"))],
            },
        };

        let installed = make_installed(HashMap::from([(
            "LOG_LEVEL".to_string(),
            "debug".to_string(),
        )]));

        let resolved = build_transport_config(&transport, &installed, None);

        match resolved {
            ResolvedTransport::Stdio { env, .. } => {
                // User value should win over default
                assert_eq!(env.get("LOG_LEVEL"), Some(&"debug".to_string()));
            }
            _ => panic!("Expected Stdio transport"),
        }
    }

    #[test]
    fn test_default_resolves_in_args() {
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec!["--port".to_string(), "${input:PORT}".to_string()],
            env: HashMap::new(),
            metadata: TransportMetadata {
                inputs: vec![make_input("PORT", Some("8080"))],
            },
        };

        let installed = make_installed(HashMap::new());

        let resolved = build_transport_config(&transport, &installed, None);

        match resolved {
            ResolvedTransport::Stdio { args, .. } => {
                assert_eq!(args[0], "--port");
                assert_eq!(args[1], "8080");
            }
            _ => panic!("Expected Stdio transport"),
        }
    }

    #[test]
    fn test_default_resolves_in_command() {
        let transport = RegistryConfig::Stdio {
            command: "${input:BINARY_PATH}".to_string(),
            args: vec![],
            env: HashMap::new(),
            metadata: TransportMetadata {
                inputs: vec![make_input("BINARY_PATH", Some("/usr/local/bin/mcp"))],
            },
        };

        let installed = make_installed(HashMap::new());

        let resolved = build_transport_config(&transport, &installed, None);

        match resolved {
            ResolvedTransport::Stdio { command, .. } => {
                assert_eq!(command, "/usr/local/bin/mcp");
            }
            _ => panic!("Expected Stdio transport"),
        }
    }

    #[test]
    fn test_default_resolves_in_http_url() {
        let transport = RegistryConfig::Http {
            url: "https://api.example.com/${input:API_VERSION}/mcp".to_string(),
            headers: HashMap::new(),
            metadata: TransportMetadata {
                inputs: vec![make_input("API_VERSION", Some("v2"))],
            },
        };

        let installed = make_installed(HashMap::new());

        let resolved = build_transport_config(&transport, &installed, None);

        match resolved {
            ResolvedTransport::Http { url, .. } => {
                assert_eq!(url, "https://api.example.com/v2/mcp");
            }
            _ => panic!("Expected Http transport"),
        }
    }

    #[test]
    fn test_default_resolves_in_http_headers() {
        let transport = RegistryConfig::Http {
            url: "https://api.example.com/mcp".to_string(),
            headers: HashMap::from([("X-Api-Key".to_string(), "${input:API_KEY}".to_string())]),
            metadata: TransportMetadata {
                inputs: vec![make_input("API_KEY", Some("default-key"))],
            },
        };

        let installed = make_installed(HashMap::new());

        let resolved = build_transport_config(&transport, &installed, None);

        match resolved {
            ResolvedTransport::Http { headers, .. } => {
                assert_eq!(headers.get("X-Api-Key"), Some(&"default-key".to_string()));
            }
            _ => panic!("Expected Http transport"),
        }
    }

    #[test]
    fn test_multiple_defaults_some_overridden() {
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec![],
            env: HashMap::from([
                ("LOG_LEVEL".to_string(), "${input:LOG_LEVEL}".to_string()),
                ("PORT".to_string(), "${input:PORT}".to_string()),
                ("API_KEY".to_string(), "${input:API_KEY}".to_string()),
            ]),
            metadata: TransportMetadata {
                inputs: vec![
                    make_input("LOG_LEVEL", Some("info")),
                    make_input("PORT", Some("3000")),
                    make_input("API_KEY", None), // No default
                ],
            },
        };

        // User provides PORT and API_KEY, but not LOG_LEVEL
        let installed = make_installed(HashMap::from([
            ("PORT".to_string(), "9090".to_string()),
            ("API_KEY".to_string(), "secret123".to_string()),
        ]));

        let resolved = build_transport_config(&transport, &installed, None);

        match resolved {
            ResolvedTransport::Stdio { env, .. } => {
                // LOG_LEVEL: default used
                assert_eq!(env.get("LOG_LEVEL"), Some(&"info".to_string()));
                // PORT: user value wins
                assert_eq!(env.get("PORT"), Some(&"9090".to_string()));
                // API_KEY: user value used
                assert_eq!(env.get("API_KEY"), Some(&"secret123".to_string()));
            }
            _ => panic!("Expected Stdio transport"),
        }
    }

    #[test]
    fn test_no_default_leaves_placeholder_unresolved() {
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec![],
            env: HashMap::from([("API_KEY".to_string(), "${input:API_KEY}".to_string())]),
            metadata: TransportMetadata {
                inputs: vec![make_input("API_KEY", None)],
            },
        };

        let installed = make_installed(HashMap::new());

        let resolved = build_transport_config(&transport, &installed, None);

        match resolved {
            ResolvedTransport::Stdio { env, .. } => {
                // Without user value or default, placeholder stays unresolved in the env template
                assert_eq!(env.get("API_KEY"), Some(&"${input:API_KEY}".to_string()));
            }
            _ => panic!("Expected Stdio transport"),
        }
    }

    #[test]
    fn test_merge_input_defaults_only_fills_missing() {
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec![],
            env: HashMap::new(),
            metadata: TransportMetadata {
                inputs: vec![
                    make_input("A", Some("default_a")),
                    make_input("B", Some("default_b")),
                ],
            },
        };

        let user_values = HashMap::from([("A".to_string(), "user_a".to_string())]);

        let merged = merge_input_defaults(&transport, &user_values);

        assert_eq!(merged.get("A"), Some(&"user_a".to_string()));
        assert_eq!(merged.get("B"), Some(&"default_b".to_string()));
    }

    #[test]
    fn test_profile_values_override_local_inputs_and_scrub_arbitrary_profile_secrets() {
        let mut api_key = make_input("API_KEY", None);
        api_key.secret = true;
        let region = make_input("REGION", Some("us-east-1"));
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec![],
            env: HashMap::from([("API_KEY".to_string(), "${input:API_KEY}".to_string())]),
            metadata: TransportMetadata {
                inputs: vec![api_key, region],
            },
        };

        let installed = make_installed(HashMap::from([
            ("API_KEY".to_string(), "stale-local-secret".to_string()),
            ("REGION".to_string(), "eu-west-1".to_string()),
        ]));
        let profile = CredentialProfile::new(
            "Work",
            "test-server",
            HashMap::from([
                ("API_KEY".to_string(), "rotated-profile-secret".to_string()),
                (
                    "CUSTOM_BLOB".to_string(),
                    "arbitrary-profile-secret-123".to_string(),
                ),
            ]),
        );

        let ResolvedTransport::Stdio { env, redact, .. } =
            build_transport_config_with_profile(&transport, &installed, Some(&profile), None)
        else {
            panic!("Expected Stdio transport");
        };

        assert_eq!(
            env.get("API_KEY").map(String::as_str),
            Some("rotated-profile-secret")
        );
        assert_eq!(
            env.get("CUSTOM_BLOB").map(String::as_str),
            Some("arbitrary-profile-secret-123")
        );
        assert_eq!(env.get("REGION").map(String::as_str), Some("eu-west-1"));
        assert!(redact.contains(&"rotated-profile-secret".to_string()));
        assert!(
            redact.contains(&"arbitrary-profile-secret-123".to_string()),
            "arbitrary credential profile value must be scrubbed from stderr: {redact:?}"
        );
        assert!(!redact.contains(&"eu-west-1".to_string()));
    }

    #[test]
    fn test_mismatched_profile_server_id_is_ignored() {
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec![],
            env: HashMap::from([("API_KEY".to_string(), "${input:API_KEY}".to_string())]),
            metadata: TransportMetadata {
                inputs: vec![make_input("API_KEY", None)],
            },
        };
        let installed = make_installed(HashMap::new());
        let wrong_profile = CredentialProfile::new(
            "Other Server",
            "different-server",
            HashMap::from([("API_KEY".to_string(), "wrong-server-secret".to_string())]),
        );

        let ResolvedTransport::Stdio { env, .. } =
            build_transport_config_with_profile(&transport, &installed, Some(&wrong_profile), None)
        else {
            panic!("Expected Stdio transport");
        };
        assert_eq!(
            env.get("API_KEY").map(String::as_str),
            Some("${input:API_KEY}")
        );
        assert!(missing_required_inputs(
            &transport,
            &installed,
            Some(&wrong_profile)
        ));
    }

    #[test]
    fn test_missing_required_inputs_accounts_for_profile_and_defaults() {
        let transport = RegistryConfig::Stdio {
            command: "node".to_string(),
            args: vec![],
            env: HashMap::new(),
            metadata: TransportMetadata {
                inputs: vec![
                    make_input("API_KEY", None),
                    make_input("REGION", Some("us-east-1")),
                ],
            },
        };
        let installed = make_installed(HashMap::new());
        assert!(missing_required_inputs(&transport, &installed, None));

        let profile = CredentialProfile::new(
            "Work",
            "test-server",
            HashMap::from([("API_KEY".to_string(), "sk-valid".to_string())]),
        );
        assert!(!missing_required_inputs(
            &transport,
            &installed,
            Some(&profile)
        ));
    }
}
