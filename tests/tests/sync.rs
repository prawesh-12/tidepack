//! Push and pull between machines through real processes: `ssh` (a fake
//! one that runs the remote command locally, as another machine), and
//! `file://`, which runs `tidepack serve` as a child.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use tidepack_store::{KeyFile, RepoId, StorageSide, StoreDirs};
use tidepack_testkit::{TestEnv, read_tree, tidepack_binary};

fn run(env: &TestEnv, dir: &Path, args: &[&str], ssh: Option<&Path>) -> Output {
    let mut command = env.cmd();
    command.current_dir(dir).args(args);
    match ssh {
        Some(script) => command.env("TIDEPACK_SSH_COMMAND", script),
        None => command.env_remove("TIDEPACK_SSH_COMMAND"),
    };
    command.output().unwrap()
}

fn ok(env: &TestEnv, dir: &Path, args: &[&str], ssh: Option<&Path>) -> String {
    let output = run(env, dir, args, ssh);
    assert!(
        output.status.success(),
        "tidepack {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn json(env: &TestEnv, dir: &Path, args: &[&str], ssh: Option<&Path>) -> Value {
    let mut all = args.to_vec();
    all.push("--json");
    serde_json::from_str(&ok(env, dir, &all, ssh)).unwrap()
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

fn env_var(name: &str, value: &Path) -> String {
    format!("export {name}={}\n", quote(value))
}

/// A fake `ssh` that ignores the host and options and runs the remote
/// command the way `devbox` would: with its own home folders and its
/// `tidepack` on `PATH`. With `cut_after`, only that many bytes of the
/// client's stream reach `serve`, as if the connection dropped.
fn fake_ssh(devbox: &TestEnv, name: &str, cut_after: Option<u64>) -> PathBuf {
    let dir = devbox.root().join("bin");
    fs::create_dir_all(&dir).unwrap();
    let link = dir.join("tidepack");
    if !link.exists() {
        std::os::unix::fs::symlink(tidepack_binary(), &link).unwrap();
    }
    let paths = devbox.paths();
    let mut script = String::from("#!/bin/sh\n");
    script.push_str("while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\nshift\n");
    script.push_str(&env_var("HOME", devbox.root()));
    script.push_str(&env_var("TIDEPACK_HOME", paths.home()));
    script.push_str(&env_var("TIDEPACK_CONFIG_DIR", paths.config_dir()));
    script.push_str(&env_var("TIDEPACK_STATE_DIR", paths.state_dir()));
    script.push_str(&env_var("CLAUDE_CONFIG_DIR", paths.claude_config_dir()));
    script.push_str(&env_var("CODEX_HOME", paths.codex_home()));
    script.push_str(&format!("export PATH={}:\"$PATH\"\n", quote(&dir)));
    match cut_after {
        // A streaming forwarder with a byte cap, forwarding each
        // read at once. Buffered variants (head -c on macOS, buffered
        // python reads) can stall the transfer until timeouts fire
        // with nothing landed.
        Some(bytes) => script.push_str(&format!(
            "python3 -c 'import os\nleft={bytes}\nwhile left:\n chunk=os.read(0,min(65536,left))\n if not chunk: break\n os.write(1,chunk); left-=len(chunk)' | sh -c \"$1\"\n"
        )),
        None => script.push_str("exec sh -c \"$1\"\n"),
    }
    let path = dir.join(name);
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// On `to`, an empty store of `from`'s repository: the sealed config and
/// the key files, nothing else (what `resume` makes from a remote).
fn empty_store_like(from: &TestEnv, to: &TestEnv) {
    let home = from.paths().home().to_path_buf();
    let folder = fs::read_dir(&home).unwrap().next().unwrap().unwrap();
    let repo_id: RepoId = folder.file_name().to_str().unwrap().parse().unwrap();
    let source = StoreDirs::new(&from.paths(), repo_id);
    let side = StorageSide::open(source.clone(), repo_id).unwrap().unwrap();
    StorageSide::init(
        StoreDirs::new(&to.paths(), repo_id),
        repo_id,
        side.sealed_config(),
        &KeyFile::read_all(&source).unwrap(),
    )
    .unwrap();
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

fn pack_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension() == Some(OsStr::new("pack")) {
                files.push(path);
            }
        }
    }
    files
}

/// `tidepack push devbox` over ssh starts `serve` there with nothing set
/// up beforehand, and a second machine pulls and restores the exact
/// folder. `serve` never reads devbox's identity: it is unreadable
/// throughout.
#[test]
fn push_over_fake_ssh() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    let devbox = TestEnv::new();
    let ssh = fake_ssh(&devbox, "ssh", None);

    // serve_never_opens_identity: an identity on devbox that can't be read.
    let devbox_config = devbox.paths().config_dir().to_path_buf();
    fs::create_dir_all(&devbox_config).unwrap();
    let identity = devbox_config.join("identity.txt");
    fs::write(&identity, b"not a key").unwrap();
    fs::set_permissions(&identity, fs::Permissions::from_mode(0o000)).unwrap();

    let ws = laptop.workspace("shop-api");
    write(&ws, "src/main.rs", b"fn main() {}\n");
    write(&ws, "assets/logo.bin", &noise(1, 300_000));
    ok(&laptop, &ws, &["init"], None);
    let desk_key = ok(&desk, desk.root(), &["key", "show"], None);
    ok(&laptop, &ws, &["key", "add", desk_key.trim()], None);
    ok(
        &laptop,
        &ws,
        &["remote", "add", "devbox", "ssh://devbox"],
        None,
    );
    ok(&laptop, &ws, &["snap", "-m", "first"], None);
    let pushed = json(&laptop, &ws, &["push"], Some(&ssh));
    assert_eq!(pushed["up_to_date"], false);
    assert!(!pack_files(devbox.paths().home()).is_empty());

    let desk_ws = desk.workspace("shop-api");
    fs::copy(ws.join(".tidepack.toml"), desk_ws.join(".tidepack.toml")).unwrap();
    empty_store_like(&laptop, &desk);
    let pulled = json(&desk, &desk_ws, &["pull", "devbox"], Some(&ssh));
    assert_eq!(pulled["outcome"], "created");
    assert_eq!(pulled["snapshot"], pushed["snapshot"]);
    ok(&desk, &desk_ws, &["restore", "main"], None);
    assert_eq!(read_tree(&desk_ws).unwrap(), read_tree(&ws).unwrap());

    assert_eq!(
        fs::metadata(&identity).unwrap().permissions().mode() & 0o777,
        0,
        "the identity's mode was changed"
    );
    fs::set_permissions(&identity, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::read(&identity).unwrap(), b"not a key");
}

