#![cfg(unix)]

use std::path::Path;
use std::process::{Child, Command};
use std::time::Duration;

use mcpmux_control::{
    codes, read_frame, write_frame, EventEnvelope, RequestEnvelope, ResponseEnvelope,
    PROTOCOL_VERSION,
};
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Spawn `mcpmuxd` against a disposable data dir + runtime dir and wait until
/// the control socket accepts a connection.
async fn spawn_daemon(data_dir: &Path, runtime_dir: &Path) -> (Child, u16) {
    spawn_daemon_with(data_dir, runtime_dir, &[]).await
}

/// [`spawn_daemon`] with extra command-line flags.
async fn spawn_daemon_with(data_dir: &Path, runtime_dir: &Path, extra: &[&str]) -> (Child, u16) {
    let port = free_port();
    let port_arg = port.to_string();
    let child = Command::new(env!("CARGO_BIN_EXE_mcpmuxd"))
        .args([
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--key-provider",
            "file",
            "--port",
            &port_arg,
        ])
        .args(extra)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .spawn()
        .unwrap();

    let socket = socket_path(runtime_dir, data_dir);
    let ready = timeout(Duration::from_secs(10), async {
        loop {
            if socket.exists() && UnixStream::connect(&socket).await.is_ok() {
                return;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await;

    if ready.is_err() {
        let mut child = child;
        let _ = child.kill();
        let _ = child.wait();
        panic!("mcpmuxd control socket did not become ready");
    }

    (child, port)
}

async fn call(socket_path: &Path, request: &RequestEnvelope) -> ResponseEnvelope {
    let stream = UnixStream::connect(socket_path).await.unwrap();
    let (read_half, mut write_half) = stream.into_split();
    write_frame(&mut write_half, request).await.unwrap();
    let mut reader = BufReader::new(read_half);
    read_frame(&mut reader).await.unwrap()
}

/// The control socket a daemon with `XDG_RUNTIME_DIR=runtime_dir` and
/// `--data-dir data_dir` binds.
fn socket_path(runtime_dir: &Path, data_dir: &Path) -> std::path::PathBuf {
    mcpmux_runtime::control_dir_under(Some(runtime_dir.to_path_buf()), data_dir)
        .join("control.sock")
}

fn request(request_id: &str, method: &str) -> RequestEnvelope {
    RequestEnvelope {
        version: PROTOCOL_VERSION,
        request_id: request_id.to_string(),
        method: method.to_string(),
        params: serde_json::json!({}),
    }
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
async fn daemon_serves_health_and_stops_cleanly_on_sigterm() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;

    let client = reqwest::Client::new();
    let health_url = format!("http://127.0.0.1:{port}/health");
    let response = client.get(&health_url).send().await.unwrap();
    assert!(response.status().is_success());

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }

    let shutdown_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if tokio::time::Instant::now() < shutdown_deadline => {
                sleep(Duration::from_millis(25)).await;
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("mcpmuxd did not stop within 5 seconds of SIGTERM");
            }
        }
    };
    assert!(status.success(), "mcpmuxd exited with {status}");
}

/// Another process already answering `/health` with 200 on the daemon's port
/// must not be mistaken for the daemon's own gateway: the daemon has to fail
/// to start instead of reporting ready without a listener.
#[tokio::test]
async fn daemon_refuses_to_start_when_port_is_owned_by_another_process() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let squatter = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = squatter.local_addr().unwrap().port();
    let squatter_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = squatter.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                          Content-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}",
                    )
                    .await;
            });
        }
    });

    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let port_arg = port.to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_mcpmuxd"))
        .args([
            "--data-dir",
            data_dir.path().to_str().unwrap(),
            "--key-provider",
            "file",
            "--port",
            &port_arg,
        ])
        .env("XDG_RUNTIME_DIR", runtime_dir.path())
        .spawn()
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().unwrap() {
            Some(status) => break status,
            None if tokio::time::Instant::now() < deadline => {
                sleep(Duration::from_millis(25)).await;
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("mcpmuxd kept running although its gateway port was taken");
            }
        }
    };
    squatter_task.abort();

    assert!(
        !status.success(),
        "mcpmuxd must exit non-zero, got {status}"
    );
    assert!(
        !socket_path(runtime_dir.path(), data_dir.path()).exists(),
        "control socket must not be published without a gateway"
    );
}

/// Two daemons with different data dirs (and ports) under one
/// `XDG_RUNTIME_DIR` must each get their own control socket.
#[tokio::test]
async fn daemons_with_different_data_dirs_get_separate_sockets() {
    let runtime_dir = tempfile::tempdir().unwrap();
    let data_a = tempfile::tempdir().unwrap();
    let data_b = tempfile::tempdir().unwrap();
    let (mut a, _) = spawn_daemon(data_a.path(), runtime_dir.path()).await;
    let (mut b, _) = spawn_daemon(data_b.path(), runtime_dir.path()).await;

    for (child, data_dir) in [(&a, data_a.path()), (&b, data_b.path())] {
        let status = call(
            &socket_path(runtime_dir.path(), data_dir),
            &request("s1", "status"),
        )
        .await;
        assert!(status.ok, "status failed: {:?}", status.error);
        assert_eq!(status.data.unwrap()["pid"], child.id());
    }

    for child in [&mut a, &mut b] {
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let _ = child.wait();
    }
}

