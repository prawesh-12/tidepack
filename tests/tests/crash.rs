//! Crash safety: a snapshot, once `snap` has printed its id, survives the
//! process dying at any point, and the store stays usable.
//!
//! Run with `--features failpoints`; the tests build their own `tidepack`
//! with the crash points armed, into `target/failpoints`.
#![cfg(feature = "failpoints")]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use proptest::strategy::{Strategy, ValueTree};
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde_json::Value;
use tidepack_core::RefName;
use tidepack_engine::{Checkout, Engine, Machine};
use tidepack_restore::{RestoreOptions, apply_restore, plan_restore};
use tidepack_scan::ScanRules;
use tidepack_store::{FAILPOINTS, RepoId, Store, load_or_create_identity};
use tidepack_testkit::{
    TestEnv, TreeGenConfig, TreeModel, arb_tree, materialize, mutate, read_tree,
};

const SIGABRT: i32 = 6;
const SIGKILL: i32 = 9;
const COMMITTED: &str = "commit.after_commit_before_reply";
const RESTORE_POINT: &str = "restore.after_some_files";

/// `tidepack` built with the `failpoints` feature, once per test process.
fn binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map_or_else(|| workspace.join("target"), PathBuf::from)
            .join("failpoints");
        let status = Command::new(env!("CARGO"))
            .current_dir(workspace)
            .args([
                "build",
                "--quiet",
                "-p",
                "tidepack-cli",
                "--features",
                "failpoints",
            ])
            .arg("--target-dir")
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "building tidepack with failpoints failed");
        target.join("debug").join("tidepack")
    })
}

/// The crash points on the pack and snapshot commit paths.
fn snap_points() -> Vec<&'static str> {
    FAILPOINTS
        .iter()
        .copied()
        .filter(|name| name.starts_with("pack.") || name.starts_with("commit."))
        .collect()
}

/// A workspace with a random tree under `src/` and one snapshot.
struct Fixture {
    env: TestEnv,
    ws: PathBuf,
    repo: RepoId,
    restores: u32,
}

impl Fixture {
    fn new(seed: u64) -> Self {
        let env = TestEnv::new();
        let ws = env.workspace("w");
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&seed.to_le_bytes());
        let mut runner = TestRunner::new_with_rng(
            Config::default(),
            TestRng::from_seed(RngAlgorithm::ChaCha, &bytes),
        );
        let tree = arb_tree(TreeGenConfig::default())
            .new_tree(&mut runner)
            .unwrap()
            .current();
        materialize(&tree, &ws.join("src")).unwrap();
        let mut fixture = Self {
            env,
            ws,
            repo: RepoId::from_bytes([0; 16]),
            restores: 0,
        };
        let init = fixture.json(&["init"]);
        fixture.repo = init["repository"].as_str().unwrap().parse().unwrap();
        fixture.json(&["snap"]);
        fixture
    }

    fn command(&self, failpoint: Option<&str>) -> Command {
        let mut command = self.env.command(binary());
        command.current_dir(&self.ws);
        if let Some(name) = failpoint {
            command.env("TIDEPACK_FAILPOINT", name);
        }
        command
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self
            .command(None)
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "tidepack {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn snap_at(&self, failpoint: &str) -> Output {
        self.command(Some(failpoint))
            .args(["snap", "--json"])
            .output()
            .unwrap()
    }

    /// Check 1 of the loop: `verify` passes (orphans are informational).
    fn verify_passes(&self) {
        let report = self.json(&["verify"]);
        assert_eq!(report["ok"], true, "{report}");
    }

    /// Check 2: restore `main`'s head into a fresh folder, through the
    /// library so no snapshot is taken first; return what came back.
    fn restore_head(&mut self) -> TreeModel {
        let paths = self.env.paths();
        let identity = load_or_create_identity(paths.config_dir()).unwrap();
        let store = Store::open(&paths, self.repo, &[Box::new(identity)]).unwrap();
        let main = RefName::parse("main").unwrap();
        let head = store
            .db()
            .read_ref(&main, store.crypto())
            .unwrap()
            .unwrap()
            .snapshot;
        let root = store.get_snapshot(&head).unwrap().root;
        let engine = Engine::new(
            Arc::new(store),
            Machine {
                id: "checker".to_owned(),
                name: "checker".to_owned(),
            },
        );
        self.restores += 1;
        let target = self.env.workspace(&format!("restored-{}", self.restores));
        let checkout = Checkout {
            path: target.clone(),
            ref_name: main,
            rules: ScanRules::default(),
        };
        let plan = plan_restore(&engine, &checkout, root).unwrap();
        apply_restore(&engine, &checkout, &plan, &RestoreOptions::default()).unwrap();
        let tree = read_tree(&target).unwrap();
        fs::remove_dir_all(&target).unwrap();
        tree
    }

    fn manifest(&self) -> TreeModel {
        read_tree(&self.ws).unwrap()
    }
}

