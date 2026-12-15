//! Opt-in smoke test against the installed DSH binary.
//!
//! This is ignored by default and additionally requires `VELA_DSH_SMOKE=1`, so
//! `cargo test -p vela-dsh` never launches the real host.

use std::time::Duration;

use serde_json::json;
use vela_core::runtime::Runtime;
use vela_dsh::{
    DshConnection, DshProcess, DshProcessConfig, DshRuntime, FollowFrame, Mux, MuxConfig,
    SessionCreateRequest,
};

#[tokio::test]
#[ignore = "spawns the installed dsh; set VELA_DSH_SMOKE=1 to run"]
async fn real_dsh_smoke() {
    if std::env::var("VELA_DSH_SMOKE").as_deref() != Ok("1") {
        return;
    }

    let root = std::env::temp_dir().join(format!("vela-dsh-smoke-{}", std::process::id()));
    let home = root.join("home");
    let agents = root.join("agents");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&agents).expect("agents");

    let config = DshProcessConfig::default()
        .env("DSH_HOME", &home)
        .env("DSH_AGENTS_HOME", &agents);
    let mut process = DshProcess::spawn(config).await.expect("spawn dsh");
    let connection = DshConnection::from_endpoint(process.endpoint()).expect("connection");

    let _list = connection.session_list().await.expect("session list");

    let created = connection
        .session_create(&SessionCreateRequest {
            cwd: Some("/tmp".into()),
            ..Default::default()
        })
        .await
        .expect("create session");

    let mux = Mux::connect(
        connection.clone(),
        MuxConfig {
            heartbeat_interval: Duration::from_secs(2),
            ..MuxConfig::default()
        },
    );
    let mut follow = mux
        .follow(created.session_id.clone(), true)
        .expect("follow");
    let frame = tokio::time::timeout(Duration::from_secs(20), follow.recv())
        .await
        .expect("follow timeout")
        .expect("follow closed");
    match frame {
        FollowFrame::Snapshot(snapshot) => {
            assert_eq!(snapshot.header.id, created.session_id);
        }
        other => panic!("expected a follow snapshot, got {other:?}"),
    }

    let state = connection
        .session_state(created.session_id.clone())
        .await
        .expect("state");
    assert!(state.active);
    assert_eq!(
        connection
            .rpc_value("session/modelCatalog", json!({}))
            .await
            .expect("catalog")["default"]["provider"],
        "deepseek-official"
    );

    mux.shutdown().await;
    process.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore = "spawns the installed dsh; set VELA_DSH_SMOKE=1 to run"]
async fn real_dsh_runtime_smoke() {
    if std::env::var("VELA_DSH_SMOKE").as_deref() != Ok("1") {
        return;
    }

    let root = std::env::temp_dir().join(format!("vela-dsh-runtime-smoke-{}", std::process::id()));
    let home = root.join("home");
    let agents = root.join("agents");
    std::fs::create_dir_all(&home).expect("home");
    std::fs::create_dir_all(&agents).expect("agents");
    let config = DshProcessConfig::default()
        .env("DSH_HOME", &home)
        .env("DSH_AGENTS_HOME", &agents);

    let runtime = DshRuntime::connect_with(config)
        .await
        .expect("connect the real DSH runtime");
    assert_eq!(runtime.id(), vela_core::runtime::RuntimeId::DeepSeek);
    let _sessions = runtime.list_sessions(Some("/tmp")).await.expect("list");
    let created = runtime.create_session("/tmp").await.expect("create");
    let loaded = runtime
        .load_messages(&created.id)
        .await
        .expect("load messages");
    assert!(loaded.is_array(), "history is a message array");
    let usage = runtime
        .session_usage(&created.id)
        .await
        .expect("usage")
        .expect("usage present");
    assert_eq!(usage.cost, 0.0, "DSH reports no cost");
    runtime.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
