#![expect(
    clippy::unwrap_used,
    reason = "test fixtures may panic when setup fails"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use tidepack_store::RepoId;
use tidepack_testkit::{TestEnv, read_tree};

fn run(env: &TestEnv, dir: &Path, args: &[&str]) -> Output {
    env.cmd().current_dir(dir).args(args).output().unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Run a command that must succeed; returns stdout.
fn ok(env: &TestEnv, dir: &Path, args: &[&str]) -> String {
    let output = run(env, dir, args);
    assert!(
        output.status.success(),
        "tidepack {args:?} failed: {}",
        text(&output.stderr)
    );
    text(&output.stdout)
}

/// Run with `--json`; stdout must be exactly one JSON object.
fn json(env: &TestEnv, dir: &Path, args: &[&str]) -> Value {
    let mut all = args.to_vec();
    all.push("--json");
    let stdout = ok(env, dir, &all);
    let values: Vec<Value> = serde_json::Deserializer::from_str(&stdout)
        .into_iter::<Value>()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(values.len(), 1, "{args:?} printed {stdout:?}");
    assert!(values[0].is_object(), "{args:?} printed {stdout:?}");
    values.into_iter().next().unwrap()
}

/// A workspace with one file, initialised.
fn workspace(env: &TestEnv) -> PathBuf {
    let ws = env.workspace("shop-api");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/main.rs"), b"fn main() {}\n").unwrap();
    ok(env, &ws, &["init"]);
    ws
}

#[test]
fn shell_init_defines_tp_only_if_free() {
    let env = TestEnv::new();
    let ws = workspace(&env);

    // Run `script` in a real shell (when one is installed), optionally
    // after planting the user's own `tp`, and report what `tp` is after.
    let eval_in = |shell: &str, script: &str, pre: &str| -> Option<String> {
        let pre = if shell == "fish" {
            pre.replace("alias tp=mytool", "alias tp mytool")
        } else {
            pre.to_owned()
        };
        let command = format!("{pre}eval \"$1\"; alias tp");
        let output = std::process::Command::new(shell)
            .args(["-f", "-c", &command, "_", script])
            .output()
            .ok()?;
        Some(text(&output.stdout))
    };

    for shell in ["bash", "zsh", "fish"] {
        let script = ok(&env, &ws, &["shell-init", shell]);
        assert!(script.contains("tp"), "{shell}: {script}");
        if shell == "fish" {
            // Shape only: the guard must ask whether tp already exists.
            assert!(script.contains("type -q tp"), "fish: {script}");
            continue;
        }
        let Some(free) = eval_in(shell, &script, "") else {
            continue; // shell not installed on this machine
        };
        assert!(free.contains("tidepack"), "{shell} free: {free}");
        let taken = eval_in(shell, &script, "alias tp=mytool; ").unwrap();
        assert!(taken.contains("mytool"), "{shell} taken: {taken}");
        assert!(!taken.contains("tidepack"), "{shell} taken: {taken}");
    }

    // A `tp` binary already on PATH also blocks the alias (bash).
    let script = ok(&env, &ws, &["shell-init", "bash"]);
    let bin_dir = env.root().join("pathbin");
    fs::create_dir_all(&bin_dir).unwrap();
    let tp_bin = bin_dir.join("tp");
    fs::write(&tp_bin, "#!/bin/sh\necho mine\n").unwrap();
    fs::set_permissions(&tp_bin, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = std::process::Command::new("bash")
        .args(["-f", "-c", "eval \"$1\"; alias tp", "_", &script])
        .env("PATH", &path)
        .output()
        .unwrap();
    let after = text(&output.stdout);
    assert!(!after.contains("tidepack"), "PATH tp shadowed: {after}");
}

/// WHEN retention has forgotten snapshots THE SYSTEM SHALL resolve
/// `@-1` to the nearest kept ancestor, skipping the forgotten ones.
#[test]
fn selector_after_forget() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let config_path = ws.join(".tidepack.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    if !config.contains("[retention]") {
        fs::write(
            &config_path,
            format!("{config}\n[retention]\nkeep_last = 2\nkeep_hourly = 0\nkeep_daily = 0\n"),
        )
        .unwrap();
    }
    let mut ids = Vec::new();
    for version in 1..=4 {
        fs::write(
            ws.join("src/main.rs"),
            format!("fn main() {{ {version} }}\n"),
        )
        .unwrap();
        let snap = json(&env, &ws, &["snap", "-m", &format!("v{version}")]);
        ids.push(snap["snapshot"].as_str().unwrap().to_owned());
    }
    ok(&env, &ws, &["gc"]);
    let back_one = json(&env, &ws, &["show", "@-1"]);
    assert_eq!(
        back_one["id"], ids[2],
        "@-1 must land on the newest kept ancestor"
    );
    let beyond = run(&env, &ws, &["show", "@-2"]);
    assert_eq!(beyond.status.code(), Some(1), "{}", text(&beyond.stderr));
}

/// WHEN a side ref is deleted THE SYSTEM SHALL remove it locally and
/// its unique snapshots shall become gc-forgettable; the ref this
/// workspace is on cannot be deleted.
#[test]
fn refs_delete_removes_side_ref() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    ok(&env, &ws, &["snap", "-m", "one"]);
    let fork_dir = env.root().join("shop-api-exp");
    let fork_to = fork_dir.to_str().unwrap();
    ok(&env, &ws, &["fork", "exp", "--to", fork_to]);
    fs::write(fork_dir.join("src/main.rs"), b"fork change\n").unwrap();
    ok(&env, &fork_dir, &["snap", "-m", "fork only"]);

    let names = |env: &TestEnv, ws: &Path| -> Vec<String> {
        json(env, ws, &["refs"])["refs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let before = names(&env, &ws);
    assert!(
        before.iter().any(|n| n == "fork/exp") && before.iter().any(|n| n == "main"),
        "{before:?}"
    );

    // The checkout's own ref refuses, as does a ref that does not exist.
    let denied = run(&env, &ws, &["refs", "delete", "main"]);
    assert_eq!(denied.status.code(), Some(1));
    assert!(text(&denied.stderr).contains("cannot delete main"));
    let missing = run(&env, &ws, &["refs", "delete", "nope"]);
    assert_eq!(missing.status.code(), Some(1));

    let deleted = json(&env, &ws, &["refs", "delete", "fork/exp"]);
    assert_eq!(deleted["deleted"], "fork/exp");
    let after = names(&env, &ws);
    assert!(!after.iter().any(|n| n == "fork/exp"), "{after:?}");
    assert!(after.iter().any(|n| n == "main"), "{after:?}");

    // The fork-only snapshot is now forgettable by retention.
    let gc = json(&env, &ws, &["gc", "--dry-run"]);
    assert!(gc["forgotten"].as_u64().unwrap() >= 1, "{gc}");
}

#[test]
fn config_rejects_unknown_key() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let config = fs::read_to_string(ws.join(".tidepack.toml")).unwrap();
    fs::write(
        ws.join(".tidepack.toml"),
        config.replace("[include]\n", "[include]\nignord = [\"target\"]\n"),
    )
    .unwrap();
    let output = run(&env, &ws, &["snap"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert!(stderr.contains("ignord"), "{stderr}");
    assert!(stderr.contains("hint:"), "{stderr}");
}

/// Every failure with `--json` is one error object whose kind matches the
/// exit code, with stderr as before; a command that already printed its
/// result adds nothing, and the hook stays silent.
#[test]
fn json_errors_table() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let bare = env.root().join("bare");
    fs::create_dir_all(&bare).unwrap();
    let unknown_op = "0".repeat(32);
    type Row<'a> = (&'a Path, Vec<&'a str>, i32, &'a str, Option<&'a str>);
    let rows: [Row; 6] = [
        (
            &ws,
            vec!["snap", "--nope"],
            2,
            "usage",
            Some("bad_arguments"),
        ),
        (&bare, vec!["status"], 1, "error", Some("no_workspace")),
        (&ws, vec!["push"], 1, "error", Some("no_remote")),
        (&ws, vec!["push", "nas"], 1, "error", Some("no_remote")),
        (
            &ws,
            vec!["ready", "file:///nas"],
            2,
            "usage",
            Some("bad_arguments"),
        ),
        (
            &ws,
            vec!["handoff", "--apply", &unknown_op],
            1,
            "error",
            None,
        ),
    ];
    for (dir, args, code, kind, reason) in rows {
        let mut all = args.clone();
        all.push("--json");
        let output = run(&env, dir, &all);
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        let object: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{args:?}: {error}: {}", text(&output.stdout)));
        assert_eq!(object["schema_version"], 1, "{args:?}");
        let error = &object["error"];
        assert_eq!(error["exit_code"], code, "{args:?}: {object}");
        assert_eq!(error["kind"], kind, "{args:?}: {object}");
        assert_eq!(error["reason"].as_str(), reason, "{args:?}: {object}");
        let message = error["message"].as_str().unwrap();
        assert!(!message.is_empty(), "{args:?}");
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains(&format!("error: {message}")),
            "{args:?}: {stderr}"
        );
        // Without --json, stdout stays empty.
        let plain = run(&env, dir, &args);
        assert_eq!(plain.status.code(), Some(code), "{args:?}");
        assert!(plain.stdout.is_empty(), "{args:?}");
    }
    let help = run(&env, &ws, &["snap", "--json", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(text(&help.stdout).contains("Usage"));
    let hook = run(&env, &ws, &["snap", "--hook", "nobody", "--json"]);
    assert!(hook.stdout.is_empty(), "{}", text(&hook.stdout));
}

#[test]
fn discovers_from_subfolder() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let deeper = ws.join("src/deeper");
    fs::create_dir_all(&deeper).unwrap();
    let snap = json(&env, &deeper, &["snap"]);
    let show = json(&env, env.root(), &["-C", deeper.to_str().unwrap(), "show"]);
    assert_eq!(show["id"], snap["snapshot"]);
    assert_eq!(
        show["workspace_path"]["path"],
        ws.canonicalize().unwrap().to_str().unwrap()
    );

    let outside = run(&env, env.root(), &["snap"]);
    assert_eq!(outside.status.code(), Some(1));
    assert!(text(&outside.stderr).contains("not a Tidepack workspace"));
}

/// WHEN the scan cannot capture a path (special file, unreadable
/// folder) THE SYSTEM SHALL say so instead of silently omitting it.
#[test]
fn snap_warns_about_uncaptured_paths() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let status = std::process::Command::new("mkfifo")
        .arg(ws.join("pipe"))
        .status()
        .unwrap();
    assert!(status.success());
    let locked = ws.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("secret.txt"), b"x\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let output = run(&env, &ws, &["snap", "-m", "with holes"]);
    // Restore access whatever the snap did, so cleanup cannot fail.
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let stderr = text(&output.stderr);
    assert!(stderr.contains("pipe"), "fifo not reported: {stderr}");
    assert!(
        stderr.contains("locked"),
        "unreadable dir not reported: {stderr}"
    );
    assert!(stderr.contains("warning:"), "{stderr}");
}

#[test]
fn machine_id_stable() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    json(&env, &ws, &["snap"]);
    fs::write(ws.join("src/main.rs"), b"fn main() { 1; }\n").unwrap();
    json(&env, &ws, &["snap"]);
    let newer = json(&env, &ws, &["show", "@"]);
    let older = json(&env, &ws, &["show", "@-1"]);
    let file = fs::read_to_string(env.paths().config_dir().join("machine.toml")).unwrap();
    let machine: toml::Table = toml::from_str(&file).unwrap();
    assert_eq!(machine["id"].as_str().unwrap().len(), 32);
    assert_eq!(newer["machine_id"], machine["id"].as_str().unwrap());
    assert_eq!(older["machine_id"], newer["machine_id"]);
}

