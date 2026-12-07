use std::io::Cursor;

use proptest::prelude::*;
use tempfile::TempDir;
use tidepack_core::Encode;

use super::*;
use crate::keys::{MasterKey, RepoId, RepoKeys};

fn crypto() -> Arc<RepoCrypto> {
    Arc::new(RepoCrypto {
        repo_id: RepoId::from_bytes([0x22; 16]),
        keys: RepoKeys::derive(&MasterKey::from_bytes(
            [0x11; 32],
            tidepack_core::IdVersion::KindV2,
        ))
        .unwrap(),
    })
}

fn store() -> (TempDir, StoreDirs) {
    let temp = TempDir::new().unwrap();
    let dirs = StoreDirs::at(temp.path().join("store"));
    dirs.create_all().unwrap();
    (temp, dirs)
}

/// Write one pack holding `objects` and return it with its path.
fn write_pack(
    dirs: &StoreDirs,
    crypto: &Arc<RepoCrypto>,
    is_tree_pack: bool,
    objects: &[(ObjectKind, Vec<u8>)],
) -> (SealedPack, PathBuf) {
    let mut writer = PackWriter::create(dirs, is_tree_pack, crypto.clone()).unwrap();
    for (kind, plain) in objects {
        let id = crypto.keys.id_key().id(*kind, plain);
        let stored = seal_plain(crypto, id, *kind, plain).unwrap();
        writer.append(id, *kind, &stored).unwrap();
    }
    let sealed = writer.seal().unwrap();
    let path = dirs.pack_path(&sealed.id);
    (sealed, path)
}

fn chunks(count: usize) -> Vec<(ObjectKind, Vec<u8>)> {
    (0..count)
        .map(|index| {
            (
                ObjectKind::Chunk,
                format!("chunk number {index}").into_bytes(),
            )
        })
        .collect()
}

#[test]
fn indexed_read_requires_the_authenticated_location() {
    let (_temp, dirs) = store();
    let crypto = crypto();
    let (_, path) = write_pack(&dirs, &crypto, false, &chunks(2));
    let reader = PackReader::open(&path, crypto).unwrap();
    let entry = reader.entries()[0];
    assert_eq!(
        reader.read_stored(&entry).unwrap().len(),
        entry.stored_len as usize
    );
    let wrong = PackEntry {
        stored_len: entry.stored_len + 1,
        ..entry
    };
    assert!(matches!(
        reader.read_stored(&wrong),
        Err(StoreError::Corrupt { .. })
    ));
}

#[test]
fn header_bytes_pinned() {
    assert_eq!(hex::encode(header_bytes(false)), "5444504b01010000");
    assert_eq!(hex::encode(header_bytes(true)), "5444504b01030000");
}

#[test]
fn trailer_bytes_pinned() {
    assert_eq!(
        hex::encode(trailer_bytes(0x0102_0304_0506_0708, 0x0a0b_0c0d)),
        "08070605040302010d0c0b0a54445045"
    );
}

#[test]
fn seal_moves_file_and_names_it_by_hash() {
    let (_temp, dirs) = store();
    let crypto = crypto();
    let (sealed, path) = write_pack(&dirs, &crypto, false, &chunks(3));

    let bytes = fs::read(&path).unwrap();
    assert_eq!(blake3::hash(&bytes).as_bytes(), &sealed.id.0);
    assert_eq!(sealed.size, bytes.len() as u64);
    let expected = dirs
        .packs()
        .join(&sealed.id.to_string()[..2])
        .join(format!("{}.pack", sealed.id));
    assert_eq!(path, expected);
    assert_eq!(fs::read_dir(dirs.tmp()).unwrap().count(), 0, "tmp/ emptied");

    let mut abandoned = PackWriter::create(&dirs, false, crypto).unwrap();
    abandoned
        .append(ObjectId::from_bytes([1; 32]), ObjectKind::Chunk, b"x")
        .unwrap();
    abandoned.abandon();
    assert_eq!(fs::read_dir(dirs.tmp()).unwrap().count(), 0, "abandon");
}

/// A seal failure after the writer handle is surrendered (here the
/// packs folder is replaced by a file, so sealing fails before the
/// rename) must still unlink the temp file on drop, not strand it
/// until the next gc orphan sweep.
#[test]
fn seal_failure_unlinks_tmp_on_drop() {
    let (_temp, dirs) = store();
    let crypto = crypto();
    let mut writer = PackWriter::create(&dirs, false, crypto.clone()).unwrap();
    let plain = b"chunk number 0";
    let id = crypto.keys.id_key().for_chunk(plain);
    let stored = seal_plain(&crypto, id, ObjectKind::Chunk, plain).unwrap();
    writer.append(id, ObjectKind::Chunk, &stored).unwrap();
    assert_eq!(fs::read_dir(dirs.tmp()).unwrap().count(), 1, "temp exists");
    fs::remove_dir_all(dirs.packs()).unwrap();
    fs::write(dirs.packs(), b"not a directory").unwrap();
    assert!(writer.seal().is_err());
    assert_eq!(
        fs::read_dir(dirs.tmp()).unwrap().count(),
        0,
        "temp unlinked on drop after failed seal"
    );
}

