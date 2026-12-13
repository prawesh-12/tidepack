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

fn run_confirm(env: &TestEnv, dir: &Path, args: &[&str], answer: &str) -> Output {
    env.command(confirm_binary())
        .current_dir(dir)
        .args(args)
        .env("TIDEPACK_TEST_CONFIRM", answer)
        .output()
        .unwrap()
}

fn json_confirm(env: &TestEnv, dir: &Path, args: &[&str], answer: &str) -> Value {
    let mut all = args.to_vec();
    all.push("--json");
    let output = run_confirm(env, dir, &all, answer);
    assert!(
        output.status.success(),
        "tidepack {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(&String::from_utf8(output.stdout).unwrap()).unwrap()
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
/// machine's key already added. Returns (laptop ws, remote url, head,
/// repository id).
fn pushed_workspace(laptop: &TestEnv, desk: &TestEnv) -> (PathBuf, String, Value, String) {
    let ws = laptop.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    let started = json(laptop, &ws, &["init"]);
    let repo_id = started["repository"].as_str().unwrap().to_owned();
    let desk_key = ok(desk, desk.root(), &["key", "show"]);
    ok(laptop, &ws, &["key", "add", desk_key.trim()]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(laptop, &ws, &["remote", "add", "store", &url]);
    ok(laptop, &ws, &["snap", "-m", "first"]);
    let pushed = json(laptop, &ws, &["push"]);
    assert_eq!(pushed["up_to_date"], false);
    (ws, url, pushed, repo_id)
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
    let started = json(&laptop, &ws, &["init"]);
    let repo_id = started["repository"].as_str().unwrap().to_owned();
    let desk_key = ok(&desk, desk.root(), &["key", "show"]);
    ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
    // The space in the remote root is deliberate: pickup arguments carry
    // it as one argv element, and the display line must quote it.
    let url = format!("file://{}", laptop.root().join("remote store").display());
    ok(&laptop, &ws, &["remote", "add", "store", &url]);

    // A second repository in the same remote root: pickup has to select
    // between them by the full id the handoff emitted.
    let other = laptop.workspace("other-app");
    write_file(&other, "other.txt", b"other\n");
    ok(&laptop, &other, &["init"]);
    ok(&laptop, &other, &["key", "add", desk_key.trim()]);
    ok(&laptop, &other, &["remote", "add", "store", &url]);
    ok(&laptop, &other, &["snap", "-m", "other"]);
    let other_pushed = json(&laptop, &other, &["push"]);
    assert_eq!(other_pushed["up_to_date"], false);

    let handed = json(&laptop, &ws, &["handoff", "store"]);
    assert_eq!(handed["released"], true);
    let first_bytes = handed["bytes_sent"].as_u64().unwrap();
    assert!(first_bytes > 0);

    // The emitted pickup arguments, exactly as a fresh receiver runs them.
    assert_eq!(handed["repository"], repo_id);
    assert_eq!(handed["needs_location"], false);
    let expected_argv = vec![
        "resume".to_string(),
        repo_id.clone(),
        "--ref".to_string(),
        "main".to_string(),
        "--from".to_string(),
        url.clone(),
    ];
    assert_eq!(handed["resume_argv"], serde_json::json!(expected_argv));
    let resume_command = handed["resume_command"].as_str().unwrap();
    assert!(
        resume_command.contains(&format!("'{url}'")),
        "display line must quote the URL with a space: {resume_command}"
    );
    let pickup: Vec<String> = handed["resume_argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap().to_owned())
        .collect();

    // A full id that is not under the remote is refused, never settled
    // for a repository that happens to be there.
    let missing = "0".repeat(32);
    let nowhere = desk.root().join("nowhere");
    let nowhere_text = nowhere.to_string_lossy().into_owned();
    let output = run(
        &desk,
        desk.root(),
        &["resume", &missing, "--from", &url, "--to", &nowhere_text],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains(&format!("no repository {missing} under")),
        "{stderr}"
    );
    assert!(!nowhere.exists());

    // The desk machine resumes at a renamed path (with a space in it),
    // using the emitted arguments plus only the destination choice.
    let desk_ws = desk.workspace("shop-api desk");
    let mut desk_args = pickup.clone();
    desk_args.push("--to".to_string());
    desk_args.push(desk_ws.to_string_lossy().into_owned());
    let desk_refs: Vec<&str> = desk_args.iter().map(String::as_str).collect();
    let output = run(&desk, desk.root(), &desk_refs);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.contains("claude --resume sid-1"), "{stdout}");
    assert!(
        stdout.contains(&format!("cd '{}' &&", desk_ws.display())),
        "{stdout}"
    );
    assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");
    assert!(
        !desk_ws.join("other.txt").exists(),
        "the other repository must not be selected"
    );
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

    // A fork handoff carries its non-main ref in the emitted arguments,
    // and the receiver resumes that ref under a renamed path.
    let forked = laptop.root().join("ws").join("shop-api-returned");
    ok(
        &laptop,
        &ws,
        &["fork", "returned", "--to", forked.to_str().unwrap()],
    );
    write_file(&forked, "a.txt", b"fork work\n");
    let fork_handed = json(&laptop, &forked, &["handoff", "store"]);
    assert_eq!(fork_handed["repository"], repo_id);
    assert_eq!(fork_handed["needs_location"], false);
    let fork_pickup: Vec<String> = fork_handed["resume_argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap().to_owned())
        .collect();
    assert!(
        fork_pickup
            .windows(2)
            .any(|pair| pair == ["--ref", "fork/returned"]),
        "{fork_pickup:?}"
    );
    let desk_fork_ws = desk.workspace("shop-api forked");
    let mut fork_args = fork_pickup;
    fork_args.push("--to".to_string());
    fork_args.push(desk_fork_ws.to_string_lossy().into_owned());
    let fork_refs: Vec<&str> = fork_args.iter().map(String::as_str).collect();
    ok(&desk, desk.root(), &fork_refs);
    assert_eq!(
        fs::read(desk_fork_ws.join("a.txt")).unwrap(),
        b"fork work\n"
    );
    let fork_refs_local = json(&desk, &desk_fork_ws, &["refs"]);
    let fork_names: Vec<&str> = fork_refs_local["refs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert!(fork_names.contains(&"fork/returned"), "{fork_names:?}");

    // Reviewed leg: prepare and apply bind the exact snapshot, the
    // pickup carries --expect-snapshot, and edits made on the laptop
    // while the desk works survive on a side ref when work returns.
    write_file(&ws, "a.txt", b"reviewed work\n");
    write_file(&ws, "staged.txt", b"staged\n");
    let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
    assert_eq!(prepared["state"], "prepared");
    let op = prepared["operation_id"].as_str().unwrap().to_owned();
    let reviewed_snapshot = prepared["snapshot"].clone();
    let applied = json_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
    assert_eq!(applied["released"], true);
    assert_eq!(applied["snapshot"], reviewed_snapshot);
    let reviewed_pickup: Vec<String> = applied["resume_argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap().to_owned())
        .collect();
    assert!(
        reviewed_pickup.windows(2).any(|pair| pair
            == [
                "--expect-snapshot".to_string(),
                reviewed_snapshot.as_str().unwrap().to_string()
            ]),
        "{reviewed_pickup:?}"
    );

    let desk_reviewed = desk.workspace("shop-api reviewed");
    let mut review_args = reviewed_pickup.clone();
    review_args.push("--to".to_string());
    review_args.push(desk_reviewed.to_string_lossy().into_owned());
    let review_refs: Vec<&str> = review_args.iter().map(String::as_str).collect();
    ok(&desk, desk.root(), &review_refs);
    assert_eq!(
        fs::read(desk_reviewed.join("a.txt")).unwrap(),
        b"reviewed work\n"
    );
    assert_eq!(
        fs::read(desk_reviewed.join("staged.txt")).unwrap(),
        b"staged\n"
    );

    // Local-only laptop edits while the desk works.
    write_file(&ws, "a.txt", b"laptop local\n");
    write_file(&ws, "local-only.txt", b"keep me\n");

    write_file(&desk_reviewed, "a.txt", b"returned work\n");
    json(&desk, &desk_reviewed, &["handoff", "store"]);
    let back = json(&laptop, &ws, &["resume", "shop-api"]);
    let saved_ref = back["saved_ref"].as_str().unwrap().to_owned();
    assert_eq!(fs::read(ws.join("a.txt")).unwrap(), b"returned work\n");
    assert!(!ws.join("local-only.txt").exists());
    let recovered = laptop.root().join("ws").join("recovered-reviewed");
    ok(
        &laptop,
        &ws,
        &[
            "fork",
            "reviewed-saved",
            &saved_ref,
            "--to",
            recovered.to_str().unwrap(),
        ],
    );
    assert_eq!(
        fs::read(recovered.join("local-only.txt")).unwrap(),
        b"keep me\n"
    );
    assert_eq!(
        fs::read(recovered.join("a.txt")).unwrap(),
        b"laptop local\n"
    );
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
    let (ws, url, pushed, repo_id) = pushed_workspace(&laptop, &desk);
    let desk_ws = desk.workspace("shop-api");
    let output = run(
        &desk,
        desk.root(),
        &[
            "resume",
            &repo_id,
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

    // A legacy snapshot seeded through ordinary snap and push (handoff
    // refuses this layout): a clean receiver must refuse it before
    // claiming anything, and must not create the target folder.
    let legacy = laptop.workspace("linked-legacy");
    write_file(&legacy, "a.txt", b"legacy\n");
    let elsewhere = laptop.root().join("elsewhere-main");
    write_file(
        &legacy,
        ".git",
        format!(
            "gitdir: {}\n",
            elsewhere.join(".git/worktrees/linked-legacy").display()
        )
        .as_bytes(),
    );
    let started = json(&laptop, &legacy, &["init"]);
    let legacy_repo = started["repository"].as_str().unwrap().to_owned();
    let desk_key = ok(&desk, desk.root(), &["key", "show"]);
    ok(&laptop, &legacy, &["key", "add", desk_key.trim()]);
    let legacy_url = format!("file://{}", laptop.root().join("remote-legacy").display());
    ok(&laptop, &legacy, &["remote", "add", "store", &legacy_url]);
    ok(&laptop, &legacy, &["snap", "-m", "legacy"]);
    let legacy_pushed = json(&laptop, &legacy, &["push"]);
    assert_eq!(legacy_pushed["up_to_date"], false);
    let legacy_before = main_ref(&laptop, &legacy);

    let desk_legacy = desk.root().join("ws").join("linked-legacy-copy");
    let output = run(
        &desk,
        desk.root(),
        &[
            "resume",
            &legacy_repo,
            "--from",
            &legacy_url,
            "--to",
            &desk_legacy.to_string_lossy(),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "legacy gitfile snapshot must be refused: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("this checkout's Git metadata is outside it (.git is a file"),
        "{stderr}"
    );
    assert!(stderr.contains("make a standalone clone"), "{stderr}");
    assert!(!desk_legacy.exists(), "no checkout folder may be created");
    assert_eq!(main_ref(&laptop, &legacy), legacy_before);

    // A safe standalone repository: the receiver's Git works with the
    // original folder gone.
    let laptop_git = TestEnv::new();
    let desk_git = TestEnv::new();
    set_machine_name(&laptop_git, "laptop");
    set_machine_name(&desk_git, "desk");
    let git_ws = laptop_git.workspace("shop-git");
    write_file(&git_ws, "tracked.txt", b"committed\n");
    git(&laptop_git, &git_ws, &["init", "-q"]);
    git(&laptop_git, &git_ws, &["add", "tracked.txt"]);
    git(&laptop_git, &git_ws, &["commit", "-qm", "first"]);
    write_file(&git_ws, "tracked.txt", b"edited\n");
    write_file(&git_ws, "note.txt", b"untracked\n");
    let started = json(&laptop_git, &git_ws, &["init"]);
    let git_repo = started["repository"].as_str().unwrap().to_owned();
    let desk_git_key = ok(&desk_git, desk_git.root(), &["key", "show"]);
    ok(&laptop_git, &git_ws, &["key", "add", desk_git_key.trim()]);
    let git_url = format!("file://{}", laptop_git.root().join("remote-git").display());
    ok(&laptop_git, &git_ws, &["remote", "add", "store", &git_url]);
    ok(&laptop_git, &git_ws, &["snap", "-m", "git"]);
    let git_pushed = json(&laptop_git, &git_ws, &["push"]);
    assert_eq!(git_pushed["up_to_date"], false);
    // The original folder goes away; only the remote stays reachable.
    let gone = git_ws.parent().unwrap().join("shop-git-offline");
    fs::rename(&git_ws, &gone).unwrap();

    let desk_git_ws = desk_git.workspace("shop-git-copy");
    ok(
        &desk_git,
        desk_git.root(),
        &[
            "resume",
            &git_repo,
            "--from",
            &git_url,
            "--to",
            &desk_git_ws.to_string_lossy(),
        ],
    );
    let status = git_out(&desk_git, &desk_git_ws, &["status", "--porcelain"]);
    assert!(status.contains(" M tracked.txt"), "{status}");
    assert!(status.contains("?? note.txt"), "{status}");
}

/// Move a local ref to an older snapshot directly in the store. Used to
/// stand at an ancestor (or a diverged sibling) whose objects this store
/// already knows — a combination the pull/move-ref flows do not leave
/// behind, but the readiness classification must still answer for.
fn rewind_local_ref(env: &TestEnv, repo: &str, ref_text: &str, target: tidepack_core::ObjectId) {
    use tidepack_core::RefName;
    use tidepack_store::{CommitOutcome, CommitRequest, RefUpdate, RepoId, Store};

    let repo_id: RepoId = repo.parse().unwrap();
    let identity = tidepack_store::load_or_create_identity(env.paths().config_dir()).unwrap();
    let store = Store::open(&env.paths(), repo_id, &[Box::new(identity)]).unwrap();
    let name = RefName::parse(ref_text).unwrap();
    let state = store.db().read_ref(&name, store.crypto()).unwrap().unwrap();
    let outcome = store
        .begin_write()
        .unwrap()
        .commit(CommitRequest {
            ref_update: Some(RefUpdate {
                name,
                expect_version: Some(state.version),
                new_snapshot: target,
                ownership: None,
            }),
            ..CommitRequest::default()
        })
        .unwrap();
    assert!(
        matches!(outcome, CommitOutcome::Committed { .. }),
        "{outcome:?}"
    );
}

fn ready_files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                found.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    found.sort();
    found
}

/// Remote readiness rows: absent, matches, behind, a remote head this
/// store does not know, diverged, ahead, unreachable, and a vanished
/// remote that was seen before. Ready creates nothing on the remote and
/// releases nothing; a vanished-but-seen remote is an integrity error.
#[test]
fn ready_remote_table() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let ws = laptop.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    let started = json(&laptop, &ws, &["init"]);
    let repo_id = started["repository"].as_str().unwrap().to_owned();
    let desk_key = ok(&desk, desk.root(), &["key", "show"]);
    ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(&laptop, &ws, &["remote", "add", "store", &url]);
    let snap_a = json(&laptop, &ws, &["snap", "-m", "a"]);
    let a_id: tidepack_core::ObjectId = snap_a["snapshot"].as_str().unwrap().parse().unwrap();

    let ready = |dir: &Path| -> Value { json(&laptop, dir, &["ready", "store"]) };
    let remote_repo_dir = laptop.root().join("remote").join(&repo_id);

    // Absent: nothing pushed yet, and ready must not create the remote.
    let absent = ready(&ws);
    assert_eq!(absent["remote"]["state"], "absent");
    assert_eq!(absent["remote"]["snapshot"], Value::Null);
    assert_eq!(absent["remote"]["reason"], Value::Null);
    assert_eq!(absent["state"], "changes_pending");
    assert_eq!(absent["next_action"], "handoff");
    assert!(
        !remote_repo_dir.exists(),
        "ready created the remote repository"
    );

    // Matches after the first push; ready leaves the remote untouched.
    let pushed = json(&laptop, &ws, &["push"]);
    assert_eq!(pushed["up_to_date"], false);
    let ref_before = main_ref(&laptop, &ws);
    let files_before = ready_files(&remote_repo_dir);
    let matched = ready(&ws);
    assert_eq!(matched["remote"]["state"], "matches");
    assert_eq!(matched["remote"]["snapshot"], snap_a["snapshot"]);
    assert_eq!(matched["remote"]["version"], ref_before["version"]);
    assert_eq!(matched["remote"]["fence"], ref_before["fence"]);
    assert_eq!(matched["remote"]["owner"], "unowned");
    assert_eq!(matched["state"], "remote_matches");
    assert_eq!(matched["next_action"], "none");
    let human = ok(&laptop, &ws, &["ready", "store"]);
    assert!(human.contains("matches"), "{human}");
    assert!(
        !human.contains("updated this machine's record"),
        "push already recorded this ref: {human}"
    );
    assert_eq!(main_ref(&laptop, &ws), ref_before);
    assert_eq!(ready_files(&remote_repo_dir), files_before);

    // Behind: a newer local snapshot the remote lacks.
    write_file(&ws, "a.txt", b"two\n");
    let snap_b = json(&laptop, &ws, &["snap", "-m", "b"]);
    let b_id: tidepack_core::ObjectId = snap_b["snapshot"].as_str().unwrap().parse().unwrap();
    let behind = ready(&ws);
    assert_eq!(behind["remote"]["state"], "behind");
    assert_eq!(behind["remote"]["snapshot"], snap_a["snapshot"]);
    assert_eq!(behind["local"]["snapshot"], snap_b["snapshot"]);
    assert_eq!(behind["state"], "changes_pending");
    assert_eq!(behind["next_action"], "handoff");
    assert!(
        behind["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["reason"] == "remote_behind")
    );

    // Unknown head: the desk resumes at A, edits, snaps and pushes. This
    // store does not know that snapshot, so ancestry stays unknown. The
    // human run is first: it records the observation and says so.
    let desk_ws = desk.workspace("shop-api-desk");
    ok(
        &desk,
        desk.root(),
        &[
            "resume",
            &repo_id,
            "--from",
            &url,
            "--to",
            &desk_ws.to_string_lossy(),
        ],
    );
    write_file(&desk_ws, "a.txt", b"three\n");
    let snap_c = json(&desk, &desk_ws, &["snap", "-m", "c"]);
    let c_id: tidepack_core::ObjectId = snap_c["snapshot"].as_str().unwrap().parse().unwrap();
    json(&desk, &desk_ws, &["push"]);
    let human = ok(&laptop, &ws, &["ready", "store"]);
    assert!(
        human.contains("unknown (remote head not in this store)"),
        "{human}"
    );
    assert!(
        human.contains("(updated this machine's record of the remote ref)"),
        "{human}"
    );
    let unknown_head = ready(&ws);
    assert_eq!(unknown_head["remote"]["state"], "unknown");
    assert_eq!(unknown_head["remote"]["reason"], "remote_head_not_local");
    assert_eq!(unknown_head["state"], "unknown");
    assert_eq!(unknown_head["next_action"], "inspect_remote");

    // Diverged and ahead: pull so both histories are known here, then
    // stand this ref at the sibling (B) and at the ancestor (A). The
    // folder is rewritten to match each rewound head, since the pull
    // left its stat cache describing the pulled snapshot.
    ok(&laptop, &ws, &["pull", "store"]);
    rewind_local_ref(&laptop, &repo_id, "main", b_id);
    write_file(&ws, "a.txt", b"two\n");
    let diverged = ready(&ws);
    assert_eq!(diverged["remote"]["state"], "diverged");
    assert_eq!(diverged["state"], "diverged");
    assert_eq!(diverged["next_action"], "inspect_remote");

    rewind_local_ref(&laptop, &repo_id, "main", a_id);
    write_file(&ws, "a.txt", b"one\n");
    let ahead = ready(&ws);
    assert_eq!(ahead["remote"]["state"], "ahead");
    assert_eq!(ahead["next_action"], "inspect_remote");
    let human = ok(&laptop, &ws, &["ready", "store"]);
    assert!(human.contains("ahead (has "), "{human}");

    // Stand back at the remote head: refs agree again.
    rewind_local_ref(&laptop, &repo_id, "main", c_id);
    write_file(&ws, "a.txt", b"three\n");
    let matched_again = ready(&ws);
    assert_eq!(matched_again["remote"]["state"], "matches");

    // Unreachable: an ssh remote whose port refuses the connection is a
    // completed observation (exit 0), never a claim of readiness.
    ok(&laptop, &ws, &["remote", "add", "bad", "ssh://127.0.0.1:1"]);
    let unreachable = json(&laptop, &ws, &["ready", "bad"]);
    assert_eq!(unreachable["remote"]["state"], "unknown");
    assert_eq!(unreachable["remote"]["reason"], "unreachable");
    // Adding the remote edited .tidepack.toml, so the workspace itself
    // has a pending change; the unknown remote stays a blocker.
    assert_eq!(unreachable["state"], "changes_pending");
    assert!(
        unreachable["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|blocker| blocker["reason"] == "remote_unknown")
    );

    // Integrity: the remote repository vanishes after being seen. Ready
    // exits 4 and prints nothing on stdout.
    fs::remove_dir_all(&remote_repo_dir).unwrap();
    let output = run(&laptop, &ws, &["ready", "store"]);
    assert_eq!(
        output.status.code(),
        Some(4),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "integrity failure printed on stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn codex_session(env: &TestEnv, ws: &Path, uuid: &str) -> PathBuf {
    let rel = format!("sessions/2026/01/01/rollout-2026-01-01T00-00-00-{uuid}.jsonl");
    write_file(
        env.paths().codex_home(),
        &rel,
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{uuid}\",\"cwd\":\"{}\"}}}}\n{{\"type\":\"turn_context\",\"payload\":{{\"cwd\":\"{}\"}}}}\n",
            ws.to_string_lossy(),
            ws.to_string_lossy()
        )
        .as_bytes(),
    )
}

fn set_mtime(path: &Path, when: SystemTime) {
    fs::File::open(path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(when))
        .unwrap();
}

/// Selection rows: an explicit older choice launches only that
/// conversation, ambiguity refuses before claiming, invalid and absent
/// ids fail cleanly, a missing agent binary leaves a restored folder,
/// an unknown format is copied but never launched, and listing pages
/// stably by (agent, id).
#[test]
fn session_selection_table() {
    use std::os::unix::fs::PermissionsExt;

    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let ws = laptop.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    let older = "11111111-1111-1111-1111-111111111111";
    let newer = "22222222-2222-2222-2222-222222222222";
    let codex_id = "33333333-3333-3333-3333-333333333333";
    let older_file = claude_session(&laptop, &ws, older);
    let newer_file = claude_session(&laptop, &ws, newer);
    let codex_file = codex_session(&laptop, &ws, codex_id);
    let past = SystemTime::now() - std::time::Duration::from_secs(3600);
    set_mtime(&older_file, past);

    let started = json(&laptop, &ws, &["init"]);
    let _repo_id = started["repository"].as_str().unwrap().to_owned();
    let desk_key = ok(&desk, desk.root(), &["key", "show"]);
    ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(&laptop, &ws, &["remote", "add", "store", &url]);

    // Listing: sorted by (agent, id), states from write times.
    let listed = json(&laptop, &ws, &["ready", "--list-sessions"]);
    let rows: Vec<(String, String, String)> = listed["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["agent"].as_str().unwrap().to_string(),
                row["id"].as_str().unwrap().to_string(),
                row["state"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            (
                "claude".to_string(),
                older.to_string(),
                "usable".to_string()
            ),
            (
                "claude".to_string(),
                newer.to_string(),
                "settling".to_string()
            ),
            (
                "codex".to_string(),
                codex_id.to_string(),
                "settling".to_string()
            ),
        ]
    );
    assert_eq!(listed["next_cursor"], Value::Null);

    // The handoff choice becomes the capture preference and rides in
    // the pickup arguments.
    let handed = json(
        &laptop,
        &ws,
        &["handoff", "store", "--agent", "claude", "--session", older],
    );
    assert_eq!(handed["released"], true);
    let pickup: Vec<String> = handed["resume_argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|word| word.as_str().unwrap().to_owned())
        .collect();
    assert!(
        pickup
            .windows(2)
            .any(|pair| pair == ["--agent".to_string(), "claude".to_string()])
            && pickup
                .windows(2)
                .any(|pair| pair == ["--session".to_string(), older.to_string()]),
        "{pickup:?}"
    );
    let _ = (&newer_file, &codex_file);

    // Fake agent binaries record the argv they were launched with.
    let fake_bin = desk.root().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    for agent in ["claude", "codex"] {
        let record = desk.root().join(format!("record-{agent}"));
        let script = fake_bin.join(agent);
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
                record.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path_env = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let run_desk = |env: &TestEnv, args: &[String]| {
        env.cmd()
            .current_dir(env.root())
            .env("PATH", &path_env)
            .args(args)
            .output()
            .unwrap()
    };

    // Explicit older choice: only that conversation launches.
    let desk_ws = desk.workspace("shop-api-desk");
    let mut args = pickup.clone();
    args.push("--to".to_string());
    args.push(desk_ws.to_string_lossy().into_owned());
    args.push("--launch".to_string());
    let output = run_desk(&desk, &args);
    assert!(
        output.status.success(),
        "resume --launch failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The record also holds the adapters' `--version` probe lines;
    // the launch line itself must be the chosen conversation.
    let claude_record = fs::read_to_string(desk.root().join("record-claude")).unwrap();
    assert!(
        claude_record.contains(&format!("--resume {older}")),
        "{claude_record}"
    );
    // Codex probes its version during import, but never launches.
    if let Ok(codex_record) = fs::read_to_string(desk.root().join("record-codex")) {
        assert!(!codex_record.contains("resume"), "{codex_record}");
    }
    assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");

    // Ambiguous launch on a fresh receiver: refused before claiming.
    let ref_before = main_ref(&laptop, &ws);
    let desk2_ws = desk.root().join("ws").join("copy-b");
    let mut ambiguous = pickup.clone();
    // Drop the carried choice: launch with no selection at all.
    let mut stripped: Vec<String> = Vec::new();
    let mut skip_next = false;
    for word in &ambiguous {
        if skip_next {
            skip_next = false;
            continue;
        }
        if word == "--agent" || word == "--session" {
            skip_next = true;
            continue;
        }
        stripped.push(word.clone());
    }
    ambiguous = stripped;
    ambiguous.push("--to".to_string());
    ambiguous.push(desk2_ws.to_string_lossy().into_owned());
    ambiguous.push("--launch".to_string());
    let output = run_desk(&desk, &ambiguous);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("ambiguous"), "{stderr}");
    assert!(!desk2_ws.exists(), "ambiguous launch created the folder");
    assert_eq!(main_ref(&laptop, &ws), ref_before);

    // An absent id is refused before claiming; a malformed id is a
    // usage error before anything runs.
    let mut absent = pickup.clone();
    let at = absent.iter().position(|word| word == "--session").unwrap();
    absent[at + 1] = "99999999-9999-9999-9999-999999999999".to_string();
    let desk2_ws2 = desk.root().join("ws").join("copy-c");
    absent.push("--to".to_string());
    absent.push(desk2_ws2.to_string_lossy().into_owned());
    let output = run(
        &desk,
        desk.root(),
        &absent.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("is not in this snapshot"), "{stderr}");
    assert!(!desk2_ws2.exists());
    assert_eq!(main_ref(&laptop, &ws), ref_before);

    let output = run(
        &laptop,
        &ws,
        &[
            "handoff",
            "store",
            "--agent",
            "claude",
            "--session",
            "bad/id",
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Missing agent binary: files restore, launch reports retryably.
    // A fresh home carrying the same enrolled identity (the documented
    // identity-file copy), so no earlier import conflicts with this one.
    let desk3 = TestEnv::new();
    fs::create_dir_all(desk3.paths().config_dir()).unwrap();
    fs::copy(
        desk.paths().config_dir().join("identity.txt"),
        desk3.paths().config_dir().join("identity.txt"),
    )
    .unwrap();
    let desk3_ws = desk3.root().join("ws").join("copy-d");
    let mut missing = pickup.clone();
    missing.push("--to".to_string());
    missing.push(desk3_ws.to_string_lossy().into_owned());
    missing.push("--launch".to_string());
    missing.push("--force".to_string());
    let empty_path = desk3.root().join("empty-path");
    fs::create_dir_all(&empty_path).unwrap();
    let output = desk3
        .cmd()
        .current_dir(desk3.root())
        .env("PATH", empty_path.to_string_lossy().into_owned())
        .args(missing.iter().map(String::as_str).collect::<Vec<_>>())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("could not launch"), "{stderr}");
    assert_eq!(fs::read(desk3_ws.join("a.txt")).unwrap(), b"one\n");

    // Unknown format: copied untouched, never launched, and an
    // explicit choice for it is refused at handoff.
    let laptop_u = TestEnv::new();
    let desk_u = TestEnv::new();
    set_machine_name(&laptop_u, "laptop");
    set_machine_name(&desk_u, "desk");
    let ws_u = laptop_u.workspace("shop-api");
    write_file(&ws_u, "a.txt", b"one\n");
    let garbage = claude_session(&laptop_u, &ws_u, "sid-x");
    fs::write(&garbage, b"not json at all\n").unwrap();
    let started_u = json(&laptop_u, &ws_u, &["init"]);
    let repo_u = started_u["repository"].as_str().unwrap().to_owned();
    let desk_key_u = ok(&desk_u, desk_u.root(), &["key", "show"]);
    ok(&laptop_u, &ws_u, &["key", "add", desk_key_u.trim()]);
    let url_u = format!("file://{}", laptop_u.root().join("remote").display());
    ok(&laptop_u, &ws_u, &["remote", "add", "store", &url_u]);
    let refused = run(
        &laptop_u,
        &ws_u,
        &[
            "handoff",
            "store",
            "--agent",
            "claude",
            "--session",
            "sid-x",
        ],
    );
    let stderr = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert_eq!(refused.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("not recognised"), "{stderr}");

    let handed_u = json(&laptop_u, &ws_u, &["handoff", "store"]);
    assert_eq!(handed_u["released"], true);
    let desk_u_ws = desk_u.workspace("shop-api-desk");
    ok(
        &desk_u,
        desk_u.root(),
        &[
            "resume",
            &repo_u,
            "--from",
            &url_u,
            "--to",
            &desk_u_ws.to_string_lossy(),
        ],
    );
    let restored = desk_u
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encode_for_test(&desk_u_ws))
        .join("sid-x.jsonl");
    assert_eq!(fs::read(&restored).unwrap(), b"not json at all\n");

    // Pagination: 21 candidates, page of 20, cursor, then a stale one.
    let pager = TestEnv::new();
    let ws_p = pager.workspace("shop-api");
    write_file(&ws_p, "a.txt", b"one\n");
    for index in 0..21 {
        claude_session(&pager, &ws_p, &format!("sid-{index:02}"));
    }
    ok(&pager, &ws_p, &["init"]);
    ok(&pager, &ws_p, &["snap", "-m", "seed"]);
    let page1 = json(&pager, &ws_p, &["ready", "--list-sessions"]);
    assert_eq!(page1["sessions"].as_array().unwrap().len(), 20);
    let cursor = page1["next_cursor"].as_str().unwrap().to_owned();
    assert_eq!(cursor, "20:claude:sid-19");
    let page2 = json(
        &pager,
        &ws_p,
        &["ready", "--list-sessions", "--cursor", &cursor],
    );
    assert_eq!(page2["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(page2["sessions"][0]["id"], "sid-20");
    assert_eq!(page2["next_cursor"], Value::Null);
    let human = ok(&pager, &ws_p, &["ready", "--list-sessions"]);
    assert!(human.contains("1 more:"), "{human}");
    fs::remove_file(
        pager
            .paths()
            .claude_config_dir()
            .join("projects")
            .join(encode_for_test(&ws_p))
            .join("sid-05.jsonl"),
    )
    .unwrap();
    let stale = run(
        &pager,
        &ws_p,
        &["ready", "--list-sessions", "--cursor", &cursor],
    );
    let stderr = String::from_utf8_lossy(&stale.stderr).into_owned();
    assert_eq!(stale.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("changed"), "{stderr}");
}

fn operation_record(env: &TestEnv, repo: &str, op: &str) -> Value {
    let path = env
        .paths()
        .state_dir()
        .join("operations")
        .join(repo)
        .join(format!("{op}.json"));
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

/// Reviewed-preparation rows: prepare sends nothing and leaves a local
/// recovery snapshot, blocked scans reveal no secret and leave no
/// plan, changed inputs/remote/expired/declined applies refuse without
/// releasing, and concurrent applies release exactly once.
#[test]
fn prepare_handoff_table() {
    let scenario = || {
        let laptop = TestEnv::new();
        let desk = TestEnv::new();
        set_machine_name(&laptop, "laptop");
        set_machine_name(&desk, "desk");
        let ws = laptop.workspace("shop-api");
        write_file(&ws, "a.txt", b"one\n");
        let started = json(&laptop, &ws, &["init"]);
        let repo = started["repository"].as_str().unwrap().to_owned();
        let desk_key = ok(&desk, desk.root(), &["key", "show"]);
        ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
        let url = format!("file://{}", laptop.root().join("remote").display());
        ok(&laptop, &ws, &["remote", "add", "store", &url]);
        (laptop, desk, ws, repo, url)
    };

    // Happy path: prepare sends nothing, apply releases exactly once.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        assert_eq!(prepared["state"], "prepared");
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        assert_eq!(op.len(), 32);
        let snapshot = prepared["snapshot"].as_str().unwrap().to_owned();
        let log = json(&laptop, &ws, &["log"]);
        assert!(
            log["snapshots"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["id"] == snapshot),
            "prepare left no local recovery snapshot: {log}"
        );
        assert!(
            !laptop.root().join("remote").join(&repo).exists(),
            "prepare created the remote repository"
        );
        let shown = json(&laptop, &ws, &["operation", "show", &op]);
        assert_eq!(shown["stage"], "prepared");
        assert_eq!(shown["expected"]["kind"], "absent");
        assert_eq!(shown["next_action"], "apply");

        let applied = json_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        assert_eq!(applied["released"], true);
        assert_eq!(applied["operation_id"], op);
        let refs = json(&laptop, &ws, &["refs", "store"]);
        let main = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        assert_eq!(main["version"], 1);
        assert_eq!(main["fence"], 1);
        assert_eq!(main["owner"], Value::Null);
        let shown = json(&laptop, &ws, &["operation", "show", &op]);
        assert_eq!(shown["stage"], "released");
        assert_eq!(shown["achieved"]["version"], 1);
        // Pickup carries the reviewed snapshot guard.
        let argv: Vec<String> = applied["resume_argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|word| word.as_str().unwrap().to_owned())
            .collect();
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--expect-snapshot".to_string(), snapshot.clone()]),
            "{argv:?}"
        );
    }

    // Edited after prepare: apply refuses, nothing is sent.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        write_file(&ws, "a.txt", b"edited after prepare\n");
        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(3), "{stderr}");
        assert!(stderr.contains("changed since prepare"), "{stderr}");
        assert!(!laptop.root().join("remote").join(&repo).exists());
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["stage"], "Aborted");
        assert_eq!(record["reason"], "inputs_changed");
    }

    // Remote moved after prepare: the expectation refuses the apply.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        json(&laptop, &ws, &["push"]);
        let before = main_ref(&laptop, &ws);
        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(3), "{stderr}");
        assert!(stderr.contains("moved since it was reviewed"), "{stderr}");
        assert_eq!(main_ref(&laptop, &ws), before);
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["reason"], "remote_moved");
    }

    // Expired and declined plans mutate nothing on the remote.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let path = laptop
            .paths()
            .state_dir()
            .join("operations")
            .join(&repo)
            .join(format!("{op}.json"));
        let mut value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        value["expires_at_ms"] = Value::from(1);
        fs::write(&path, value.to_string()).unwrap();
        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("expired"), "{stderr}");
        assert_eq!(operation_record(&laptop, &repo, &op)["stage"], "Expired");
        assert!(!laptop.root().join("remote").join(&repo).exists());
    }
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "no");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("declined"), "{stderr}");
        assert_eq!(operation_record(&laptop, &repo, &op)["reason"], "declined");
        assert!(!laptop.root().join("remote").join(&repo).exists());
    }

    // Concurrent applies: exactly one release lands.
    {
        let (laptop, _desk, ws, _repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let outputs: Vec<Output> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        run_confirm(&laptop, &ws, &["handoff", "--apply", &op, "--json"], "yes")
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let wins = outputs
            .iter()
            .filter(|output| output.status.success())
            .count();
        assert_eq!(wins, 1, "{outputs:?}");
        let refs = json(&laptop, &ws, &["refs", "store"]);
        let main = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        assert_eq!(main["version"], 1);
        assert_eq!(main["fence"], 1);
    }

    // Unknown ids and flag conflicts refuse before anything runs.
    {
        let (laptop, _desk, ws, _repo, _url) = scenario();
        let output = run_confirm(
            &laptop,
            &ws,
            &["handoff", "--apply", &"0".repeat(32)],
            "yes",
        );
        assert_eq!(output.status.code(), Some(1));
        let output = run(&laptop, &ws, &["handoff", "store", "--apply", "abc"]);
        assert_eq!(output.status.code(), Some(2));
    }

    // A blocked scan leaves no usable plan and reveals no secret.
    {
        let laptop = TestEnv::new();
        set_machine_name(&laptop, "laptop");
        let ws = laptop.workspace("shop-api");
        let fake = format!("{}{}", "AKIA", "A".repeat(16));
        write_file(
            &ws,
            "key.txt",
            format!("aws_access_key_id = {fake}\n").as_bytes(),
        );
        let started = json(&laptop, &ws, &["init"]);
        let repo = started["repository"].as_str().unwrap().to_owned();
        let url = format!("file://{}", laptop.root().join("remote").display());
        ok(&laptop, &ws, &["remote", "add", "store", &url]);
        let output = run(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(5), "{stderr}");
        assert!(!stderr.contains(&fake), "secret leaked: {stderr}");
        let ops_dir = laptop.paths().state_dir().join("operations").join(&repo);
        let count = fs::read_dir(&ops_dir)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(count, 0, "blocked prepare left a plan behind");
    }
}

#[test]
fn resume_finds_store_by_name() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let (_ws, url, _pushed, repo_id) = pushed_workspace(&laptop, &desk);
    let desk_ws = desk.workspace("shop-api-desk");
    ok(
        &desk,
        desk.root(),
        &[
            "resume",
            &repo_id,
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
    let (_ws, url, _pushed, repo_id) = pushed_workspace(&laptop, &desk);
    let desk_ws = desk.workspace("shop-api-desk");
    ok(
        &desk,
        desk.root(),
        &[
            "resume",
            &repo_id,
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
    let (_ws, url, _pushed, repo_id) = pushed_workspace(&laptop, &desk);
    let desk_ws = desk.workspace("shop-api-desk");
    ok(
        &desk,
        desk.root(),
        &[
            "resume",
            &repo_id,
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

    // A known session conflict is refused before claiming: ownership
    // and fence stay put, the divergent local session is untouched,
    // and --force backs it up instead of losing it.
    let laptop2 = TestEnv::new();
    let desk2 = TestEnv::new();
    set_machine_name(&laptop2, "laptop");
    set_machine_name(&desk2, "desk");
    let ws2 = laptop2.workspace("shop-api");
    write_file(&ws2, "a.txt", b"one\n");
    let session2 = claude_session(&laptop2, &ws2, "sid-1");
    let started2 = json(&laptop2, &ws2, &["init"]);
    let repo2 = started2["repository"].as_str().unwrap().to_owned();
    let desk2_key = ok(&desk2, desk2.root(), &["key", "show"]);
    ok(&laptop2, &ws2, &["key", "add", desk2_key.trim()]);
    let url2 = format!("file://{}", laptop2.root().join("remote").display());
    ok(&laptop2, &ws2, &["remote", "add", "store", &url2]);
    ok(&laptop2, &ws2, &["snap", "-m", "v1"]);
    json(&laptop2, &ws2, &["push"]);
    let desk2_ws = desk2.workspace("shop-api-desk");
    ok(
        &desk2,
        desk2.root(),
        &[
            "resume",
            &repo2,
            "--from",
            &url2,
            "--to",
            &desk2_ws.to_string_lossy(),
        ],
    );
    // The desk's local copy diverges; the laptop takes the ref back,
    // grows the session, and hands it off again.
    let desk2_session = desk2
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encode_for_test(&desk2_ws))
        .join("sid-1.jsonl");
    {
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(&desk2_session)
            .unwrap()
            .write_all(b"local divergent line\n")
            .unwrap();
    }
    let divergent = fs::read(&desk2_session).unwrap();
    ok(&laptop2, &ws2, &["take", "store", "--force"]);
    {
        let mut grown = fs::read(&session2).unwrap();
        grown.extend_from_slice(
            format!(
                "{{\"sessionId\":\"sid-1\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"assistant\",\"message\":{{\"content\":\"more\"}}}}\n",
                ws2.to_string_lossy()
            )
            .as_bytes(),
        );
        fs::write(&session2, grown).unwrap();
    }
    json(&laptop2, &ws2, &["handoff", "store"]);
    let ref_before = main_ref(&laptop2, &ws2);

    let blocked = run(
        &desk2,
        desk2.root(),
        &[
            "resume",
            &repo2,
            "--from",
            &url2,
            "--to",
            &desk2_ws.to_string_lossy(),
        ],
    );
    let blocked_stderr = String::from_utf8_lossy(&blocked.stderr).into_owned();
    assert_eq!(blocked.status.code(), Some(3), "{blocked_stderr}");
    assert!(
        blocked_stderr.contains("existing session files differ"),
        "{blocked_stderr}"
    );
    assert_eq!(main_ref(&laptop2, &ws2), ref_before);
    assert_eq!(fs::read(&desk2_session).unwrap(), divergent);
    assert_eq!(fs::read(desk2_ws.join("a.txt")).unwrap(), b"one\n");

    ok(
        &desk2,
        desk2.root(),
        &[
            "resume",
            &repo2,
            "--from",
            &url2,
            "--to",
            &desk2_ws.to_string_lossy(),
            "--force",
        ],
    );
    let backups: Vec<PathBuf> = fs::read_dir(desk2_session.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.to_string_lossy().contains(".tidepack-bak-"))
        .collect();
    assert_eq!(backups.len(), 1, "{backups:?}");
    assert_eq!(fs::read(&backups[0]).unwrap(), divergent);
    let placed = String::from_utf8(fs::read(&desk2_session).unwrap()).unwrap();
    let desk2_ws_text = desk2_ws.to_string_lossy().into_owned();
    assert_eq!(
        placed.matches(desk2_ws_text.as_str()).count(),
        2,
        "{placed}"
    );
    assert!(!placed.contains("local divergent"), "{placed}");
}

#[test]
fn resume_without_identity_explains() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let ws = laptop.workspace("shop-api");
    write_file(&ws, "a.txt", b"one\n");
    let started = json(&laptop, &ws, &["init"]);
    let repo_id = started["repository"].as_str().unwrap().to_owned();
    // The desk key is never added: its own identity cannot open the store.
    ok(&desk, desk.root(), &["key", "show"]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(&laptop, &ws, &["remote", "add", "store", &url]);
    ok(&laptop, &ws, &["snap"]);
    ok(&laptop, &ws, &["push"]);
    let output = run(&desk, desk.root(), &["resume", &repo_id, "--from", &url]);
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

    // A reviewed apply rides exactly one CAS from the expectation.
    // (After the release above this machine must take the ref again
    // before its snapshots land on main rather than a side ref.)
    let taken = json(&env, &ws, &["take", "store"]);
    write_file(&ws, "a.txt", b"three\n");
    let prepared = json(&env, &ws, &["handoff", "store", "--prepare"]);
    let op = prepared["operation_id"].as_str().unwrap().to_owned();
    let reviewed = prepared["snapshot"].clone();
    let applied = json_confirm(&env, &ws, &["handoff", "--apply", &op], "yes");
    assert_eq!(applied["released"], true);
    assert_eq!(applied["snapshot"], reviewed);
    let refs = json(&env, &ws, &["refs", "store"]);
    let main = refs["refs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "main")
        .unwrap()
        .clone();
    assert_eq!(main["version"], taken["version"].as_u64().unwrap() + 1);
    assert_eq!(main["fence"], taken["fence"].as_u64().unwrap() + 1);
    assert_eq!(main["owner"], Value::Null);
    assert_eq!(main["snapshot"], reviewed);

    // An intervening push between prepare and apply refuses the old
    // plan without moving the ref again.
    json(&env, &ws, &["take", "store"]);
    write_file(&ws, "a.txt", b"four\n");
    let prepared2 = json(&env, &ws, &["handoff", "store", "--prepare"]);
    let op2 = prepared2["operation_id"].as_str().unwrap().to_owned();
    json(&env, &ws, &["push"]);
    let before = json(&env, &ws, &["refs", "store"]);
    let output = run_confirm(&env, &ws, &["handoff", "--apply", &op2], "yes");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("moved since it was reviewed"), "{stderr}");
    assert_eq!(json(&env, &ws, &["refs", "store"]), before);
    let shown = json(&env, &ws, &["operation", "show", &op2]);
    assert_eq!(shown["stage"], "aborted");
    assert_eq!(shown["reason"], "remote_moved");
}

/// Run Git to build a fixture. Production code never runs Git; this only
/// creates repositories the way a user would.
fn git(env: &TestEnv, dir: &Path, args: &[&str]) {
    let _ = git_out(env, dir, args);
}

fn git_out(env: &TestEnv, dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .env("HOME", env.root())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.invalid",
        ])
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn main_ref(laptop: &TestEnv, ws: &Path) -> Value {
    let refs = json(laptop, ws, &["refs", "store"]);
    refs["refs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "main")
        .unwrap()
        .clone()
}

/// A linked Git worktree handoff is refused before anything is sent: the
/// remote ref, fence and owner stay as the last ordinary push left them,
/// and the main repository's index is untouched. An ordinary standalone
/// repository and a plain folder still hand off.
#[test]
fn story_linked_checkout() {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    set_machine_name(&laptop, "laptop");
    set_machine_name(&desk, "desk");
    let desk_key = ok(&desk, desk.root(), &["key", "show"]);
    let desk_key = desk_key.trim();

    // The main repository, with one committed file and a linked worktree
    // holding an edit to it.
    let main_repo = laptop.workspace("main-repo");
    write_file(&main_repo, "tracked.txt", b"committed\n");
    git(&laptop, &main_repo, &["init", "-q"]);
    git(&laptop, &main_repo, &["add", "tracked.txt"]);
    git(&laptop, &main_repo, &["commit", "-qm", "first"]);
    git(
        &laptop,
        &main_repo,
        &["worktree", "add", "-b", "experiment", "../linked"],
    );
    let linked = laptop.root().join("ws").join("linked");
    assert!(
        linked.join(".git").is_file(),
        "linked worktree root holds a gitfile"
    );
    write_file(&linked, "tracked.txt", b"edited in the linked worktree\n");

    ok(&laptop, &linked, &["init"]);
    ok(&laptop, &linked, &["key", "add", desk_key]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    ok(&laptop, &linked, &["remote", "add", "store", &url]);
    ok(&laptop, &linked, &["snap", "-m", "first"]);
    let pushed = json(&laptop, &linked, &["push"]);
    assert_eq!(pushed["up_to_date"], false);
    let before = main_ref(&laptop, &linked);
    let index_before = fs::read(main_repo.join(".git").join("index")).unwrap();

    let output = run(&laptop, &linked, &["handoff", "store"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "handoff of a linked worktree must be refused: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("this checkout's Git metadata is outside it (.git is a file"),
        "{stderr}"
    );
    assert!(stderr.contains("make a standalone clone"), "{stderr}");
    assert_eq!(main_ref(&laptop, &linked), before);
    assert_eq!(
        fs::read(main_repo.join(".git").join("index")).unwrap(),
        index_before
    );

    // Positive controls: a standalone repository with staged and unstaged
    // edits, and a folder with no Git metadata at all, both hand off.
    let standalone = laptop.workspace("standalone");
    write_file(&standalone, "tracked.txt", b"committed\n");
    git(&laptop, &standalone, &["init", "-q"]);
    git(&laptop, &standalone, &["add", "tracked.txt"]);
    git(&laptop, &standalone, &["commit", "-qm", "first"]);
    write_file(&standalone, "tracked.txt", b"staged edit\n");
    git(&laptop, &standalone, &["add", "tracked.txt"]);
    write_file(&standalone, "tracked.txt", b"staged and unstaged\n");
    for (folder, remote_dir) in [
        ("standalone", "remote-standalone"),
        ("plain", "remote-plain"),
    ] {
        let ws = if folder == "standalone" {
            standalone.clone()
        } else {
            let plain = laptop.workspace(folder);
            write_file(&plain, "note.txt", b"plain files\n");
            plain
        };
        ok(&laptop, &ws, &["init"]);
        ok(&laptop, &ws, &["key", "add", desk_key]);
        let remote_url = format!("file://{}", laptop.root().join(remote_dir).display());
        ok(&laptop, &ws, &["remote", "add", "store", &remote_url]);
        let handed = json(&laptop, &ws, &["handoff", "store"]);
        assert_eq!(handed["released"], true, "{folder}: {handed}");
    }
}
