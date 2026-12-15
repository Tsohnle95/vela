//! Process lifecycle tests using tiny local shell scripts, never the real dsh.

#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use vela_dsh::{DshError, DshProcess, DshProcessConfig};

fn script(name: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vela-dsh-process-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("fake-dsh");
    let mut file = std::fs::File::create(&path).expect("script");
    file.write_all(b"#!/bin/sh\n").expect("shebang");
    file.write_all(body.as_bytes()).expect("body");
    drop(file);
    let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).expect("chmod");
    path
}

#[tokio::test]
async fn reports_early_exit_with_a_bounded_stderr_tail() {
    let binary = script(
        "early-exit",
        "echo 'fatal: profile web failed' >&2\necho 'more context' >&2\nexit 3\n",
    );
    let config = DshProcessConfig::new(&binary).readiness_timeout(Duration::from_secs(2));
    match DshProcess::spawn(config).await {
        Err(DshError::EarlyExit { status, stderr }) => {
            assert_eq!(status, Some(3));
            assert!(stderr.contains("fatal: profile web failed"), "{stderr}");
            assert!(stderr.contains("more context"), "{stderr}");
        }
        Err(other) => panic!("expected EarlyExit, got {other:?}"),
        Ok(_) => panic!("the fake process must not become ready"),
    }
}

#[tokio::test]
async fn parses_readiness_then_shuts_down_with_sigterm() {
    let binary = script(
        "ready",
        "echo 'dsh web: http://127.0.0.1:9/?token=abc123'\nexec sleep 30\n",
    );
    let config = DshProcessConfig::new(&binary)
        .readiness_timeout(Duration::from_secs(2))
        .shutdown_timeout(Duration::from_secs(2));
    let mut process = DshProcess::spawn(config).await.expect("ready");
    assert_eq!(process.endpoint().token, "abc123");
    assert_eq!(process.endpoint().url.port(), Some(9));
    assert!(process.pid().is_some());

    tokio::time::timeout(Duration::from_secs(3), process.shutdown())
        .await
        .expect("shutdown must finish")
        .expect("shutdown result");
    assert!(process.stderr_tail().is_empty());
}

#[tokio::test]
async fn times_out_when_readiness_never_arrives() {
    let binary = script("no-ready", "exec sleep 30\n");
    let config = DshProcessConfig::new(&binary).readiness_timeout(Duration::from_millis(150));
    match DshProcess::spawn(config).await {
        Err(DshError::ReadinessTimeout(_)) => {}
        Err(other) => panic!("expected ReadinessTimeout, got {other:?}"),
        Ok(_) => panic!("the fake process must not become ready"),
    }
}
