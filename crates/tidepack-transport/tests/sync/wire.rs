//! The wire itself: `serve` on a byte stream, the pipelined client, and
//! how `ssh` is started and its failures told apart.

use std::fs;
use std::io::Cursor;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tidepack_store::{KeyFile, PackId, StorageSide, StoreDirs};
use tidepack_transport::client::{Peer, REPLY_TIMEOUT, StreamRemote};
use tidepack_transport::frame::{
    Frame, read_frame, read_frame_async, write_frame, write_frame_async,
};
use tidepack_transport::proto::{
    ErrorCode, OkReply, Reply, Request, bitmap_flags, decode_blobs, decode_footers, encode_blobs,
    encode_ids,
};
use tidepack_transport::url::{
    ConnectOptions, FIND_TIDEPACK, RemoteUrl, key_show_argv, key_show_argv_existing, shell_quote,
    ssh_argv,
};
use tidepack_transport::{PushOptions, Remote, ServeOptions, SyncError, push, serve};
use tokio::io::AsyncReadExt;

use crate::support::{World, main_ref, snap, target, write};

/// A pack from machine A's store, and its id.
fn some_pack(world: &World) -> (PackId, Vec<u8>) {
    write(&world.ws, "a.txt", b"hello");
    snap(&world.a, &world.ws);
    let path = fs::read_dir(world.a.store().dirs().packs())
        .unwrap()
        .flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .next()
        .unwrap();
    let bytes = fs::read(path).unwrap();
    (PackId(*blake3::hash(&bytes).as_bytes()), bytes)
}

fn options(root: &Path, read_only: bool) -> ServeOptions {
    ServeOptions {
        root: root.to_path_buf(),
        read_only,
        machine_id: Some("server".to_owned()),
    }
}

/// Run `serve` over the given requests; return every frame it wrote and
/// what `serve` returned. Fails the test if stdout holds anything but
/// whole frames.
fn run_serve(
    requests: &[(Request, Vec<u8>)],
    options: &ServeOptions,
) -> (Vec<(u64, Reply, Vec<u8>)>, bool) {
    let mut input = Vec::new();
    for (rid, (request, body)) in requests.iter().enumerate() {
        let frame = Frame::new(rid as u64 + 1, request, body.clone()).unwrap();
        write_frame(&mut input, &frame).unwrap();
    }
    run_serve_bytes(input, options)
}

fn run_serve_bytes(input: Vec<u8>, options: &ServeOptions) -> (Vec<(u64, Reply, Vec<u8>)>, bool) {
    let mut output = Vec::new();
    let clean = serve(&mut Cursor::new(input), &mut output, options).is_ok();
    let mut stream = Cursor::new(output);
    let mut replies = Vec::new();
    while let Some(frame) = read_frame(&mut stream).unwrap() {
        let (rid, reply) = frame.message::<Reply>().unwrap();
        replies.push((rid, reply, frame.body));
    }
    (replies, clean)
}

fn init_body(world: &World) -> Vec<u8> {
    let store = world.a.store();
    let config = store.db().meta().sealed_config.clone();
    let keys = KeyFile::read_all(store.dirs()).unwrap();
    encode_blobs(
        std::iter::once(config.as_slice()).chain(keys.iter().map(|file| file.bytes.as_slice())),
    )
}

fn hello(world: &World) -> (Request, Vec<u8>) {
    (
        Request::Hello {
            protocol: 1,
            tool_version: "test".to_owned(),
            repo_id: world.repo_id().to_string(),
        },
        Vec::new(),
    )
}