fn signal(status: ExitStatus) -> Option<i32> {
    status.signal()
}

/// The snapshot id a finished `snap --json` printed.
fn confirmed(output: &[u8]) -> Option<String> {
    let value: Value = serde_json::from_slice(output).ok()?;
    value["snapshot"].as_str().map(str::to_owned)
}

#[test]
fn crash_at_each_failpoint() {
    for (seed, name) in snap_points().into_iter().enumerate() {
        let mut fixture = Fixture::new(seed as u64);
        let before = fixture.manifest();
        let mut rng = ChaCha8Rng::seed_from_u64(seed as u64);
        mutate(&fixture.ws.join("src"), &mut rng, 8).unwrap();
        fs::write(fixture.ws.join("src/always-new"), name).unwrap();
        let after = fixture.manifest();

        let output = fixture.snap_at(name);
        assert_eq!(
            signal(output.status),
            Some(SIGABRT),
            "{name} was not reached"
        );
        assert_eq!(confirmed(&output.stdout), None, "{name}");
        fixture.verify_passes();
        // Before COMMIT nothing is recorded; after it, everything is.
        let expected = if name == COMMITTED { &after } else { &before };
        assert!(
            fixture.restore_head() == *expected,
            "{name}: wrong tree restored"
        );

        // The store keeps working: the next snap records the new state.
        fixture.json(&["snap"]);
        assert!(
            fixture.restore_head() == after,
            "{name}: snap after the crash"
        );
        fixture.verify_passes();
    }

    // `name:N` aborts on the N-th hit only; a count never reached doesn't.
    let fixture = Fixture::new(100);
    fs::write(fixture.ws.join("src/one"), b"1").unwrap();
    let second = fixture.snap_at("pack.after_append:2");
    assert_eq!(signal(second.status), Some(SIGABRT));
    fs::write(fixture.ws.join("src/two"), b"2").unwrap();
    let never = fixture.snap_at("pack.after_append:1000000");
    assert!(
        never.status.success(),
        "{}",
        String::from_utf8_lossy(&never.stderr)
    );
    assert!(confirmed(&never.stdout).is_some());
}

/// A restore killed halfway leaves a verifiable store, and running it again
/// finishes the job, temp files included.
#[test]
fn crash_during_restore() {
    let fixture = Fixture::new(200);
    for index in 0..6 {
        fs::write(fixture.ws.join(format!("batch-{index}")), b"old").unwrap();
    }
    let first = fixture.json(&["snap"])["snapshot"]
        .as_str()
        .unwrap()
        .to_owned();
    let target = fixture.manifest();
    for index in 0..6 {
        fs::write(fixture.ws.join(format!("batch-{index}")), b"new contents").unwrap();
    }
    fixture.json(&["snap"]);

    let output = fixture
        .command(Some(RESTORE_POINT))
        .args(["restore", &first])
        .output()
        .unwrap();
    assert_eq!(
        signal(output.status),
        Some(SIGABRT),
        "{RESTORE_POINT} was not reached"
    );
    fixture.verify_passes();
    fixture.json(&["restore", &first]);
    assert!(
        fixture.manifest() == target,
        "re-running the restore didn't finish it"
    );
}

