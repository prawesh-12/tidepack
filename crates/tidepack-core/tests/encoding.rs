#![expect(
    clippy::unwrap_used,
    reason = "test fixtures may panic when they are malformed"
)]

use proptest::prelude::*;
use tidepack_core::{
    CaptureMethod, Decode, DecodeError, Encode, Entry, IdKey, ObjectId, ObjectKind, RefName,
    RefNameError, Snapshot, SnapshotSelector, Tree, TreeBuilder,
};

fn key() -> IdKey {
    IdKey::from_bytes([0x42; 32])
}

fn id(byte: u8) -> ObjectId {
    ObjectId::from_bytes([byte; 32])
}

fn valid_name() -> impl Strategy<Value = Vec<u8>> {
    "[A-Za-z0-9._ -]{1,20}"
        .prop_map(|text| text.into_bytes())
        .prop_filter("a valid path component", |name| {
            name.as_slice() != b"." && name.as_slice() != b".."
        })
}

#[derive(Debug, Clone)]
enum Payload {
    File {
        perm: u32,
        mtime_sec: i64,
        mtime_nsec: u32,
        size: u64,
        chunks: Vec<ObjectId>,
    },
    Symlink {
        target: Vec<u8>,
    },
    Dir {
        perm: u32,
        tree: ObjectId,
    },
}

impl Payload {
    fn into_entry(self, name: Vec<u8>) -> Entry {
        match self {
            Self::File {
                perm,
                mtime_sec,
                mtime_nsec,
                size,
                chunks,
            } => Entry::File {
                name,
                perm,
                mtime_sec,
                mtime_nsec,
                size,
                chunks,
            },
            Self::Symlink { target } => Entry::Symlink { name, target },
            Self::Dir { perm, tree } => Entry::Dir { name, perm, tree },
        }
    }
}

fn arb_id() -> impl Strategy<Value = ObjectId> {
    proptest::array::uniform32(any::<u8>()).prop_map(ObjectId::from_bytes)
}

fn payload() -> impl Strategy<Value = Payload> {
    prop_oneof![
        (
            0u32..=0o777,
            any::<i64>(),
            0u32..1_000_000_000,
            any::<u64>(),
            prop::collection::vec(arb_id(), 0..=3),
        )
            .prop_map(|(perm, mtime_sec, mtime_nsec, size, chunks)| {
                Payload::File {
                    perm,
                    mtime_sec,
                    mtime_nsec,
                    size,
                    chunks,
                }
            }),
        prop::collection::vec(any::<u8>(), 1..=64).prop_map(|target| Payload::Symlink { target }),
        (0u32..=0o777, arb_id()).prop_map(|(perm, tree)| Payload::Dir { perm, tree }),
    ]
}

fn arb_tree() -> impl Strategy<Value = Tree> {
    proptest::collection::btree_map(valid_name(), payload(), 0..=8).prop_map(|entries| {
        let mut builder = TreeBuilder::new();
        for (name, payload) in entries {
            builder.add(payload.into_entry(name)).unwrap();
        }
        builder.build().unwrap()
    })
}

fn arb_snapshot() -> impl Strategy<Value = Snapshot> {
    (
        arb_id(),
        prop::collection::vec(arb_id(), 0..=8),
        any::<u64>(),
        1u8..=4,
        "[a-z0-9-]{1,36}",
        "[A-Za-z0-9-]{0,32}",
        "[ -~]{0,80}",
        prop::collection::vec(any::<u8>(), 0..=64),
        prop::option::of(arb_id()),
        "[ -~]{0,32}",
    )
        .prop_map(
            |(
                root,
                parents,
                created_at_ms,
                method,
                machine_id,
                machine_name,
                message,
                workspace_path,
                sessions,
                tool_version,
            )| Snapshot {
                root,
                parents,
                created_at_ms,
                method: CaptureMethod::try_from(method).unwrap(),
                machine_id,
                machine_name,
                message,
                workspace_path,
                sessions,
                tool_version,
            },
        )
}

