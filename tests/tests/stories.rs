use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

use serde_json::Value;
use tidepack_testkit::{TestEnv, read_tree, tidepack_binary};

fn tidepack(env: &TestEnv, dir: &Path, args: &[&str]) -> String {
    let output = env.cmd().current_dir(dir).args(args).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "tidepack {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

/// User story 1: an agent wrecks the workspace through the shell, and
/// one command puts every file back.
#[test]
fn story_full_undo() {
    let env = TestEnv::new();
    let ws = env.workspace("shop-api");
    for (path, content) in [
        ("src/main.rs", &b"fn main() { serve(); }\n"[..]),
        ("src/lib.rs", b"pub fn serve() {}\n"),
        ("build/app.js", b"compiled\n"),
        ("node_modules/left-pad/index.js", b"module.exports = pad;\n"),
        (
            "node_modules/left-pad/package.json",
            b"{\"name\":\"left-pad\"}\n",
        ),
        (".gitignore", b"node_modules/\n"),
    ] {
        let file = ws.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }
    tidepack(&env, &ws, &["init"]);
    let config = ws.join(".tidepack.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        text.replace("ignored = []", "ignored = [\"node_modules\"]"),
    )
    .unwrap();
    tidepack(&env, &ws, &["snap", "-m", "before the agent"]);
    let before = read_tree(&ws).unwrap();

    // The damage, done the way an agent's shell tool would. `ws` is inside
    // the test's temporary folder.
    assert!(ws.starts_with(env.root()));
    let damage = Command::new("sh")
        .current_dir(&ws)
        .args([
            "-c",
            "rm -rf node_modules build && echo junk > src/main.rs && touch new_file",
        ])
        .status()
        .unwrap();
    assert!(damage.success());

    let stdout = tidepack(&env, &ws, &["restore", "@"]);
    assert!(stdout.contains("undo this restore with"), "{stdout}");
    assert_eq!(read_tree(&ws).unwrap(), before);
    assert!(!ws.join("new_file").exists());
}

// ---------------------------------------------------------------------
// Handoff and resume, between two simulated machines (separate
// TestEnvs, different workspace paths) over a file:// remote.

fn run(env: &TestEnv, dir: &Path, args: &[&str]) -> Output {
    env.cmd().current_dir(dir).args(args).output().unwrap()
}

fn ok(env: &TestEnv, dir: &Path, args: &[&str]) -> String {
    let output = run(env, dir, args);
    assert!(
        output.status.success(),
        "tidepack {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn json(env: &TestEnv, dir: &Path, args: &[&str]) -> Value {
    let mut all = args.to_vec();
    all.push("--json");
    serde_json::from_str(&ok(env, dir, &all)).unwrap()
}

/// Give this simulated machine a display name (both test machines share
/// one real host, whose name would otherwise be identical).
fn set_machine_name(env: &TestEnv, name: &str) {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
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

fn write_file(root: &Path, rel: &str, content: &[u8]) -> PathBuf {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    path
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

/// A Claude Code transcript for `ws` in this env's Claude home.
fn claude_session(env: &TestEnv, ws: &Path, sid: &str) -> PathBuf {
    let folder = env
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encode_for_test(ws));
    write_file(
        &folder,
        &format!("{sid}.jsonl"),
        format!(
            "{{\"sessionId\":\"{sid}\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"user\",\"message\":{{\"content\":\"lorem\"}}}}\n",
            ws.to_string_lossy()
        )
        .as_bytes(),
    )
}

fn noise(len: usize) -> Vec<u8> {
    // Incompressible bytes from a small deterministic generator, so the
    // first handoff really does send the asset.
    let mut state = 0x9E37_79B9_7F4A_7C15u64 | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

/// A laptop workspace pushed once to a file remote, with the desk
/// machine's key already added. Returns (laptop ws, remote url, head).
fn pushed_workspace(laptop: &TestEnv, desk: &TestEnv) -> (PathBuf, String, Value) {
    let ws = laptop.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    ok(laptop, &ws, &["init"]);
    let desk_key = ok(desk, desk.root(), &["key", "show"]);
    ok(laptop, &ws, &["key", "add", desk_key.trim()]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(laptop, &ws, &["remote", "add", "store", &url]);
    ok(laptop, &ws, &["snap", "-m", "first"]);
    let pushed = json(laptop, &ws, &["push"]);
    assert_eq!(pushed["up_to_date"], false);
    (ws, url, pushed)
}

#[test]
fn story_handoff_and_back() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let ws = laptop.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    write_file(&ws, "asset.bin", &noise(300_000));
    fs::create_dir(ws.join("empty")).unwrap();
    write_file(&ws, "tree-format.bin", b"TPT1\0\0\0\0");
    let session = claude_session(&laptop, &ws, "sid-1");
    ok(&laptop, &ws, &["init"]);
    let desk_key = ok(&desk, desk.root(), &["key", "show"]);
    ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(&laptop, &ws, &["remote", "add", "store", &url]);

    let handed = json(&laptop, &ws, &["handoff", "store"]);
    assert_eq!(handed["released"], true);
    let first_bytes = handed["bytes_sent"].as_u64().unwrap();
    assert!(first_bytes > 0);

    // The desk machine resumes at a different path.
    let desk_ws = desk.workspace("shop-api-desk");
    let output = run(
        &desk,
        desk.root(),
        &[
            "resume",
            "shop-api",
            "--from",
            &url,
            "--to",
            &desk_ws.to_string_lossy(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.contains("claude --resume sid-1"), "{stdout}");
    assert!(
        stdout.contains(&format!("cd {} &&", desk_ws.display())),
        "{stdout}"
    );
    assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");
    assert!(desk_ws.join("empty").is_dir());
    assert_eq!(
        fs::read(desk_ws.join("tree-format.bin")).unwrap(),
        b"TPT1\0\0\0\0"
    );
    ok(&desk, &desk_ws, &["verify", "--read-data"]);
    let desk_session_path = desk
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encode_for_test(&desk_ws))
        .join("sid-1.jsonl");
    let desk_session = fs::read_to_string(&desk_session_path).unwrap();
    assert!(
        desk_session.contains(&format!("\"cwd\":\"{}\"", desk_ws.to_string_lossy())),
        "{desk_session}"
    );
    assert!(
        !desk_session.contains(ws.to_string_lossy().into_owned().as_str()),
        "{desk_session}"
    );

    // The laptop works on, unaware: its snapshot lands on a side ref.
    write_file(&ws, "stale.txt", b"stale laptop work\n");
    let stale = json(&laptop, &ws, &["snap"]);
    assert_eq!(stale["side_ref"], "main@laptop-1");

    // The desk machine changes files and the session, then hands back.
    write_file(&desk_ws, "a.txt", b"desk's work\n");
    {
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(&desk_session_path)
            .unwrap()
            .write_all(
                format!(
                    "{{\"sessionId\":\"sid-1\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"assistant\",\"message\":{{\"content\":\"more\"}}}}\n",
                    desk_ws.to_string_lossy()
                )
                .as_bytes(),
            )
            .unwrap();
    }
    let back = json(&desk, &desk_ws, &["handoff", "store"]);
    let back_bytes = back["bytes_sent"].as_u64().unwrap();
    assert!(
        back_bytes * 4 < first_bytes,
        "the way back resent too much: {back_bytes} of {first_bytes}"
    );

    // The laptop resumes in its own folder: desk's work arrives, the
    // stale snapshot survives under its side ref.
    let output = run(&laptop, &ws, &["resume", "shop-api"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.contains("claude --resume sid-1"), "{stdout}");
    assert_eq!(fs::read(ws.join("a.txt")).unwrap(), b"desk's work\n");
    assert!(!ws.join("stale.txt").exists());
    let refs = json(&laptop, &ws, &["refs"]);
    let names: Vec<&str> = refs["refs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["name"].as_str())
        .collect();
    assert!(names.contains(&"main@laptop-1"), "{names:?}");
    let _ = session;
}

/// Run the installed hook the way an agent would: from any folder,
/// with the Stop JSON on stdin.
fn run_hook(env: &TestEnv, ws: &Path) {
    use std::io::Write;
    let mut child = env
        .command(&tidepack_binary())
        .current_dir(env.root())
        .args(["snap", "--hook", "claude", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&hook_stdin(ws))
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "hook failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty(), "hook printed on stdout");
}

fn hook_stdin(ws: &Path) -> Vec<u8> {
    format!(
        "{{\"cwd\":\"{}\",\"session_id\":\"sid-1\",\"hook_event_name\":\"Stop\"}}",
        ws.to_string_lossy()
    )
    .into_bytes()
}

fn shell(ws: &Path, script: &str) {
    let status = Command::new("sh")
        .current_dir(ws)
        .args(["-c", script])
        .status()
        .unwrap();
    assert!(status.success());
}

/// Design doc story: an agent changes files only through shell commands
/// (which its own rewind cannot see), a hook snapshot lands each turn,
/// and `restore @-1` undoes exactly the last turn.
#[test]
fn story_undo_shell_edits() {
    let env = TestEnv::new();
    let ws = env.workspace("shop-api");
    write_file(&ws, "src/main.rs", b"v0\n");
    write_file(&ws, "notes.txt", b"one\n");
    write_file(&ws, "gone.txt", b"x\n");
    tidepack(&env, &ws, &["init"]);
    tidepack(&env, &ws, &["snap", "-m", "turn 0"]);

    // Turn 1, through the shell only.
    shell(
        &ws,
        "printf 'v1\\n' > src/main.rs && printf 'two\\n' > notes.txt && mv notes.txt renamed.txt && rm gone.txt && printf 'new\\n' > created.txt",
    );
    run_hook(&env, &ws);
    let after_turn_1 = read_tree(&ws).unwrap();

    // Turn 2, also shell-only.
    shell(
        &ws,
        "printf 'v2\\n' > src/main.rs && printf 'junk\\n' > renamed.txt && rm created.txt",
    );
    run_hook(&env, &ws);

    tidepack(&env, &ws, &["restore", "@-1"]);
    assert_eq!(read_tree(&ws).unwrap(), after_turn_1);
    assert!(ws.join("created.txt").exists());
    assert!(!ws.join("gone.txt").exists());
    assert_eq!(fs::read(ws.join("src/main.rs")).unwrap(), b"v1\n");
}

#[test]
fn resume_creates_local_store_from_remote() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let (ws, url, pushed) = pushed_workspace(&laptop, &desk);
    let desk_ws = desk.workspace("shop-api");
    let output = run(
        &desk,
        desk.root(),
        &[
            "resume",
            "shop-api",
            "--from",
            &url,
            "--to",
            &desk_ws.to_string_lossy(),
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A store now exists on the desk machine, and the folder matches.
    assert!(fs::read_dir(desk.paths().home()).unwrap().next().is_some());
    assert_eq!(read_tree(&desk_ws).unwrap(), read_tree(&ws).unwrap());
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        !stdout.contains("--resume"),
        "no sessions to resume command for: {stdout}"
    );
    let _ = pushed;
}

#[test]
fn resume_finds_store_by_name() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let (_ws, url, _pushed) = pushed_workspace(&laptop, &desk);
    let desk_ws = desk.workspace("shop-api-desk");
    ok(
        &desk,
        desk.root(),
        &[
            "resume",
            "shop-api",
            "--from",
            &url,
            "--to",
            &desk_ws.to_string_lossy(),
        ],
    );
    // From a neutral folder, the store is found by workspace name and
    // the existing checkout is reused.
    let output = run(&desk, desk.root(), &["resume", "shop-api"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        stdout.contains(&desk_ws.to_string_lossy().into_owned()),
        "{stdout}"
    );
}

#[test]
fn resume_ambiguous_lists_choices() {
    let env = TestEnv::new();
    set_machine_name(&env, "solo");
    let one = env.workspace("shop-api");
    let two = env.workspace("other-app");
    ok(&env, &one, &["init"]);
    ok(&env, &two, &["init"]);
    let output = run(&env, env.root(), &["resume"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("shop-api"), "{stderr}");
    assert!(stderr.contains("other-app"), "{stderr}");
    let output = run(&env, env.root(), &["resume", "nope"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("shop-api") && stderr.contains("other-app"),
        "{stderr}"
    );
}

#[test]
fn resume_refuses_live_owner() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let (_ws, url, _pushed) = pushed_workspace(&laptop, &desk);
    let desk_ws = desk.workspace("shop-api-desk");
    ok(
        &desk,
        desk.root(),
        &[
            "resume",
            "shop-api",
            "--from",
            &url,
            "--to",
            &desk_ws.to_string_lossy(),
        ],
    );
    // The desk machine owns the ref now; the laptop's resume is refused
    // (exit 3) and names the owner, before anything is restored.
    let lap_ws = laptop.workspace("shop-api");
    let output = run(&laptop, &lap_ws, &["resume", "shop-api", "--from", &url]);
    assert_eq!(
        output.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("desk"), "{stderr}");
}

#[test]
fn resume_reuses_existing_checkout() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let (_ws, url, _pushed) = pushed_workspace(&laptop, &desk);
    let desk_ws = desk.workspace("shop-api-desk");
    ok(
        &desk,
        desk.root(),
        &[
            "resume",
            "shop-api",
            "--from",
            &url,
            "--to",
            &desk_ws.to_string_lossy(),
        ],
    );
    // Unsaved work in the checkout: resuming again saves it first, then
    // puts the folder back to the claimed snapshot.
    write_file(&desk_ws, "a.txt", b"unsaved desk edit\n");
    let resumed = json(&desk, desk.root(), &["resume", "shop-api"]);
    let saved = resumed["saved_ref"].as_str().unwrap();
    assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");
    let pushed = json(&desk, &desk_ws, &["push"]);
    assert_eq!(pushed["snapshot"], resumed["snapshot"]);
    let recovered = desk.root().join("pre-resume");
    ok(
        &desk,
        &desk_ws,
        &["fork", "saved", saved, "--to", recovered.to_str().unwrap()],
    );
    assert_eq!(
        fs::read(recovered.join("a.txt")).unwrap(),
        b"unsaved desk edit\n"
    );
    let again = json(
        &desk,
        desk.root(),
        &["resume", "shop-api", "--to", desk_ws.to_str().unwrap()],
    );
    assert!(again["saved_ref"].is_null(), "{again}");
}

#[test]
fn resume_without_identity_explains() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let ws = laptop.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    ok(&laptop, &ws, &["init"]);
    // The desk key is never added: its own identity cannot open the store.
    ok(&desk, desk.root(), &["key", "show"]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(&laptop, &ws, &["remote", "add", "store", &url]);
    ok(&laptop, &ws, &["snap"]);
    ok(&laptop, &ws, &["push"]);
    let output = run(&desk, desk.root(), &["resume", "shop-api", "--from", &url]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("identity.txt"), "{stderr}");
    assert!(stderr.contains("copy the identity file"), "{stderr}");
    assert!(stderr.contains("key add --passphrase"), "{stderr}");
}

#[test]
fn handoff_warns_on_recent_session_write() {
    let env = TestEnv::new();
    set_machine_name(&env, "laptop");
    let ws = env.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    let _session = claude_session(&env, &ws, "sid-1");
    ok(&env, &ws, &["init"]);
    let url = format!("file://{}", env.root().join("remote").display());
    ok(&env, &ws, &["remote", "add", "store", &url]);
    let output = run(&env, &ws, &["handoff", "store"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(stderr.contains("may still be running"), "{stderr}");
}

#[test]
fn handoff_releases_in_same_cas() {
    let env = TestEnv::new();
    set_machine_name(&env, "laptop");
    let ws = env.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    ok(&env, &ws, &["init"]);
    let url = format!("file://{}", env.root().join("remote").display());
    ok(&env, &ws, &["remote", "add", "store", &url]);
    ok(&env, &ws, &["snap"]);
    let pushed = json(&env, &ws, &["push"]);
    assert_eq!(pushed["version"], 1);
    write_file(&ws, "a.txt", b"two\n");
    let handed = json(&env, &ws, &["handoff", "store"]);
    assert_eq!(handed["released"], true);
    // One compare-and-swap moved the head and released: the remote ref
    // is version 2 (not 3, which a separate release would leave),
    // fence 1, owner none, pointing at the handed-off snapshot.
    let refs = json(&env, &ws, &["refs", "store"]);
    let main = refs["refs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "main")
        .unwrap()
        .clone();
    assert_eq!(main["version"], 2);
    assert_eq!(main["fence"], 1);
    assert_eq!(main["owner"], Value::Null);
    assert_eq!(main["snapshot"], handed["snapshot"]);
}