#[test]
fn init_creates_everything() {
    let env = TestEnv::new();
    let ws = env.workspace("shop-api");
    let stdout = ok(&env, &ws, &["init", "--name", "shop \"api\""]);
    assert!(stdout.contains("`tidepack snap`"), "{stdout}");
    assert!(stdout.contains("tidepack key add --recovery"), "{stdout}");

    let config: toml::Table =
        toml::from_str(&fs::read_to_string(ws.join(".tidepack.toml")).unwrap()).unwrap();
    let id = config["workspace"]["id"].as_str().unwrap();
    assert_eq!(config["workspace"]["name"].as_str(), Some("shop \"api\""));
    assert!(env.paths().home().join(id).join("meta.db").is_file());
    assert!(env.paths().config_dir().join("identity.txt").is_file());
    let keys = json(&env, &ws, &["key", "list"]);
    assert_eq!(keys["keys"].as_array().unwrap().len(), 1);
    assert_eq!(
        keys["keys"][0]["types"],
        serde_json::json!(["post_quantum"])
    );
    // The first snapshot exists at once, on `main`, and holds the hook
    // file init wrote, so the folder reads as unchanged.
    let log = json(&env, &ws, &["log"]);
    assert_eq!(log["snapshots"].as_array().unwrap().len(), 1);
    assert_eq!(log["snapshots"][0]["message"], "initial snapshot");
    assert_eq!(
        json(&env, &ws, &["status"])["changes"],
        serde_json::json!([])
    );

    // Hooks go only to agents that have run here (their home exists),
    // and never with --no-hooks.
    fs::create_dir_all(env.paths().claude_config_dir()).unwrap();
    let hooked = env.workspace("hooked");
    let report = json(&env, &hooked, &["init"]);
    assert_eq!(
        json(&env, &hooked, &["log"])["snapshots"][0]["id"],
        report["snapshot"]
    );
    let hooks = report["hooks"].as_array().unwrap();
    assert_eq!(hooks.len(), 1, "{report}");
    assert_eq!(hooks[0]["agent"], "claude");
    assert_eq!(hooks[0]["installed"], true);
    let settings = fs::read_to_string(hooked.join(".claude/settings.local.json")).unwrap();
    assert!(
        settings.contains("snap --hook claude --quiet"),
        "{settings}"
    );
    assert!(!hooked.join(".codex/hooks.json").exists());
    assert_eq!(
        json(&env, &hooked, &["status"])["changes"],
        serde_json::json!([])
    );

    let plain = env.workspace("plain");
    let report = json(&env, &plain, &["init", "--no-hooks"]);
    assert_eq!(report["hooks"], serde_json::json!([]));
    assert!(!plain.join(".claude").exists());
}