/// Replace a pack's footer with `plain` (sealed properly), keeping entries.
fn with_footer(pack: &[u8], header: [u8; 8], footer_offset: u64, plain: &[u8]) -> Vec<u8> {
    let crypto = crypto();
    let sealed = seal_footer(&crypto.keys, crypto.repo_id, header, plain).unwrap();
    let mut bytes = pack[..footer_offset as usize].to_vec();
    bytes.extend_from_slice(&sealed);
    bytes.extend_from_slice(&trailer_bytes(footer_offset, sealed.len() as u32));
    bytes
}

#[test]
fn open_rejects_each_structural_fault() {
    let (temp, dirs) = store();
    let crypto = crypto();
    let (sealed, path) = write_pack(&dirs, &crypto, false, &chunks(2));
    let good = fs::read(&path).unwrap();
    let header = header_bytes(false);
    let footer_offset = sealed.entries[1].offset + u64::from(sealed.entries[1].stored_len);
    let footer = encode_footer(&sealed.entries);

    let mutated = |change: &dyn Fn(&mut Vec<u8>)| {
        let mut bytes = good.clone();
        change(&mut bytes);
        bytes
    };
    let mut wrong_kind = sealed.entries.clone();
    wrong_kind[0].kind = ObjectKind::Tree;
    let mut gap = sealed.entries.clone();
    gap[1].offset += 1;
    let mut bad_padding = footer.clone();
    bad_padding.push(1);
    let mut too_many = footer.clone();
    too_many[..4].copy_from_slice(&3u32.to_le_bytes());

    let rows: Vec<(&str, Vec<u8>)> = vec![
        ("bad pack magic", mutated(&|b| b[0] = b'X')),
        ("unknown pack version", mutated(&|b| b[4] = 2)),
        ("reserved header bytes", mutated(&|b| b[7] = 1)),
        ("not encrypted", mutated(&|b| b[5] = 0)),
        ("unknown pack flags", mutated(&|b| b[5] |= 0x80)),
        (
            "bad trailer magic",
            mutated(&|b| *b.last_mut().unwrap() = b'X'),
        ),
        ("does not match the file size", {
            let mut b = good.clone();
            let n = b.len();
            let len = u32::from_le_bytes(b[n - 8..n - 4].try_into().unwrap()) + 1;
            b[n - 8..n - 4].copy_from_slice(&len.to_le_bytes());
            b
        }),
        ("footer starts inside the header", {
            let mut b = good.clone();
            let n = b.len();
            b[n - 16..n - 8].copy_from_slice(&4u64.to_le_bytes());
            b
        }),
        ("does not decrypt", {
            let mut b = good.clone();
            b[footer_offset as usize + 30] ^= 1;
            b
        }),
        (
            "count exceeds the footer",
            with_footer(&good, header, footer_offset, &too_many),
        ),
        (
            "padding is not zero",
            with_footer(&good, header, footer_offset, &bad_padding),
        ),
        (
            "not contiguous",
            with_footer(&good, header, footer_offset, &encode_footer(&gap)),
        ),
        (
            "do not end where the footer starts",
            with_footer(
                &good,
                header,
                footer_offset,
                &encode_footer(&sealed.entries[..1]),
            ),
        ),
        (
            "does not belong in this pack",
            with_footer(&good, header, footer_offset, &encode_footer(&wrong_kind)),
        ),
    ];

    assert!(PackReader::open(&path, crypto.clone()).is_ok());
    for (row, bytes) in rows {
        let bad_path = temp.path().join("bad.pack");
        fs::write(&bad_path, &bytes).unwrap();
        let result = PackReader::open(&bad_path, crypto.clone());
        assert!(
            matches!(&result, Err(StoreError::Corrupt { reason, .. }) if reason.contains(row)),
            "{row}: {result:?}"
        );
    }
}

#[test]
fn read_detects_flipped_byte_in_entry() {
    let (_temp, dirs) = store();
    let crypto = crypto();
    let (sealed, path) = write_pack(&dirs, &crypto, false, &chunks(2));
    let target = sealed.entries[1];
    for position in [
        target.offset,
        target.offset + 30,
        target.offset + u64::from(target.stored_len) - 1,
    ] {
        let mut bytes = fs::read(&path).unwrap();
        bytes[position as usize] ^= 0x01;
        fs::write(&path, &bytes).unwrap();
        let reader = PackReader::open(&path, crypto.clone()).unwrap();
        assert!(
            reader.read(&sealed.entries[0]).is_ok(),
            "neighbour unaffected"
        );
        let result = reader.read(&target);
        assert!(matches!(result, Err(StoreError::Corrupt { id: Some(id), .. }) if id == target.id));
        bytes[position as usize] ^= 0x01;
        fs::write(&path, &bytes).unwrap();
    }
}