/// The connection drops partway through a push: the push fails, and the
/// next one sends only what didn't land.
#[test]
fn killed_transport_push_resumes() {
    let laptop = TestEnv::new();
    let devbox = TestEnv::new();
    let fresh = TestEnv::new();
    let ws = laptop.workspace("shop-api");
    ok(&laptop, &ws, &["init"], None);
    for n in 0..3u64 {
        write(&ws, &format!("data/{n}.bin"), &noise(n + 10, 2 << 20));
        ok(&laptop, &ws, &["snap", "-m", &format!("part {n}")], None);
    }
    ok(
        &laptop,
        &ws,
        &["remote", "add", "devbox", "ssh://devbox"],
        None,
    );
    let cut = fake_ssh(&devbox, "ssh-cut", Some(3 << 20));
    let output = run(&laptop, &ws, &["push"], Some(&cut));
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("devbox") && stderr.contains("hint:"),
        "{stderr}"
    );
    let landed: u64 = pack_files(devbox.paths().home())
        .iter()
        .map(|path| fs::metadata(path).unwrap().len())
        .sum();
    assert!(landed > 0, "nothing landed before the cut");

    let ssh = fake_ssh(&devbox, "ssh", None);
    let resumed = json(&laptop, &ws, &["push"], Some(&ssh));
    // The same push to an empty remote, for comparison.
    let fresh_ssh = fake_ssh(&fresh, "ssh", None);
    ok(
        &laptop,
        &ws,
        &["remote", "add", "fresh", "ssh://fresh"],
        None,
    );
    let full = json(&laptop, &ws, &["push", "fresh"], Some(&fresh_ssh));
    let sent = resumed["bytes_sent"].as_u64().unwrap();
    let full_bytes = full["bytes_sent"].as_u64().unwrap();
    assert!(
        sent + landed <= full_bytes + (64 << 10),
        "resent landed packs: {sent} + {landed} > {full_bytes}"
    );
    assert_eq!(resumed["snapshot"], full["snapshot"]);
}

