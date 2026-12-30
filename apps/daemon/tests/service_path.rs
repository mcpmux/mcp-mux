// The PATH cache lives for the process lifetime, so isolate it from other tests.
#[cfg(unix)]
#[test]
fn daemon_path_does_not_run_the_login_shell() {
    use mcpmux_gateway::pool::transport::shell_env::{get_shell_path, use_process_path};

    if std::env::var_os("MCPMUX_PATH_TEST_CHILD").is_some() {
        use_process_path();
        assert_eq!(get_shell_path().cloned(), std::env::var_os("PATH"));
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let shell = temp.path().join("shell");
    let marker = temp.path().join("called");
    std::fs::write(&shell, "#!/bin/sh\n: > \"$MARKER\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o700)).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .env("MCPMUX_PATH_TEST_CHILD", "1")
        .env("MARKER", &marker)
        .env("SHELL", shell)
        .env("PATH", "/custom/bin:/usr/bin:/bin")
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!marker.exists());
}
