//! Two machines, one workspace: owners, fences, side refs, and `take`.
//! Nothing is merged and nothing is lost.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tidepack_core::{ObjectId, RefName};
use tidepack_engine::{Engine, SideRef};
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{HiddenRef, OwnerChange, RemoteRef};
use tidepack_transport::{
    LocalRemote, OwnerReport, PullOutcome, PushOptions, PushReport, Remote, RemoteExpect,
    SyncError, SyncTarget, change_owner, list_remote_refs, pull, push,
};

use crate::support::{REMOTE, World, head, main_ref, snap, target, write};

fn side(name: &str) -> RefName {
    RefName::parse(name).unwrap()
}

async fn push_ref(world: &World, engine: &Engine, name: &RefName) -> Result<PushReport, SyncError> {
    push(
        engine.store(),
        world.remote(),
        &target(engine, name),
        PushOptions::default(),
    )
    .await
}

async fn owner(
    world: &World,
    engine: &Engine,
    change: OwnerChange,
    force: bool,
) -> Result<OwnerReport, SyncError> {
    owner_expect(world, engine, change, force, None).await
}

async fn owner_expect(
    world: &World,
    engine: &Engine,
    change: OwnerChange,
    force: bool,
    expect: Option<&tidepack_transport::RemoteExpect>,
) -> Result<OwnerReport, SyncError> {
    change_owner(
        engine.store(),
        world.remote().as_ref(),
        &target(engine, &main_ref()),
        change,
        force,
        expect,
    )
    .await
}

fn claim() -> OwnerChange {
    OwnerChange::Claim {
        lease_ms: DEFAULT_LEASE_MS,
    }
}

/// `main` as the remote stores it, read through the remote itself (a
/// bucket remote has no folder side to peek into).
async fn remote_main(world: &World) -> RemoteRef {
    let hidden = HiddenRef(tidepack_store::hidden_ref_name(
        &world.a.store().crypto().keys,
        &main_ref(),
    ));
    let remote = world.remote();
    remote.hello(world.repo_id()).await.unwrap();
    remote
        .list_refs()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.hidden == hidden)
        .unwrap()
}

/// The snapshot each ref on the remote points at, by name.
async fn remote_heads(world: &World, engine: &Engine) -> HashMap<String, ObjectId> {
    list_remote_refs(engine.store(), world.remote().as_ref(), REMOTE)
        .await
        .unwrap()
        .into_iter()
        .map(|listed| (listed.state.name.to_string(), listed.state.snapshot))
        .collect()
}

/// Snapshot `folder` onto `main` (or wherever the ownership rule sends
/// it), returning the id and the side ref it went to.
fn snap_main(engine: &Engine, folder: &std::path::Path) -> (ObjectId, Option<SideRef>) {
    use tidepack_engine::{Checkout, NoProgress, SnapMethod, SnapOptions, SnapOutcome};
    let checkout = Checkout {
        path: folder.to_path_buf(),
        ref_name: main_ref(),
        rules: tidepack_scan::ScanRules::default(),
    };
    let options = SnapOptions {
        message: "test".to_owned(),
        method: SnapMethod::Hook,
        sessions: None,
        allow_empty: true,
    };
    match engine.snap(&checkout, options, &NoProgress).unwrap() {
        SnapOutcome::Created { id, side_ref, .. } => (id, side_ref),
        other => panic!("expected a snapshot, got {other:?}"),
    }
}

fn first_parent(engine: &Engine, id: ObjectId) -> Option<ObjectId> {
    engine
        .store()
        .get_snapshot(&id)
        .unwrap()
        .parents
        .first()
        .copied()
}