/// Random crash points while snapshotting, against one store: after each,
/// `verify` passes and `main` holds the last confirmed tree or the one
/// being written.
#[test]
fn crash_loop_500() {
    let slow = std::env::var_os("TIDEPACK_SLOW_TESTS").is_some_and(|value| value == "1");
    let rounds = if slow { 500 } else { 25 };
    let points = snap_points();
    let mut fixture = Fixture::new(500);
    let mut rng = ChaCha8Rng::seed_from_u64(500);
    let mut histogram: BTreeMap<String, u32> = BTreeMap::new();
    // How long a snap with a small change takes on this machine.
    let typical = {
        fs::write(fixture.ws.join("src/warm-up"), b"x").unwrap();
        let started = Instant::now();
        fixture.json(&["snap"]);
        started.elapsed()
    };
    let mut last = fixture.manifest();

    for round in 0..rounds {
        let count = rng.random_range(1..5);
        mutate(&fixture.ws.join("src"), &mut rng, count).unwrap();
        let next = fixture.manifest();

        let (status, stdout, label) = if rng.random_bool(0.5) {
            let name = points[rng.random_range(0..points.len())];
            let output = fixture.snap_at(name);
            (output.status, output.stdout, name.to_owned())
        } else {
            // Kill somewhere inside a typical snap (the plan's 0–80 ms is
            // mostly after a small snap has already finished).
            let window = typical.as_micros().max(1) as u64;
            let delay = rng.random_range(0..window);
            let mut child = fixture
                .command(None)
                .args(["snap", "--json"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            thread::sleep(Duration::from_micros(delay));
            let _ = child.kill();
            let output = child.wait_with_output().unwrap();
            let quarter = delay * 4 / window;
            (
                output.status,
                output.stdout,
                format!("kill in quarter {} of a snap", quarter + 1),
            )
        };
        let outcome = match signal(status) {
            None if status.success() && label.starts_with("kill") => {
                "kill after it finished".to_owned()
            }
            Some(SIGABRT | SIGKILL) => label.clone(),
            None if status.success() => "finished".to_owned(),
            other => panic!("round {round}: snap failed with {status:?} ({other:?})"),
        };
        *histogram.entry(outcome).or_default() += 1;
        let printed = status.success().then(|| confirmed(&stdout)).flatten();

        fixture.verify_passes();
        let restored = fixture.restore_head();
        assert!(
            restored == last || restored == next,
            "round {round}: restored neither the last confirmed tree nor the new one"
        );
        if printed.is_some() {
            assert!(
                restored == next,
                "round {round}: a confirmed snapshot was lost"
            );
        }
        if matches!(signal(status), Some(SIGABRT)) && !label.starts_with(COMMITTED) && next != last
        {
            assert!(
                restored == last,
                "round {round}: {label} recorded a snapshot before COMMIT"
            );
        }
        if restored == next {
            last = next;
        }
    }

    eprintln!("crash loop, {rounds} rounds:");
    for (outcome, count) in &histogram {
        eprintln!("  {outcome:<40} {count}");
    }
    if slow {
        for name in points {
            let hits = histogram.get(name).copied().unwrap_or(0);
            assert!(hits >= 10, "{name} was hit only {hits} times");
        }
    }
}

/// `tidepack` built with both failpoints and the confirm seam, once.
fn recovery_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map_or_else(|| workspace.join("target"), PathBuf::from)
            .join("recovery");
        let status = Command::new(env!("CARGO"))
            .current_dir(workspace)
            .args([
                "build",
                "--quiet",
                "-p",
                "tidepack-cli",
                "--features",
                "failpoints,confirm-env",
            ])
            .arg("--target-dir")
            .arg(&target)
            .status()
            .unwrap();
        assert!(status.success(), "building the recovery binary failed");
        target.join("debug").join("tidepack")
    })
}

