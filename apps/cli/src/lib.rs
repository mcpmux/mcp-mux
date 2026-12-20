//! `mcpmux-cli` operator CLI implementation.

pub mod args;
pub mod client;

use std::collections::HashMap;
use std::io::IsTerminal;
use std::process::ExitCode;

use anyhow::{bail, Result};
use mcpmux_control::{Method, ServersCreateParams};
use serde_json::{json, Value};

use args::{
    BaseDirsCommand, Cli, ClientsCommand, Command, ConfigCommand, DaemonCommand,
    FeatureSetsCommand, LibraryCommand, OAuthClientCommand, OutputMode, PortCommand,
    RegistryCommand, ServersCommand, SpacesCommand, WorkspaceCommand, WorkspacesCommand,
};
use client::ControlClient;

/// Run the CLI, returning the process exit code.
pub async fn run(cli: Cli) -> Result<ExitCode> {
    let mut client = ControlClient::connect(cli.data_dir.as_deref(), cli.socket.as_deref()).await?;

    match &cli.command {
        Command::Daemon {
            command: DaemonCommand::Status,
        } => {
            let value = client.call(Method::Status, json!({})).await?;
            emit(&cli.output, &value, render_status)?;
        }
        Command::Daemon {
            command: DaemonCommand::Port(sub),
        } => match sub {
            PortCommand::Get => {
                let value = client.call(Method::PortGet, json!({})).await?;
                emit(&cli.output, &value, render_port)?;
            }
            PortCommand::Set { port } => {
                let value = client
                    .call(Method::PortSet, json!({ "port": port }))
                    .await?;
                emit(&cli.output, &value, render_port)?;
            }
            PortCommand::Clear => {
                let value = client.call(Method::PortClear, json!({})).await?;
                emit(&cli.output, &value, render_port)?;
            }
        },
        Command::Daemon {
            command: DaemonCommand::Restart,
        } => {
            return daemon_restart(client, cli.socket.as_deref(), &cli.output).await;
        }
        Command::Health => {
            let value = client.call(Method::Health, json!({})).await?;
            emit(&cli.output, &value, render_health)?;
        }
        Command::Doctor => {
            let value = client.call(Method::Doctor, json!({})).await?;
            let healthy = emit_doctor(&cli.output, &value)?;
            if !healthy {
                return Ok(ExitCode::from(2));
            }
        }
        Command::Logs {
            server,
            space,
            limit,
            level,
            follow,
        } => {
            if *follow {
                run_logs_follow(&mut client, server, space.as_deref()).await?;
            } else {
                let value = client
                    .call(
                        Method::LogsList,
                        json!({
                            "server_id": server,
                            "space_id": space,
                            "limit": limit,
                            "level": level,
                        }),
                    )
                    .await?;
                emit(&cli.output, &value, render_logs)?;
            }
        }
        Command::Spaces { command } => run_spaces(&mut client, &cli, command).await?,
        Command::FeatureSets { command } => run_feature_sets(&mut client, &cli, command).await?,
        Command::Servers { command } => run_servers(&mut client, &cli, command).await?,
        Command::Registry { command } => run_registry(&mut client, &cli, command).await?,
        Command::Library { command } => run_library(&mut client, &cli, command).await?,
        Command::Workspaces { command } => run_workspaces(&mut client, &cli, command).await?,
        Command::Clients { command } => run_clients(&mut client, &cli, command).await?,
        Command::Config { command } => run_config(&mut client, &cli, command).await?,
        Command::Workspace { command } => run_workspace(&mut client, &cli, command).await?,
    }

    Ok(ExitCode::SUCCESS)
}

