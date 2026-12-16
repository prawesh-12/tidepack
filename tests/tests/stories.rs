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

/// Run `handoff --apply` on a real terminal (via `script`), run
/// `mutate` while the confirmation prompt is open, then answer yes.
/// Returns (exit code, combined terminal output), or `None` when
/// util-linux `script` is unavailable so the caller can skip the row.
fn apply_at_prompt(
    env: &TestEnv,
    ws: &Path,
    op: &str,
    mutate: impl FnOnce(),
) -> Option<(Option<i32>, String)> {
    let script_ok = std::process::Command::new("script")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !script_ok {
        return None;
    }
    let mut inner = env.command(&tidepack_binary());
    inner.current_dir(ws).args(["handoff", "--apply", op]);
    let quote = |word: &str| format!("'{}'", word.replace('\'', "'\\''"));
    let shell_cmd = format!(
        "{} {}",
        quote(&inner.get_program().to_string_lossy()),
        inner
            .get_args()
            .map(|arg| quote(&arg.to_string_lossy()))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let stdout_path = env.root().join("apply-prompt.stdout");
    let mut child = std::process::Command::new("script")
        .args(["-qec", &shell_cmd, "/dev/null"])
        .current_dir(ws)
        .envs(
            inner
                .get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        )
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::from(
            fs::File::create(&stdout_path).unwrap(),
        ))
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let shown = fs::read_to_string(&stdout_path).unwrap_or_default();
        if shown.contains("give up ownership?") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "apply never prompted: {shown}"
        );
        std::thread::yield_now();
    }
    mutate();
    use std::io::Write;
    child.stdin.as_mut().unwrap().write_all(b"yes\n").unwrap();
    let status = child.wait().unwrap();
    let shown = fs::read_to_string(&stdout_path).unwrap_or_default();
    Some((status.code(), shown))
}