/// Protocol 1 clients sweep all packs before requesting repository deletion.
/// Losing the connection between those requests must leave a pullable ref.
#[tokio::test]
async fn interrupted_legacy_teardown_keeps_head_and_can_retry() {
    let world = World::new();
    write(&world.ws, "note", b"keep until teardown commits\n");
    let head = snap(&world.a, &world.ws);
    push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main_ref()),
        Default::default(),
    )
    .await
    .unwrap();
    let packs: Vec<_> = world
        .remote_side()
        .list_packs(None)
        .unwrap()
        .0
        .into_iter()
        .map(|pack| pack.id.to_string())
        .collect();
    let mut old_client = vec![
        hello(&world),
        hello(&world),
        (Request::ListPacks { after: None }, Vec::new()),
        (
            Request::GcMark {
                pack_ids: packs.clone(),
            },
            Vec::new(),
        ),
        (
            Request::GcSweep {
                pack_ids: packs,
                grace_ms: 0,
            },
            Vec::new(),
        ),
    ];
    let server = options(&world.remote_home(), false);
    let (_, clean) = run_serve(&old_client[..4], &server);
    assert!(clean);
    world.age_remote_gc().await;
    let (replies, clean) = run_serve(&old_client, &server);
    assert!(
        clean
            && matches!(&replies.last().unwrap().1, Reply::Ok(reply) if reply.gc_kept.as_deref() == Some(&[]) && reply.gc_deleted.as_deref() == Some(&[])),
        "{replies:?}"
    );
    let reader = world.machine("reader");
    let pulled = tidepack_transport::pull(
        reader.store(),
        world.remote().as_ref(),
        &target(&reader, &main_ref()),
    )
    .await
    .unwrap();
    assert_eq!(pulled.snapshot, head);

    old_client.push((Request::GcDeleteRepo {}, Vec::new()));
    let (replies, clean) = run_serve(&old_client, &server);
    assert!(
        clean && matches!(replies.last().unwrap().1, Reply::Ok(_)),
        "{replies:?}"
    );
    assert!(!world.remote().hello(world.repo_id()).await.unwrap().exists);
}

/// One of each message through `serve`: each reply echoes its request id,
/// in order; stdout carries nothing but frames; and the upload lease the
/// connection took is released when its input ends.
#[test]
fn serve_handles_each_message() {
    let world = World::new();
    let (id, pack) = some_pack(&world);
    let root = world.env.root.path().join("served");
    let config = world.a.store().db().meta().sealed_config.clone();
    let hidden = "cd".repeat(32);
    let requests = vec![
        hello(&world),
        (
            Request::InitRepo {
                repo_id: world.repo_id().to_string(),
            },
            init_body(&world),
        ),
        (Request::LeaseAcquire { ttl_ms: 60_000 }, Vec::new()),
        (
            Request::PutPack {
                pack_id: id.to_string(),
            },
            pack.clone(),
        ),
        (
            Request::HasPacks { count: 2 },
            encode_ids(&[id, PackId([9; 32])]),
        ),
        (Request::ListPacks { after: None }, Vec::new()),
        (Request::GetFooters { count: 1 }, encode_ids(&[id])),
        (
            Request::GetRanges {
                pack_id: id.to_string(),
                ranges: vec![(0, 8), (8, 4)],
            },
            Vec::new(),
        ),
        (Request::SealedConfig {}, Vec::new()),
        (Request::KeyFiles {}, Vec::new()),
        (
            Request::CasRef {
                hidden: hidden.clone(),
                expect_version: None,
                machine: "m".to_owned(),
                fence: 0,
                expect_new_fence: 0,
                owner_change: None,
                force: false,
            },
            b"sealed".to_vec(),
        ),
        (Request::ReadRef { hidden }, Vec::new()),
        (Request::ListRefs {}, Vec::new()),
    ];
    let (replies, clean) = run_serve(&requests, &options(&root, false));
    assert!(clean);
    let rids: Vec<u64> = replies.iter().map(|(rid, ..)| *rid).collect();
    assert_eq!(rids, (1..=requests.len() as u64).collect::<Vec<_>>());

    let ok = |index: usize| match &replies[index].1 {
        Reply::Ok(ok) => ok.clone(),
        other => panic!("reply {index}: {other:?}"),
    };
    assert!(matches!(
        replies[0].1,
        Reply::HelloOk {
            protocol: 1,
            exists: false,
            ..
        }
    ));
    ok(1);
    assert!(matches!(replies[2].1, Reply::Lease { .. }));
    ok(3);
    assert_eq!(bitmap_flags(&replies[4].2, 2).unwrap(), vec![true, false]);
    let listed: Vec<(String, u64)> = ok(5)
        .packs
        .unwrap()
        .into_iter()
        .map(|(id, size, _)| (id, size))
        .collect();
    assert_eq!(listed, vec![(id.to_string(), pack.len() as u64)]);
    let footers = decode_footers(&replies[6].2, 1).unwrap();
    assert_eq!(footers[0].0, id);
    assert_eq!(footers[0].1[..8], pack[..8]);
    assert_eq!(replies[7].2, pack[..12]);
    assert_eq!(decode_blobs(&replies[8].2, 1).unwrap(), vec![config]);
    assert!(!decode_blobs(&replies[9].2, 100).unwrap().is_empty());
    assert!(matches!(
        replies[10].1,
        Reply::CasOk {
            version: 1,
            fence: 0
        }
    ));
    assert_eq!(ok(11).found.unwrap().sealed, "c2VhbGVk");
    assert_eq!(ok(12).refs.unwrap().len(), 1);

    let dirs = StoreDirs::at(root.join(world.repo_id().to_string()));
    let side = StorageSide::open(dirs, world.repo_id()).unwrap().unwrap();
    assert!(
        side.live_leases().unwrap().is_empty(),
        "lease kept after EOF"
    );
}

