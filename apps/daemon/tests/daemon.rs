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
    // Started with --port: a saved port would not apply.
    assert_eq!(data["port_pinned"], true);
    assert!(data.get("public_base_url").is_none());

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

    // A new row written through servers.save is an install, reported as
    // ServerInstalled (the attached desktop's own event bus reaches no one).
    let row = mcpmux_core::domain::InstalledServer::new(
        "00000000-0000-0000-0000-000000000001",
        "saved-server",
    );
    write_frame(
        &mut other_write,
        &RequestEnvelope {
            version: PROTOCOL_VERSION,
            request_id: "c2".to_string(),
            method: "servers.save".to_string(),
            params: serde_json::json!({ "server": row }),
        },
    )
    .await
    .unwrap();
    let response: ResponseEnvelope = read_frame(&mut other_reader).await.unwrap();
    assert!(response.ok, "servers.save failed: {:?}", response.error);
    timeout(Duration::from_secs(5), async {
        loop {
            let envelope: EventEnvelope = read_frame(&mut reader).await.unwrap();
            if let mcpmux_core::DomainEvent::ServerInstalled { server_id, .. } = envelope.event {
                assert_eq!(server_id, "saved-server");
                return;
            }
        }
    })
    .await
    .expect("did not receive ServerInstalled for a new row");

    async fn send(
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
        id: &str,
        method: &str,
        params: serde_json::Value,
    ) {
        write_frame(
            writer,
            &RequestEnvelope {
                version: PROTOCOL_VERSION,
                request_id: id.to_string(),
                method: method.to_string(),
                params,
            },
        )
        .await
        .unwrap();
        let response: ResponseEnvelope = read_frame(reader).await.unwrap();
        assert!(response.ok, "{method} failed: {:?}", response.error);
    }

    // servers.disable reports it, so an attached desktop's toggle follows.
    send(
        &mut other_write,
        &mut other_reader,
        "c2b",
        "servers.disable",
        serde_json::json!({
            "server_id": "saved-server",
            "space_id": "00000000-0000-0000-0000-000000000001",
        }),
    )
    .await;
    timeout(Duration::from_secs(5), async {
        loop {
            let envelope: EventEnvelope = read_frame(&mut reader).await.unwrap();
            if let mcpmux_core::DomainEvent::ServerDisabled { server_id, .. } = envelope.event {
                assert_eq!(server_id, "saved-server");
                return;
            }
        }
    })
    .await
    .expect("did not receive ServerDisabled for servers.disable");

    // A row-only removal (the attached space-file sync) stops the server and
    // reports the uninstall: the row is gone, so nothing may keep serving it.
    send(
        &mut other_write,
        &mut other_reader,
        "c3",
        "servers.remove",
        serde_json::json!({
            "server_id": "saved-server",
            "space_id": "00000000-0000-0000-0000-000000000001",
            "row_only": true,
        }),
    )
    .await;
    timeout(Duration::from_secs(5), async {
        loop {
            let envelope: EventEnvelope = read_frame(&mut reader).await.unwrap();
            if let mcpmux_core::DomainEvent::ServerUninstalled { server_id, .. } = envelope.event {
                assert_eq!(server_id, "saved-server");
                return;
            }
        }
    })
    .await
    .expect("did not receive ServerUninstalled for a row-only removal");

    // Switching a member between include and exclude changes what the set
    // grants: connected clients must hear about it.
    let space = "00000000-0000-0000-0000-000000000001";
    let target = mcpmux_core::domain::FeatureSet::new_custom("Target", space);
    send(
        &mut other_write,
        &mut other_reader,
        "c4",
        "feature-sets.save",
        serde_json::json!({ "feature_set": target }),
    )
    .await;
    let mut modes = mcpmux_core::domain::FeatureSet::new_custom("Modes", space);
    modes
        .members
        .push(mcpmux_core::domain::FeatureSetMember::include_featureset(
            &modes.id, &target.id,
        ));
    send(
        &mut other_write,
        &mut other_reader,
        "c5",
        "feature-sets.save",
        serde_json::json!({ "feature_set": modes }),
    )
    .await;
    modes.members[0].mode = mcpmux_core::domain::MemberMode::Exclude;
    send(
        &mut other_write,
        &mut other_reader,
        "c6",
        "feature-sets.save",
        serde_json::json!({ "feature_set": modes }),
    )
    .await;
    timeout(Duration::from_secs(5), async {
        loop {
            let envelope: EventEnvelope = read_frame(&mut reader).await.unwrap();
            if let mcpmux_core::DomainEvent::FeatureSetMembersChanged { feature_set_id, .. } =
                envelope.event
            {
                if feature_set_id == modes.id {
                    return;
                }
            }
        }
    })
    .await
    .expect("did not receive FeatureSetMembersChanged for a mode switch");

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn status_reports_the_registry_the_daemon_reads() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon_with(
        data_dir.path(),
        runtime_dir.path(),
        &["--registry-url", "http://registry.invalid"],
    )
    .await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    // An attached desktop browses and installs from this catalog.
    let status = call(&socket, &request("st", "status")).await;
    assert_eq!(
        status.data.unwrap()["registry_url"],
        "http://registry.invalid"
    );

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn logs_clear_deletes_a_servers_logs_through_the_daemon() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let status = call(&socket, &request("st", "status")).await;
    let log_dir = std::path::PathBuf::from(status.data.unwrap()["log_dir"].as_str().unwrap());
    let server_logs = log_dir
        .join("00000000-0000-0000-0000-000000000001")
        .join("srv");
    std::fs::create_dir_all(&server_logs).unwrap();
    std::fs::write(server_logs.join("current.log"), "line\n").unwrap();

    let cleared = call(
        &socket,
        &request_with("lc1", "logs.clear", serde_json::json!({"server_id": "srv"})),
    )
    .await;
    assert!(cleared.ok, "logs.clear failed: {:?}", cleared.error);
    assert!(!server_logs.exists(), "the server's logs were not deleted");

    let refused = call(
        &socket,
        &request_with(
            "lc2",
            "logs.clear",
            serde_json::json!({"server_id": "../srv"}),
        ),
    )
    .await;
    assert!(
        !refused.ok,
        "a server id naming another directory was accepted"
    );

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[tokio::test]
async fn space_file_edits_wait_for_another_process_holding_the_lock() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    // This test process stands in for an attached desktop editing the Space
    // file: the daemon's own edit must wait until it is done.
    let held = mcpmux_core::lock_space_files(&data_dir.path().join("spaces"))
        .await
        .unwrap();
    let create = tokio::spawn({
        let socket = socket.clone();
        async move {
            call(
                &socket,
                &request_with(
                    "lk1",
                    "servers.create",
                    serde_json::json!({"server_id": "locked", "command": "echo"}),
                ),
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !create.is_finished(),
        "servers.create edited the Space file while another process held the lock"
    );
    drop(held);
    let created = timeout(Duration::from_secs(10), create)
        .await
        .expect("servers.create did not finish once the lock was released")
        .unwrap();
    assert!(created.ok, "servers.create failed: {:?}", created.error);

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

/// The desktop in attached mode drives the daemon over the control protocol
/// instead of opening the database. These are the methods it depends on:
/// the settings, credentials, credential profiles, spaces and feature
/// reads/writes, plus the outbound OAuth registrations.
#[tokio::test]
async fn attached_desktop_methods_are_served_by_the_daemon() {
    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    // ── settings ──────────────────────────────────────────────────────────
    let set = call(
        &socket,
        &request_with(
            "s1",
            "settings.set",
            serde_json::json!({"key": "e2e.key", "value": "e2e-value"}),
        ),
    )
    .await;
    assert!(set.ok, "settings.set failed: {:?}", set.error);

    let got = call(
        &socket,
        &request_with("s2", "settings.get", serde_json::json!({"key": "e2e.key"})),
    )
    .await;
    assert!(got.ok, "settings.get failed: {:?}", got.error);
    assert_eq!(got.data.unwrap()["value"], "e2e-value");

    let listed = call(&socket, &request("s3", "settings.list")).await;
    assert!(listed.ok, "settings.list failed: {:?}", listed.error);
    // `list()` returns `Vec<(String, String)>`, so each entry is a two-element
    // array: `["key", "value"]`.
    assert!(
        listed
            .data
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s[0] == "e2e.key" && s[1] == "e2e-value"),
        "the saved setting is missing from settings.list"
    );

    let deleted = call(
        &socket,
        &request_with(
            "s4",
            "settings.delete",
            serde_json::json!({"key": "e2e.key"}),
        ),
    )
    .await;
    assert!(deleted.ok, "settings.delete failed: {:?}", deleted.error);

    let gone = call(
        &socket,
        &request_with("s5", "settings.get", serde_json::json!({"key": "e2e.key"})),
    )
    .await;
    assert!(gone.ok, "settings.get failed: {:?}", gone.error);
    assert!(
        gone.data.unwrap()["value"].is_null(),
        "the setting should be gone after settings.delete"
    );

    // ── spaces ───────────────────────────────────────────────────────────
    let spaces = call(&socket, &request("p1", "spaces.list")).await;
    assert!(spaces.ok, "spaces.list failed: {:?}", spaces.error);
    let space_id = spaces.data.unwrap()[0]["id"].as_str().unwrap().to_string();

    let updated = call(
        &socket,
        &request_with(
            "p2",
            "spaces.update",
            serde_json::json!({"space_id": space_id, "name": "Renamed"}),
        ),
    )
    .await;
    assert!(updated.ok, "spaces.update failed: {:?}", updated.error);

    let spaces_after = call(&socket, &request("p3", "spaces.list")).await;
    let renamed = spaces_after
        .data
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == space_id.as_str())
        .cloned()
        .unwrap();
    assert_eq!(renamed["name"], "Renamed");

    // ── credentials and credential profiles ──────────────────────────────
    let profile_id = "22222222-2222-2222-2222-222222222222";
    let profile = call(
        &socket,
        &request_with(
            "c1",
            "credential-profiles.save",
            serde_json::json!({
                "profile": {
                    "id": profile_id,
                    "name": "e2e-profile",
                    "server_id": "com.example.e2e",
                    "server_name": "E2E",
                    "values": {"api_key": "secret-value"},
                    "created_at": "2026-01-01T00:00:00Z",
                    "updated_at": "2026-01-01T00:00:00Z",
                }
            }),
        ),
    )
    .await;
    assert!(
        profile.ok,
        "credential-profiles.save failed: {:?}",
        profile.error
    );

    let profiles = call(&socket, &request("c2", "credential-profiles.list")).await;
    assert!(
        profiles.ok,
        "credential-profiles.list failed: {:?}",
        profiles.error
    );
    assert!(
        profiles
            .data
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == profile_id),
        "the saved profile is missing from credential-profiles.list"
    );

    let renamed_profile = call(
        &socket,
        &request_with(
            "c3",
            "credential-profiles.rename",
            serde_json::json!({"id": profile_id, "name": "e2e-renamed"}),
        ),
    )
    .await;
    assert!(
        renamed_profile.ok,
        "credential-profiles.rename failed: {:?}",
        renamed_profile.error
    );

    // The desktop shows the configured value of a credential, so the
    // profile read must carry it (the operator CLI redacts it on purpose,
    // but the attached GUI renders the input the operator typed).
    let profile_get = call(
        &socket,
        &request_with(
            "c4",
            "credential-profiles.get",
            serde_json::json!({"id": profile_id}),
        ),
    )
    .await;
    assert!(
        profile_get.ok,
        "credential-profiles.get failed: {:?}",
        profile_get.error
    );
    let profile_data = profile_get.data.unwrap();
    let profile_row = profile_data.get("profile").unwrap_or(&profile_data);
    // Profile values are secrets and stay in the daemon: a read shows that a
    // value is stored, not the value.
    assert_eq!(
        profile_row["values"]["api_key"],
        mcpmux_control::REDACTED_SECRET
    );
    assert!(!profile_data.to_string().contains("secret-value"));

    // Saving the profile as read keeps the stored value...
    let resave = call(
        &socket,
        &request_with(
            "c4b",
            "credential-profiles.save",
            serde_json::json!({ "profile": profile_row }),
        ),
    )
    .await;
    assert!(
        resave.ok,
        "re-saving a redacted profile failed: {:?}",
        resave.error
    );
    // ...but a new profile cannot be made of placeholders, and a value typed
    // onto the placeholder is refused rather than stored.
    let mut fresh = profile_row.clone();
    fresh["id"] = serde_json::json!("33333333-3333-3333-3333-333333333333");
    let refused = call(
        &socket,
        &request_with(
            "c4c",
            "credential-profiles.save",
            serde_json::json!({ "profile": fresh }),
        ),
    )
    .await;
    assert!(
        !refused.ok,
        "a placeholder with nothing stored must be refused"
    );
    let mut typed = profile_row.clone();
    typed["values"]["api_key"] = serde_json::json!(format!("{}x", mcpmux_control::REDACTED_SECRET));
    let refused = call(
        &socket,
        &request_with(
            "c4d",
            "credential-profiles.save",
            serde_json::json!({ "profile": typed }),
        ),
    )
    .await;
    assert!(
        !refused.ok,
        "a value typed onto the placeholder must be refused"
    );

    // ── servers (full view) ──────────────────────────────────────────────
    let full = call(
        &socket,
        &request_with("v1", "servers.list-full", serde_json::json!({})),
    )
    .await;
    assert!(full.ok, "servers.list-full failed: {:?}", full.error);
    assert!(full.data.unwrap().is_array());

    // ── outbound OAuth registrations ─────────────────────────────────────
    let oauth_list = call(
        &socket,
        &request_with(
            "o1",
            "outbound-oauth.list",
            serde_json::json!({"space_id": space_id}),
        ),
    )
    .await;
    assert!(
        oauth_list.ok,
        "outbound-oauth.list failed: {:?}",
        oauth_list.error
    );
    assert!(oauth_list.data.unwrap().is_array());

    let oauth_save = call(
        &socket,
        &request_with(
            "o2",
            "outbound-oauth.save",
            serde_json::json!({
                "registration": {
                    "id": "11111111-1111-1111-1111-111111111111",
                    "space_id": space_id,
                    "server_id": "e2e-server",
                    "server_url": "https://example.test",
                    "client_id": "e2e-client",
                    "client_secret": "e2e-secret",
                }
            }),
        ),
    )
    .await;
    assert!(
        oauth_save.ok,
        "outbound-oauth.save failed: {:?}",
        oauth_save.error
    );

    // The secret goes in on save but never comes back out: the daemon runs
    // every OAuth exchange itself, so no client needs it. A read reports only
    // that one is stored.
    let oauth_get = call(
        &socket,
        &request_with(
            "o3",
            "outbound-oauth.get",
            serde_json::json!({"space_id": space_id, "server_id": "e2e-server"}),
        ),
    )
    .await;
    assert!(
        oauth_get.ok,
        "outbound-oauth.get failed: {:?}",
        oauth_get.error
    );
    let registration = oauth_get.data.unwrap()["registration"].clone();
    assert!(registration["client_secret"].is_null());
    assert_eq!(registration["has_client_secret"], true);

    let oauth_delete = call(
        &socket,
        &request_with(
            "o4",
            "outbound-oauth.delete",
            serde_json::json!({"space_id": space_id, "server_id": "e2e-server"}),
        ),
    )
    .await;
    assert!(
        oauth_delete.ok,
        "outbound-oauth.delete failed: {:?}",
        oauth_delete.error
    );

    // ── builtin config ───────────────────────────────────────────────────
    let builtin = call(
        &socket,
        &request_with(
            "b1",
            "builtin-config.get",
            serde_json::json!({"space_id": space_id, "server_id": "com.example.e2e"}),
        ),
    )
    .await;
    assert!(builtin.ok, "builtin-config.get failed: {:?}", builtin.error);

    // ── runtime status and disconnect (the Connect button path) ──────────
    let status = call(
        &socket,
        &request_with(
            "r1",
            "servers.status",
            serde_json::json!({"space_id": space_id}),
        ),
    )
    .await;
    assert!(status.ok, "servers.status failed: {:?}", status.error);
    assert!(
        status.data.unwrap().is_object(),
        "servers.status must return a map of server_id -> status"
    );

    // Disconnecting an unknown server is a harmless no-op, not an error:
    // the UI may click it right after a server was removed.
    let disconnected = call(
        &socket,
        &request_with(
            "r2",
            "servers.disconnect",
            serde_json::json!({"space_id": space_id, "server_id": "not-installed"}),
        ),
    )
    .await;
    assert!(
        disconnected.ok,
        "servers.disconnect failed: {:?}",
        disconnected.error
    );

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// The desktop in attached mode uses the socket-backed repository
/// implementations from `mcpmux-control-client` instead of the SQLite ones.
/// This exercises those implementations against a real daemon: the same code
/// paths the GUI runs, with the daemon as the single writer.
#[tokio::test]
async fn attach_mode_repositories_match_local_behaviour() {
    use mcpmux_control_client::repositories::{
        Remote, RemoteAppSettingsRepository, RemoteSpaceRepository,
    };
    use mcpmux_control_client::SharedControlClient;
    use mcpmux_core::repository::{AppSettingsRepository, SpaceRepository};

    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let client = SharedControlClient::connect(None, Some(socket.as_path()))
        .await
        .expect("connect to the daemon");
    let remote = Remote::new(client);

    // ── app settings ─────────────────────────────────────────────────────
    let settings = RemoteAppSettingsRepository::new(remote.clone());
    settings.set("attach.key", "attach-value").await.unwrap();
    assert_eq!(
        settings.get("attach.key").await.unwrap().as_deref(),
        Some("attach-value")
    );
    let listed = settings.list().await.unwrap();
    assert!(listed
        .iter()
        .any(|(k, v)| k == "attach.key" && v == "attach-value"));
    settings.delete("attach.key").await.unwrap();
    assert!(settings.get("attach.key").await.unwrap().is_none());

    // ── spaces, through the same SpaceService the GUI uses ───────────────
    let space_repo = std::sync::Arc::new(RemoteSpaceRepository::new(remote.clone()));
    let spaces = space_repo.list().await.unwrap();
    assert!(!spaces.is_empty(), "the default space should exist");
    let default_space = mcpmux_core::service::SpaceService::new(space_repo.clone());
    let default = default_space.get_default().await.unwrap().unwrap();
    assert_eq!(default.id.to_string(), spaces[0].id.to_string());

    // A write through the remote repo is visible to a fresh read: the daemon
    // is the single writer, so there is no cache to go stale.
    let mut renamed = spaces[0].clone();
    renamed.name = "Attached Rename".to_string();
    space_repo.update(&renamed).await.unwrap();
    let after = space_repo.get(&renamed.id).await.unwrap().unwrap();
    assert_eq!(after.name, "Attached Rename");

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}

/// A desktop attached over `SharedControlClient` must survive a daemon
/// restart. The request channel used to stay dead after the daemon was
/// replaced, so every call failed with a broken pipe until the app restarted.
#[tokio::test]
async fn attach_client_reconnects_after_daemon_restart() {
    use mcpmux_control_client::SharedControlClient;

    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let (mut first, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let client = SharedControlClient::connect(None, Some(socket.as_path()))
        .await
        .expect("connect to the daemon");

    let status: serde_json::Value = client
        .call(mcpmux_control::Method::Status, serde_json::json!({}))
        .await
        .expect("first status call");
    assert!(status.is_object());

    // Stop the daemon: the client's socket is now dead.
    unsafe {
        libc::kill(first.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = first.wait();

    // Start a fresh daemon on the same data dir + runtime dir (same socket).
    let (mut second, _port2) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;

    // The same client must transparently reconnect and succeed.
    let status: serde_json::Value = client
        .call(mcpmux_control::Method::Status, serde_json::json!({}))
        .await
        .expect("status call must recover after the daemon restart");
    assert!(status.is_object());

    unsafe {
        libc::kill(second.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = second.wait();
}

/// The attached desktop writes through the same repository traits as the
/// local backend, so ids the caller chose, explicit FeatureSet members,
/// binding ids and the desktop's client list must survive the round trip,
/// and secrets the daemon minted must not come back out.
#[tokio::test]
async fn attach_mode_writes_keep_ids_members_and_bindings() {
    use mcpmux_control_client::repositories::space_base_dir::RemoteSpaceBaseDirRepository;
    use mcpmux_control_client::repositories::{
        Remote, RemoteFeatureSetRepository, RemoteInboundMcpClientRepository,
        RemoteInstalledServerRepository, RemoteSpaceRepository, RemoteWorkspaceBindingRepository,
    };
    use mcpmux_control_client::SharedControlClient;
    use mcpmux_core::domain::{
        Client, FeatureSet, FeatureSetMember, InstalledServer, Space, WorkspaceBinding,
    };
    use mcpmux_core::repository::{
        FeatureSetRepository, InboundMcpClientRepository, InstalledServerRepository,
        SpaceBaseDirRepository, SpaceRepository, WorkspaceBindingRepository,
    };

    let data_dir = tempfile::tempdir().unwrap();
    let runtime_dir = tempfile::tempdir().unwrap();
    let workspaces = tempfile::tempdir().unwrap();
    let (mut child, _port) = spawn_daemon(data_dir.path(), runtime_dir.path()).await;
    let socket = socket_path(runtime_dir.path(), data_dir.path());

    let client = SharedControlClient::connect(None, Some(socket.as_path()))
        .await
        .expect("connect to the daemon");
    let remote = Remote::new(client);

    // ── a Space keeps the id the caller gave it ─────────────────────────
    let spaces = RemoteSpaceRepository::new(remote.clone());
    let space = Space::new("Attached Space");
    spaces.create(&space).await.unwrap();
    let stored = spaces
        .get(&space.id)
        .await
        .unwrap()
        .expect("the Space is stored under the caller's id");
    assert_eq!(stored.name, "Attached Space");
    assert!(
        spaces.get(&uuid::Uuid::new_v4()).await.unwrap().is_none(),
        "an unknown id reads as None, not as an error"
    );
    let space_id = space.id.to_string();

    // ── a FeatureSet keeps its id and members through create and update ─
    let sets = RemoteFeatureSetRepository::new(remote.clone());
    let target = FeatureSet::new_custom("Target", &space_id);
    sets.create(&target).await.unwrap();
    let mut parent = FeatureSet::new_custom("Parent", &space_id);
    parent
        .members
        .push(FeatureSetMember::include_featureset(&parent.id, &target.id));
    sets.create(&parent).await.unwrap();
    let stored = sets
        .get_with_members(&parent.id)
        .await
        .unwrap()
        .expect("the FeatureSet is stored under the caller's id");
    assert_eq!(stored.members.len(), 1);
    assert_eq!(stored.members[0].member_id, target.id);

    let mut renamed = stored.clone();
    renamed.name = "Parent renamed".to_string();
    sets.update(&renamed).await.unwrap();
    let stored = sets.get_with_members(&parent.id).await.unwrap().unwrap();
    assert_eq!(stored.name, "Parent renamed");
    assert_eq!(
        stored.members.len(),
        1,
        "renaming a FeatureSet must not drop its members"
    );

    // ── auto-include toggles keep the repository's semantics ────────────
    // On drops the stored members (the set follows the Space's features);
    // off turns what the set granted into members.
    sets.set_auto_include(&parent.id, true).await.unwrap();
    let auto = sets.get_with_members(&parent.id).await.unwrap().unwrap();
    assert!(auto.auto_include, "turning auto-include on must stick");
    assert!(auto.members.is_empty(), "an auto set stores no members");
    sets.set_auto_include(&parent.id, false).await.unwrap();
    let manual = sets.get_with_members(&parent.id).await.unwrap().unwrap();
    assert!(!manual.auto_include);

    // With a feature in the Space, the toggle off makes it a member...
    {
        use mcpmux_control_client::repositories::RemoteServerFeatureRepository;
        use mcpmux_core::repository::ServerFeatureRepository;
        let features = RemoteServerFeatureRepository::new(remote.clone());
        features
            .upsert(&mcpmux_core::domain::ServerFeature::tool(
                &space_id, "srv", "alpha",
            ))
            .await
            .unwrap();
    }
    sets.set_auto_include(&parent.id, true).await.unwrap();
    sets.set_auto_include(&parent.id, false).await.unwrap();
    let toggled = sets.get_with_members(&parent.id).await.unwrap().unwrap();
    assert_eq!(
        toggled.members.len(),
        1,
        "turning auto off keeps what it granted"
    );
    // ...but an explicit empty list on an auto set is a manual "grant
    // nothing", stored as sent.
    sets.set_auto_include(&parent.id, true).await.unwrap();
    let mut nothing = sets.get_with_members(&parent.id).await.unwrap().unwrap();
    nothing.auto_include = false;
    nothing.members.clear();
    sets.update(&nothing).await.unwrap();
    let stored = sets.get_with_members(&parent.id).await.unwrap().unwrap();
    assert!(!stored.auto_include);
    assert!(
        stored.members.is_empty(),
        "an explicit empty member list must grant nothing"
    );

    // ── a workspace binding is edited in place, by id ───────────────────
    let bindings = RemoteWorkspaceBindingRepository::new(remote.clone());
    let one = workspaces.path().join("one");
    let two = workspaces.path().join("two");
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&two).unwrap();
    let mut binding = WorkspaceBinding::new_multi(
        one.to_string_lossy().to_string(),
        space.id,
        vec![parent.id.clone()],
    );
    bindings.create(&binding).await.unwrap();
    binding.workspace_root = two.to_string_lossy().to_string();
    bindings.update(&binding).await.unwrap();
    let mine: Vec<_> = bindings
        .list()
        .await
        .unwrap()
        .into_iter()
        .filter(|b| b.space_id == space.id)
        .collect();
    assert_eq!(mine.len(), 1, "moving a binding must not duplicate it");
    assert_eq!(mine[0].id, binding.id);
    assert!(mine[0].workspace_root.ends_with("two"));

    // Another binding cannot take that folder over.
    let intruder = WorkspaceBinding::new_multi(two.to_string_lossy().to_string(), space.id, vec![]);
    assert!(bindings.create(&intruder).await.is_err());

    // ── the desktop's client list keeps ids and names ───────────────────
    let clients = RemoteInboundMcpClientRepository::new(remote.clone());
    let mut row = Client::new("Attached IDE", "cursor");
    clients.create(&row).await.unwrap();
    assert_eq!(
        clients
            .get(&row.id)
            .await
            .unwrap()
            .expect("client stored")
            .name,
        "Attached IDE"
    );
    row.name = "Renamed IDE".to_string();
    clients.update(&row).await.unwrap();
    assert_eq!(
        clients.get(&row.id).await.unwrap().unwrap().name,
        "Renamed IDE"
    );
    assert!(clients.list().await.unwrap().iter().any(|c| c.id == row.id));
    clients.delete(&row.id).await.unwrap();
    assert!(clients.get(&row.id).await.unwrap().is_none());

    // ── a one-field server write leaves the other columns alone ─────────
    let servers = RemoteInstalledServerRepository::new(remote.clone());
    let definition: mcpmux_core::ServerDefinition = serde_json::from_value(serde_json::json!({
        "id": "partial-server",
        "name": "Partial",
        "transport": {
            "type": "stdio",
            "command": "echo",
            "metadata": {"inputs": [
                {"id": "api_url", "label": "URL", "secret": false},
                {"id": "api_key", "label": "Key", "secret": true}
            ]}
        }
    }))
    .unwrap();
    let mut installed =
        InstalledServer::new(&space_id, "partial-server").with_definition(&definition);
    installed
        .input_values
        .insert("api_url".to_string(), "https://one.example".to_string());
    installed
        .input_values
        .insert("api_key".to_string(), "sk-e2e-secret".to_string());
    installed
        .env_overrides
        .insert("EXTRA_KEY".to_string(), "env-e2e-secret".to_string());
    installed.extra_headers.insert(
        "Authorization".to_string(),
        "Bearer header-e2e-secret".to_string(),
    );
    installed.args_append = vec!["--token".to_string(), "arg-e2e-secret".to_string()];
    servers.install(&installed).await.unwrap();
    let stale = servers.get(&installed.id).await.unwrap().unwrap();
    // Someone else changes the inputs after `stale` was read...
    let mut newer = stale.input_values.clone();
    newer.insert("api_url".to_string(), "https://two.example".to_string());
    servers.update_inputs(&installed.id, newer).await.unwrap();
    // ...and a writer holding the stale row flips only oauth_connected.
    let mut flip = stale.clone();
    flip.oauth_connected = true;
    let partial = call(
        &socket,
        &request_with(
            "f1",
            "servers.save",
            serde_json::json!({"server": flip, "fields": ["oauth_connected"]}),
        ),
    )
    .await;
    assert!(
        partial.ok,
        "partial servers.save failed: {:?}",
        partial.error
    );
    let after = servers.get(&installed.id).await.unwrap().unwrap();
    assert!(after.oauth_connected);
    assert_eq!(
        after.input_values.get("api_url").map(String::as_str),
        Some("https://two.example"),
        "a one-field write must not restore the stale inputs"
    );
    servers
        .set_oauth_connected(&installed.id, false)
        .await
        .unwrap();
    assert!(
        !servers
            .get(&installed.id)
            .await
            .unwrap()
            .unwrap()
            .oauth_connected
    );

    // Secret inputs never come back out; declared plain inputs do.
    let read = servers.get(&installed.id).await.unwrap().unwrap();
    assert_eq!(
        read.input_values.get("api_key").map(String::as_str),
        Some(mcpmux_control::REDACTED_SECRET)
    );
    let full = call(
        &socket,
        &request_with(
            "r1",
            "servers.list-full",
            serde_json::json!({ "space_id": space_id }),
        ),
    )
    .await;
    let full = full.data.unwrap().to_string();
    for secret in [
        "sk-e2e-secret",
        "env-e2e-secret",
        "header-e2e-secret",
        "arg-e2e-secret",
    ] {
        assert!(!full.contains(secret), "servers.list-full leaked {secret}");
    }
    // Writing the redacted row back keeps the secret, and placeholders
    // cannot seed a new row. A whole-row write is a read-modify-write, so
    // it also keeps the flags the daemon set after the read (here a
    // finished OAuth flow).
    servers
        .set_oauth_connected(&installed.id, true)
        .await
        .unwrap();
    servers.update(&read).await.unwrap();
    let after = servers.get(&installed.id).await.unwrap().unwrap();
    assert!(
        after.oauth_connected,
        "a stale whole-row write must not undo the daemon's oauth_connected"
    );
    servers
        .set_oauth_connected(&installed.id, false)
        .await
        .unwrap();
    // The overrides came back from their placeholders too: an export that
    // asks for secrets still finds the stored values. (Export wants an
    // enabled server; the flag alone connects nothing.)
    servers.set_enabled(&installed.id, true).await.unwrap();
    let export = call(
        &socket,
        &request_with(
            "r2",
            "config.export",
            serde_json::json!({
                "format": "cursor",
                "server_id": "partial-server",
                "space_id": space_id,
                "include_secrets": true,
            }),
        ),
    )
    .await;
    assert!(export.ok, "config.export failed: {:?}", export.error);
    let export = export.data.unwrap().to_string();
    assert!(
        export.contains("env-e2e-secret"),
        "env override lost: {export}"
    );
    assert!(
        export.contains("arg-e2e-secret"),
        "argument override lost: {export}"
    );
    servers.set_enabled(&installed.id, false).await.unwrap();

    // A flag-only write carries a stale copy of the other columns: an env
    // placeholder whose key was removed meanwhile must not fail it.
    let removed = call(
        &socket,
        &request_with(
            "r3",
            "servers.configure",
            serde_json::json!({
                "server_id": "partial-server",
                "space_id": space_id,
                "env": {"EXTRA_KEY": null},
            }),
        ),
    )
    .await;
    assert!(removed.ok, "servers.configure failed: {:?}", removed.error);
    let flag_only = call(
        &socket,
        &request_with(
            "r4",
            "servers.save",
            serde_json::json!({ "server": read, "fields": ["enabled"] }),
        ),
    )
    .await;
    assert!(
        flag_only.ok,
        "a flag-only save must not check other columns: {:?}",
        flag_only.error
    );
    let whole_row = call(
        &socket,
        &request_with("r5", "servers.save", serde_json::json!({ "server": read })),
    )
    .await;
    assert!(
        !whole_row.ok,
        "a whole-row save of the stale placeholder has nothing to restore"
    );
    let mut copy = read.clone();
    copy.id = uuid::Uuid::new_v4();
    copy.server_id = "copied-server".to_string();
    assert!(
        servers.install(&copy).await.is_err(),
        "placeholders cannot seed a new row"
    );
    let unknown = call(
        &socket,
        &request_with(
            "f2",
            "servers.save",
            serde_json::json!({"server": flip, "fields": ["credential_profile_id"]}),
        ),
    )
    .await;
    assert!(!unknown.ok, "an unknown field must be refused");

    // ── repository writes stay row- and flag-level, as in SQLite ────────
    // `partial-server` has no cached definition, so `servers.enable` (which
    // connects) would fail; the repository's set_enabled only sets the flag.
    servers.set_enabled(&installed.id, true).await.unwrap();
    assert!(servers.get(&installed.id).await.unwrap().unwrap().enabled);
    servers.set_enabled(&installed.id, false).await.unwrap();
    assert!(!servers.get(&installed.id).await.unwrap().unwrap().enabled);

    let api_key = serde_json::json!({
        "credential": {
            "space_id": space_id,
            "server_id": "partial-server",
            "credential_type": "api_key",
            "value": "kept-key",
        }
    });
    let saved = call(&socket, &request_with("u1", "credentials.save", api_key)).await;
    assert!(saved.ok, "credentials.save failed: {:?}", saved.error);
    // The space-file sync moves rows with uninstall: it must not take the
    // server's credentials (or its config-file entry) with it.
    servers.uninstall(&installed.id).await.unwrap();
    assert!(servers.get(&installed.id).await.unwrap().is_none());
    let kept = call(
        &socket,
        &request_with(
            "u2",
            "credentials.get",
            serde_json::json!({
                "space_id": space_id,
                "server_id": "partial-server",
                "credential_type": "api_key",
            }),
        ),
    )
    .await;
    assert!(
        !kept.data.unwrap()["credential"].is_null(),
        "a row-only uninstall must keep the server's credentials"
    );
    servers
        .uninstall(&installed.id)
        .await
        .expect("uninstalling a row that is already gone succeeds");

    // ── the first candidate root wins, not the first binding listed ─────
    let parent_root = workspaces.path().join("nested");
    let child_root = parent_root.join("app");
    std::fs::create_dir_all(&child_root).unwrap();
    let parent_binding =
        WorkspaceBinding::new_multi(parent_root.to_string_lossy().to_string(), space.id, vec![]);
    bindings.create(&parent_binding).await.unwrap();
    let child_binding = WorkspaceBinding::new_multi(
        child_root.to_string_lossy().to_string(),
        space.id,
        vec![target.id.clone()],
    );
    bindings.create(&child_binding).await.unwrap();
    let stored_roots: std::collections::HashMap<_, _> = bindings
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|b| (b.id, b.workspace_root))
        .collect();
    let candidates = vec![
        stored_roots[&child_binding.id].clone(),
        stored_roots[&parent_binding.id].clone(),
    ];
    let found = bindings
        .find_exact_for_roots(&candidates)
        .await
        .unwrap()
        .expect("a binding matches");
    assert_eq!(found.id, child_binding.id);

    // ── base dirs match whole path segments ─────────────────────────────
    let base_dirs = RemoteSpaceBaseDirRepository::new(remote.clone());
    let app = workspaces.path().join("app");
    std::fs::create_dir_all(app.join("src")).unwrap();
    std::fs::create_dir_all(workspaces.path().join("app-old")).unwrap();
    let app_str = app.to_string_lossy().to_string();
    let added = base_dirs.add(&space.id, &app_str).await.unwrap();
    let inside = format!("{}/src", added.path);
    let sibling = format!("{}-old", added.path);
    assert_eq!(
        base_dirs.find_space_for_root(&inside).await.unwrap(),
        Some(space.id)
    );
    assert_eq!(
        base_dirs.find_space_for_root(&sibling).await.unwrap(),
        None,
        "a sibling folder sharing a name prefix is not inside the base dir"
    );
    assert_eq!(base_dirs.find_space_for_root("").await.unwrap(), None);

    // ── OAuth tokens go in but never come back out ──────────────────────
    let token = serde_json::json!({
        "credential": {
            "space_id": space_id,
            "server_id": "redact-server",
            "credential_type": "access_token",
            "value": "e2e-token-value",
        }
    });
    let saved = call(&socket, &request_with("k1", "credentials.save", token)).await;
    assert!(saved.ok, "credentials.save failed: {:?}", saved.error);
    let read = call(
        &socket,
        &request_with(
            "k2",
            "credentials.get",
            serde_json::json!({
                "space_id": space_id,
                "server_id": "redact-server",
                "credential_type": "access_token",
            }),
        ),
    )
    .await;
    assert!(read.ok, "credentials.get failed: {:?}", read.error);
    let read = read.data.unwrap();
    assert_eq!(read["credential"]["credential_type"], "access_token");
    assert_eq!(read["credential"]["value"], "");
    assert!(!read.to_string().contains("e2e-token-value"));

    // Saving a redacted read back would wipe the token, so it is refused.
    let echoed = call(
        &socket,
        &request_with(
            "k3",
            "credentials.save",
            serde_json::json!({ "credential": read["credential"] }),
        ),
    )
    .await;
    assert!(!echoed.ok, "an empty credential value must be refused");

    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    let _ = child.wait();
}