fn script_available() -> bool {
    std::process::Command::new("script")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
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
    // using the emitted arguments plus only the destination choice, typed
    // the way a shell completes it and through a linked parent: the folder
    // is recorded by its real path, or the agent would look for the
    // conversation elsewhere.
    let desk_ws = desk.workspace("shop-api desk");
    std::os::unix::fs::symlink(desk.root().join("ws"), desk.root().join("linked")).unwrap();
    let mut desk_args = pickup.clone();
    desk_args.push("--to".to_string());
    desk_args.push("ws/../linked/shop-api desk/".to_string());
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

/// Replace the head snapshot's sessions tree with the same tree minus
/// `manifest.json`. A sender always writes a manifest, so this is the
/// only way to exercise a receiver importing captured files without one.
fn drop_manifest_from_head(env: &TestEnv, repo: &str) {
    use tidepack_core::{Encode, ObjectKind, RefName, Snapshot, TreeBuilder};
    use tidepack_store::{CommitOutcome, CommitRequest, RefUpdate, RepoId, SnapshotRow, Store};

    let repo_id: RepoId = repo.parse().unwrap();
    let identity = tidepack_store::load_or_create_identity(env.paths().config_dir()).unwrap();
    let store = Store::open(&env.paths(), repo_id, &[Box::new(identity)]).unwrap();
    let name = RefName::parse("main").unwrap();
    let state = store.db().read_ref(&name, store.crypto()).unwrap().unwrap();
    let snapshot = store.get_snapshot(&state.snapshot).unwrap();
    let sessions = store
        .get_tree(&snapshot.sessions.expect("snapshot has sessions"))
        .unwrap();
    let claude = sessions
        .entries()
        .iter()
        .find(|entry| entry.name() == b"claude")
        .unwrap()
        .clone();
    let mut builder = TreeBuilder::new();
    builder.add(claude).unwrap();
    let reduced = builder.build().unwrap();
    let txn = store.begin_write().unwrap();
    let sessions_id = txn.put(ObjectKind::Tree, &reduced.encode()).unwrap();
    let reduced_snapshot = Snapshot {
        sessions: Some(sessions_id),
        parents: vec![state.snapshot],
        created_at_ms: snapshot.created_at_ms + 1,
        message: "manifest dropped".to_owned(),
        ..snapshot
    };
    let id = txn
        .put(ObjectKind::Snapshot, &reduced_snapshot.encode())
        .unwrap();
    let outcome = txn
        .commit(CommitRequest {
            snapshot: Some(SnapshotRow {
                id,
                root: reduced_snapshot.root,
                first_parent: Some(state.snapshot),
                log_parent: Some(state.snapshot),
                created_at_ms: reduced_snapshot.created_at_ms,
                machine_name: reduced_snapshot.machine_name.clone(),
                message: reduced_snapshot.message.clone(),
                method: reduced_snapshot.method,
            }),
            ref_update: Some(RefUpdate {
                name,
                expect_version: Some(state.version),
                new_snapshot: id,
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

    // E08: storage pushed at one URL, moved to a second, listed there
    // with only `refs` (an authenticated observation, never the scan
    // baseline), then moved away. Ready at the second URL must still
    // report the rollback, not a plain absent.
    {
        let laptop8 = TestEnv::new();
        let desk8 = TestEnv::new();
        set_machine_name(&laptop8, "laptop");
        set_machine_name(&desk8, "desk");
        let ws8 = laptop8.workspace("shop-api");
        write_file(&ws8, "a.txt", b"one\n");
        json(&laptop8, &ws8, &["init"]);
        let desk8_key = ok(&desk8, desk8.root(), &["key", "show"]);
        ok(&laptop8, &ws8, &["key", "add", desk8_key.trim()]);
        let remote1 = laptop8.root().join("remote1");
        let url8a = format!("file://{}", remote1.display());
        ok(&laptop8, &ws8, &["remote", "add", "store1", &url8a]);
        ok(&laptop8, &ws8, &["snap", "-m", "a"]);
        json(&laptop8, &ws8, &["push", "store1"]);

        let remote2 = laptop8.root().join("remote2");
        fs::rename(&remote1, &remote2).unwrap();
        let url8b = format!("file://{}", remote2.display());
        ok(&laptop8, &ws8, &["remote", "add", "store2", &url8b]);
        let listed8 = json(&laptop8, &ws8, &["refs", "store2"]);
        assert_eq!(listed8["refs"].as_array().unwrap().len(), 1);

        let away8 = laptop8.root().join("away8");
        fs::rename(&remote2, &away8).unwrap();
        let output8 = run(&laptop8, &ws8, &["ready", "store2"]);
        let stderr8 = String::from_utf8_lossy(&output8.stderr).into_owned();
        assert_eq!(output8.status.code(), Some(4), "{stderr8}");
        assert!(
            output8.stdout.is_empty(),
            "rollback printed on stdout: {}",
            String::from_utf8_lossy(&output8.stdout)
        );
        assert!(!remote2.exists(), "ready recreated the repository");
    }

    // Ready's observation must not advance the secret-scan baseline:
    // after ready sees a newer remote head this store lacks, a local
    // secret snapshot still blocks the push.
    {
        let laptop9 = TestEnv::new();
        let desk9 = TestEnv::new();
        set_machine_name(&laptop9, "laptop");
        set_machine_name(&desk9, "desk");
        let ws9 = laptop9.workspace("shop-api");
        write_file(&ws9, "a.txt", b"one\n");
        let started9 = json(&laptop9, &ws9, &["init"]);
        let repo9 = started9["repository"].as_str().unwrap().to_owned();
        let desk9_key = ok(&desk9, desk9.root(), &["key", "show"]);
        ok(&laptop9, &ws9, &["key", "add", desk9_key.trim()]);
        let url9 = format!("file://{}", laptop9.root().join("remote").display());
        ok(&laptop9, &ws9, &["remote", "add", "store", &url9]);
        ok(&laptop9, &ws9, &["snap", "-m", "a"]);
        json(&laptop9, &ws9, &["push"]);
        let desk9_ws = desk9.workspace("shop-api-desk");
        ok(
            &desk9,
            desk9.root(),
            &[
                "resume",
                &repo9,
                "--from",
                &url9,
                "--to",
                &desk9_ws.to_string_lossy(),
            ],
        );
        write_file(&desk9_ws, "a.txt", b"two\n");
        ok(&desk9, &desk9_ws, &["snap", "-m", "b"]);
        json(&desk9, &desk9_ws, &["push"]);
        let observed9 = json(&laptop9, &ws9, &["ready", "store"]);
        assert_eq!(observed9["remote"]["state"], "unknown");

        let fake9 = format!("{}{}", "AKIA", "A".repeat(16));
        write_file(
            &ws9,
            "key.txt",
            format!("aws_access_key_id = {fake9}\n").as_bytes(),
        );
        ok(&laptop9, &ws9, &["snap", "-m", "secret"]);
        let blocked9 = run(&laptop9, &ws9, &["push"]);
        let stderr9 = String::from_utf8_lossy(&blocked9.stderr).into_owned();
        assert_eq!(blocked9.status.code(), Some(5), "{stderr9}");
        assert!(stderr9.contains("key.txt"), "{stderr9}");
        assert!(!stderr9.contains(&fake9), "secret leaked: {stderr9}");
    }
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

    // E10: --agent without --session is a usage error before anything
    // runs: a fresh receiver creates no local store for it.
    {
        let fresh = TestEnv::new();
        let url_fresh = format!("file://{}", laptop.root().join("remote").display());
        let output = run(
            &fresh,
            fresh.root(),
            &[
                "resume",
                started["repository"].as_str().unwrap(),
                "--from",
                &url_fresh,
                "--agent",
                "claude",
            ],
        );
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        let repo_fresh: tidepack_store::RepoId =
            started["repository"].as_str().unwrap().parse().unwrap();
        assert!(
            !fresh.paths().home().join(repo_fresh.to_string()).exists(),
            "usage error created a local store"
        );
        let output = run(
            &fresh,
            fresh.root(),
            &["handoff", "store", "--agent", "claude"],
        );
        assert_eq!(
            output.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Missing agent binary: a requested launch refuses before
    // claiming (D4); files-only recovery stays available without it.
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
    assert!(stderr.contains("not installed"), "{stderr}");
    assert!(
        !desk3_ws.join("a.txt").exists(),
        "refused launch still restored files"
    );
    assert_eq!(main_ref(&laptop, &ws), ref_before);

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

    // E05: a known sibling never confers eligibility on an unknown
    // conversation — selection validates the chosen session's own
    // captured bytes at send and at receipt.
    {
        let laptop_v = TestEnv::new();
        let desk_v = TestEnv::new();
        set_machine_name(&laptop_v, "laptop");
        set_machine_name(&desk_v, "desk");
        let ws_v = laptop_v.workspace("shop-api");
        write_file(&ws_v, "a.txt", b"one\n");
        claude_session(&laptop_v, &ws_v, "sid-good");
        let garbage_v = claude_session(&laptop_v, &ws_v, "sid-x");
        fs::write(&garbage_v, b"not json at all\n").unwrap();
        let started_v = json(&laptop_v, &ws_v, &["init"]);
        let repo_v = started_v["repository"].as_str().unwrap().to_owned();
        let desk_v_key = ok(&desk_v, desk_v.root(), &["key", "show"]);
        ok(&laptop_v, &ws_v, &["key", "add", desk_v_key.trim()]);
        let url_v = format!("file://{}", laptop_v.root().join("remote").display());
        ok(&laptop_v, &ws_v, &["remote", "add", "store", &url_v]);

        let refused_v = run(
            &laptop_v,
            &ws_v,
            &[
                "handoff",
                "store",
                "--agent",
                "claude",
                "--session",
                "sid-x",
            ],
        );
        let stderr_v = String::from_utf8_lossy(&refused_v.stderr).into_owned();
        assert_eq!(refused_v.status.code(), Some(1), "{stderr_v}");
        assert!(stderr_v.contains("not recognised"), "{stderr_v}");
        assert!(
            !laptop_v.root().join("remote").join(&repo_v).exists(),
            "refused handoff still published"
        );

        let handed_v = json(
            &laptop_v,
            &ws_v,
            &[
                "handoff",
                "store",
                "--agent",
                "claude",
                "--session",
                "sid-good",
            ],
        );
        assert_eq!(handed_v["released"], true);
        let before_v = main_ref(&laptop_v, &ws_v);
        let desk_v_ws = desk_v.workspace("shop-api-desk");
        let refused_rx = run(
            &desk_v,
            desk_v.root(),
            &[
                "resume",
                &repo_v,
                "--from",
                &url_v,
                "--to",
                &desk_v_ws.to_string_lossy(),
                "--agent",
                "claude",
                "--session",
                "sid-x",
            ],
        );
        let stderr_rx = String::from_utf8_lossy(&refused_rx.stderr).into_owned();
        assert_eq!(refused_rx.status.code(), Some(1), "{stderr_rx}");
        assert!(stderr_rx.contains("not recognised"), "{stderr_rx}");
        assert_eq!(main_ref(&laptop_v, &ws_v), before_v);
        assert!(!desk_v_ws.join("a.txt").exists());
    }

    // D3: a destination that disabled an adapter never launches it,
    // even when the incoming snapshot's config enables it.
    {
        let laptop_w = TestEnv::new();
        let desk_w = TestEnv::new();
        set_machine_name(&laptop_w, "laptop");
        set_machine_name(&desk_w, "desk");
        let ws_w = laptop_w.workspace("shop-api");
        write_file(&ws_w, "a.txt", b"one\n");
        claude_session(&laptop_w, &ws_w, "sid-1");
        let started_w = json(&laptop_w, &ws_w, &["init"]);
        let repo_w = started_w["repository"].as_str().unwrap().to_owned();
        let desk_w_key = ok(&desk_w, desk_w.root(), &["key", "show"]);
        ok(&laptop_w, &ws_w, &["key", "add", desk_w_key.trim()]);
        let url_w = format!("file://{}", laptop_w.root().join("remote").display());
        ok(&laptop_w, &ws_w, &["remote", "add", "store", &url_w]);
        ok(&laptop_w, &ws_w, &["snap", "-m", "v1"]);
        json(&laptop_w, &ws_w, &["push"]);
        let desk_w_ws = desk_w.workspace("shop-api-desk");
        ok(
            &desk_w,
            desk_w.root(),
            &[
                "resume",
                &repo_w,
                "--from",
                &url_w,
                "--to",
                &desk_w_ws.to_string_lossy(),
            ],
        );
        let cfg_w = desk_w_ws.join(".tidepack.toml");
        let mut text_w = fs::read_to_string(&cfg_w).unwrap();
        if text_w.contains("claude = true") {
            text_w = text_w.replace("claude = true", "claude = false");
        } else {
            text_w.push_str("\n[agents]\nclaude = false\n");
        }
        fs::write(&cfg_w, &text_w).unwrap();
        let before_w = main_ref(&laptop_w, &ws_w);
        let refused_w = run(
            &desk_w,
            desk_w.root(),
            &[
                "resume",
                &repo_w,
                "--from",
                &url_w,
                "--to",
                &desk_w_ws.to_string_lossy(),
                "--agent",
                "claude",
                "--session",
                "sid-1",
            ],
        );
        let stderr_w = String::from_utf8_lossy(&refused_w.stderr).into_owned();
        assert_eq!(refused_w.status.code(), Some(1), "{stderr_w}");
        assert!(stderr_w.contains("not enabled"), "{stderr_w}");
        assert_eq!(main_ref(&laptop_w, &ws_w), before_w);
    }

    // D4: --launch with zero eligible candidates refuses before
    // ownership moves; files-only recovery remains available.
    {
        let laptop_z = TestEnv::new();
        let desk_z = TestEnv::new();
        set_machine_name(&laptop_z, "laptop");
        set_machine_name(&desk_z, "desk");
        let ws_z = laptop_z.workspace("shop-api");
        write_file(&ws_z, "a.txt", b"one\n");
        let started_z = json(&laptop_z, &ws_z, &["init"]);
        let repo_z = started_z["repository"].as_str().unwrap().to_owned();
        let desk_z_key = ok(&desk_z, desk_z.root(), &["key", "show"]);
        ok(&laptop_z, &ws_z, &["key", "add", desk_z_key.trim()]);
        let url_z = format!("file://{}", laptop_z.root().join("remote").display());
        ok(&laptop_z, &ws_z, &["remote", "add", "store", &url_z]);
        ok(&laptop_z, &ws_z, &["snap", "-m", "v1"]);
        json(&laptop_z, &ws_z, &["push"]);
        let before_z = main_ref(&laptop_z, &ws_z);
        let desk_z_ws = desk_z.root().join("ws").join("copy-z");
        let refused_z = run(
            &desk_z,
            desk_z.root(),
            &[
                "resume",
                &repo_z,
                "--from",
                &url_z,
                "--to",
                &desk_z_ws.to_string_lossy(),
                "--launch",
            ],
        );
        let stderr_z = String::from_utf8_lossy(&refused_z.stderr).into_owned();
        assert_eq!(refused_z.status.code(), Some(1), "{stderr_z}");
        assert!(stderr_z.contains("no launchable session"), "{stderr_z}");
        assert!(!desk_z_ws.exists(), "refused resume created the folder");
        assert_eq!(main_ref(&laptop_z, &ws_z), before_z);
    }

    // E03: the receiver's explicit choice drives the suggested
    // commands too, not the sender's captured preference.
    {
        let laptop_x = TestEnv::new();
        let desk_x = TestEnv::new();
        set_machine_name(&laptop_x, "laptop");
        set_machine_name(&desk_x, "desk");
        let ws_x = laptop_x.workspace("shop-api");
        write_file(&ws_x, "a.txt", b"one\n");
        let older_x = claude_session(&laptop_x, &ws_x, "11111111-1111-1111-1111-111111111111");
        claude_session(&laptop_x, &ws_x, "22222222-2222-2222-2222-222222222222");
        set_mtime(
            &older_x,
            SystemTime::now() - std::time::Duration::from_secs(3600),
        );
        let started_x = json(&laptop_x, &ws_x, &["init"]);
        let _repo_x = started_x["repository"].as_str().unwrap().to_owned();
        let desk_x_key = ok(&desk_x, desk_x.root(), &["key", "show"]);
        ok(&laptop_x, &ws_x, &["key", "add", desk_x_key.trim()]);
        let url_x = format!("file://{}", laptop_x.root().join("remote").display());
        ok(&laptop_x, &ws_x, &["remote", "add", "store", &url_x]);
        let handed_x = json(
            &laptop_x,
            &ws_x,
            &[
                "handoff",
                "store",
                "--agent",
                "claude",
                "--session",
                "22222222-2222-2222-2222-222222222222",
            ],
        );
        let mut argv_x: Vec<String> = handed_x["resume_argv"]
            .as_array()
            .unwrap()
            .iter()
            .map(|word| word.as_str().unwrap().to_owned())
            .collect();
        let at_x = argv_x.iter().position(|word| word == "--session").unwrap();
        argv_x[at_x + 1] = "11111111-1111-1111-1111-111111111111".to_string();
        let desk_x_ws = desk_x.workspace("shop-api-desk");
        argv_x.push("--to".to_string());
        argv_x.push(desk_x_ws.to_string_lossy().into_owned());
        argv_x.push("--json".to_string());
        let output_x = run(
            &desk_x,
            desk_x.root(),
            &argv_x.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let stdout_x = String::from_utf8_lossy(&output_x.stdout).into_owned();
        assert!(
            output_x.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output_x.stderr)
        );
        let outcome_x: Value = serde_json::from_str(&stdout_x).unwrap();
        assert_eq!(
            outcome_x["commands"],
            serde_json::json!(["claude --resume 11111111-1111-1111-1111-111111111111"]),
            "{outcome_x}"
        );
        assert_eq!(
            outcome_x["launch_argv"],
            serde_json::json!(["claude", "--resume", "11111111-1111-1111-1111-111111111111"]),
            "{outcome_x}"
        );
    }

    // Exact attribution in listings: sid-1 is not settling because
    // sid-10 changed recently, and an unrecognised file never reads
    // as a usable session.
    {
        let laptop_y = TestEnv::new();
        set_machine_name(&laptop_y, "laptop");
        let ws_y = laptop_y.workspace("shop-api");
        write_file(&ws_y, "a.txt", b"one\n");
        let sid1_y = claude_session(&laptop_y, &ws_y, "sid-1");
        claude_session(&laptop_y, &ws_y, "sid-10");
        let garbage_y = claude_session(&laptop_y, &ws_y, "sid-x");
        fs::write(&garbage_y, b"not json at all\n").unwrap();
        set_mtime(
            &sid1_y,
            SystemTime::now() - std::time::Duration::from_secs(3600),
        );
        json(&laptop_y, &ws_y, &["init"]);
        let listed_y = json(&laptop_y, &ws_y, &["ready", "--list-sessions"]);
        let rows_y = listed_y["sessions"].as_array().unwrap();
        let by_id = |id: &str| {
            rows_y
                .iter()
                .find(|row| row["id"] == id)
                .unwrap_or_else(|| panic!("no listing row for {id}: {rows_y:?}"))
        };
        assert_eq!(by_id("sid-1")["state"], "usable", "{rows_y:?}");
        assert_eq!(by_id("sid-10")["state"], "settling", "{rows_y:?}");
        assert_eq!(by_id("sid-x")["state"], "unknown_format", "{rows_y:?}");
    }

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
type RecordBreaker = fn(&mut Value);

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
        // The reviewed reader scope is disclosed: every enrolled key,
        // paired or not, with session totals. No full recipients.
        assert_eq!(prepared["readers"]["total"], 2, "{prepared}");
        assert_eq!(prepared["readers"]["ids"].as_array().unwrap().len(), 2);
        assert_eq!(prepared["readers"]["paired"], false);
        assert_eq!(prepared["sessions_total"], 0);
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
        // Human show prints the record (never an empty success).
        let human = ok(&laptop, &ws, &["operation", "show", &op]);
        assert!(human.contains(&op), "{human}");
        assert!(human.contains("released"), "{human}");
        assert!(human.contains("next"), "{human}");
        // The record binds the reviewed scan/agent policy by digest.
        let stored = operation_record(&laptop, &repo, &op);
        assert_eq!(stored["v"], 3, "{stored}");
        assert_eq!(
            stored["policy_digest"].as_str().unwrap().len(),
            64,
            "{stored}"
        );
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
        assert!(
            !stderr.contains("give up ownership?"),
            "the remote was not rechecked before consent: {stderr}"
        );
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

    // E09: storage moved to a second URL, listed there, then moved
    // away. Prepare must refuse as rollback (exit 4, no stdout) before
    // creating anything or writing keys.
    {
        let (laptop, _desk, ws, _repo, _url) = scenario();
        ok(&laptop, &ws, &["snap", "-m", "v1"]);
        json(&laptop, &ws, &["push"]);
        let remote1 = laptop.root().join("remote");
        let remote2 = laptop.root().join("remote2");
        fs::rename(&remote1, &remote2).unwrap();
        let url2 = format!("file://{}", remote2.display());
        ok(&laptop, &ws, &["remote", "add", "store2", &url2]);
        json(&laptop, &ws, &["refs", "store2"]);
        let away = laptop.root().join("away");
        fs::rename(&remote2, &away).unwrap();

        let output = run(&laptop, &ws, &["handoff", "store2", "--prepare"]);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(4), "{stderr}");
        assert!(
            output.stdout.is_empty(),
            "rollback printed on stdout: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(!remote2.exists(), "prepare recreated the repository");
    }

    // E09 apply leg: prepared against a present repository, which then
    // vanishes. Apply must report rollback (exit 4) before recreating
    // the repository or writing any key.
    {
        let (laptop, _desk, ws, _repo, _url) = scenario();
        ok(&laptop, &ws, &["snap", "-m", "v1"]);
        json(&laptop, &ws, &["push"]);
        let remote1 = laptop.root().join("remote");
        let remote2 = laptop.root().join("remote2");
        fs::rename(&remote1, &remote2).unwrap();
        let url2 = format!("file://{}", remote2.display());
        ok(&laptop, &ws, &["remote", "add", "store2", &url2]);
        let prepared = json(&laptop, &ws, &["handoff", "store2", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let away = laptop.root().join("away");
        fs::rename(&remote2, &away).unwrap();

        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(4), "{stderr}");
        assert!(
            output.stdout.is_empty(),
            "rollback printed on stdout: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(!remote2.exists(), "apply recreated the repository");
    }

    // E01: a third reader enrolled after prepare must not be published
    // by apply. The reviewed inventory is what travels, exactly.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let third = TestEnv::new();
        set_machine_name(&third, "third");
        let third_key = ok(&third, third.root(), &["key", "show"]);
        ok(&laptop, &ws, &["key", "add", third_key.trim()]);

        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(3), "{stderr}");
        assert!(stderr.contains("readers changed"), "{stderr}");
        assert!(
            !laptop.root().join("remote").join(&repo).exists(),
            "the refused apply still created the remote"
        );
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["stage"], "Aborted");
        assert_eq!(record["reason"], "inputs_changed");
    }

    // A reader removed after prepare is likewise fresh-review scope:
    // apply refuses rather than publishing a different set than shown.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let third = TestEnv::new();
        let third_key = ok(&third, third.root(), &["key", "show"]);
        let added = json(&laptop, &ws, &["key", "add", third_key.trim()]);
        let third_id = added["key_id"].as_str().unwrap();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let repo_id: tidepack_store::RepoId = repo.parse().unwrap();
        let keys_dir = tidepack_store::StoreDirs::new(&laptop.paths(), repo_id).keys();
        fs::remove_file(keys_dir.join(format!("{third_id}.age"))).unwrap();

        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(3), "{stderr}");
        assert!(stderr.contains("readers changed"), "{stderr}");
        assert!(!laptop.root().join("remote").join(&repo).exists());
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["reason"], "inputs_changed");
    }
    // Expiry is rechecked after consent: a plan that expires while
    // the user reads the prompt refuses before anything is sent.
    // The prompt needs a real terminal, so this row drives one with
    // `script` where util-linux provides it.
    {
        let script_ok = std::process::Command::new("script")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !script_ok {
            eprintln!("skipping expiry-at-prompt row: no util-linux script");
        } else {
            let (laptop, _desk, ws, repo, _url) = scenario();
            let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
            let op = prepared["operation_id"].as_str().unwrap().to_owned();
            let record_path = laptop
                .paths()
                .state_dir()
                .join("operations")
                .join(&repo)
                .join(format!("{op}.json"));
            let mut inner = laptop.command(&tidepack_binary());
            inner.current_dir(&ws).args(["handoff", "--apply", &op]);
            let quote = |word: &str| format!("'{}'", word.replace('\'', "'\\''"));
            let shell_cmd = format!(
                "{} {}",
                quote(&inner.get_program().to_string_lossy()),
                inner
                    .get_args()
                    .map(|arg| quote(&arg.to_string_lossy()))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            let stdout_path = laptop.root().join("apply-expiry.stdout");
            let mut child = std::process::Command::new("script")
                .args(["-qec", &shell_cmd, "/dev/null"])
                .current_dir(&ws)
                .envs(
                    inner
                        .get_envs()
                        .filter_map(|(key, value)| value.map(|value| (key, value))),
                )
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::from(
                    fs::File::create(&stdout_path).unwrap(),
                ))
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                let shown = fs::read_to_string(&stdout_path).unwrap_or_default();
                if shown.contains("give up ownership?") {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "apply never prompted: {shown}"
                );
                std::thread::yield_now();
            }
            let mut value: Value =
                serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
            value["expires_at_ms"] = Value::from(1);
            fs::write(&record_path, serde_json::to_string(&value).unwrap()).unwrap();
            use std::io::Write;
            child.stdin.as_mut().unwrap().write_all(b"yes\n").unwrap();
            let status = child.wait().unwrap();
            let shown = fs::read_to_string(&stdout_path).unwrap_or_default();
            assert_eq!(status.code(), Some(1), "{shown}");
            assert!(shown.contains("expired"), "{shown}");
            assert!(
                !laptop.root().join("remote").join(&repo).exists(),
                "the expired apply still sent"
            );
            let record = operation_record(&laptop, &repo, &op);
            assert_eq!(record["stage"], "Expired");
        }
    }

    // A1: the configured destination is swapped while the prompt is
    // open. Consent bound store A; the swap to B must refuse before
    // anything is sent anywhere, with the record closed definite.
    if !script_available() {
        eprintln!("skipping prompt-drift rows: no util-linux script");
    } else {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let url_b = format!("file://{}", laptop.root().join("remote-b").display());
        let (code, shown) = apply_at_prompt(&laptop, &ws, &op, || {
            ok(&laptop, &ws, &["remote", "remove", "store"]);
            ok(&laptop, &ws, &["remote", "add", "store", &url_b]);
        })
        .unwrap();
        assert_eq!(code, Some(3), "{shown}");
        assert!(
            shown.contains("endpoint changed") || shown.contains("changed since prepare"),
            "{shown}"
        );
        assert!(
            !laptop.root().join("remote").join(&repo).exists(),
            "the refused apply wrote to the approved destination"
        );
        assert!(
            !laptop.root().join("remote-b").join(&repo).exists(),
            "apply published to the unapproved destination"
        );
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["stage"], "Aborted", "{record}");
        assert_eq!(record["reason"], "inputs_changed", "{record}");
    }

    // A1 (record tamper): rewriting the destination inside the
    // private operation record during the prompt must not transfer
    // consent to the other configured store.
    if script_available() {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let url_b = format!("file://{}", laptop.root().join("remote-b").display());
        ok(&laptop, &ws, &["remote", "add", "store2", &url_b]);
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let record_path = laptop
            .paths()
            .state_dir()
            .join("operations")
            .join(&repo)
            .join(format!("{op}.json"));
        let url_b2 = url_b.clone();
        let (code, shown) = apply_at_prompt(&laptop, &ws, &op, move || {
            let mut value: Value =
                serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
            value["remote_name"] = Value::from("store2");
            value["remote_url"] = Value::from(url_b2);
            fs::write(&record_path, serde_json::to_string(&value).unwrap()).unwrap();
        })
        .unwrap();
        assert_eq!(code, Some(3), "{shown}");
        assert!(shown.contains("changed while waiting"), "{shown}");
        assert!(!laptop.root().join("remote").join(&repo).exists());
        assert!(
            !laptop.root().join("remote-b").join(&repo).exists(),
            "consent was transferred to the edited destination"
        );
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["stage"], "Aborted", "{record}");
        assert_eq!(record["reason"], "inputs_changed", "{record}");
    }

    // A1: a workspace edit while the prompt is open is not released.
    if script_available() {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let (code, shown) = apply_at_prompt(&laptop, &ws, &op, || {
            write_file(&ws, "a.txt", b"edited during the prompt\n");
        })
        .unwrap();
        assert_eq!(code, Some(3), "{shown}");
        assert!(shown.contains("changed since prepare"), "{shown}");
        assert!(!laptop.root().join("remote").join(&repo).exists());
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["stage"], "Aborted", "{record}");
        assert_eq!(record["reason"], "inputs_changed", "{record}");
    }

    // A6: removing the remote while the prompt is open refuses before
    // `Sending` is persisted — the record must not strand in Sending.
    if script_available() {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let (code, shown) = apply_at_prompt(&laptop, &ws, &op, || {
            ok(&laptop, &ws, &["remote", "remove", "store"]);
        })
        .unwrap();
        assert_eq!(code, Some(3), "{shown}");
        assert!(
            shown.contains("no longer configured") || shown.contains("changed since prepare"),
            "{shown}"
        );
        assert!(!laptop.root().join("remote").join(&repo).exists());
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["stage"], "Aborted", "{record}");
        assert_eq!(record["reason"], "inputs_changed", "{record}");
    }

    // A4: choosing Claude does not exempt Codex bytes from review:
    // appending a complete Codex record after prepare refuses apply.
    {
        let laptop = TestEnv::new();
        let desk = TestEnv::new();
        set_machine_name(&laptop, "laptop");
        set_machine_name(&desk, "desk");
        let ws = laptop.workspace("shop-api");
        write_file(&ws, "a.txt", b"one\n");
        let sid = "44444444-4444-4444-4444-444444444444";
        let codex_id = "55555555-5555-5555-5555-555555555555";
        claude_session(&laptop, &ws, sid);
        let codex_file = codex_session(&laptop, &ws, codex_id);
        let started = json(&laptop, &ws, &["init"]);
        let repo = started["repository"].as_str().unwrap().to_owned();
        let desk_key = ok(&desk, desk.root(), &["key", "show"]);
        ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
        let url = format!("file://{}", laptop.root().join("remote").display());
        ok(&laptop, &ws, &["remote", "add", "store", &url]);
        let prepared = json(
            &laptop,
            &ws,
            &[
                "handoff",
                "store",
                "--prepare",
                "--agent",
                "claude",
                "--session",
                sid,
            ],
        );
        assert_eq!(prepared["sessions_total"], 2, "{prepared}");
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let mut grown = fs::read(&codex_file).unwrap();
        grown.extend_from_slice(b"{\"type\":\"message\",\"payload\":{}}\n");
        fs::write(&codex_file, &grown).unwrap();
        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(3), "{stderr}");
        assert!(stderr.contains("changed since prepare"), "{stderr}");
        assert!(!laptop.root().join("remote").join(&repo).exists());
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["stage"], "Aborted", "{record}");
        assert_eq!(record["reason"], "inputs_changed", "{record}");
    }

    // A5: an incomplete last line is evidence, not readiness. Ready
    // names it as a blocker, prepare surfaces it as a warning, and
    // after release the equal refs still do not read remote_matches.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let sid = "66666666-6666-6666-6666-666666666666";
        let folder = laptop
            .paths()
            .claude_config_dir()
            .join("projects")
            .join(encode_for_test(&ws));
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join(format!("{sid}.jsonl")),
            format!(
                "{{\"sessionId\":\"{sid}\",\"cwd\":\"{}\",\"type\":\"user\"}}\n{{\"type\":\"user\",\"message\":{{\"content\":\"cut of",
                ws.to_string_lossy()
            ),
        )
        .unwrap();
        let ready = json(&laptop, &ws, &["ready", "store"]);
        assert_eq!(ready["session"]["partial_tail"], true, "{ready}");
        assert!(
            ready["blockers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["reason"] == "session_partial_tail"),
            "{ready}"
        );
        let prepared = json(
            &laptop,
            &ws,
            &[
                "handoff",
                "store",
                "--prepare",
                "--agent",
                "claude",
                "--session",
                sid,
            ],
        );
        assert_eq!(prepared["session_partial_tail"], true, "{prepared}");
        assert!(
            prepared["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w == "session_partial_tail"),
            "{prepared}"
        );
        let shown = ok(
            &laptop,
            &ws,
            &[
                "handoff",
                "store",
                "--prepare",
                "--agent",
                "claude",
                "--session",
                sid,
            ],
        );
        assert!(shown.contains("last turn may be incomplete"), "{shown}");
        assert!(!shown.contains("(complete"), "{shown}");
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let applied = json_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        assert_eq!(applied["released"], true, "{applied}");
        let ready = json(&laptop, &ws, &["ready", "store"]);
        assert_eq!(ready["remote"]["state"], "matches", "{ready}");
        assert_ne!(ready["state"], "remote_matches", "{ready}");
        assert!(
            ready["blockers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["reason"] == "session_partial_tail"),
            "{ready}"
        );
        let _ = repo;
    }

    // A5 (settling): a complete but just-written transcript is not
    // proven settled: ready names `session_settling` and does not
    // report `remote_matches`, even with equal refs and no partial tail.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let sid = "77777777-7777-7777-7777-777777777777";
        let session_file = claude_session(&laptop, &ws, sid);
        let prepared = json(
            &laptop,
            &ws,
            &[
                "handoff",
                "store",
                "--prepare",
                "--agent",
                "claude",
                "--session",
                sid,
            ],
        );
        assert_eq!(prepared["session_partial_tail"], false, "{prepared}");
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let applied = json_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        assert_eq!(applied["released"], true, "{applied}");
        let ready = json(&laptop, &ws, &["ready", "store"]);
        assert_eq!(ready["remote"]["state"], "matches", "{ready}");
        let created = ready["local"]["created_at_ms"].as_u64().unwrap();
        // Pin the mtime to the snapshot instant: settling (within ten
        // seconds) without newer-than-snapshot or a partial tail.
        set_mtime(
            &session_file,
            SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(created),
        );
        let ready = json(&laptop, &ws, &["ready", "store"]);
        assert_eq!(ready["session"]["settling"], true, "{ready}");
        assert_eq!(ready["session"]["partial_tail"], false, "{ready}");
        assert_eq!(ready["remote"]["state"], "matches", "{ready}");
        assert_ne!(ready["state"], "remote_matches", "{ready}");
        assert!(
            ready["blockers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["reason"] == "session_settling"),
            "{ready}"
        );
        let _ = repo;
    }

    // A6: a record dated in the future (clock skew) is not applied,
    // and operation show does not recommend apply for it or for an
    // expired Prepared record.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let record_path = laptop
            .paths()
            .state_dir()
            .join("operations")
            .join(&repo)
            .join(format!("{op}.json"));
        let mut value: Value =
            serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
        let created = value["created_at_ms"].as_u64().unwrap();
        let expires = value["expires_at_ms"].as_u64().unwrap();
        value["created_at_ms"] = Value::from(created + 3_600_000);
        value["expires_at_ms"] = Value::from(expires + 3_600_000);
        fs::write(&record_path, serde_json::to_string(&value).unwrap()).unwrap();
        let shown = json(&laptop, &ws, &["operation", "show", &op]);
        assert_ne!(shown["next_action"], "apply", "{shown}");
        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("future"), "{stderr}");
        assert!(!laptop.root().join("remote").join(&repo).exists());
        // And an expired Prepared record is not recommended either.
        value["created_at_ms"] = Value::from(created);
        value["expires_at_ms"] = Value::from(1);
        fs::write(&record_path, serde_json::to_string(&value).unwrap()).unwrap();
        let shown = json(&laptop, &ws, &["operation", "show", &op]);
        assert_eq!(shown["next_action"], "prepare", "{shown}");
    }

    // B3: a second apply after release reports the released stage
    // truthfully — never expiry logic on a terminal record (which
    // panicked on the illegal transition), and never "nothing was
    // sent" about a handoff that already landed.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let applied = json_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        assert_eq!(applied["released"], true, "{applied}");
        let record_path = laptop
            .paths()
            .state_dir()
            .join("operations")
            .join(&repo)
            .join(format!("{op}.json"));
        let mut value: Value =
            serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
        value["expires_at_ms"] = Value::from(1);
        fs::write(&record_path, serde_json::to_string(&value).unwrap()).unwrap();
        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("already Released"), "{stderr}");
        assert!(!stderr.contains("expired"), "{stderr}");
        assert!(!stderr.contains("nothing was sent"), "{stderr}");
        assert_eq!(operation_record(&laptop, &repo, &op)["stage"], "Released");
    }

    // A record written before policy binding existed cannot be
    // applied: it needs a fresh prepare with complete consent inputs.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let record_path = laptop
            .paths()
            .state_dir()
            .join("operations")
            .join(&repo)
            .join(format!("{op}.json"));
        let mut value: Value =
            serde_json::from_str(&fs::read_to_string(&record_path).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("policy_digest");
        value["v"] = Value::from(1);
        fs::write(&record_path, serde_json::to_string(&value).unwrap()).unwrap();

        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("prepare` again"), "{stderr}");
        assert!(!laptop.root().join("remote").join(&repo).exists());
    }

    // A remote that cannot even be read (storage is read-only, and
    // opening it writes its index) refuses apply before consent:
    // the plan stays Prepared and usable, nothing is sent.
    {
        let (laptop, _desk, ws, repo, url) = scenario();
        ok(&laptop, &ws, &["snap", "-m", "v1"]);
        json(&laptop, &ws, &["push"]);
        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let before = main_ref(&laptop, &ws);
        let remote_dir = laptop.root().join("remote");
        fn readonly(dir: &Path) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o555));
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    readonly(&path);
                } else {
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o444));
                }
            }
        }
        fn writable(dir: &Path) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    writable(&path);
                } else {
                    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o644));
                }
            }
        }
        readonly(&remote_dir);
        let output = run_confirm(&laptop, &ws, &["handoff", "--apply", &op], "yes");
        writable(&remote_dir);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(
            !stderr.contains("give up ownership?"),
            "consent was consumed for an unreadable remote: {stderr}"
        );
        let record = operation_record(&laptop, &repo, &op);
        assert_eq!(record["stage"], "Prepared", "{record} stderr={stderr}");
        assert_eq!(main_ref(&laptop, &ws), before);
        let _ = url;
    }
    // Malformed operation ids are usage errors before any path is
    // constructed; crafted records that break record semantics are
    // refused by name and never acted on.
    {
        let (laptop, _desk, ws, repo, _url) = scenario();
        for bad in ["../escape", "XYZ", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"] {
            let shown = run(&laptop, &ws, &["operation", "show", bad]);
            assert_eq!(
                shown.status.code(),
                Some(2),
                "{bad}: {}",
                String::from_utf8_lossy(&shown.stderr)
            );
            let applied = run(&laptop, &ws, &["handoff", "--apply", bad]);
            assert_eq!(
                applied.status.code(),
                Some(2),
                "{bad}: {}",
                String::from_utf8_lossy(&applied.stderr)
            );
        }

        let prepared = json(&laptop, &ws, &["handoff", "store", "--prepare"]);
        let op = prepared["operation_id"].as_str().unwrap().to_owned();
        let record_path = laptop
            .paths()
            .state_dir()
            .join("operations")
            .join(&repo)
            .join(format!("{op}.json"));
        let original = fs::read_to_string(&record_path).unwrap();
        let breakers: Vec<(&str, RecordBreaker)> = vec![
            ("stage/direction mismatch", |value: &mut Value| {
                value["stage"] = Value::from("Claiming");
            }),
            ("unknown reason", |value: &mut Value| {
                value["reason"] = Value::from("made_up");
            }),
            ("malformed session selection", |value: &mut Value| {
                value["session"] = serde_json::json!({ "agent": "bogus", "id": "sid-1" });
            }),
            ("corrupt checkout encoding", |value: &mut Value| {
                value["checkout"]["path_b64"] = Value::from("!!!");
            }),
            ("side-ref guided send", |value: &mut Value| {
                value["ref_name"] = Value::from("main@laptop-1");
            }),
            ("bad snapshot id", |value: &mut Value| {
                value["snapshot"] = Value::from("xyz");
            }),
        ];
        for (label, break_it) in breakers {
            let mut value: Value = serde_json::from_str(&original).unwrap();
            break_it(&mut value);
            fs::write(&record_path, serde_json::to_string(&value).unwrap()).unwrap();
            let shown = run(&laptop, &ws, &["operation", "show", &op]);
            let stderr = String::from_utf8_lossy(&shown.stderr).into_owned();
            assert_eq!(shown.status.code(), Some(1), "{label}: {stderr}");
            assert!(
                stderr.contains("cannot read local state"),
                "{label}: {stderr}"
            );
            assert!(stderr.contains(&op), "{label}: {stderr}");
            fs::write(&record_path, &original).unwrap();
        }
        // The restored record applies normally again.
        let shown = json(&laptop, &ws, &["operation", "show", &op]);
        assert_eq!(shown["stage"], "prepared");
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

    // Asking too early must not spoil the way home: the refused attempt
    // is closed, and the first resume after the desk hands back works.
    let record = only_receive_record(&laptop, &repo_id);
    assert_eq!(record["stage"], "Aborted", "{record}");
    assert_eq!(record["reason"], "conflict", "{record}");
    let op_id = record["id"].as_str().unwrap();
    let shown = json(&laptop, &lap_ws, &["operation", "show", op_id]);
    assert_eq!(shown["next_action"], "resume", "{shown}");
    write_file(&desk_ws, "a.txt", b"desk work\n");
    json(&desk, &desk_ws, &["handoff", "store"]);
    let home = json(
        &laptop,
        &lap_ws,
        &["resume", "shop-api", "--from", &url, "--to", "."],
    );
    assert!(home["saved_ref"].is_null(), "{home}");
    assert_eq!(fs::read(lap_ws.join("a.txt")).unwrap(), b"desk work\n");
}