/// Running `init` again is safe: it never makes a second store or
/// rewrites `.tidepack.toml`, only adds a hook that is missing, and it
/// refuses the options that only apply to a new workspace.
#[test]
fn init_twice_is_safe() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let config = fs::read(ws.join(".tidepack.toml")).unwrap();
    let first = json(&env, &ws, &["log"])["snapshots"][0]["id"].clone();

    // Claude Code has run since: the second init adds its hook.
    fs::create_dir_all(env.paths().claude_config_dir()).unwrap();
    let again = json(&env, &ws, &["init"]);
    assert_eq!(again["created"], false);
    assert_eq!(again["first_snapshot_taken"], false);
    assert_eq!(again["snapshot"], first);
    assert_eq!(again["hooks"][0]["agent"], "claude");
    assert_eq!(again["hooks"][0]["changed"], true);
    let third = json(&env, &ws, &["init"]);
    assert_eq!(third["hooks"][0]["changed"], false);

    let refused = run(&env, &ws, &["init", "--name", "other"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(text(&refused.stderr).contains("already a Tidepack workspace"));
    assert_eq!(fs::read(ws.join(".tidepack.toml")).unwrap(), config);
    assert_eq!(fs::read_dir(env.paths().home()).unwrap().count(), 1);
    assert_eq!(
        json(&env, &ws, &["log"])["snapshots"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A `.tidepack.toml` that came with a clone names a store this machine
    // doesn't have: init says so instead of making a second store.
    let elsewhere = env
        .cmd()
        .current_dir(&ws)
        .env("TIDEPACK_HOME", env.root().join("other-machine"))
        .args(["init", "--json"])
        .output()
        .unwrap();
    assert_eq!(elsewhere.status.code(), Some(1));
    assert!(text(&elsewhere.stdout).contains("\"reason\":\"no_store\""));
    assert_eq!(fs::read(ws.join(".tidepack.toml")).unwrap(), config);
}

#[test]
fn init_no_encryption() {
    let env = TestEnv::new();
    let ws = env.workspace("w");
    let output = run(&env, &ws, &["init", "--no-encryption"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(!ws.join(".tidepack.toml").exists());
}

#[test]
fn snap_then_log_json() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    fs::write(ws.join("src/lib.rs"), b"pub fn f() {}\n").unwrap();
    let snap = json(&env, &ws, &["snap", "-m", "first"]);
    assert_eq!(snap["created"], true);
    assert_eq!(snap["method"], "double_scan");
    assert_eq!(snap["files"], 3);
    assert_eq!(snap["snapshot"].as_str().unwrap().len(), 64);
    let log = json(&env, &ws, &["log"]);
    let rows = log["snapshots"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], snap["snapshot"]);
    assert_eq!(rows[0]["parent"], rows[1]["id"]);
    assert_eq!(rows[0]["message"], "first");
    assert_eq!(rows[1]["parent"], Value::Null);
    for command in [
        &["status"][..],
        &["show", "@"],
        &["diff", "@"],
        &["key", "show"],
    ] {
        json(&env, &ws, command);
    }
}

#[test]
fn log_follows_first_parent() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let mut ids = Vec::new();
    for n in 0..3 {
        fs::write(ws.join("src/main.rs"), format!("// {n}\n")).unwrap();
        ids.push(json(&env, &ws, &["snap"])["snapshot"].clone());
    }
    let log = json(&env, &ws, &["log"]);
    let rows = log["snapshots"].as_array().unwrap();
    let listed: Vec<&Value> = rows.iter().map(|row| &row["id"]).collect();
    assert_eq!(listed[..3], [&ids[2], &ids[1], &ids[0]]);
    assert_eq!(listed.len(), 4, "the initial snapshot is the oldest");
    assert_eq!(rows[0]["parent"], ids[1]);
    assert_eq!(rows[1]["parent"], ids[0]);
    assert_eq!(
        json(&env, &ws, &["log", "-n", "2"])["snapshots"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(json(&env, &ws, &["show", "@-2"])["id"], ids[0]);
}

#[test]
fn restore_is_undoable() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    json(&env, &ws, &["snap"]);
    fs::write(ws.join("src/main.rs"), b"fn main() { v2(); }\n").unwrap();
    fs::write(ws.join("src/lib.rs"), b"pub fn v2() {}\n").unwrap();
    json(&env, &ws, &["snap"]);
    // Unsaved work on top of the newest snapshot.
    fs::write(ws.join("src/main.rs"), b"fn main() { v3(); }\n").unwrap();
    fs::write(ws.join("notes.md"), b"unsaved\n").unwrap();
    let before = read_tree(&ws).unwrap();

    // The preview names every file whose contents go back, not only the
    // deletions, and changes nothing.
    let preview = json(&env, &ws, &["restore", "@-1", "--dry-run"]);
    let paths = |field: &str| -> Vec<String> {
        let mut paths: Vec<String> = preview[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["path"].as_str().unwrap().to_owned())
            .collect();
        paths.sort();
        paths
    };
    assert_eq!(paths("writes"), ["src/main.rs"], "{preview}");
    assert_eq!(paths("deletions"), ["notes.md", "src/lib.rs"], "{preview}");
    assert_eq!(read_tree(&ws).unwrap(), before);

    let restored = json(&env, &ws, &["restore", "@-1"]);
    assert_eq!(fs::read(ws.join("src/main.rs")).unwrap(), b"fn main() {}\n");
    assert!(!ws.join("notes.md").exists());
    let saved = restored["saved"].as_str().unwrap();
    let auto = json(&env, &ws, &["show", saved]);
    assert!(
        auto["message"]
            .as_str()
            .unwrap()
            .starts_with("auto: before restore to ")
    );

    json(&env, &ws, &["restore", &saved[..12]]);
    assert_eq!(read_tree(&ws).unwrap(), before);
}

/// Each `undo` goes back to the nearest saved state with different files,
/// and the newest snapshot matches the folder afterwards, so the next
/// turn builds on the restored state.
#[test]
fn undo_goes_back_through_saved_states() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let main = ws.join("src/main.rs");
    let at = |want: &str| {
        assert_eq!(text(&fs::read(&main).unwrap()), want);
        let status = json(&env, &ws, &["status"]);
        assert_eq!(status["changes"], serde_json::json!([]), "{status}");
    };
    // What a hook saves after a turn that changed no files, such as the
    // turn in which an agent ran `undo`.
    let talk_only = || json(&env, &ws, &["snap", "--allow-empty"]);
    let refuses = || {
        let output = run(&env, &ws, &["undo"]);
        assert_eq!(output.status.code(), Some(1));
        assert!(text(&output.stderr).contains("nothing to undo"));
    };
    // What a hook saves after a turn that only touched a file: its root
    // differs, its contents don't.
    let times_only = || {
        let file = fs::File::options().write(true).open(&main).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();
        json(&env, &ws, &["snap", "--allow-empty"]);
    };
    for turn in ["turn 1", "turn 2"] {
        fs::write(&main, turn).unwrap();
        json(&env, &ws, &["snap"]);
        talk_only();
    }
    times_only();

    json(&env, &ws, &["undo"]);
    at("turn 1");
    talk_only();
    json(&env, &ws, &["undo"]);
    at("fn main() {}\n");
    talk_only();
    refuses();

    // Unsaved edits go back to where the last undo left the folder.
    fs::write(&main, "unsaved").unwrap();
    json(&env, &ws, &["undo"]);
    at("fn main() {}\n");
    refuses();

    // A new turn after an undo is undone back to the restored state.
    fs::write(&main, "turn 3").unwrap();
    json(&env, &ws, &["snap"]);
    json(&env, &ws, &["undo"]);
    at("fn main() {}\n");
}

#[test]
fn key_add_then_unlock_with_new_identity() {
    let env = TestEnv::new();
    let ws = env.workspace("w");
    let repo = json(&env, &ws, &["init"])["repository"]
        .as_str()
        .unwrap()
        .to_owned();
    let other = env.root().join("other-config");
    let as_other = |args: &[&str]| {
        env.cmd()
            .current_dir(&ws)
            .env("TIDEPACK_CONFIG_DIR", &other)
            .args(args)
            .output()
            .unwrap()
    };
    let recipient = text(&as_other(&["key", "show"]).stdout).trim().to_owned();
    assert!(recipient.starts_with("age1pq1"), "{recipient}");

    let locked = as_other(&["log"]);
    assert_eq!(locked.status.code(), Some(1));
    assert!(text(&locked.stderr).contains("hint: this machine's key can't open the store"));

    json(&env, &ws, &["key", "add", &recipient]);
    assert!(as_other(&["log"]).status.success());

    let output = run(&env, &ws, &["key", "add", "--recovery", "--json"]);
    assert!(output.status.success());
    let added: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut offline = tempfile::NamedTempFile::new_in(env.root()).unwrap();
    use std::io::Write;
    writeln!(offline, "{}", added["recovery_key"].as_str().unwrap()).unwrap();

    fs::write(ws.join("note"), b"saved locally\n").unwrap();
    let remote = format!("file://{}", env.root().join("backup").display());
    ok(&env, &ws, &["remote", "add", "backup", &remote]);
    ok(&env, &ws, &["snap"]);
    ok(&env, &ws, &["push"]);

    let fresh = TestEnv::new();
    let dest = fresh.root().join("restored");
    let mut recovery_args = vec!["--unlock-file", offline.path().to_str().unwrap()];
    let mut resume = recovery_args.clone();
    resume.extend([
        "resume",
        &repo,
        "--from",
        &remote,
        "--to",
        dest.to_str().unwrap(),
        "--no-sessions",
        "--force",
    ]);
    ok(&fresh, fresh.root(), &resume);
    assert_eq!(fs::read(dest.join("note")).unwrap(), b"saved locally\n");
    assert!(!run(&fresh, &dest, &["log"]).status.success());
    recovery_args.push("log");
    assert!(run(&fresh, &dest, &recovery_args).status.success());
    let replacement = ok(&fresh, &dest, &["key", "show"]);
    ok(
        &fresh,
        &dest,
        &[
            "--unlock-file",
            offline.path().to_str().unwrap(),
            "key",
            "add",
            replacement.trim(),
        ],
    );
    assert!(run(&fresh, &dest, &["log"]).status.success());
    fs::set_permissions(offline.path(), fs::Permissions::from_mode(0o644)).unwrap();
    let refused = run(&fresh, &dest, &recovery_args);
    assert!(!refused.status.success());
    assert!(text(&refused.stderr).contains("chmod 600"));
}

#[test]
fn key_remove_warns_not_revocation() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let recipient = ok(&env, &ws, &["key", "show"]);
    json(&env, &ws, &["key", "add", recipient.trim()]);
    let keys = json(&env, &ws, &["key", "list"]);
    let keys = keys["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    let start = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let remove = |id| {
            start.wait();
            run(&env, &ws, &["key", "remove", id])
        };
        let first = scope.spawn(move || remove(keys[0]["id"].as_str().unwrap()));
        let second = remove(keys[1]["id"].as_str().unwrap());
        [first.join().unwrap(), second]
    });
    let removed = results
        .iter()
        .find(|result| result.status.success())
        .unwrap();
    assert!(text(&removed.stderr).contains("does not revoke access"));
    let refused = results
        .iter()
        .find(|result| !result.status.success())
        .unwrap();
    assert!(text(&refused.stderr).contains("only key"));
    let keys = json(&env, &ws, &["key", "list"]);
    let left = keys["keys"].as_array().unwrap();
    assert_eq!(left.len(), 1);

    assert!(json(&env, &ws, &["log"])["snapshots"].is_array());
}