async fn run_spaces(client: &mut ControlClient, cli: &Cli, command: &SpacesCommand) -> Result<()> {
    match command {
        SpacesCommand::List => {
            let value = client.call(Method::SpacesList, json!({})).await?;
            emit(&cli.output, &value, render_spaces)
        }
        SpacesCommand::Create { name, icon } => {
            let value = client
                .call(Method::SpacesCreate, json!({"name": name, "icon": icon}))
                .await?;
            emit(&cli.output, &value, render_space)
        }
        SpacesCommand::Delete { space_id } => {
            confirm(cli, &format!("delete space {space_id}"))?;
            let value = client
                .call(Method::SpacesDelete, json!({"space_id": space_id}))
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
        SpacesCommand::SetDefault { space_id } => {
            let value = client
                .call(Method::SpacesSetDefault, json!({"space_id": space_id}))
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
        SpacesCommand::BaseDirs { command } => match command {
            BaseDirsCommand::List { space_id } => {
                let value = client
                    .call(Method::BaseDirsList, json!({"space_id": space_id}))
                    .await?;
                emit(&cli.output, &value, render_base_dirs)
            }
            BaseDirsCommand::Add { space_id, path } => {
                let value = client
                    .call(
                        Method::BaseDirsAdd,
                        json!({"space_id": space_id, "path": path}),
                    )
                    .await?;
                emit(&cli.output, &value, render_base_dir)
            }
            BaseDirsCommand::Remove { id } => {
                confirm(cli, &format!("remove base dir {id}"))?;
                let value = client
                    .call(Method::BaseDirsRemove, json!({"id": id}))
                    .await?;
                emit(&cli.output, &value, render_mutation)
            }
        },
    }
}

async fn run_feature_sets(
    client: &mut ControlClient,
    cli: &Cli,
    command: &FeatureSetsCommand,
) -> Result<()> {
    match command {
        FeatureSetsCommand::List { space } => {
            let value = client
                .call(Method::FeatureSetsList, json!({"space_id": space}))
                .await?;
            emit(&cli.output, &value, render_feature_sets)
        }
        FeatureSetsCommand::Get { id } => {
            let value = client
                .call(Method::FeatureSetsGet, json!({"id": id}))
                .await?;
            emit(&cli.output, &value, render_feature_set_detail)
        }
        FeatureSetsCommand::Create {
            name,
            space,
            description,
            icon,
        } => {
            let value = client
                .call(
                    Method::FeatureSetsCreate,
                    json!({
                        "space_id": space,
                        "name": name,
                        "description": description,
                        "icon": icon,
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_feature_set)
        }
        FeatureSetsCommand::Update {
            id,
            name,
            description,
            icon,
        } => {
            let value = client
                .call(
                    Method::FeatureSetsUpdate,
                    json!({
                        "id": id,
                        "name": name,
                        "description": description,
                        "icon": icon,
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_feature_set)
        }
        FeatureSetsCommand::Delete { id } => {
            confirm(cli, &format!("delete feature set {id}"))?;
            let value = client
                .call(Method::FeatureSetsDelete, json!({"id": id}))
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
        FeatureSetsCommand::Include {
            id,
            server,
            space,
            feature_type,
            name,
        } => {
            let value = client
                .call(
                    Method::FeatureSetsAddMember,
                    json!({
                        "feature_set_id": id,
                        "server_id": server,
                        "space_id": space,
                        "feature_type": feature_type,
                        "name": name,
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
        FeatureSetsCommand::Remove {
            id,
            feature,
            server,
            space,
        } => {
            let value = client
                .call(
                    Method::FeatureSetsRemoveMember,
                    json!({
                        "feature_set_id": id,
                        "feature_id": feature,
                        "server_id": server,
                        "space_id": space,
                        "by_name": server.is_some(),
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
    }
}

async fn run_servers(
    client: &mut ControlClient,
    cli: &Cli,
    command: &ServersCommand,
) -> Result<()> {
    match command {
        ServersCommand::List { space } => {
            let value = client
                .call(Method::ServersList, json!({"space_id": space}))
                .await?;
            emit(&cli.output, &value, render_servers)
        }
        ServersCommand::Inspect { server_id } => {
            let value = client
                .call(Method::ServersInspect, json!({"server_id": server_id}))
                .await?;
            emit(&cli.output, &value, render_servers_inspect)
        }
        ServersCommand::Features {
            server_id,
            space,
            feature_type,
        } => {
            let value = client
                .call(
                    Method::ServersFeatures,
                    json!({
                        "server_id": server_id,
                        "space_id": space,
                        "feature_type": feature_type,
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_server_features)
        }
        ServersCommand::Add { server_id, space } => {
            let value = client
                .call(
                    Method::ServersAdd,
                    json!({"server_id": server_id, "space_id": space, "inputs": {}}),
                )
                .await?;
            emit(&cli.output, &value, render_installed_ref)
        }
        ServersCommand::Create(args) => {
            let params = build_servers_create_params(
                &args.server_id,
                args.space.as_deref(),
                args.file.as_deref(),
                args.name.as_deref(),
                args.description.as_deref(),
                args.alias.as_deref(),
                args.icon.as_deref(),
                args.command.as_deref(),
                &args.args,
                &args.env,
                args.url.as_deref(),
                &args.headers,
                &args.inputs,
                args.enable,
            )?;
            let value = client.call(Method::ServersCreate, params).await?;
            emit(&cli.output, &value, render_installed_ref)
        }
        ServersCommand::Configure {
            server_id,
            space,
            file,
        } => {
            let raw = std::fs::read_to_string(file)
                .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", file.display()))?;
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", file.display()))?;
            let value = client
                .call(
                    Method::ServersConfigure,
                    json!({
                        "server_id": server_id,
                        "space_id": space,
                        "inputs": parsed.get("inputs"),
                        "env": parsed.get("env"),
                        "args": parsed.get("args"),
                        "headers": parsed.get("headers"),
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_installed_ref)
        }
        ServersCommand::Enable { server_id, space } => {
            let value = client
                .call(
                    Method::ServersEnable,
                    json!({"server_id": server_id, "space_id": space}),
                )
                .await?;
            emit(&cli.output, &value, render_servers_status)
        }
        ServersCommand::Disable { server_id, space } => {
            let value = client
                .call(
                    Method::ServersDisable,
                    json!({"server_id": server_id, "space_id": space}),
                )
                .await?;
            emit(&cli.output, &value, render_servers_status)
        }
        ServersCommand::Remove { server_id, space } => {
            confirm(cli, &format!("uninstall server {server_id}"))?;
            let value = client
                .call(
                    Method::ServersRemove,
                    json!({"server_id": server_id, "space_id": space}),
                )
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
        ServersCommand::Auth { server_id, space } => {
            match client
                .call(
                    Method::ServersAuthenticate,
                    json!({"server_id": server_id, "space_id": space}),
                )
                .await
            {
                Ok(value) => emit(&cli.output, &value, render_auth_url),
                Err(err) => {
                    let msg = err.to_string();
                    let lower = msg.to_ascii_lowercase();
                    if lower.contains("[dcr_not_supported]")
                        || lower.contains("dynamic client registration not supported")
                        || lower.contains("registration_not_supported")
                    {
                        let space_flag = space
                            .as_deref()
                            .map(|s| format!(" --space {s}"))
                            .unwrap_or_default();
                        bail!(
                            "{msg}\n\n\
                             This server requires a pre-registered OAuth client:\n  \
                             1. Get McpMux's redirect URL:  mcpmux-cli servers oauth-client redirect-url\n  \
                             2. Save client credentials:    mcpmux-cli servers oauth-client set {server_id}{space_flag} --client-id <ID> --prompt-secret\n  \
                             3. Re-run authentication:      mcpmux-cli servers auth {server_id}{space_flag}"
                        );
                    }
                    Err(err)
                }
            }
        }
        ServersCommand::OAuthClient { command } => {
            run_servers_oauth_client(client, cli, command).await
        }
    }
}

async fn run_servers_oauth_client(
    client: &mut ControlClient,
    cli: &Cli,
    command: &OAuthClientCommand,
) -> Result<()> {
    match command {
        OAuthClientCommand::RedirectUrl => {
            let value = client.call(Method::OAuthRedirectUri, json!({})).await?;
            emit(&cli.output, &value, render_oauth_redirect_uri)
        }
        OAuthClientCommand::Get { server_id, space } => {
            let value = client
                .call(
                    Method::ServersOAuthClientGet,
                    json!({"server_id": server_id, "space_id": space}),
                )
                .await?;
            emit(&cli.output, &value, render_oauth_client_status)
        }
        OAuthClientCommand::Set {
            server_id,
            space,
            client_id,
            client_secret_stdin,
            client_secret_env,
            prompt_secret,
            clear_secret,
            auth_method,
            redirect_host,
            scopes,
        } => {
            let mut secret = resolve_cli_client_secret(
                *client_secret_stdin,
                client_secret_env.as_deref(),
                *prompt_secret,
            )?;
            let params = mcpmux_control::ServersOAuthClientSetParams {
                server_id: server_id.clone(),
                space_id: space.clone(),
                client_id: client_id.clone(),
                client_secret: secret.as_mut().map(|s| std::mem::take(&mut **s)),
                clear_client_secret: *clear_secret,
                token_endpoint_auth_method: auth_method.clone(),
                redirect_host: redirect_host.clone(),
                scopes: scopes.clone(),
            };
            let value = client.call(Method::ServersOAuthClientSet, &params).await?;
            emit(&cli.output, &value, render_oauth_client_status)?;
            if cli.output == OutputMode::Human {
                if let Some(hint) = reauth_hint(&value, server_id, space.as_deref()) {
                    println!("{hint}");
                }
            }
            Ok(())
        }
        OAuthClientCommand::Clear { server_id, space } => {
            confirm(
                cli,
                &format!("clear custom OAuth client credentials for server {server_id}"),
            )?;
            let value = client
                .call(
                    Method::ServersOAuthClientClear,
                    json!({"server_id": server_id, "space_id": space}),
                )
                .await?;
            emit(&cli.output, &value, render_oauth_client_status)
        }
    }
}

/// What to run next when saving the client signed the server out.
fn reauth_hint(value: &Value, server_id: &str, space: Option<&str>) -> Option<String> {
    if value.get("reauth_required").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let space_flag = space.map(|s| format!(" --space {s}")).unwrap_or_default();
    Some(format!(
        "Signed out of the previous OAuth client. Sign in again: \
         mcpmux-cli servers auth {server_id}{space_flag}"
    ))
}

/// Hard byte cap for reading a client secret from stdin or interactive prompt
/// so piped streams cannot cause unbounded memory allocation.
const MAX_SECRET_INPUT_BYTES: usize = mcpmux_core::MAX_OAUTH_CLIENT_SECRET_LEN + 64;

fn resolve_cli_client_secret(
    from_stdin: bool,
    from_env: Option<&str>,
    prompt: bool,
) -> Result<Option<zeroize::Zeroizing<String>>> {
    if from_stdin {
        return Ok(Some(read_secret_from_stdin()?));
    }
    if let Some(var_name) = from_env {
        let raw = zeroize::Zeroizing::new(
            std::env::var(var_name)
                .map_err(|_| anyhow::anyhow!("environment variable '{var_name}' is not set"))?,
        );
        let trimmed = raw.trim_end_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            bail!("environment variable '{var_name}' is empty");
        }
        return Ok(Some(zeroize::Zeroizing::new(trimmed.to_string())));
    }
    if prompt {
        return Ok(Some(prompt_secret_no_echo()?));
    }
    Ok(None)
}

/// Read a piped secret from stdin through a duplicate of its descriptor, so it
/// never passes through std's process-wide stdin buffer, which is never
/// wiped. A terminal is refused: typed there, the secret would be echoed.
fn read_secret_from_stdin() -> Result<zeroize::Zeroizing<String>> {
    let stdin = std::io::stdin();
    // Typed at a terminal, the secret would be echoed: that's what
    // `--prompt-secret` is for.
    if stdin.is_terminal() {
        bail!(
            "--client-secret-stdin reads a piped secret; to type it, use --prompt-secret \
             (input is not echoed)"
        );
    }
    #[cfg(unix)]
    let direct = {
        use std::os::fd::AsFd;
        stdin
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(std::fs::File::from)
    };
    #[cfg(windows)]
    let direct = {
        use std::os::windows::io::AsHandle;
        stdin
            .as_handle()
            .try_clone_to_owned()
            .ok()
            .map(std::fs::File::from)
    };
    #[cfg(not(any(unix, windows)))]
    let direct: Option<std::fs::File> = None;

    match direct {
        Some(mut file) => read_secret_from_reader(&mut file),
        None => read_secret_from_reader(&mut stdin.lock()),
    }
}

/// Move secret bytes into a string without leaving an unwiped copy: on invalid
/// UTF-8 the bytes come back out of the error and are wiped with `bytes`.
fn secret_bytes_to_string(
    bytes: &mut zeroize::Zeroizing<Vec<u8>>,
) -> Result<zeroize::Zeroizing<String>> {
    match String::from_utf8(std::mem::take(&mut **bytes)) {
        Ok(text) => Ok(zeroize::Zeroizing::new(text)),
        Err(e) => {
            **bytes = e.into_bytes();
            bail!("client secret input was not valid UTF-8")
        }
    }
}

fn read_secret_from_reader<R: std::io::Read>(reader: &mut R) -> Result<zeroize::Zeroizing<String>> {
    use std::io::Read;

    // Sized for the whole capped input up front: a growing Vec would free
    // earlier copies of the secret without wiping them.
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(MAX_SECRET_INPUT_BYTES + 1));
    reader
        .take((MAX_SECRET_INPUT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_SECRET_INPUT_BYTES {
        bail!(
            "client secret input exceeds maximum allowed length ({} bytes)",
            mcpmux_core::MAX_OAUTH_CLIENT_SECRET_LEN
        );
    }
    let raw = secret_bytes_to_string(&mut bytes)?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        bail!("client secret read from stdin was empty");
    }
    Ok(zeroize::Zeroizing::new(trimmed.to_string()))
}

#[cfg(unix)]
fn prompt_secret_no_echo() -> Result<zeroize::Zeroizing<String>> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::sync::atomic::{AtomicBool, Ordering};

    static PROMPT_INTERRUPTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn on_prompt_signal(_sig: libc::c_int) {
        PROMPT_INTERRUPTED.store(true, Ordering::SeqCst);
    }

    if !std::io::stdin().is_terminal() {
        bail!(
            "--prompt-secret requires an interactive terminal; use --client-secret-stdin or --client-secret-env instead"
        );
    }

    let stdin = std::io::stdin();
    let fd = stdin.as_raw_fd();

    struct TermiosGuard {
        fd: std::os::fd::RawFd,
        original: libc::termios,
    }
    impl Drop for TermiosGuard {
        fn drop(&mut self) {
            // SAFETY: restoring the exact termios snapshot read from this fd.
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
            }
        }
    }

    struct SignalGuard {
        prev_int: libc::sigaction,
        prev_term: libc::sigaction,
    }
    impl Drop for SignalGuard {
        fn drop(&mut self) {
            // SAFETY: restoring the exact previous sigaction structs saved below.
            unsafe {
                libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
                libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
            }
        }
    }

    // SAFETY: `termios` is initialized by `tcgetattr` before being read.
    let mut original = unsafe { std::mem::zeroed::<libc::termios>() };
    if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
        bail!(
            "failed to read terminal attributes: {}",
            std::io::Error::last_os_error()
        );
    }
    let _termios_guard = TermiosGuard { fd, original };

    // Install SIGINT/SIGTERM handlers without SA_RESTART so Ctrl+C interrupts
    // the raw read immediately, letting TermiosGuard restore ECHO cleanly.
    PROMPT_INTERRUPTED.store(false, Ordering::SeqCst);
    let mut action = unsafe { std::mem::zeroed::<libc::sigaction>() };
    action.sa_sigaction = on_prompt_signal as *const () as usize;
    action.sa_flags = 0;
    unsafe {
        libc::sigemptyset(&mut action.sa_mask);
    }
    let mut prev_int = unsafe { std::mem::zeroed::<libc::sigaction>() };
    let mut prev_term = unsafe { std::mem::zeroed::<libc::sigaction>() };
    unsafe {
        libc::sigaction(libc::SIGINT, &action, &mut prev_int);
        libc::sigaction(libc::SIGTERM, &action, &mut prev_term);
    }
    let _signal_guard = SignalGuard {
        prev_int,
        prev_term,
    };

    let mut no_echo = original;
    no_echo.c_lflag &= !libc::ECHO;
    if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &no_echo) } != 0 {
        bail!(
            "failed to disable terminal echo: {}",
            std::io::Error::last_os_error()
        );
    }

    eprint!("OAuth client secret: ");
    std::io::stderr().flush()?;

    // Read directly from fd rather than BufRead::read_line so EINTR from Ctrl+C
    // is observed immediately instead of retried by stdlib. Sized for the cap,
    // so pushes never reallocate (and free an unwiped copy).
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(MAX_SECRET_INPUT_BYTES));
    let mut byte = 0u8;
    loop {
        if PROMPT_INTERRUPTED.load(Ordering::SeqCst) {
            eprintln!();
            bail!("secret prompt cancelled");
        }
        // SAFETY: reading 1 byte into stack buffer `byte` from valid stdin fd.
        let n = unsafe { libc::read(fd, (&mut byte as *mut u8).cast::<libc::c_void>(), 1) };
        if n == 0 {
            break;
        }
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                if PROMPT_INTERRUPTED.load(Ordering::SeqCst) {
                    eprintln!();
                    bail!("secret prompt cancelled");
                }
                continue;
            }
            eprintln!();
            return Err(err.into());
        }
        if byte == b'\n' {
            break;
        }
        if bytes.len() >= MAX_SECRET_INPUT_BYTES {
            eprintln!();
            bail!(
                "client secret input exceeds maximum allowed length ({} bytes)",
                mcpmux_core::MAX_OAUTH_CLIENT_SECRET_LEN
            );
        }
        bytes.push(byte);
    }
    eprintln!();

    let raw = secret_bytes_to_string(&mut bytes)?;
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        bail!("client secret cannot be empty");
    }
    Ok(zeroize::Zeroizing::new(trimmed.to_string()))
}

#[cfg(windows)]
fn prompt_secret_no_echo() -> Result<zeroize::Zeroizing<String>> {
    use std::io::Write;
    use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

    type Handle = *mut std::ffi::c_void;
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6;
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    const INVALID_HANDLE: Handle = std::ptr::without_provenance_mut(usize::MAX);

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> Handle;
        fn GetConsoleMode(h_console_handle: Handle, lp_mode: *mut u32) -> i32;
        fn SetConsoleMode(h_console_handle: Handle, dw_mode: u32) -> i32;
        fn SetConsoleCtrlHandler(
            handler_routine: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
        fn ReadConsoleW(
            h_console_input: Handle,
            lp_buffer: *mut std::ffi::c_void,
            n_number_of_chars_to_read: u32,
            lp_number_of_chars_read: *mut u32,
            p_input_control: *mut std::ffi::c_void,
        ) -> i32;
    }

    static SAVED_HANDLE: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
    static SAVED_MODE: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn restore_console_on_ctrl(_ctrl_type: u32) -> i32 {
        let handle = SAVED_HANDLE.load(Ordering::SeqCst);
        if !handle.is_null() {
            let mode = SAVED_MODE.load(Ordering::SeqCst);
            SetConsoleMode(handle, mode);
        }
        // Return FALSE (0) so default Ctrl+C termination still runs.
        0
    }

    if !std::io::stdin().is_terminal() {
        bail!(
            "--prompt-secret requires an interactive terminal; use --client-secret-stdin or --client-secret-env instead"
        );
    }

    // SAFETY: standard Win32 console handle lookup.
    let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    if handle.is_null() || handle == INVALID_HANDLE {
        bail!(
            "failed to open Windows console input handle: {}",
            std::io::Error::last_os_error()
        );
    }

    let mut original_mode: u32 = 0;
    // SAFETY: `handle` is validated non-null and non-INVALID_HANDLE.
    if unsafe { GetConsoleMode(handle, &mut original_mode) } == 0 {
        bail!(
            "failed to read Windows console mode: {}",
            std::io::Error::last_os_error()
        );
    }

    struct ConsoleModeGuard {
        handle: Handle,
        original_mode: u32,
        ctrl_registered: bool,
    }
    impl Drop for ConsoleModeGuard {
        fn drop(&mut self) {
            SAVED_HANDLE.store(std::ptr::null_mut(), Ordering::SeqCst);
            // SAFETY: restoring the exact console mode saved above.
            unsafe {
                SetConsoleMode(self.handle, self.original_mode);
                if self.ctrl_registered {
                    SetConsoleCtrlHandler(Some(restore_console_on_ctrl), 0);
                }
            }
        }
    }

    SAVED_HANDLE.store(handle, Ordering::SeqCst);
    SAVED_MODE.store(original_mode, Ordering::SeqCst);
    // SAFETY: registering static Win32 console ctrl handler.
    let ctrl_registered = unsafe { SetConsoleCtrlHandler(Some(restore_console_on_ctrl), 1) } != 0;
    let _guard = ConsoleModeGuard {
        handle,
        original_mode,
        ctrl_registered,
    };

    let no_echo_mode = original_mode & !ENABLE_ECHO_INPUT;
    // SAFETY: clearing ENABLE_ECHO_INPUT on the validated console handle.
    if unsafe { SetConsoleMode(handle, no_echo_mode) } == 0 {
        bail!(
            "failed to disable console echo: {}",
            std::io::Error::last_os_error()
        );
    }

    eprint!("OAuth client secret: ");
    std::io::stderr().flush()?;

    // Read UTF-16 straight from the console into a buffer that is wiped:
    // std's stdin keeps a process-wide buffer of its own, which never is.
    const NEWLINE: u16 = b'\n' as u16;
    const CARRIAGE_RETURN: u16 = b'\r' as u16;
    let mut units = zeroize::Zeroizing::new(vec![0u16; MAX_SECRET_INPUT_BYTES + 2]);
    let mut len = 0;
    while len < units.len() && !units[..len].contains(&NEWLINE) {
        let rest = &mut units[len..];
        let mut read: u32 = 0;
        // SAFETY: `rest` is a writable buffer of `rest.len()` UTF-16 units, and
        // `handle` is the validated console input handle.
        let ok = unsafe {
            ReadConsoleW(
                handle,
                rest.as_mut_ptr().cast(),
                u32::try_from(rest.len()).unwrap_or(u32::MAX),
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            bail!(
                "failed to read the console: {}",
                std::io::Error::last_os_error()
            );
        }
        if read == 0 {
            break;
        }
        len += read as usize;
    }
    eprintln!();

    let line = &units[..len];
    let Some(end) = line
        .iter()
        .position(|&unit| unit == NEWLINE || unit == CARRIAGE_RETURN)
        .or((len < units.len()).then_some(len))
    else {
        bail!(
            "client secret input exceeds maximum allowed length ({} bytes)",
            mcpmux_core::MAX_OAUTH_CLIENT_SECRET_LEN
        );
    };
    // Up to 3 UTF-8 bytes per UTF-16 unit: decoding never reallocates.
    let mut secret = zeroize::Zeroizing::new(String::with_capacity(end * 3));
    for decoded in char::decode_utf16(line[..end].iter().copied()) {
        match decoded {
            Ok(ch) => secret.push(ch),
            Err(_) => bail!("client secret input was not valid text"),
        }
    }
    if secret.len() > MAX_SECRET_INPUT_BYTES {
        bail!(
            "client secret input exceeds maximum allowed length ({} bytes)",
            mcpmux_core::MAX_OAUTH_CLIENT_SECRET_LEN
        );
    }
    if secret.trim().is_empty() {
        bail!("client secret cannot be empty");
    }
    Ok(secret)
}

#[cfg(not(any(unix, windows)))]
fn prompt_secret_no_echo() -> Result<zeroize::Zeroizing<String>> {
    bail!(
        "interactive hidden secret prompt is not supported on this platform; use --client-secret-stdin or --client-secret-env instead"
    )
}

async fn run_registry(
    client: &mut ControlClient,
    cli: &Cli,
    command: &RegistryCommand,
) -> Result<()> {
    match command {
        RegistryCommand::List {
            query,
            category,
            refresh,
        } => {
            let value = client
                .call(
                    Method::RegistryList,
                    json!({"query": query, "category": category, "refresh": refresh}),
                )
                .await?;
            emit(&cli.output, &value, render_registry)
        }
        RegistryCommand::Search {
            query,
            category,
            refresh,
        } => {
            let value = client
                .call(
                    Method::RegistrySearch,
                    json!({"query": query, "category": category, "refresh": refresh}),
                )
                .await?;
            emit(&cli.output, &value, render_registry)
        }
    }
}

async fn run_library(
    client: &mut ControlClient,
    cli: &Cli,
    command: &LibraryCommand,
) -> Result<()> {
    match command {
        LibraryCommand::List => {
            let value = client.call(Method::LibraryList, json!({})).await?;
            emit(&cli.output, &value, render_library)
        }
        LibraryCommand::Save { file, no_propagate } => {
            const MAX_LIBRARY_FILE_BYTES: u64 = 4 * 1024 * 1024;
            let meta = std::fs::metadata(file)
                .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", file.display()))?;
            if meta.len() > MAX_LIBRARY_FILE_BYTES {
                bail!(
                    "{} exceeds maximum allowed size ({MAX_LIBRARY_FILE_BYTES} bytes)",
                    file.display()
                );
            }
            let raw = std::fs::read_to_string(file)
                .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", file.display()))?;
            let definition: Value = serde_json::from_str(&raw)
                .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", file.display()))?;

            if !cli.yes {
                let id = definition
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<unnamed>");
                let name = definition
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(id);
                let transport = definition.get("transport").unwrap_or(&definition);
                let target = if let Some(cmd) = transport.get("command").and_then(|v| v.as_str()) {
                    let args: Vec<&str> = transport
                        .get("args")
                        .and_then(|v| v.as_array())
                        .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
                        .unwrap_or_default();
                    let env_names: Vec<&str> = transport
                        .get("env")
                        .and_then(|v| v.as_object())
                        .map(|m| m.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    format!(
                        "stdio: {} {} (env keys: [{}])",
                        cmd,
                        args.join(" "),
                        env_names.join(", ")
                    )
                } else if let Some(url) = transport.get("url").and_then(|v| v.as_str()) {
                    let header_names: Vec<&str> = transport
                        .get("headers")
                        .and_then(|v| v.as_object())
                        .map(|m| m.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    format!("http: {url} (headers: [{}])", header_names.join(", "))
                } else {
                    "unknown transport".to_string()
                };
                let preview = format!(
                    "will save private server '{id}' ({name})\n  {target}\n  propagate to linked spaces: {}",
                    !no_propagate
                );
                match cli.output {
                    OutputMode::Human => println!("{preview}"),
                    OutputMode::Json => eprintln!("{preview}"),
                }
            }
            let action = if *no_propagate {
                "save this server to the private library"
            } else {
                "save this server to the private library and reconnect linked enabled spaces"
            };
            confirm(cli, action)?;

            let value = client
                .call(
                    Method::LibrarySave,
                    json!({
                        "definition": definition,
                        "propagate": !no_propagate,
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_library_saved)
        }
        LibraryCommand::Delete { server_id } => {
            confirm(cli, &format!("delete private server {server_id}"))?;
            let value = client
                .call(Method::LibraryDelete, json!({ "server_id": server_id }))
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
    }
}

async fn run_workspaces(
    client: &mut ControlClient,
    cli: &Cli,
    command: &WorkspacesCommand,
) -> Result<()> {
    match command {
        WorkspacesCommand::List { space } => {
            let value = client
                .call(Method::WorkspacesList, json!({"space_id": space}))
                .await?;
            emit(&cli.output, &value, render_bindings)
        }
        WorkspacesCommand::Bind {
            path,
            space,
            feature_sets,
            binding_type,
        } => {
            let value = client
                .call(
                    Method::WorkspacesBind,
                    json!({
                        "path": path,
                        "space_id": space,
                        "feature_set_ids": feature_sets,
                        "binding_type": binding_type,
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_binding)
        }
        WorkspacesCommand::Unbind { id } => {
            confirm(cli, &format!("remove binding {id}"))?;
            let value = client
                .call(Method::WorkspacesUnbind, json!({"id": id}))
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
    }
}

async fn run_clients(
    client: &mut ControlClient,
    cli: &Cli,
    command: &ClientsCommand,
) -> Result<()> {
    match command {
        ClientsCommand::List => {
            let value = client.call(Method::ClientsList, json!({})).await?;
            emit(&cli.output, &value, render_clients)
        }
        ClientsCommand::Create { name, client_type } => {
            let value = client
                .call(
                    Method::ClientsCreate,
                    json!({"name": name, "client_type": client_type}),
                )
                .await?;
            emit(&cli.output, &value, render_client_created)
        }
        ClientsCommand::Delete { id } => {
            confirm(cli, &format!("delete client {id}"))?;
            let value = client
                .call(Method::ClientsDelete, json!({"id": id}))
                .await?;
            emit(&cli.output, &value, render_mutation)
        }
    }
}

async fn run_config(client: &mut ControlClient, cli: &Cli, command: &ConfigCommand) -> Result<()> {
    match command {
        ConfigCommand::Export {
            format,
            server,
            space,
            include_secrets,
        } => {
            let value = client
                .call(
                    Method::ConfigExport,
                    json!({
                        "format": format,
                        "server_id": server,
                        "space_id": space,
                        "include_secrets": include_secrets,
                    }),
                )
                .await?;
            emit(&cli.output, &value, render_config_export)
        }
        ConfigCommand::ExportSpace { space, out } => {
            let value = client
                .call(Method::ConfigExportSpace, json!({"space_id": space}))
                .await?;
            match out {
                Some(path) => {
                    let content = value.get("content").and_then(Value::as_str).unwrap_or("");
                    write_private_file(path, content.as_bytes())
                        .map_err(|e| anyhow::anyhow!("cannot write {}: {e}", path.display()))?;
                    if cli.output == OutputMode::Human {
                        println!(
                            "wrote {} server(s) to {}",
                            value
                                .get("server_count")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            path.display()
                        );
                    } else {
                        println!("{}", serde_json::to_string_pretty(&value)?);
                    }
                    Ok(())
                }
                None => emit(&cli.output, &value, render_config_export_space),
            }
        }
        ConfigCommand::Import {
            file,
            space,
            dry_run,
        } => {
            let file = daemon_side_path(file)?;
            let call = |dry_run: bool| {
                json!({
                    "file": file.to_string_lossy(),
                    "space_id": space,
                    "dry_run": dry_run,
                })
            };
            if !dry_run {
                // Show what the import adds, changes and removes, and what
                // each server runs, before anything is written. In JSON mode
                // it goes to stderr, keeping stdout for the result.
                let plan = client.call(Method::ConfigImport, call(true)).await?;
                if !cli.yes {
                    let lines = config_import_plan(&plan, "will import:");
                    match cli.output {
                        OutputMode::Human => lines.iter().for_each(|l| println!("{l}")),
                        OutputMode::Json => lines.iter().for_each(|l| eprintln!("{l}")),
                    }
                }
                confirm(cli, "import these servers (new ones start enabled)")?;
            }
            let value = client.call(Method::ConfigImport, call(*dry_run)).await?;
            emit(&cli.output, &value, render_config_import)
        }
        ConfigCommand::Validate { file } => {
            let file = daemon_side_path(file)?;
            let value = client
                .call(
                    Method::ConfigValidate,
                    json!({"file": file.to_string_lossy()}),
                )
                .await?;
            emit(&cli.output, &value, render_config_validate)
        }
    }
}

/// The daemon opens files itself, relative to its own working directory
/// (`/` under systemd), so send it an absolute path resolved against the
/// operator's current directory.
fn daemon_side_path(path: &std::path::Path) -> Result<std::path::PathBuf> {
    std::path::absolute(path).map_err(|e| anyhow::anyhow!("cannot resolve {}: {e}", path.display()))
}

fn parse_key_val(raw: &str, flag: &str) -> Result<(String, String)> {
    let Some((key, value)) = raw.split_once('=') else {
        bail!("{flag} must be KEY=VALUE, got '{raw}'");
    };
    if key.is_empty() {
        bail!("{flag} key cannot be empty in '{raw}'");
    }
    Ok((key.to_string(), value.to_string()))
}

fn read_string_field(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => bail!("field '{key}' in server file must be a string"),
    }
}

fn read_string_list(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| anyhow::anyhow!("field '{key}' entries must be strings"))
            })
            .collect(),
        Some(_) => bail!("field '{key}' in server file must be an array of strings"),
    }
}

fn read_string_map(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<HashMap<String, String>> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(HashMap::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| {
                v.as_str()
                    .map(|s| (k.clone(), s.to_string()))
                    .ok_or_else(|| anyhow::anyhow!("field '{key}.{k}' must be a string"))
            })
            .collect(),
        Some(_) => bail!("field '{key}' in server file must be a JSON object"),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_servers_create_params(
    server_id: &str,
    space_id: Option<&str>,
    file: Option<&std::path::Path>,
    name: Option<&str>,
    description: Option<&str>,
    alias: Option<&str>,
    icon: Option<&str>,
    command: Option<&str>,
    args: &[String],
    env: &[String],
    url: Option<&str>,
    headers: &[String],
    inputs: &[String],
    enable: bool,
) -> Result<ServersCreateParams> {
    let mut params = ServersCreateParams {
        server_id: server_id.to_string(),
        space_id: space_id.map(str::to_string),
        enable,
        ..Default::default()
    };

    if let Some(file) = file {
        let raw = std::fs::read_to_string(file)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", file.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| anyhow::anyhow!("{} is not valid JSON: {e}", file.display()))?;
        let obj = parsed
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("{} must contain a JSON object", file.display()))?;
        if obj.contains_key("mcpServers") {
            bail!(
                "{} looks like a full mcpServers document; use `mcpmux-cli config import` or pass a single server object",
                file.display()
            );
        }
        params.name = read_string_field(obj, "name")?;
        params.description = read_string_field(obj, "description")?;
        params.alias = read_string_field(obj, "alias")?;
        params.icon = read_string_field(obj, "icon")?;
        params.command = read_string_field(obj, "command")?;
        params.args = read_string_list(obj, "args")?;
        params.env = read_string_map(obj, "env")?;
        params.url = read_string_field(obj, "url")?;
        params.headers = read_string_map(obj, "headers")?;
        params.inputs = read_string_map(obj, "inputs")?;
    }

    if let Some(name) = name {
        params.name = Some(name.to_string());
    }
    if let Some(description) = description {
        params.description = Some(description.to_string());
    }
    if let Some(alias) = alias {
        params.alias = Some(alias.to_string());
    }
    if let Some(icon) = icon {
        params.icon = Some(icon.to_string());
    }
    if let Some(command) = command {
        params.command = Some(command.to_string());
    }
    if !args.is_empty() {
        params.args = args.to_vec();
    }
    for item in env {
        let (k, v) = parse_key_val(item, "--env")?;
        params.env.insert(k, v);
    }
    if let Some(url) = url {
        params.url = Some(url.to_string());
    }
    for item in headers {
        let (k, v) = parse_key_val(item, "--header")?;
        params.headers.insert(k, v);
    }
    for item in inputs {
        let (k, v) = parse_key_val(item, "--input")?;
        params.inputs.insert(k, v);
    }

    match (&params.command, &params.url) {
        (Some(_), Some(_)) => bail!("specify either --command or --url, not both"),
        (None, None) => bail!("specify either --command (stdio) or --url (http)"),
        (Some(cmd), None) if cmd.trim().is_empty() => bail!("--command cannot be empty"),
        (None, Some(u)) if u.trim().is_empty() => bail!("--url cannot be empty"),
        _ => {}
    }

    Ok(params)
}

async fn run_workspace(
    client: &mut ControlClient,
    cli: &Cli,
    command: &WorkspaceCommand,
) -> Result<()> {
    match command {
        WorkspaceCommand::Config {
            path,
            client: target,
        } => {
            let value = client
                .call(
                    Method::WorkspaceConfig,
                    json!({"path": path, "client": target}),
                )
                .await?;
            emit(&cli.output, &value, render_workspace_config)
        }
    }
}

async fn run_logs_follow(
    client: &mut ControlClient,
    server: &str,
    space: Option<&str>,
) -> Result<()> {
    // Print a bounded initial snapshot, then stream domain events.
    let initial = client
        .call(
            Method::LogsList,
            json!({"server_id": server, "space_id": space, "limit": 50}),
        )
        .await?;
    render_logs(&initial)?;

    eprintln!("following daemon events (Ctrl-C to stop)...");
    client
        .subscribe(|envelope| {
            let event = serde_json::to_string(&envelope.event).unwrap_or_default();
            println!("{event}");
        })
        .await
}

// =============================================================================
// Output
// =============================================================================

fn emit(mode: &OutputMode, value: &Value, human: fn(&Value) -> Result<()>) -> Result<()> {
    match mode {
        OutputMode::Json => {
            println!("{}", serde_json::to_string_pretty(value)?);
            Ok(())
        }
        OutputMode::Human => human(value),
    }
}

/// Write a file only its owner can read: exports can hold server commands
/// and URLs worth keeping private.
fn write_private_file(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // `mode` only applies to a new file; tighten an existing one too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents)
}

/// Whether a destructive command may go ahead without asking (`--yes`), must
/// ask, or must be refused (no terminal to ask on).
fn may_skip_prompt(yes: bool, interactive: bool, action: &str) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !interactive {
        bail!("refusing to {action} without --yes (no interactive terminal)");
    }
    Ok(false)
}

fn confirm(cli: &Cli, action: &str) -> Result<()> {
    if may_skip_prompt(cli.yes, std::io::stdin().is_terminal(), action)? {
        return Ok(());
    }
    eprint!("About to {action}. Continue? [y/N] ");
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    if !matches!(input.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        bail!("aborted");
    }
    Ok(())
}

fn render_status(value: &Value) -> Result<()> {
    println!(
        "daemon {} (pid {})  gateway {}  data {}",
        str_at(value, "version"),
        str_at(value, "pid"),
        str_at(value, "gateway_url"),
        str_at(value, "data_dir"),
    );
    println!(
        "servers: {} enabled, {} connected   auth_disabled={}",
        str_at(value, "enabled_servers"),
        str_at(value, "connected_servers"),
        str_at(value, "auth_disabled"),
    );
    Ok(())
}

fn render_port(value: &Value) -> Result<()> {
    let persisted = match value.get("persisted_port") {
        Some(Value::Number(n)) => format!("{}", n),
        _ => "<unset>".to_string(),
    };
    println!(
        "persisted_port: {}  active_port: {}  default_port: {}",
        persisted,
        str_at(value, "active_port"),
        str_at(value, "default_port"),
    );
    Ok(())
}

/// Print a doctor report and return whether it is healthy.
fn emit_doctor(mode: &OutputMode, value: &Value) -> Result<bool> {
    let healthy = value
        .get("healthy")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match mode {
        OutputMode::Json => {
            println!("{}", serde_json::to_string_pretty(value)?);
        }
        OutputMode::Human => {
            for check in as_array(value.get("checks").unwrap_or(&Value::Null)) {
                let marker = match str_at(check, "status").as_str() {
                    "ok" => "ok  ",
                    "warn" => "warn",
                    "fail" => "FAIL",
                    _ => "skip",
                };
                println!(
                    "[{marker}] {}: {}",
                    str_at(check, "id"),
                    str_at(check, "message")
                );
                let hint = str_at(check, "hint");
                if !hint.is_empty() {
                    println!("       hint: {hint}");
                }
            }
            println!("overall: {}", if healthy { "healthy" } else { "unhealthy" });
        }
    }
    Ok(healthy)
}

fn render_health(value: &Value) -> Result<()> {
    println!(
        "{} (version {}, pid {})",
        str_at(value, "status"),
        str_at(value, "version"),
        str_at(value, "pid"),
    );
    Ok(())
}

fn render_logs(value: &Value) -> Result<()> {
    for entry in as_array(value) {
        println!(
            "{} [{}] {}: {}",
            str_at(entry, "timestamp"),
            str_at(entry, "level"),
            str_at(entry, "source"),
            str_at(entry, "message"),
        );
    }
    Ok(())
}

fn render_spaces(value: &Value) -> Result<()> {
    for space in as_array(value) {
        let default = if space.get("is_default").and_then(Value::as_bool) == Some(true) {
            " (default)"
        } else {
            ""
        };
        println!(
            "{}  {}{}",
            str_at(space, "id"),
            str_at(space, "name"),
            default
        );
    }
    Ok(())
}

fn render_space(value: &Value) -> Result<()> {
    println!("{}  {}", str_at(value, "id"), str_at(value, "name"));
    Ok(())
}

fn render_base_dirs(value: &Value) -> Result<()> {
    for dir in as_array(value) {
        println!("{}  {}", str_at(dir, "id"), str_at(dir, "path"));
    }
    Ok(())
}

fn render_base_dir(value: &Value) -> Result<()> {
    println!("{}  {}", str_at(value, "id"), str_at(value, "path"));
    Ok(())
}

fn render_feature_sets(value: &Value) -> Result<()> {
    for set in as_array(value) {
        println!(
            "{}  {}  [space {}]",
            str_at(set, "id"),
            str_at(set, "name"),
            str_at(set, "space_id"),
        );
    }
    Ok(())
}

fn render_feature_set(value: &Value) -> Result<()> {
    println!("{}  {}", str_at(value, "id"), str_at(value, "name"));
    Ok(())
}

fn render_feature_set_detail(value: &Value) -> Result<()> {
    println!("{}  {}", str_at(value, "id"), str_at(value, "name"));
    let members = value.get("members").map(as_array).unwrap_or_default();
    println!("members: {}", members.len());
    for member in members {
        println!(
            "  {} {} {}",
            str_at(member, "mode"),
            str_at(member, "member_type"),
            str_at(member, "member_id"),
        );
    }
    Ok(())
}

fn render_servers(value: &Value) -> Result<()> {
    for server in as_array(value) {
        println!(
            "{}  {}  enabled={} status={} space={}",
            str_at(server, "server_id"),
            str_at(server, "name"),
            str_at(server, "enabled"),
            str_at(server, "status"),
            str_at(server, "space_id"),
        );
    }
    Ok(())
}

fn render_servers_inspect(value: &Value) -> Result<()> {
    for server in as_array(value) {
        println!(
            "{}  {}  space={}  enabled={}  transport={}",
            str_at(server, "server_id"),
            str_at(server, "name"),
            str_at(server, "space_id"),
            str_at(server, "enabled"),
            str_at(server, "transport"),
        );
        println!(
            "  configured inputs: {}",
            join_keys(server, "configured_inputs")
        );
        println!("  env overrides: {}", join_keys(server, "env_overrides"));
        println!("  extra headers: {}", join_keys(server, "extra_headers"));
        if server
            .get("oauth_client_configured")
            .and_then(Value::as_bool)
            == Some(true)
        {
            let secret_state = if server
                .get("oauth_client_has_secret")
                .and_then(Value::as_bool)
                == Some(true)
            {
                "saved (encrypted)"
            } else {
                "none"
            };
            println!(
                "  oauth client: custom (client_id={}, secret={secret_state})",
                str_at(server, "oauth_client_id"),
            );
        }
    }
    Ok(())
}

fn render_server_features(value: &Value) -> Result<()> {
    for feature in as_array(value) {
        println!(
            "{}  {}  {}  available={}",
            str_at(feature, "feature_type"),
            str_at(feature, "feature_name"),
            str_at(feature, "id"),
            str_at(feature, "available"),
        );
    }
    Ok(())
}

fn render_installed_ref(value: &Value) -> Result<()> {
    println!(
        "{}  {}  enabled={}",
        str_at(value, "server_id"),
        str_at(value, "id"),
        str_at(value, "enabled"),
    );
    Ok(())
}

fn render_servers_status(value: &Value) -> Result<()> {
    println!(
        "{}  enabled={} status={}",
        str_at(value, "server_id"),
        str_at(value, "enabled"),
        str_at(value, "status"),
    );
    Ok(())
}

fn render_auth_url(value: &Value) -> Result<()> {
    println!("Open this URL to authorize {}:", str_at(value, "server_id"));
    println!("{}", str_at(value, "authorization_url"));
    Ok(())
}

fn render_oauth_redirect_uri(value: &Value) -> Result<()> {
    println!(
        "OAuth Redirect URL (recommended): {}",
        str_at(value, "localhost_redirect_uri")
    );
    println!(
        "Loopback IP Redirect URL:         {}",
        str_at(value, "loopback_ip_redirect_uri")
    );
    println!(
        "Callback port:                    {}",
        str_at(value, "callback_port")
    );
    Ok(())
}

fn render_oauth_client_status(value: &Value) -> Result<()> {
    let user_configured = value
        .get("user_configured")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_secret = value
        .get("has_client_secret")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let client_id = str_at(value, "client_id");
    let auth_method = str_at(value, "token_endpoint_auth_method");

    println!(
        "server: {}  space={}",
        str_at(value, "server_id"),
        str_at(value, "space_id")
    );
    println!(
        "mode: {}",
        if user_configured {
            "pre-registered (user-configured)"
        } else {
            "automatic (CIMD/DCR)"
        }
    );
    println!(
        "client_id: {}",
        if client_id.is_empty() {
            "<none>"
        } else {
            &client_id
        }
    );
    println!(
        "client_secret: {}",
        if has_secret {
            "saved (encrypted)"
        } else {
            "none"
        }
    );
    println!(
        "token_endpoint_auth_method: {}",
        if auth_method.is_empty() {
            "auto"
        } else {
            &auth_method
        }
    );
    let scopes = str_at(value, "scopes");
    println!(
        "scopes: {}",
        if scopes.is_empty() {
            "advertised by the server"
        } else {
            &scopes
        }
    );
    println!("redirect_uri: {}", str_at(value, "redirect_uri"));
    Ok(())
}

fn render_bindings(value: &Value) -> Result<()> {
    for binding in as_array(value) {
        let feature_sets = binding
            .get("feature_set_ids")
            .map(as_array)
            .unwrap_or_default()
            .into_iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "{}  {}  type={} space={} feature_sets=[{}]",
            str_at(binding, "id"),
            str_at(binding, "workspace_root"),
            str_at(binding, "binding_type"),
            str_at(binding, "space_id"),
            feature_sets,
        );
    }
    Ok(())
}

fn render_binding(value: &Value) -> Result<()> {
    println!(
        "{}  {}  space={}",
        str_at(value, "id"),
        str_at(value, "workspace_root"),
        str_at(value, "space_id"),
    );
    Ok(())
}

fn render_clients(value: &Value) -> Result<()> {
    for client in as_array(value) {
        let locked = if str_at(client, "locked_space_id").is_empty() {
            String::new()
        } else {
            format!(" locked_to={}", str_at(client, "locked_space_id"))
        };
        println!(
            "{}  {}  type={} approved={}{}",
            str_at(client, "id"),
            str_at(client, "name"),
            str_at(client, "type"),
            str_at(client, "approved"),
            locked,
        );
    }
    Ok(())
}

fn render_client_created(value: &Value) -> Result<()> {
    println!(
        "{}  {}  type={}",
        str_at(value, "id"),
        str_at(value, "name"),
        str_at(value, "type")
    );
    if let Some(key) = value.get("api_key").and_then(Value::as_str) {
        println!("API key (shown once): {key}");
    }
    Ok(())
}

fn render_config_export(value: &Value) -> Result<()> {
    print!("{}", str_at(value, "content"));
    if !str_at(value, "content").ends_with('\n') {
        println!();
    }
    Ok(())
}

fn render_config_export_space(value: &Value) -> Result<()> {
    print!("{}", str_at(value, "content"));
    if !str_at(value, "content").ends_with('\n') {
        println!();
    }
    Ok(())
}

/// Lines listing the env and header values an import keeps out of the
/// Space file (input ids per server, never values).
fn stored_as_inputs_lines(value: &Value, what: &str) -> Vec<String> {
    let Some(stored) = value.get("stored_as_inputs").and_then(Value::as_object) else {
        return Vec::new();
    };
    if stored.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "env/header values {what} as server inputs, not in the Space file:"
    )];
    for (key, ids) in stored {
        let ids: Vec<&str> = as_array(ids)
            .into_iter()
            .filter_map(Value::as_str)
            .collect();
        lines.push(format!("  {key}: {}", ids.join(", ")));
    }
    lines
}

/// The lines describing an import plan (a dry-run response) under `heading`.
fn config_import_plan(value: &Value, heading: &str) -> Vec<String> {
    let mut lines = vec![heading.to_string()];
    for (mark, key) in [("+", "added"), ("~", "updated"), ("-", "removed")] {
        for id in as_array(value.get(key).unwrap_or(&Value::Null)) {
            if let Some(id) = id.as_str() {
                lines.push(format!("  {mark} {id}"));
            }
        }
    }
    if let Some(launches) = value.get("launches").and_then(Value::as_object) {
        lines.push("servers in the file run:".to_string());
        for (key, launch) in launches {
            lines.push(format!("  {key}: {}", launch.as_str().unwrap_or_default()));
        }
    }
    lines.extend(stored_as_inputs_lines(value, "will be stored encrypted"));
    lines
}

fn render_config_import(value: &Value) -> Result<()> {
    let dry = value
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if dry {
        for line in config_import_plan(value, "dry run - would import:") {
            println!("{line}");
        }
        return Ok(());
    }
    println!(
        "imported: {} added, {} updated, {} removed",
        as_array(value.get("added").unwrap_or(&Value::Null)).len(),
        as_array(value.get("updated").unwrap_or(&Value::Null)).len(),
        as_array(value.get("removed").unwrap_or(&Value::Null)).len(),
    );
    for line in stored_as_inputs_lines(value, "stored encrypted") {
        println!("{line}");
    }
    let backup = str_at(value, "backup");
    if !backup.is_empty() {
        println!("backup: {backup}");
    }
    for line in purge_failure_lines(value) {
        eprintln!("{line}");
    }
    Ok(())
}

/// Warnings for removed servers whose stored credentials or OAuth client an
/// import could not delete.
fn purge_failure_lines(value: &Value) -> Vec<String> {
    as_array(value.get("purge_failures").unwrap_or(&Value::Null))
        .into_iter()
        .map(|failure| {
            format!(
                "warning: credentials of removed server {} were not all deleted: {}",
                str_at(failure, "server_id"),
                str_at(failure, "error")
            )
        })
        .collect()
}

fn render_config_validate(value: &Value) -> Result<()> {
    let valid = value.get("valid").and_then(Value::as_bool).unwrap_or(false);
    println!("valid: {valid}");
    for server in as_array(value.get("servers").unwrap_or(&Value::Null)) {
        if let Some(id) = server.as_str() {
            println!("  {id}");
        }
    }
    for warning in as_array(value.get("warnings").unwrap_or(&Value::Null)) {
        if let Some(w) = warning.as_str() {
            println!("warning: {w}");
        }
    }
    Ok(())
}

fn render_workspace_config(value: &Value) -> Result<()> {
    print!("{}", str_at(value, "content"));
    if !str_at(value, "content").ends_with('\n') {
        println!();
    }
    Ok(())
}

fn render_registry(value: &Value) -> Result<()> {
    for server in as_array(value) {
        let installed = if server.get("installed").and_then(Value::as_bool) == Some(true) {
            " [installed]"
        } else {
            ""
        };
        let publisher = str_at(server, "publisher");
        let by = if publisher.is_empty() {
            String::new()
        } else {
            format!(" by {publisher}")
        };
        println!(
            "{}  {}{}  ({}, auth={}){}",
            str_at(server, "id"),
            str_at(server, "name"),
            by,
            str_at(server, "transport"),
            str_at(server, "auth"),
            installed,
        );
    }
    Ok(())
}

fn render_mutation(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}

fn render_library(value: &Value) -> Result<()> {
    for server in as_array(value) {
        let transport = server
            .get("transport")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        println!(
            "{}  {}  ({})",
            str_at(server, "id"),
            str_at(server, "name"),
            transport
        );
    }
    Ok(())
}

fn render_library_saved(value: &Value) -> Result<()> {
    let def = value.get("definition").unwrap_or(value);
    let propagated = value
        .get("propagated_spaces")
        .map(as_array)
        .unwrap_or_default()
        .len();
    println!(
        "{}  {}  (propagated_spaces={})",
        str_at(def, "id"),
        str_at(def, "name"),
        propagated
    );
    Ok(())
}

// =============================================================================
// `daemon restart` — stop the running daemon and re-exec it with the same
// arguments. Unix-only because we read /proc/<pid>/{exe,cmdline,environ}.
// Refuses to touch a systemd-supervised daemon. Caller must close the
// control socket before invoking this.
// =============================================================================

/// How long the old daemon may take to drain and exit after SIGTERM.
#[cfg(unix)]
const RESTART_EXIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the replacement daemon may take to answer on its control socket.
#[cfg(unix)]
const RESTART_READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[cfg(unix)]
async fn daemon_restart(
    mut client: ControlClient,
    socket_override: Option<&std::path::Path>,
    mode: &OutputMode,
) -> Result<ExitCode> {
    let status = client.call(Method::Status, json!({})).await?;
    let pid: u32 = str_at(&status, "pid")
        .parse()
        .map_err(|_| anyhow::anyhow!("daemon status did not return a numeric pid"))?;
    // Signal only the process actually serving the socket, and only when the
    // OS says which one that is.
    let Some(peer) = client.peer_pid() else {
        bail!("cannot tell which process serves the control socket; refusing to signal it");
    };
    if u32::try_from(peer).ok() != Some(pid) {
        bail!(
            "the daemon reported pid {pid}, but the socket is served by pid {peer}; \
             refusing to signal either"
        );
    }
    let data_dir = str_at(&status, "data_dir");

    let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
    if !proc.exists() {
        bail!("daemon pid {pid} is not running");
    }

    // A daemon that systemd started lives in its own `<unit>.service`
    // cgroup. Killing it and spawning an unsupervised copy would lose
    // supervision, so send the operator to systemctl instead. (Environment
    // markers such as INVOCATION_ID are inherited by ordinary terminal
    // sessions, so they cannot tell the two cases apart.)
    if let Some(unit) = supervising_systemd_unit(pid) {
        let scope = if unit.user { "--user " } else { "" };
        bail!(
            "daemon pid {pid} is managed by systemd unit {}; restart it with \
             `systemctl {scope}restart {}`",
            unit.name,
            unit.name
        );
    }

    let exe = std::fs::read_link(proc.join("exe"))
        .map_err(|e| anyhow::anyhow!("cannot resolve /proc/{pid}/exe: {e}"))?;
    let cmdline = std::fs::read(proc.join("cmdline"))
        .map_err(|e| anyhow::anyhow!("cannot read /proc/{pid}/cmdline: {e}"))?;
    let raw_args: Vec<String> = cmdline
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    let args: Vec<String> = raw_args.iter().skip(1).cloned().collect();

    drop(client);

    // SAFETY: plain signal delivery to a pid we just read from the daemon.
    if unsafe { libc::kill(pid as i32, libc::SIGTERM) } != 0 {
        bail!(
            "cannot signal daemon pid {pid}: {}",
            std::io::Error::last_os_error()
        );
    }

    // The data-dir lock and the gateway port are released only when the old
    // process exits; the control socket disappears long before that.
    if !wait_for_exit(pid, RESTART_EXIT_TIMEOUT).await {
        bail!(
            "daemon pid {pid} did not exit within {}s of SIGTERM; not starting a replacement",
            RESTART_EXIT_TIMEOUT.as_secs()
        );
    }

    let mut cmd = tokio::process::Command::new(&exe);
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    mcpmux_gateway::pool::transport::configure_child_process_platform(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow::anyhow!("failed to spawn {}: {e}", exe.display()))?;
    let new_pid = child
        .id()
        .ok_or_else(|| anyhow::anyhow!("replacement daemon exited immediately"))?;

    // Report success only once the replacement answers as itself.
    let socket_path = match socket_override {
        Some(path) => path.to_path_buf(),
        None => mcpmux_runtime::control_socket_path(std::path::Path::new(&data_dir)),
    };
    let deadline = tokio::time::Instant::now() + RESTART_READY_TIMEOUT;
    loop {
        if let Some(exit) = child.try_wait()? {
            bail!(
                "replacement daemon exited during startup ({exit}); run `{} {}` in a \
                 terminal to see why",
                exe.display(),
                args.join(" ")
            );
        }
        if let Ok(mut fresh) = ControlClient::connect(None, Some(&socket_path)).await {
            if let Ok(status) = fresh.call(Method::Status, json!({})).await {
                if str_at(&status, "pid") == new_pid.to_string() {
                    break;
                }
            }
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "replacement daemon (pid {new_pid}) did not answer on {} within {}s",
                socket_path.display(),
                RESTART_READY_TIMEOUT.as_secs()
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    let summary = json!({
        "previous_pid": pid,
        "new_pid": new_pid,
        "binary": exe.display().to_string(),
        "args": args,
    });
    emit(mode, &summary, render_restart)?;
    Ok(ExitCode::SUCCESS)
}

/// The systemd service unit supervising a process.
#[cfg(unix)]
struct SystemdUnit {
    name: String,
    /// Started by the per-user manager (`systemctl --user`).
    user: bool,
}

/// The `.service` unit whose cgroup holds `pid`, unless this CLI runs in
/// that same cgroup (then the daemon was started by hand from this session,
/// e.g. inside a terminal multiplexer that itself runs as a service).
#[cfg(unix)]
fn supervising_systemd_unit(pid: u32) -> Option<SystemdUnit> {
    let daemon = unified_cgroup(&format!("/proc/{pid}/cgroup"))?;
    if unified_cgroup("/proc/self/cgroup").as_deref() == Some(daemon.as_str()) {
        return None;
    }
    let leaf = daemon.rsplit('/').next()?;
    leaf.ends_with(".service").then(|| SystemdUnit {
        name: leaf.to_string(),
        user: daemon.contains("/user@"),
    })
}

/// The cgroup v2 path (`0::<path>`) from a `/proc/<pid>/cgroup` file.
#[cfg(unix)]
fn unified_cgroup(path: &str) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("0::").map(str::to_string))
}

/// Wait until `pid` has exited. A zombie (exited, not yet reaped by its
/// parent) counts as exited: it holds no locks, sockets or ports.
#[cfg(unix)]
async fn wait_for_exit(pid: u32, timeout: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !process_alive(pid) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // Format: `<pid> (<comm>) <state> ...`; comm may contain spaces/parens.
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.trim_start().chars().next());
    !matches!(state, Some('Z') | Some('X') | None)
}

#[cfg(not(unix))]
async fn daemon_restart(
    _client: ControlClient,
    _socket_override: Option<&std::path::Path>,
    _mode: &OutputMode,
) -> Result<ExitCode> {
    bail!(
        "daemon restart is only supported on unix; use the supervisor (systemd, launchd) instead"
    );
}

#[cfg(unix)]
fn render_restart(value: &Value) -> Result<()> {
    println!(
        "restarted: previous_pid={} new_pid={} binary={}",
        str_at(value, "previous_pid"),
        str_at(value, "new_pid"),
        str_at(value, "binary"),
    );
    Ok(())
}

fn as_array(value: &Value) -> Vec<&Value> {
    value
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn str_at(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn join_keys(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {

    #[cfg(unix)]
    #[test]
    fn export_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mcpmux-cli-out-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let existing = dir.join("space.json");
        std::fs::write(&existing, "old").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        let fresh = dir.join("fresh.json");
        let _ = std::fs::remove_file(&fresh);
        for file in [&existing, &fresh] {
            write_private_file(file, b"{}").unwrap();
            assert_eq!(std::fs::read_to_string(file).unwrap(), "{}");
            let mode = std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}", file.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    #[test]
    fn destructive_commands_without_a_terminal_need_yes() {
        assert!(may_skip_prompt(true, false, "import").unwrap());
        assert!(!may_skip_prompt(false, true, "import").unwrap());
        let err = may_skip_prompt(false, false, "import").unwrap_err();
        assert!(err.to_string().contains("without --yes"), "{err}");
    }

    #[test]
    fn the_import_plan_names_what_runs() {
        let plan = serde_json::json!({
            "dry_run": true, "added": ["a"], "updated": [], "removed": ["b"],
            "launches": {"a": "npx -y pkg  [env: NODE_OPTIONS]"}
        });
        assert_eq!(
            config_import_plan(&plan, "will import:"),
            [
                "will import:",
                "  + a",
                "  - b",
                "servers in the file run:",
                "  a: npx -y pkg  [env: NODE_OPTIONS]",
            ]
        );
    }

    #[test]
    fn a_client_save_that_signed_out_says_how_to_sign_in_again() {
        let signed_out = serde_json::json!({"server_id": "hubspot", "reauth_required": true});
        assert_eq!(
            reauth_hint(&signed_out, "hubspot", Some("work")).as_deref(),
            Some(
                "Signed out of the previous OAuth client. Sign in again: \
                 mcpmux-cli servers auth hubspot --space work"
            )
        );
        assert!(reauth_hint(&signed_out, "hubspot", None)
            .unwrap()
            .ends_with("servers auth hubspot"));
        // Kept the sign-in, or from a daemon that doesn't say
        assert!(reauth_hint(&serde_json::json!({"reauth_required": false}), "x", None).is_none());
        assert!(reauth_hint(&serde_json::json!({}), "x", None).is_none());
    }

    #[test]
    fn an_import_warns_about_credentials_it_could_not_delete() {
        let imported = serde_json::json!({
            "dry_run": false, "added": [], "updated": [], "removed": ["b"],
            "purge_failures": [{"server_id": "b", "error": "OAuth client not deleted: locked"}]
        });
        assert_eq!(
            purge_failure_lines(&imported),
            [
                "warning: credentials of removed server b were not all deleted: \
              OAuth client not deleted: locked"
            ]
        );
        // From a daemon that doesn't report them
        assert!(purge_failure_lines(&serde_json::json!({"removed": ["b"]})).is_empty());
    }

    #[test]
    fn daemon_side_path_resolves_relative_paths_against_the_cli_cwd() {
        let resolved = daemon_side_path(std::path::Path::new("servers.json")).unwrap();
        assert!(resolved.is_absolute());
        assert_eq!(
            resolved,
            std::env::current_dir().unwrap().join("servers.json")
        );

        let absolute = std::env::temp_dir().join("servers.json");
        assert_eq!(daemon_side_path(&absolute).unwrap(), absolute);
    }

    #[test]
    fn oauth_client_cli_rejects_raw_secret_argv_and_parses_safe_flags() {
        use clap::Parser;

        // Raw `--client-secret` argv flag must NOT exist (keeps secrets out of ps/history)
        assert!(Cli::try_parse_from([
            "mcpmux-cli",
            "servers",
            "oauth-client",
            "set",
            "hubspot",
            "--client-id",
            "hs-123",
            "--client-secret",
            "leaked-in-argv",
        ])
        .is_err());

        // Safe flags parse cleanly
        let parsed = Cli::try_parse_from([
            "mcpmux-cli",
            "servers",
            "oauth-client",
            "set",
            "hubspot",
            "--client-id",
            "hs-123",
            "--client-secret-stdin",
            "--auth-method",
            "client_secret_post",
            "--redirect-host",
            "localhost",
            "--scopes",
            "crm.objects.contacts.read oauth",
        ])
        .unwrap();
        match parsed.command {
            Command::Servers {
                command:
                    ServersCommand::OAuthClient {
                        command:
                            OAuthClientCommand::Set {
                                server_id,
                                client_id,
                                client_secret_stdin,
                                auth_method,
                                redirect_host,
                                scopes,
                                ..
                            },
                    },
            } => {
                assert_eq!(scopes.as_deref(), Some("crm.objects.contacts.read oauth"));
                assert_eq!(server_id, "hubspot");
                assert_eq!(client_id, "hs-123");
                assert!(client_secret_stdin);
                assert_eq!(auth_method.as_deref(), Some("client_secret_post"));
                assert_eq!(redirect_host.as_deref(), Some("localhost"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `--client-secret-env` with default variable name
        let parsed_env = Cli::try_parse_from([
            "mcpmux-cli",
            "servers",
            "oauth-client",
            "set",
            "hubspot",
            "--client-id",
            "hs-123",
            "--client-secret-env",
        ])
        .unwrap();
        match parsed_env.command {
            Command::Servers {
                command:
                    ServersCommand::OAuthClient {
                        command:
                            OAuthClientCommand::Set {
                                client_secret_env, ..
                            },
                    },
            } => {
                assert_eq!(
                    client_secret_env.as_deref(),
                    Some("MCPMUX_OAUTH_CLIENT_SECRET")
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // `redirect-url`, `get`, and `clear`
        assert!(
            Cli::try_parse_from(["mcpmux-cli", "servers", "oauth-client", "redirect-url"]).is_ok()
        );
        assert!(
            Cli::try_parse_from(["mcpmux-cli", "servers", "oauth-client", "get", "hubspot"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from(["mcpmux-cli", "servers", "oauth-client", "clear", "hubspot"])
                .is_ok()
        );
    }

    #[test]
    fn invalid_utf8_secret_is_rejected_and_its_bytes_stay_in_the_wiped_buffer() {
        let mut bytes = zeroize::Zeroizing::new(b"secret\xff".to_vec());
        assert!(secret_bytes_to_string(&mut bytes).is_err());
        assert_eq!(&bytes[..], b"secret\xff", "wiped when `bytes` drops");

        let mut bytes = zeroize::Zeroizing::new(b"secret".to_vec());
        assert_eq!(&*secret_bytes_to_string(&mut bytes).unwrap(), "secret");
        assert!(bytes.is_empty());

        let mut invalid = std::io::Cursor::new(b"abc\xfe\n".to_vec());
        assert!(read_secret_from_reader(&mut invalid).is_err());
    }

    #[test]
    fn read_secret_from_reader_trims_only_trailing_newlines() {
        let mut cursor = std::io::Cursor::new(b"my-secret-value\r\n");
        assert_eq!(
            &*read_secret_from_reader(&mut cursor).unwrap(),
            "my-secret-value"
        );

        let mut empty = std::io::Cursor::new(b"   \n");
        assert!(read_secret_from_reader(&mut empty).is_err());
    }

    #[test]
    fn servers_create_parses_stdio_and_http_flags() {
        use clap::Parser;

        let cli = Cli::try_parse_from([
            "mcpmux-cli",
            "servers",
            "create",
            "my-stdio",
            "--command",
            "npx",
            "--arg",
            "-y",
            "--arg",
            "@scope/pkg",
            "--env",
            "API_KEY=secret=val",
            "--input",
            "MODE=fast",
            "--name",
            "My Stdio",
            "--alias",
            "mystdio",
            "--enable",
        ])
        .unwrap();

        let Command::Servers {
            command: ServersCommand::Create(create_args),
        } = &cli.command
        else {
            panic!("expected ServersCommand::Create");
        };

        let params = build_servers_create_params(
            &create_args.server_id,
            create_args.space.as_deref(),
            create_args.file.as_deref(),
            create_args.name.as_deref(),
            create_args.description.as_deref(),
            create_args.alias.as_deref(),
            create_args.icon.as_deref(),
            create_args.command.as_deref(),
            &create_args.args,
            &create_args.env,
            create_args.url.as_deref(),
            &create_args.headers,
            &create_args.inputs,
            create_args.enable,
        )
        .unwrap();

        assert_eq!(params.server_id, "my-stdio");
        assert_eq!(params.command.as_deref(), Some("npx"));
        assert_eq!(params.args, vec!["-y", "@scope/pkg"]);
        assert_eq!(
            params.env.get("API_KEY").map(String::as_str),
            Some("secret=val")
        );
        assert_eq!(params.inputs.get("MODE").map(String::as_str), Some("fast"));
        assert_eq!(params.name.as_deref(), Some("My Stdio"));
        assert_eq!(params.alias.as_deref(), Some("mystdio"));
        assert!(params.enable);
    }

    #[test]
    fn servers_create_reads_file_and_rejects_mcp_servers_wrapper() {
        let dir = std::env::temp_dir().join(format!("mcpmux-cli-create-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let entry_file = dir.join("entry.json");
        std::fs::write(
            &entry_file,
            r#"{
                "name": "Remote Server",
                "url": "https://example.com/mcp",
                "headers": { "Authorization": "Bearer file-tok" },
                "inputs": { "TENANT": "acme" }
            }"#,
        )
        .unwrap();

        let params = build_servers_create_params(
            "remote",
            None,
            Some(&entry_file),
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            &["X-Extra=1".to_string()],
            &[],
            false,
        )
        .unwrap();
        assert_eq!(params.url.as_deref(), Some("https://example.com/mcp"));
        assert_eq!(
            params.headers.get("Authorization").map(String::as_str),
            Some("Bearer file-tok")
        );
        assert_eq!(params.headers.get("X-Extra").map(String::as_str), Some("1"));
        assert_eq!(
            params.inputs.get("TENANT").map(String::as_str),
            Some("acme")
        );

        let wrapper_file = dir.join("wrapper.json");
        std::fs::write(&wrapper_file, r#"{"mcpServers":{"a":{"command":"echo"}}}"#).unwrap();
        let err = build_servers_create_params(
            "a",
            None,
            Some(&wrapper_file),
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
            &[],
            &[],
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("config import"), "{err}");

        let both_err = build_servers_create_params(
            "a",
            None,
            None,
            None,
            None,
            None,
            None,
            Some("echo"),
            &[],
            &[],
            Some("https://example.com/mcp"),
            &[],
            &[],
            false,
        )
        .unwrap_err();
        assert!(both_err.to_string().contains("not both"), "{both_err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_secret_from_reader_trims_newlines_and_enforces_size_cap() {
        let mut ok_input = std::io::Cursor::new(b"my-oauth-secret-value\r\n".to_vec());
        let secret = read_secret_from_reader(&mut ok_input).unwrap();
        assert_eq!(secret.as_str(), "my-oauth-secret-value");

        let mut empty_input = std::io::Cursor::new(b"   \n".to_vec());
        assert!(read_secret_from_reader(&mut empty_input).is_err());

        let oversized = vec![b'x'; MAX_SECRET_INPUT_BYTES + 10];
        let mut oversized_input = std::io::Cursor::new(oversized);
        let err = read_secret_from_reader(&mut oversized_input).unwrap_err();
        assert!(
            err.to_string().contains("exceeds maximum allowed length"),
            "{err}"
        );
    }

    #[test]
    fn resolve_cli_client_secret_reads_and_validates_env_var() {
        let var_name = format!("MCPMUX_TEST_OAUTH_SECRET_{}", std::process::id());
        std::env::set_var(&var_name, "env-secret-123\n");
        let resolved = resolve_cli_client_secret(false, Some(&var_name), false)
            .unwrap()
            .expect("secret from env");
        assert_eq!(resolved.as_str(), "env-secret-123");

        std::env::set_var(&var_name, "   \n");
        assert!(resolve_cli_client_secret(false, Some(&var_name), false).is_err());

        std::env::remove_var(&var_name);
        assert!(resolve_cli_client_secret(false, Some(&var_name), false).is_err());
    }
}