/// The single receive record this machine keeps for `repo_id`.
fn only_receive_record(env: &TestEnv, repo_id: &str) -> Value {
    let dir = env.paths().state_dir().join("operations").join(repo_id);
    let mut found: Vec<Value> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .map(|entry| serde_json::from_slice(&fs::read(entry.path()).unwrap()).unwrap())
        .filter(|record: &Value| record["direction"] == "Receive")
        .collect();
    assert_eq!(found.len(), 1, "{found:?}");
    found.pop().unwrap()
}

/// The retry the refusal asks for: it saves `late` on a side ref, then
/// restores the folder.
fn resume_saves_late_edit(env: &TestEnv, ws: &Path, late: &[u8], row: &str) {
    let resumed = json(env, env.root(), &["resume", "shop-api"]);
    let saved = resumed["saved_ref"].as_str().unwrap().to_owned();
    assert_eq!(fs::read(ws.join("a.txt")).unwrap(), b"one\n", "{row}");
    let recovered = env.root().join("late-edit");
    ok(
        env,
        ws,
        &["fork", "late", &saved, "--to", recovered.to_str().unwrap()],
    );
    assert_eq!(fs::read(recovered.join("a.txt")).unwrap(), late, "{row}");
}

/// Pause `child`. False when it finished first: the race was missed, and
/// the caller sets its scenario up again.
fn stop_child(child: &mut std::process::Child) -> bool {
    let pid = child.id().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-STOP", pid.as_str()])
            .status()
            .unwrap()
            .success()
    );
    // Confirm the stop actually landed before the test edits files.
    // `ps`, because macOS has no `/proc`.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let output = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid.as_str()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if state.starts_with('T') {
            return true;
        }
        if state.starts_with('Z') {
            child.wait().unwrap();
            return false;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "child {pid} did not stop"
        );
        std::thread::yield_now();
    }
}