fn rec_run(env: &TestEnv, dir: &Path, args: &[&str], failpoint: Option<&str>) -> Output {
    let mut command = env.command(recovery_binary());
    command
        .current_dir(dir)
        .args(args)
        .env("TIDEPACK_TEST_CONFIRM", "yes");
    if let Some(name) = failpoint {
        command.env("TIDEPACK_FAILPOINT", name);
    }
    command.output().unwrap()
}

fn rec_ok(env: &TestEnv, dir: &Path, args: &[&str]) -> String {
    let output = rec_run(env, dir, args, None);
    assert!(
        output.status.success(),
        "tidepack {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn rec_json(env: &TestEnv, dir: &Path, args: &[&str]) -> Value {
    let mut all = args.to_vec();
    all.push("--json");
    serde_json::from_str(&rec_ok(env, dir, &all)).unwrap()
}

fn rec_machine(env: &TestEnv, id: u128, name: &str) {
    let config = env.paths().config_dir().to_path_buf();
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("machine.toml"),
        format!("id = \"{id:032x}\"\nname = \"{name}\"\n"),
    )
    .unwrap();
}

fn encode_ws(ws: &Path) -> String {
    ws.as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                *byte as char
            } else {
                '-'
            }
        })
        .collect()
}

fn receive_record(env: &TestEnv, repo: &str) -> (String, Value) {
    let dir = env.paths().state_dir().join("operations").join(repo);
    for entry in fs::read_dir(&dir).unwrap().flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let value: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            if value["direction"] == "Receive" {
                return (value["id"].as_str().unwrap().to_owned(), value);
            }
        }
    }
    panic!("no receive record for {repo}");
}

/// A laptop/desk pair over a file remote with one session, plus its
/// prepared operation id. Returns (laptop, desk, laptop ws, repo, url, op).
fn recovery_pair() -> (TestEnv, TestEnv, PathBuf, String, String, String) {
    let laptop = TestEnv::new();
    let desk = TestEnv::new();
    rec_machine(&laptop, 0x11, "laptop");
    rec_machine(&desk, 0x22, "desk");
    let ws = laptop.workspace("shop-api");
    fs::write(ws.join("a.txt"), b"one\n").unwrap();
    let folder = laptop
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(encode_ws(&ws));
    fs::create_dir_all(&folder).unwrap();
    fs::write(
        folder.join("sid-1.jsonl"),
        format!(
            "{{\"sessionId\":\"sid-1\",\"cwd\":\"{}\",\"version\":\"2.1.337\",\"type\":\"user\",\"message\":{{\"content\":\"x\"}}}}\n",
            ws.to_string_lossy()
        ),
    )
    .unwrap();
    let started = rec_json(&laptop, &ws, &["init"]);
    let repo = started["repository"].as_str().unwrap().to_owned();
    let desk_key = rec_ok(&desk, desk.root(), &["key", "show"]);
    rec_ok(&laptop, &ws, &["key", "add", desk_key.trim()]);
    let url = format!("file://{}", laptop.root().join("remote").display());
    rec_ok(&laptop, &ws, &["remote", "add", "store", &url]);
    let prepared = rec_json(&laptop, &ws, &["handoff", "store", "--prepare"]);
    let op = prepared["operation_id"].as_str().unwrap().to_owned();
    (laptop, desk, ws, repo, url, op)
}