/// User story 3: push, change one file, push again: the second push
/// sends a small fraction of the first. Through `file://`, which runs
/// `serve` as a child process.
#[test]
fn story_second_push_small() {
    let env = TestEnv::new();
    let ws = env.workspace("shop-api");
    for n in 0..40u64 {
        write(&ws, &format!("src/mod{n}.rs"), &noise(n, 20_000));
    }
    ok(&env, &ws, &["init"], None);
    let remote_root = env.root().join("nas");
    let url = format!("file://{}", remote_root.display());
    ok(&env, &ws, &["remote", "add", "nas", &url], None);
    ok(&env, &ws, &["snap"], None);
    let first = json(&env, &ws, &["push"], None);

    write(&ws, "src/mod7.rs", b"changed\n");
    ok(&env, &ws, &["snap"], None);
    let second = json(&env, &ws, &["push"], None);
    let (first_bytes, second_bytes) = (
        first["bytes_sent"].as_u64().unwrap(),
        second["bytes_sent"].as_u64().unwrap(),
    );
    assert!(
        second_bytes * 20 < first_bytes,
        "a one-file push sent {second_bytes} of {first_bytes} bytes"
    );
    assert_eq!(second["snapshots"], 1);
    assert_eq!(json(&env, &ws, &["push"], None)["up_to_date"], true);

    write(&ws, "src/mod8.rs", b"changed too\n");
    ok(&env, &ws, &["snap"], None);
    let stdout = ok(&env, &ws, &["push"], None);
    assert!(
        stdout.contains("pushed main to nas: 1 snapshot,"),
        "{stdout}"
    );
}

/// A workspace whose one file holds a fake credential (built at runtime
/// from pieces, never a literal), snapped, with a `file://` remote.
fn secret_workspace(env: &TestEnv) -> (PathBuf, PathBuf, String) {
    let ws = env.workspace("shop-api");
    let secret = format!("{}-{}", "sk", "a".repeat(40));
    write(
        &ws,
        "src/config.ts",
        format!("export const key = \"{secret}\";\n").as_bytes(),
    );
    ok(env, &ws, &["init"], None);
    let remote_root = env.root().join("nas");
    let url = format!("file://{}", remote_root.display());
    ok(env, &ws, &["remote", "add", "nas", &url], None);
    ok(env, &ws, &["snap"], None);
    (ws, remote_root, secret)
}