#[test]
fn interrupted_first_identity_write_can_be_retried() {
    let env = TestEnv::new();
    // Limit file writes in this child only. The first write to the new
    // identity fails even on filesystems without a fault-injection mount.
    let limited = env
        .command(Path::new("/bin/sh"))
        .args([
            "-c",
            r#"ulimit -f 0 && exec "$@" "#,
            "sh",
            env!("CARGO_BIN_EXE_tidepack"),
            "key",
            "show",
        ])
        .output()
        .unwrap();
    assert!(!limited.status.success());
    assert!(!env.paths().config_dir().join("identity.txt").exists());
    let recipient = ok(&env, env.root(), &["key", "show"]);
    assert!(recipient.starts_with("age1pq1"));
    assert_eq!(ok(&env, env.root(), &["key", "show"]), recipient);
}

#[test]
fn no_secret_in_argv() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let secret_key = [
        "AGE-SECRET-KEY-",
        "1QYQSZQGPQYQSZQGPQYQSZQGPQYQSZQGPQYQSZQGPQYQSZQGPQYQS",
    ]
    .concat();
    let passphrase = ["correct-horse-", "battery-staple-", "tidepack"].concat();
    let fresh = env.workspace("fresh");
    for (dir, args, secret) in [
        (&ws, vec!["key", "add", secret_key.as_str()], &secret_key),
        (
            &fresh,
            vec!["init", "--recipient", secret_key.as_str()],
            &secret_key,
        ),
        (
            &ws,
            vec!["key", "add", "--passphrase", passphrase.as_str()],
            &passphrase,
        ),
    ] {
        let output = run(&env, dir, &args);
        assert!(!output.status.success(), "{args:?} accepted a secret");
        assert!(
            !text(&output.stdout).contains(secret.as_str()),
            "{args:?} echoed it"
        );
        assert!(
            !text(&output.stderr).contains(secret.as_str()),
            "{args:?} echoed it"
        );
    }
    assert!(!fresh.join(".tidepack.toml").exists());
    assert_eq!(
        json(&env, &ws, &["key", "list"])["keys"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A passphrase is only ever read from stdin.
    let output = env
        .cmd()
        .current_dir(&ws)
        .args(["key", "add", "--passphrase", "--passphrase-stdin", "--json"])
        .write_stdin(format!("{passphrase}\n"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!text(&output.stdout).contains(&passphrase));
}

/// `verify` wiring: 0 when clean, the index rebuilt before the store is
/// opened, 4 (with the pack named in `--json`) when a byte is flipped.
#[test]
fn verify_exit_codes_and_rebuild() {
    let env = TestEnv::new();
    let ws = env.workspace("w");
    fs::write(ws.join("notes.txt"), vec![b'n'; 3_000]).unwrap();
    let repo: RepoId = json(&env, &ws, &["init"])["repository"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let snap = json(&env, &ws, &["snap"])["snapshot"].clone();
    let clean = json(&env, &ws, &["verify", "--read-data"]);
    assert_eq!(clean["ok"], true);
    assert_eq!(clean["snapshots"], 1);

    let dirs = tidepack_store::StoreDirs::new(&env.paths(), repo);
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", dirs.meta_db().display()));
    }
    assert_eq!(run(&env, &ws, &["log"]).status.code(), Some(1));
    let rebuilt = json(&env, &ws, &["verify", "--rebuild-index"]);
    assert_eq!(rebuilt["ok"], true);
    assert_eq!(rebuilt["rebuild"]["refs"]["source"], "heads");
    assert_eq!(rebuilt["rebuild"]["refs"]["main"], snap);
    assert_eq!(json(&env, &ws, &["show", "@"])["id"], snap);

    let pack = fs::read_dir(dirs.packs())
        .unwrap()
        .flat_map(|folder| fs::read_dir(folder.unwrap().path()).unwrap())
        .map(|file| file.unwrap().path())
        .find(|path| !fs::read(path).unwrap().is_empty())
        .unwrap();
    let mut bytes = fs::read(&pack).unwrap();
    bytes[20] ^= 0x01;
    fs::write(&pack, &bytes).unwrap();
    let damaged = run(&env, &ws, &["verify", "--read-data", "--json"]);
    assert_eq!(damaged.status.code(), Some(4), "{}", text(&damaged.stderr));
    let report: Value = serde_json::from_slice(&damaged.stdout).unwrap();
    let name = pack.file_stem().unwrap().to_str().unwrap();
    assert!(
        report["problems"]
            .as_array()
            .unwrap()
            .iter()
            .any(|problem| problem["type"] == "corrupt_pack" && problem["pack"] == name),
        "{report}"
    );
    assert!(text(&damaged.stderr).contains("hint:"));
}

/// A fork is its own checkout: a snap inside it moves `fork/<name>` and
/// leaves `main` alone.
#[test]
fn snap_in_fork_uses_fork_ref() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let forked = json(&env, &ws, &["fork", "try"]);
    assert_eq!(forked["ref"], "fork/try");
    let start = forked["snapshot"].clone();
    let path = PathBuf::from(forked["path"]["path"].as_str().unwrap());
    // Fork reports the canonical path; on macOS the workspace sits
    // under a symlinked TMPDIR (/var vs /private/var), so compare
    // canonical forms.
    assert_eq!(
        fs::canonicalize(&path).unwrap(),
        fs::canonicalize(ws.parent().unwrap().join("shop-api-try")).unwrap()
    );
    assert_eq!(read_tree(&path).unwrap(), read_tree(&ws).unwrap());

    fs::write(path.join("src/main.rs"), b"fn main() { redis(); }\n").unwrap();
    let in_fork = json(&env, &path, &["snap"])["snapshot"].clone();
    assert_ne!(in_fork, start);
    assert_eq!(json(&env, &ws, &["show", "fork/try"])["id"], in_fork);
    assert_eq!(json(&env, &ws, &["show", "main"])["id"], start);
    assert_eq!(
        json(&env, &ws, &["status"])["changes"],
        serde_json::json!([])
    );

    let again = run(&env, &ws, &["fork", "try"]);
    assert_eq!(again.status.code(), Some(1));
    assert!(text(&again.stderr).contains("hint:"));
}

/// Forking a snapshot whose recorded `.git` is a gitfile is refused with
/// the standalone-clone guidance, even when the live folder has since
/// become standalone: no folder is created.
#[test]
fn fork_refuses_linked_snapshot() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    fs::write(
        ws.join(".git"),
        b"gitdir: /elsewhere/.git/worktrees/shop-api\n",
    )
    .unwrap();
    let snapped = json(&env, &ws, &["snap"]);
    let snapshot = snapped["snapshot"].as_str().unwrap().to_owned();
    fs::remove_file(ws.join(".git")).unwrap();
    fs::create_dir(ws.join(".git")).unwrap();

    let target = env.root().join("linked-fork");
    let output = run(
        &env,
        &ws,
        &[
            "fork",
            "linked",
            &snapshot,
            "--to",
            target.to_str().unwrap(),
        ],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "stderr={}",
        text(&output.stderr)
    );
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("this checkout's Git metadata is outside it (.git is a file"),
        "{stderr}"
    );
    assert!(stderr.contains("hint: make a standalone clone"), "{stderr}");
    assert!(!target.exists());
}

/// Local readiness: clean, dirty, excluded-only, session-only, no
/// baseline, and linked-checkout rows. A remote is configured but never
/// named, and a fake SSH command records any attempt to run it. Log and
/// refs must be identical before and after: ready takes no snapshot.
#[test]
fn ready_creates_nothing() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let remote_url = format!("file://{}", env.root().join("remote").display());
    ok(&env, &ws, &["remote", "add", "store", &remote_url]);
    ok(&env, &ws, &["snap", "-m", "first"]);

    // Remove the machine identity and machine record: inspection must
    // refuse rather than mint replacements, on both ready paths.
    let config_dir = env.paths().config_dir().to_path_buf();
    let identity = config_dir.join("identity.txt");
    let machine = config_dir.join("machine.toml");
    assert!(identity.is_file() && machine.is_file());
    fs::remove_file(&identity).unwrap();
    fs::remove_file(&machine).unwrap();
    for args in [&["ready", "--json"][..], &["ready", "store", "--json"][..]] {
        let output = env
            .cmd()
            .current_dir(&ws)
            .args(args.iter().copied())
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {}",
            text(&output.stderr)
        );
        assert!(
            !identity.exists() && !machine.exists(),
            "ready created identity/machine state: {args:?}"
        );
    }
}

