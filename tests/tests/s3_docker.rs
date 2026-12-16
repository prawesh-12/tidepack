//! Push and pull against a real S3-compatible server: MinIO from the
//! Chainguard image in Docker, reached through Toxiproxy adding latency
//! and resetting connections. Needs the `aws` CLI on the host to create the test bucket and run
//! the conditional-write conformance checks.
//!
//! The MinIO data folder is a tmpfs: a nearly-full system disk would
//! otherwise trip MinIO's free-drive threshold and refuse every write.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
use tidepack_store::{RepoId, StorageSide, StoreDirs};
use tidepack_testkit::{TestEnv, read_tree};
use tidepack_transport::{Remote, S3Remote};

const MINIO_IMAGE: &str = "cgr.dev/chainguard/minio:latest";
const TOXIPROXY_IMAGE: &str = "ghcr.io/shopify/toxiproxy:2.12.0";

fn docker(args: &[&str]) -> Output {
    Command::new("docker").args(args).output().unwrap()
}

fn docker_ok(args: &[&str]) -> String {
    let output = docker(args);
    assert!(
        output.status.success(),
        "docker {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Fake bucket credentials, built at runtime from pieces.
fn fake_creds() -> (String, String) {
    (
        format!("{}-{}", "tidepack", "root"),
        format!("{}-{}", "tidepack", "testpass"),
    )
}

struct Lab {
    name: String,
}

impl Drop for Lab {
    fn drop(&mut self) {
        for container in ["minio", "toxiproxy"] {
            let _ = docker(&["rm", "-f", &format!("{}-{container}", self.name)]);
        }
        let _ = docker(&["network", "rm", &self.name]);
    }
}

fn toxiproxy_cli(lab: &Lab, args: &[&str]) {
    let container = format!("{}-toxiproxy", lab.name);
    let mut all = vec!["exec", container.as_str(), "/toxiproxy-cli"];
    all.extend_from_slice(args);
    docker_ok(&all);
}

fn http_ok(port: u16, path: &str) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let request = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(read) => String::from_utf8_lossy(&buf[..read]).contains(" 200 "),
        Err(_) => false,
    }
}

fn aws(endpoint: &str, user: &str, pass: &str, args: &[&str]) -> Output {
    Command::new("aws")
        .args(["--endpoint-url", endpoint, "s3api"])
        .args(args)
        .env("AWS_ACCESS_KEY_ID", user)
        .env("AWS_SECRET_ACCESS_KEY", pass)
        .env("AWS_DEFAULT_REGION", "us-east-1")
        .output()
        .unwrap_or_else(|error| panic!("the aws CLI is needed for this test: {error}"))
}

fn write(ws: &Path, path: &str, content: &[u8]) {
    let file = ws.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
}

/// Bytes that don't compress, from a small deterministic generator.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