/// Hostile requests are refused without touching anything outside the
/// store root, and a broken frame closes the connection.
#[test]
fn serve_rejects_hostile_input() {
    let world = World::new();
    let (id, pack) = some_pack(&world);
    let root = world.env.root.path().join("served");
    let outside = world.env.root.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    // A repository to aim at.
    let (replies, _) = run_serve(
        &[
            hello(&world),
            (
                Request::InitRepo {
                    repo_id: world.repo_id().to_string(),
                },
                init_body(&world),
            ),
            (
                Request::PutPack {
                    pack_id: id.to_string(),
                },
                pack.clone(),
            ),
        ],
        &options(&root, false),
    );
    assert!(matches!(replies[2].1, Reply::Ok(_)), "{replies:?}");
    let before_outside = fs::read_dir(world.env.root.path()).unwrap().count();
    let code = |replies: &[(u64, Reply, Vec<u8>)], index: usize| match &replies[index].1 {
        Reply::Err { code, .. } => Some(*code),
        _ => None,
    };

    // bad_repo_id: `../x` and other spellings never become a folder name.
    for bad in [
        "../x",
        "../../../../tmp/x",
        &world.repo_id().to_string().to_uppercase(),
    ] {
        let (replies, clean) = run_serve(
            &[(
                Request::Hello {
                    protocol: 1,
                    tool_version: "test".to_owned(),
                    repo_id: bad.to_owned(),
                },
                Vec::new(),
            )],
            &options(&root, false),
        );
        assert_eq!(code(&replies, 0), Some(ErrorCode::Protocol), "{bad}");
        assert!(!clean, "{bad}: the connection stays open");
    }

    // range_past_end: refused, never a short read.
    let (replies, _) = run_serve(
        &[
            hello(&world),
            (
                Request::GetRanges {
                    pack_id: id.to_string(),
                    ranges: vec![(pack.len() as u64 - 4, 8)],
                },
                Vec::new(),
            ),
            (
                Request::GetRanges {
                    pack_id: id.to_string(),
                    ranges: vec![(u64::MAX, 1)],
                },
                Vec::new(),
            ),
        ],
        &options(&root, false),
    );
    assert_eq!(code(&replies, 1), Some(ErrorCode::Limit));
    assert_eq!(code(&replies, 2), Some(ErrorCode::Limit));

    // read_only_writes: every write is refused, and nothing changes.
    let (replies, _) = run_serve(
        &[
            hello(&world),
            (
                Request::PutPack {
                    pack_id: id.to_string(),
                },
                pack.clone(),
            ),
            (
                Request::CasRef {
                    hidden: "ab".repeat(32),
                    expect_version: None,
                    machine: "m".to_owned(),
                    fence: 0,
                    expect_new_fence: 0,
                    owner_change: None,
                    force: false,
                },
                b"x".to_vec(),
            ),
            (Request::PutKeyFile {}, b"key".to_vec()),
            (Request::LeaseAcquire { ttl_ms: 1000 }, Vec::new()),
            (
                Request::InitRepo {
                    repo_id: world.repo_id().to_string(),
                },
                init_body(&world),
            ),
            (Request::ListPacks { after: None }, Vec::new()),
        ],
        &options(&root, true),
    );
    for index in 1..=5 {
        assert_eq!(
            code(&replies, index),
            Some(ErrorCode::ReadOnly),
            "write {index}"
        );
    }
    assert!(matches!(replies[6].1, Reply::Ok(_)), "reads still work");

    // over_limit_frame: answered `protocol` and closed; nothing after it
    // is read.
    let mut input = (2u32 << 20).to_le_bytes().to_vec();
    input.extend_from_slice(&[b' '; 64]);
    let (replies, clean) = run_serve_bytes(input, &options(&root, false));
    assert_eq!(code(&replies, 0), Some(ErrorCode::Protocol));
    assert!(!clean);
    // An unknown message type, the same way.
    let mut input = Vec::new();
    let header = br#"{"t":"rm_rf","rid":1}"#;
    input.extend_from_slice(&(header.len() as u32).to_le_bytes());
    input.extend_from_slice(header);
    input.extend_from_slice(&0u64.to_le_bytes());
    let (replies, clean) = run_serve_bytes(input, &options(&root, false));
    assert_eq!(
        (replies[0].0, code(&replies, 0)),
        (1, Some(ErrorCode::Protocol))
    );
    assert!(!clean);

    // symlinked_pack_folder: the pack's folder swapped for a symlink to a
    // folder outside the root holding a file of the same name. `serve`
    // refuses rather than reading through it.
    let name = id.to_string();
    let pack_dir = root
        .join(world.repo_id().to_string())
        .join("packs")
        .join(&name[..2]);
    fs::write(outside.join(format!("{name}.pack")), b"outside bytes!").unwrap();
    fs::remove_dir_all(&pack_dir).unwrap();
    std::os::unix::fs::symlink(&outside, &pack_dir).unwrap();
    let (replies, _) = run_serve(
        &[
            hello(&world),
            (
                Request::GetRanges {
                    pack_id: name.clone(),
                    ranges: vec![(0, 8)],
                },
                Vec::new(),
            ),
            (Request::GetFooters { count: 1 }, encode_ids(&[id])),
        ],
        &options(&root, false),
    );
    assert!(
        code(&replies, 1).is_some(),
        "read through a symlink: {replies:?}"
    );
    assert!(
        code(&replies, 2).is_some(),
        "read through a symlink: {replies:?}"
    );
    // The repository folder itself as a symlink: not opened.
    let repo = root.join(world.repo_id().to_string());
    let moved = world.env.root.path().join("moved-repo");
    fs::rename(&repo, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &repo).unwrap();
    let (replies, _) = run_serve(&[hello(&world)], &options(&root, false));
    assert!(code(&replies, 0).is_some(), "{replies:?}");

    // Nothing was created next to the root.
    assert_eq!(
        fs::read_dir(world.env.root.path()).unwrap().count(),
        before_outside + 1,
        "only moved-repo is new"
    );
}

