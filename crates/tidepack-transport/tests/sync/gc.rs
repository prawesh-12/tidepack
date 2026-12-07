//! Client-driven gc on remotes, over every transport: the client
//! marks from its key, the remote enforces grace and leases itself.

use std::time::Duration;

use tidepack_core::Entry;
use tidepack_store::gc::RetentionPolicy;
use tidepack_transport::{gc_remote, pull, push};

use crate::support::{Transport, World, main_ref, snap, target, write};

fn keep_last_one() -> RetentionPolicy {
    RetentionPolicy {
        keep_last: 1,
        keep_hourly: 0,
        keep_daily: 0,
    }
}

async fn push_three(world: &World) -> Vec<tidepack_core::ObjectId> {
    let mut ids = Vec::new();
    for n in 0..3 {
        write(&world.ws, "a.txt", format!("version {n}\n").as_bytes());
        ids.push(snap(&world.a, &world.ws));
        push(
            world.a.store(),
            world.remote(),
            &target(&world.a, &main_ref()),
            Default::default(),
        )
        .await
        .unwrap();
    }
    ids
}

/// WHEN a key holder drives gc on a remote THE SYSTEM SHALL delete the
/// packs retention made dead, and every kept snapshot shall still pull
/// and read back complete.
#[tokio::test]
async fn remote_gc_client_driven() {
    for transport in [Transport::InProcess, Transport::Wire, Transport::S3] {
        let world = World::over(transport);
        let ids = push_three(&world).await;
        let remote = world.remote();
        // First run marks; the second run's fresh mark sweeps.
        let _first = gc_remote(
            world.a.store(),
            remote.as_ref(),
            &target(&world.a, &main_ref()),
            &keep_last_one(),
            0,
            false,
        )
        .await
        .unwrap();
        // SSH/file sweeps delete on the second run; S3 tombstones
        // first and deletes on the third. Keep running until packs go.
        let mut report = gc_remote(
            world.a.store(),
            remote.as_ref(),
            &target(&world.a, &main_ref()),
            &keep_last_one(),
            0,
            false,
        )
        .await
        .unwrap();
        for _ in 0..3 {
            if !report.deleted.is_empty() {
                break;
            }
            report = gc_remote(
                world.a.store(),
                remote.as_ref(),
                &target(&world.a, &main_ref()),
                &keep_last_one(),
                0,
                false,
            )
            .await
            .unwrap();
        }
        assert!(!report.deleted.is_empty(), "{transport:?}: {report:?}");
        assert!(report.bytes_freed > 0, "{transport:?}");

        // The kept head still pulls into a fresh machine and reads back.
        let check = world.machine("check");
        pull(
            check.store(),
            world.remote().as_ref(),
            &target(&check, &main_ref()),
        )
        .await
        .unwrap();
        let snapshot = check.store().get_snapshot(&ids[2]).unwrap();
        let tree = check.store().get_tree(&snapshot.root).unwrap();
        let file = tree
            .entries()
            .iter()
            .find(|entry| matches!(entry, Entry::File { name, .. } if name == b"a.txt"))
            .unwrap();
        let Entry::File { chunks, .. } = file else {
            panic!("a.txt is a file")
        };
        let content: Vec<u8> = chunks
            .iter()
            .flat_map(|chunk| check.store().get(chunk).unwrap())
            .collect();
        assert_eq!(content, b"version 2\n", "{transport:?}");
    }
}

/// WHEN a client asks a remote to sweep before the grace period, or
/// while an older upload lease is active, THE SYSTEM SHALL keep the
/// packs. The remote decides by its own clock.
#[tokio::test]
async fn remote_gc_server_enforces_grace() {
    for transport in [Transport::InProcess, Transport::Wire, Transport::S3] {
        let world = World::over(transport);
        push_three(&world).await;
        let remote = world.remote();
        remote.hello(world.repo_id()).await.unwrap();
        let lease = remote
            .acquire_upload_lease(Duration::from_secs(3600))
            .await
            .unwrap();
        let page = remote.list_packs(None).await.unwrap();
        let packs: Vec<_> = page.packs.iter().map(|info| info.id).collect();
        assert!(!packs.is_empty(), "{transport:?}");
        remote.gc_mark(&packs).await.unwrap();
        // Inside the grace period: nothing goes, whatever the lease.
        let (deleted, kept) = remote.gc_sweep(&packs, 24 * 3600 * 1000).await.unwrap();
        assert!(deleted.is_empty(), "{transport:?}: {deleted:?}");
        assert!(
            kept.iter().all(|(_, why)| why == "grace"),
            "{transport:?}: {kept:?}"
        );
        // Grace waived, but the lease predates the marks.
        let (deleted, kept) = remote.gc_sweep(&packs, 0).await.unwrap();
        assert!(deleted.is_empty(), "{transport:?}: {deleted:?}");
        assert!(
            kept.iter().all(|(_, why)| why == "lease"),
            "{transport:?}: {kept:?}"
        );
        // Lease released: the sweep proceeds. On S3 the first pass
        // only tombstones (likes are kept with that reason); the
        // second deletes.
        remote.release_lease(lease).await.unwrap();
        let (deleted, kept) = remote.gc_sweep(&packs, 0).await.unwrap();
        if transport == Transport::S3 {
            assert!(deleted.is_empty(), "{transport:?}: {deleted:?}");
            assert!(
                kept.iter().all(|(_, why)| why == "tombstoned"),
                "{transport:?}: {kept:?}"
            );
            let (deleted, _kept) = remote.gc_sweep(&packs, 0).await.unwrap();
            assert_eq!(deleted.len(), packs.len(), "{transport:?}");
        } else {
            assert_eq!(deleted.len(), packs.len(), "{transport:?}");
        }
    }
}