proptest! {
    #[test]
    fn tree_roundtrip(tree in arb_tree()) {
        let bytes = tree.encode();
        prop_assert_eq!(Tree::decode(&bytes).unwrap(), tree);
    }

    #[test]
    fn snapshot_roundtrip(snapshot in arb_snapshot()) {
        let bytes = snapshot.encode();
        prop_assert_eq!(Snapshot::decode(&bytes).unwrap(), snapshot);
    }

    #[test]
    fn reader_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..=512)) {
        let _ = Tree::decode(&bytes);
        let _ = Snapshot::decode(&bytes);
        let _ = ObjectKind::try_from(bytes.first().copied().unwrap_or(0));
        let text = String::from_utf8_lossy(&bytes);
        let _ = RefName::parse(&text);
        let _ = SnapshotSelector::parse(&text);
    }
}

#[test]
fn empty_tree_bytes() {
    let empty = TreeBuilder::new().build().unwrap();
    assert_eq!(empty.encode(), b"TPT1\0\0\0\0");
}

#[test]
fn empty_tree_id() {
    let empty = TreeBuilder::new().build().unwrap();
    let first = empty.id(&key()).to_string();
    let other = empty.id(&IdKey::from_bytes([0x24; 32])).to_string();
    assert_ne!(first, other, "ids are keyed");
    insta::assert_snapshot!(first, @"fdcff86ae41b9bb92b4c3de28d1269de5f3b5a258c5b8b614e4853c16b9996a0");
}

#[test]
fn snapshot_golden() {
    let snapshot = Snapshot {
        root: id(0x01),
        parents: vec![id(0x02), id(0x03)],
        created_at_ms: 1_700_000_000_000,
        method: CaptureMethod::Hook,
        machine_id: "00000000-0000-4000-8000-000000000001".to_owned(),
        machine_name: "laptop".to_owned(),
        message: "first snapshot".to_owned(),
        workspace_path: b"/home/dev/shop".to_vec(),
        sessions: Some(id(0x04)),
        tool_version: "tidepack 0.1.0".to_owned(),
    };
    insta::assert_snapshot!(hex::encode(snapshot.encode()), @"54505331010101010101010101010101010101010101010101010101010101010101010102020202020202020202020202020202020202020202020202020202020202020203030303030303030303030303030303030303030303030303030303030303030068e5cf8b01000001240030303030303030302d303030302d343030302d383030302d30303030303030303030303106006c6170746f700e000000666972737420736e617073686f740e0000002f686f6d652f6465762f73686f700104040404040404040404040404040404040404040404040404040404040404040e00746964657061636b20302e312e30");
}

#[test]
fn id_hex_roundtrip() {
    let value = ObjectId::from_bytes([0xab; 32]);
    let hex = value.to_string();
    assert_eq!(hex.len(), 64);
    assert_eq!(hex.parse::<ObjectId>().unwrap(), value);
    assert_eq!(value.short(), "abababababab");
    assert_eq!(value.short().len(), 12);

    for bad in [
        "",
        "abc",
        &"ab".repeat(31),
        &"ab".repeat(33),
        &"zz".repeat(32),
    ] {
        assert!(bad.parse::<ObjectId>().is_err(), "{bad:?} accepted");
    }
}

#[test]
fn tree_builder_sorts_by_bytes() {
    let mut builder = TreeBuilder::new();
    for name in [
        b"a".as_slice(),
        b"B".as_slice(),
        "\u{e9}".as_bytes(),
        "e\u{301}".as_bytes(),
    ] {
        builder
            .add(Entry::Dir {
                name: name.to_vec(),
                perm: 0o755,
                tree: id(0),
            })
            .unwrap();
    }
    let tree = builder.build().unwrap();
    let names: Vec<&[u8]> = tree.entries().iter().map(Entry::name).collect();
    assert_eq!(
        names,
        vec![
            b"B".as_slice(),
            b"a".as_slice(),
            "e\u{301}".as_bytes(),
            "\u{e9}".as_bytes()
        ],
        "0x42 < 0x61, and NFD (0x65) sorts before NFC (0xc3)"
    );
}

