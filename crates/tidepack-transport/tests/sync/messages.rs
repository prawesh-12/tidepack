//! The wire shapes: frames, message JSON and bitmaps.

use std::io::Cursor;

use proptest::prelude::*;
use tidepack_transport::frame::{
    Frame, FrameError, MAX_BODY, MAX_HEADER, read_frame, read_frame_async, write_frame,
};
use tidepack_transport::proto::{
    ErrorCode, OkReply, OwnerChangeJson, RemoteRefJson, Reply, Request, bitmap, bitmap_flags,
};

proptest! {
    #[test]
    fn bitmap_roundtrip(flags in proptest::collection::vec(any::<bool>(), 0..200)) {
        let bytes = bitmap(&flags);
        prop_assert_eq!(bytes.len(), flags.len().div_ceil(8));
        prop_assert_eq!(bitmap_flags(&bytes, flags.len()).unwrap(), flags);
    }
}

#[test]
fn bitmap_rejects_bad_lengths_and_stray_bits() {
    assert_eq!(bitmap(&[true, false, true]), vec![0b101]);
    assert!(bitmap_flags(&[0b101, 0], 3).is_err(), "too long");
    assert!(bitmap_flags(&[], 3).is_err(), "too short");
    assert!(
        bitmap_flags(&[0b1000_0101], 3).is_err(),
        "bit past the count"
    );
}