/// The client keeps four requests in flight: a server that holds its
/// acks sees four before it answers any, and no fifth until it does.
#[tokio::test]
async fn client_pipelines_puts() {
    let (client_side, mut server_side) = tokio::io::duplex(1 << 20);
    let (reader, writer) = tokio::io::split(client_side);
    let remote = Arc::new(StreamRemote::new(reader, writer, "test"));
    let mut uploads = tokio::task::JoinSet::new();
    for n in 0..5u8 {
        let remote = remote.clone();
        uploads.spawn(async move { remote.put_pack(PackId([n; 32]), vec![n; 1000]).await });
    }

    let mut rids = Vec::new();
    for _ in 0..4 {
        let frame = read_frame_async(&mut server_side).await.unwrap().unwrap();
        rids.push(frame.fields().unwrap().0);
    }
    let fifth = tokio::time::timeout(
        Duration::from_millis(200),
        read_frame_async(&mut server_side),
    )
    .await;
    assert!(fifth.is_err(), "a fifth request went out before any ack");

    for rid in &rids {
        let ack = Frame::new(*rid, &Reply::Ok(OkReply::default()), Vec::new()).unwrap();
        write_frame_async(&mut server_side, &ack).await.unwrap();
    }
    let frame = read_frame_async(&mut server_side).await.unwrap().unwrap();
    let ack = Frame::new(
        frame.fields().unwrap().0,
        &Reply::Ok(OkReply::default()),
        Vec::new(),
    )
    .unwrap();
    write_frame_async(&mut server_side, &ack).await.unwrap();
    while let Some(result) = uploads.join_next().await {
        result.unwrap().unwrap();
    }
    assert_eq!(rids, vec![1, 2, 3, 4]);
}