/// A spawned resume held with SIGSTOP until the test releases it, so a
/// late edit can land at a chosen point without sleeps or test seams.
struct Suspended(Option<std::process::Child>);

impl Suspended {
    fn resume_and_wait(&mut self) -> std::process::ExitStatus {
        let pid = self.0.as_ref().unwrap().id().to_string();
        assert!(
            std::process::Command::new("kill")
                .args(["-CONT", pid.as_str()])
                .status()
                .unwrap()
                .success()
        );
        self.0.take().unwrap().wait().unwrap()
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let pid = child.id().to_string();
            let _ = std::process::Command::new("kill")
                .args(["-CONT", pid.as_str()])
                .status();
            let _ = child.kill();
            let _ = child.wait();
        }
    }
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

    // Late edits after the dirty checkout was saved are detected against
    // that saved baseline before claiming: the edit is preserved, the
    // remote tuple is untouched, and the saved snapshot still forks.
    // The second row restores the file's mtime after a same-length edit;
    // only comparing bytes catches it.
    let mut missed = 0;
    for restore_mtime in [false, true] {
        loop {
            let laptop3 = TestEnv::new();
            let desk3 = TestEnv::new();
            set_machine_name(&laptop3, "laptop");
            set_machine_name(&desk3, "desk");
            let ws3 = laptop3.workspace("shop-api");
            write_file(&ws3, "a.txt", b"one\n");
            // A wide tree makes the receiver's pull/planning long enough
            // that the SIGSTOP reliably lands after the save, before the
            // claim, even under full-suite load.
            for n in 0..1200 {
                write_file(&ws3, &format!("dir/f{n}.txt"), b"x\n");
            }
            let started3 = json(&laptop3, &ws3, &["init"]);
            let repo3 = started3["repository"].as_str().unwrap().to_owned();
            let desk3_key = ok(&desk3, desk3.root(), &["key", "show"]);
            ok(&laptop3, &ws3, &["key", "add", desk3_key.trim()]);
            let url3 = format!("file://{}", laptop3.root().join("remote").display());
            ok(&laptop3, &ws3, &["remote", "add", "store", &url3]);
            ok(&laptop3, &ws3, &["snap", "-m", "v1"]);
            json(&laptop3, &ws3, &["push"]);
            let desk3_ws = desk3.workspace("shop-api-desk");
            ok(
                &desk3,
                desk3.root(),
                &[
                    "resume",
                    &repo3,
                    "--from",
                    &url3,
                    "--to",
                    &desk3_ws.to_string_lossy(),
                ],
            );
            write_file(&desk3_ws, "a.txt", b"desk dirty\n");
            let row = format!("restore_mtime={restore_mtime}");
            let ref_before3 = main_ref(&laptop3, &ws3);

            let identity3 =
                tidepack_store::load_or_create_identity(desk3.paths().config_dir()).unwrap();
            let repo3_id: tidepack_store::RepoId = repo3.parse().unwrap();
            let store3 =
                tidepack_store::Store::open(&desk3.paths(), repo3_id, &[Box::new(identity3)])
                    .unwrap();
            let known: std::collections::HashSet<String> = store3
                .db()
                .list_refs(store3.crypto())
                .unwrap()
                .iter()
                .map(|state| state.name.as_str().to_owned())
                .collect();

            let stdout3 = desk3.root().join("resume3.stdout");
            let stderr3 = desk3.root().join("resume3.stderr");
            let mut command3 = desk3.command(&tidepack_binary());
            command3
                .current_dir(desk3.root())
                .args(["resume", "shop-api"])
                .stdout(std::process::Stdio::from(
                    fs::File::create(&stdout3).unwrap(),
                ))
                .stderr(std::process::Stdio::from(
                    fs::File::create(&stderr3).unwrap(),
                ));
            let mut child3 = command3.spawn().unwrap();
            let deadline3 = std::time::Instant::now() + std::time::Duration::from_secs(60);
            let saved3 = loop {
                let found = store3
                    .db()
                    .list_refs(store3.crypto())
                    .unwrap()
                    .into_iter()
                    .find(|state| !known.contains(state.name.as_str()))
                    .map(|state| state.name.as_str().to_owned());
                if let Some(name) = found {
                    break name;
                }
                assert!(
                    std::time::Instant::now() < deadline3,
                    "{row}: the dirty checkout was never saved"
                );
                std::thread::yield_now();
            };
            if !stop_child(&mut child3) {
                missed += 1;
                assert!(missed < 10, "the receiver always finished before the edit");
                continue;
            }
            let mut child3 = Suspended(Some(child3));

            let a3 = desk3_ws.join("a.txt");
            let mtime3 = fs::metadata(&a3).unwrap().modified().unwrap();
            let late3: &[u8] = if restore_mtime {
                b"late edit!\n"
            } else {
                b"late edit\n"
            };
            fs::write(&a3, late3).unwrap();
            if restore_mtime {
                set_mtime(&a3, mtime3);
            }

            let status3 = child3.resume_and_wait();
            let err3 = fs::read_to_string(&stderr3).unwrap_or_default();
            // The stop landed after the claim's own check: not this row's
            // race. A receiver that never checked would miss every time.
            if main_ref(&laptop3, &ws3) != ref_before3 {
                missed += 1;
                assert!(
                    missed < 10,
                    "{row}: always claimed despite the edit: {err3}"
                );
                continue;
            }
            assert_eq!(status3.code(), Some(3), "{row}: {err3}");
            assert!(err3.contains("changed after it was saved"), "{row}: {err3}");
            assert_eq!(fs::read(&a3).unwrap(), late3, "{row}");
            let recovered3 = desk3.root().join("pre-resume3");
            ok(
                &desk3,
                &desk3_ws,
                &[
                    "fork",
                    "saved",
                    &saved3,
                    "--to",
                    recovered3.to_str().unwrap(),
                ],
            );
            assert_eq!(
                fs::read(recovered3.join("a.txt")).unwrap(),
                b"desk dirty\n",
                "{row}"
            );
            resume_saves_late_edit(&desk3, &desk3_ws, late3, &row);
            break;
        }
    }

    // An edit landing after the claim but before the restore is stopped
    // by the same baseline comparison, with the edit left in place.
    loop {
        let laptop4 = TestEnv::new();
        let desk4 = TestEnv::new();
        set_machine_name(&laptop4, "laptop");
        set_machine_name(&desk4, "desk");
        let ws4 = laptop4.workspace("shop-api");
        write_file(&ws4, "a.txt", b"one\n");
        write_file(&ws4, "b.txt", b"two\n");
        for n in 0..1200 {
            write_file(&ws4, &format!("dir/f{n}.txt"), b"x\n");
        }
        let started4 = json(&laptop4, &ws4, &["init"]);
        let repo4 = started4["repository"].as_str().unwrap().to_owned();
        let desk4_key = ok(&desk4, desk4.root(), &["key", "show"]);
        ok(&laptop4, &ws4, &["key", "add", desk4_key.trim()]);
        let url4 = format!("file://{}", laptop4.root().join("remote").display());
        ok(&laptop4, &ws4, &["remote", "add", "store", &url4]);
        ok(&laptop4, &ws4, &["snap", "-m", "v1"]);
        json(&laptop4, &ws4, &["push"]);
        let desk4_ws = desk4.workspace("shop-api-desk");
        ok(
            &desk4,
            desk4.root(),
            &[
                "resume",
                &repo4,
                "--from",
                &url4,
                "--to",
                &desk4_ws.to_string_lossy(),
            ],
        );
        write_file(&desk4_ws, "a.txt", b"desk dirty\n");

        let identity4 =
            tidepack_store::load_or_create_identity(desk4.paths().config_dir()).unwrap();
        let repo4_id: tidepack_store::RepoId = repo4.parse().unwrap();
        let store4 =
            tidepack_store::Store::open(&desk4.paths(), repo4_id, &[Box::new(identity4)]).unwrap();
        let main4 = tidepack_core::RefName::parse("main").unwrap();
        let version4 = store4
            .db()
            .read_ref(&main4, store4.crypto())
            .unwrap()
            .unwrap()
            .version;

        let stdout4 = desk4.root().join("resume4.stdout");
        let stderr4 = desk4.root().join("resume4.stderr");
        let mut command4 = desk4.command(&tidepack_binary());
        command4
            .current_dir(desk4.root())
            .args(["resume", "shop-api"])
            .stdout(std::process::Stdio::from(
                fs::File::create(&stdout4).unwrap(),
            ))
            .stderr(std::process::Stdio::from(
                fs::File::create(&stderr4).unwrap(),
            ));
        let mut child4 = command4.spawn().unwrap();
        let deadline4 = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let now = store4
                .db()
                .read_ref(&main4, store4.crypto())
                .unwrap()
                .map(|state| state.version);
            if now.is_some_and(|version| version != version4) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline4,
                "the receiver never reached its claim"
            );
            std::thread::yield_now();
        }
        if !stop_child(&mut child4) {
            missed += 1;
            assert!(missed < 10, "the receiver always finished before the edit");
            continue;
        }
        let mut child4 = Suspended(Some(child4));
        // A second resume meanwhile stops at once: two of them would
        // each claim, and leave the folder with two unfinished records.
        let second = run(&desk4, desk4.root(), &["resume", "shop-api"]);
        let second_err = String::from_utf8_lossy(&second.stderr).into_owned();
        assert_eq!(second.status.code(), Some(6), "{second_err}");
        assert!(second_err.contains("another resume"), "{second_err}");
        // Already restored: an edit now is ordinary later work.
        if fs::read(desk4_ws.join("a.txt")).ok().as_deref() != Some(b"desk dirty\n") {
            missed += 1;
            assert!(missed < 10, "the receiver always restored before the edit");
            continue;
        }
        write_file(&desk4_ws, "a.txt", b"after claim edit\n");

        let status4 = child4.resume_and_wait();
        let err4 = fs::read_to_string(&stderr4).unwrap_or_default();
        assert_eq!(status4.code(), Some(3), "{err4}");
        // Two guards can legitimately stop this edit depending on
        // where the SIGSTOP landed: the baseline comparison before
        // replacement, or guarded restore preserving the displaced
        // bytes under a kept name. Either way the exit is 3 and the
        // edited bytes survive intact somewhere in the workspace.
        assert!(
            err4.contains("changed after it was saved") || err4.contains("kept at"),
            "{err4}"
        );
        let preserved = fs::read_dir(&desk4_ws)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().contains(".tidepack-kept-"))
            })
            .any(|path| fs::read(&path).is_ok_and(|bytes| bytes == b"after claim edit\n"));
        assert!(
            preserved || fs::read(desk4_ws.join("a.txt")).unwrap() == b"after claim edit\n",
            "the after-claim edit was lost: {err4}"
        );
        assert_eq!(fs::read(desk4_ws.join("b.txt")).unwrap(), b"two\n");
        // Whichever guard stopped it, the hinted retry finishes.
        json(&desk4, desk4.root(), &["resume", "shop-api"]);
        assert_eq!(fs::read(desk4_ws.join("a.txt")).unwrap(), b"one\n");
        break;
    }

    // A brand-new target binds as absent: a file created there after
    // the receiver bound the empty folder but before its claim is
    // detected before ownership moves.
    loop {
        let laptop5 = TestEnv::new();
        let desk5 = TestEnv::new();
        set_machine_name(&laptop5, "laptop");
        set_machine_name(&desk5, "desk");
        let ws5 = laptop5.workspace("shop-api");
        write_file(&ws5, "a.txt", b"one\n");
        // A wide tree makes the receiver's pre-claim planning long
        // enough to stop deterministically after it bound the folder.
        for n in 0..1200 {
            write_file(&ws5, &format!("dir/f{n}.txt"), b"x\n");
        }
        let started5 = json(&laptop5, &ws5, &["init"]);
        let repo5 = started5["repository"].as_str().unwrap().to_owned();
        let desk5_key = ok(&desk5, desk5.root(), &["key", "show"]);
        ok(&laptop5, &ws5, &["key", "add", desk5_key.trim()]);
        let url5 = format!("file://{}", laptop5.root().join("remote").display());
        ok(&laptop5, &ws5, &["remote", "add", "store", &url5]);
        ok(&laptop5, &ws5, &["snap", "-m", "v1"]);
        json(&laptop5, &ws5, &["push"]);
        let ref_before5 = main_ref(&laptop5, &ws5);
        let desk5_ws = desk5.root().join("ws").join("copy-new");

        let stdout5 = desk5.root().join("resume5.stdout");
        let stderr5 = desk5.root().join("resume5.stderr");
        let mut command5 = desk5.command(&tidepack_binary());
        command5
            .current_dir(desk5.root())
            .args([
                "resume",
                &repo5,
                "--from",
                &url5,
                "--to",
                &desk5_ws.to_string_lossy(),
            ])
            .stdout(std::process::Stdio::from(
                fs::File::create(&stdout5).unwrap(),
            ))
            .stderr(std::process::Stdio::from(
                fs::File::create(&stderr5).unwrap(),
            ));
        let mut child5 = command5.spawn().unwrap();
        let deadline5 = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if desk5_ws.exists() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline5,
                "the receiver never created the target folder"
            );
            std::thread::yield_now();
        }
        if !stop_child(&mut child5) {
            missed += 1;
            assert!(missed < 10, "the receiver always finished before the edit");
            continue;
        }
        let mut child5 = Suspended(Some(child5));
        write_file(&desk5_ws, "a.txt", b"created meanwhile\n");

        let status5 = child5.resume_and_wait();
        let err5 = fs::read_to_string(&stderr5).unwrap_or_default();
        if main_ref(&laptop5, &ws5) != ref_before5 {
            missed += 1;
            assert!(missed < 10, "always claimed despite the new file: {err5}");
            continue;
        }
        assert_eq!(status5.code(), Some(3), "{err5}");
        assert!(err5.contains("changed after it was saved"), "{err5}");
        assert_eq!(
            fs::read(desk5_ws.join("a.txt")).unwrap(),
            b"created meanwhile\n"
        );
        break;
    }

    // Restore losses are preflighted before claiming: an excluded file
    // inside a folder the incoming snapshot deletes refuses the resume
    // under both force modes, with ownership and bytes untouched.
    for force in [false, true] {
        let laptop6 = TestEnv::new();
        let desk6 = TestEnv::new();
        set_machine_name(&laptop6, "laptop");
        set_machine_name(&desk6, "desk");
        let ws6 = laptop6.workspace("shop-api");
        write_file(&ws6, "a.txt", b"one\n");
        write_file(&ws6, "notes/tracked.txt", b"tracked\n");
        let started6 = json(&laptop6, &ws6, &["init"]);
        let repo6 = started6["repository"].as_str().unwrap().to_owned();
        let desk6_key = ok(&desk6, desk6.root(), &["key", "show"]);
        ok(&laptop6, &ws6, &["key", "add", desk6_key.trim()]);
        let url6 = format!("file://{}", laptop6.root().join("remote").display());
        ok(&laptop6, &ws6, &["remote", "add", "store", &url6]);
        ok(&laptop6, &ws6, &["snap", "-m", "v1"]);
        json(&laptop6, &ws6, &["push"]);
        let desk6_ws = desk6.workspace("shop-api-desk");
        ok(
            &desk6,
            desk6.root(),
            &[
                "resume",
                &repo6,
                "--from",
                &url6,
                "--to",
                &desk6_ws.to_string_lossy(),
            ],
        );
        write_file(&desk6_ws, "notes/.env", b"SECRET=1\n");
        ok(&laptop6, &ws6, &["take", "store", "--force"]);
        fs::remove_dir_all(ws6.join("notes")).unwrap();
        ok(&laptop6, &ws6, &["snap", "-m", "v2"]);
        json(&laptop6, &ws6, &["handoff", "store"]);
        let ref_before6 = main_ref(&laptop6, &ws6);
        let row6 = format!("force={force}");

        let mut args6 = vec![
            "resume".to_string(),
            repo6.clone(),
            "--from".to_string(),
            url6.clone(),
            "--to".to_string(),
            desk6_ws.to_string_lossy().into_owned(),
        ];
        if force {
            args6.push("--force".to_string());
        }
        let blocked6 = run(
            &desk6,
            desk6.root(),
            &args6.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let err6 = String::from_utf8_lossy(&blocked6.stderr).into_owned();
        assert_eq!(blocked6.status.code(), Some(1), "{row6}: {err6}");
        assert!(err6.contains(".env"), "{row6}: {err6}");
        assert_eq!(main_ref(&laptop6, &ws6), ref_before6, "{row6}");
        assert_eq!(
            fs::read(desk6_ws.join("notes/.env")).unwrap(),
            b"SECRET=1\n",
            "{row6}"
        );
        assert_eq!(
            fs::read(desk6_ws.join("a.txt")).unwrap(),
            b"one\n",
            "{row6}"
        );
    }
}