/// One of each message, as the wire carries it.
#[test]
fn wire_message_shapes() {
    let hex = "ab".repeat(32);
    let remote_ref = RemoteRefJson {
        hidden: hex.clone(),
        version: 3,
        fence: 1,
        owner: Some("cd".repeat(16)),
        lease_expires_ms: Some(1_764_950_000_000),
        sealed: "c2VhbGVk".to_owned(),
    };
    let requests = vec![
        Request::Hello {
            protocol: 1,
            tool_version: "tidepack 0.1.0".to_owned(),
            repo_id: "01".repeat(16),
        },
        Request::InitRepo {
            repo_id: "01".repeat(16),
        },
        Request::SealedConfig {},
        Request::KeyFiles {},
        Request::PutKeyFile {},
        Request::ListPacks { after: None },
        Request::ListPacks {
            after: Some(hex.clone()),
        },
        Request::HasPacks { count: 2 },
        Request::PutPack {
            pack_id: hex.clone(),
        },
        Request::GetFooters { count: 2 },
        Request::GetRanges {
            pack_id: hex.clone(),
            ranges: vec![(8, 100), (108, 42)],
        },
        Request::ReadRef {
            hidden: hex.clone(),
        },
        Request::ListRefs {},
        Request::CasRef {
            hidden: hex.clone(),
            expect_version: Some(2),
            machine: "cd".repeat(16),
            fence: 1,
            expect_new_fence: 2,
            owner_change: Some(OwnerChangeJson::Claim {
                lease_ms: 604_800_000,
            }),
            force: true,
        },
        Request::CasRef {
            hidden: hex.clone(),
            expect_version: Some(3),
            machine: "cd".repeat(16),
            fence: 2,
            expect_new_fence: 3,
            owner_change: Some(OwnerChangeJson::Release),
            force: false,
        },
        Request::CasRef {
            hidden: hex.clone(),
            expect_version: None,
            machine: "cd".repeat(16),
            fence: 0,
            expect_new_fence: 0,
            owner_change: None,
            force: false,
        },
        Request::LeaseAcquire { ttl_ms: 3_600_000 },
        Request::LeaseRenew {
            lease_id: "ef".repeat(16),
            ttl_ms: 3_600_000,
        },
        Request::LeaseRelease {
            lease_id: "ef".repeat(16),
        },
        Request::CleanupReady {},
        Request::GcSweepChecked {
            pack_ids: vec![hex.clone()],
            grace_ms: 1000,
            refs: "12".repeat(32),
        },
        Request::GcDeleteChecked {
            packs: "34".repeat(32),
            grace_ms: 1000,
            refs: "12".repeat(32),
        },
        Request::Bye {},
    ];
    let replies = vec![
        Reply::HelloOk {
            protocol: 1,
            tool_version: "tidepack 0.1.0".to_owned(),
            exists: true,
            machine_id: Some("cd".repeat(16)),
        },
        Reply::HelloOk {
            protocol: 1,
            tool_version: "tidepack 0.1.0".to_owned(),
            exists: false,
            machine_id: None,
        },
        Reply::Ok(OkReply::default()),
        Reply::Ok(OkReply {
            packs: Some(vec![
                (hex.clone(), 4096, false),
                ("cd".repeat(32), 512, true),
            ]),
            more: Some(false),
            ..OkReply::default()
        }),
        Reply::Ok(OkReply {
            found: Some(remote_ref.clone()),
            ..OkReply::default()
        }),
        Reply::Ok(OkReply {
            refs: Some(vec![remote_ref.clone()]),
            ..OkReply::default()
        }),
        Reply::CasOk {
            version: 4,
            fence: 1,
        },
        Reply::CasConflict {
            current: Some(remote_ref.clone()),
        },
        Reply::CasFenced {
            current: remote_ref,
        },
        Reply::CasConflict { current: None },
        Reply::Lease {
            lease_id: "ef".repeat(16),
            expires_ms: 1_764_953_600_000,
        },
        Reply::Err {
            code: ErrorCode::CorruptUpload,
            message: "pack bytes do not hash to its id".to_owned(),
        },
    ];

    let mut lines = Vec::new();
    for request in &requests {
        let json = serde_json::to_string(request).unwrap();
        assert_eq!(&serde_json::from_str::<Request>(&json).unwrap(), request);
        lines.push(json);
    }
    for reply in &replies {
        let json = serde_json::to_string(reply).unwrap();
        assert_eq!(&serde_json::from_str::<Reply>(&json).unwrap(), reply);
        lines.push(json);
    }
    for code in [
        ErrorCode::RepoMismatch,
        ErrorCode::ProtocolMismatch,
        ErrorCode::Busy,
        ErrorCode::NotFound,
        ErrorCode::Limit,
        ErrorCode::Protocol,
        ErrorCode::ReadOnly,
        ErrorCode::Internal,
    ] {
        lines.push(serde_json::to_string(&code).unwrap());
    }
    insta::assert_snapshot!(lines.join("\n"));

    // Unknown fields are refused, not ignored.
    assert!(serde_json::from_str::<Request>(r#"{"t":"list_refs","x":1}"#).is_err());
}

/// A frame's exact bytes, and the same frame back through the blocking and
/// the async reader.
#[tokio::test]
async fn frame_roundtrip() {
    let request = Request::PutPack {
        pack_id: "ab".repeat(32),
    };
    let frame = Frame::new(7, &request, b"body".to_vec()).unwrap();
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &frame).unwrap();

    let header = format!(
        r#"{{"t":"put_pack","pack_id":"{}","rid":7}}"#,
        "ab".repeat(32)
    );
    let mut expected = (header.len() as u32).to_le_bytes().to_vec();
    expected.extend_from_slice(header.as_bytes());
    expected.extend_from_slice(&4u64.to_le_bytes());
    expected.extend_from_slice(b"body");
    assert_eq!(bytes, expected);

    let mut two = bytes.clone();
    two.extend_from_slice(&bytes);
    let mut input = Cursor::new(two.clone());
    for _ in 0..2 {
        let read = read_frame(&mut input).unwrap().unwrap();
        assert_eq!(read, frame);
        assert_eq!(read.message::<Request>().unwrap(), (7, request.clone()));
    }
    assert!(read_frame(&mut input).unwrap().is_none(), "clean end");
    let mut input = two.as_slice();
    assert_eq!(read_frame_async(&mut input).await.unwrap().unwrap(), frame);
}

#[test]
fn frame_rejects_oversize() {
    let header_len = |len: u32| {
        let mut bytes = len.to_le_bytes().to_vec();
        bytes.extend_from_slice(b"{}");
        bytes
    };
    let body_len = |len: u64| {
        let mut bytes = 2u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(b"{}");
        bytes.extend_from_slice(&len.to_le_bytes());
        bytes
    };
    for (name, bytes, too_large) in [
        ("header one over", header_len(MAX_HEADER + 1), true),
        ("header u32::MAX", header_len(u32::MAX), true),
        ("body one over", body_len(MAX_BODY + 1), true),
        ("body u64::MAX", body_len(u64::MAX), true),
        // In limits but cut short: an error, never a wait for more or a
        // buffer of the claimed size.
        ("header cut short", header_len(100), false),
        ("body cut short", body_len(1 << 20), false),
        ("length cut short", vec![1, 0], false),
    ] {
        let error = read_frame(&mut Cursor::new(bytes)).unwrap_err();
        let matched = if too_large {
            matches!(error, FrameError::TooLarge { .. })
        } else {
            matches!(error, FrameError::Truncated)
        };
        assert!(matched, "{name}: {error:?}");
    }
    // The writer holds to the same limits.
    let big = vec![0u8; MAX_BODY as usize + 1];
    assert!(matches!(
        Frame::new(1, &Request::ListRefs {}, big),
        Err(FrameError::TooLarge { .. })
    ));
}