/// WHEN the owner pushes THE SYSTEM SHALL renew its lease, by the
/// remote's clock, and keep it the owner.
#[tokio::test]
async fn owner_push_renews_lease() {
    let world = super::world();
    write(&world.ws, "a.txt", b"one");
    snap(&world.a, &world.ws);
    push_ref(&world, &world.a, &main_ref()).await.unwrap();
    let claimed = owner(
        &world,
        &world.a,
        OwnerChange::Claim { lease_ms: 60_000 },
        false,
    )
    .await
    .unwrap();
    assert_eq!(claimed.state.fence, 1);
    let before = remote_main(&world).await;
    assert_eq!(before.owner.as_deref(), Some(world.a.machine().id.as_str()));

    tokio::time::sleep(Duration::from_millis(20)).await;
    write(&world.ws, "a.txt", b"two");
    let second = snap(&world.a, &world.ws);
    let report = push_ref(&world, &world.a, &main_ref()).await.unwrap();
    assert_eq!(report.snapshot, Some(second));
    let after = remote_main(&world).await;
    assert_eq!((&after.owner, after.fence), (&before.owner, 1));
    assert!(
        after.lease_expires_ms > before.lease_expires_ms,
        "{after:?} vs {before:?}"
    );
}

/// WHEN a push carries a fence lower than the ref's THE SYSTEM SHALL
/// refuse it, leave the ref unchanged, and keep the snapshot under a side
/// ref, on the remote and here. Later snapshots and pushes reuse that one
/// side ref, and a pull doesn't make another for the same line.
#[tokio::test]
async fn fenced_push_goes_to_side_ref() {
    let world = super::world();
    let main = main_ref();
    let desk = world.machine("desk");
    let desk_ws = world.env.workspace("desk");
    write(&world.ws, "a.txt", b"one");
    snap(&world.a, &world.ws);
    push_ref(&world, &world.a, &main).await.unwrap();

    // desk takes the workspace and moves on.
    pull(desk.store(), world.remote().as_ref(), &target(&desk, &main))
        .await
        .unwrap();
    owner(&world, &desk, claim(), false).await.unwrap();
    write(&desk_ws, "a.txt", b"desk's work");
    let (desk_head, desk_side) = snap_main(&desk, &desk_ws);
    assert_eq!(desk_side, None, "the owner's snapshot moves main");
    push_ref(&world, &desk, &main).await.unwrap();

    // The laptop never heard: it snapshots onto main and pushes.
    write(&world.ws, "a.txt", b"stale laptop");
    let stale = snap(&world.a, &world.ws);
    let error = push_ref(&world, &world.a, &main).await.unwrap_err();
    match &error {
        SyncError::Fenced {
            name,
            owner_name,
            side_ref,
        } => {
            assert_eq!(name, "main");
            assert_eq!(owner_name.as_deref(), Some("desk"));
            assert_eq!(side_ref.as_deref(), Some("main@laptop-1"));
        }
        other => panic!("expected fenced, got {other:?}"),
    }
    let heads = remote_heads(&world, &world.a).await;
    assert_eq!(heads["main"], desk_head, "the remote main moved");
    assert_eq!(heads["main@laptop-1"], stale);
    assert_eq!(head(&world.a, &side("main@laptop-1")), Some(stale));

    // repeated_snaps_reuse_active_side_ref: the laptop's main now shows
    // desk as owner, so its snapshots go to the same side ref, and so do
    // its pushes.
    write(&world.ws, "a.txt", b"stale laptop, later");
    let (later, later_side) = snap_main(&world.a, &world.ws);
    assert_eq!(
        later_side.map(|side| (side.name, side.owner_name)),
        Some((side("main@laptop-1"), Some("desk".to_owned())))
    );
    assert_eq!(first_parent(&world.a, later), Some(stale));
    assert_eq!(head(&world.a, &main), Some(stale));
    push_ref(&world, &world.a, &side("main@laptop-1"))
        .await
        .unwrap();
    assert!(matches!(
        push_ref(&world, &world.a, &main).await,
        Err(SyncError::Fenced { .. })
    ));
    let heads = remote_heads(&world, &world.a).await;
    assert_eq!(heads.len(), 2, "{heads:?}");
    assert_eq!(heads["main@laptop-1"], later);

    // A pull brings desk's main and keeps the laptop's line where it is.
    let pulled = pull(
        world.a.store(),
        world.remote().as_ref(),
        &target(&world.a, &main),
    )
    .await
    .unwrap();
    assert_eq!(
        pulled.outcome,
        PullOutcome::Diverged {
            side_ref: side("main@laptop-1"),
            local: stale
        }
    );
    assert_eq!(head(&world.a, &main), Some(desk_head));
    assert_eq!(head(&world.a, &side("main@laptop-2")), None);
}