/// Interrupted reviewed transfers: crash after the sending intent,
/// after the CAS but before its record, after the claim but before
/// restore, and after restore but before import; plus a corrupt
/// journal. Every restart reconciles by reading, never by repeating
/// an ownership transition.
#[test]
fn handoff_recovery_table() {
    // Crash after the sending intent, before anything was sent.
    {
        let (laptop, _desk, ws, repo, _url, op) = recovery_pair();
        let crashed = rec_run(
            &laptop,
            &ws,
            &["handoff", "--apply", &op],
            Some("handoff.after_sending_intent"),
        );
        assert_eq!(
            crashed.status.signal(),
            Some(6),
            "not aborted at the intent"
        );
        assert!(!laptop.root().join("remote").join(&repo).exists());
        let shown = rec_json(&laptop, &ws, &["operation", "show", &op]);
        assert_eq!(shown["stage"], "sending");
        assert_eq!(shown["next_action"], "refresh");
        // One absent observation does not prove the send never left:
        // the outcome stays uncertain and a direct reapply refuses
        // without aborting the record or sending anything.
        let refreshed = rec_json(&laptop, &ws, &["operation", "show", &op, "--refresh"]);
        assert_eq!(refreshed["stage"], "sending");
        assert_eq!(refreshed["refreshed"], true);
        assert_eq!(refreshed["observed"]["state"], "absent");
        let again = rec_run(&laptop, &ws, &["handoff", "--apply", &op], None);
        let again_stderr = String::from_utf8_lossy(&again.stderr).into_owned();
        assert_eq!(again.status.code(), Some(1), "{again_stderr}");
        assert!(again_stderr.contains("refresh"), "{again_stderr}");
        let shown = rec_json(&laptop, &ws, &["operation", "show", &op]);
        assert_eq!(shown["stage"], "sending");
        assert!(!laptop.root().join("remote").join(&repo).exists());
    }

    // Crash after the CAS landed but before its record: refresh
    // reconciles to Released, and re-applying refuses as terminal.
    {
        let (laptop, _desk, ws, repo, _url, op) = recovery_pair();
        let crashed = rec_run(
            &laptop,
            &ws,
            &["handoff", "--apply", &op],
            Some("handoff.after_cas_before_record"),
        );
        assert_eq!(
            crashed.status.signal(),
            Some(6),
            "not aborted after the CAS"
        );
        let shown = rec_json(&laptop, &ws, &["operation", "show", &op]);
        assert_eq!(shown["stage"], "sending");
        // Direct reapply before refresh must not abort a landed
        // release or send again (E07).
        let direct = rec_run(&laptop, &ws, &["handoff", "--apply", &op], None);
        assert_eq!(direct.status.code(), Some(1));
        let shown = rec_json(&laptop, &ws, &["operation", "show", &op]);
        assert_eq!(
            shown["stage"], "sending",
            "direct reapply rewrote the record"
        );
        let refreshed = rec_json(&laptop, &ws, &["operation", "show", &op, "--refresh"]);
        assert_eq!(refreshed["stage"], "released");
        assert_eq!(refreshed["achieved"]["version"], 1);
        assert_eq!(refreshed["achieved"]["fence"], 1);
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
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
        let again = rec_run(&laptop, &ws, &["handoff", "--apply", &op], None);
        assert_eq!(again.status.code(), Some(1));
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
        assert_eq!(
            refs["refs"].as_array().unwrap()[0]["version"],
            1,
            "re-apply moved the ref again"
        );
        let _ = repo;
    }

    // Crash after the claim, before restore: nothing restored yet,
    // ownership already moved; a plain retry finishes the transfer.
    {
        let (laptop, desk, ws, repo, url, op) = recovery_pair();
        rec_json(&laptop, &ws, &["handoff", "--apply", &op]);
        let desk_ws = desk.root().join("ws").join("copy");
        let crashed = rec_run(
            &desk,
            desk.root(),
            &[
                "resume",
                &repo,
                "--from",
                &url,
                "--to",
                desk_ws.to_str().unwrap(),
            ],
            Some("resume.after_claim_before_restore"),
        );
        assert_eq!(crashed.status.signal(), Some(6), "not aborted after claim");
        assert!(!desk_ws.join("a.txt").exists());
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
        let main = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        assert_eq!(main["owner_name"], "desk");
        let (op_id, record) = receive_record(&desk, &repo);
        assert_eq!(record["stage"], "Claimed", "{record}");
        assert!(
            record["baseline"].is_object(),
            "receive record carries no baseline: {record}"
        );
        // Discoverable without any workspace: the desk root holds no
        // checkout config, yet the record shows by id alone.
        let shown = rec_ok(&desk, desk.root(), &["operation", "show", &op_id]);
        assert!(shown.contains(&op_id), "{shown}");
        assert!(shown.contains("claimed"), "{shown}");
        // A3: with the receipt truncated, discovery must refuse by
        // name instead of skipping the damage and claiming again.
        let record_path = desk
            .paths()
            .state_dir()
            .join("operations")
            .join(&repo)
            .join(format!("{op_id}.json"));
        let intact = fs::read(&record_path).unwrap();
        fs::write(&record_path, b"{\"id\":\"truncated").unwrap();
        let shown_bad = rec_run(&desk, desk.root(), &["operation", "show", &op_id], None);
        let shown_bad_err = String::from_utf8_lossy(&shown_bad.stderr).into_owned();
        assert_eq!(shown_bad.status.code(), Some(1), "{shown_bad_err}");
        assert!(
            shown_bad_err.contains("cannot read local state"),
            "{shown_bad_err}"
        );
        let refused = rec_run(
            &desk,
            desk.root(),
            &[
                "resume",
                &repo,
                "--from",
                &url,
                "--to",
                desk_ws.to_str().unwrap(),
            ],
            None,
        );
        let refused_err = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert_eq!(refused.status.code(), Some(1), "{refused_err}");
        assert!(
            refused_err.contains("cannot read local state"),
            "{refused_err}"
        );
        // Recovery guidance must preserve the evidence: telling the
        // user to delete the record would recreate the second claim.
        assert!(
            refused_err.contains("keep the damaged record as evidence"),
            "{refused_err}"
        );
        assert!(!refused_err.contains("fix or remove"), "{refused_err}");
        assert!(!desk_ws.join("a.txt").exists());
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
        let still = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        assert_eq!(still, main, "damaged receipt caused a second claim");
        fs::write(&record_path, &intact).unwrap();
        let retried = rec_json(
            &desk,
            desk.root(),
            &[
                "resume",
                &repo,
                "--from",
                &url,
                "--to",
                desk_ws.to_str().unwrap(),
            ],
        );
        assert_eq!(retried["operation_id"], op_id, "{retried}");
        assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");
        // E02: the retry continues the same claim — no second
        // ownership transition, same journal record, terminal stage.
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
        let after = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        assert_eq!(after, main, "retry moved the ref again");
        let (again_id, record) = receive_record(&desk, &repo);
        assert_eq!(again_id, op_id);
        assert_eq!(record["stage"], "Imported", "{record}");
        let session = desk
            .paths()
            .claude_config_dir()
            .join("projects")
            .join(encode_ws(&desk_ws))
            .join("sid-1.jsonl");
        assert!(session.is_file(), "session not imported on retry");
    }

    // Crash after restore, before import: files are back, sessions are
    // not; the retry imports them without claiming again.
    {
        let (laptop, desk, ws, repo, url, op) = recovery_pair();
        rec_json(&laptop, &ws, &["handoff", "--apply", &op]);
        let desk_ws = desk.root().join("ws").join("copy");
        let crashed = rec_run(
            &desk,
            desk.root(),
            &[
                "resume",
                &repo,
                "--from",
                &url,
                "--to",
                desk_ws.to_str().unwrap(),
            ],
            Some("resume.after_restore_before_import"),
        );
        assert_eq!(
            crashed.status.signal(),
            Some(6),
            "not aborted after restore"
        );
        assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");
        let session = desk
            .paths()
            .claude_config_dir()
            .join("projects")
            .join(encode_ws(&desk_ws))
            .join("sid-1.jsonl");
        assert!(!session.exists(), "session imported before the crash point");
        let (op_id, record) = receive_record(&desk, &repo);
        assert_eq!(record["stage"], "Restored", "{record}");
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
        let before = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        rec_ok(
            &desk,
            desk.root(),
            &[
                "resume",
                &repo,
                "--from",
                &url,
                "--to",
                desk_ws.to_str().unwrap(),
            ],
        );
        assert!(session.is_file(), "session not imported on retry");
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
        let after = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        assert_eq!(after, before, "retry claimed again");
        let (again_id, record) = receive_record(&desk, &repo);
        assert_eq!(again_id, op_id);
        assert_eq!(record["stage"], "Imported", "{record}");
        let text = fs::read_to_string(&session).unwrap();
        assert!(
            text.contains(&desk_ws.to_string_lossy().into_owned()),
            "{text}"
        );
    }

    // An edit landing after the crash but before the retry is
    // preserved at its kept path by the guarded continuation, and
    // the claimed tuple does not move.
    {
        let (laptop, desk, ws, repo, url, op) = recovery_pair();
        rec_json(&laptop, &ws, &["handoff", "--apply", &op]);
        let desk_ws = desk.root().join("ws").join("copy");
        let crashed = rec_run(
            &desk,
            desk.root(),
            &[
                "resume",
                &repo,
                "--from",
                &url,
                "--to",
                desk_ws.to_str().unwrap(),
            ],
            Some("resume.after_claim_before_restore"),
        );
        assert_eq!(crashed.status.signal(), Some(6), "not aborted after claim");
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
        let before = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        fs::write(desk_ws.join("a.txt"), b"tampered after claim\n").unwrap();
        let (op_id, _record) = receive_record(&desk, &repo);
        let output = rec_run(
            &desk,
            desk.root(),
            &[
                "resume",
                &repo,
                "--from",
                &url,
                "--to",
                desk_ws.to_str().unwrap(),
            ],
            None,
        );
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(3), "{stderr}");
        assert!(stderr.contains("kept at"), "{stderr}");
        assert!(
            stderr.contains(&op_id),
            "failure does not name its operation: {stderr}"
        );
        let kept: Vec<_> = fs::read_dir(&desk_ws)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains(".tidepack-kept-"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(fs::read(&kept[0]).unwrap(), b"tampered after claim\n");
        assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");
        let refs = rec_json(&laptop, &ws, &["refs", "store"]);
        let after = refs["refs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "main")
            .unwrap()
            .clone();
        assert_eq!(after, before, "the refused retry moved the ref");
    }

    // Edits made in a restored folder before its imports finished: the
    // old receipt is closed once, then a fresh resume saves the edits on
    // a side ref and completes.
    {
        let (laptop, desk, ws, repo, url, op) = recovery_pair();
        rec_json(&laptop, &ws, &["handoff", "--apply", &op]);
        let desk_ws = desk.root().join("ws").join("copy");
        let to = desk_ws.to_str().unwrap();
        let resume = ["resume", repo.as_str(), "--from", &url, "--to", to];
        let crashed = rec_run(
            &desk,
            desk.root(),
            &resume,
            Some("resume.after_restore_before_import"),
        );
        assert_eq!(crashed.status.signal(), Some(6));
        fs::write(desk_ws.join("a.txt"), b"desk edit\n").unwrap();
        let refused = rec_run(&desk, desk.root(), &resume, None);
        let stderr = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert_eq!(refused.status.code(), Some(3), "{stderr}");
        assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"desk edit\n");
        let (_, record) = receive_record(&desk, &repo);
        assert_eq!(record["stage"], "Aborted", "{record}");
        let again = rec_json(&desk, desk.root(), &resume);
        let saved = again["saved_ref"].as_str().unwrap().to_owned();
        assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");
        let recovered = desk.root().join("ws").join("saved");
        rec_ok(
            &desk,
            &desk_ws,
            &["fork", "saved", &saved, "--to", recovered.to_str().unwrap()],
        );
        assert_eq!(fs::read(recovered.join("a.txt")).unwrap(), b"desk edit\n");
    }

    // Ownership moved on after an interrupted claim, at a remote and in
    // a local receipt: the old receipt refuses once without claiming,
    // and the next resume starts over.
    {
        let (laptop, desk, ws, repo, url, op) = recovery_pair();
        rec_json(&laptop, &ws, &["handoff", "--apply", &op]);
        let desk_ws = desk.root().join("ws").join("copy");
        let to = desk_ws.to_str().unwrap();
        let resume = ["resume", repo.as_str(), "--from", &url, "--to", to];
        let crashed = rec_run(
            &desk,
            desk.root(),
            &resume,
            Some("resume.after_claim_before_restore"),
        );
        assert_eq!(crashed.status.signal(), Some(6));
        rec_ok(&laptop, &ws, &["take", "store", "--force"]);
        fs::write(ws.join("a.txt"), b"two\n").unwrap();
        rec_json(&laptop, &ws, &["handoff", "store"]);
        let before = rec_json(&laptop, &ws, &["refs", "store"]);
        let refused = rec_run(&desk, desk.root(), &resume, None);
        let stderr = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert_eq!(refused.status.code(), Some(3), "{stderr}");
        assert_eq!(rec_json(&laptop, &ws, &["refs", "store"]), before);
        let (_, record) = receive_record(&desk, &repo);
        assert_eq!(record["stage"], "Aborted", "{record}");
        assert_eq!(record["reason"], "remote_moved", "{record}");
        rec_ok(&desk, desk.root(), &resume);
        assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"two\n");
    }
    {
        let (laptop, _desk, ws, repo, _url, _op) = recovery_pair();
        let copy = laptop.root().join("ws").join("copy");
        let resume = ["resume", repo.as_str(), "--to", copy.to_str().unwrap()];
        let crashed = rec_run(
            &laptop,
            laptop.root(),
            &resume,
            Some("resume.after_claim_before_restore"),
        );
        assert_eq!(crashed.status.signal(), Some(6));
        fs::write(ws.join("a.txt"), b"two\n").unwrap();
        rec_ok(&laptop, &ws, &["snap", "-m", "moved on"]);
        let refused = rec_run(&laptop, laptop.root(), &resume, None);
        let stderr = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert_eq!(refused.status.code(), Some(3), "{stderr}");
        let (_, record) = receive_record(&laptop, &repo);
        assert_eq!(record["stage"], "Aborted", "{record}");
        rec_ok(&laptop, laptop.root(), &resume);
        assert_eq!(fs::read(copy.join("a.txt")).unwrap(), b"two\n");
    }

    // A files-only receipt is terminal: the record reaches Imported
    // with sessions skipped instead of stranding at Restored.
    {
        let (laptop, desk, ws, repo, url, op) = recovery_pair();
        rec_json(&laptop, &ws, &["handoff", "--apply", &op]);
        let desk_ws = desk.root().join("ws").join("copy");
        rec_ok(
            &desk,
            desk.root(),
            &[
                "resume",
                &repo,
                "--from",
                &url,
                "--to",
                desk_ws.to_str().unwrap(),
                "--no-sessions",
            ],
        );
        assert_eq!(fs::read(desk_ws.join("a.txt")).unwrap(), b"one\n");
        let session = desk
            .paths()
            .claude_config_dir()
            .join("projects")
            .join(encode_ws(&desk_ws))
            .join("sid-1.jsonl");
        assert!(!session.exists(), "session imported despite --no-sessions");
        let (_id, record) = receive_record(&desk, &repo);
        assert_eq!(record["stage"], "Imported", "{record}");
        assert_eq!(record["reason"], "sessions_skipped", "{record}");
    }

    // A corrupt journal refuses by name and acts on nothing.
    {
        let (laptop, _desk, ws, repo, _url, op) = recovery_pair();
        let path = laptop
            .paths()
            .state_dir()
            .join("operations")
            .join(&repo)
            .join(format!("{op}.json"));
        fs::write(&path, "{").unwrap();
        let output = rec_run(&laptop, &ws, &["operation", "show", &op], None);
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("operations"), "{stderr}");
        assert!(output.stdout.is_empty());
    }
}
