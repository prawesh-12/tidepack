//! What a sync decides without asking a remote: which packs go whole,
//! and which snapshots descend from which.

use tidepack_core::{ObjectId, ObjectKind, RefName};
use tidepack_store::PackEntry;
use tidepack_transport::is_ancestor;
use tidepack_transport::plan::{PackChoice, choose};

use crate::support::{World, snap, snap_ref, write};

#[test]
fn plan_whole_pack_threshold() {
    let entry = |n: u8, stored_len: u32| PackEntry {
        id: ObjectId::from_bytes([n; 32]),
        kind: ObjectKind::Chunk,
        offset: 8,
        stored_len,
    };
    let pack = [entry(1, 500), entry(2, 300), entry(3, 200)];
    let many_small: Vec<PackEntry> = (10..60).map(|n| entry(n, 10)).collect();
    let mut big_and_small = many_small.clone();
    big_and_small.push(entry(9, 4_000_000));
    for (name, entries, missing, whole) in [
        (
            "exactly half the bytes",
            &pack[..],
            vec![entry(1, 500)],
            true,
        ),
        (
            "just under half",
            &pack[..],
            vec![entry(2, 300), entry(3, 200 - 1)],
            false,
        ),
        ("all of it", &pack[..], pack.to_vec(), true),
        // Bytes, not entries: one big chunk outweighs fifty small ones…
        (
            "one big chunk",
            &big_and_small[..],
            vec![entry(9, 4_000_000)],
            true,
        ),
        // …and fifty small ones don't make a pack worth sending whole.
        (
            "many small chunks",
            &big_and_small[..],
            many_small.clone(),
            false,
        ),
    ] {
        let choice = choose(entries, &missing);
        assert_eq!(choice == PackChoice::Whole, whole, "{name}: {choice:?}");
    }
}

#[test]
fn ancestor_cases() {
    let world = World::new();
    let store = world.a.store();
    write(&world.ws, "a.txt", b"1");
    let s1 = snap(&world.a, &world.ws);
    write(&world.ws, "a.txt", b"2");
    snap(&world.a, &world.ws);
    write(&world.ws, "a.txt", b"3");
    let s3 = snap(&world.a, &world.ws);
    let elsewhere = snap_ref(
        &world.a,
        &world.env.workspace("other"),
        &RefName::parse("other").unwrap(),
    );
    for (name, ancestor, head, expected) in [
        ("equal", s3, s3, true),
        ("ancestor", s1, s3, true),
        ("descendant", s3, s1, false),
        ("unknown", ObjectId::from_bytes([7; 32]), s3, false),
        ("diverged", elsewhere, s3, false),
    ] {
        assert_eq!(
            is_ancestor(store, ancestor, head).unwrap(),
            expected,
            "{name}"
        );
    }
}