#[test]
fn resume_refuses_unsupported_session_target() {
    // A directory at a transcript's destination is unsupported: it can
    // never be replaced by a file, so `--force` must not authorize it.
    // Preflight runs from the captured files even without a manifest.
    for (force, drop_manifest) in [(false, false), (true, false), (false, true), (true, true)] {
        let laptop = TestEnv::new();
        let desk = TestEnv::new();
        set_machine_name(&laptop, "laptop");
        set_machine_name(&desk, "desk");
        let ws = laptop.workspace("shop-api");
        write_file(&ws, "a.txt", b"one\n");
        claude_session(&laptop, &ws, "sid-1");
        let started = json(&laptop, &ws, &["init"]);
        let repo = started["repository"].as_str().unwrap().to_owned();
        let desk_key = ok(&desk, desk.root(), &["key", "show"]);
        ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
        let url = format!("file://{}", laptop.root().join("remote").display());
        ok(&laptop, &ws, &["remote", "add", "store", &url]);
        ok(&laptop, &ws, &["snap", "-m", "seed"]);
        ok(&laptop, &ws, &["push"]);
        if drop_manifest {
            drop_manifest_from_head(&laptop, &repo);
            ok(&laptop, &ws, &["push"]);
        }
        let before = main_ref(&laptop, &ws);

        let desk_ws = desk.workspace("shop-api-desk");
        let projects = desk
            .paths()
            .claude_config_dir()
            .join("projects")
            .join(encode_for_test(&desk_ws));
        let target = projects.join("sid-1.jsonl");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep.txt"), b"keep\n").unwrap();

        let mut args = vec![
            "resume".to_string(),
            repo.clone(),
            "--from".to_string(),
            url.clone(),
            "--to".to_string(),
            desk_ws.to_string_lossy().into_owned(),
        ];
        if force {
            args.push("--force".to_string());
        }
        let output = run(
            &desk,
            desk.root(),
            &args.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let row = format!("force={force} drop_manifest={drop_manifest}");
        assert_eq!(output.status.code(), Some(3), "{row}: {stderr}");
        assert!(stderr.contains("cannot be imported"), "{row}: {stderr}");
        assert_eq!(main_ref(&laptop, &ws), before, "{row}: the refusal claimed");
        assert!(
            !desk_ws.join("a.txt").exists(),
            "{row}: the refusal restored files"
        );
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep\n");
    }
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