#[test]
fn ready_local_table() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let signal = env.root().join("ssh-ran");
    let fake_ssh = format!("touch {}; exit 1", signal.display());
    let remote_url = format!("file://{}", env.root().join("remote").display());
    ok(&env, &ws, &["remote", "add", "store", &remote_url]);
    let snapped = json(&env, &ws, &["snap", "-m", "first"]);
    let snapshot_id = snapped["snapshot"].as_str().unwrap().to_owned();
    let log_before = json(&env, &ws, &["log"]);
    let refs_before = json(&env, &ws, &["refs"]);

    let ready = |dir: &Path| -> Value {
        let output = env
            .cmd()
            .current_dir(dir)
            .env("TIDEPACK_SSH_COMMAND", &fake_ssh)
            .args(["ready", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "ready failed: {}",
            text(&output.stderr)
        );
        serde_json::from_str(&text(&output.stdout)).unwrap()
    };
    let reasons = |value: &Value| -> Vec<String> {
        value["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|blocker| blocker["reason"].as_str().unwrap().to_owned())
            .collect()
    };

    // Clean: nothing changed, no remote requested.
    let clean = ready(&ws);
    assert_eq!(clean["schema_version"], 1);
    assert_eq!(clean["state"], "local_only");
    assert_eq!(clean["ref"], "main");
    assert_eq!(clean["workspace"]["git"], "none");
    assert_eq!(clean["workspace"]["changed_files"], 0);
    assert_eq!(clean["local"]["snapshot"], snapshot_id);
    assert_eq!(clean["session"]["files_newer_than_snapshot"], 0);
    assert_eq!(clean["remote"], Value::Null);
    assert!(clean["observed_at_ms"].is_number());
    assert_eq!(reasons(&clean), Vec::<String>::new());
    assert_eq!(clean["next_action"], "name_a_remote");
    assert!(!signal.exists(), "ready without a remote ran ssh");

    // An excluded file does not count as a change.
    fs::write(ws.join(".env"), b"TOKEN=not-a-change\n").unwrap();
    let excluded = ready(&ws);
    assert_eq!(excluded["workspace"]["changed_files"], 0);
    assert_eq!(excluded["state"], "local_only");
    fs::remove_file(ws.join(".env")).unwrap();

    // Dirty: one modified and one added file.
    fs::write(ws.join("src/main.rs"), b"fn main() { changed(); }\n").unwrap();
    fs::write(ws.join("new.txt"), b"new\n").unwrap();
    let dirty = ready(&ws);
    assert_eq!(dirty["workspace"]["changed_files"], 2);
    assert_eq!(dirty["state"], "changes_pending");
    assert_eq!(reasons(&dirty), vec!["local_changes".to_string()]);
    assert_eq!(dirty["next_action"], "review_local_changes");
    fs::write(ws.join("src/main.rs"), b"fn main() {}\n").unwrap();
    fs::remove_file(ws.join("new.txt")).unwrap();

    // Session-only: workspace files clean, a session file newer.
    let encoded: String = ws
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                (*byte) as char
            } else {
                '-'
            }
        })
        .collect();
    let folder = env
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encoded);
    fs::create_dir_all(&folder).unwrap();
    let session_file = folder.join("sid-ready.jsonl");
    fs::write(
        &session_file,
        format!(
            "{{\"sessionId\":\"sid-ready\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"user\",\"message\":{{\"content\":\"x\"}}}}\n",
            ws.to_string_lossy()
        ),
    )
    .unwrap();
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    fs::File::open(&session_file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(future))
        .unwrap();
    let session_only = ready(&ws);
    assert_eq!(session_only["workspace"]["changed_files"], 0);
    assert_eq!(session_only["session"]["files_newer_than_snapshot"], 1);
    assert_eq!(session_only["state"], "changes_pending");
    assert_eq!(
        reasons(&session_only),
        vec!["session_newer".to_string(), "session_settling".to_string()]
    );
    fs::remove_file(&session_file).unwrap();

    // Just after init: the first snapshot is saved and nothing changed,
    // so the only thing left is choosing where to send it.
    let fresh = env.workspace("fresh");
    fs::write(fresh.join("a.txt"), b"a\n").unwrap();
    let initialized = json(&env, &fresh, &["init"]);
    let after_init = ready(&fresh);
    assert_eq!(after_init["local"]["snapshot"], initialized["snapshot"]);
    assert_eq!(after_init["workspace"]["changed_files"], 0);
    assert_eq!(after_init["session"]["files_newer_than_snapshot"], 0);
    assert_eq!(after_init["state"], "local_only");
    assert!(!reasons(&after_init).contains(&"no_snapshot".to_string()));
    assert_eq!(after_init["next_action"], "name_a_remote");

    // Linked checkout layout.
    let linked = env.workspace("linked");
    fs::write(linked.join("a.txt"), b"a\n").unwrap();
    ok(&env, &linked, &["init"]);
    fs::write(
        linked.join(".git"),
        b"gitdir: /elsewhere/.git/worktrees/linked\n",
    )
    .unwrap();
    ok(&env, &linked, &["snap", "-m", "linked"]);
    let linked_ready = ready(&linked);
    assert_eq!(linked_ready["workspace"]["git"], "git_file");
    assert!(
        reasons(&linked_ready)
            .iter()
            .any(|reason| reason == "not_portable")
    );
    assert_eq!(linked_ready["next_action"], "fix_git_layout");

    // A URL in place of a remote name is a usage error.
    let output = run(&env, &ws, &["ready", "ssh://devbox"]);
    assert_eq!(output.status.code(), Some(2), "{}", text(&output.stderr));
    assert!(text(&output.stderr).contains("remote add"));

    // Nothing above connected, snapshotted, or moved a ref.
    assert!(!signal.exists(), "ready without a remote ran ssh");
    assert_eq!(json(&env, &ws, &["log"]), log_before);
    assert_eq!(json(&env, &ws, &["refs"]), refs_before);
}

/// The `--json` shape is an external contract (golden below, with ids
/// and times normalised). An edit after a matching push is disclosed as
/// a local change, not hidden by the match, and a secret-shaped file
/// name appears nowhere in either view.
#[test]
fn ready_json_contract() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let remote_url = format!("file://{}", env.root().join("remote").display());
    ok(&env, &ws, &["remote", "add", "store", &remote_url]);
    ok(&env, &ws, &["snap", "-m", "first"]);
    let pushed = json(&env, &ws, &["push"]);
    assert_eq!(pushed["up_to_date"], false);

    let matched = json(&env, &ws, &["ready", "store"]);
    assert_eq!(matched["remote"]["state"], "matches");
    assert_eq!(matched["state"], "remote_matches");

    // One ordinary edit and one secret-shaped file name, built at run
    // time from pieces like every fake secret in this suite.
    let token_name = format!("{}-{}.txt", "ghp", "x".repeat(36));
    fs::write(ws.join("src/main.rs"), b"fn main() { edited(); }\n").unwrap();
    fs::write(ws.join(&token_name), b"contents\n").unwrap();

    let ready = json(&env, &ws, &["ready", "store"]);
    assert_eq!(ready["remote"]["state"], "matches");
    assert_eq!(ready["state"], "changes_pending");
    assert_eq!(ready["workspace"]["changed_files"], 2);
    assert_eq!(ready["next_action"], "review_local_changes");
    let rendered = serde_json::to_string(&ready).unwrap();
    assert!(
        !rendered.contains(&token_name) && !rendered.contains("ghp-"),
        "secret-shaped name leaked into JSON: {rendered}"
    );

    let human = ok(&env, &ws, &["ready", "store"]);
    assert!(human.contains("matches"), "{human}");
    assert!(
        !human.contains("ghp-"),
        "secret-shaped name leaked into human output: {human}"
    );

    // Golden shape with volatile values normalised.
    let mut normalized = ready.clone();
    normalized["local"]["snapshot"] = serde_json::json!("<snapshot>");
    normalized["local"]["created_at_ms"] = serde_json::json!(0);
    normalized["observed_at_ms"] = serde_json::json!(0);
    normalized["remote"]["snapshot"] = serde_json::json!("<snapshot>");
    let pretty = serde_json::to_string_pretty(&normalized).unwrap();
    insta::assert_snapshot!(pretty);
}