#[test]
fn tree_builder_rejects_bad_names() {
    for name in [
        b"".to_vec(),
        b".".to_vec(),
        b"..".to_vec(),
        b"a/b".to_vec(),
        b"a\0b".to_vec(),
        vec![b'x'; 256],
    ] {
        let mut builder = TreeBuilder::new();
        let result = builder.add(Entry::Dir {
            name: name.clone(),
            perm: 0o755,
            tree: id(0),
        });
        assert_eq!(result, Err(DecodeError::InvalidName), "{name:?} accepted");
    }
}

#[test]
fn ref_name_rules() {
    for valid in [
        "main",
        "fork/try-redis",
        "feature/one_two",
        "a",
        &"a".repeat(100),
        "main@laptop-1",
        "fork/try@dev-box-2-12",
    ] {
        assert!(RefName::parse(valid).is_ok(), "{valid:?} rejected");
    }
    for invalid in [
        "",
        "Main",
        "../main",
        "a//b",
        "main/",
        "main.lock",
        "-main",
        "main@laptop",
        "main@laptop-0",
        "main@laptop-01",
        "main@-1",
        "main@lap--top-1",
        "main@laptop-1@x-2",
        "@laptop-1",
        "main@Laptop-1",
        &"a".repeat(101),
    ] {
        assert!(RefName::parse(invalid).is_err(), "{invalid:?} accepted");
    }
    assert_eq!(
        RefName::parse("main.lock").unwrap_err(),
        RefNameError::LockSuffix
    );

    // Side refs: the machine name is reduced to what a ref may hold, and
    // the result always parses back to itself.
    let main = RefName::parse("main").unwrap();
    for (machine, n, expected) in [
        ("laptop", 1, "main@laptop-1"),
        ("Dev Box.local", 3, "main@dev-box-local-3"),
        ("--", 1, "main@machine-1"),
        ("ünïcode-🙂", 2, "main@n-code-2"),
        (&"x".repeat(80), 1, &format!("main@{}-1", "x".repeat(32))),
    ] {
        let side = main.side(machine, n);
        assert_eq!(side.as_str(), expected);
        assert_eq!(RefName::parse(side.as_str()).unwrap(), side);
        assert!(side.is_side());
        assert_eq!(side.base(), "main");
    }
    assert_eq!(
        main.side("laptop", 1).side("desk", 2).as_str(),
        "main@desk-2"
    );
}

#[test]
fn selector_parse_table() {
    assert_eq!(
        SnapshotSelector::parse("@").unwrap(),
        SnapshotSelector::Current { first_parents: 0 }
    );
    assert_eq!(
        SnapshotSelector::parse("@-3").unwrap(),
        SnapshotSelector::Current { first_parents: 3 }
    );
    assert_eq!(
        SnapshotSelector::parse("main").unwrap(),
        SnapshotSelector::Ref {
            name: RefName::parse("main").unwrap(),
            first_parents: 0
        }
    );
    assert_eq!(
        SnapshotSelector::parse("fork/try@-2").unwrap(),
        SnapshotSelector::Ref {
            name: RefName::parse("fork/try").unwrap(),
            first_parents: 2
        }
    );
    assert_eq!(
        SnapshotSelector::parse("main@laptop-1@-2").unwrap(),
        SnapshotSelector::Ref {
            name: RefName::parse("main@laptop-1").unwrap(),
            first_parents: 2
        }
    );
    assert_eq!(
        SnapshotSelector::parse("abcdef").unwrap(),
        SnapshotSelector::IdPrefix("abcdef".to_owned())
    );

    for bad in ["@-", "@-x", "main@-", "main@-x", "UPPER", "main//x"] {
        assert!(SnapshotSelector::parse(bad).is_err(), "{bad:?} accepted");
    }
}

