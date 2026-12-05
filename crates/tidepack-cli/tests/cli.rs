#![expect(
    clippy::unwrap_used,
    reason = "test fixtures may panic when setup fails"
)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use tidepack_store::{RepoId, Store};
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
fn help_lists_commands() {
    let env = TestEnv::new();
    let help = ok(&env, env.root(), &["--help"]);
    insta::assert_snapshot!(help);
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
    assert!(stdout.contains("next: tidepack snap"), "{stdout}");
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
    // The checkout follows `main` from the start.
    let snap = json(&env, &ws, &["snap"]);
    let log = json(&env, &ws, &["log"]);
    assert_eq!(log["snapshots"][0]["id"], snap["snapshot"]);
}

#[test]
fn init_twice_refuses() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let before = fs::read(ws.join(".tidepack.toml")).unwrap();
    let again = run(&env, &ws, &["init"]);
    assert_eq!(again.status.code(), Some(1));
    assert!(text(&again.stderr).contains("already a Tidepack workspace"));
    assert_eq!(fs::read(ws.join(".tidepack.toml")).unwrap(), before);
    assert_eq!(fs::read_dir(env.paths().home()).unwrap().count(), 1);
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
    let snap = json(&env, &ws, &["snap", "-m", "first"]);
    assert_eq!(snap["created"], true);
    assert_eq!(snap["method"], "double_scan");
    assert_eq!(snap["files"], 2);
    assert_eq!(snap["snapshot"].as_str().unwrap().len(), 64);
    let log = json(&env, &ws, &["log"]);
    let rows = log["snapshots"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], snap["snapshot"]);
    assert_eq!(rows[0]["parent"], Value::Null);
    assert_eq!(rows[0]["message"], "first");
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
fn no_changes_message() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let first = json(&env, &ws, &["snap"]);
    let output = run(&env, &ws, &["snap"]);
    assert_eq!(output.status.code(), Some(0));
    let short = &first["snapshot"].as_str().unwrap()[..12];
    assert_eq!(text(&output.stdout), format!("no changes since {short}\n"));
    let again = json(&env, &ws, &["snap"]);
    assert_eq!(again["created"], false);
    assert_eq!(again["snapshot"], first["snapshot"]);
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
    assert_eq!(listed, [&ids[2], &ids[1], &ids[0]]);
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

    let recovery = json(&env, &ws, &["key", "add", "--recovery"]);
    let phrase = recovery["recovery_key"].as_str().unwrap().to_owned();
    let identity: Box<dyn age::Identity> = Box::new(age::scrypt::Identity::new(phrase.into()));
    let repo_id: RepoId = repo.parse().unwrap();
    Store::open(&env.paths(), repo_id, &[identity]).unwrap();
}

#[test]
fn key_remove_warns_not_revocation() {
    let env = TestEnv::new();
    let ws = workspace(&env);
    let added = json(&env, &ws, &["key", "add", "--passphrase"]);
    let id = added["key_id"].as_str().unwrap();
    assert_eq!(
        json(&env, &ws, &["key", "list"])["keys"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let removed = run(&env, &ws, &["key", "remove", id]);
    assert!(removed.status.success());
    assert!(text(&removed.stderr).contains("does not revoke access"));
    let keys = json(&env, &ws, &["key", "list"]);
    let left = keys["keys"].as_array().unwrap();
    assert_eq!(left.len(), 1);

    let last = run(
        &env,
        &ws,
        &["key", "remove", left[0]["id"].as_str().unwrap()],
    );
    assert_eq!(last.status.code(), Some(1));
    assert!(text(&last.stderr).contains("only key"));
    assert!(json(&env, &ws, &["log"])["snapshots"].is_array());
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
    assert_eq!(path, ws.parent().unwrap().join("shop-api-try"));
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
}
