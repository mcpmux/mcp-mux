#![cfg(windows)]

use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use mcpmux_control::{
    read_frame, write_frame, RequestEnvelope, ResponseEnvelope, PROTOCOL_VERSION,
};
use tokio::io::BufReader;
use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
use tokio::time::{sleep, timeout};

struct DaemonGuard(Child);

impl DaemonGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn open_pipe_with_retry(
    pipe_str: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    for _ in 0..40 {
        match ClientOptions::new().open(pipe_str) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                sleep(Duration::from_millis(25)).await;
            }
            Err(e) => return Err(e),
        }
    }
    ClientOptions::new().open(pipe_str)
}

/// Spawn `mcpmuxd` against a disposable data dir and wait until
/// the control Named Pipe accepts a connection.
async fn spawn_daemon(data_dir: &Path) -> (DaemonGuard, u16) {
    let port = free_port();
    let port_arg = port.to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_mcpmuxd"))
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--key-provider",
            "auto",
            "--port",
            &port_arg,
        ])
        .spawn()
        .unwrap();
    let guard = DaemonGuard(child);

    let pipe_path = mcpmux_runtime::control_socket_path(data_dir);
    let pipe_str = pipe_path.to_str().unwrap();

    let ready = timeout(Duration::from_secs(15), async {
        loop {
            if ClientOptions::new().open(pipe_str).is_ok() {
                return;
            }
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    assert!(
        ready.is_ok(),
        "mcpmuxd control pipe did not become ready at {pipe_str}"
    );

    (guard, port)
}

async fn call(pipe_str: &str, request: &RequestEnvelope) -> ResponseEnvelope {
    let client = open_pipe_with_retry(pipe_str).await.unwrap();
    mcpmux_control::windows_pipe::verify_handle_owner(client.as_raw_handle())
        .expect("daemon pipe must be owned by current user");
    let server_pid =
        mcpmux_control::windows_pipe::get_named_pipe_server_pid(client.as_raw_handle())
            .expect("named pipe must report server pid");
    mcpmux_control::windows_pipe::verify_process_owner(server_pid)
        .expect("daemon process must run as current user");

    let (read_half, mut write_half) = tokio::io::split(client);
    write_frame(&mut write_half, request).await.unwrap();
    let mut reader = BufReader::new(read_half);
    read_frame(&mut reader).await.unwrap()
}

fn request(request_id: &str, method: &str) -> RequestEnvelope {
    RequestEnvelope {
        version: PROTOCOL_VERSION,
        request_id: request_id.to_string(),
        method: method.to_string(),
        params: serde_json::json!({}),
    }
}

#[tokio::test]
async fn daemon_serves_named_pipe_ping_and_status() {
    let data_dir = tempfile::tempdir().unwrap();
    let (guard, port) = spawn_daemon(data_dir.path()).await;
    let pipe_path = mcpmux_runtime::control_socket_path(data_dir.path());
    let pipe_str = pipe_path.to_str().unwrap();

    let pong = call(pipe_str, &request("p1", "ping")).await;
    assert!(pong.ok, "ping failed: {:?}", pong.error);
    assert_eq!(pong.data.unwrap()["pong"], true);

    let status = call(pipe_str, &request("s1", "status")).await;
    assert!(status.ok, "status failed: {:?}", status.error);
    let data = status.data.unwrap();
    assert_eq!(data["port"], port);
    assert_eq!(data["pid"], guard.id());
}

#[tokio::test]
async fn daemon_serves_health_endpoint() {
    let data_dir = tempfile::tempdir().unwrap();
    let (_guard, port) = spawn_daemon(data_dir.path()).await;

    let client = reqwest::Client::new();
    let health_url = format!("http://127.0.0.1:{port}/health");
    let response = client.get(&health_url).send().await.unwrap();
    assert!(response.status().is_success());
}

#[tokio::test]
async fn daemon_refuses_to_start_when_pipe_is_already_bound() {
    // Pre-create the named pipe WITHOUT holding DataDirLock so we actually test
    // ControlServer::spawn's first_pipe_instance rejection rather than DataDirLock.
    let data_dir = tempfile::tempdir().unwrap();
    let pipe_path = mcpmux_runtime::control_socket_path(data_dir.path());
    let pipe_str = pipe_path.to_str().unwrap();
    let mut sa = mcpmux_control::windows_pipe::OwnerOnlySecurityAttributes::new().unwrap();
    let _prebound = unsafe {
        ServerOptions::new()
            .first_pipe_instance(true)
            .create_with_security_attributes_raw(pipe_str, sa.as_raw_mut())
    }
    .expect("pre-binding pipe");

    let port = free_port();
    let port_arg = port.to_string();
    let second = Command::new(env!("CARGO_BIN_EXE_mcpmuxd"))
        .args([
            "--data-dir",
            data_dir.path().to_str().unwrap(),
            "--key-provider",
            "auto",
            "--port",
            &port_arg,
        ])
        .output()
        .unwrap();

    assert!(
        !second.status.success(),
        "daemon must fail when control pipe is already bound"
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("already listening") || stderr.contains("cannot create control pipe"),
        "expected pipe-already-bound error, got stderr: {stderr}"
    );
}

fn request_with(request_id: &str, method: &str, params: serde_json::Value) -> RequestEnvelope {
    RequestEnvelope {
        version: PROTOCOL_VERSION,
        request_id: request_id.to_string(),
        method: method.to_string(),
        params,
    }
}

#[tokio::test]
async fn servers_create_adds_custom_servers_and_keeps_secrets_encrypted() {
    let data_dir = tempfile::tempdir().unwrap();
    let (_guard, _port) = spawn_daemon(data_dir.path()).await;
    let pipe_path = mcpmux_runtime::control_socket_path(data_dir.path());
    let pipe_str = pipe_path.to_str().unwrap();

    // 1. Create a stdio custom server with a literal secret in env.
    let created = call(
        pipe_str,
        &request_with(
            "sc1",
            "servers.create",
            serde_json::json!({
                "server_id": "My Custom",
                "command": "echo",
                "args": ["hello"],
                "env": {"API_KEY": "win_literal_secret"},
            }),
        ),
    )
    .await;
    assert!(created.ok, "servers.create failed: {:?}", created.error);
    let data = created.data.unwrap();
    assert_eq!(data["server_id"], "mycustom");
    assert_eq!(data["enabled"], false);
    let space_id = data["space_id"].as_str().unwrap().to_string();

    // 2. Create an HTTP custom server in the same Space; first server stays intact.
    let created_http = call(
        pipe_str,
        &request_with(
            "sc2",
            "servers.create",
            serde_json::json!({
                "server_id": "remote-api",
                "url": "https://example.com/mcp",
                "headers": {"Authorization": "Bearer win_header_secret"},
            }),
        ),
    )
    .await;
    assert!(
        created_http.ok,
        "http servers.create failed: {:?}",
        created_http.error
    );

    // 3. Duplicate (including normalized collision) and traversal/reserved IDs are rejected.
    let dup = call(
        pipe_str,
        &request_with(
            "sc3",
            "servers.create",
            serde_json::json!({"server_id": "my_custom", "command": "echo"}),
        ),
    )
    .await;
    assert!(!dup.ok, "duplicate normalized id must fail");
    assert_eq!(dup.error.unwrap().code, mcpmux_control::codes::CONFLICT);

    let traversal = call(
        pipe_str,
        &request_with(
            "sc4",
            "servers.create",
            serde_json::json!({"server_id": "..", "command": "echo"}),
        ),
    )
    .await;
    assert!(!traversal.ok, "traversal server_id must fail");
    assert_eq!(
        traversal.error.unwrap().code,
        mcpmux_control::codes::INVALID_PARAMS
    );

    // 4. Space config file holds placeholders, never plaintext secrets, and no leftover backup.
    let space_file = data_dir
        .path()
        .join("spaces")
        .join(format!("{space_id}.json"));
    let space_content = std::fs::read_to_string(&space_file).unwrap();
    assert!(!space_content.contains("win_literal_secret"));
    assert!(!space_content.contains("win_header_secret"));
    assert!(space_content.contains("${input:API_KEY}"));
    assert!(space_content.contains("${input:AUTHORIZATION}"));

    // 5. servers.inspect confirms encrypted inputs are configured.
    let inspect = call(
        pipe_str,
        &request_with(
            "si1",
            "servers.inspect",
            serde_json::json!({"server_id": "mycustom"}),
        ),
    )
    .await;
    assert!(inspect.ok, "servers.inspect failed: {:?}", inspect.error);
    assert_eq!(
        inspect.data.unwrap()[0]["configured_inputs"],
        serde_json::json!(["API_KEY"])
    );

    // 6. Removing one custom server preserves the other in DB and Space file.
    let removed = call(
        pipe_str,
        &request_with(
            "sr1",
            "servers.remove",
            serde_json::json!({"server_id": "mycustom"}),
        ),
    )
    .await;
    assert!(removed.ok, "servers.remove failed: {:?}", removed.error);

    let listed = call(pipe_str, &request("sl1", "servers.list")).await;
    let list = listed.data.unwrap();
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["server_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["remote-api"]);

    let space_after_remove = std::fs::read_to_string(&space_file).unwrap();
    assert!(!space_after_remove.contains("\"mycustom\""));
    assert!(space_after_remove.contains("\"remote-api\""));
}