#[test]
fn read_detects_swapped_entries() {
    let (_temp, dirs) = store();
    let crypto = crypto();
    // Same length, so a swap keeps the footer consistent.
    let objects = vec![
        (ObjectKind::Chunk, b"first object!".to_vec()),
        (ObjectKind::Chunk, b"other object!".to_vec()),
    ];
    let (sealed, path) = write_pack(&dirs, &crypto, false, &objects);
    let [a, b] = [sealed.entries[0], sealed.entries[1]];
    assert_eq!(a.stored_len, b.stored_len);
    let mut bytes = fs::read(&path).unwrap();
    let (start_a, start_b, len) = (a.offset as usize, b.offset as usize, a.stored_len as usize);
    let first = bytes[start_a..start_a + len].to_vec();
    bytes.copy_within(start_b..start_b + len, start_a);
    bytes[start_b..start_b + len].copy_from_slice(&first);
    fs::write(&path, &bytes).unwrap();

    let reader = PackReader::open(&path, crypto).unwrap();
    for entry in [a, b] {
        assert!(matches!(
            reader.read(&entry),
            Err(StoreError::Corrupt { .. })
        ));
    }
}

#[test]
fn verify_reports_every_bad_entry() {
    let (_temp, dirs) = store();
    let crypto = crypto();
    let (sealed, path) = write_pack(&dirs, &crypto, false, &chunks(4));
    let clean = verify_pack_file(&path, crypto.clone()).unwrap();
    assert!(clean.is_ok());
    assert_eq!(clean.entries, 4);

    let mut bytes = fs::read(&path).unwrap();
    for entry in [sealed.entries[0], sealed.entries[2]] {
        bytes[entry.offset as usize + 40] ^= 0xff;
    }
    fs::write(&path, &bytes).unwrap();
    let report = verify_pack_file(&path, crypto).unwrap();
    assert!(!report.name_matches, "file name no longer equals its hash");
    let bad: Vec<ObjectId> = report.bad_entries.iter().map(|(id, _)| *id).collect();
    assert_eq!(bad, vec![sealed.entries[0].id, sealed.entries[2].id]);
}

#[test]
fn structure_check_table() {
    let (_temp, dirs) = store();
    let crypto = crypto();
    let (_, data_path) = write_pack(&dirs, &crypto, false, &chunks(1));
    let tree = tidepack_core::TreeBuilder::new().build().unwrap();
    let (_, tree_path) = write_pack(&dirs, &crypto, true, &[(ObjectKind::Tree, tree.encode())]);
    let good = fs::read(&data_path).unwrap();

    let check = |bytes: &[u8]| check_pack_structure(&mut Cursor::new(bytes), bytes.len() as u64);
    assert!(!check(&good).unwrap().is_tree_pack);
    assert!(check(&fs::read(&tree_path).unwrap()).unwrap().is_tree_pack);

    let rows: Vec<(&str, Vec<u8>)> = vec![
        ("empty", vec![]),
        ("header only", good[..8].to_vec()),
        ("bad magic", [b"XXXX", &good[4..]].concat()),
        ("not encrypted", {
            let mut b = good.clone();
            b[5] = 0;
            b
        }),
        ("bad trailer magic", {
            let mut b = good.clone();
            let n = b.len();
            b[n - 1] = 0;
            b
        }),
        ("size mismatch", [&good[..], b"x"].concat()),
    ];
    for (row, bytes) in rows {
        assert!(
            matches!(check(&bytes), Err(StoreError::Corrupt { .. })),
            "{row} accepted"
        );
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    /// Everything written can be read back, from the right kind of pack,
    /// through a reader that applies every open check.
    #[test]
    fn pack_roundtrip_property(
        objects in prop::collection::vec(
            (prop::sample::select(vec![ObjectKind::Chunk, ObjectKind::Tree, ObjectKind::Snapshot]),
             prop::collection::vec(any::<u8>(), 0..5_000)),
            0..20,
        )
    ) {
        let (_temp, dirs) = store();
        let crypto = crypto();
        let data: Vec<_> = objects.iter().filter(|(k, _)| *k == ObjectKind::Chunk).cloned().collect();
        let meta: Vec<_> = objects.iter().filter(|(k, _)| *k != ObjectKind::Chunk).cloned().collect();
        for (is_tree, group) in [(false, data), (true, meta)] {
            let (sealed, path) = write_pack(&dirs, &crypto, is_tree, &group);
            let reader = PackReader::open(&path, crypto.clone()).unwrap();
            prop_assert_eq!(reader.entries(), sealed.entries.as_slice());
            prop_assert_eq!(reader.is_tree_pack(), is_tree);
            for ((kind, plain), entry) in group.iter().zip(reader.entries()) {
                prop_assert_eq!(entry.kind, *kind);
                prop_assert_eq!(&reader.read(entry).unwrap(), plain);
            }
        }
    }
}