#[test]
fn decode_rejects_bad_inputs() {
    fn dir_entry(name: &[u8]) -> Vec<u8> {
        dir_entry_with_perm(name, 0o755)
    }
    fn dir_entry_with_perm(name: &[u8], perm: u32) -> Vec<u8> {
        let mut bytes = vec![3];
        bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(&perm.to_le_bytes());
        bytes.extend_from_slice(&[0x33; 32]);
        bytes
    }
    fn tree(entries: &[u8], count: u32) -> Vec<u8> {
        let mut bytes = b"TPT1".to_vec();
        bytes.extend_from_slice(&count.to_le_bytes());
        bytes.extend_from_slice(entries);
        bytes
    }

    let sorted = [dir_entry(b"a"), dir_entry(b"b")].concat();
    assert!(Tree::decode(&tree(&sorted, 2)).is_ok());

    let unsorted = [dir_entry(b"b"), dir_entry(b"a")].concat();
    assert_eq!(
        Tree::decode(&tree(&unsorted, 2)),
        Err(DecodeError::UnsortedOrDuplicateName)
    );

    let duplicate = [dir_entry(b"a"), dir_entry(b"a")].concat();
    assert_eq!(
        Tree::decode(&tree(&duplicate, 2)),
        Err(DecodeError::UnsortedOrDuplicateName)
    );

    let mut trailing = tree(&[], 0);
    trailing.push(0);
    assert_eq!(Tree::decode(&trailing), Err(DecodeError::TrailingBytes));

    assert_eq!(Tree::decode(b"BAD!\0\0\0\0"), Err(DecodeError::BadMagic));
    assert_eq!(Tree::decode(b"TPT1"), Err(DecodeError::Truncated));
    assert_eq!(Snapshot::decode(b"TPS1"), Err(DecodeError::Truncated));

    // setuid / setgid / sticky are never stored: a tree carrying them is refused.
    assert_eq!(
        Tree::decode(&tree(&dir_entry_with_perm(b"a", 0o4755), 1)),
        Err(DecodeError::BadPerm(0o4755))
    );

    // The builder applies the decoder's rules, so a tree it builds always decodes.
    let bad_entries = [
        (
            Entry::Dir {
                name: b"d".to_vec(),
                perm: 0o2755,
                tree: id(0),
            },
            DecodeError::BadPerm(0o2755),
        ),
        (
            Entry::File {
                name: b"f".to_vec(),
                perm: 0o644,
                mtime_sec: 0,
                mtime_nsec: 1_000_000_000,
                size: 0,
                chunks: vec![],
            },
            DecodeError::NsecOutOfRange,
        ),
        (
            Entry::Symlink {
                name: b"l".to_vec(),
                target: vec![],
            },
            DecodeError::EmptyTarget,
        ),
        (
            Entry::Symlink {
                name: b"l".to_vec(),
                target: vec![b'x'; 4097],
            },
            DecodeError::TargetTooLong,
        ),
    ];
    for (entry, expected) in bad_entries {
        assert_eq!(TreeBuilder::new().add(entry), Err(expected));
    }
}

#[test]
fn golden_vectors_unchanged() {
    let empty = TreeBuilder::new().build().unwrap();
    assert_eq!(
        hex::encode(empty.encode()),
        include_str!("golden/empty_tree.hex").trim()
    );

    let mut builder = TreeBuilder::new();
    builder
        .add(Entry::Dir {
            name: b"bin".to_vec(),
            perm: 0o755,
            tree: id(0x10),
        })
        .unwrap();
    builder
        .add(Entry::File {
            name: b"run.sh".to_vec(),
            perm: 0o755,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 123_456_789,
            size: 12,
            chunks: vec![id(0x11), id(0x12)],
        })
        .unwrap();
    builder
        .add(Entry::Symlink {
            name: b"link".to_vec(),
            target: b"run.sh".to_vec(),
        })
        .unwrap();
    let mixed = builder.build().unwrap();
    assert_eq!(
        hex::encode(mixed.encode()),
        include_str!("golden/mixed_tree.hex").trim()
    );

    let snapshot = Snapshot {
        root: id(0x01),
        parents: vec![id(0x02), id(0x03)],
        created_at_ms: 1_700_000_000_000,
        method: CaptureMethod::Hook,
        machine_id: "00000000-0000-4000-8000-000000000001".to_owned(),
        machine_name: "laptop".to_owned(),
        message: "first snapshot".to_owned(),
        workspace_path: b"/home/dev/shop".to_vec(),
        sessions: Some(id(0x04)),
        tool_version: "tidepack 0.1.0".to_owned(),
    };
    assert_eq!(
        hex::encode(snapshot.encode()),
        include_str!("golden/snapshot.hex").trim()
    );
}