#[test]
fn doctor_json_has_every_check() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    // No agent binaries on PATH: doctor must not run the user's real ones.
    let empty = env.root().join("empty-path");
    fs::create_dir(&empty).unwrap();
    let output = env
        .cmd()
        .current_dir(&ws)
        .env("PATH", &empty)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let checks = report["checks"].as_array().unwrap();
    let names: Vec<&str> = checks.iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "version",
            "store_space",
            "filesystems",
            "reflink",
            "case_sensitivity",
            "identity_file",
            "store_permissions",
            "key_wrapping",
            "core_dumps",
            "remotes",
            "remote_gc",
            "ssh",
            "claude_code",
            "codex",
            "hooks",
            "inotify",
        ]
    );
    let status = |name: &str| {
        checks.iter().find(|c| c["name"] == name).unwrap()["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for name in ["identity_file", "store_permissions", "core_dumps"] {
        assert_eq!(status(name), "ok", "{name}: {report}");
    }
    // A fresh store has only this machine's key: no recovery key yet.
    assert_eq!(status("key_wrapping"), "warn");
    assert_eq!(status("ssh"), "warn");
    assert_eq!(status("hooks"), "warn", "{report}");

    // Once a hook is installed, doctor reports it instead of a fixed "not installed".
    ok(&env, &ws, &["hooks", "install", "claude"]);
    let hooked = env
        .cmd()
        .current_dir(&ws)
        .env("PATH", &empty)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let hooked: Value = serde_json::from_slice(&hooked.stdout).unwrap();
    let hooks = hooked["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "hooks")
        .unwrap();
    assert_eq!(hooks["status"], "ok", "{hooked}");
    assert_eq!(hooks["detail"], "installed for claude", "{hooked}");

    fs::set_permissions(
        env.paths().config_dir().join("identity.txt"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let loose = env
        .cmd()
        .current_dir(&ws)
        .env("PATH", &empty)
        .arg("doctor")
        .output()
        .unwrap();
    assert_eq!(loose.status.code(), Some(1));
    assert!(
        text(&loose.stdout).contains("chmod 600"),
        "{}",
        text(&loose.stdout)
    );
}

/// `remote add`, `list` and `remove` edit `.tidepack.toml` in place: the
/// rest of the file, comments included, stays as it was, and bad names,
/// URLs and remote binaries are refused before anything is written.
#[test]
fn remote_add_list_remove() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let config = ws.join(".tidepack.toml");
    let before = fs::read_to_string(&config).unwrap();

    ok(
        &env,
        &ws,
        &["remote", "add", "devbox", "ssh://me@devbox:22/~/tp/"],
    );
    ok(
        &env,
        &ws,
        &[
            "remote",
            "add",
            "nas",
            "file:///srv/tp",
            "--remote-bin",
            "/opt/tp/tidepack",
        ],
    );
    let listed = json(&env, &ws, &["remote", "list"]);
    assert_eq!(
        listed["remotes"],
        serde_json::json!([
            {"name": "devbox", "url": "ssh://me@devbox/~/tp", "remote_bin": null},
            {"name": "nas", "url": "file:///srv/tp", "remote_bin": "/opt/tp/tidepack"},
        ])
    );
    let edited = fs::read_to_string(&config).unwrap();
    assert!(
        edited.starts_with(&before),
        "the existing text changed:\n{edited}"
    );

    for (name, args) in [
        ("duplicate", &["remote", "add", "devbox", "ssh://other"][..]),
        ("bad name", &["remote", "add", "../x", "ssh://other"]),
        ("scp syntax", &["remote", "add", "other", "devbox:/srv"]),
        (
            "shell in remote_bin",
            &[
                "remote",
                "add",
                "other",
                "ssh://other",
                "--remote-bin",
                "tp;rm -rf ~",
            ],
        ),
        ("remove unknown", &["remote", "remove", "other"]),
    ] {
        let output = run(&env, &ws, args);
        assert_eq!(output.status.code(), Some(1), "{name}");
        assert!(text(&output.stderr).contains("hint:"), "{name}");
    }
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        edited,
        "a refusal wrote"
    );

    ok(&env, &ws, &["remote", "remove", "devbox"]);
    ok(&env, &ws, &["remote", "remove", "nas"]);
    let listed = json(&env, &ws, &["remote", "list"]);
    assert_eq!(listed["remotes"], serde_json::json!([]));
    let after = fs::read_to_string(&config).unwrap();
    assert!(after.starts_with(&before), "{after}");
    // Adding and removing remotes leaves nothing else in the workspace to
    // snapshot or commit, such as a lock file beside the config.
    let status = json(&env, &ws, &["status"]);
    assert_eq!(status["changes"], serde_json::json!([]), "{status}");
}

// ---------------------------------------------------------------------
// Hooks: install/uninstall merging and the silent hook snapshot.

fn run_stdin(env: &TestEnv, dir: &Path, args: &[&str], stdin: &[u8]) -> Output {
    env.cmd()
        .current_dir(dir)
        .args(args)
        .write_stdin(stdin.to_vec())
        .output()
        .unwrap()
}

fn hook_json(cwd: &Path, session_id: &str) -> Vec<u8> {
    format!(
        "{{\"cwd\":\"{}\",\"session_id\":\"{session_id}\",\"transcript_path\":\"/x\",\"hook_event_name\":\"Stop\"}}",
        cwd.to_string_lossy()
    )
    .into_bytes()
}

#[test]
fn install_into_empty() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let out = ok(&env, &ws, &["hooks", "install", "claude"]);
    assert!(
        out.contains("installed the Tidepack hook for claude"),
        "{out}"
    );
    let file = ws.join(".claude/settings.local.json");
    let value: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let handler = &value["hooks"]["Stop"][0]["hooks"][0];
    assert!(
        handler["command"]
            .as_str()
            .unwrap()
            .contains("snap --hook claude"),
        "{handler}"
    );
    assert_eq!(handler["timeout"], 60);
    // A backup of the (absent) original is not needed; status agrees.
    let status = ok(&env, &ws, &["hooks", "status"]);
    assert!(
        status.contains("claude project local: installed"),
        "{status}"
    );
}

#[test]
fn install_preserves_other_hooks() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let file = ws.join(".claude/settings.local.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let original = serde_json::json!({
        "model": "opus",
        "hooks": {
            "Stop": [{
                "hooks": [{"type": "command", "command": "echo keep-me", "timeout": 5}]
            }],
            "PreToolUse": [{
                "matcher": "Bash",
                "hooks": [{"type": "command", "command": "echo also-keep"}]
            }]
        }
    });
    fs::write(&file, serde_json::to_string_pretty(&original).unwrap()).unwrap();
    ok(&env, &ws, &["hooks", "install", "claude"]);
    let merged: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(merged["model"], "opus");
    assert_eq!(
        merged["hooks"]["PreToolUse"],
        original["hooks"]["PreToolUse"]
    );
    assert_eq!(merged["hooks"]["Stop"][0], original["hooks"]["Stop"][0]);
    let ours = &merged["hooks"]["Stop"][1]["hooks"][0];
    assert!(
        ours["command"]
            .as_str()
            .unwrap()
            .contains("snap --hook claude"),
        "{ours}"
    );
    // The merged file as a byte contract, with the binary path redacted.
    let shown = fs::read_to_string(&file).unwrap().replace(
        ours["command"].as_str().unwrap(),
        "'tidepack' snap --hook claude --quiet",
    );
    insta::assert_snapshot!(shown);
    // The backup holds the original bytes.
    let backup = ws.join(".claude/settings.local.json.tidepack-bak");
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(backup).unwrap()).unwrap(),
        original
    );
}

#[test]
fn install_twice_is_noop() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    ok(&env, &ws, &["hooks", "install", "claude"]);
    let file = ws.join(".claude/settings.local.json");
    let first = fs::read_to_string(&file).unwrap();
    let out = ok(&env, &ws, &["hooks", "install", "claude"]);
    assert!(out.contains("already installed"), "{out}");
    assert_eq!(fs::read_to_string(&file).unwrap(), first);
}

#[test]
fn uninstall_restores_original() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let file = ws.join(".claude/settings.local.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let original = serde_json::json!({
        "hooks": {
            "Stop": [{
                "hooks": [{"type": "command", "command": "echo \"tidepack snap --hook finished\""}]
            }]
        }
    });
    fs::write(&file, serde_json::to_string_pretty(&original).unwrap()).unwrap();
    ok(&env, &ws, &["hooks", "install", "claude"]);
    ok(&env, &ws, &["hooks", "uninstall", "claude"]);
    let after: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    assert_eq!(after, original);
    let status = ok(&env, &ws, &["hooks", "status"]);
    assert!(
        status.contains("claude project local: not installed"),
        "{status}"
    );
}

