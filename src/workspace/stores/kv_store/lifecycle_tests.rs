mod lifecycle_tests {
    use super::*;

    #[tokio::test]
    async fn snapshot_is_atomic_idempotent_and_never_rotates_the_source() {
        let (store, ws, lease, _) = initialized().await;
        let source = ws.workspace_id;
        let id = SnapshotId::new();
        let take = || store.snapshot_workspace(source, id, Some("stable".into()));
        assert!(matches!(take().await, Err(WorkspaceError::Busy)));
        store
            .release_lease(ReleaseLease {
                lease_id: lease.lease_id,
                holder_generation: lease.holder_generation,
            })
            .await
            .unwrap();
        store.backend.fail_cas_once.store(true, Ordering::SeqCst);
        assert!(take().await.is_err());
        assert!(store.list_snapshots().await.unwrap().is_empty());
        let revision = take().await.unwrap().revision;
        assert_eq!(take().await.unwrap().revision, revision);
        assert_ne!(revision.layer_id, ws.head_layer_id);
        assert_eq!(store.list_snapshots().await.unwrap().len(), 1);
        assert!(
            store
                .snapshot_workspace(source, id, Some("changed".into()))
                .await
                .is_err()
        );
        let original = store.load_workspace(source).await.unwrap();
        assert_eq!(original.head_layer_id, ws.head_layer_id);
        assert_eq!(original.head_epoch, ws.head_epoch);
        let fork = store
            .create_workspace(CreateWorkspace {
                workspace_id: WorkspaceId::new(),
                head_layer_id: LayerId::new(),
                base_revision: revision.clone(),
                owner_id: None,
                upper_bucket: None,
            })
            .await
            .unwrap();
        assert_eq!(fork.fork_base, Some(revision));
    }

    #[tokio::test]
    async fn resume_checks_identity_expiration_and_consumes_only_with_lease() {
        let backend = MemoryBackend::default();
        backend.clock.store(1_000, Ordering::SeqCst);
        let admin = budgeted_kv_store(backend.clone());
        admin.initialize_workspace_schema().await.unwrap();
        let ws = admin
            .create_volume_root(create_request(20))
            .await
            .unwrap()
            .workspace_id;
        let ticket = admin
            .resume_workspace(ws, id(30), "pod-a".into())
            .await
            .unwrap();
        let acquire = |n| AcquireLease {
            workspace_id: ws,
            lease_id: LeaseId::from_uuid(id(n)),
            holder_generation: 1,
            ttl_ns: 10_000_000_000,
        };
        let client = |label: &str, request| {
            budgeted_kv_store(backend.clone()).with_client(Some(label.to_owned()), Some(request))
        };
        assert!(
            client("pod-b", id(30))
                .acquire_lease(acquire(31))
                .await
                .is_err()
        );
        assert!(admin.workspace_clients().await.unwrap().is_empty());
        let lease = client("pod-a", id(30))
            .acquire_lease(acquire(32))
            .await
            .unwrap();
        let visible = admin.workspace_clients().await.unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].client.as_deref(), Some("pod-a"));
        assert_eq!(visible[0].lease_id, lease.lease_id);
        assert_eq!(
            admin
                .resume_workspace(ws, ticket.request_id, ticket.client)
                .await
                .unwrap()
                .consumed_by,
            Some(lease.lease_id)
        );
        assert!(matches!(
            admin.resume_workspace(ws, id(33), "pod-b".into()).await,
            Err(WorkspaceError::Busy)
        ));
        backend.clock.store(lease.expires_at_ns, Ordering::SeqCst);
        assert!(admin.workspace_clients().await.unwrap().is_empty());
        assert!(
            client("pod-a", id(30))
                .acquire_lease(acquire(34))
                .await
                .is_err()
        );
        let late = admin
            .resume_workspace(ws, id(35), "pod-b".into())
            .await
            .unwrap();
        backend.clock.store(late.expires_at_ns, Ordering::SeqCst);
        assert!(
            client("pod-b", id(35))
                .acquire_lease(acquire(36))
                .await
                .is_err()
        );
        admin
            .resume_workspace(ws, id(37), "pod-b".into())
            .await
            .unwrap();
        let next = client("pod-b", id(37))
            .acquire_lease(acquire(38))
            .await
            .unwrap();
        assert_eq!(
            admin.workspace_clients().await.unwrap()[0].lease_id,
            next.lease_id
        );
        assert!(
            admin
                .release_lease(ReleaseLease {
                    lease_id: lease.lease_id,
                    holder_generation: lease.holder_generation,
                })
                .await
                .is_err()
        );
        assert_eq!(
            admin.workspace_clients().await.unwrap()[0].lease_id,
            next.lease_id
        );
    }
}
