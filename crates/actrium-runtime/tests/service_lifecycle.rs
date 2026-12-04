use std::{fs, time::Duration};

use actrium_runtime::*;
use serde_json::{Value, json};
use tempfile::TempDir;

fn program(version: &str) -> ProgramRelease {
    ProgramRelease {
        publisher: "actrium".into(),
        name: "documents".into(),
        version: version.into(),
    }
}

fn workspace() -> WorkspaceBinding {
    WorkspaceBinding {
        workspace_id: "ws_team_notes".into(),
        display_name: "Team Notes".into(),
        provider: "local-folder".into(),
        locator: "opaque:team-notes".into(),
        access_mode: "read-write".into(),
        credential_ref: Some("keychain://team-notes".into()),
        lease_policy: "exclusive-writer".into(),
        created_at_epoch_secs: 1_700_000_000,
    }
}

fn request(key: &str) -> CreateInstanceRequest {
    CreateInstanceRequest {
        idempotency_key: key.into(),
        package_sources: vec!["signed-catalog://actrium/documents/1.0.0".into()],
        program_release: program("1.0.0"),
        service_package_digest: "sha256:service-v1".into(),
        front_package_digest: Some("sha256:front-v1".into()),
        privacy_contract_digest: Some("sha256:privacy-v1".into()),
        realm_name: "notes@acme.com".into(),
        workspace: Some(workspace()),
        metadata: Some(json!({"icon": "notes", "favorite": true})),
        requested_permissions: vec!["documents.read".into(), "documents.write".into()],
    }
}

fn attach_request(actr_id: &str) -> (AttachRequest, VerifiedChannel) {
    let request = AttachRequest {
        attach_id: "attach-1".into(),
        front_actr_id: "front.notes@acme.com".into(),
        service_actr_id: actr_id.into(),
        channel_id: "channel-1".into(),
        channel_transcript_digest: vec![1; 32],
        program: program("1.0.0"),
        package_digest: vec![2; 32],
        guest_digest: vec![3; 32],
        runtime: Runtime {
            actrium_version: "0.11".into(),
            front_host_api: "1".into(),
            keel_api: "1".into(),
        },
        protocol_fingerprint: vec![4; 32],
        tab_session_nonce: vec![5; 32],
        requested_lease: LeaseMode::Exclusive,
        requested_capabilities: Vec::new(),
        challenge_response: Vec::new(),
    };
    let channel = VerifiedChannel {
        channel_id: "channel-1".into(),
        channel_transcript_digest: vec![1; 32],
        peer_actr_id: "front.notes@acme.com".into(),
        peer_actr_type: "actrium.front".into(),
        peer_member: "member".into(),
        peer_client_key: "client-key".into(),
        peer_role: MemberRole::Owner,
        peer_actr_public_key: vec![6; 32],
        peer_credential_expires_at_epoch_secs: u64::MAX,
        local_runtime_instance_id: "runtime".into(),
        peer_runtime_instance_id: "front-runtime".into(),
        negotiation_digest: vec![7; 32],
    };
    (request, channel)
}

async fn create(service: &LifecycleService, key: &str) -> ServiceInstance {
    service.create(request(key)).await.unwrap()
}

