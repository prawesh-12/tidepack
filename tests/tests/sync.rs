//! Push and pull between machines through real processes: `ssh` (a fake
//! one that runs the remote command locally, as another machine), and
//! `file://`, which runs `tidepack serve` as a child.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tidepack_core::RefName;
use tidepack_store::{KeyFile, RepoId, StorageSide, Store, StoreDirs, StoreError, StoreLock};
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

/// Like [`fake_ssh`], but the `block_at`-th connection touches `ready` and
/// then waits for `go` before running the remote command. A test uses this
/// to change the remote between two client operations without sleeping in
/// production code.
fn fake_ssh_blocking(
    devbox: &TestEnv,
    name: &str,
    block_at: u32,
    ready: &Path,
    go: &Path,
) -> PathBuf {
    let dir = devbox.root().join("bin");
    fs::create_dir_all(&dir).unwrap();
    let link = dir.join("tidepack");
    if !link.exists() {
        std::os::unix::fs::symlink(tidepack_binary(), &link).unwrap();
    }
    let paths = devbox.paths();
    let count = devbox.root().join(format!("{name}.count"));
    let mut script = String::from("#!/bin/sh\n");
    script.push_str("while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\nshift\n");
    script.push_str(&env_var("HOME", devbox.root()));
    script.push_str(&env_var("TIDEPACK_HOME", paths.home()));
    script.push_str(&env_var("TIDEPACK_CONFIG_DIR", paths.config_dir()));
    script.push_str(&env_var("TIDEPACK_STATE_DIR", paths.state_dir()));
    script.push_str(&env_var("CLAUDE_CONFIG_DIR", paths.claude_config_dir()));
    script.push_str(&env_var("CODEX_HOME", paths.codex_home()));
    script.push_str(&format!("export PATH={}:\"$PATH\"\n", quote(&dir)));
    script.push_str(&format!(
        "n=$(cat {} 2>/dev/null || echo 0)\nn=$((n + 1))\nprintf '%s' \"$n\" > {}\n\
         if [ \"$n\" -eq {block_at} ]; then\n  : > {}\n  while [ ! -e {} ]; do sleep 0.01; done\nfi\n",
        quote(&count),
        quote(&count),
        quote(ready),
        quote(go),
    ));
    script.push_str("exec sh -c \"$1\"\n");
    let path = dir.join(name);
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn wait_for_gate(child: &mut std::process::Child, path: &Path, stderr_path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if path.exists() {
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            let stderr = fs::read_to_string(stderr_path).unwrap_or_default();
            panic!("receiver exited {status} before the gate: {stderr}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Releases a blocked fake-ssh connection even when an assertion fails.
struct Gate(PathBuf);

impl Drop for Gate {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, b"");
    }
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
    // Both remotes before any push, so both get the same head.
    ok(
        &laptop,
        &ws,
        &["remote", "add", "fresh", "ssh://fresh"],
        None,
    );
    let cut = fake_ssh(&devbox, "ssh-cut", Some(3 << 20));
    let output = run(&laptop, &ws, &["push", "devbox"], Some(&cut));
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
    let resumed = json(&laptop, &ws, &["push", "devbox"], Some(&ssh));
    // The same push to an empty remote, for comparison.
    let fresh_ssh = fake_ssh(&fresh, "ssh", None);
    let full = json(&laptop, &ws, &["push", "fresh"], Some(&fresh_ssh));
    let sent = resumed["bytes_sent"].as_u64().unwrap();
    let full_bytes = full["bytes_sent"].as_u64().unwrap();
    assert!(
        sent + landed <= full_bytes + (64 << 10),
        "resent landed packs: {sent} + {landed} > {full_bytes}"
    );
    assert_eq!(resumed["snapshot"], full["snapshot"]);
}

/// A guided apply cut off during pack upload died before its CAS:
/// the plan closes as aborted (definite), never unknown, and a
/// fresh apply over a healthy connection still releases exactly once.
#[test]
fn apply_cut_during_upload_aborts_definite() {
    let laptop = TestEnv::new();
    let devbox = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    let ws = laptop.workspace("shop-api");
    write(&ws, "a.txt", b"one\n");
    for n in 0..3u64 {
        write(&ws, &format!("data/{n}.bin"), &noise(n + 10, 2 << 20));
    }
    let started = json(&laptop, &ws, &["init"], None);
    let repo = started["repository"].as_str().unwrap().to_owned();
    let devbox_key = ok(&devbox, devbox.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    ok(&laptop, &ws, &["key", "add", &devbox_key], None);
    ok(
        &laptop,
        &ws,
        &["remote", "add", "devbox", "ssh://devbox"],
        None,
    );
    let ssh = fake_ssh(&devbox, "ssh", None);
    let prepared = json(
        &laptop,
        &ws,
        &["handoff", "devbox", "--prepare"],
        Some(&ssh),
    );
    let op = prepared["operation_id"].as_str().unwrap().to_owned();

    let cut = fake_ssh(&devbox, "ssh-cut-apply", Some(3 << 20));
    let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], &cut, "yes");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let record_path = laptop
        .paths()
        .state_dir()
        .join("operations")
        .join(&repo)
        .join(format!("{op}.json"));
    let record: Value = serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
    assert_eq!(record["stage"], "Aborted", "{record} stderr={stderr}");

    // Control: a fresh plan over a healthy connection releases once.
    let prepared = json(
        &laptop,
        &ws,
        &["handoff", "devbox", "--prepare"],
        Some(&ssh),
    );
    let op = prepared["operation_id"].as_str().unwrap().to_owned();
    let applied = json_confirm(&laptop, &ws, &["handoff", "--apply", &op], &ssh, "yes");
    assert_eq!(applied["released"], true, "{applied}");
    let refs = json(&laptop, &ws, &["refs", "devbox"], Some(&ssh));
    let main = listed_ref(&refs, "main");
    assert_eq!(main["version"], 1);
    assert_eq!(main["fence"], 1);
}

/// The devbox is the laptop's remote and has no route back to it. The
/// devbox releases in its own store with `handoff --here`, and the laptop
/// picks the work up with a plain `resume`: no force, no second remote.
#[test]
fn story_return_without_route() {
    let (laptop, devbox) = (TestEnv::new(), TestEnv::new());
    let ws = laptop.workspace("shop-api");
    write(&ws, "notes.txt", b"one\n");
    let repo = json(&laptop, &ws, &["init"], None)["repository"]
        .as_str()
        .unwrap()
        .to_owned();
    let devbox_key = ok(&devbox, devbox.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    ok(&laptop, &ws, &["key", "add", &devbox_key], None);
    ok(
        &laptop,
        &ws,
        &["remote", "add", "devbox", "ssh://devbox"],
        None,
    );
    let ssh = fake_ssh(&devbox, "ssh", None);
    // The restored config names `ssh://devbox`, which the devbox itself
    // cannot reach; never let a test fall through to the real ssh.
    let no_route = Path::new("/bin/false");
    let dev_ws = devbox.root().join("shop");
    let error_of = |env: &TestEnv, dir: &Path, args: &[&str], ssh: &Path| {
        let mut all = args.to_vec();
        all.push("--json");
        let output = run(env, dir, &all, Some(ssh));
        let object: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "{args:?}: {error}: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output.status.code(), object["error"]["reason"].clone())
    };
    let local_main = |env: &TestEnv, dir: &Path| {
        listed_ref(&json(env, dir, &["refs"], Some(no_route)), "main").clone()
    };

    // The laptop decides this ref on the devbox, not in its own store.
    ok(&laptop, &ws, &["handoff", "devbox"], Some(&ssh));
    let before = local_main(&laptop, &ws);
    assert_eq!(
        error_of(&laptop, &ws, &["handoff", "--here"], &ssh),
        (Some(3), "synced_elsewhere".into())
    );
    assert_eq!(local_main(&laptop, &ws), before);

    let to = dev_ws.to_str().unwrap();
    ok(
        &devbox,
        devbox.root(),
        &["resume", &repo, "--ref", "main", "--to", to],
        Some(no_route),
    );

    // A secret blocks the release: the owner stays.
    let secret = format!("{}-{}", "sk", "a".repeat(40));
    write(
        &dev_ws,
        "key.ts",
        format!("const k = \"{secret}\";\n").as_bytes(),
    );
    let blocked = run(
        &devbox,
        &dev_ws,
        &["handoff", "--here", "--json"],
        Some(no_route),
    );
    assert_eq!(blocked.status.code(), Some(5));
    let blocked: Value = serde_json::from_slice(&blocked.stdout).unwrap();
    assert_eq!(blocked["blocked"], true, "{blocked}");
    assert!(!blocked.to_string().contains(&secret[4..]), "{blocked}");
    assert!(local_main(&devbox, &dev_ws)["owner"].is_string());
    fs::remove_file(dev_ws.join("key.ts")).unwrap();
    write(&dev_ws, "notes.txt", b"one\ntwo\n");

    let owned = local_main(&devbox, &dev_ws);
    let released = json(
        &devbox,
        &dev_ws,
        &["handoff", "--here", "--allow-secret", "key.ts"],
        Some(no_route),
    );
    let fence = owned["fence"].as_u64().unwrap() + 1;
    assert_eq!(released["released"], true, "{released}");
    assert_eq!(released["fence"], fence, "{released}");
    assert!(released["remote"].is_null(), "{released}");
    assert_eq!(
        released["resume_argv"],
        serde_json::json!(["resume", repo, "--ref", "main"])
    );
    let row = local_main(&devbox, &dev_ws);
    assert!(row["owner"].is_null(), "{row}");

    // Again with nothing new: the same release, no second fence.
    let again = json(&devbox, &dev_ws, &["handoff", "--here"], Some(no_route));
    assert_eq!(again["fence"], fence, "{again}");
    assert_eq!(local_main(&devbox, &dev_ws), row);

    // The laptop can tell that work is waiting, and how to fetch it.
    let ready = json(&laptop, &ws, &["ready", "devbox"], Some(&ssh));
    assert_eq!(ready["next_action"], "resume", "{ready}");
    assert_eq!(ready["resume_argv"], released["resume_argv"], "{ready}");

    let argv: Vec<String> = serde_json::from_value(ready["resume_argv"].clone()).unwrap();
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    let resumed = json(&laptop, &ws, &argv, Some(&ssh));
    assert!(resumed["saved_ref"].is_null(), "{resumed}");
    assert_eq!(fs::read(ws.join("notes.txt")).unwrap(), b"one\ntwo\n");
    let ready = json(&laptop, &ws, &["ready", "devbox"], Some(&ssh));
    assert_eq!(ready["remote"]["owner"], "self", "{ready}");
    assert!(ready["resume_argv"].is_null(), "{ready}");

    // The devbox no longer owns the ref, so it cannot release it, and
    // its later work goes to a side ref.
    let claimed = local_main(&devbox, &dev_ws);
    assert_eq!(
        error_of(&devbox, &dev_ws, &["handoff", "--here"], no_route),
        (Some(3), "owned_elsewhere".into())
    );
    write(&dev_ws, "notes.txt", b"late\n");
    assert_eq!(
        error_of(&devbox, &dev_ws, &["handoff", "--here"], no_route),
        (Some(3), "owned_elsewhere".into())
    );
    assert_eq!(local_main(&devbox, &dev_ws), claimed);

    // Out and back again, so the second trip works like the first.
    write(&ws, "notes.txt", b"three\n");
    ok(&laptop, &ws, &["handoff", "devbox"], Some(&ssh));
    ok(&devbox, &dev_ws, &["resume", &repo], Some(no_route));
    assert_eq!(fs::read(dev_ws.join("notes.txt")).unwrap(), b"three\n");
    write(&dev_ws, "notes.txt", b"four\n");
    ok(&devbox, &dev_ws, &["handoff", "--here"], Some(no_route));
    ok(&laptop, &ws, &["resume", &repo], Some(&ssh));
    assert_eq!(fs::read(ws.join("notes.txt")).unwrap(), b"four\n");
}

/// Work that started here was never scanned, even if this machine once
/// resumed its own ref: `--here` must not take that for work another
/// machine handed over.
#[test]
fn handoff_here_scans_own_work() {
    let env = TestEnv::new();
    let ws = env.workspace("shop-api");
    let secret = format!("{}-{}", "sk", "a".repeat(40));
    write(
        &ws,
        "key.ts",
        format!("const k = \"{secret}\";\n").as_bytes(),
    );
    ok(&env, &ws, &["init"], None);
    ok(&env, &ws, &["snap"], None);
    ok(&env, &ws, &["resume"], None);
    let blocked = run(&env, &ws, &["handoff", "--here"], None);
    assert_eq!(
        blocked.status.code(),
        Some(5),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    let refs = json(&env, &ws, &["refs"], None);
    assert!(listed_ref(&refs, "main")["owner"].is_string(), "{refs}");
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

/// Pairing lookup failures: a missing remote binary, noise before the
/// JSON, a refused login, an unsupported recipient, and a key forced to
/// `serve` all leave the reader list, the remotes, and the pairing
/// records exactly as they were.
#[test]
#[expect(
    deprecated,
    reason = "the unsupported-recipient row needs a classic recipient to prove it is refused"
)]
fn pair_compute_host() {
    #[derive(Clone, Copy, Debug)]
    enum Row {
        MissingTool,
        NoisyStdout,
        RefusedLogin,
        UnsupportedRecipient,
        ForcedServe,
        HeldStdout,
    }
    for row in [
        Row::MissingTool,
        Row::NoisyStdout,
        Row::RefusedLogin,
        Row::UnsupportedRecipient,
        Row::ForcedServe,
        Row::HeldStdout,
    ] {
        let laptop = TestEnv::new();
        let devbox = TestEnv::new();
        set_machine_name(&laptop, "laptop");
        set_machine_name(&devbox, "devbox");
        let ws = laptop.workspace("shop-api");
        write(&ws, "a.txt", b"one\n");
        let started = json(&laptop, &ws, &["init"], None);
        let repo_id = started["repository"].as_str().unwrap().to_owned();
        let recipient = ok(&devbox, devbox.root(), &["key", "show"], None)
            .trim()
            .to_owned();
        let keys_before = json(&laptop, &ws, &["key", "list"], None)["keys"]
            .as_array()
            .unwrap()
            .len();

        let script = match row {
            Row::RefusedLogin => {
                let path = laptop.root().join("refuse-ssh");
                fs::write(&path, "#!/bin/sh\nexit 1\n").unwrap();
                fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
                path
            }
            Row::MissingTool => {
                // The remote command runs with an empty PATH: no tidepack.
                let base = fake_ssh(&devbox, "ssh-missing-tool", None);
                let text = fs::read_to_string(&base).unwrap();
                let empty = devbox.root().join("empty-path");
                fs::create_dir_all(&empty).unwrap();
                let text = text.replace(
                    "exec sh -c",
                    &format!("export PATH={}\nexec /bin/sh -c", quote(&empty)),
                );
                fs::write(&base, text).unwrap();
                base
            }
            Row::NoisyStdout => {
                let base = fake_ssh(&devbox, "ssh-noisy", None);
                let link = devbox.root().join("bin").join("tidepack");
                let _ = fs::remove_file(&link);
                fs::write(
                    &link,
                    format!(
                        "#!/bin/sh\necho junk-out-of-band\nexec {} \"$@\"\n",
                        quote(&tidepack_binary())
                    ),
                )
                .unwrap();
                fs::set_permissions(&link, PermissionsExt::from_mode(0o755)).unwrap();
                base
            }
            Row::HeldStdout => {
                // A descendant inherits stdout and holds it open long
                // past the lookup timeout: the whole lookup (reader
                // included) must still stop at the deadline.
                let path = laptop.root().join("held-stdout-ssh");
                fs::write(
                    &path,
                    format!(
                        "#!/bin/sh\nprintf '%s\\n' '{{\"recipient\":\"{recipient}\"}}'\n(sleep 40) &\nexit 0\n"
                    ),
                )
                .unwrap();
                fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
                path
            }
            Row::UnsupportedRecipient => {
                let base = fake_ssh(&devbox, "ssh-classic", None);
                let link = devbox.root().join("bin").join("tidepack");
                let _ = fs::remove_file(&link);
                let classic = age::x25519::Identity::generate().to_public().to_string();
                fs::write(
                    &link,
                    format!("#!/bin/sh\nprintf '%s\\n' '{{\"recipient\":\"{classic}\"}}'\n"),
                )
                .unwrap();
                fs::set_permissions(&link, PermissionsExt::from_mode(0o755)).unwrap();
                base
            }
            Row::ForcedServe => {
                // The far side ignores the requested command and speaks
                // the storage protocol instead, as a forced-command key
                // would: no recipient ever comes back.
                let base = fake_ssh(&devbox, "ssh-forced", None);
                let text = fs::read_to_string(&base).unwrap();
                let text = text.replace(
                    "exec sh -c \"$1\"",
                    &format!(
                        "exec {} serve --stdio --root {} </dev/null",
                        quote(&tidepack_binary()),
                        quote(devbox.paths().home())
                    ),
                );
                fs::write(&base, text).unwrap();
                base
            }
        };

        let started_at = std::time::Instant::now();
        let output = run(
            &laptop,
            &ws,
            &[
                "pair",
                "devbox",
                "--ssh",
                "devbox",
                "--expect-recipient",
                &recipient,
            ],
            Some(&script),
        );
        let elapsed = started_at.elapsed();
        if matches!(row, Row::HeldStdout) {
            assert!(
                elapsed < Duration::from_secs(35),
                "lookup outlived its bound: {elapsed:?}"
            );
        }
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{row:?}: {stderr}");
        assert!(
            stderr.contains("nothing was enrolled")
                || stderr.contains("could not run ssh")
                || stderr.contains("not a post-quantum age recipient"),
            "{row:?}: {stderr}"
        );
        assert!(
            !stderr.contains("junk-out-of-band") && !stderr.contains("not found"),
            "{row:?}: host output leaked: {stderr}"
        );

        // Reader list, remotes, and pairing record all unchanged.
        let keys_after = json(&laptop, &ws, &["key", "list"], None)["keys"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(keys_after, keys_before, "{row:?}");
        let remotes = json(&laptop, &ws, &["remote", "list"], None);
        assert!(
            remotes["remotes"].as_array().unwrap().is_empty(),
            "{row:?}: {remotes}"
        );
        let record = laptop
            .paths()
            .state_dir()
            .join("pairings")
            .join(&repo_id)
            .join("devbox.json");
        assert!(!record.exists(), "{row:?}: pairing record written");
    }
}

/// `tidepack` built with the test-only confirm seam, once per process.
fn confirm_binary() -> &'static Path {
    static BINARY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BINARY.get_or_init(|| {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map_or_else(|| workspace.join("target"), PathBuf::from)
            .join("confirm-env");
        let status = std::process::Command::new(env!("CARGO"))
            .current_dir(workspace)
            .args([
                "build",
                "--quiet",
                "-p",
                "tidepack-cli",
                "--features",
                "confirm-env",
            ])
            .arg("--target-dir")
            .arg(&target)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "building tidepack with confirm-env failed"
        );
        target.join("debug").join("tidepack")
    })
}

fn run_confirm(
    env: &TestEnv,
    dir: &Path,
    args: &[&str],
    ssh_script: &Path,
    answer: &str,
) -> Output {
    env.command(confirm_binary())
        .current_dir(dir)
        .args(args)
        .env("TIDEPACK_SSH_COMMAND", ssh_script)
        .env("TIDEPACK_TEST_CONFIRM", answer)
        .output()
        .unwrap()
}

fn json_confirm(
    env: &TestEnv,
    dir: &Path,
    args: &[&str],
    ssh_script: &Path,
    answer: &str,
) -> Value {
    let mut all = args.to_vec();
    all.push("--json");
    let output = run_confirm(env, dir, &all, ssh_script, answer);
    assert!(
        output.status.success(),
        "tidepack {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&String::from_utf8(output.stdout).unwrap()).unwrap()
}

fn pairing_record(env: &TestEnv, repo: &str, name: &str) -> Value {
    let path = env
        .paths()
        .state_dir()
        .join("pairings")
        .join(repo)
        .join(format!("{name}.json"));
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn key_count(env: &TestEnv, ws: &Path) -> usize {
    json(env, ws, &["key", "list"], None)["keys"]
        .as_array()
        .unwrap()
        .len()
}

/// Binding changes: a declined prompt enrolls nothing, an accepted one
/// enrolls, a changed key or endpoint is a conflict that leaves the
/// record untouched, an interrupted setup finishes on retry without a
/// second wrap, a restored config's `remote_bin` is never executed for
/// the lookup, and an unenrolled identity cannot open the store.
#[test]
fn pair_binding_changes() {
    // Declined, then accepted, then changed key and changed endpoint.
    let laptop = TestEnv::new();
    let devbox = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&devbox, "devbox");
    let ssh = fake_ssh(&devbox, "ssh", None);
    let ws = laptop.workspace("shop-api");
    write(&ws, "a.txt", b"one\n");
    let started = json(&laptop, &ws, &["init"], None);
    let repo_id = started["repository"].as_str().unwrap().to_owned();
    let recipient = ok(&devbox, devbox.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    let own_keys = key_count(&laptop, &ws);

    let declined = run_confirm(
        &laptop,
        &ws,
        &["pair", "devbox", "--ssh", "devbox"],
        &ssh,
        "no",
    );
    let declined_stderr = String::from_utf8_lossy(&declined.stderr).into_owned();
    assert_eq!(declined.status.code(), Some(1), "{declined_stderr}");
    assert!(
        declined_stderr.contains("offers this public key"),
        "{declined_stderr}"
    );
    assert!(declined_stderr.contains("declined"), "{declined_stderr}");
    assert_eq!(key_count(&laptop, &ws), own_keys);
    assert!(
        json(&laptop, &ws, &["remote", "list"], None)["remotes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        !laptop
            .paths()
            .state_dir()
            .join("pairings")
            .join(&repo_id)
            .join("devbox.json")
            .exists()
    );

    let paired = json_confirm(
        &laptop,
        &ws,
        &["pair", "devbox", "--ssh", "devbox"],
        &ssh,
        "yes",
    );
    assert_eq!(paired["state"], "paired");
    assert_eq!(
        pairing_record(&laptop, &repo_id, "devbox")["stage"],
        "complete"
    );
    assert_eq!(
        pairing_record(&laptop, &repo_id, "devbox")["recipient"],
        recipient
    );
    assert_eq!(key_count(&laptop, &ws), own_keys + 1);

    // The expected-recipient check fires even when already paired:
    // an unchanged binding never silently accepts a different key.
    let other = TestEnv::new();
    let other_recipient = ok(&other, other.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    let wrong_expect = run(
        &laptop,
        &ws,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &other_recipient,
        ],
        Some(&ssh),
    );
    let wrong_stderr = String::from_utf8_lossy(&wrong_expect.stderr).into_owned();
    assert_eq!(wrong_expect.status.code(), Some(1), "{wrong_stderr}");
    assert!(
        wrong_stderr.contains("not the expected recipient"),
        "{wrong_stderr}"
    );
    assert_eq!(key_count(&laptop, &ws), own_keys + 1);

    // A missing remote entry is repaired with the known wrap: no
    // second wrap is enrolled for the same recipient.
    let key_before_repair = pairing_record(&laptop, &repo_id, "devbox")["key_id"].clone();
    ok(&laptop, &ws, &["remote", "remove", "devbox"], None);
    assert!(
        json(&laptop, &ws, &["remote", "list"], None)["remotes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let repaired = json(
        &laptop,
        &ws,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &recipient,
        ],
        Some(&ssh),
    );
    assert_eq!(repaired["state"], "paired", "{repaired}");
    assert_eq!(repaired["key_id"], key_before_repair, "{repaired}");
    assert_eq!(
        key_count(&laptop, &ws),
        own_keys + 1,
        "repair enrolled anew"
    );

    // The devbox identity is replaced: its key changed under the binding.
    fs::remove_file(devbox.paths().config_dir().join("identity.txt")).unwrap();
    let recipient2 = ok(&devbox, devbox.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    assert_ne!(recipient2, recipient);
    let changed_key = run(
        &laptop,
        &ws,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &recipient2,
        ],
        Some(&ssh),
    );
    assert_eq!(
        changed_key.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&changed_key.stderr)
    );
    assert_eq!(
        pairing_record(&laptop, &repo_id, "devbox")["recipient"],
        recipient
    );
    assert_eq!(key_count(&laptop, &ws), own_keys + 1);

    // The endpoint changed under the same name.
    let changed_url = run(
        &laptop,
        &ws,
        &[
            "pair",
            "devbox",
            "--ssh",
            "otherhost",
            "--expect-recipient",
            &recipient,
        ],
        Some(&ssh),
    );
    assert_eq!(
        changed_url.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&changed_url.stderr)
    );
    assert_eq!(
        pairing_record(&laptop, &repo_id, "devbox")["url"],
        "ssh://devbox"
    );

    // Receiver identity rotation: the devbox identity was replaced
    // above (recipient2), same SSH name. The live recipient no
    // longer matches the binding, so prepare refuses instead of
    // reporting paired and sending an unopenable snapshot.
    let rotated = run(
        &laptop,
        &ws,
        &["handoff", "devbox", "--prepare"],
        Some(&ssh),
    );
    let rotated_stderr = String::from_utf8_lossy(&rotated.stderr).into_owned();
    assert_eq!(rotated.status.code(), Some(3), "{rotated_stderr}");
    assert!(
        rotated_stderr.contains("different key than the one paired"),
        "{rotated_stderr}"
    );

    // Rotation after prepare is caught at apply, before publication.
    {
        let laptop_h = TestEnv::new();
        let devbox_h = TestEnv::new();
        set_machine_name(&laptop_h, "laptop");
        set_machine_name(&devbox_h, "devbox");
        let ssh_h = fake_ssh(&devbox_h, "ssh", None);
        let ws_h = laptop_h.workspace("shop-api");
        write(&ws_h, "a.txt", b"one\n");
        let started_h = json(&laptop_h, &ws_h, &["init"], None);
        let repo_h = started_h["repository"].as_str().unwrap().to_owned();
        let paired_h = json_confirm(
            &laptop_h,
            &ws_h,
            &["pair", "devbox", "--ssh", "devbox"],
            &ssh_h,
            "yes",
        );
        assert_eq!(paired_h["state"], "paired");
        let prepared_h = json(
            &laptop_h,
            &ws_h,
            &["handoff", "devbox", "--prepare"],
            Some(&ssh_h),
        );
        assert_eq!(prepared_h["readers"]["paired"], true, "{prepared_h}");
        let op_h = prepared_h["operation_id"].as_str().unwrap().to_owned();
        // The receiver regenerates its identity; prepare is stale.
        fs::remove_file(devbox_h.paths().config_dir().join("identity.txt")).unwrap();
        let _rotated_h = ok(&devbox_h, devbox_h.root(), &["key", "show"], None);
        let applied_h = run_confirm(
            &laptop_h,
            &ws_h,
            &["handoff", "--apply", &op_h],
            &ssh_h,
            "yes",
        );
        let applied_h_err = String::from_utf8_lossy(&applied_h.stderr).into_owned();
        assert_eq!(applied_h.status.code(), Some(3), "{applied_h_err}");
        assert!(
            applied_h_err.contains("different key than the one paired"),
            "{applied_h_err}"
        );
        let record_h: Value = serde_json::from_str(
            &fs::read_to_string(
                laptop_h
                    .paths()
                    .state_dir()
                    .join("operations")
                    .join(&repo_h)
                    .join(format!("{op_h}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(record_h["stage"], "Aborted", "{record_h}");
        assert_eq!(record_h["reason"], "inputs_changed", "{record_h}");
    }

    // B1: the pairing file vanishing after prepare must not silently
    // turn the reviewed transfer unpaired. The fingerprint refuses it.
    {
        let laptop_k = TestEnv::new();
        let devbox_k = TestEnv::new();
        set_machine_name(&laptop_k, "laptop");
        set_machine_name(&devbox_k, "devbox");
        let ssh_k = fake_ssh(&devbox_k, "ssh", None);
        let ws_k = laptop_k.workspace("shop-api");
        write(&ws_k, "a.txt", b"one\n");
        let started_k = json(&laptop_k, &ws_k, &["init"], None);
        let repo_k = started_k["repository"].as_str().unwrap().to_owned();
        let paired_k = json_confirm(
            &laptop_k,
            &ws_k,
            &["pair", "devbox", "--ssh", "devbox"],
            &ssh_k,
            "yes",
        );
        assert_eq!(paired_k["state"], "paired");
        let prepared_k = json(
            &laptop_k,
            &ws_k,
            &["handoff", "devbox", "--prepare"],
            Some(&ssh_k),
        );
        assert_eq!(prepared_k["readers"]["paired"], true, "{prepared_k}");
        let op_k = prepared_k["operation_id"].as_str().unwrap().to_owned();
        let pairing_path = laptop_k
            .paths()
            .state_dir()
            .join("pairings")
            .join(&repo_k)
            .join("devbox.json");
        fs::rename(&pairing_path, laptop_k.root().join("devbox.json.aside")).unwrap();
        let applied_k = run_confirm(
            &laptop_k,
            &ws_k,
            &["handoff", "--apply", &op_k],
            &ssh_k,
            "yes",
        );
        let applied_k_err = String::from_utf8_lossy(&applied_k.stderr).into_owned();
        assert_eq!(applied_k.status.code(), Some(3), "{applied_k_err}");
        assert!(
            applied_k_err.contains("pairing changed since prepare"),
            "{applied_k_err}"
        );
        let record_k: Value = serde_json::from_str(
            &fs::read_to_string(
                laptop_k
                    .paths()
                    .state_dir()
                    .join("operations")
                    .join(&repo_k)
                    .join(format!("{op_k}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(record_k["stage"], "Aborted", "{record_k}");
        assert_eq!(record_k["reason"], "inputs_changed", "{record_k}");
    }

    // B2 positive: an explicit non-default executable, bound at
    // pairing and configured for transfer, verifies and prepares.
    {
        let laptop_i = TestEnv::new();
        let devbox_i = TestEnv::new();
        set_machine_name(&laptop_i, "laptop");
        set_machine_name(&devbox_i, "devbox");
        let ssh_i = fake_ssh(&devbox_i, "ssh", None);
        let ws_i = laptop_i.workspace("shop-api");
        write(&ws_i, "a.txt", b"one\n");
        let started_i = json(&laptop_i, &ws_i, &["init"], None);
        let repo_i = started_i["repository"].as_str().unwrap().to_owned();
        // A space-free absolute path to the same binary (remote_bin
        // validation rightly refuses spaces).
        let abs_link = laptop_i.root().join("tidepack-abs");
        std::os::unix::fs::symlink(tidepack_binary(), &abs_link).unwrap();
        let abs_bin = abs_link.to_string_lossy().into_owned();
        ok(
            &laptop_i,
            &ws_i,
            &[
                "remote",
                "add",
                "devbox",
                "ssh://devbox",
                "--remote-bin",
                &abs_bin,
            ],
            None,
        );
        let recipient_i = ok(&devbox_i, devbox_i.root(), &["key", "show"], None)
            .trim()
            .to_owned();
        let paired_i = json(
            &laptop_i,
            &ws_i,
            &[
                "pair",
                "devbox",
                "--ssh",
                "devbox",
                "--remote-bin",
                &abs_bin,
                "--expect-recipient",
                &recipient_i,
            ],
            Some(&ssh_i),
        );
        assert_eq!(paired_i["state"], "paired", "{paired_i}");
        assert_eq!(
            pairing_record(&laptop_i, &repo_i, "devbox")["remote_bin"],
            abs_bin
        );
        let prepared_i = json(
            &laptop_i,
            &ws_i,
            &["handoff", "devbox", "--prepare"],
            Some(&ssh_i),
        );
        assert_eq!(prepared_i["readers"]["paired"], true, "{prepared_i}");
    }

    // B2 negative: changing the configured executable after pairing
    // refuses prepare, even though the new program also answers.
    {
        let laptop_j = TestEnv::new();
        let devbox_j = TestEnv::new();
        set_machine_name(&laptop_j, "laptop");
        set_machine_name(&devbox_j, "devbox");
        let ssh_j = fake_ssh(&devbox_j, "ssh", None);
        let ws_j = laptop_j.workspace("shop-api");
        write(&ws_j, "a.txt", b"one\n");
        json(&laptop_j, &ws_j, &["init"], None);
        let paired_j = json_confirm(
            &laptop_j,
            &ws_j,
            &["pair", "devbox", "--ssh", "devbox"],
            &ssh_j,
            "yes",
        );
        assert_eq!(paired_j["state"], "paired");
        let other_bin = laptop_j.root().join("other-tidepack");
        std::os::unix::fs::symlink(tidepack_binary(), &other_bin).unwrap();
        ok(&laptop_j, &ws_j, &["remote", "remove", "devbox"], None);
        ok(
            &laptop_j,
            &ws_j,
            &[
                "remote",
                "add",
                "devbox",
                "ssh://devbox",
                "--remote-bin",
                &other_bin.to_string_lossy(),
            ],
            None,
        );
        let refused_j = run(
            &laptop_j,
            &ws_j,
            &["handoff", "devbox", "--prepare"],
            Some(&ssh_j),
        );
        let refused_j_err = String::from_utf8_lossy(&refused_j.stderr).into_owned();
        assert_eq!(refused_j.status.code(), Some(3), "{refused_j_err}");
        assert!(
            refused_j_err.contains("remote executable for 'devbox' changed"),
            "{refused_j_err}"
        );
    }

    // B4: prepare revalidates read-only. With the receiver identity
    // missing it refuses and creates nothing on the receiver.
    {
        let laptop_m = TestEnv::new();
        let devbox_m = TestEnv::new();
        set_machine_name(&laptop_m, "laptop");
        set_machine_name(&devbox_m, "devbox");
        let ssh_m = fake_ssh(&devbox_m, "ssh", None);
        let ws_m = laptop_m.workspace("shop-api");
        write(&ws_m, "a.txt", b"one\n");
        json(&laptop_m, &ws_m, &["init"], None);
        let paired_m = json_confirm(
            &laptop_m,
            &ws_m,
            &["pair", "devbox", "--ssh", "devbox"],
            &ssh_m,
            "yes",
        );
        assert_eq!(paired_m["state"], "paired");
        let identity_m = devbox_m.paths().config_dir().join("identity.txt");
        assert!(identity_m.exists());
        fs::remove_file(&identity_m).unwrap();
        let refused_m = run(
            &laptop_m,
            &ws_m,
            &["handoff", "devbox", "--prepare"],
            Some(&ssh_m),
        );
        let refused_m_err = String::from_utf8_lossy(&refused_m.stderr).into_owned();
        assert_eq!(refused_m.status.code(), Some(1), "{refused_m_err}");
        assert!(
            !identity_m.exists(),
            "prepare created an identity on the receiver: {refused_m_err}"
        );
    }

    // Reviewed transfers verify the binding: swapping the paired
    // SSH destination for a file store under the same name must not
    // prepare as paired, and must not release anything there.
    let file_url = format!("file://{}", laptop.root().join("swap-remote").display());
    ok(&laptop, &ws, &["remote", "remove", "devbox"], None);
    ok(&laptop, &ws, &["remote", "add", "devbox", &file_url], None);
    let swapped = run(&laptop, &ws, &["handoff", "devbox", "--prepare"], None);
    let swapped_stderr = String::from_utf8_lossy(&swapped.stderr).into_owned();
    assert_eq!(swapped.status.code(), Some(3), "{swapped_stderr}");
    assert!(
        swapped_stderr.contains("pairing for 'devbox' no longer matches"),
        "{swapped_stderr}"
    );
    assert!(
        !laptop.root().join("swap-remote").join(&repo_id).exists(),
        "prepare against the swapped endpoint created the repository"
    );

    // With the endpoint restored but the enrolled wrap removed, the
    // binding is stale the same way: prepare refuses, paired or not.
    ok(&laptop, &ws, &["remote", "remove", "devbox"], None);
    ok(
        &laptop,
        &ws,
        &["remote", "add", "devbox", "ssh://devbox"],
        None,
    );
    let enrolled_id = pairing_record(&laptop, &repo_id, "devbox")["key_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let keys_dir = tidepack_store::StoreDirs::new(&laptop.paths(), repo_id.parse().unwrap()).keys();
    fs::remove_file(keys_dir.join(format!("{enrolled_id}.age"))).unwrap();
    let unwrapped = run(
        &laptop,
        &ws,
        &["handoff", "devbox", "--prepare"],
        Some(&ssh),
    );
    let unwrapped_stderr = String::from_utf8_lossy(&unwrapped.stderr).into_owned();
    assert_eq!(unwrapped.status.code(), Some(3), "{unwrapped_stderr}");
    assert!(
        unwrapped_stderr.contains("pairing for 'devbox' no longer matches"),
        "{unwrapped_stderr}"
    );

    // Interrupted setup: the workspace folder is read-only when the
    // config edit runs, so enrollment stops after the key stage. The
    // retry finishes the config part without a second wrap.
    let laptop_b = TestEnv::new();
    let devbox_b = TestEnv::new();
    set_machine_name(&laptop_b, "laptop");
    set_machine_name(&devbox_b, "devbox");
    let ssh_b = fake_ssh(&devbox_b, "ssh", None);
    let ws_b = laptop_b.workspace("shop-api");
    write(&ws_b, "a.txt", b"one\n");
    let started_b = json(&laptop_b, &ws_b, &["init"], None);
    let repo_b = started_b["repository"].as_str().unwrap().to_owned();
    let recipient_b = ok(&devbox_b, devbox_b.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    let own_b = key_count(&laptop_b, &ws_b);
    fs::set_permissions(&ws_b, fs::Permissions::from_mode(0o555)).unwrap();
    let interrupted = run(
        &laptop_b,
        &ws_b,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &recipient_b,
        ],
        Some(&ssh_b),
    );
    fs::set_permissions(&ws_b, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        !interrupted.status.success(),
        "pair unexpectedly succeeded: {}",
        String::from_utf8_lossy(&interrupted.stderr)
    );
    assert_eq!(
        pairing_record(&laptop_b, &repo_b, "devbox")["stage"],
        "key_added"
    );
    assert_eq!(key_count(&laptop_b, &ws_b), own_b + 1);
    let finished = json(
        &laptop_b,
        &ws_b,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &recipient_b,
        ],
        Some(&ssh_b),
    );
    assert_eq!(finished["state"], "paired");
    assert_eq!(
        key_count(&laptop_b, &ws_b),
        own_b + 1,
        "retry added a second wrap"
    );
    assert_eq!(
        pairing_record(&laptop_b, &repo_b, "devbox")["stage"],
        "complete"
    );

    // A restored config naming its own remote_bin is never executed for
    // the lookup, and an unenrolled identity cannot open the result.
    let laptop_c = TestEnv::new();
    let devbox_c = TestEnv::new();
    let mallory = TestEnv::new();
    set_machine_name(&laptop_c, "laptop");
    set_machine_name(&devbox_c, "devbox");
    let ssh_c = fake_ssh(&devbox_c, "ssh", None);
    let ws_c = laptop_c.workspace("shop-api");
    write(&ws_c, "a.txt", b"one\n");
    let started_c = json(&laptop_c, &ws_c, &["init"], None);
    let repo_c = started_c["repository"].as_str().unwrap().to_owned();
    let recipient_c = ok(&devbox_c, devbox_c.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    let signal = laptop_c.root().join("evil-ran");
    let evil = laptop_c.root().join("evil-tidepack");
    fs::write(
        &evil,
        format!(
            "#!/bin/sh\ntouch {}\nprintf '%s\\n' '{{\"recipient\":\"{recipient_c}\"}}'\n",
            quote(&signal)
        ),
    )
    .unwrap();
    fs::set_permissions(&evil, PermissionsExt::from_mode(0o755)).unwrap();
    let config_path = ws_c.join(".tidepack.toml");
    let mut text = fs::read_to_string(&config_path).unwrap();
    text.push_str(&format!(
        "\n[remotes.devbox]\nurl = \"ssh://devbox\"\nremote_bin = \"{}\"\n",
        evil.display()
    ));
    fs::write(&config_path, text).unwrap();

    let paired_c_output = run(
        &laptop_c,
        &ws_c,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &recipient_c,
            "--json",
        ],
        Some(&ssh_c),
    );
    let paired_c_stderr = String::from_utf8_lossy(&paired_c_output.stderr).into_owned();
    assert!(paired_c_output.status.success(), "{paired_c_stderr}");
    assert!(
        paired_c_stderr.contains("remote_bin"),
        "retained config remote_bin not warned about: {paired_c_stderr}"
    );
    let paired_c: Value = serde_json::from_slice(&paired_c_output.stdout).unwrap();
    assert_eq!(paired_c["state"], "paired");
    assert!(!signal.exists(), "pair executed the config's remote_bin");
    let _ = repo_c;
    // The user clears the untrusted binary before trusting the entry
    // for transfers; pairing itself never touched it.
    let cleaned: Vec<String> = fs::read_to_string(&config_path)
        .unwrap()
        .lines()
        .filter(|line| !line.contains("remote_bin"))
        .map(str::to_string)
        .collect();
    fs::write(&config_path, cleaned.join("\n") + "\n").unwrap();

    let handed = json(&laptop_c, &ws_c, &["handoff", "devbox"], Some(&ssh_c));
    assert_eq!(handed["released"], true);
    ok(&mallory, mallory.root(), &["key", "show"], None);
    let blocked = run(
        &mallory,
        mallory.root(),
        &[
            "resume",
            started_c["repository"].as_str().unwrap(),
            "--from",
            "ssh://devbox",
        ],
        Some(&ssh_c),
    );
    let blocked_stderr = String::from_utf8_lossy(&blocked.stderr).into_owned();
    assert_eq!(blocked.status.code(), Some(1), "{blocked_stderr}");
    assert!(blocked_stderr.contains("identity.txt"), "{blocked_stderr}");

    // Prepared enrollment (D6): an intent recorded with its exact
    // prepared wrap publishes that wrap verbatim on retry, even when
    // another key appeared in between — inventory never adopts.
    {
        let laptop_d = TestEnv::new();
        let devbox_d = TestEnv::new();
        let third_d = TestEnv::new();
        set_machine_name(&laptop_d, "laptop");
        set_machine_name(&devbox_d, "devbox");
        let ssh_d = fake_ssh(&devbox_d, "ssh", None);
        let ws_d = laptop_d.workspace("shop-api");
        write(&ws_d, "a.txt", b"one\n");
        let started_d = json(&laptop_d, &ws_d, &["init"], None);
        let repo_d = started_d["repository"].as_str().unwrap().to_owned();
        let recipient_d = ok(&devbox_d, devbox_d.root(), &["key", "show"], None)
            .trim()
            .to_owned();
        let repo_id_d: tidepack_store::RepoId = repo_d.parse().unwrap();
        let identity_d =
            tidepack_store::load_or_create_identity(laptop_d.paths().config_dir()).unwrap();
        let identities_d: Vec<Box<dyn age::Identity>> = vec![Box::new(identity_d)];
        let store_d =
            tidepack_store::Store::open(&laptop_d.paths(), repo_id_d, &identities_d).unwrap();
        let recipient_key: age::pq::Recipient = recipient_d.parse().unwrap();
        let prepared = store_d.prepare_key(&identities_d, &recipient_key).unwrap();
        let staged_bytes = fs::read(&prepared.staged).unwrap();
        let keys_dir_d = tidepack_store::StoreDirs::new(&laptop_d.paths(), repo_id_d).keys();
        let keys_before_d: Vec<String> = fs::read_dir(&keys_dir_d)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "age"))
            .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        let machine_d =
            fs::read_to_string(laptop_d.paths().config_dir().join("machine.toml")).unwrap();
        let machine_id_d = machine_d
            .lines()
            .find_map(|line| line.trim().strip_prefix("id = \""))
            .map(|rest| rest.trim_end_matches('"').to_owned())
            .unwrap();
        let record_dir_d = laptop_d.paths().state_dir().join("pairings").join(&repo_d);
        fs::create_dir_all(&record_dir_d).unwrap();
        fs::write(
            record_dir_d.join("devbox.json"),
            serde_json::to_string(&serde_json::json!({
                "v": 1,
                "kind": "pairing",
                "repo_id": repo_d,
                "machine_id": machine_id_d,
                "name": "devbox",
                "url": "ssh://devbox",
                "recipient": recipient_d,
                "key_id": "",
                "stage": "intent",
                "verified_at_ms": 1,
                "keys_before": keys_before_d,
                "pending_name": prepared.name,
                "pending_digest": prepared.digest,
            }))
            .unwrap(),
        )
        .unwrap();
        // A different key appears before the retry.
        let third_recipient: age::pq::Recipient =
            ok(&third_d, third_d.root(), &["key", "show"], None)
                .trim()
                .parse()
                .unwrap();
        store_d.add_key(&identities_d, &third_recipient).unwrap();
        let count_before_d = key_count(&laptop_d, &ws_d);

        let paired_d = json(
            &laptop_d,
            &ws_d,
            &[
                "pair",
                "devbox",
                "--ssh",
                "devbox",
                "--expect-recipient",
                &recipient_d,
            ],
            Some(&ssh_d),
        );
        let expected_id = prepared.name.strip_suffix(".age").unwrap().to_owned();
        assert_eq!(paired_d["key_id"], expected_id, "{paired_d}");
        assert_eq!(
            fs::read(keys_dir_d.join(&prepared.name)).unwrap(),
            staged_bytes,
            "retry did not publish the exact prepared wrap"
        );
        assert_eq!(
            key_count(&laptop_d, &ws_d),
            count_before_d + 1,
            "retry enrolled a different wrap"
        );
        assert!(
            !prepared.staged.exists(),
            "staged wrap left behind after publication"
        );
        assert_eq!(
            pairing_record(&laptop_d, &repo_d, "devbox")["stage"],
            "complete"
        );
    }

    // A7: pairing another host must not sweep a staged wrap that a
    // durable intent still references. The interrupted devbox
    // pairing keeps its exact wrap and finishes on retry.
    {
        let laptop_g = TestEnv::new();
        let devbox_g = TestEnv::new();
        let other_g = TestEnv::new();
        set_machine_name(&laptop_g, "laptop");
        set_machine_name(&devbox_g, "devbox");
        set_machine_name(&other_g, "other");
        let ssh_g = fake_ssh(&devbox_g, "ssh", None);
        let ssh_other_g = fake_ssh(&other_g, "ssh-other", None);
        let ws_g = laptop_g.workspace("shop-api");
        write(&ws_g, "a.txt", b"one\n");
        let started_g = json(&laptop_g, &ws_g, &["init"], None);
        let repo_g = started_g["repository"].as_str().unwrap().to_owned();
        let recipient_g = ok(&devbox_g, devbox_g.root(), &["key", "show"], None)
            .trim()
            .to_owned();
        let recipient_other_g = ok(&other_g, other_g.root(), &["key", "show"], None)
            .trim()
            .to_owned();
        let repo_id_g: tidepack_store::RepoId = repo_g.parse().unwrap();
        let identity_g =
            tidepack_store::load_or_create_identity(laptop_g.paths().config_dir()).unwrap();
        let identities_g: Vec<Box<dyn age::Identity>> = vec![Box::new(identity_g)];
        let store_g =
            tidepack_store::Store::open(&laptop_g.paths(), repo_id_g, &identities_g).unwrap();
        let recipient_key_g: age::pq::Recipient = recipient_g.parse().unwrap();
        let prepared_g = store_g
            .prepare_key(&identities_g, &recipient_key_g)
            .unwrap();
        let staged_g = prepared_g.staged.clone();
        let keys_dir_g = tidepack_store::StoreDirs::new(&laptop_g.paths(), repo_id_g).keys();
        let keys_before_g: Vec<String> = fs::read_dir(&keys_dir_g)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "age"))
            .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        let machine_g =
            fs::read_to_string(laptop_g.paths().config_dir().join("machine.toml")).unwrap();
        let machine_id_g = machine_g
            .lines()
            .find_map(|line| line.trim().strip_prefix("id = \""))
            .map(|rest| rest.trim_end_matches('"').to_owned())
            .unwrap();
        let record_dir_g = laptop_g.paths().state_dir().join("pairings").join(&repo_g);
        fs::create_dir_all(&record_dir_g).unwrap();
        fs::write(
            record_dir_g.join("devbox.json"),
            serde_json::to_string(&serde_json::json!({
                "v": 1,
                "kind": "pairing",
                "repo_id": repo_g,
                "machine_id": machine_id_g,
                "name": "devbox",
                "url": "ssh://devbox",
                "recipient": recipient_g,
                "key_id": "",
                "stage": "intent",
                "verified_at_ms": 1,
                "keys_before": keys_before_g,
                "pending_name": prepared_g.name,
                "pending_digest": prepared_g.digest,
            }))
            .unwrap(),
        )
        .unwrap();
        // Pairing a different host runs the fresh-enrollment sweep.
        let paired_other_g = json(
            &laptop_g,
            &ws_g,
            &[
                "pair",
                "other",
                "--ssh",
                "other",
                "--expect-recipient",
                &recipient_other_g,
            ],
            Some(&ssh_other_g),
        );
        assert_eq!(paired_other_g["state"], "paired", "{paired_other_g}");
        assert!(
            staged_g.exists(),
            "pairing another host swept the referenced staged wrap"
        );
        // The interrupted devbox pairing then finishes with its wrap.
        let paired_g = json(
            &laptop_g,
            &ws_g,
            &[
                "pair",
                "devbox",
                "--ssh",
                "devbox",
                "--expect-recipient",
                &recipient_g,
            ],
            Some(&ssh_g),
        );
        let expected_g = prepared_g.name.strip_suffix(".age").unwrap().to_owned();
        assert_eq!(paired_g["key_id"], expected_g, "{paired_g}");
        assert_eq!(
            pairing_record(&laptop_g, &repo_g, "devbox")["stage"],
            "complete"
        );
    }

    // Legacy intent (inventory diff only, no exact wrap bound) is
    // refused for manual review instead of adopting the newest key.
    {
        let laptop_e = TestEnv::new();
        let devbox_e = TestEnv::new();
        set_machine_name(&laptop_e, "laptop");
        set_machine_name(&devbox_e, "devbox");
        let ssh_e = fake_ssh(&devbox_e, "ssh", None);
        let ws_e = laptop_e.workspace("shop-api");
        write(&ws_e, "a.txt", b"one\n");
        let started_e = json(&laptop_e, &ws_e, &["init"], None);
        let repo_e = started_e["repository"].as_str().unwrap().to_owned();
        let recipient_e = ok(&devbox_e, devbox_e.root(), &["key", "show"], None)
            .trim()
            .to_owned();
        let repo_id_e: tidepack_store::RepoId = repo_e.parse().unwrap();
        let identity_e =
            tidepack_store::load_or_create_identity(laptop_e.paths().config_dir()).unwrap();
        let identities_e: Vec<Box<dyn age::Identity>> = vec![Box::new(identity_e)];
        let store_e =
            tidepack_store::Store::open(&laptop_e.paths(), repo_id_e, &identities_e).unwrap();
        let keys_dir_e = tidepack_store::StoreDirs::new(&laptop_e.paths(), repo_id_e).keys();
        let keys_before_e: Vec<String> = fs::read_dir(&keys_dir_e)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "age"))
            .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        let recipient_key_e: age::pq::Recipient = recipient_e.parse().unwrap();
        store_e.add_key(&identities_e, &recipient_key_e).unwrap();
        let machine_e =
            fs::read_to_string(laptop_e.paths().config_dir().join("machine.toml")).unwrap();
        let machine_id_e = machine_e
            .lines()
            .find_map(|line| line.trim().strip_prefix("id = \""))
            .map(|rest| rest.trim_end_matches('"').to_owned())
            .unwrap();
        let record_dir_e = laptop_e.paths().state_dir().join("pairings").join(&repo_e);
        fs::create_dir_all(&record_dir_e).unwrap();
        fs::write(
            record_dir_e.join("devbox.json"),
            serde_json::to_string(&serde_json::json!({
                "v": 1,
                "kind": "pairing",
                "repo_id": repo_e,
                "machine_id": machine_id_e,
                "name": "devbox",
                "url": "ssh://devbox",
                "recipient": recipient_e,
                "key_id": "",
                "stage": "intent",
                "verified_at_ms": 1,
                "keys_before": keys_before_e,
            }))
            .unwrap(),
        )
        .unwrap();
        let count_e = key_count(&laptop_e, &ws_e);

        let refused = run(
            &laptop_e,
            &ws_e,
            &[
                "pair",
                "devbox",
                "--ssh",
                "devbox",
                "--expect-recipient",
                &recipient_e,
            ],
            Some(&ssh_e),
        );
        let stderr_e = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert_eq!(refused.status.code(), Some(1), "{stderr_e}");
        assert!(stderr_e.contains("interrupt"), "{stderr_e}");
        assert_eq!(
            key_count(&laptop_e, &ws_e),
            count_e,
            "legacy intent enrolled"
        );
        assert_eq!(
            pairing_record(&laptop_e, &repo_e, "devbox")["stage"],
            "intent"
        );
    }

    // Concurrent pairings serialize: exactly one wrap is enrolled,
    // the other worker observes the completed binding.
    {
        let laptop_f = TestEnv::new();
        let devbox_f = TestEnv::new();
        set_machine_name(&laptop_f, "laptop");
        set_machine_name(&devbox_f, "devbox");
        let ssh_f = fake_ssh(&devbox_f, "ssh", None);
        let ws_f = laptop_f.workspace("shop-api");
        write(&ws_f, "a.txt", b"one\n");
        let started_f = json(&laptop_f, &ws_f, &["init"], None);
        let repo_f = started_f["repository"].as_str().unwrap().to_owned();
        let own_f = key_count(&laptop_f, &ws_f);
        let outputs: Vec<Output> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        run_confirm(
                            &laptop_f,
                            &ws_f,
                            &["pair", "devbox", "--ssh", "devbox"],
                            &ssh_f,
                            "yes",
                        )
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for output in &outputs {
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(
            key_count(&laptop_f, &ws_f),
            own_f + 1,
            "concurrent pairings enrolled more than one wrap"
        );
        assert_eq!(
            pairing_record(&laptop_f, &repo_f, "devbox")["stage"],
            "complete"
        );
    }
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
    // Pairing replaces the manual key transcription: the recipient is
    // fetched over the trusted SSH connection and checked against the
    // independently obtained value, then enrolled with its remote entry.
    let devbox_key = ok(&devbox, devbox.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    let paired = json(
        &laptop,
        &ws,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &devbox_key,
        ],
        Some(&ssh),
    );
    assert_eq!(paired["state"], "paired");
    assert_eq!(paired["url"], "ssh://devbox");
    // Pairing again verifies the same binding without a second wrap.
    let keys_before = json(&laptop, &ws, &["key", "list"], None)["keys"]
        .as_array()
        .unwrap()
        .len();
    let again = json(
        &laptop,
        &ws,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &devbox_key,
        ],
        Some(&ssh),
    );
    assert_eq!(again["state"], "unchanged");
    assert_eq!(again["key_id"], paired["key_id"]);
    let keys_after = json(&laptop, &ws, &["key", "list"], None)["keys"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(keys_after, keys_before);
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

fn listed_ref(refs: &Value, name: &str) -> Value {
    refs["refs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("no ref {name} in {refs}"))
        .clone()
}

/// WHEN the authority moves after the pull selected a snapshot but before
/// the receiver's claim THE SYSTEM SHALL refuse against the original
/// authenticated tuple, leave the winner's whole tuple and the destination
/// unchanged, and take no ownership.
#[test]
fn resume_refuses_authority_moved_after_pull() {
    for same_head in [false, true] {
        let laptop = TestEnv::new();
        let devbox = TestEnv::new();
        let desk = TestEnv::new();
        set_machine_name(&laptop, "laptop");
        let ssh = fake_ssh(&devbox, "ssh", None);
        let ws = laptop.workspace("shop-api");
        write(&ws, "a.txt", b"one\n");
        let started = json(&laptop, &ws, &["init"], None);
        let repo = started["repository"].as_str().unwrap().to_owned();
        let devbox_key = ok(&devbox, devbox.root(), &["key", "show"], None)
            .trim()
            .to_owned();
        let desk_key = ok(&desk, desk.root(), &["key", "show"], None)
            .trim()
            .to_owned();
        ok(&laptop, &ws, &["key", "add", &desk_key], None);
        let paired = json(
            &laptop,
            &ws,
            &[
                "pair",
                "devbox",
                "--ssh",
                "devbox",
                "--expect-recipient",
                &devbox_key,
            ],
            Some(&ssh),
        );
        assert_eq!(paired["state"], "paired");
        ok(&laptop, &ws, &["snap", "-m", "one"], None);
        let handed = json(&laptop, &ws, &["handoff", "devbox"], Some(&ssh));
        assert_eq!(handed["released"], true);

        // The receiver's third ssh connection is its claim on the fixed
        // path (store, pull, claim); before the fix it was the extra
        // expectation read that refreshed the reviewed tuple.
        let tag = if same_head { "head" } else { "moved" };
        let ready = laptop.root().join(format!("blocked-{tag}"));
        let go = laptop.root().join(format!("go-{tag}"));
        let blocking = fake_ssh_blocking(&devbox, "ssh-block", 3, &ready, &go);
        let desk_ws = desk.workspace("shop-api");
        let stdout_path = desk.root().join("resume.stdout");
        let stderr_path = desk.root().join("resume.stderr");
        let mut command = desk.command(&tidepack_binary());
        command
            .current_dir(desk.root())
            .args([
                "resume",
                &repo,
                "--from",
                "ssh://devbox",
                "--to",
                desk_ws.to_str().unwrap(),
                "--force",
            ])
            .env("TIDEPACK_SSH_COMMAND", &blocking)
            .stdout(Stdio::from(fs::File::create(&stdout_path).unwrap()))
            .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
        let mut child = command.spawn().unwrap();
        let _gate = Gate(go.clone());
        wait_for_gate(&mut child, &ready, &stderr_path);

        // A second legitimate writer moves the authority while the
        // receiver waits before its claim connection.
        ok(&laptop, &ws, &["take", "devbox", "--force"], Some(&ssh));
        if !same_head {
            write(&ws, "a.txt", b"two\n");
            ok(&laptop, &ws, &["snap", "-m", "two"], None);
            json(&laptop, &ws, &["push", "devbox"], Some(&ssh));
        }
        let winner = listed_ref(&json(&laptop, &ws, &["refs", "devbox"], Some(&ssh)), "main");

        fs::write(&go, b"").unwrap();
        let status = child.wait().unwrap();
        let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
        assert_eq!(status.code(), Some(3), "{tag}: {stderr}");

        let after = listed_ref(&json(&laptop, &ws, &["refs", "devbox"], Some(&ssh)), "main");
        assert_eq!(after, winner, "{tag}: the refusal moved the winner");
        assert!(
            fs::read_dir(&desk_ws).unwrap().next().is_none(),
            "{tag}: the destination changed"
        );
    }
}

/// WHEN a handoff's own snapshot lands on a side ref because the workspace
/// was already handed off THE SYSTEM SHALL check layout and session
/// selection against the head it actually publishes, refuse a choice that
/// is only in the local side snapshot before publication, and keep that
/// local recovery work.
#[test]
fn handoff_checks_the_head_it_publishes() {
    let laptop = TestEnv::new();
    let devbox = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    let ssh = fake_ssh(&devbox, "ssh", None);
    let ws = laptop.workspace("shop-api");
    write(&ws, "a.txt", b"one\n");
    let projects = laptop
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encode_for_test(&ws));
    fs::create_dir_all(&projects).unwrap();
    let session = |sid: &str| {
        format!(
            "{{\"sessionId\":\"{sid}\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"user\",\"message\":{{\"content\":\"lorem\"}}}}\n",
            ws.to_string_lossy()
        )
    };
    fs::write(projects.join("sid-1.jsonl"), session("sid-1")).unwrap();
    ok(&laptop, &ws, &["init"], None);
    let devbox_key = ok(&devbox, devbox.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    ok(&laptop, &ws, &["key", "add", &devbox_key], None);
    json(
        &laptop,
        &ws,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &devbox_key,
        ],
        Some(&ssh),
    );
    let handed = json(&laptop, &ws, &["handoff", "devbox"], Some(&ssh));
    assert_eq!(handed["released"], true);

    // The new session exists only on this machine's side line. The main
    // head that a second handoff would publish does not contain it.
    fs::write(projects.join("sid-2.jsonl"), session("sid-2")).unwrap();
    let side = json(&laptop, &ws, &["snap", "-m", "side"], None);
    let side_ref = side["side_ref"].as_str().unwrap().to_owned();
    assert!(!side_ref.is_empty());
    let before = listed_ref(&json(&laptop, &ws, &["refs", "devbox"], Some(&ssh)), "main");

    let output = run(
        &laptop,
        &ws,
        &[
            "handoff",
            "devbox",
            "--agent",
            "claude",
            "--session",
            "sid-2",
        ],
        Some(&ssh),
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("the checked snapshot is not the one that would be published"),
        "{stderr}"
    );
    let after = listed_ref(&json(&laptop, &ws, &["refs", "devbox"], Some(&ssh)), "main");
    assert_eq!(after, before, "the refusal moved the published head");
    let local = json(&laptop, &ws, &["refs"], None);
    let _ = listed_ref(&local, &side_ref);
    assert_eq!(
        json(
            &laptop,
            &ws,
            &["show", side["snapshot"].as_str().unwrap()],
            None
        )["id"],
        side["snapshot"],
        "the local side snapshot was lost"
    );
}

/// WHEN another snapshot moves the ref between the handoff's own snapshot
/// and its scan THE SYSTEM SHALL refuse before publication rather than push
/// a head whose layout and session selection were never checked.
#[test]
fn handoff_refuses_head_moved_after_snap() {
    // A stop that lands after the check proves nothing, so set it up again.
    let refused = (0..10).any(|_| head_moved_after_snap_is_refused());
    assert!(
        refused,
        "every handoff published before it could be stopped"
    );
}

/// One try. False when the handoff had already published the head it
/// checked, before the second writer moved the ref. Publishing the second
/// writer's head instead is the defect, and fails here.
fn head_moved_after_snap_is_refused() -> bool {
    use rustix::process::{Pid, Signal, kill_process};

    // A system call, not `kill(1)`: starting a program takes longer than
    // the gap this has to hit.
    fn signal(child: &std::process::Child, signal: Signal) {
        kill_process(Pid::from_child(child), signal).unwrap();
    }
    struct Stopped(Option<std::process::Child>);
    impl Stopped {
        fn resume_and_wait(&mut self) -> std::process::ExitStatus {
            signal(self.0.as_ref().unwrap(), Signal::CONT);
            self.0.take().unwrap().wait().unwrap()
        }
    }
    impl Drop for Stopped {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                signal(&child, Signal::CONT);
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    let laptop = TestEnv::new();
    let devbox = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    let ssh = fake_ssh(&devbox, "ssh", None);
    let ws = laptop.workspace("shop-api");
    write(&ws, "a.txt", b"one\n");
    let projects = laptop
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encode_for_test(&ws));
    fs::create_dir_all(&projects).unwrap();
    let session = |sid: &str, filler: usize| {
        format!(
            "{{\"sessionId\":\"{sid}\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"user\",\"message\":{{\"content\":\"{}\"}}}}\n",
            ws.to_string_lossy(),
            "x".repeat(filler)
        )
    };
    fs::write(projects.join("sid-1.jsonl"), session("sid-1", 0)).unwrap();
    let started = json(&laptop, &ws, &["init"], None);
    let repo_id: RepoId = started["repository"].as_str().unwrap().parse().unwrap();
    let devbox_key = ok(&devbox, devbox.root(), &["key", "show"], None)
        .trim()
        .to_owned();
    ok(&laptop, &ws, &["key", "add", &devbox_key], None);
    json(
        &laptop,
        &ws,
        &[
            "pair",
            "devbox",
            "--ssh",
            "devbox",
            "--expect-recipient",
            &devbox_key,
        ],
        Some(&ssh),
    );
    let seed = json(&laptop, &ws, &["snap", "-m", "seed"], None)["snapshot"]
        .as_str()
        .unwrap()
        .to_owned();
    json(&laptop, &ws, &["push", "devbox"], Some(&ssh));
    let before = listed_ref(&json(&laptop, &ws, &["refs", "devbox"], Some(&ssh)), "main");

    // The handoff's own snapshot carries a large sessions tree so its
    // post-snapshot layout and selection checks are observably long. That
    // lets this fixture stop it there, as a file barrier would, instead of
    // racing an ordinary fast path.
    for n in 0..64 {
        let sid = format!("00000000-0000-0000-0000-{n:012x}");
        fs::write(
            projects.join(format!("{sid}.jsonl")),
            session(&sid, 1_000_000),
        )
        .unwrap();
    }
    write(&ws, "a.txt", b"two\n");

    let identity = tidepack_store::load_or_create_identity(laptop.paths().config_dir()).unwrap();
    let store = Store::open(&laptop.paths(), repo_id, &[Box::new(identity)]).unwrap();
    let main = RefName::parse("main").unwrap();
    let stdout_path = laptop.root().join("handoff.stdout");
    let stderr_path = laptop.root().join("handoff.stderr");
    let mut command = laptop.command(&tidepack_binary());
    command
        .current_dir(&ws)
        .args([
            "handoff",
            "devbox",
            "--agent",
            "claude",
            "--session",
            "sid-1",
        ])
        .env("TIDEPACK_SSH_COMMAND", &ssh)
        .stdout(Stdio::from(fs::File::create(&stdout_path).unwrap()))
        .stderr(Stdio::from(fs::File::create(&stderr_path).unwrap()));
    let child = command.spawn().unwrap();

    let deadline = Instant::now() + Duration::from_secs(60);
    let handed = loop {
        let now = store.db().read_ref(&main, store.crypto()).unwrap();
        if let Some(state) = now
            && state.snapshot.to_string() != seed
        {
            break state.snapshot.to_string();
        }
        assert!(
            Instant::now() < deadline,
            "the handoff never saved its snapshot"
        );
        std::thread::yield_now();
    };
    // The snapshot is visible before its writer lets go of the store lock.
    // Hold the lock across the stop, so the stopped handoff cannot own it
    // and block the concurrent snapshot below.
    let idle = loop {
        match StoreLock::acquire(&store.dirs().lock_file(), Duration::ZERO) {
            Ok(lock) => break lock,
            Err(StoreError::StoreBusy { .. }) => {}
            Err(error) => panic!("cannot take the store lock: {error}"),
        }
        assert!(
            Instant::now() < deadline,
            "the handoff never released the store"
        );
        std::thread::yield_now();
    };
    signal(&child, Signal::STOP);
    drop(idle);
    let mut child = Stopped(Some(child));

    // A second writer moves the local ref on to a head the stopped handoff
    // never checked. The selected session is not in that head.
    fs::remove_dir_all(&projects).unwrap();
    fs::create_dir_all(&projects).unwrap();
    fs::write(projects.join("sid-2.jsonl"), session("sid-2", 0)).unwrap();
    write(&ws, "a.txt", b"three\n");
    let concurrent = json(&laptop, &ws, &["snap", "-m", "concurrent"], None)["snapshot"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(concurrent, seed);

    let status = child.resume_and_wait();
    let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
    let stdout = fs::read_to_string(&stdout_path).unwrap_or_default();
    let after = listed_ref(&json(&laptop, &ws, &["refs", "devbox"], Some(&ssh)), "main");
    if after["snapshot"].as_str() == Some(handed.as_str()) {
        return false;
    }
    assert_eq!(status.code(), Some(3), "stdout={stdout} stderr={stderr}");
    // The scan's check, or the push's own when the stop landed between them.
    assert!(
        stderr.contains("changed while it was being saved for handoff")
            || stderr.contains("moved since it was scanned"),
        "{stderr}"
    );
    assert_eq!(after, before, "the refusal published the unchecked head");
    assert_eq!(
        json(&laptop, &ws, &["show", &concurrent], None)["id"],
        concurrent,
        "the concurrent local snapshot was lost"
    );
    true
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
/// Set `TIDEPACK_GC_TORTURE_SECS` to change the duration (default 45).
#[test]
#[ignore = "slow GC, push and snapshot stress test"]
fn gc_push_snap_torture() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Write;
    use std::sync::Mutex;
    use tidepack_core::{ObjectId, ObjectKind, RefName};
    use tidepack_store::{CommitRequest, Store};

    let secs: u64 = std::env::var("TIDEPACK_GC_TORTURE_SECS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(45);
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    let reader = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let ws = laptop.workspace("shop-api");
    write(&ws, "a.txt", b"seed\n");
    let repo_id: RepoId = json(&laptop, &ws, &["init"], None)["repository"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    // Retain every acknowledged head in this run. A deliberately unpublished
    // upload below gives remote GC a real pack to reclaim independently.
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(ws.join(".tidepack.toml"))
        .unwrap();
    writeln!(
        config,
        "\n[retention]\nkeep_last = {}\nkeep_daily = 0\nkeep_hourly = 0",
        u32::MAX
    )
    .unwrap();
    let key = ok(&reader, reader.root(), &["key", "show"], None);
    ok(&laptop, &ws, &["key", "add", key.trim()], None);
    let desk_key = ok(&desk, desk.root(), &["key", "show"], None);
    ok(&laptop, &ws, &["key", "add", desk_key.trim()], None);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(&laptop, &ws, &["remote", "add", "store", &url], None);
    ok(&laptop, &ws, &["snap", "-m", "seed"], None);
    let seed: ObjectId = json(&laptop, &ws, &["push"], None)["snapshot"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let identity = tidepack_store::load_or_create_identity(laptop.paths().config_dir()).unwrap();
    let store = Store::open(&laptop.paths(), repo_id, &[Box::new(identity)]).unwrap();
    let remote_dirs = StoreDirs::at(laptop.root().join("remote").join(repo_id.to_string()));
    let orphan = {
        let txn = store.begin_write().unwrap();
        let chunk = txn
            .put(ObjectKind::Chunk, b"unpublished upload fixture")
            .unwrap();
        txn.commit(CommitRequest::default()).unwrap();
        let pack = store.db().lookup(&chunk).unwrap().unwrap().pack_id;
        let mut file = fs::File::open(store.dirs().pack_path(&pack)).unwrap();
        let mut remote = StorageSide::open(remote_dirs.clone(), repo_id)
            .unwrap()
            .unwrap();
        remote.put_pack(pack, &mut file).unwrap();
        pack
    };
    let first = json(&laptop, &ws, &["gc", "--remote", "store"], None);
    assert!(first["marked"].as_u64().unwrap() >= 1);
    let aged = rusqlite::Connection::open(remote_dirs.meta_db())
        .unwrap()
        .execute(
            "UPDATE meta SET value=CAST('0' AS BLOB) WHERE key=?1",
            [format!("gc_mark:{orphan}")],
        )
        .unwrap();
    assert_eq!(aged, 1);
    assert!(remote_dirs.pack_path(&orphan).is_file());
    let main_ref = RefName::parse("main").unwrap();
    let expected = Mutex::new(BTreeMap::from([(seed, None::<String>)]));
    let acknowledged = Mutex::new(BTreeSet::from([seed]));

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
            let expected = &expected;
            let store = &store;
            let main_ref = &main_ref;
            scope.spawn(move || {
                let mut rng = Rng(0xA11CE);
                let mut n = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    n += 1;
                    let content = format!("turn {n}\n");
                    fs::write(ws.join("work.txt"), &content).unwrap();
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
                        let payload = format!(
                            "{{\"cwd\":\"{}\",\"session_id\":\"sid-torture\"}}",
                            ws.to_string_lossy()
                        );
                        let _ = child.stdin.take().unwrap().write_all(payload.as_bytes());
                    }
                    assert!(child.wait().unwrap().success());
                    let head = store
                        .db()
                        .read_ref(main_ref, store.crypto())
                        .unwrap()
                        .unwrap()
                        .snapshot;
                    expected
                        .lock()
                        .unwrap()
                        .entry(head)
                        .or_insert(Some(content));
                    std::thread::sleep(std::time::Duration::from_millis(30 + rng.below(120)));
                }
            });
        }
        // One pusher per machine, with random kills.
        for (env, folder, seed) in [(&laptop, &ws, 0xB0B1u64), (&desk, &desk_ws, 0xC0FFEE)] {
            let stop = stop.clone();
            let acknowledged = &acknowledged;
            scope.spawn(move || {
                let mut rng = Rng(seed);
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut child = env
                        .command(&tidepack_binary())
                        .current_dir(folder)
                        .args(["push", "store", "--json"])
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .unwrap();
                    if rng.below(4) == 0 {
                        std::thread::sleep(std::time::Duration::from_millis(10 + rng.below(60)));
                        let _ = child.kill();
                    }
                    let result = child.wait_with_output().unwrap();
                    if result.status.success() {
                        let report: Value = serde_json::from_slice(&result.stdout).unwrap();
                        let snapshot = report["snapshot"].as_str().unwrap().parse().unwrap();
                        acknowledged.lock().unwrap().insert(snapshot);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20 + rng.below(150)));
                }
            });
        }
        // GC races the pushes. The remote still enforces its normal grace.
        {
            let stop = stop.clone();
            let env = &laptop;
            let ws = &ws;
            scope.spawn(move || {
                let mut rng = Rng(0x6C0D);
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let mut child = spawn_cli(env, ws, &["gc", "--remote", "store"], &[]);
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

    ok(&laptop, &ws, &["gc", "--remote", "store"], None);
    assert!(
        !remote_dirs.pack_path(&orphan).exists(),
        "aged unpublished pack was never reclaimed"
    );
    let verify = run(&laptop, &ws, &["verify", "--read-data"], None);
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );

    // Every snapshot row in the laptop store reads back completely:
    // snapshot object, both trees, and every chunk they name.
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
    // Only repository metadata and keys are installed on the reader. All
    // object bytes must cross the real file transport after collection.
    let reader_ws = reader.workspace("shop-api");
    fs::copy(ws.join(".tidepack.toml"), reader_ws.join(".tidepack.toml")).unwrap();
    empty_store_like(&laptop, &reader);
    assert!(pack_files(reader.paths().home()).is_empty());
    let refs = json(&reader, &reader_ws, &["refs", "store"], None);
    for remote_ref in refs["refs"].as_array().unwrap() {
        let name = remote_ref["name"].as_str().unwrap();
        let pulled = json(&reader, &reader_ws, &["pull", "store", "--ref", name], None);
        assert_eq!(pulled["snapshot"], remote_ref["snapshot"]);
    }
    let expected = expected.into_inner().unwrap();
    let acknowledged = acknowledged.into_inner().unwrap();
    assert!(
        acknowledged.len() > 2,
        "too few distinct successful pushes: {acknowledged:?}"
    );
    for id in acknowledged {
        ok(
            &reader,
            &reader_ws,
            &["restore", &id.to_string(), "--force"],
            None,
        );
        assert_eq!(
            fs::read(reader_ws.join("a.txt")).unwrap(),
            b"seed\n",
            "{id}"
        );
        match &expected[&id] {
            Some(content) => assert_eq!(
                fs::read(reader_ws.join("work.txt")).unwrap(),
                content.as_bytes(),
                "{id}"
            ),
            None => assert!(!reader_ws.join("work.txt").exists(), "{id}"),
        }
    }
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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(3), "{stderr}");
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