/// A secret about to leave blocks the push with exit 5, sends nothing,
/// and never prints the secret; `--allow-secret` then lets it through.
#[test]
fn push_blocked_sends_nothing() {
    let env = TestEnv::new();
    let (ws, remote_root, secret) = secret_workspace(&env);

    let output = run(&env, &ws, &["push"], None);
    assert_eq!(
        output.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stderr.contains("push blocked"), "{stderr}");
    assert!(stderr.contains("src/config.ts"), "{stderr}");
    assert!(stderr.contains("openai-key"), "{stderr}");
    assert!(!stderr.contains(&secret), "{stderr}");
    assert!(!stderr.contains(&secret[4..]), "{stderr}");
    assert!(!stdout.contains(&secret[4..]), "{stdout}");
    assert!(
        pack_files(&remote_root).is_empty(),
        "a pack reached the remote"
    );

    // With --json the findings ride along, redacted the same way.
    let output = run(&env, &ws, &["push", "--json"], None);
    assert_eq!(output.status.code(), Some(5));
    let shown: Value = serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).unwrap();
    assert_eq!(shown["blocked"], true);
    assert_eq!(shown["findings"][0]["rule"], "openai-key");
    assert_eq!(shown["findings"][0]["preview"], "sk-a… (43 chars)");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(&secret[4..]));
    assert!(pack_files(&remote_root).is_empty());

    // Allowing the path lets the same push proceed, and says so.
    let output = run(
        &env,
        &ws,
        &["push", "--allow-secret", "src/config.ts"],
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("allowed by the secret allow list"),
        "{stderr}"
    );
    assert!(!stderr.contains(&secret[4..]), "{stderr}");
    assert!(!pack_files(&remote_root).is_empty());
}

/// The `[secrets] allow` list in `.tidepack.toml` lets a finding through
/// for every push, not just one.
#[test]
fn push_allowed_proceeds() {
    let env = TestEnv::new();
    let ws = env.workspace("shop-api");
    let secret = format!("{}-{}", "sk", "b".repeat(40));
    write(
        &ws,
        "src/config.ts",
        format!("export const key = \"{secret}\";\n").as_bytes(),
    );
    ok(&env, &ws, &["init"], None);
    let config = ws.join(".tidepack.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{text}\n[secrets]\nallow = [\"src/config.ts\"]\n"),
    )
    .unwrap();
    let remote_root = env.root().join("nas");
    let url = format!("file://{}", remote_root.display());
    ok(&env, &ws, &["remote", "add", "nas", &url], None);
    ok(&env, &ws, &["snap"], None);
    let output = run(&env, &ws, &["push"], None);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!pack_files(&remote_root).is_empty());
}

fn encode_for_test(path: &Path) -> String {
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                *b as char
            } else {
                '-'
            }
        })
        .collect()
}

/// The handoff story over fake ssh: the laptop hands off to the devbox
/// (whose own store is the ssh remote), the devbox resumes there with
/// its session placed under the new path, works, hands back, and the
/// laptop resumes with the change.
#[test]
fn story_handoff_over_fake_ssh() {
    let laptop = TestEnv::new();
    let devbox = TestEnv::new();
    let ssh = fake_ssh(&devbox, "ssh", None);
    let ws = laptop.workspace("shop-api");
    write(&ws, "a.txt", b"one\n");
    write(
        &laptop
            .paths()
            .claude_config_dir()
            .join("projects")
            .join(encode_for_test(&ws)),
        "sid-1.jsonl",
        format!(
            "{{\"sessionId\":\"sid-1\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"user\",\"message\":{{\"content\":\"lorem\"}}}}\n",
            ws.to_string_lossy()
        )
        .as_bytes(),
    );
    ok(&laptop, &ws, &["init"], None);
    let devbox_key = ok(&devbox, devbox.root(), &["key", "show"], None);
    ok(&laptop, &ws, &["key", "add", devbox_key.trim()], None);
    ok(
        &laptop,
        &ws,
        &["remote", "add", "devbox", "ssh://devbox"],
        None,
    );
    let handed = json(&laptop, &ws, &["handoff"], Some(&ssh));
    assert_eq!(handed["released"], true);

    // On the devbox, its own store (the remote) is found by name.
    let devbox_ws = devbox.workspace("shop-api");
    let output = run(
        &devbox,
        devbox.root(),
        &["resume", "shop-api", "--to", &devbox_ws.to_string_lossy()],
        Some(&ssh),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(devbox_ws.join("a.txt")).unwrap(), b"one\n");
    let devbox_session = devbox
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encode_for_test(&devbox_ws))
        .join("sid-1.jsonl");
    let text = fs::read_to_string(&devbox_session).unwrap();
    assert!(
        text.contains(&format!("\"cwd\":\"{}\"", devbox_ws.to_string_lossy())),
        "{text}"
    );

    write(&devbox_ws, "a.txt", b"devbox work\n");
    let back = json(&devbox, &devbox_ws, &["handoff"], Some(&ssh));
    assert_eq!(back["released"], true);

    let output = run(&laptop, &ws, &["resume", "shop-api"], Some(&ssh));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(ws.join("a.txt")).unwrap(), b"devbox work\n");
}