fn set_persisted_state(service: &LifecycleService, actr_id: &str, state: LifecycleState) {
    let path = service.instance_dir(actr_id).join("instance.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value["lifecycle_state"] = serde_json::to_value(state).unwrap();
    fs::write(path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
}

#[test]
fn lifecycle_transition_table_is_complete_and_rejects_every_illegal_edge() {
    use LifecycleState::*;
    let states = [
        Creating, Stopped, Starting, Running, Suspended, Stopping, Migrating, Archived, Trashed,
        Deleting, Deleted,
    ];
    let allowed = [
        (Creating, Stopped),
        (Stopped, Starting),
        (Starting, Running),
        (Starting, Stopped),
        (Running, Suspended),
        (Suspended, Running),
        (Running, Stopping),
        (Suspended, Stopping),
        (Stopping, Stopped),
        (Stopped, Migrating),
        (Running, Migrating),
        (Migrating, Stopped),
        (Stopped, Archived),
        (Archived, Stopped),
        (Stopped, Trashed),
        (Archived, Trashed),
        (Trashed, Stopped),
        (Trashed, Deleting),
        (Deleting, Deleted),
    ];
    for from in states {
        for to in states {
            assert_eq!(
                from.can_transition_to(to),
                allowed.contains(&(from, to)),
                "unexpected transition result for {from:?} -> {to:?}"
            );
        }
    }
}

#[tokio::test]
async fn lifecycle_operations_keep_inventory_fields_independent() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let created = create(&service, "state-machine").await;
    let actr_id = created.actr_id.clone();

    assert_eq!(created.lifecycle_state, LifecycleState::Stopped);
    assert_eq!(created.desired_state, DesiredState::Stopped);
    assert_eq!(created.reachability, Reachability::Offline);
    assert_eq!(created.health, Health::Unknown);
    assert_eq!(created.attachment, AttachmentState::Idle);
    assert_eq!(created.placement, Placement::Local);
    assert_eq!(created.workspace, Some(workspace()));
    assert_eq!(created.metadata, request("state-machine").metadata);
    assert!(!service.attach_allowed(&actr_id).unwrap());

    let error = service
        .start_with(&actr_id, || {
            Err(LifecycleError::Injected("workload did not start".into()))
        })
        .await
        .unwrap_err();
    assert!(matches!(error, LifecycleError::Injected(_)));
    let failed = service.instance(&actr_id).unwrap();
    assert_eq!(failed.lifecycle_state, LifecycleState::Stopped);
    assert_eq!(failed.health, Health::Failed);
    assert_eq!(failed.desired_state, DesiredState::Running);
    assert_eq!(failed.reachability, Reachability::Offline);

    let running = service.start(&actr_id).await.unwrap();
    assert_eq!(running.lifecycle_state, LifecycleState::Running);
    assert_eq!(running.health, Health::Healthy);
    assert_eq!(running.reachability, Reachability::Online);
    assert!(service.attach_allowed(&actr_id).unwrap());

    let illegal = service.archive(&actr_id).await.unwrap_err();
    assert!(matches!(
        illegal,
        LifecycleError::InvalidTransition {
            from: LifecycleState::Running,
            to: LifecycleState::Archived
        }
    ));

    let suspended = service.suspend(&actr_id).await.unwrap();
    assert_eq!(suspended.lifecycle_state, LifecycleState::Suspended);
    assert_eq!(suspended.desired_state, DesiredState::Running);
    assert!(!service.attach_allowed(&actr_id).unwrap());
    let (attach, channel) = attach_request(&actr_id);
    assert!(matches!(
        service.attach(attach, &channel).await.err().unwrap(),
        LifecycleError::NotAttachable {
            state: LifecycleState::Suspended,
            ..
        }
    ));
    assert!(service.start(&actr_id).await.is_err());

    let resumed = service.resume(&actr_id).await.unwrap();
    assert_eq!(resumed.actr_id, actr_id);
    assert!(service.attach_allowed(&actr_id).unwrap());
    let stopped = service.stop(&actr_id).await.unwrap();
    assert_eq!(stopped.lifecycle_state, LifecycleState::Stopped);
    assert!(!service.attach_allowed(&actr_id).unwrap());

    let archived = service.archive(&actr_id).await.unwrap();
    assert_eq!(archived.desired_state, DesiredState::Archived);
    assert_eq!(archived.lifecycle_state, LifecycleState::Archived);
    let restored = service.restore(&actr_id).await.unwrap();
    assert_eq!(restored.lifecycle_state, LifecycleState::Stopped);

    let trashed = service.trash(&actr_id).await.unwrap();
    assert_eq!(trashed.lifecycle_state, LifecycleState::Trashed);
    assert!(!service.attach_allowed(&actr_id).unwrap());
    let restored = service.restore(&actr_id).await.unwrap();
    assert_eq!(restored.lifecycle_state, LifecycleState::Stopped);

    let migrated = service.migrate(&actr_id, Placement::Remote).await.unwrap();
    assert_eq!(migrated.lifecycle_state, LifecycleState::Stopped);
    assert_eq!(migrated.placement, Placement::Remote);
    assert_eq!(migrated.runtime_location, "remote");
    assert_eq!(migrated.actr_id, actr_id);
    assert_eq!(migrated.realm_name, "notes@acme.com");
}

#[tokio::test]
async fn lifecycle_creation_is_idempotent_and_uses_hashed_atomic_storage() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let first = create(&service, "same-request").await;
    let second = service.create(request("same-request")).await.unwrap();

    assert_eq!(first.actr_id, second.actr_id);
    assert_eq!(first.runtime_instance_id, second.runtime_instance_id);
    assert_eq!(first.actr_id_hash, actr_id_hash(&first.actr_id));
    assert_eq!(first.actr_id_hash.len(), 64);
    assert!(first.actr_id.ends_with(".notes@acme.com"));
    assert_eq!(
        service.instance_dir(&first.actr_id).file_name().unwrap(),
        first.actr_id_hash.as_str()
    );

    let instance_path = service.instance_dir(&first.actr_id).join("instance.json");
    let persisted: Value = serde_json::from_slice(&fs::read(instance_path).unwrap()).unwrap();
    assert_eq!(persisted["actr_id"], first.actr_id);
    assert_eq!(persisted["store_path"], "actr-store");
    assert!(service.store_dir(&first.actr_id).is_dir());
    assert!(service.tombstone(&first.actr_id).unwrap().is_none());
    assert!(
        service
            .instance_dir(&first.actr_id)
            .join("workload-state")
            .is_dir()
    );
    assert!(
        service
            .instance_dir(&first.actr_id)
            .join("snapshots")
            .is_dir()
    );
    assert!(service.instance_dir(&first.actr_id).join("logs").is_dir());

    for entry in fs::read_dir(service.instance_dir(&first.actr_id)).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(!name.to_string_lossy().ends_with(".tmp"));
    }
    let intent = service.creation_intent("same-request").unwrap().unwrap();
    assert_eq!(intent.stage, CreationStage::Completed);
    assert_eq!(
        intent.result_actr_id.as_deref(),
        Some(first.actr_id.as_str())
    );

    let mut conflicting = request("same-request");
    conflicting.service_package_digest = "sha256:different".into();
    assert!(matches!(
        service.create(conflicting).await.unwrap_err(),
        LifecycleError::IdempotencyConflict
    ));
    assert_eq!(
        fs::read_dir(temp.path().join("services")).unwrap().count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_concurrent_managers_cannot_allocate_two_identities_for_one_key() {
    let temp = TempDir::new().unwrap();
    let first_manager = LifecycleService::open(temp.path()).unwrap();
    let second_manager = LifecycleService::open(temp.path()).unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let mut entered = Some(entered_tx);

    let first = tokio::spawn(async move {
        first_manager
            .create_with_observer(request("concurrent-create"), move |stage| {
                if stage == CreationStage::Prepared {
                    entered.take().unwrap().send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(())
            })
            .await
            .unwrap()
    });
    entered_rx.await.unwrap();
    assert!(matches!(
        second_manager
            .create(request("concurrent-create"))
            .await
            .unwrap_err(),
        LifecycleError::ConcurrentCreation(_)
    ));
    let created = first.await.unwrap();
    let retried = second_manager
        .create(request("concurrent-create"))
        .await
        .unwrap();
    assert_eq!(retried.actr_id, created.actr_id);
    assert_eq!(
        fs::read_dir(temp.path().join("services")).unwrap().count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_recovery_rejects_active_creation_from_another_manager() {
    let temp = TempDir::new().unwrap();
    let first_manager = LifecycleService::open(temp.path()).unwrap();
    let second_manager = LifecycleService::open(temp.path()).unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let mut entered = Some(entered_tx);
    let mut release = Some(release_rx);

    let first = tokio::spawn(async move {
        first_manager
            .create_with_observer(request("recovery-races-create"), move |stage| {
                if stage == CreationStage::Prepared {
                    entered.take().unwrap().send(()).unwrap();
                    release.take().unwrap().recv().unwrap();
                }
                Ok(())
            })
            .await
    });
    entered_rx.await.unwrap();
    let creation_lock = temp
        .path()
        .join("creation-intents")
        .join(format!("{}.lock", actr_id_hash("recovery-races-create")));
    assert!(creation_lock.exists());
    assert!(matches!(
        second_manager.recover().await.unwrap_err(),
        LifecycleError::ConcurrentRecovery
    ));
    assert!(creation_lock.exists());

    release_tx.send(()).unwrap();
    let created = first.await.unwrap().unwrap();
    assert_eq!(created.lifecycle_state, LifecycleState::Stopped);
    assert!(!creation_lock.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_creation_recovers_after_every_durable_stage() {
    let stages = [
        CreationStage::Prepared,
        CreationStage::PackageVerified,
        CreationStage::UserApproved,
        CreationStage::IdentityAllocated,
        CreationStage::StorageCommitted,
        CreationStage::ServiceStarted,
        CreationStage::FrontAttached,
        CreationStage::Completed,
    ];

    for crash_at in stages {
        let temp = TempDir::new().unwrap();
        let service = LifecycleService::open(temp.path()).unwrap();
        let error = service
            .create_with_observer(request("crash-saga"), |stage| {
                if stage == crash_at {
                    Err(LifecycleError::Injected(format!("crash after {stage:?}")))
                } else {
                    Ok(())
                }
            })
            .await
            .unwrap_err();
        assert!(matches!(error, LifecycleError::Injected(_)));
        let interrupted = service.creation_intent("crash-saga").unwrap().unwrap();
        assert_eq!(interrupted.stage, crash_at);
        let allocated = interrupted.result_actr_id.clone();
        if crash_at >= CreationStage::IdentityAllocated {
            assert!(allocated.is_some(), "identity missing after {crash_at:?}");
        }
        drop(service);

        let reopened = LifecycleService::open(temp.path()).unwrap();
        let recovered = reopened.create(request("crash-saga")).await.unwrap();
        if let Some(allocated) = allocated {
            assert_eq!(
                recovered.actr_id, allocated,
                "ActrId changed after {crash_at:?}"
            );
        }
        assert_eq!(recovered.lifecycle_state, LifecycleState::Stopped);
        assert!(reopened.store_dir(&recovered.actr_id).is_dir());
        assert!(reopened.tombstone(&recovered.actr_id).unwrap().is_none());
        assert_eq!(
            reopened
                .creation_intent("crash-saga")
                .unwrap()
                .unwrap()
                .stage,
            CreationStage::Completed
        );
    }
}

#[tokio::test]
async fn lifecycle_stop_restart_trash_and_purge_rotate_runtime_but_not_actr_id() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let created = create(&service, "identity-rotation").await;
    let actr_id = created.actr_id.clone();

    service.start(&actr_id).await.unwrap();
    let restarted = service.restart(&actr_id).await.unwrap();
    assert_eq!(restarted.actr_id, actr_id);
    assert_ne!(restarted.runtime_instance_id, created.runtime_instance_id);
    assert_eq!(restarted.lifecycle_state, LifecycleState::Starting);
    assert_eq!(restarted.reachability, Reachability::Unknown);
    assert_eq!(restarted.health, Health::Unknown);
    assert!(!service.attach_allowed(&actr_id).unwrap());
    assert!(
        service
            .mark_running(&actr_id, "stale-runtime")
            .await
            .is_err()
    );
    let running = service
        .mark_running(&actr_id, &restarted.runtime_instance_id)
        .await
        .unwrap();
    assert_eq!(running.lifecycle_state, LifecycleState::Running);
    assert_eq!(running.reachability, Reachability::Online);
    assert!(service.attach_allowed(&actr_id).unwrap());

    let stopped = service.stop(&actr_id).await.unwrap();
    assert_eq!(stopped.actr_id, actr_id);
    assert_ne!(stopped.runtime_instance_id, restarted.runtime_instance_id);

    let stopped_restart = service.restart(&actr_id).await.unwrap();
    assert_eq!(stopped_restart.lifecycle_state, LifecycleState::Starting);
    service
        .mark_running(&actr_id, &stopped_restart.runtime_instance_id)
        .await
        .unwrap();
    service.suspend(&actr_id).await.unwrap();
    // A late completion from the previous start must not revive a suspended
    // instance through the ordinary Suspended -> Running transition.
    assert!(
        service
            .mark_running(&actr_id, &stopped_restart.runtime_instance_id)
            .await
            .is_err()
    );
    let stopped_from_suspend = service.stop(&actr_id).await.unwrap();
    assert_ne!(
        stopped_from_suspend.runtime_instance_id,
        stopped.runtime_instance_id
    );

    let trashed = service.trash(&actr_id).await.unwrap();
    assert_eq!(trashed.actr_id, actr_id);
    assert_ne!(
        trashed.runtime_instance_id,
        stopped_from_suspend.runtime_instance_id
    );
    let restored = service.restore(&actr_id).await.unwrap();
    assert_eq!(restored.actr_id, actr_id);
    assert_eq!(restored.runtime_instance_id, trashed.runtime_instance_id);

    service.trash(&actr_id).await.unwrap();
    let before_purge = service.instance(&actr_id).unwrap();
    let tombstone = service.purge(&actr_id).await.unwrap();
    assert_eq!(tombstone.actr_id, actr_id);
    assert_ne!(
        tombstone.runtime_instance_id,
        before_purge.runtime_instance_id
    );
    assert_eq!(tombstone.lifecycle_state, LifecycleState::Deleted);
    assert!(!tombstone.recoverable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lifecycle_concurrent_start_has_exactly_one_winner() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let created = create(&service, "concurrent-start").await;
    let actr_id = created.actr_id;
    let other = service.clone();

    let first = service.start(&actr_id);
    let second = other.start(&actr_id);
    let (first, second) = tokio::join!(first, second);
    let successes = [&first, &second]
        .iter()
        .filter(|result| result.is_ok())
        .count();
    assert_eq!(successes, 1, "first={first:?}, second={second:?}");
    let failure = if first.is_err() { first } else { second }.unwrap_err();
    assert!(matches!(
        failure,
        LifecycleError::InvalidTransition {
            from: LifecycleState::Running,
            to: LifecycleState::Starting
        }
    ));
    assert_eq!(
        service.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Running
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lifecycle_start_lock_excludes_a_second_manager_on_the_same_directory() {
    let temp = TempDir::new().unwrap();
    let first_manager = LifecycleService::open(temp.path()).unwrap();
    let second_manager = LifecycleService::open(temp.path()).unwrap();
    let created = create(&first_manager, "cross-manager-start").await;
    let actr_id = created.actr_id;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    let first = tokio::spawn({
        let manager = first_manager.clone();
        let actr_id = actr_id.clone();
        async move {
            manager
                .start_with(&actr_id, move || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    Ok(())
                })
                .await
        }
    });
    entered_rx.await.unwrap();
    let start_lock = first_manager.instance_dir(&actr_id).join("start.lock");
    let error = second_manager.start(&actr_id).await.unwrap_err();
    assert!(matches!(error, LifecycleError::ConcurrentStart(_)));
    assert!(matches!(
        second_manager.recover().await.unwrap_err(),
        LifecycleError::ConcurrentRecovery
    ));
    assert!(start_lock.exists());
    assert_eq!(
        first_manager.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Starting
    );
    release_tx.send(()).unwrap();
    first.await.unwrap().unwrap();
    assert_eq!(
        first_manager.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Running
    );
    assert!(
        !first_manager
            .instance_dir(&actr_id)
            .join("start.lock")
            .exists()
    );
}

#[tokio::test]
async fn lifecycle_recovery_defers_to_live_and_restarting_services() {
    let temp = TempDir::new().unwrap();
    let first_manager = LifecycleService::open(temp.path()).unwrap();
    let second_manager = LifecycleService::open(temp.path()).unwrap();
    let created = create(&first_manager, "live-service-recovery").await;
    let actr_id = created.actr_id;
    let running = first_manager.start(&actr_id).await.unwrap();

    assert!(matches!(
        second_manager.recover().await.unwrap_err(),
        LifecycleError::ConcurrentRecovery
    ));
    assert_eq!(
        first_manager.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Running
    );
    assert_eq!(
        first_manager
            .instance(&actr_id)
            .unwrap()
            .runtime_instance_id,
        running.runtime_instance_id
    );

    let pending = first_manager.restart(&actr_id).await.unwrap();
    assert_eq!(pending.lifecycle_state, LifecycleState::Starting);
    assert!(matches!(
        second_manager.recover().await.unwrap_err(),
        LifecycleError::ConcurrentRecovery
    ));
    assert_eq!(
        first_manager.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Starting
    );

    first_manager
        .mark_running(&actr_id, &pending.runtime_instance_id)
        .await
        .unwrap();
    assert!(matches!(
        second_manager.recover().await.unwrap_err(),
        LifecycleError::ConcurrentRecovery
    ));
    assert_eq!(
        first_manager.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Running
    );

    first_manager.stop(&actr_id).await.unwrap();
    second_manager.recover().await.unwrap();
    assert_eq!(
        second_manager.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Stopped
    );
}

#[tokio::test]
async fn lifecycle_failed_restart_is_owner_only_and_generation_checked() {
    let temp = TempDir::new().unwrap();
    let first_manager = LifecycleService::open(temp.path()).unwrap();
    let second_manager = LifecycleService::open(temp.path()).unwrap();
    let created = create(&first_manager, "failed-restart").await;
    let actr_id = created.actr_id;
    first_manager.start(&actr_id).await.unwrap();
    let pending = first_manager.restart(&actr_id).await.unwrap();
    assert_eq!(pending.lifecycle_state, LifecycleState::Starting);

    assert!(matches!(
        second_manager
            .mark_start_failed(&actr_id, &pending.runtime_instance_id)
            .await
            .unwrap_err(),
        LifecycleError::ConcurrentLifecycleOperation
    ));
    assert!(matches!(
        first_manager
            .mark_start_failed(&actr_id, "stale-runtime")
            .await
            .unwrap_err(),
        LifecycleError::InvalidRequest(_)
    ));
    assert_eq!(
        first_manager.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Starting
    );
    assert!(matches!(
        second_manager.recover().await.unwrap_err(),
        LifecycleError::ConcurrentRecovery
    ));

    let failed = first_manager
        .mark_start_failed(&actr_id, &pending.runtime_instance_id)
        .await
        .unwrap();
    assert_eq!(failed.lifecycle_state, LifecycleState::Stopped);
    assert_eq!(failed.desired_state, DesiredState::Stopped);
    assert_eq!(failed.reachability, Reachability::Offline);
    assert_eq!(failed.health, Health::Failed);
    assert_eq!(failed.runtime_instance_id, pending.runtime_instance_id);
    assert!(
        first_manager
            .mark_running(&actr_id, &pending.runtime_instance_id)
            .await
            .is_err(),
        "a late completion must not revive the failed start"
    );

    second_manager.recover().await.unwrap();
    let restarted = second_manager.start(&actr_id).await.unwrap();
    assert_eq!(restarted.lifecycle_state, LifecycleState::Running);
    second_manager.stop(&actr_id).await.unwrap();
}

#[tokio::test]
async fn lifecycle_only_the_active_owner_can_stop_a_live_service() {
    let temp = TempDir::new().unwrap();
    let first_manager = LifecycleService::open(temp.path()).unwrap();
    let second_manager = LifecycleService::open(temp.path()).unwrap();
    let created = create(&first_manager, "active-owner-stop").await;
    let actr_id = created.actr_id;
    let running = first_manager.start(&actr_id).await.unwrap();

    assert!(matches!(
        second_manager.stop(&actr_id).await.unwrap_err(),
        LifecycleError::ConcurrentLifecycleOperation
    ));
    let unchanged = second_manager.instance(&actr_id).unwrap();
    assert_eq!(unchanged.lifecycle_state, LifecycleState::Running);
    assert_eq!(unchanged.runtime_instance_id, running.runtime_instance_id);

    first_manager.stop(&actr_id).await.unwrap();
    // The ownership lock is released with the transition, so another manager
    // can subsequently start and stop the durable instance normally.
    second_manager.start(&actr_id).await.unwrap();
    second_manager.stop(&actr_id).await.unwrap();

    // Once another manager completes a transition, a later operation must
    // validate the newly persisted source state rather than overwrite it from
    // a record read before acquiring ownership.
    second_manager.trash(&actr_id).await.unwrap();
    assert!(matches!(
        first_manager
            .migrate(&actr_id, Placement::Remote)
            .await
            .unwrap_err(),
        LifecycleError::InvalidTransition {
            from: LifecycleState::Trashed,
            to: LifecycleState::Migrating,
        }
    ));
    assert_eq!(
        first_manager.instance(&actr_id).unwrap().lifecycle_state,
        LifecycleState::Trashed
    );
}

#[tokio::test]
async fn lifecycle_unknown_actrs_do_not_allocate_active_lock_files() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let actr_id = "missing.notes@acme.com";

    assert!(matches!(
        service.start(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.stop(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.restart(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.mark_running(actr_id, "runtime").await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service
            .mark_start_failed(actr_id, "runtime")
            .await
            .unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.suspend(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.resume(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.archive(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.trash(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.restore(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service
            .migrate(actr_id, Placement::Remote)
            .await
            .unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert!(matches!(
        service.purge(actr_id).await.unwrap_err(),
        LifecycleError::NotFound(_)
    ));
    assert_eq!(
        fs::read_dir(temp.path().join("active-locks"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn lifecycle_trash_retains_private_state_and_restore_reuses_identity() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let created = create(&service, "trash-restore").await;
    let actr_id = created.actr_id;
    let store_file = service.store_dir(&actr_id).join("document.json");
    fs::write(&store_file, b"important private state").unwrap();

    service.trash(&actr_id).await.unwrap();
    assert_eq!(fs::read(&store_file).unwrap(), b"important private state");
    assert_eq!(
        service.instance(&actr_id).unwrap().workspace,
        Some(workspace())
    );

    let restored = service.restore(&actr_id).await.unwrap();
    assert_eq!(restored.actr_id, actr_id);
    assert_eq!(restored.lifecycle_state, LifecycleState::Stopped);
    assert_eq!(fs::read(&store_file).unwrap(), b"important private state");

    service.archive(&actr_id).await.unwrap();
    service.trash(&actr_id).await.unwrap();
    assert_eq!(service.instance(&actr_id).unwrap().actr_id, actr_id);
}

#[tokio::test]
async fn lifecycle_purge_is_permanent() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let created = create(&service, "permanent-purge").await;
    let actr_id = created.actr_id;
    let store_file = service.store_dir(&actr_id).join("secret.json");
    fs::write(&store_file, b"private").unwrap();
    let workspace_dir = temp.path().join("workspaces").join("ws_team_notes");
    fs::create_dir_all(&workspace_dir).unwrap();
    fs::write(workspace_dir.join("note.txt"), b"shared workspace").unwrap();

    service.trash(&actr_id).await.unwrap();
    let tombstone = service.purge(&actr_id).await.unwrap();
    assert_eq!(tombstone.reason, TombstoneReason::Purged);
    assert_eq!(tombstone.credential_state, CredentialState::Revoked);
    assert_eq!(tombstone.lifecycle_state, LifecycleState::Deleted);
    assert!(!tombstone.recoverable);
    assert!(!service.store_dir(&actr_id).exists());
    assert!(
        !service
            .instance_dir(&actr_id)
            .join("instance.json")
            .exists()
    );

    assert_eq!(
        fs::read(workspace_dir.join("note.txt")).unwrap(),
        b"shared workspace"
    );

    assert!(matches!(
        service.instance(&actr_id),
        Err(LifecycleError::Deleted(_))
    ));
    assert!(matches!(
        service.restore(&actr_id).await.unwrap_err(),
        LifecycleError::Deleted(_)
    ));
    assert!(matches!(
        service.start(&actr_id).await.unwrap_err(),
        LifecycleError::Deleted(_)
    ));
    assert!(matches!(
        service
            .create(request("permanent-purge"))
            .await
            .unwrap_err(),
        LifecycleError::Deleted(_)
    ));
    let persisted = service.tombstone(&actr_id).unwrap().unwrap();
    assert_eq!(persisted.actr_id, actr_id);
    assert_eq!(persisted.reason, TombstoneReason::Purged);
}

#[tokio::test]
async fn lifecycle_interrupted_creation_retry_cannot_resurrect_purged_identity() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let key = "purge-during-interrupted-create";
    let error = service
        .create_with_observer(request(key), |stage| {
            if stage == CreationStage::StorageCommitted {
                Err(LifecycleError::Injected("crash before checkpoint".into()))
            } else {
                Ok(())
            }
        })
        .await
        .unwrap_err();
    assert!(matches!(error, LifecycleError::Injected(_)));

    let mut intent = service.creation_intent(key).unwrap().unwrap();
    let actr_id = intent.result_actr_id.clone().unwrap();
    intent.stage = CreationStage::IdentityAllocated;
    let intent_path = temp
        .path()
        .join("creation-intents")
        .join(format!("{}.json", actr_id_hash(key)));
    fs::write(intent_path, serde_json::to_vec_pretty(&intent).unwrap()).unwrap();
    drop(service);

    let service = LifecycleService::open(temp.path()).unwrap();
    service.trash(&actr_id).await.unwrap();
    service.purge(&actr_id).await.unwrap();

    assert!(matches!(
        service.create(request(key)).await.unwrap_err(),
        LifecycleError::Deleted(deleted) if deleted == actr_id
    ));
    assert!(matches!(
        service.instance(&actr_id),
        Err(LifecycleError::Deleted(_))
    ));
    assert_eq!(
        service.tombstone(&actr_id).unwrap().unwrap().reason,
        TombstoneReason::Purged
    );
    assert!(
        !service
            .instance_dir(&actr_id)
            .join("instance.json")
            .exists()
    );
    assert_eq!(
        service.creation_intent(key).unwrap().unwrap().stage,
        CreationStage::IdentityAllocated
    );
}

#[tokio::test]
async fn lifecycle_upgrade_archives_old_identity_and_creates_new_actr() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let old = create(&service, "upgrade-old").await;
    service.start(&old.actr_id).await.unwrap();
    fs::write(
        service.store_dir(&old.actr_id).join("v1-state"),
        b"retained",
    )
    .unwrap();

    let mut replacement = request("upgrade-new");
    replacement.program_release = program("2.0.0");
    replacement.service_package_digest = "sha256:service-v2".into();
    replacement.workspace = None;
    replacement.metadata = None;
    let outcome = service.upgrade(&old.actr_id, replacement).await.unwrap();

    assert_eq!(outcome.previous.actr_id, old.actr_id);
    assert_eq!(outcome.previous.lifecycle_state, LifecycleState::Archived);
    assert_ne!(outcome.upgraded.actr_id, old.actr_id);
    assert_eq!(outcome.upgraded.realm_name, old.realm_name);
    assert_eq!(outcome.upgraded.program_release.version, "2.0.0");
    assert_eq!(outcome.upgraded.workspace, old.workspace);
    assert_eq!(outcome.upgraded.metadata, old.metadata);
    assert_eq!(outcome.upgraded.lifecycle_state, LifecycleState::Stopped);
    assert!(service.store_dir(&old.actr_id).join("v1-state").exists());

    let mut wrong_realm = request("wrong-realm");
    wrong_realm.program_release = program("3.0.0");
    wrong_realm.realm_name = "notes@other.example".into();
    assert!(matches!(
        service
            .upgrade(&old.actr_id, wrong_realm)
            .await
            .unwrap_err(),
        LifecycleError::InvalidRequest(_)
    ));
}

#[tokio::test]
async fn lifecycle_process_recovery_converges_transient_and_online_states() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let created = create(&service, "process-recovery").await;
    let actr_id = created.actr_id;
    let running = service.start(&actr_id).await.unwrap();
    drop(service);

    let reopened = LifecycleService::open(temp.path()).unwrap();
    let stale_creation_lock = temp
        .path()
        .join("creation-intents")
        .join(format!("{}.lock", actr_id_hash("crashed-create")));
    fs::write(&stale_creation_lock, b"crashed process").unwrap();
    reopened.recover().await.unwrap();
    assert!(!stale_creation_lock.exists());
    let stopped = reopened.instance(&actr_id).unwrap();
    assert_eq!(stopped.lifecycle_state, LifecycleState::Stopped);
    assert_eq!(stopped.reachability, Reachability::Offline);
    assert_ne!(stopped.runtime_instance_id, running.runtime_instance_id);

    set_persisted_state(&reopened, &actr_id, LifecycleState::Starting);
    fs::write(
        reopened.instance_dir(&actr_id).join("start.lock"),
        b"crashed process",
    )
    .unwrap();
    let before = reopened.instance(&actr_id).unwrap().runtime_instance_id;
    reopened.recover().await.unwrap();
    assert!(!reopened.instance_dir(&actr_id).join("start.lock").exists());
    let failed = reopened.instance(&actr_id).unwrap();
    assert_eq!(failed.lifecycle_state, LifecycleState::Stopped);
    assert_eq!(failed.health, Health::Failed);
    assert_ne!(failed.runtime_instance_id, before);

    for state in [LifecycleState::Stopping, LifecycleState::Migrating] {
        set_persisted_state(&reopened, &actr_id, state);
        let before = reopened.instance(&actr_id).unwrap().runtime_instance_id;
        reopened.recover().await.unwrap();
        let recovered = reopened.instance(&actr_id).unwrap();
        assert_eq!(recovered.lifecycle_state, LifecycleState::Stopped);
        assert_eq!(recovered.health, Health::Unknown);
        assert_ne!(recovered.runtime_instance_id, before);
    }

    set_persisted_state(&reopened, &actr_id, LifecycleState::Deleting);
    let before = reopened.instance(&actr_id).unwrap().runtime_instance_id;
    reopened.recover().await.unwrap();
    let tombstone = reopened.tombstone(&actr_id).unwrap().unwrap();
    assert_eq!(tombstone.lifecycle_state, LifecycleState::Deleted);
    assert_ne!(tombstone.runtime_instance_id, before);
    assert!(!reopened.store_dir(&actr_id).exists());
}

#[tokio::test]
async fn lifecycle_files_survive_reopen_without_changing_identity() {
    let temp = TempDir::new().unwrap();
    let service = LifecycleService::open(temp.path()).unwrap();
    let created = create(&service, "reopen").await;
    let actr_id = created.actr_id.clone();
    service.start(&actr_id).await.unwrap();
    service.suspend(&actr_id).await.unwrap();
    let suspended = service.instance(&actr_id).unwrap();
    drop(service);
    tokio::time::sleep(Duration::from_millis(1)).await;

    let reopened = LifecycleService::open(temp.path()).unwrap();
    let loaded = reopened.instance(&actr_id).unwrap();
    assert_eq!(loaded.actr_id, created.actr_id);
    assert_eq!(loaded.runtime_instance_id, suspended.runtime_instance_id);
    assert_eq!(loaded.lifecycle_state, LifecycleState::Suspended);
    assert!(!reopened.attach_allowed(&actr_id).unwrap());
    reopened.recover().await.unwrap();
    assert_eq!(reopened.instance(&actr_id).unwrap().actr_id, actr_id);
}