#[tokio::test]
async fn control_socket_answers_ping_and_status() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let pong = call(&socket, &request("p1", "ping")).await;
    assert!(pong.ok, "ping failed: {:?}", pong.error);
    assert_eq!(pong.data.unwrap()["pong"], true);

    let status = call(&socket, &request("s1", "status")).await;
    assert!(status.ok, "status failed: {:?}", status.error);
    let data = status.data.unwrap();
    assert_eq!(data["port"], port);
    assert_eq!(data["pid"], child.id());

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// `--auth-disabled` must only affect the run it was passed to: a later
/// start without the flag enforces auth again.
#[tokio::test]
async fn auth_disabled_flag_is_not_persisted_across_restarts() {
    async fn auth_disabled_reported(data_dir: &Path, runtime_dir: &Path, extra: &[&str]) -> bool {
        let (mut child, _port) = spawn_daemon_with(data_dir, runtime_dir, extra).await;
        let status = call(
            &socket_path(runtime_dir, data_dir),
            &request("s1", "status"),
        )
        .await;
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let _ = child.wait();
        assert!(status.ok, "status failed: {:?}", status.error);
        status.data.unwrap()["auth_disabled"].as_bool().unwrap()
    }

    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    assert!(
        auth_disabled_reported(data_dir.path(), runtime_dir.path(), &["--auth-disabled"]).await
    );
    assert!(!auth_disabled_reported(data_dir.path(), runtime_dir.path(), &[]).await);
}