#[test]
#[ignore = "requires Docker, MinIO and the AWS CLI"]
fn s3_push_pull_through_minio() {
    let (user, pass) = fake_creds();
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let lab = Lab {
        name: format!("tidepack-test-{}-{nanos}", std::process::id()),
    };
    let bucket = format!("tidepack-test-{}-{nanos}", std::process::id());
    docker_ok(&["network", "create", &lab.name]);
    docker_ok(&[
        "run",
        "-d",
        "--name",
        &format!("{}-minio", lab.name),
        "--network",
        &lab.name,
        "--tmpfs",
        "/data",
        "-e",
        &format!("MINIO_ROOT_USER={user}"),
        "-e",
        &format!("MINIO_ROOT_PASSWORD={pass}"),
        MINIO_IMAGE,
        "server",
        "/data",
    ]);
    docker_ok(&[
        "run",
        "-d",
        "--name",
        &format!("{}-toxiproxy", lab.name),
        "--network",
        &lab.name,
        "-p",
        "127.0.0.1::22000",
        TOXIPROXY_IMAGE,
    ]);
    let port: u16 = docker_ok(&["port", &format!("{}-toxiproxy", lab.name), "22000"])
        .rsplit(':')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    toxiproxy_cli(
        &lab,
        &[
            "create",
            "-l",
            "0.0.0.0:22000",
            "-u",
            &format!("{}-minio:9000", lab.name),
            "s3",
        ],
    );
    toxiproxy_cli(
        &lab,
        &[
            "toxic",
            "add",
            "-n",
            "latency",
            "-t",
            "latency",
            "-a",
            "latency=200",
            "s3",
        ],
    );
    let started = Instant::now();
    while !http_ok(port, "/minio/health/live") {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "minio never came up"
        );
        std::thread::sleep(Duration::from_millis(500));
    }
    let endpoint = format!("http://127.0.0.1:{port}");

    // Bucket, then the conformance check: create-only and If-Match writes
    // with conditions that do not hold must both be rejected. If they are
    // accepted, the server is unsuitable, not the code.
    let created = aws(
        &endpoint,
        &user,
        &pass,
        &["create-bucket", "--bucket", &bucket],
    );
    assert!(
        created.status.success(),
        "create-bucket: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let env = TestEnv::new();
    let probe = env.root().join("probe.txt");
    fs::write(&probe, b"probe\n").unwrap();
    let probe_text = probe.to_string_lossy().into_owned();
    let first = aws(
        &endpoint,
        &user,
        &pass,
        &[
            "put-object",
            "--bucket",
            &bucket,
            "--key",
            "probe",
            "--body",
            &probe_text,
            "--if-none-match",
            "*",
        ],
    );
    assert!(
        first.status.success(),
        "first conditional put: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    for extra in [
        vec!["--if-none-match", "*"],
        vec!["--if-match", "\"wrong\""],
    ] {
        let mut args = vec![
            "put-object",
            "--bucket",
            &bucket,
            "--key",
            "probe",
            "--body",
            &probe_text,
        ];
        args.extend(extra);
        let rejected = aws(&endpoint, &user, &pass, &args);
        assert!(
            !rejected.status.success(),
            "this server does not support conditional writes ({} was accepted); \
             the server is unsuitable for Tidepack remotes",
            args[args.len() - 2]
        );
    }

    // A laptop pushes; a second machine (its own store made from the
    // bucket's config and key files) pulls and restores.
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    let ws = laptop.workspace("shop-api");
    for n in 0..3u64 {
        write(&ws, &format!("data/{n}.bin"), &noise(n + 3, 2 << 20));
    }
    write(&ws, "src/main.rs", b"fn main() {}\n");
    let run = |env: &TestEnv, dir: &Path, args: &[&str]| -> Output {
        env.cmd()
            .current_dir(dir)
            .args(args)
            .env("AWS_ACCESS_KEY_ID", &user)
            .env("AWS_SECRET_ACCESS_KEY", &pass)
            .env("AWS_DEFAULT_REGION", "us-east-1")
            .env("AWS_ENDPOINT", &endpoint)
            .env("TIDEPACK_ALLOW_HTTP", "1")
            .env_remove("AWS_SESSION_TOKEN")
            .output()
            .unwrap()
    };
    let ok = |env: &TestEnv, dir: &Path, args: &[&str]| -> String {
        let output = run(env, dir, args);
        assert!(
            output.status.success(),
            "tidepack {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    ok(&laptop, &ws, &["init"]);
    let desk_key = {
        let output = run(&desk, desk.root(), &["key", "show"]);
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
    let url = format!("s3://{bucket}/repo1");
    ok(&laptop, &ws, &["remote", "add", "store", &url]);
    ok(&laptop, &ws, &["snap", "-m", "first"]);
    let first_push: Value = serde_json::from_str(&ok(&laptop, &ws, &["push", "--json"])).unwrap();
    assert_eq!(first_push["up_to_date"], false);

    // One reset_peer toxic: the next push may or may not survive it, but
    // the push after removing it must land everything.
    toxiproxy_cli(
        &lab,
        &[
            "toxic",
            "add",
            "-n",
            "resetpeer",
            "-t",
            "reset_peer",
            "-a",
            "timeout=3000",
            "s3",
        ],
    );
    write(&ws, "src/main.rs", b"fn main() { changed(); }\n");
    ok(&laptop, &ws, &["snap", "-m", "second"]);
    let _ = run(&laptop, &ws, &["push"]);
    toxiproxy_cli(&lab, &["toxic", "remove", "-n", "resetpeer", "s3"]);
    let second_push: Value = serde_json::from_str(&ok(&laptop, &ws, &["push", "--json"])).unwrap();
    let third_push: Value = serde_json::from_str(&ok(&laptop, &ws, &["push", "--json"])).unwrap();
    assert_eq!(third_push["up_to_date"], true);
    assert!(
        second_push["bytes_sent"].as_u64().unwrap_or(0)
            < first_push["bytes_sent"].as_u64().unwrap(),
        "second push resent too much: {first_push} then {second_push}"
    );

    // The desk machine makes its store from the bucket, pulls, restores.
    let config_text = fs::read_to_string(ws.join(".tidepack.toml")).unwrap();
    let repo_id: RepoId = config_text
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("id = ")
                .and_then(|rest| rest.split('"').nth(1))
        })
        .unwrap()
        .parse()
        .unwrap();
    let desk_ws = desk.workspace("shop-api");
    fs::copy(ws.join(".tidepack.toml"), desk_ws.join(".tidepack.toml")).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (sealed_config, key_files) = runtime.block_on(async {
        let store = object_store::aws::AmazonS3Builder::new()
            .with_endpoint(endpoint.clone())
            .with_allow_http(true)
            .with_access_key_id(user.clone())
            .with_secret_access_key(pass.clone())
            .with_region("us-east-1")
            .with_bucket_name(bucket.clone())
            .with_conditional_put(object_store::aws::S3ConditionalPut::ETagMatch)
            .build()
            .unwrap();
        let remote = S3Remote::from_store(std::sync::Arc::new(store), "repo1", None);
        let info = remote.hello(repo_id).await.unwrap();
        assert!(info.exists);
        (
            remote.sealed_config().await.unwrap(),
            remote.key_files().await.unwrap(),
        )
    });
    StorageSide::init(
        StoreDirs::new(&desk.paths(), repo_id),
        repo_id,
        &sealed_config,
        &key_files,
    )
    .unwrap();
    let pulled: Value = serde_json::from_str(&ok(&desk, &desk_ws, &["pull", "--json"])).unwrap();
    assert_eq!(pulled["snapshot"], second_push["snapshot"]);
    ok(&desk, &desk_ws, &["restore", "main"]);
    assert_eq!(read_tree(&desk_ws).unwrap(), read_tree(&ws).unwrap());

    // And back again over S3: the desk hands off (its restored config
    // already names the bucket remote), the laptop resumes from the
    // bucket URL into its existing checkout.
    write(&desk_ws, "src/main.rs", b"fn main() { desk(); }\n");
    let back: Value = serde_json::from_str(&ok(&desk, &desk_ws, &["handoff", "--json"])).unwrap();
    assert_eq!(back["released"], true);
    let output = run(&laptop, &ws, &["resume", "shop-api", "--from", &url]);
    assert!(
        output.status.success(),
        "laptop resume over s3: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read(ws.join("src/main.rs")).unwrap(),
        b"fn main() { desk(); }\n"
    );
    assert_eq!(read_tree(&ws).unwrap(), read_tree(&desk_ws).unwrap());

    // A slow line: one pack body takes about a minute, twice the client
    // library's default limit for a whole request, up and then down.
    for (name, direction) in [("slowup", "--upstream"), ("slowdown", "--downstream")] {
        toxiproxy_cli(
            &lab,
            &[
                "toxic",
                "add",
                "-n",
                name,
                "-t",
                "bandwidth",
                "-a",
                "rate=600",
                direction,
                "s3",
            ],
        );
    }
    write(&ws, "data/slow.bin", &noise(99, 30 << 20));
    ok(&laptop, &ws, &["snap", "-m", "slow line"]);
    let pushing = Instant::now();
    ok(&laptop, &ws, &["push"]);
    assert!(
        pushing.elapsed() > Duration::from_secs(35),
        "the line was not slow enough to prove anything"
    );
    let pulling = Instant::now();
    ok(&desk, &desk_ws, &["pull"]);
    assert!(pulling.elapsed() > Duration::from_secs(35));
    for name in ["slowup", "slowdown"] {
        toxiproxy_cli(&lab, &["toxic", "remove", "-n", name, "s3"]);
    }

    ok(&desk, &desk_ws, &["restore", "main"]);
    assert_eq!(read_tree(&desk_ws).unwrap(), read_tree(&ws).unwrap());

    ok(
        &laptop,
        &ws,
        &["snap", "-m", "selected backup before rotation"],
    );
    let before = fs::read(ws.join(".tidepack.toml")).unwrap();
    let overlap = format!("store={url}/nested");
    assert!(
        !run(&laptop, &ws, &["rekey", "--destination", &overlap])
            .status
            .success()
    );
    assert_eq!(fs::read(ws.join(".tidepack.toml")).unwrap(), before);

    let rotated: Value = serde_json::from_str(&ok(
        &laptop,
        &ws,
        &["rekey", "--keep", desk_key.trim(), "--json"],
    ))
    .unwrap();
    let new_id = rotated["new_repository"].as_str().unwrap();
    let old_id = rotated["old_repository"].as_str().unwrap();
    let new_url = format!("{url}-{new_id}");
    assert!(
        fs::read_to_string(ws.join(".tidepack.toml"))
            .unwrap()
            .contains(&new_url)
    );
    let restored = desk.root().join("rotated");
    ok(
        &desk,
        desk.root(),
        &[
            "resume",
            new_id,
            "--from",
            &new_url,
            "--to",
            restored.to_str().unwrap(),
            "--no-sessions",
        ],
    );
    assert_eq!(
        fs::read(restored.join("src/main.rs")).unwrap(),
        fs::read(ws.join("src/main.rs")).unwrap()
    );
    let retirement: Value = serde_json::from_str(&ok(
        &laptop,
        &ws,
        &["gc", "--remote", &url, "--delete-repo", old_id, "--json"],
    ))
    .unwrap();
    assert_eq!(
        retirement["repo_deleted"], false,
        "old packs are within grace"
    );
    assert_eq!(retirement["url"], url);
}
