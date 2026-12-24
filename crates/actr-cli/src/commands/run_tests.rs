use super::{
    DETACHED_READY_POLL_INTERVAL, DetachedRuntimeStartup, RunCommand, configure_wasm_fuel,
    short_wid, wait_for_detached_runtime_ready,
};
use crate::commands::runtime_state::{RuntimeRecord, RuntimeStateStore};
use chrono::Utc;
use clap::Parser;
use std::num::NonZeroU64;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

#[derive(Parser)]
struct ManagedRunArgs {
    #[command(flatten)]
    run: RunCommand,
}

#[test]
fn standalone_egress_file_is_not_a_cli_option() {
    assert!(
        ManagedRunArgs::try_parse_from(["actr", "--managed-egress-file", "egress.json"]).is_err()
    );
}

#[test]
fn managed_wasm_fuel_is_explicit_and_nonzero() {
    let args = ManagedRunArgs::try_parse_from([
        "actr",
        "--managed-ready-file",
        "/tmp/ready",
        "--wasm-fuel-per-invocation",
        "100000000",
    ])
    .unwrap();
    assert_eq!(
        args.run.wasm_fuel_per_invocation.unwrap().get(),
        100_000_000
    );
    assert!(
        ManagedRunArgs::try_parse_from([
            "actr",
            "--managed-ready-file",
            "/tmp/ready",
            "--wasm-fuel-per-invocation",
            "0",
        ])
        .is_err()
    );
    assert!(
        ManagedRunArgs::try_parse_from(["actr", "--wasm-fuel-per-invocation", "100000000",])
            .is_err()
    );
}

#[test]
fn managed_wasm_fuel_override_preserves_other_limits() {
    let root = TempDir::new().unwrap();
    let make_config =
        || actr_hyper::HyperConfig::new(root.path(), Arc::new(actr_hyper::StaticTrust::dev_only()));
    let original = make_config().resolved_wasm_limits();
    assert_eq!(
        configure_wasm_fuel(make_config(), None, None).resolved_wasm_limits(),
        original
    );
    let updated = configure_wasm_fuel(
        make_config().with_wasm_fuel_yield_interval(NonZeroU64::new(500_000).unwrap()),
        NonZeroU64::new(10_000_000_000),
        NonZeroU64::new(1),
    )
    .resolved_wasm_limits();
    let mut expected = original;
    expected.fuel_per_invocation = 10_000_000_000;
    expected.fuel_async_yield_interval = Some(500_000);
    assert_eq!(updated, expected);
    let ceiling = NonZeroU64::new(2_000_000);
    let configured = configure_wasm_fuel(make_config(), None, ceiling);
    assert_eq!(
        configured.wasm_fuel_policy,
        ceiling.map(actr_hyper::WasmFuelPolicy::PackageCapped)
    );
    expected = original;
    expected.fuel_per_invocation = ceiling.unwrap().get();
    assert_eq!(configured.resolved_wasm_limits(), expected);
}

#[test]
fn test_short_wid_handles_short_values() {
    assert_eq!(short_wid("shortwid"), "shortwid");
    assert_eq!(short_wid("1234567890123456"), "123456789012");
}

#[cfg(unix)]
#[tokio::test]
async fn test_wait_for_detached_runtime_ready_returns_ready_when_record_appears() {
    let hyper_dir = TempDir::new().unwrap();
    let store = RuntimeStateStore::new(hyper_dir.path().to_path_buf());
    store.ensure_layout().await.unwrap();

    let wid = "readywid-0000-0000-0000-000000000000".to_string();
    let log_path = hyper_dir.path().join("logs").join("actr-ready.log");
    let config_path = hyper_dir.path().join("actr.toml");
    let writer_store = RuntimeStateStore::new(hyper_dir.path().to_path_buf());
    let writer_wid = wid.clone();
    let writer_log_path = log_path.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let record = RuntimeRecord::new(
            writer_wid,
            "test-actr".to_string(),
            99999,
            config_path,
            writer_log_path,
            Utc::now(),
        );
        writer_store.write_record(&record).await.unwrap();
    });

    let mut child = StdCommand::new("sh")
        .arg("-c")
        .arg("sleep 5")
        .spawn()
        .unwrap();
    let result = wait_for_detached_runtime_ready(
        &store,
        &wid,
        &log_path,
        &mut child,
        Duration::from_secs(1),
        DETACHED_READY_POLL_INTERVAL,
    )
    .await
    .unwrap();

    assert_eq!(result, DetachedRuntimeStartup::Ready);

    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(unix)]
#[tokio::test]
async fn test_wait_for_detached_runtime_ready_returns_error_when_child_exits() {
    let hyper_dir = TempDir::new().unwrap();
    let store = RuntimeStateStore::new(hyper_dir.path().to_path_buf());
    store.ensure_layout().await.unwrap();

    let log_path = hyper_dir.path().join("logs").join("actr-failed.log");
    let mut child = StdCommand::new("sh")
        .arg("-c")
        .arg("exit 3")
        .spawn()
        .unwrap();

    let error = wait_for_detached_runtime_ready(
        &store,
        "failedwid-0000",
        &log_path,
        &mut child,
        Duration::from_secs(1),
        DETACHED_READY_POLL_INTERVAL,
    )
    .await
    .unwrap_err()
    .to_string();

    assert!(error.contains("Detached child exited before runtime became ready"));
    assert!(error.contains(log_path.to_str().unwrap()));
}

#[cfg(unix)]
#[tokio::test]
async fn test_wait_for_detached_runtime_ready_returns_initializing_on_timeout() {
    let hyper_dir = TempDir::new().unwrap();
    let store = RuntimeStateStore::new(hyper_dir.path().to_path_buf());
    store.ensure_layout().await.unwrap();

    let log_path = hyper_dir.path().join("logs").join("actr-timeout.log");
    let mut child = StdCommand::new("sh")
        .arg("-c")
        .arg("sleep 5")
        .spawn()
        .unwrap();

    let result = wait_for_detached_runtime_ready(
        &store,
        "timeoutwid-0000",
        &log_path,
        &mut child,
        Duration::from_millis(50),
        Duration::from_millis(10),
    )
    .await
    .unwrap();

    assert_eq!(result, DetachedRuntimeStartup::Initializing);

    let _ = child.kill();
    let _ = child.wait();
}

#[tokio::test]
async fn managed_ready_file_tracks_reachability_health_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let ready_path = dir.path().join("ready-actor");
    let (health_tx, health_rx) =
        tokio::sync::watch::channel(actr_hyper::ReachabilityHealth::Healthy);

    let task = super::spawn_managed_ready_file_sync_from_stream(
        health_rx,
        || "7.test@example.com".to_string(),
        ready_path.clone(),
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(&ready_path).unwrap(),
        "7.test@example.com"
    );

    health_tx.send_replace(actr_hyper::ReachabilityHealth::Unhealthy(
        actr_hyper::ReachabilityUnhealthyReason::SignalingAuthRejected,
    ));
    tokio::time::timeout(Duration::from_secs(2), async {
        while ready_path.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ready file must be withdrawn when reachability becomes Unhealthy");

    health_tx.send_replace(actr_hyper::ReachabilityHealth::Healthy);
    tokio::time::timeout(Duration::from_secs(2), async {
        while !ready_path.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("ready file must be republished when reachability recovers");
    assert_eq!(
        std::fs::read_to_string(&ready_path).unwrap(),
        "7.test@example.com"
    );

    task.abort();
}