/// WHILE bytes keep moving THE SYSTEM SHALL NOT give up on a request,
/// however long the queue ahead of it takes to send; once the peer goes
/// quiet, the request fails after the timeout.
#[tokio::test(start_paused = true)]
async fn slow_uploads_outlive_the_reply_timeout() {
    const BODY: usize = 4 << 20;
    let (client_side, mut server_side) = tokio::io::duplex(64 << 10);
    let (reader, writer) = tokio::io::split(client_side);
    let remote = Arc::new(StreamRemote::new(reader, writer, "test"));
    let started = tokio::time::Instant::now();
    let mut uploads = tokio::task::JoinSet::new();
    for n in 0..3u8 {
        let remote = remote.clone();
        uploads.spawn(async move { remote.put_pack(PackId([n; 32]), vec![n; BODY]).await });
    }

    // 64 KiB every two seconds: each pack alone takes over two minutes.
    let mut bytes = Vec::new();
    let mut chunk = vec![0; 64 << 10];
    for _ in 0..2 {
        let frame = loop {
            let mut rest = bytes.as_slice();
            if let Ok(Some(frame)) = read_frame(&mut rest) {
                bytes = rest.to_vec();
                break frame;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            let read = server_side.read(&mut chunk).await.unwrap();
            assert_ne!(read, 0, "the client hung up on a working connection");
            bytes.extend_from_slice(&chunk[..read]);
        };
        let rid = frame.fields().unwrap().0;
        let ack = Frame::new(rid, &Reply::Ok(OkReply::default()), Vec::new()).unwrap();
        write_frame_async(&mut server_side, &ack).await.unwrap();
        uploads.join_next().await.unwrap().unwrap().unwrap();
    }
    assert!(started.elapsed() > REPLY_TIMEOUT * 2);

    // The peer stops reading in the middle of the third pack.
    let quiet = tokio::time::Instant::now();
    let error = uploads.join_next().await.unwrap().unwrap().unwrap_err();
    assert!(matches!(error, SyncError::Timeout { .. }), "{error:?}");
    let waited = quiet.elapsed();
    assert!(
        waited > REPLY_TIMEOUT / 2 && waited <= REPLY_TIMEOUT + Duration::from_secs(1),
        "{waited:?}"
    );
}

#[test]
fn ssh_command_table() {
    let mut lines = Vec::new();
    for (url, remote_bin, ssh_command) in [
        ("ssh://devbox", None, None),
        ("ssh://me@devbox:2222", None, None),
        (
            "ssh://devbox/srv/tidepack",
            Some("/opt/tidepack/bin/tidepack"),
            None,
        ),
        ("ssh://devbox/~/stores/tp", None, None),
        ("ssh://[::1]:2200/data", None, None),
        ("ssh://devbox", None, Some("ssh -i ~/.ssh/storage_key")),
    ] {
        let parsed = RemoteUrl::parse(url).unwrap();
        let options = ConnectOptions {
            ssh_command: ssh_command.map(str::to_owned),
            remote_bin: remote_bin.map(str::to_owned),
            local_bin: None,
            crypto: None,
        };
        let argv: Vec<String> = ssh_argv(&parsed, &options)
            .unwrap()
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect();
        lines.push(format!("{url}\n  {argv:?}\n  normal form: {parsed}"));
    }
    for bad in [
        "devbox:/srv/x",
        "ssh://-oProxyCommand=evil/x",
        "ssh://devbox:0",
        "ssh://dev box",
        "ssh://-l@devbox",
        "file://relative/path",
        "http://devbox",
    ] {
        lines.push(format!("{bad}\n  {}", RemoteUrl::parse(bad).unwrap_err()));
    }
    for remote_bin in ["tidepack; rm -rf ~", "$(evil)", "-x"] {
        let options = ConnectOptions {
            remote_bin: Some(remote_bin.to_owned()),
            ..ConnectOptions::default()
        };
        let error = ssh_argv(&RemoteUrl::parse("ssh://devbox").unwrap(), &options).unwrap_err();
        lines.push(format!("remote_bin {remote_bin:?}\n  {error}"));
    }
    insta::assert_snapshot!(lines.join("\n"));
}

/// The recipient lookup argv: fixed command, shared SSH options, and
/// rejection of custom roots, non-SSH URLs, and shell-shaped binaries.
#[test]
fn key_show_argv_table() {
    type Row<'a> = (&'a str, Option<&'a str>, Option<&'a str>, Vec<&'a str>);
    let find_key_show = format!("sh -c '{FIND_TIDEPACK}' tidepack key show --json");
    let rows: Vec<Row> = vec![
        (
            "ssh://devbox",
            None,
            None,
            vec![
                "ssh",
                "-o",
                "BatchMode=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "StrictHostKeyChecking=yes",
                "devbox",
                "--",
                &find_key_show,
            ],
        ),
        (
            "ssh://me@devbox:2222",
            Some("/opt/tidepack/bin/tidepack"),
            Some("ssh -i ~/.ssh/compute_key"),
            vec![
                "sh",
                "-c",
                "ssh -i ~/.ssh/compute_key \"$@\"",
                "sh",
                "-o",
                "BatchMode=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "StrictHostKeyChecking=yes",
                "-p",
                "2222",
                "me@devbox",
                "--",
                "/opt/tidepack/bin/tidepack key show --json",
            ],
        ),
    ];
    for (url, remote_bin, ssh_command, expected) in rows {
        let parsed = RemoteUrl::parse(url).unwrap();
        let argv: Vec<String> = key_show_argv(&parsed, remote_bin, ssh_command)
            .unwrap()
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect();
        assert_eq!(argv, expected, "{url}");
    }
    // The existing-only variant (revalidation) asks for a read-only
    // lookup: same argv, `--existing-only` in the remote command.
    let existing: Vec<String> =
        key_show_argv_existing(&RemoteUrl::parse("ssh://devbox").unwrap(), None, None)
            .unwrap()
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect();
    assert_eq!(
        existing.last().map(String::as_str),
        Some(format!("sh -c '{FIND_TIDEPACK}' tidepack key show --existing-only --json").as_str())
    );
    for (url, remote_bin) in [
        ("ssh://devbox/srv/store", None),
        ("file:///srv/store", None),
        ("ssh://devbox", Some("-x")),
        ("ssh://devbox", Some("tidepack; rm -rf ~")),
    ] {
        let parsed = RemoteUrl::parse(url).unwrap();
        assert!(
            key_show_argv(&parsed, remote_bin, None).is_err(),
            "{url} {remote_bin:?}"
        );
    }
}

/// What `ssh` hands the remote shell, run through a real shell: each path
/// comes back exactly, however it is spelled.
#[test]
fn ssh_quotes_paths_with_spaces_and_quotes() {
    for path in [
        "/srv/my store",
        "/srv/it's here",
        "/srv/'quoted'",
        "/srv/$HOME `id` \"x\" \\ ; |",
        "~/stores/tp",
    ] {
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf %s {}", shell_quote(path)))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), path);
    }
}

/// The remote command, run the way sshd runs it (`sh -c '<command>'`)
/// under the short `PATH` non-interactive ssh gets: it finds a
/// script-installed `tidepack` in `~/.cargo/bin`, prefers one on `PATH`,
/// passes the arguments through intact, and exits 127 when none exists.
#[test]
fn remote_command_finds_tidepack_off_path() {
    let env = tidepack_testkit::TestEnv::new();
    let home = env.root.path().join("home");
    let cargo_bin = home.join(".cargo/bin");
    let on_path = env.root.path().join("on-path");
    fs::create_dir_all(&cargo_bin).unwrap();
    fs::create_dir_all(&on_path).unwrap();
    for (dir, name) in [(&cargo_bin, "cargo"), (&on_path, "path")] {
        let fake = dir.join("tidepack");
        fs::write(&fake, format!("#!/bin/sh\nprintf '{name}:%s|' \"$@\"\n")).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let url = RemoteUrl::parse("ssh://devbox/srv/my store").unwrap();
    let argv = ssh_argv(&url, &ConnectOptions::default()).unwrap();
    let remote_command = argv.last().unwrap();
    let run = |path: String| {
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(remote_command)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", path)
            .output()
            .unwrap()
    };

    let found = run("/usr/bin:/bin".to_owned());
    assert_eq!(
        String::from_utf8_lossy(&found.stdout),
        "cargo:serve|cargo:--stdio|cargo:--root|cargo:/srv/my store|"
    );
    let preferred = run(format!("{}:/usr/bin:/bin", on_path.display()));
    assert!(
        String::from_utf8_lossy(&preferred.stdout).starts_with("path:serve|"),
        "{preferred:?}"
    );
    fs::remove_file(cargo_bin.join("tidepack")).unwrap();
    // The machine-wide places are real paths; a machine with tidepack
    // installed there has nothing missing to test.
    let system_wide = [
        "/home/linuxbrew/.linuxbrew/bin/tidepack",
        "/opt/homebrew/bin/tidepack",
        "/usr/local/bin/tidepack",
    ];
    if system_wide.iter().any(|path| Path::new(path).exists()) {
        return;
    }
    let missing = run("/usr/bin:/bin".to_owned());
    assert_eq!(missing.status.code(), Some(127));
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        "tidepack: command not found\n"
    );
}

/// Each way an ssh connection fails before `serve` answers gets its own
/// error, by exit status, stderr or the first bytes.
#[tokio::test]
async fn ssh_errors_table() {
    let world = World::new();
    write(&world.ws, "a.txt", b"one");
    snap(&world.a, &world.ws);
    let scripts = world.env.root.path().join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    let old_hello = {
        let header =
            br#"{"t":"hello_ok","protocol":0,"tool_version":"0.0.9","exists":false,"rid":1}"#;
        let mut bytes = (header.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(header);
        bytes.extend_from_slice(&0u64.to_le_bytes());
        let path = scripts.join("old-hello.bin");
        fs::write(&path, bytes).unwrap();
        path
    };
    type Check = fn(&SyncError) -> bool;
    let cases: [(&str, String, Check); 5] = [
        (
            "login_failed",
            "echo 'ssh: connect to host devbox port 22: Connection refused' >&2; exit 255"
                .to_owned(),
            |error| matches!(error, SyncError::SshFailed { detail, .. } if detail.contains("Connection refused")),
        ),
        (
            "tidepack_missing",
            "echo 'bash: line 1: tidepack: command not found' >&2; exit 127".to_owned(),
            |error| matches!(error, SyncError::RemoteBinMissing { .. }),
        ),
        (
            "old_protocol",
            format!("cat '{}'; cat > /dev/null", old_hello.display()),
            |error| matches!(error, SyncError::ProtocolMismatch { remote: 0, version, .. } if version == "0.0.9"),
        ),
        (
            "noisy_login",
            "echo 'Welcome to devbox! Last login: yesterday'; cat > /dev/null".to_owned(),
            |error| matches!(error, SyncError::NoisyLogin { .. }),
        ),
        ("no_reply", "sleep 30".to_owned(), |error| {
            matches!(error, SyncError::Timeout { .. })
        }),
    ];
    for (name, body, check) in cases {
        let script = scripts.join(name);
        fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let options = ConnectOptions {
            ssh_command: Some(script.display().to_string()),
            ..ConnectOptions::default()
        };
        let argv = ssh_argv(&RemoteUrl::parse("ssh://devbox").unwrap(), &options).unwrap();
        let mut command = tokio::process::Command::new(&argv[0]);
        command.args(&argv[1..]);
        let remote: Arc<dyn Remote> = Arc::new(
            StreamRemote::spawn_with_timeout(command, "devbox", Peer::Ssh, Duration::from_secs(2))
                .unwrap(),
        );
        let error = push(
            world.a.store(),
            remote,
            &target(&world.a, &main_ref()),
            PushOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(check(&error), "{name}: {error:?}");
        assert!(
            error.to_string().contains("devbox") || name == "old_protocol",
            "{name}: {error}"
        );
    }
}