/// WHEN a machine snapshots a workspace it handed off THE SYSTEM SHALL
/// save the snapshot under its side ref and say so; once it owns the ref
/// again, snapshots move the ref.
#[tokio::test]
async fn local_snap_rules() {
    let world = super::world();
    let main = main_ref();
    write(&world.ws, "a.txt", b"one");
    let first = snap(&world.a, &world.ws);
    push_ref(&world, &world.a, &main).await.unwrap();

    // local_snap_after_release_goes_to_side_ref
    let released = owner(&world, &world.a, OwnerChange::Release, false)
        .await
        .unwrap();
    assert_eq!((released.state.fence, released.state.owner), (1, None));
    write(&world.ws, "a.txt", b"after handoff");
    let (kept, side_ref) = snap_main(&world.a, &world.ws);
    assert_eq!(
        side_ref,
        Some(SideRef {
            name: side("main@laptop-1"),
            owner_name: None
        })
    );
    assert_eq!(head(&world.a, &main), Some(first));
    assert_eq!(first_parent(&world.a, kept), Some(first));
    // The snapshot stayed off main, so main has nothing to push.
    let remote_before = remote_main(&world).await;
    assert!(matches!(
        push_ref(&world, &world.a, &main).await,
        Ok(PushReport {
            up_to_date: true,
            ..
        })
    ));
    assert_eq!(remote_main(&world).await, remote_before);

    // local_snap_as_owner_moves_ref: after taking it back, snapshots
    // move main again, and the side ref is no longer active.
    owner(&world, &world.a, claim(), false).await.unwrap();
    write(&world.ws, "a.txt", b"owner again");
    let (owned, side_ref) = snap_main(&world.a, &world.ws);
    assert_eq!(side_ref, None);
    assert_eq!(head(&world.a, &main), Some(owned));
    assert_eq!(head(&world.a, &side("main@laptop-1")), Some(kept));
    push_ref(&world, &world.a, &main).await.unwrap();

    // Taken from it again: a push of a head the remote already has keeps
    // nothing new, says so, and makes no side ref.
    let desk = world.machine("desk");
    let desk_ws = world.env.workspace("desk");
    pull(desk.store(), world.remote().as_ref(), &target(&desk, &main))
        .await
        .unwrap();
    owner(&world, &desk, claim(), true).await.unwrap();
    write(&desk_ws, "a.txt", b"desk");
    snap_main(&desk, &desk_ws);
    push_ref(&world, &desk, &main).await.unwrap();
    match push_ref(&world, &world.a, &main).await {
        Err(SyncError::Fenced {
            owner_name,
            side_ref: None,
            ..
        }) => assert_eq!(owner_name.as_deref(), Some("desk")),
        other => panic!("expected fenced without a side ref, got {other:?}"),
    }
    let heads = remote_heads(&world, &world.a).await;
    assert_eq!(heads.keys().collect::<Vec<_>>(), ["main"]);
}

