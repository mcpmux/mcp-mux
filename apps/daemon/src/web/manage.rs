use super::*;
use mcpmux_core::service::CredentialProfileService;
use uuid::Uuid;

async fn reconnect(
    state: &ControlState,
    server: mcpmux_core::InstalledServer,
    revoke: bool,
) -> Result<()> {
    let space = Uuid::parse_str(&server.space_id)?;
    state.pool_service.remove_instance(space, &server.server_id);
    if revoke || !server.enabled {
        state
            .server_manager
            .set_disconnected(&ServerKey::new(space, &server.server_id))
            .await;
    } else {
        handlers::enable_and_connect_server(state, space, &server)
            .await
            .map_err(|e| anyhow::anyhow!(e.message))?;
    }
    Ok(())
}

pub(super) async fn run(admin: &Admin, action: &str, p: Value) -> Result<Value> {
    let state = &admin.control;
    let repos = &state.runtime.repositories;
    let profiles = CredentialProfileService::new(
        repos.credential_profile.clone(),
        repos.installed_server.clone(),
    );
    let clients = state.inbound_client_repo();
    let text = |key: &str| p[key].as_str().context("missing field");
    let id = || text("id");
    let space = || text("space_id");
    let server = || text("server_id");
    let name = || Ok::<_, anyhow::Error>(text("name")?.to_owned());
    match action {
        "import" => {
            let params = mcpmux_control::ConfigImportParams {
                file: "Browser input".into(),
                space_id: Some(space()?.to_owned()),
                dry_run: p["dry_run"] != false,
            };
            return handlers::config_import_raw(state, params, p["document"].to_string())
                .await
                .map_err(|err| anyhow::anyhow!(err.message));
        }
        "keys" => return Ok(json!(clients.list_api_keys(id()?).await?)),
        "issue" => {
            ensure!(
                clients.is_client_approved(id()?).await?,
                "unapproved client"
            );
            let (key, plain, prefix) = handlers::generate_api_key();
            clients
                .create_api_key(&key, id()?, &plain, &prefix, Some(text("label")?), None)
                .await?;
            return Ok(json!({"api_key":plain}));
        }
        "revoke" => clients.revoke_api_key(id()?).await?,
        "lock" => {
            clients
                .set_locked_space(id()?, p["space_id"].as_str())
                .await?
        }
        "rename" => {
            state
                .runtime
                .space_service
                .rename(&id()?.parse()?, name()?)
                .await?;
        }
        "clear" => {
            let key = server()?;
            ensure!(
                !key.is_empty() && !key.contains(['/', '\\']) && !key.contains(".."),
                "invalid server"
            );
            let sid = space()?.parse::<Uuid>()?;
            state
                .runtime
                .server_log_manager
                .clear_logs(&sid.to_string(), key)
                .await?;
        }
        "retention" => {
            let days = serde_json::from_value::<u32>(p["days"].clone())?;
            state
                .runtime
                .app_settings_service
                .set_log_retention_days(days)
                .await?;
            if days > 0 {
                state
                    .runtime
                    .server_log_manager
                    .cleanup_logs_older_than(days)
                    .await?;
            }
        }
        "consent" => {
            let mut gateway = state.gateway_state.write().await;
            let pending = gateway
                .lookup_pending_consent(id()?)
                .map_err(|_| anyhow::anyhow!("Expired request"))?;
            let pending = gateway
                .take_pending_consent(
                    id()?,
                    pending
                        .consent_token
                        .as_deref()
                        .context("Missing consent")?,
                )
                .map_err(|_| anyhow::anyhow!("Invalid consent"))?;
            ensure!(
                mcpmux_gateway::oauth::is_valid_registered_redirect_uri(&pending.redirect_uri),
                "Invalid redirect"
            );
            let mut url = valid_origin(&pending.redirect_uri)?;
            if p["approve"] == true {
                clients.approve_client(&pending.client_id).await?;
                gateway.emit_domain_event(mcpmux_core::DomainEvent::ClientRegistered {
                    client_id: pending.client_id.clone(),
                    client_name: pending
                        .client_name
                        .clone()
                        .unwrap_or_else(|| pending.client_id.clone()),
                    registration_type: None,
                });
                let code = gateway.issue_authorization_code(&pending);
                url.query_pairs_mut().append_pair("code", &code);
            } else {
                url.query_pairs_mut().append_pair("error", "access_denied");
            }
            if let Some(value) = pending.state {
                url.query_pairs_mut().append_pair("state", &value);
            }
            return Ok(json!({"redirect":url.to_string()}));
        }
        "approvals" => {
            let consents = state.gateway_state.read().await.consent_summaries();
            let active = admin.broker.list_pending_ids();
            let mut pending = admin.pending.lock().expect("pending");
            pending.retain(|v| active.contains(&v.request_id));
            return Ok(
                json!({"consents":consents,"requests":*pending,"grants":admin.broker.list_always_allow()}),
            );
        }
        "respond" => {
            let entries = admin.pending.lock().expect("pending");
            let request_id = id()?;
            let item = entries
                .iter()
                .find(|r| r.request_id == request_id)
                .context("request expired")?;
            ensure!(
                admin.broker.respond(
                    request_id,
                    &item.client_id,
                    &item.payload.tool_name,
                    serde_json::from_value(p["decision"].clone())?
                ),
                "request expired"
            );
        }
        "forget" => {
            admin
                .broker
                .revoke_always_allow(&serde_json::from_value(p["grant"].clone())?);
        }
        "builtins" => {
            let r = &repos.space_builtin_config;
            let mut rows = vec![];
            for d in mcpmux_core::builtin_servers() {
                let enabled = r
                    .server_enabled_override(space()?, d.id)
                    .await?
                    .unwrap_or(d.default_enabled);
                let disabled = r.disabled_tools(space()?, d.id).await?;
                let tools=d.tools.iter().map(|t|json!({"name":t.name,"description":t.description,"enabled":!disabled.iter().any(|key|key==t.name)})).collect::<Vec<_>>();
                rows.push(json!({"id":d.id,"name":d.name,"description":d.description,"enabled":enabled,"tools":tools}));
            }
            return Ok(json!(rows));
        }
        "toggle" => {
            let enabled = p["enabled"].as_bool().context("missing enabled")?;
            let r = &repos.space_builtin_config;
            if let Some(tool) = p["tool"].as_str() {
                r.set_tool_enabled(space()?, server()?, tool, enabled)
                    .await?;
            } else {
                r.set_server_enabled(space()?, server()?, enabled).await?;
            }
            state
                .gateway_events
                .emit(mcpmux_core::DomainEvent::BuiltinServerConfigChanged {
                    space_id: space()?.parse()?,
                });
        }
        "profiles" => return Ok(json!(profiles.list_summaries().await?)),
        "profile-create" => {
            return Ok(json!(
                profiles
                    .create(
                        name()?,
                        server()?,
                        None,
                        serde_json::from_value(p["values"].clone())?
                    )
                    .await?
            ))
        }
        "profile-rename" => return Ok(json!(profiles.rename(&id()?.parse()?, name()?).await?)),
        "profile-update" | "profile-delete" => {
            let revoke = action == "profile-delete";
            let affected = if revoke {
                profiles.delete(&id()?.parse()?).await?
            } else {
                profiles
                    .update(
                        &id()?.parse()?,
                        name()?,
                        serde_json::from_value(p["values"].clone())?,
                    )
                    .await?
                    .affected_servers
            };
            let mut failed = 0;
            for item in affected {
                if reconnect(state, item, revoke).await.is_err() {
                    failed += 1;
                }
            }
            ensure!(
                failed == 0,
                "Profile saved. Check {failed} server connections."
            );
        }
        "link" | "restart" => {
            let mut row = repos
                .installed_server
                .get_by_server_id(space()?, server()?)
                .await?
                .context("server missing")?;
            if action == "link" {
                let profile = serde_json::from_value::<Option<Uuid>>(p["profile_id"].clone())?;
                row = state
                    .server_app_service()
                    .update_config(
                        space()?.parse()?,
                        server()?,
                        row.input_values,
                        None,
                        None,
                        None,
                        Some(profile),
                    )
                    .await?;
            }
            reconnect(state, row, false).await?;
        }
        _ => anyhow::bail!("Unknown management action"),
    }
    Ok(json!({"ok":true}))
}