#[test]
fn invalid_json_refused() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let file = ws.join(".claude/settings.local.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "{oops").unwrap();
    let output = run(&env, &ws, &["hooks", "install", "claude"]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = text(&output.stderr);
    assert!(stderr.contains("settings.local.json"), "{stderr}");
    assert!(stderr.contains("not valid JSON"), "{stderr}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "{oops");
}

#[test]
fn codex_install_prints_trust_hint() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let out = ok(&env, &ws, &["hooks", "install", "codex"]);
    assert!(
        out.contains("Open Codex and run /hooks to review and trust the Tidepack hook; Codex skips untrusted hooks."),
        "{out}"
    );
    let value: Value =
        serde_json::from_str(&fs::read_to_string(ws.join(".codex/hooks.json")).unwrap()).unwrap();
    assert!(
        value["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("snap --hook codex"),
        "{value}"
    );
}

#[test]
fn hook_outside_workspace_is_silent() {
    let env = TestEnv::new();
    let output = run_stdin(
        &env,
        env.root(),
        &["snap", "--hook", "claude"],
        &hook_json(env.root(), "sid-1"),
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty(), "{:?}", text(&output.stdout));
}

#[test]
fn hook_reads_cwd_and_session_id() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    ok(&env, &ws, &["snap", "-m", "first"]);
    // A Claude session for this workspace, so capture has something to take.
    let encoded: String = ws
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                *b as char
            } else {
                '-'
            }
        })
        .collect();
    let folder = env
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encoded);
    fs::create_dir_all(&folder).unwrap();
    fs::write(
        folder.join("sid-123456789.jsonl"),
        format!(
            "{{\"sessionId\":\"sid-123456789\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"user\",\"message\":{{\"content\":\"lorem\"}}}}\n",
            ws.to_string_lossy()
        ),
    )
    .unwrap();
    fs::write(ws.join("src/main.rs"), b"fn main() { changed(); }\n").unwrap();
    // Run from outside the workspace: the JSON cwd decides.
    let output = run_stdin(
        &env,
        env.root(),
        &["snap", "--hook", "claude", "--quiet"],
        &hook_json(&ws, "sid-123456789"),
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert!(output.stdout.is_empty());
    let log = json(&env, &ws, &["log", "-n", "1"]);
    let snap = &log["snapshots"][0];
    assert_eq!(snap["method"], "hook");
    assert_eq!(snap["message"], "turn end (claude, session sid-1234)");
    let show = json(&env, &ws, &["show", "@"]);
    assert!(
        show["sessions"].as_str().is_some_and(|s| !s.is_empty()),
        "{show}"
    );
    let hook_log = fs::read_to_string(env.paths().state_dir().join("hook.log")).unwrap();
    assert!(hook_log.contains("snapshot"), "{hook_log}");

    // Hook health: status shows this workspace's captured turn as
    // evidence distinct from configuration (no target is installed in
    // this test, so the event reads historical).
    let status = json(&env, &ws, &["hooks", "status"]);
    let events = status["recent_events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{status}");
    assert_eq!(events[0]["agent"], "claude");
    assert_eq!(events[0]["outcome"], "snapshot");
    assert_eq!(events[0]["snapshot"], snap["id"]);
    assert_eq!(events[0]["historical"], true);
    assert!(
        events[0]["elapsed_ms"].as_u64().is_some(),
        "elapsed_ms missing: {events:?}"
    );
    let human_status = ok(&env, &ws, &["hooks", "status"]);
    assert!(human_status.contains("last observation"), "{human_status}");
    assert!(human_status.contains("historical"), "{human_status}");

    // A second workspace under the same agent keeps its own event.
    let ws2 = env.workspace("other-api");
    fs::create_dir_all(ws2.join("src")).unwrap();
    fs::write(ws2.join("src/main.rs"), b"fn main() {}\n").unwrap();
    ok(&env, &ws2, &["init"]);
    ok(&env, &ws2, &["snap", "-m", "first"]);
    fs::write(ws2.join("src/main.rs"), b"fn main() { two(); }\n").unwrap();
    let output = run_stdin(
        &env,
        env.root(),
        &["snap", "--hook", "claude", "--quiet"],
        &hook_json(&ws2, "sid-2"),
    );
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    let status_first = json(&env, &ws, &["hooks", "status"]);
    let events_first = status_first["recent_events"].as_array().unwrap();
    assert_eq!(events_first.len(), 1, "{status_first}");
    assert_eq!(events_first[0]["snapshot"], snap["id"]);
    let status_second = json(&env, &ws2, &["hooks", "status"]);
    let events_second = status_second["recent_events"].as_array().unwrap();
    assert_eq!(events_second.len(), 1, "{status_second}");
    assert_eq!(events_second[0]["outcome"], "snapshot");
    assert_ne!(events_second[0]["snapshot"], snap["id"]);
}

#[test]
fn hook_never_fails() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    ok(&env, &ws, &["snap", "-m", "first"]);
    // Garbage on stdin is ignored; the snapshot still happens.
    fs::write(ws.join("src/main.rs"), b"fn main() { v2(); }\n").unwrap();
    let output = run_stdin(&env, &ws, &["snap", "--hook", "claude"], b"not json at all");
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    // A broken workspace config: still exit 0, nothing on stdout, one
    // log line and the single quiet stderr line.
    let config = ws.join(".tidepack.toml");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{original}bogus = [\n")).unwrap();
    fs::write(ws.join("src/main.rs"), b"fn main() { v3(); }\n").unwrap();
    let output = run_stdin(
        &env,
        &ws,
        &["snap", "--hook", "claude", "--quiet"],
        &hook_json(&ws, "sid-1"),
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty(), "{:?}", text(&output.stdout));
    let stderr = text(&output.stderr);
    assert!(stderr.contains("snapshot skipped (see"), "{stderr}");
    let hook_log = fs::read_to_string(env.paths().state_dir().join("hook.log")).unwrap();
    assert!(hook_log.contains("error:"), "{hook_log}");
}

#[test]
fn hook_recovers_corrupt_health() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    ok(&env, &ws, &["snap", "-m", "first"]);
    let output = run_stdin(
        &env,
        &ws,
        &["snap", "--hook", "claude"],
        &hook_json(&ws, "sid-1"),
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());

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
    let health = env
        .paths()
        .state_dir()
        .join("hook-health")
        .join(repo_id.to_string())
        .join("claude.json");
    assert!(health.is_file(), "health evidence was not recorded");

    // Truncated (unparseable) health evidence is quarantined and
    // rebuilt by the next hook; the capture itself still succeeds.
    fs::write(&health, "{").unwrap();
    fs::write(ws.join("src/main.rs"), b"fn main() { v2(); }\n").unwrap();
    let output = run_stdin(
        &env,
        &ws,
        &["snap", "--hook", "claude"],
        &hook_json(&ws, "sid-1"),
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    let siblings: Vec<_> = fs::read_dir(health.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("claude.json.corrupt-")
        })
        .collect();
    assert_eq!(
        siblings.len(),
        1,
        "corrupt evidence not quarantined: {siblings:?}"
    );
    assert_eq!(fs::read_to_string(&siblings[0]).unwrap(), "{");
    let rebuilt: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&health).unwrap()).unwrap();
    assert_eq!(rebuilt["entries"].as_array().unwrap().len(), 1, "{rebuilt}");

    // A future-version file is never quarantined or replaced: the
    // hook still captures, and the foreign record stays untouched.
    let future = "{\"v\":99,\"kind\":\"hook_health\"}\n";
    fs::write(&health, future).unwrap();
    fs::write(ws.join("src/main.rs"), b"fn main() { v3(); }\n").unwrap();
    let output = run_stdin(
        &env,
        &ws,
        &["snap", "--hook", "claude"],
        &hook_json(&ws, "sid-1"),
    );
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(fs::read_to_string(&health).unwrap(), future);

    // A symlinked health file is likewise never followed or replaced.
    let outside = env.root().join("outside.json");
    fs::write(&outside, "{}\n").unwrap();
    fs::remove_file(&health).unwrap();
    std::os::unix::fs::symlink(&outside, &health).unwrap();
    fs::write(ws.join("src/main.rs"), b"fn main() { v4(); }\n").unwrap();
    let output = run_stdin(
        &env,
        &ws,
        &["snap", "--hook", "claude"],
        &hook_json(&ws, "sid-1"),
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(
        fs::symlink_metadata(&health)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "{}\n");
}

#[test]
fn hook_skips_when_busy() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    ok(&env, &ws, &["snap", "-m", "first"]);
    // Hold the store lock the way a long snapshot would.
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
    let lock_path = env
        .paths()
        .home()
        .join(repo_id.to_string())
        .join("store.lock");
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .unwrap();
    lock_file.lock().unwrap();
    let started = std::time::Instant::now();
    let output = run_stdin(
        &env,
        &ws,
        &["snap", "--hook", "claude", "--quiet"],
        &hook_json(&ws, "sid-1"),
    );
    let elapsed = started.elapsed();
    drop(lock_file);
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    assert!(elapsed >= std::time::Duration::from_secs(9), "{elapsed:?}");
    assert!(elapsed < std::time::Duration::from_secs(60), "{elapsed:?}");
    let hook_log = fs::read_to_string(env.paths().state_dir().join("hook.log")).unwrap();
    assert!(hook_log.contains("writing to this store"), "{hook_log}");
    // The busy skip is recorded as health evidence, distinct from a
    // captured turn.
    let status = json(&env, &ws, &["hooks", "status"]);
    let events = status["recent_events"].as_array().unwrap();
    assert_eq!(events.len(), 1, "{status}");
    assert_eq!(events[0]["outcome"], "skipped");
    assert_eq!(events[0]["reason"], "busy");
    assert_eq!(events[0]["snapshot"], Value::Null);
}

fn repo_id_of(ws: &Path) -> RepoId {
    fs::read_to_string(ws.join(".tidepack.toml"))
        .unwrap()
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("id = ")
                .and_then(|rest| rest.split('"').nth(1))
        })
        .unwrap()
        .parse()
        .unwrap()
}