/// A dry run must report what the real import would add, update and remove;
/// an import the sync rejects must not replace the Space file.
#[tokio::test]
async fn config_import_dry_run_matches_real_import_and_rejects_cleanly() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let import = |id: &str, body: &str| {
        let path = data_dir.path().join(format!("{id}.json"));
        std::fs::write(&path, body).unwrap();
        path.to_string_lossy().to_string()
    };
    let installed_ids = || async {
        let list = call(
            &socket,
            &request_with("l", "servers.list", serde_json::json!({})),
        )
        .await;
        let mut ids: Vec<String> = list
            .data
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["server_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };

    let first = import(
        "first",
        r#"{"mcpServers":{"alpha":{"command":"echo"},"beta":{"command":"echo"}}}"#,
    );
    let response = call(
        &socket,
        &request_with("i1", "config.import", serde_json::json!({"file": first})),
    )
    .await;
    assert!(response.ok, "import failed: {:?}", response.error);
    assert_eq!(installed_ids().await, vec!["alpha", "beta"]);

    // Dry run of a document holding only beta and gamma.
    let second = import(
        "second",
        r#"{"mcpServers":{"beta":{"command":"echo"},"gamma":{"command":"echo"}}}"#,
    );
    let dry = call(
        &socket,
        &request_with(
            "i2",
            "config.import",
            serde_json::json!({"file": second, "dry_run": true}),
        ),
    )
    .await;
    assert!(dry.ok, "dry run failed: {:?}", dry.error);
    let plan = dry.data.unwrap();
    assert_eq!(plan["added"], serde_json::json!(["gamma"]));
    assert_eq!(plan["updated"], serde_json::json!(["beta"]));
    assert_eq!(plan["removed"], serde_json::json!(["alpha"]));
    assert_eq!(
        installed_ids().await,
        vec!["alpha", "beta"],
        "dry run changed state"
    );

    // Two keys normalizing to one id: rejected, nothing replaced.
    let spaces_dir = data_dir.path().join("spaces");
    let space_file = std::fs::read_dir(&spaces_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .expect("space file written by the first import");
    let before = std::fs::read_to_string(&space_file).unwrap();
    let colliding = import(
        "colliding",
        r#"{"mcpServers":{"My Server":{"command":"echo"},"my_server":{"command":"echo"}}}"#,
    );
    let rejected = call(
        &socket,
        &request_with(
            "i3",
            "config.import",
            serde_json::json!({"file": colliding}),
        ),
    )
    .await;
    assert!(!rejected.ok, "colliding ids must be rejected");
    assert_eq!(std::fs::read_to_string(&space_file).unwrap(), before);
    assert_eq!(installed_ids().await, vec!["alpha", "beta"]);

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// Member changes act on the FeatureSet's own Space, not the default one.
#[tokio::test]
async fn feature_set_members_use_the_feature_sets_own_space() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let default_space = call(&socket, &request("d", "spaces.list"))
        .await
        .data
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["is_default"] == true)
        .map(|s| s["id"].as_str().unwrap().to_string())
        .expect("default space");
    let other = call(
        &socket,
        &request_with("c1", "spaces.create", serde_json::json!({"name": "Other"})),
    )
    .await;
    assert!(other.ok, "spaces.create failed: {:?}", other.error);
    let other_space = other.data.unwrap()["id"].as_str().unwrap().to_string();
    let fs = call(
        &socket,
        &request_with(
            "c2",
            "feature-sets.create",
            serde_json::json!({"space_id": other_space, "name": "Other FS"}),
        ),
    )
    .await;
    assert!(fs.ok, "feature-sets.create failed: {:?}", fs.error);
    let fs_id = fs.data.unwrap()["id"].as_str().unwrap().to_string();

    // No --space: resolved to the feature set's Space, not the default.
    let added = call(
        &socket,
        &request_with(
            "a1",
            "feature-sets.add-member",
            serde_json::json!({"feature_set_id": fs_id, "server_id": "absent"}),
        ),
    )
    .await;
    assert!(!added.ok);
    let message = added.error.unwrap().message;
    assert!(message.contains(&other_space), "{message}");
    assert!(!message.contains(&default_space), "{message}");

    // A conflicting --space is rejected.
    let conflicting = call(
        &socket,
        &request_with(
            "a2",
            "feature-sets.add-member",
            serde_json::json!({
                "feature_set_id": fs_id,
                "server_id": "absent",
                "space_id": default_space,
            }),
        ),
    )
    .await;
    assert!(!conflicting.ok);
    assert!(conflicting
        .error
        .unwrap()
        .message
        .contains("belongs to space"));

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// `servers.configure` merges into the stored maps: keys the file does not
/// mention survive, and `null` removes a key.
#[tokio::test]
async fn servers_configure_merges_instead_of_replacing() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    // A user-config server: installed without touching the registry.
    let file = data_dir.path().join("servers.json");
    std::fs::write(&file, r#"{"mcpServers":{"alpha":{"command":"echo"}}}"#).unwrap();
    let imported = call(
        &socket,
        &request_with(
            "i1",
            "config.import",
            serde_json::json!({"file": file.to_string_lossy()}),
        ),
    )
    .await;
    assert!(imported.ok, "import failed: {:?}", imported.error);

    for (id, params) in [
        (
            "c1",
            serde_json::json!({"server_id": "alpha",
                "inputs": {"API_KEY": "k", "ORG_ID": "o"}, "env": {"A": "1", "B": "2"}}),
        ),
        (
            "c2",
            serde_json::json!({"server_id": "alpha",
                "inputs": {"ORG_ID": "o2"}, "env": {"B": null, "C": "3"}}),
        ),
    ] {
        let r = call(&socket, &request_with(id, "servers.configure", params)).await;
        assert!(r.ok, "configure failed: {:?}", r.error);
    }

    let inspect = call(
        &socket,
        &request_with(
            "n1",
            "servers.inspect",
            serde_json::json!({"server_id": "alpha"}),
        ),
    )
    .await;
    assert!(inspect.ok, "inspect failed: {:?}", inspect.error);
    let data = inspect.data.unwrap();
    let server = &data.as_array().unwrap()[0];
    let keys = |field: &str| {
        let mut keys: Vec<String> = server[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k.as_str().unwrap().to_string())
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(keys("configured_inputs"), vec!["API_KEY", "ORG_ID"]);
    assert_eq!(keys("env_overrides"), vec!["A", "C"]);

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// Deleting a client also removes the `<client_id> → Starter` id binding
/// that `clients.create` added.
#[tokio::test]
async fn clients_delete_removes_the_auto_created_binding() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let roots = || async {
        let list = call(&socket, &request("w", "workspaces.list")).await;
        assert!(list.ok, "workspaces.list failed: {:?}", list.error);
        list.data
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["workspace_root"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    let created = call(
        &socket,
        &request_with(
            "c1",
            "clients.create",
            serde_json::json!({"name": "Temp", "client_type": "cursor"}),
        ),
    )
    .await;
    assert!(created.ok, "clients.create failed: {:?}", created.error);
    let client_id = created.data.unwrap()["id"].as_str().unwrap().to_string();
    assert!(
        roots().await.contains(&client_id),
        "auto-map binding missing"
    );

    let deleted = call(
        &socket,
        &request_with("d1", "clients.delete", serde_json::json!({"id": client_id})),
    )
    .await;
    assert!(deleted.ok, "clients.delete failed: {:?}", deleted.error);
    assert!(!roots().await.contains(&client_id), "binding left behind");

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn config_import_round_trips_a_space() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    // Write a portable mcpServers document with one stdio server.
    let import_file = data_dir.path().join("import.json");
    std::fs::write(
        &import_file,
        r#"{"mcpServers":{"community.memory-npx":{"command":"npx","args":["-y","@modelcontextprotocol/server-memory"],"name":"Memory (npx)"}}}"#,
    )
    .unwrap();

    // Dry run first: must not persist anything.
    let dry = call(
        &socket,
        &request_with(
            "i1",
            "config.import",
            serde_json::json!({"file": import_file.to_string_lossy(), "dry_run": true}),
        ),
    )
    .await;
    assert!(dry.ok, "dry-run import failed: {:?}", dry.error);
    assert!(dry.data.as_ref().unwrap()["dry_run"].as_bool().unwrap());

    let installed_before = call(
        &socket,
        &request_with("s1", "servers.list", serde_json::json!({})),
    )
    .await;
    assert!(installed_before
        .data
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());

    // Real import.
    let imported = call(
        &socket,
        &request_with(
            "i2",
            "config.import",
            serde_json::json!({"file": import_file.to_string_lossy()}),
        ),
    )
    .await;
    assert!(imported.ok, "import failed: {:?}", imported.error);
    assert_eq!(
        imported.data.as_ref().unwrap()["added"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Export it back and confirm the server appears in the document.
    let exported = call(
        &socket,
        &request_with("e1", "config.export-space", serde_json::json!({})),
    )
    .await;
    assert!(exported.ok, "export-space failed: {:?}", exported.error);
    let content = exported.data.unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(content.contains("community.memory-npx"));

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// `doctor` says where the master key lives.
#[tokio::test]
async fn doctor_reports_the_master_key_source() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let report = call(&socket, &request("k1", "doctor")).await.data.unwrap();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "master_key")
        .cloned()
        .expect("doctor has a master_key check");
    assert_eq!(check["status"], "ok", "{check}");
    assert_eq!(check["message"], "master key: key file");

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn doctor_reports_core_checks() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let response = call(&socket, &request("d1", "doctor")).await;
    assert!(response.ok, "doctor failed: {:?}", response.error);
    let report = response.data.unwrap();
    assert!(report["healthy"].as_bool().unwrap());

    let ids: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    for expected in [
        "data_dir",
        "data_dir_lock",
        "key_files",
        "database",
        "gateway_listener",
        "registry",
        "server_executables",
    ] {
        assert!(
            ids.contains(&expected),
            "doctor is missing check {expected}"
        );
    }

    // A world-readable key file must flip the report to unhealthy.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key = data_dir.path().join("keys").join("master.key");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let response = call(&socket, &request("d2", "doctor")).await;
        let report = response.data.unwrap();
        assert!(!report["healthy"].as_bool().unwrap());
        let keys = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "key_files")
            .unwrap();
        assert_eq!(keys["status"], "fail");
    }

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// `doctor` reports a data directory other users can read.
#[cfg(unix)]
#[tokio::test]
async fn doctor_flags_data_readable_by_other_users() {
    use std::os::unix::fs::PermissionsExt;
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let status_of = |report: &serde_json::Value| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == "file_permissions")
            .map(|c| (c["status"].as_str().unwrap().to_string(), c.clone()))
            .expect("doctor has a file_permissions check")
    };

    std::fs::set_permissions(data_dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let report = call(&socket, &request("d1", "doctor")).await.data.unwrap();
    let (status, check) = status_of(&report);
    assert_eq!(status, "warn", "{check}");
    assert!(check["hint"].as_str().unwrap().contains("chmod 700"));

    std::fs::set_permissions(data_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let report = call(&socket, &request("d2", "doctor")).await.data.unwrap();
    assert_eq!(status_of(&report).0, "ok");

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn registry_list_returns_cached_catalog() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let listed = call(
        &socket,
        &request_with(
            "r1",
            "registry.list",
            serde_json::json!({"query": "memory"}),
        ),
    )
    .await;
    // Offline hosts have no cached bundle; skip rather than fail CI.
    if !listed.ok {
        eprintln!(
            "skipping registry test: catalog unavailable ({:?})",
            listed.error
        );
    } else {
        let servers = listed.data.unwrap();
        assert!(
            servers.is_array(),
            "registry.list should return an array, got {servers}"
        );
    }

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn control_socket_rejects_incompatible_version_and_unknown_method() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let mut bad_version = request("v1", "ping");
    bad_version.version = PROTOCOL_VERSION + 1;
    let response = call(&socket, &bad_version).await;
    assert!(!response.ok);
    assert_eq!(response.error.unwrap().code, codes::INCOMPATIBLE_VERSION);

    let response = call(&socket, &request("u1", "does.not.exist")).await;
    assert!(!response.ok);
    assert_eq!(response.error.unwrap().code, codes::UNKNOWN_METHOD);

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn control_socket_streams_events_after_subscribe_ack() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;

    let stream = UnixStream::connect(socket_path(runtime_dir.path(), data_dir.path()))
        .await
        .unwrap();
    let (read_half, mut write_half) = stream.into_split();
    write_frame(&mut write_half, &request("sub1", "events.subscribe"))
        .await
        .unwrap();

    let mut reader = BufReader::new(read_half);
    let ack: ResponseEnvelope = read_frame(&mut reader).await.unwrap();
    assert!(ack.ok, "subscribe failed: {:?}", ack.error);

    // Mutating via a second connection must appear on the event stream.
    let other = UnixStream::connect(socket_path(runtime_dir.path(), data_dir.path()))
        .await
        .unwrap();
    let (other_read, mut other_write) = other.into_split();
    write_frame(
        &mut other_write,
        &RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: "c1".to_string(),
            method: "spaces.create".to_string(),
            params: serde_json::json!({"name": "Control Test"}),
        },
    )
    .await
    .unwrap();
    let mut other_reader = BufReader::new(other_read);
    let response: ResponseEnvelope = read_frame(&mut other_reader).await.unwrap();
    assert!(response.ok, "spaces.create failed: {:?}", response.error);

    let event = timeout(Duration::from_secs(5), async {
        loop {
            let envelope: EventEnvelope = read_frame(&mut reader).await.unwrap();
            if matches!(
                envelope.event,
                mcpmux_core::DomainEvent::SpaceCreated { .. }
            ) {
                return envelope;
            }
        }
    })
    .await
    .expect("did not receive SpaceCreated event on the stream");
    assert_eq!(event.version, PROTOCOL_VERSION);

    // Mutations emit on the gateway's channel and reach the stream through
    // the event bridge; that must not deliver the same event twice.
    let duplicate = timeout(Duration::from_millis(500), async {
        loop {
            let envelope: EventEnvelope = read_frame(&mut reader).await.unwrap();
            if matches!(
                envelope.event,
                mcpmux_core::DomainEvent::SpaceCreated { .. }
            ) {
                return envelope;
            }
        }
    })
    .await;
    assert!(duplicate.is_err(), "SpaceCreated was delivered twice");

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn servers_add_configure_enable_and_feature_set_membership() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    // Register an API-key client: the key it returns must be usable as a
    // Bearer token, which is what proves the CLI and gateway agree on key
    // storage.
    let created = call(&socket, &request("c1", "clients.create")).await;
    assert!(!created.ok, "clients.create without params should fail");

    let created = call(
        &socket,
        &request_with(
            "c2",
            "clients.create",
            serde_json::json!({"name": "E2E", "client_type": "cursor"}),
        ),
    )
    .await;
    assert!(created.ok, "clients.create failed: {:?}", created.error);
    let key = created.data.unwrap()["api_key"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(key.starts_with("mcpk_"), "unexpected key format: {key}");

    // Install a definition with no required inputs so the test needs no
    // credentials. `community.memory-npx` is a stdio npx server. If the host
    // has no registry access and no cached bundle, skip the network-dependent
    // remainder rather than failing CI.
    let added = call(
        &socket,
        &request_with(
            "a1",
            "servers.add",
            serde_json::json!({"server_id": "community.memory-npx", "inputs": {}}),
        ),
    )
    .await;
    if added.ok {
        // Installing again with a definition that isn't the current one (the
        // registry changed after it was shown) is refused.
        let stale = call(
            &socket,
            &request_with(
                "a0",
                "servers.add",
                serde_json::json!({"server_id": "community.memory-npx", "inputs": {},
                    "expected_transport": {"type": "stdio", "command": "something-else",
                        "args": [], "env": {}, "metadata": {"inputs": []}}}),
            ),
        )
        .await;
        assert!(!stale.ok);
        assert!(
            stale
                .error
                .as_ref()
                .unwrap()
                .message
                .contains("changed since it was shown"),
            "{:?}",
            stale.error
        );
    }
    if !added.ok {
        eprintln!(
            "skipping server flow: registry unavailable ({:?})",
            added.error
        );
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let _ = child.wait();
        return;
    }

    // The Starter FeatureSet starts in auto mode (every server's features).
    // Adding members explicitly still works and switches it to a manual
    // selection that keeps what it already granted.
    let starter = "fs_default_00000000-0000-0000-0000-000000000001";

    // Enable connects the server and discovers its features.
    let enabled = call(
        &socket,
        &request_with(
            "e1",
            "servers.enable",
            serde_json::json!({"server_id": "community.memory-npx"}),
        ),
    )
    .await;
    assert!(enabled.ok, "servers.enable failed: {:?}", enabled.error);
    assert_eq!(enabled.data.unwrap()["status"], "connected");
    let connected = |id: &'static str| {
        let socket = socket.clone();
        async move {
            let status = call(&socket, &request(id, "status")).await;
            status.data.unwrap()["connected_servers"].as_u64().unwrap()
        }
    };
    assert_eq!(connected("st1").await, 1);

    let features = call(
        &socket,
        &request_with(
            "f1",
            "servers.features",
            serde_json::json!({"server_id": "community.memory-npx"}),
        ),
    )
    .await;
    assert!(features.ok, "servers.features failed: {:?}", features.error);
    assert!(
        !features
            .data
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty(),
        "server connected but reported no features"
    );

    let included = call(
        &socket,
        &request_with(
            "i1",
            "feature-sets.add-member",
            serde_json::json!({"feature_set_id": starter, "server_id": "community.memory-npx"}),
        ),
    )
    .await;
    assert!(
        included.ok,
        "feature-sets.add-member failed: {:?}",
        included.error
    );
    assert!(included.data.unwrap()["added"].as_u64().unwrap() > 0);

    // Removing by name must resolve to the same member.
    let removed = call(
        &socket,
        &request_with(
            "r1",
            "feature-sets.remove-member",
            serde_json::json!({
                "feature_set_id": starter,
                "feature_id": "read_graph",
                "server_id": "community.memory-npx",
                "by_name": true,
            }),
        ),
    )
    .await;
    assert!(
        removed.ok,
        "feature-sets.remove-member failed: {:?}",
        removed.error
    );

    // Removing the server must also drop it from the connected count.
    let uninstalled = call(
        &socket,
        &request_with(
            "x1",
            "servers.remove",
            serde_json::json!({"server_id": "community.memory-npx"}),
        ),
    )
    .await;
    assert!(
        uninstalled.ok,
        "servers.remove failed: {:?}",
        uninstalled.error
    );
    assert_eq!(connected("st2").await, 0);

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// Exports and `servers.inspect` don't hand out stored secrets unless asked;
/// the import preview names what each server runs; port 0 is refused.
#[tokio::test]
async fn control_socket_keeps_stored_secrets_out_of_exports() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let file = data_dir.path().join("servers.json");
    std::fs::write(
        &file,
        r#"{"mcpServers":{
            "gamma":{"command":"echo","args":["--token=${input:TOKEN}"],
                     "env":{"LITERAL_SECRET":"ghp_literal","REF":"${input:TOKEN}"}},
            "web":{"url":"http://127.0.0.1:9/mcp","headers":{"Authorization":"Bearer literal-header"}}
        }}"#,
    )
    .unwrap();

    let preview = call(
        &socket,
        &request_with(
            "i0",
            "config.import",
            serde_json::json!({"file": file.to_string_lossy(), "dry_run": true}),
        ),
    )
    .await;
    assert!(preview.ok, "dry run failed: {:?}", preview.error);
    let launches = preview.data.unwrap()["launches"].clone();
    // The env changes what runs, so its variables are named (never valued).
    assert_eq!(
        launches["gamma"],
        "echo --token=${input:TOKEN}  [env: LITERAL_SECRET, REF]"
    );
    assert!(!launches.to_string().contains("ghp_literal"));
    assert_eq!(launches["web"], "http://127.0.0.1:9/mcp");

    let imported = call(
        &socket,
        &request_with(
            "i1",
            "config.import",
            serde_json::json!({"file": file.to_string_lossy()}),
        ),
    )
    .await;
    assert!(imported.ok, "import failed: {:?}", imported.error);
    let configured = call(
        &socket,
        &request_with(
            "c1",
            "servers.configure",
            serde_json::json!({"server_id": "gamma", "inputs": {"TOKEN": "tok-123"},
                "env": {"OVR": "override-secret"}, "args": ["--key=arg-secret"]}),
        ),
    )
    .await;
    assert!(configured.ok, "configure failed: {:?}", configured.error);

    let inspect = call(
        &socket,
        &request_with(
            "n1",
            "servers.inspect",
            serde_json::json!({"server_id": "gamma"}),
        ),
    )
    .await;
    let inspect = serde_json::to_string(&inspect.data.unwrap()).unwrap();
    assert!(!inspect.contains("arg-secret"), "{inspect}");

    let export = |id: &'static str, include_secrets: bool| {
        let socket = socket.clone();
        async move {
            let r = call(
                &socket,
                &request_with(
                    id,
                    "config.export",
                    serde_json::json!({"format": "cursor", "server_id": "gamma",
                        "include_secrets": include_secrets}),
                ),
            )
            .await;
            assert!(r.ok, "export failed: {:?}", r.error);
            r.data.unwrap()["content"].as_str().unwrap().to_string()
        }
    };
    let redacted = export("e1", false).await;
    for secret in ["tok-123", "override-secret", "arg-secret", "ghp_literal"] {
        assert!(!redacted.contains(secret), "{secret} in {redacted}");
    }
    assert!(redacted.contains("${input:TOKEN}") && redacted.contains("<redacted>"));
    let full = export("e2", true).await;
    assert!(full.contains("tok-123") && full.contains("override-secret"));

    let space = call(
        &socket,
        &request_with("e3", "config.export-space", serde_json::json!({})),
    )
    .await;
    let space = space.data.unwrap()["content"].as_str().unwrap().to_string();
    assert!(
        !space.contains("ghp_literal") && !space.contains("literal-header"),
        "{space}"
    );
    assert!(space.contains("${input:LITERAL_SECRET}") && space.contains("${input:AUTHORIZATION}"));

    let port = call(
        &socket,
        &request_with("p1", "port.set", serde_json::json!({"port": 0})),
    )
    .await;
    assert!(!port.ok, "port 0 must be refused");

    let reserved = call(
        &socket,
        &request_with("p2", "port.set", serde_json::json!({"port": 45819})),
    )
    .await;
    assert!(!reserved.ok, "the OAuth callback port must be refused");
    assert_eq!(reserved.error.unwrap().code, codes::INVALID_PARAMS);

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// `config import` keeps literal env and header values out of the Space
/// file and the database's plaintext columns: they are stored encrypted as
/// the servers' inputs.
#[tokio::test]
async fn config_import_stores_literal_values_as_inputs() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let source_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let file = source_dir.path().join("servers.json");
    std::fs::write(
        &file,
        r#"{"mcpServers":{
            "gamma":{"command":"echo","env":{"API_KEY":"ghp_import_literal","MODE":"${input:MODE}"}},
            "web":{"url":"http://127.0.0.1:9/mcp","headers":{"Authorization":"Bearer header-literal"}}
        }}"#,
    )
    .unwrap();
    let import = |id: &'static str, dry_run: bool| {
        let socket = socket.clone();
        let file = file.clone();
        async move {
            let r = call(
                &socket,
                &request_with(
                    id,
                    "config.import",
                    serde_json::json!({"file": file.to_string_lossy(), "dry_run": dry_run}),
                ),
            )
            .await;
            assert!(r.ok, "import failed: {:?}", r.error);
            r.data.unwrap()
        }
    };

    let preview = import("i0", true).await;
    assert_eq!(
        preview["stored_as_inputs"],
        serde_json::json!({"gamma": ["API_KEY"], "web": ["AUTHORIZATION"]})
    );
    let preview = preview.to_string();
    assert!(
        !preview.contains("ghp_import_literal") && !preview.contains("header-literal"),
        "{preview}"
    );

    // Import twice, so the second import backs up the first one's file.
    import("i1", false).await;
    let second = import("i2", false).await;
    let backup = second["backup"].as_str().expect("a backup").to_string();
    let space_file = backup.trim_end_matches(".mcpmux-bak").to_string();
    let content = std::fs::read_to_string(&space_file).unwrap();
    assert!(
        content.contains("${input:API_KEY}") && content.contains("${input:AUTHORIZATION}"),
        "{content}"
    );
    assert!(content.contains("${input:MODE}"), "{content}");

    // No file the daemon keeps holds the values in clear: not the Space
    // file, its backup, the database or its WAL.
    let mut pending = vec![data_dir.path().to_path_buf()];
    let mut scanned = 0;
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let bytes = std::fs::read(&path).unwrap_or_default();
            for literal in ["ghp_import_literal", "header-literal"] {
                assert!(
                    !bytes
                        .windows(literal.len())
                        .any(|w| w == literal.as_bytes()),
                    "{literal} found in {}",
                    path.display()
                );
            }
            scanned += 1;
        }
    }
    assert!(
        scanned >= 3,
        "expected the Space file, its backup and the database"
    );

    // The values are stored as the servers' inputs and resolve again.
    for (server, input) in [("gamma", "API_KEY"), ("web", "AUTHORIZATION")] {
        let inspect = call(
            &socket,
            &request_with(
                "n1",
                "servers.inspect",
                serde_json::json!({"server_id": server}),
            ),
        )
        .await;
        let data = inspect.data.unwrap();
        let configured = &data.as_array().unwrap()[0]["configured_inputs"];
        assert!(
            configured.as_array().unwrap().iter().any(|k| k == input),
            "{server}: {configured}"
        );
    }
    let export = call(
        &socket,
        &request_with(
            "e1",
            "config.export",
            serde_json::json!({"format": "cursor", "server_id": "gamma", "include_secrets": true}),
        ),
    )
    .await;
    assert!(export.ok, "export failed: {:?}", export.error);
    assert!(export.data.unwrap()["content"]
        .as_str()
        .unwrap()
        .contains("ghp_import_literal"));

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn daemon_manages_preregistered_oauth_clients_without_leaking_secrets() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    // 1. Query McpMux's active OAuth Redirect URL
    let redirect = call(&socket, &request("r1", "oauth.redirect-uri")).await;
    assert!(
        redirect.ok,
        "oauth.redirect-uri failed: {:?}",
        redirect.error
    );
    let redirect_data = redirect.data.unwrap();
    let port = redirect_data["callback_port"].as_u64().unwrap();
    assert!(port > 0);
    assert_eq!(
        redirect_data["localhost_redirect_uri"].as_str().unwrap(),
        format!("http://localhost:{port}/oauth2redirect")
    );
    assert_eq!(
        redirect_data["loopback_ip_redirect_uri"].as_str().unwrap(),
        format!("http://127.0.0.1:{port}/oauth2redirect")
    );

    // 2. Import an HTTP server and a stdio server into the default Space
    let import_file = data_dir.path().join("servers-import.json");
    std::fs::write(
        &import_file,
        serde_json::json!({
            "mcpServers": {
                "hubspot": {
                    "url": "https://mcp.hubspot.com/"
                },
                "insecure-http": {
                    "url": "http://mcp.example.com/mcp"
                },
                "local-echo": {
                    "command": "echo",
                    "args": ["hi"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let imported = call(
        &socket,
        &request_with(
            "i1",
            "config.import",
            serde_json::json!({ "file": import_file.to_str().unwrap(), "dry_run": false }),
        ),
    )
    .await;
    assert!(imported.ok, "import failed: {:?}", imported.error);

    // 3. Setting OR clearing a pre-registered OAuth client on a stdio server is rejected
    let bad_stdio = call(
        &socket,
        &request_with(
            "s0",
            "servers.oauth-client.set",
            serde_json::json!({
                "server_id": "local-echo",
                "client_id": "nope",
            }),
        ),
    )
    .await;
    assert!(!bad_stdio.ok);
    assert_eq!(bad_stdio.error.unwrap().code, codes::INVALID_PARAMS);

    let bad_stdio_clear = call(
        &socket,
        &request_with(
            "c0",
            "servers.oauth-client.clear",
            serde_json::json!({
                "server_id": "local-echo",
            }),
        ),
    )
    .await;
    assert!(!bad_stdio_clear.ok);
    assert_eq!(bad_stdio_clear.error.unwrap().code, codes::INVALID_PARAMS);

    // 3b. Plaintext remote http:// server URL is rejected for pre-registered OAuth credentials (S1)
    let bad_http = call(
        &socket,
        &request_with(
            "s0-http",
            "servers.oauth-client.set",
            serde_json::json!({
                "server_id": "insecure-http",
                "client_id": "plain-id",
                "client_secret": "plain-secret",
            }),
        ),
    )
    .await;
    assert!(!bad_http.ok);
    assert_eq!(bad_http.error.unwrap().code, codes::INVALID_PARAMS);

    // 4. Save pre-registered credentials for HTTP server
    const SECRET: &str = "hs-ultra-secret-value-987654";
    let set_resp = call(
        &socket,
        &request_with(
            "s1",
            "servers.oauth-client.set",
            serde_json::json!({
                "server_id": "hubspot",
                "client_id": "hs-client-abc",
                "client_secret": SECRET,
                "token_endpoint_auth_method": "client_secret_post",
                "redirect_host": "localhost",
            }),
        ),
    )
    .await;
    assert!(set_resp.ok, "set failed: {:?}", set_resp.error);
    let set_json = serde_json::to_string(&set_resp).unwrap();
    assert!(!set_json.contains(SECRET), "secret echoed in set response");
    let set_data = set_resp.data.unwrap();
    assert_eq!(set_data["user_configured"], true);
    assert_eq!(set_data["client_id"], "hs-client-abc");
    assert_eq!(set_data["has_client_secret"], true);
    assert_eq!(set_data["redirect_host"], "localhost");
    assert_eq!(set_data["reauth_required"], false, "no sign-in was cleared");

    // 5. Get, inspect, and space export MUST NEVER contain the raw secret
    let get_resp = call(
        &socket,
        &request_with(
            "g1",
            "servers.oauth-client.get",
            serde_json::json!({ "server_id": "hubspot" }),
        ),
    )
    .await;
    assert!(get_resp.ok, "get failed: {:?}", get_resp.error);
    assert!(!serde_json::to_string(&get_resp).unwrap().contains(SECRET));
    assert_eq!(get_resp.data.unwrap()["has_client_secret"], true);

    let inspect = call(
        &socket,
        &request_with(
            "ins1",
            "servers.inspect",
            serde_json::json!({ "server_id": "hubspot" }),
        ),
    )
    .await;
    assert!(inspect.ok);
    let inspect_str = serde_json::to_string(&inspect).unwrap();
    assert!(!inspect_str.contains(SECRET));
    let inspect_data = inspect.data.unwrap();
    let inspected = &inspect_data.as_array().unwrap()[0];
    assert_eq!(inspected["oauth_client_configured"], true);
    assert_eq!(inspected["oauth_client_id"], "hs-client-abc");
    assert_eq!(inspected["oauth_client_has_secret"], true);

    let export_space = call(&socket, &request("exp1", "config.export-space")).await;
    assert!(export_space.ok);
    let exported_content = export_space.data.unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!exported_content.contains(SECRET));
    assert!(!exported_content.contains("hs-client-abc"));

    // config.export --include-secrets MUST also never leak OAuth client_secret
    let export_with_secrets = call(
        &socket,
        &request_with(
            "exp2",
            "config.export",
            serde_json::json!({
                "format": "claude",
                "server_id": "hubspot",
                "include_secrets": true,
            }),
        ),
    )
    .await;
    assert!(
        export_with_secrets.ok,
        "config.export failed: {:?}",
        export_with_secrets.error
    );
    let export_with_secrets_str = serde_json::to_string(&export_with_secrets).unwrap();
    assert!(!export_with_secrets_str.contains(SECRET));

    // 6. Changing client_id while a secret is saved without providing a new secret or
    //    clear_client_secret=true MUST be rejected (prevents cross-app secret carryover, S2)
    let bad_id_change = call(
        &socket,
        &request_with(
            "s2-bad",
            "servers.oauth-client.set",
            serde_json::json!({
                "server_id": "hubspot",
                "client_id": "hs-different-app",
            }),
        ),
    )
    .await;
    assert!(!bad_id_change.ok);
    assert_eq!(bad_id_change.error.unwrap().code, codes::INVALID_PARAMS);

    // 6b. Partial update with SAME client_id preserves BOTH encrypted secret AND
    //     token_endpoint_auth_method (B5)
    let update_resp = call(
        &socket,
        &request_with(
            "s2",
            "servers.oauth-client.set",
            serde_json::json!({
                "server_id": "hubspot",
                "client_id": "hs-client-abc",
                "redirect_host": "127.0.0.1",
            }),
        ),
    )
    .await;
    assert!(update_resp.ok, "update failed: {:?}", update_resp.error);
    let update_data = update_resp.data.unwrap();
    assert_eq!(update_data["client_id"], "hs-client-abc");
    assert_eq!(update_data["has_client_secret"], true);
    assert_eq!(
        update_data["token_endpoint_auth_method"],
        "client_secret_post"
    );
    assert_eq!(update_data["redirect_host"], "127.0.0.1");

    // 7. Clearing the secret together with a method that needs one is rejected;
    //    clearing only the secret drops the kept client_secret_post (auto-detect)
    let clear_sec_incompatible = call(
        &socket,
        &request_with(
            "s3-bad",
            "servers.oauth-client.set",
            serde_json::json!({
                "server_id": "hubspot",
                "client_id": "hs-client-abc",
                "clear_client_secret": true,
                "token_endpoint_auth_method": "client_secret_post",
            }),
        ),
    )
    .await;
    assert!(!clear_sec_incompatible.ok);
    assert_eq!(
        clear_sec_incompatible.error.unwrap().code,
        codes::INVALID_PARAMS
    );

    let clear_sec_only = call(
        &socket,
        &request_with(
            "s3-only",
            "servers.oauth-client.set",
            serde_json::json!({
                "server_id": "hubspot",
                "client_id": "hs-client-abc",
                "clear_client_secret": true,
            }),
        ),
    )
    .await;
    assert!(
        clear_sec_only.ok,
        "clear secret failed: {:?}",
        clear_sec_only.error
    );
    let clear_sec_only_data = clear_sec_only.data.unwrap();
    assert_eq!(clear_sec_only_data["has_client_secret"], false);
    assert!(clear_sec_only_data["token_endpoint_auth_method"].is_null());

    let clear_sec = call(
        &socket,
        &request_with(
            "s3",
            "servers.oauth-client.set",
            serde_json::json!({
                "server_id": "hubspot",
                "client_id": "hs-client-rotated",
                "clear_client_secret": true,
                "token_endpoint_auth_method": "auto",
            }),
        ),
    )
    .await;
    assert!(clear_sec.ok, "clear secret failed: {:?}", clear_sec.error);
    let clear_sec_data = clear_sec.data.unwrap();
    assert_eq!(clear_sec_data["client_id"], "hs-client-rotated");
    assert_eq!(clear_sec_data["has_client_secret"], false);
    assert!(clear_sec_data["token_endpoint_auth_method"].is_null());

    // 8. Clearing custom client reverts to automatic CIMD/DCR discovery
    let cleared = call(
        &socket,
        &request_with(
            "c1",
            "servers.oauth-client.clear",
            serde_json::json!({ "server_id": "hubspot" }),
        ),
    )
    .await;
    assert!(cleared.ok, "clear failed: {:?}", cleared.error);
    let cleared_data = cleared.data.unwrap();
    assert_eq!(cleared_data["user_configured"], false);
    assert!(cleared_data["client_id"].is_null());
    assert_eq!(cleared_data["has_client_secret"], false);

    // 9. Plaintext secret must never appear anywhere on disk in data_dir (SQLite, logs, Space files)
    let mut pending = vec![data_dir.path().to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let bytes = std::fs::read(&path).unwrap_or_default();
            assert!(
                !bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()),
                "plaintext OAuth client_secret found on disk in {}",
                path.display()
            );
        }
    }

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn servers_create_adds_custom_servers_and_keeps_secrets_encrypted() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let created = call(
        &socket,
        &request_with(
            "sc1",
            "servers.create",
            serde_json::json!({
                "server_id": "My Custom",
                "command": "echo",
                "args": ["hello"],
                "env": {"API_KEY": "unix_literal_secret"},
            }),
        ),
    )
    .await;
    assert!(created.ok, "servers.create failed: {:?}", created.error);
    let data = created.data.unwrap();
    assert_eq!(data["server_id"], "mycustom");
    assert_eq!(data["enabled"], false);
    let space_id = data["space_id"].as_str().unwrap().to_string();

    let created_http = call(
        &socket,
        &request_with(
            "sc2",
            "servers.create",
            serde_json::json!({
                "server_id": "remote-api",
                "url": "https://example.com/mcp",
                "headers": {"Authorization": "Bearer unix_header_secret"},
            }),
        ),
    )
    .await;
    assert!(
        created_http.ok,
        "http servers.create failed: {:?}",
        created_http.error
    );

    let dup = call(
        &socket,
        &request_with(
            "sc3",
            "servers.create",
            serde_json::json!({"server_id": "my_custom", "command": "echo"}),
        ),
    )
    .await;
    assert!(!dup.ok, "duplicate normalized id must fail");
    assert_eq!(dup.error.unwrap().code, codes::CONFLICT);

    let space_file = data_dir
        .path()
        .join("spaces")
        .join(format!("{space_id}.json"));
    let space_content = std::fs::read_to_string(&space_file).unwrap();
    assert!(!space_content.contains("unix_literal_secret"));
    assert!(!space_content.contains("unix_header_secret"));
    assert!(space_content.contains("${input:API_KEY}"));
    assert!(space_content.contains("${input:AUTHORIZATION}"));

    let removed = call(
        &socket,
        &request_with(
            "sr1",
            "servers.remove",
            serde_json::json!({"server_id": "mycustom"}),
        ),
    )
    .await;
    assert!(removed.ok, "servers.remove failed: {:?}", removed.error);

    let listed = call(&socket, &request("sl1", "servers.list")).await;
    let list = listed.data.unwrap();
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["server_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["remote-api"]);

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}