/// `take`: free when nobody owns the ref or the lease ran out (by the
/// remote's clock); from a live owner only with `force`, naming it.
#[tokio::test]
async fn take_table() {
    let world = super::world();
    let desk = world.machine("desk");
    write(&world.ws, "a.txt", b"one");
    snap(&world.a, &world.ws);
    push_ref(&world, &world.a, &main_ref()).await.unwrap();

    // take_unowned
    let taken = owner(&world, &world.a, claim(), false).await.unwrap();
    assert_eq!(taken.previous_owner_name, None);
    assert_eq!(taken.state.owner_name.as_deref(), Some("laptop"));

    // take_live_owner_needs_force
    match owner(&world, &desk, claim(), false).await {
        Err(SyncError::OwnedElsewhere {
            name,
            owner_name,
            until_ms,
        }) => {
            assert_eq!(
                (name.as_str(), owner_name.as_deref()),
                ("main", Some("laptop"))
            );
            assert_eq!(until_ms, remote_main(&world).await.lease_expires_ms);
        }
        other => panic!("expected owned elsewhere, got {other:?}"),
    }
    let forced = owner(&world, &desk, claim(), true).await.unwrap();
    assert_eq!(forced.previous_owner_name.as_deref(), Some("laptop"));
    assert_eq!(forced.state.fence, 2);

    // take_expired_lease
    owner(&world, &desk, OwnerChange::Claim { lease_ms: 1 }, false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let expired = owner(&world, &world.a, claim(), false).await.unwrap();
    assert_eq!(expired.previous_owner_name.as_deref(), Some("desk"));
    assert_eq!(remote_main(&world).await.fence, 4);

    // claim_expected_state_match: the reviewed tuple still matches.
    let before = remote_main(&world).await;
    let expect = RemoteExpect::At {
        version: before.version,
        fence: before.fence,
        snapshot: head(&world.a, &main_ref()).unwrap(),
        owner: before.owner.clone(),
    };
    let claimed = owner_expect(&world, &desk, claim(), true, Some(&expect))
        .await
        .unwrap();
    assert_eq!(claimed.state.fence, before.fence + 1);
    assert_eq!(claimed.state.version, before.version + 1);

    // claim_expected_state_moved: the same expectation after the ref
    // advanced is refused, and the winning ref keeps its fence.
    let refused = owner_expect(&world, &world.a, claim(), true, Some(&expect)).await;
    assert!(
        matches!(refused, Err(SyncError::RemoteMoved { .. })),
        "{refused:?}"
    );
    assert_eq!(remote_main(&world).await.fence, before.fence + 1);

    // A fresh expectation against the current tuple claims again.
    let now = remote_main(&world).await;
    let fresh = RemoteExpect::At {
        version: now.version,
        fence: now.fence,
        snapshot: head(&world.a, &main_ref()).unwrap(),
        owner: now.owner.clone(),
    };
    let reclaimed = owner_expect(&world, &world.a, claim(), true, Some(&fresh))
        .await
        .unwrap();
    assert_eq!(reclaimed.state.fence, now.fence + 1);
}

/// IF a machine whose own store is another machine's remote also syncs
/// the ref with a second remote THEN its store SHALL never lower the
/// ref's fence, nor change its owner without raising it: either would
/// read as a rollback, or pass unnoticed, on the first machine.
#[tokio::test]
async fn second_remote_never_lowers_a_fence() {
    let world = super::world();
    let main = main_ref();
    let desk = world.machine("desk");
    // The desk's own store, as the laptop reaches it.
    let desk_remote: Arc<dyn Remote> = Arc::new(LocalRemote::new(
        world.env.root.path().join("desk"),
        Some(desk.machine().id.clone()),
    ));
    let via_desk = SyncTarget {
        remote_name: "ssh://desk",
        ..target(&world.a, &main)
    };
    let on_desk = async |change| {
        change_owner(
            world.a.store(),
            desk_remote.as_ref(),
            &via_desk,
            change,
            false,
            None,
        )
        .await
    };
    let desk_main = || {
        let store = desk.store();
        let state = store.db().read_ref(&main, store.crypto()).unwrap().unwrap();
        (state.owner_name, state.fence)
    };
    write(&world.ws, "a.txt", b"one");
    snap(&world.a, &world.ws);
    push(
        world.a.store(),
        desk_remote.clone(),
        &via_desk,
        PushOptions::default(),
    )
    .await
    .unwrap();
    on_desk(claim()).await.unwrap();
    on_desk(OwnerChange::Release).await.unwrap();
    on_desk(claim()).await.unwrap();
    assert_eq!(desk_main(), (Some("laptop".to_owned()), 3));

    // never_handed_off: the second remote has no owner to report.
    push_ref(&world, &world.a, &main).await.unwrap();
    let from_second = async || {
        pull(desk.store(), world.remote().as_ref(), &target(&desk, &main))
            .await
            .unwrap()
    };
    from_second().await;
    assert_eq!(desk_main(), (Some("laptop".to_owned()), 3));

    // same_owner_lower_fence, then new_owner_lower_fence.
    owner(&world, &world.a, claim(), false).await.unwrap();
    from_second().await;
    assert_eq!(desk_main(), (Some("laptop".to_owned()), 3));
    owner(&world, &world.a, OwnerChange::Release, false)
        .await
        .unwrap();
    from_second().await;
    assert_eq!(desk_main(), (None, 4));
    owner(&world, &desk, claim(), false).await.unwrap();
    assert_eq!(desk_main(), (Some("desk".to_owned()), 5));

    // The laptop is told the ref moved on, not that the desk tampered.
    let refused = on_desk(OwnerChange::Release).await;
    assert!(
        matches!(&refused, Err(SyncError::Fenced { owner_name, .. }) if owner_name.as_deref() == Some("desk")),
        "{refused:?}"
    );
}

/// One thing that happened to the remote's `main`, at the version the
/// remote gave it.
#[derive(Debug, Clone)]
enum Event {
    Pushed { by: String, snapshot: ObjectId },
    Claimed { by: String },
    Released,
}

/// What one machine made, and what it did to `main`.
type MachineRun = (Vec<ObjectId>, Vec<(u64, Event)>, usize);

/// WHILE two machines push, hand off and claim in any interleaving THE
/// SYSTEM SHALL NOT lose any snapshot, and `main` only ever moves by a
/// push from the machine that owned it then.
#[test]
#[ignore = "slow concurrent ownership test"]
fn two_pushers_never_lose_snapshots() {
    const ROUNDS: u64 = 25;
    let world = super::world();
    let desk = world.machine("desk");
    let desk_ws = world.env.workspace("desk");
    let main = main_ref();
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    write(&world.ws, "seed.txt", b"seed");
    snap(&world.a, &world.ws);
    runtime()
        .block_on(push_ref(&world, &world.a, &main))
        .unwrap();

    let machines = [(&world.a, world.ws.clone(), 1u64), (&desk, desk_ws, 2u64)];
    let results: Vec<MachineRun> = std::thread::scope(|scope| {
        let handles: Vec<_> = machines
            .iter()
            .map(|(engine, folder, seed)| {
                let world = &world;
                let main = &main;
                scope.spawn(move || {
                    let runtime = runtime();
                    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
                    let mut next = move || {
                        state ^= state << 13;
                        state ^= state >> 7;
                        state ^= state << 17;
                        state
                    };
                    let me = engine.machine().name.clone();
                    let mut created = Vec::new();
                    let mut events = Vec::new();
                    let mut fenced = 0usize;
                    for round in 0..ROUNDS {
                        write(folder, "work.txt", format!("{me} {round}").as_bytes());
                        created.push(snap_main(engine, folder).0);
                        std::thread::sleep(Duration::from_millis(next() % 5));
                        runtime.block_on(async {
                            match next() % 6 {
                                0 => {
                                    if let Ok(report) = owner(world, engine, claim(), true).await {
                                        events.push((
                                            report.state.version,
                                            Event::Claimed { by: me.clone() },
                                        ));
                                    }
                                }
                                1 => {
                                    if let Ok(report) =
                                        owner(world, engine, OwnerChange::Release, false).await
                                    {
                                        events.push((report.state.version, Event::Released));
                                    }
                                }
                                _ => {}
                            }
                            match push_ref(world, engine, main).await {
                                Ok(report) if !report.up_to_date => events.push((
                                    report.version,
                                    Event::Pushed {
                                        by: me.clone(),
                                        snapshot: report.snapshot.unwrap(),
                                    },
                                )),
                                Ok(_) => {}
                                Err(SyncError::Fenced { .. }) => fenced += 1,
                                Err(SyncError::Diverged { .. } | SyncError::Conflict { .. }) => {
                                    pull(
                                        engine.store(),
                                        world.remote().as_ref(),
                                        &target(engine, main),
                                    )
                                    .await
                                    .unwrap();
                                }
                                Err(other) => panic!("{me}: {other:?}"),
                            }
                        });
                    }
                    // Settle: everything this machine holds goes to the
                    // remote, main if it may, side refs always.
                    runtime.block_on(async {
                        for _ in 0..5 {
                            match push_ref(world, engine, main).await {
                                Ok(report) if !report.up_to_date => events.push((
                                    report.version,
                                    Event::Pushed {
                                        by: me.clone(),
                                        snapshot: report.snapshot.unwrap(),
                                    },
                                )),
                                Ok(_) | Err(SyncError::Fenced { .. }) => break,
                                Err(SyncError::Diverged { .. } | SyncError::Conflict { .. }) => {
                                    pull(
                                        engine.store(),
                                        world.remote().as_ref(),
                                        &target(engine, main),
                                    )
                                    .await
                                    .unwrap();
                                }
                                Err(other) => panic!("{me}: {other:?}"),
                            }
                        }
                        let store = engine.store();
                        let refs = store.db().list_refs(store.crypto()).unwrap();
                        for state in refs {
                            if state.name.is_side() {
                                push_ref(world, engine, &state.name).await.unwrap();
                            }
                        }
                    });
                    (created, events, fenced)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });

    // Every snapshot either machine made is reachable from a ref on the
    // remote: fetch every ref into a third machine and walk them.
    let check = world.machine("check");
    let mut reachable = HashSet::new();
    runtime().block_on(async {
        let refs = list_remote_refs(world.a.store(), world.remote().as_ref(), REMOTE)
            .await
            .unwrap();
        for listed in refs {
            pull(
                check.store(),
                world.remote().as_ref(),
                &target(&check, &listed.state.name),
            )
            .await
            .unwrap();
            let mut next = Some(listed.state.snapshot);
            while let Some(id) = next {
                if !reachable.insert(id) {
                    break;
                }
                next = first_parent(&check, id);
            }
        }
    });
    let mut lost: Vec<ObjectId> = Vec::new();
    for (created, ..) in &results {
        lost.extend(created.iter().filter(|id| !reachable.contains(id)));
    }
    assert!(lost.is_empty(), "lost {} snapshots: {lost:?}", lost.len());

    // In the remote's own order, every push that moved main came from the
    // machine that owned it then (or before anyone ever claimed it).
    // The run must have handed off, claimed and fenced, or it shows nothing.
    let fenced: usize = results.iter().map(|(.., fenced)| fenced).sum();
    let mut events: Vec<(u64, Event)> = results
        .into_iter()
        .flat_map(|(_, events, _)| events)
        .collect();
    let count = |kind: fn(&Event) -> bool| events.iter().filter(|(_, event)| kind(event)).count();
    let (claims, releases, pushes) = (
        count(|event| matches!(event, Event::Claimed { .. })),
        count(|event| matches!(event, Event::Released)),
        count(|event| matches!(event, Event::Pushed { .. })),
    );
    eprintln!("{claims} claims, {releases} releases, {pushes} pushes, {fenced} fenced pushes");
    assert!(
        claims > 0 && releases > 0 && pushes > 0 && fenced > 0,
        "{claims} claims, {releases} releases, {pushes} pushes, {fenced} fenced"
    );
    events.sort_by_key(|(version, _)| *version);
    assert!(
        events.windows(2).all(|pair| pair[0].0 < pair[1].0),
        "two changes at one version: {events:?}"
    );
    let mut owner_now: Option<Option<String>> = None;
    for (version, event) in &events {
        match event {
            Event::Claimed { by } => owner_now = Some(Some(by.clone())),
            Event::Released => owner_now = Some(None),
            Event::Pushed { by, snapshot } => {
                if let Some(owner_now) = &owner_now {
                    assert_eq!(
                        owner_now.as_deref(),
                        Some(by.as_str()),
                        "version {version}: {by} moved main to {snapshot} without owning it"
                    );
                }
            }
        }
    }
}