fn open_store(env: &TestEnv, ws: &Path) -> tidepack_store::Store {
    let identity = tidepack_store::load_or_create_identity(env.paths().config_dir()).unwrap();
    tidepack_store::Store::open(&env.paths(), repo_id_of(ws), &[Box::new(identity)]).unwrap()
}

fn doctor_remote_gc_line(env: &TestEnv, ws: &Path) -> String {
    let out = ok(env, ws, &["doctor"]);
    out.lines()
        .find(|line| line.contains("remote_gc"))
        .unwrap_or_default()
        .to_owned()
}

#[test]
fn gc_all_remotes_records_time() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    for (name, url) in [
        ("f1", format!("file://{}", env.root().join("r1").display())),
        ("f2", format!("file://{}", env.root().join("r2").display())),
        ("unreachable", "ssh://127.0.0.1:1".to_owned()),
    ] {
        ok(&env, &ws, &["remote", "add", name, url.as_str()]);
    }
    ok(&env, &ws, &["snap", "-m", "first"]);
    ok(&env, &ws, &["push", "f1"]);
    ok(&env, &ws, &["push", "f2"]);
    let output = run(&env, &ws, &["gc", "--all-remotes"]);
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
    let stderr = text(&output.stderr);
    assert!(stderr.contains("unreachable"), "{stderr}");
    let store = open_store(&env, &ws);
    for name in ["f1", "f2"] {
        let recorded = store
            .db()
            .meta_get(&format!("remote_gc_ms:{name}"))
            .unwrap();
        assert!(recorded.is_some(), "{name} has no gc time recorded");
    }
    assert!(
        store
            .db()
            .meta_get("remote_gc_ms:unreachable")
            .unwrap()
            .is_none()
    );
}

#[test]
fn doctor_warns_on_stale_remote_gc() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let url = format!("file://{}", env.root().join("remote").display());
    ok(&env, &ws, &["remote", "add", "store", &url]);
    ok(&env, &ws, &["snap", "-m", "first"]);
    ok(&env, &ws, &["push"]);
    let line = doctor_remote_gc_line(&env, &ws);
    assert!(line.contains("warn"), "{line}");
    assert!(line.contains("never cleaned"), "{line}");
    assert!(line.contains("gc --remote store"), "{line}");

    ok(&env, &ws, &["gc", "--remote", "store"]);
    let line = doctor_remote_gc_line(&env, &ws);
    assert!(!line.contains("warn"), "{line}");
    assert!(line.contains("cleaned"), "{line}");

    // Thirty-one days later, the warning is back.
    let store = open_store(&env, &ws);
    let old = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 31 * 86_400_000;
    store
        .set_meta("remote_gc_ms:store", old.to_string().as_bytes())
        .unwrap();
    let line = doctor_remote_gc_line(&env, &ws);
    assert!(line.contains("warn"), "{line}");
    assert!(line.contains("last cleaned"), "{line}");
}

#[test]
fn rekey_keeps_every_kept_snapshot() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let url = format!("file://{}", env.root().join("remote").display());
    ok(&env, &ws, &["remote", "add", "store", &url]);
    fs::write(ws.join("src/main.rs"), b"fn main() { v1(); }\n").unwrap();
    ok(&env, &ws, &["snap", "-m", "first"]);
    fs::write(ws.join("src/main.rs"), b"fn main() { v2(); }\n").unwrap();
    ok(&env, &ws, &["snap", "-m", "second"]);
    ok(&env, &ws, &["push"]);
    let old_id = repo_id_of(&ws);

    let report = json(&env, &ws, &["rekey"]);
    assert_eq!(
        report["snapshots_copied"], 4,
        "initial, the remote settings, first and second"
    );
    assert_eq!(report["old_repository"], old_id.to_string());
    assert_ne!(report["new_repository"], old_id.to_string());
    assert_eq!(report["remotes_pushed"], serde_json::json!(["store"]));
    assert_eq!(repo_id_of(&ws).to_string(), report["new_repository"]);

    let log = json(&env, &ws, &["log", "-n", "2"]);
    let messages: Vec<&str> = log["snapshots"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["message"].as_str())
        .collect();
    assert_eq!(messages, ["second", "first"]);
    ok(&env, &ws, &["restore", "@-1"]);
    assert_eq!(repo_id_of(&ws).to_string(), report["new_repository"]);
    assert_eq!(
        fs::read(ws.join("src/main.rs")).unwrap(),
        b"fn main() { v1(); }\n"
    );
    let verify = run(&env, &ws, &["verify", "--read-data"]);
    assert!(verify.status.success(), "{}", text(&verify.stderr));
}

#[test]
fn rekey_old_key_cannot_open_new() {
    let env = TestEnv::new();
    let ws = env.workspace("shop-api");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/main.rs"), b"fn main() {}\n").unwrap();
    // An extra recipient the rekey will not keep.
    let extra = age::pq::Identity::generate();
    let extra_public = extra.to_public().to_string();
    let mut cmd = env.cmd();
    cmd.current_dir(&ws)
        .args(["init", "--recipient", &extra_public]);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{}", text(&output.stderr));
    // Sanity: the extra identity opens the original store.
    let old_id = repo_id_of(&ws);
    let old_dirs = tidepack_store::StoreDirs::new(&env.paths(), old_id);
    assert!(tidepack_store::unlock(&old_dirs.keys(), old_id, &[Box::new(extra.clone())]).is_ok());
    ok(&env, &ws, &["snap", "-m", "first"]);
    let mine = ok(&env, &ws, &["key", "show"]);
    let report = json(&env, &ws, &["rekey", "--keep", mine.trim()]);
    let new_id: RepoId = report["new_repository"].as_str().unwrap().parse().unwrap();
    let new_dirs = tidepack_store::StoreDirs::new(&env.paths(), new_id);
    let unlocked = tidepack_store::unlock(
        &new_dirs.keys(),
        new_id,
        &[Box::new(extra) as Box<dyn age::Identity>],
    );
    assert!(
        unlocked.is_err(),
        "the dropped recipient still opens the new store"
    );
}

/// `tidepack update` upgrades through the tool that installed this copy,
/// found from where the binary sits, and never replaces a copy it can't
/// trace to Homebrew or Cargo.
#[test]
fn update_uses_the_installer_that_installed_it() {
    let env = TestEnv::new();
    // The install folders sit beside the built binary, so each install is
    // a hard link rather than a 300 MB copy into a RAM-backed /tmp.
    let installs = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = installs.path().to_path_buf();
    let fake_bin = root.join("fake-bin");
    let calls = root.join("calls");
    fs::create_dir_all(&fake_bin).unwrap();
    for tool in ["brew", "cargo"] {
        let script = fake_bin.join(tool);
        fs::write(
            &script,
            format!("#!/bin/sh\necho \"{tool} $*\" >> '{}'\n", calls.display()),
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cargo_home = root.join("cargo-home");
    fs::create_dir_all(cargo_home.join("bin")).unwrap();
    fs::write(
        cargo_home.join(".crates2.json"),
        br#"{"installs":{"tidepack-cli 0.3.0 (registry+https://github.com/rust-lang/crates.io-index)":{"bins":["tidepack"]}}}"#,
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // (row, where the binary is installed, the command update must run)
    let rows = [
        (
            "homebrew",
            root.join("brew/Cellar/tidepack-cli/0.3.0/bin"),
            Some("brew upgrade prawesh-12/tap/tidepack-cli"),
        ),
        (
            "cargo",
            cargo_home.join("bin"),
            Some("cargo install tidepack-cli --locked"),
        ),
        ("manual", root.join("opt/bin"), None),
    ];
    for (row, folder, expected) in rows {
        fs::create_dir_all(&folder).unwrap();
        let binary = folder.join("tidepack");
        let built = tidepack_testkit::tidepack_binary();
        if fs::hard_link(&built, &binary).is_err() {
            fs::copy(&built, &binary).unwrap();
        }
        let _ = fs::remove_file(&calls);
        let output = env
            .command(&binary)
            .current_dir(&root)
            .env("PATH", &path)
            .env("CARGO_HOME", &cargo_home)
            .args(["update", "--json"])
            .output()
            .unwrap();
        let stdout: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{row}: stdout {}", text(&output.stdout)));
        let ran = fs::read_to_string(&calls).ok();
        match expected {
            Some(command) => {
                assert!(output.status.success(), "{row}: {}", text(&output.stderr));
                assert_eq!(stdout["method"], row);
                assert_eq!(
                    ran.as_deref(),
                    Some(format!("{command}\n").as_str()),
                    "{row}"
                );
            }
            None => {
                assert_eq!(output.status.code(), Some(1), "{row}");
                assert_eq!(stdout["error"]["reason"], "not_updatable", "{row}");
                assert_eq!(ran, None, "{row}: nothing may run");
            }
        }
    }
}