fn set_machine_name(env: &TestEnv, name: &str) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos() as u128;
    let salt: u64 = name.bytes().map(u64::from).sum();
    let id = format!("{:032x}", nanos.wrapping_add(u128::from(salt)));
    let config = env.paths().config_dir().to_path_buf();
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("machine.toml"),
        format!("id = \"{id}\"\nname = \"{name}\"\n"),
    )
    .unwrap();
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn spawn_cli(
    env: &TestEnv,
    dir: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> std::process::Child {
    let mut command = env.command(&tidepack_binary());
    command
        .current_dir(dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.spawn().unwrap()
}

/// Promise 5 under concurrency: two machines pushing to one remote, a
/// hook-style snapper, and gc (local and remote, grace waived for the
/// test) all looping with random sleeps and random kills. Afterwards
/// verify passes and every snapshot of every ref reads back complete.
/// Runs with `TIDEPACK_SLOW_TESTS=1`; duration from
/// `TIDEPACK_GC_TORTURE_SECS` (default 45).
#[test]
fn gc_push_snap_torture() {
    if std::env::var_os("TIDEPACK_SLOW_TESTS").is_none_or(|value| value != "1") {
        eprintln!("skipped: set TIDEPACK_SLOW_TESTS=1 to run");
        return;
    }
    let secs: u64 = std::env::var("TIDEPACK_GC_TORTURE_SECS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(45);
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let ws = laptop.workspace("shop-api");
    write(&ws, "a.txt", b"seed\n");
    ok(&laptop, &ws, &["init"], None);
    let desk_key = ok(&desk, desk.root(), &["key", "show"], None);
    ok(&laptop, &ws, &["key", "add", desk_key.trim()], None);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(&laptop, &ws, &["remote", "add", "store", &url], None);
    ok(&laptop, &ws, &["snap", "-m", "seed"], None);
    ok(&laptop, &ws, &["push"], None);

    // The desk machine gets the same repository and workspace.
    let desk_ws = desk.workspace("shop-api");
    fs::copy(ws.join(".tidepack.toml"), desk_ws.join(".tidepack.toml")).unwrap();
    empty_store_like(&laptop, &desk);
    let pulled = json(&desk, &desk_ws, &["pull", "store"], None);
    assert_eq!(pulled["outcome"], "created");

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    std::thread::scope(|scope| {
        // Hook-style snapper on the laptop.
        {
            let stop = stop.clone();
            let env = &laptop;
            let ws = &ws;
            scope.spawn(move || {
                let mut rng = Rng(0xA11CE);
                let mut n = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    n += 1;
                    fs::write(ws.join("work.txt"), format!("turn {n}\n")).unwrap();
                    let mut child = env
                        .command(&tidepack_binary())
                        .current_dir(ws)
                        .args(["snap", "--hook", "claude", "--quiet"])
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .unwrap();
                    {
                        use std::io::Write;
                        let payload = format!(
                            "{{\"cwd\":\"{}\",\"session_id\":\"sid-torture\"}}",
                            ws.to_string_lossy()
                        );
                        let _ = child.stdin.take().unwrap().write_all(payload.as_bytes());
                    }
                    let _ = child.wait();
                    std::thread::sleep(std::time::Duration::from_millis(30 + rng.below(120)));
                }
            });
        }
        // One pusher per machine, with random kills.
        for (env, folder, seed) in [(&laptop, &ws, 0xB0B1u64), (&desk, &desk_ws, 0xC0FFEE)] {
            let stop = stop.clone();
            scope.spawn(move || {
                let mut rng = Rng(seed);
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut child = spawn_cli(env, folder, &["push", "store"], &[]);
                    if rng.below(4) == 0 {
                        std::thread::sleep(std::time::Duration::from_millis(10 + rng.below(60)));
                        let _ = child.kill();
                    }
                    let _ = child.wait();
                    std::thread::sleep(std::time::Duration::from_millis(20 + rng.below(150)));
                }
            });
        }
        // Gc, locally and remotely, grace waived for the test.
        {
            let stop = stop.clone();
            let env = &laptop;
            let ws = &ws;
            scope.spawn(move || {
                let mut rng = Rng(0x6C0D);
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut child = spawn_cli(
                        env,
                        ws,
                        &["gc", "--remote", "store"],
                        &[("TIDEPACK_GC_TEST_GRACE_MS", "0")],
                    );
                    if rng.below(5) == 0 {
                        std::thread::sleep(std::time::Duration::from_millis(10 + rng.below(50)));
                        let _ = child.kill();
                    }
                    let _ = child.wait();
                    let mut local =
                        spawn_cli(env, ws, &["gc"], &[("TIDEPACK_GC_TEST_GRACE_MS", "0")]);
                    if rng.below(4) == 0 {
                        std::thread::sleep(std::time::Duration::from_millis(10 + rng.below(50)));
                        let _ = local.kill();
                    }
                    let _ = local.wait();
                    std::thread::sleep(std::time::Duration::from_millis(50 + rng.below(200)));
                }
            });
        }
        while std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    // Settle: one clean remote gc, then verify and read everything back.
    let settled = {
        let mut last = None;
        for _ in 0..2 {
            let mut cmd = laptop.cmd();
            last = Some(
                cmd.current_dir(&ws)
                    .args(["gc", "--remote", "store"])
                    .env("TIDEPACK_GC_TEST_GRACE_MS", "0")
                    .output()
                    .unwrap(),
            );
        }
        last.unwrap()
    };
    assert!(
        settled.status.success(),
        "{}",
        String::from_utf8_lossy(&settled.stderr)
    );
    let verify = run(&laptop, &ws, &["verify", "--read-data"], None);
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );

    // Every snapshot row in the laptop store reads back completely:
    // snapshot object, both trees, and every chunk they name.
    let identity = tidepack_store::load_or_create_identity(laptop.paths().config_dir()).unwrap();
    let repo_id: tidepack_store::RepoId = {
        let text = fs::read_to_string(ws.join(".tidepack.toml")).unwrap();
        text.lines()
            .find_map(|line| {
                line.trim()
                    .strip_prefix("id = ")
                    .and_then(|rest| rest.split('"').nth(1))
            })
            .unwrap()
            .parse()
            .unwrap()
    };
    let store =
        tidepack_store::Store::open(&laptop.paths(), repo_id, &[Box::new(identity)]).unwrap();
    let rows = store.db().snapshot_rows_all().unwrap();
    assert!(rows.len() > 2, "torture made only {} snapshots", rows.len());
    for row in &rows {
        let snapshot = store.get_snapshot(&row.id).unwrap();
        let mut stack = vec![snapshot.root];
        stack.extend(snapshot.sessions);
        let mut seen = std::collections::HashSet::new();
        while let Some(tree_id) = stack.pop() {
            if !seen.insert(tree_id) {
                continue;
            }
            let tree = store.get_tree(&tree_id).unwrap();
            for entry in tree.entries() {
                match entry {
                    tidepack_core::Entry::Dir { tree, .. } => stack.push(*tree),
                    tidepack_core::Entry::File { chunks, .. } => {
                        for chunk in chunks {
                            store.get(chunk).unwrap();
                        }
                    }
                    tidepack_core::Entry::Symlink { .. } => {}
                }
            }
        }
    }
    // And a fresh pull of main still lands.
    let pulled = run(&desk, &desk_ws, &["pull", "store"], None);
    assert!(
        pulled.status.success(),
        "{}",
        String::from_utf8_lossy(&pulled.stderr)
    );
}

/// The two-machine story through the CLI: the devbox takes the workspace
/// (its store is the remote the laptop pushes to) and keeps working; a
/// laptop that never heard pushes, is fenced off with exit code 3, and
/// its snapshot is kept under a side ref. The devbox's main is untouched.
#[test]
fn stale_laptop_is_fenced_off() {
    let laptop = TestEnv::new();
    let devbox = TestEnv::new();
    let ssh = fake_ssh(&devbox, "ssh", None);
    let ws = laptop.workspace("shop-api");
    write(&ws, "a.txt", b"one\n");
    ok(&laptop, &ws, &["init"], None);
    let devbox_key = ok(&devbox, devbox.root(), &["key", "show"], None);
    ok(&laptop, &ws, &["key", "add", devbox_key.trim()], None);
    ok(
        &laptop,
        &ws,
        &["remote", "add", "devbox", "ssh://devbox"],
        None,
    );
    ok(&laptop, &ws, &["snap"], None);
    ok(&laptop, &ws, &["push"], Some(&ssh));

    // On the devbox, the store the laptop pushed to is its own.
    let devbox_ws = devbox.workspace("shop-api");
    fs::copy(ws.join(".tidepack.toml"), devbox_ws.join(".tidepack.toml")).unwrap();
    let here = format!("file://{}", devbox.paths().home().display());
    ok(&devbox, &devbox_ws, &["remote", "add", "here", &here], None);
    let taken = json(&devbox, &devbox_ws, &["take", "here"], None);
    assert_eq!(taken["fence"], 1);
    assert_eq!(taken["previous_owner_name"], Value::Null);
    write(&devbox_ws, "a.txt", b"devbox's work\n");
    let devbox_snap = json(&devbox, &devbox_ws, &["snap"], None);
    assert_eq!(
        devbox_snap["side_ref"],
        Value::Null,
        "the owner's snapshot moves main"
    );

    // The laptop never heard about it.
    write(&ws, "a.txt", b"stale laptop\n");
    let stale = json(&laptop, &ws, &["snap"], None);
    let output = run(&laptop, &ws, &["push"], Some(&ssh));
    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("main was handed off") && stderr.contains("hint:"),
        "{stderr}"
    );

    let refs = json(&devbox, &devbox_ws, &["refs", "here"], None);
    let refs = refs["refs"].as_array().unwrap();
    let by_name = |name: &str| refs.iter().find(|r| r["name"] == name).cloned();
    let main = by_name("main").unwrap();
    assert_eq!(main["snapshot"], devbox_snap["snapshot"]);
    assert_eq!(main["fence"], 1);
    let side: Vec<_> = refs
        .iter()
        .filter(|r| r["name"].as_str().unwrap().starts_with("main@"))
        .collect();
    assert_eq!(side.len(), 1, "{refs:?}");
    assert_eq!(side[0]["snapshot"], stale["snapshot"]);
    let side_name = side[0]["name"].as_str().unwrap();
    assert!(stderr.contains(side_name), "{stderr}");

    // The laptop now knows: its next snapshot goes to that side ref, and
    // it says so.
    write(&ws, "a.txt", b"later\n");
    let later = run(&laptop, &ws, &["snap", "--json"], None);
    assert!(later.status.success());
    let report: Value = serde_json::from_slice(&later.stdout).unwrap();
    assert_eq!(report["side_ref"], side_name);
    let warning = String::from_utf8_lossy(&later.stderr);
    assert!(
        warning.contains("was handed off to") && warning.contains(side_name),
        "{warning}"
    );
}
