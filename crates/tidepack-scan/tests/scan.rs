#![expect(
    clippy::unwrap_used,
    reason = "test fixtures may panic when the filesystem setup fails"
)]

use std::collections::HashMap;
use std::fs::{self, File, FileTimes};
use std::io::{Read, Write};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tidepack_scan::{
    Consistency, EntryKind, ExcludeReason, FileStat, Matchers, ReadOutcome, ScanRules, ScanWarning,
    cache_reusable, read_stable, scan, settle,
};
use tidepack_store::StatRow;

fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

/// The files and symlinks a scan captured, as strings.
fn captured(root: &Path, rules: &ScanRules) -> Vec<String> {
    scan(root, rules)
        .unwrap()
        .entries
        .into_iter()
        .filter(|entry| entry.kind != EntryKind::Dir)
        .map(|entry| String::from_utf8(entry.path).unwrap())
        .collect()
}

fn includes(globs: &[&str]) -> ScanRules {
    ScanRules {
        include_ignored: globs.iter().map(|glob| (*glob).to_owned()).collect(),
        ..ScanRules::default()
    }
}

#[test]
fn default_excludes_table() {
    let matchers = Matchers::new(&ScanRules::default()).unwrap();
    let rows: &[(&str, bool)] = &[
        (".env", true),
        ("app/.env", true),
        (".env.local", true),
        (".env.production", true),
        (".env.example", false),
        ("app/.env.sample", false),
        (".env.template", false),
        ("certs/server.pem", true),
        ("server.key", true),
        ("keystore.p12", true),
        ("cert.pfx", true),
        ("id_rsa", true),
        ("home/.ssh/id_rsa.pub", true),
        ("id_ed25519", true),
        ("id_ecdsa_sk", true),
        ("id_dsa", true),
        (".netrc", true),
        (".pgpass", true),
        ("src/main.rs.tidepack-tmp-1a2b", true),
        ("src/keyboard.rs", false),
        ("environment.md", false),
        ("README.md", false),
        ("src/key.rs", false),
    ];
    for (path, excluded) in rows {
        assert_eq!(
            matchers.excluded(path.as_bytes()).is_some(),
            *excluded,
            "{path}"
        );
    }
}

#[test]
fn respects_gitignore() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".gitignore", "*.log\nbuild/\n");
    write(root, "src/main.rs", "fn main() {}");
    write(root, "debug.log", "x");
    write(root, "build/out.o", "x");
    assert_eq!(
        captured(root, &ScanRules::default()),
        [".gitignore", "src/main.rs"]
    );
}

#[test]
fn nested_gitignore() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "web/.gitignore", "dist/\n");
    write(root, "web/dist/app.js", "x");
    write(root, "web/src/app.ts", "x");
    write(
        root,
        "dist/keep.js",
        "nested rules apply only below their folder",
    );
    assert_eq!(
        captured(root, &ScanRules::default()),
        ["dist/keep.js", "web/.gitignore", "web/src/app.ts"]
    );
}

/// Run inside a child process whose `HOME` holds a global gitignore.
const GLOBAL_CHILD: &str = "TIDEPACK_TEST_GLOBAL_GITIGNORE_ROOT";

#[test]
fn ignores_global_gitignore() {
    if let Some(root) = std::env::var_os(GLOBAL_CHILD) {
        // Child: the global ignore file says `*.rs`; it must have no effect.
        let files = captured(Path::new(&root), &ScanRules::default());
        assert_eq!(files, ["main.rs"]);
        return;
    }
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    write(home.path(), ".config/git/ignore", "*.rs\n");
    write(home.path(), "global-ignore", "*.rs\n");
    write(
        home.path(),
        ".gitconfig",
        &format!(
            "[core]\n\texcludesFile = {}\n",
            home.path().join("global-ignore").display()
        ),
    );
    write(work.path(), "main.rs", "x");
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "ignores_global_gitignore", "--nocapture"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env(GLOBAL_CHILD, work.path())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "the child's scan honoured the global gitignore"
    );
}

#[test]
fn includes_dot_git() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    // A .gitignore rule that would also match inside .git/ must not.
    write(root, ".gitignore", "logs/\n*.lock\n");
    write(root, ".git/HEAD", "ref: refs/heads/main\n");
    write(root, ".git/logs/HEAD", "x");
    write(root, ".git/index.lock", "x");
    write(root, ".git/objects/ab/cdef", "x");
    write(root, "logs/app.txt", "ignored outside .git");
    assert_eq!(
        captured(root, &ScanRules::default()),
        [
            ".git/HEAD",
            ".git/index.lock",
            ".git/logs/HEAD",
            ".git/objects/ab/cdef",
            ".gitignore"
        ]
    );
}

#[test]
fn tidepackignore_works() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".tidepackignore", "*.bin\n");
    write(root, "data.bin", "x");
    write(root, "data.txt", "x");
    assert_eq!(
        captured(root, &ScanRules::default()),
        [".tidepackignore", "data.txt"]
    );
}

#[test]
fn forced_include_node_modules_at_any_depth() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".gitignore", "node_modules/\n*.tgz\n");
    write(root, "node_modules/react/index.js", "x");
    // A .gitignore inside a forced include is not applied either.
    write(root, "node_modules/react/.gitignore", "*.js\n");
    write(root, "node_modules/react/pkg.tgz", "x");
    write(root, "apps/web/node_modules/vite/bin.js", "x");
    write(root, "apps/web/src/main.ts", "x");
    let files = captured(root, &includes(&["node_modules"]));
    assert_eq!(
        files,
        [
            ".gitignore",
            "apps/web/node_modules/vite/bin.js",
            "apps/web/src/main.ts",
            "node_modules/react/.gitignore",
            "node_modules/react/index.js",
            "node_modules/react/pkg.tgz",
        ]
    );
    // Without the include, git's rules win.
    assert_eq!(
        captured(root, &ScanRules::default()),
        [".gitignore", "apps/web/src/main.ts"]
    );
}

#[test]
fn forced_include_under_ignored_parent_keeps_parents() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".gitignore", "vendor/\n");
    write(root, "vendor/cache/target/a.o", "x");
    let result = scan(root, &includes(&["target"])).unwrap();
    let paths: Vec<_> = result
        .entries
        .iter()
        .map(|entry| {
            (
                String::from_utf8_lossy(&entry.path).into_owned(),
                entry.kind,
            )
        })
        .collect();
    for parent in ["vendor", "vendor/cache", "vendor/cache/target"] {
        assert!(
            paths.contains(&(parent.to_owned(), EntryKind::Dir)),
            "{parent} missing from {paths:?}"
        );
    }
}

#[test]
fn exclude_beats_forced_include() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".gitignore", "node_modules/\n");
    write(root, "node_modules/pkg/index.js", "x");
    write(root, "node_modules/.env", "SECRET=1");
    write(root, ".git/config", "x");
    write(root, ".git/id_rsa", "planted");
    write(root, "node_modules/pkg/fixtures/big.bin", "x");
    let rules = ScanRules {
        include_ignored: vec!["node_modules".to_owned()],
        exclude_paths: vec!["node_modules/pkg/fixtures".to_owned()],
        ..ScanRules::default()
    };
    assert_eq!(
        captured(root, &rules),
        [".git/config", ".gitignore", "node_modules/pkg/index.js"]
    );
}

#[test]
fn excluded_paths_carry_reasons() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, ".gitignore", "*.log\n");
    write(root, ".env", "SECRET=1");
    write(root, "debug.log", "x");
    write(root, "big/data.bin", "x");
    write(root, "kept.txt", "x");
    let rules = ScanRules {
        exclude_paths: vec!["big".to_owned()],
        report_ignored: true,
        ..ScanRules::default()
    };
    let excluded: Vec<(String, ExcludeReason)> = scan(root, &rules)
        .unwrap()
        .excluded
        .into_iter()
        .map(|item| (String::from_utf8(item.path).unwrap(), item.reason))
        .collect();
    assert_eq!(
        excluded,
        [
            (".env".to_owned(), ExcludeReason::Default(".env".to_owned())),
            ("big".to_owned(), ExcludeReason::Config("big".to_owned())),
            ("debug.log".to_owned(), ExcludeReason::IgnoreFile),
        ]
    );
}

#[test]
fn skips_fifo_and_socket_with_warning() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    write(root, "plain.txt", "x");
    // mkfifo(1) instead of rustix::fs::mknodat, which does not exist
    // on macOS (the scan test suite must compile there too).
    let status = std::process::Command::new("mkfifo")
        .arg(root.join("pipe"))
        .status()
        .unwrap();
    assert!(status.success());
    let _socket = std::os::unix::net::UnixListener::bind(root.join("sock")).unwrap();
    let result = scan(root, &ScanRules::default()).unwrap();
    let paths: Vec<&[u8]> = result
        .entries
        .iter()
        .map(|entry| entry.path.as_slice())
        .collect();
    assert_eq!(paths, [b"plain.txt".as_slice()]);
    assert_eq!(
        result.warnings,
        [
            ScanWarning::Special {
                path: b"pipe".to_vec(),
                kind: "FIFO"
            },
            ScanWarning::Special {
                path: b"sock".to_vec(),
                kind: "socket"
            },
        ]
    );
}

#[test]
fn records_symlink_not_target() {
    let dir = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let root = dir.path();
    write(outside.path(), "secret/data.txt", "outside the workspace");
    symlink(outside.path().join("secret"), root.join("linked")).unwrap();
    symlink("missing-target", root.join("dangling")).unwrap();
    let result = scan(root, &ScanRules::default()).unwrap();
    let entries: Vec<_> = result
        .entries
        .iter()
        .map(|entry| (entry.path.clone(), entry.kind, entry.symlink_target.clone()))
        .collect();
    assert_eq!(
        entries,
        [
            (
                b"dangling".to_vec(),
                EntryKind::Symlink,
                Some(b"missing-target".to_vec())
            ),
            (
                b"linked".to_vec(),
                EntryKind::Symlink,
                Some(
                    outside
                        .path()
                        .join("secret")
                        .into_os_string()
                        .into_encoded_bytes()
                )
            ),
        ]
    );
}

fn row_for(path: &Path, cached_at_ns: i64) -> StatRow {
    let stat = FileStat::from_metadata(&fs::symlink_metadata(path).unwrap());
    StatRow {
        checkout: b"/w".to_vec(),
        path: b"f".to_vec(),
        size: stat.size,
        mtime_ns: stat.mtime_ns,
        ctime_ns: stat.ctime_ns,
        ino: stat.ino,
        dev: stat.dev,
        perm: stat.perm,
        chunks: Vec::new(),
        cached_at_ns,
    }
}

fn stat_of(path: &Path) -> FileStat {
    FileStat::from_metadata(&fs::symlink_metadata(path).unwrap())
}

#[test]
fn stat_cache_rule() {
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("f");
    fs::write(&file, "aaaa").unwrap();
    let mtime = fs::metadata(&file).unwrap().modified().unwrap();
    let mtime_ns = stat_of(&file).mtime_ns;

    // old_entry_is_trusted: cached a full second after the last change.
    let old = row_for(&file, mtime_ns + 1_000_000_000);
    assert!(
        cache_reusable(&old, &stat_of(&file)),
        "old_entry_is_trusted"
    );

    // racy_entry_is_rehashed: cached in the same instant as the write, then
    // rewritten with the same size and the mtime put back.
    let racy = row_for(&file, mtime_ns);
    assert!(
        !cache_reusable(&racy, &stat_of(&file)),
        "racy_entry_is_rehashed (as cached)"
    );
    let mut handle = fs::OpenOptions::new().write(true).open(&file).unwrap();
    handle.write_all(b"bbbb").unwrap();
    handle
        .set_times(FileTimes::new().set_modified(mtime))
        .unwrap();
    drop(handle);
    let changed = stat_of(&file);
    assert_eq!((changed.size, changed.mtime_ns), (racy.size, racy.mtime_ns));
    assert!(
        !cache_reusable(&racy, &changed),
        "racy_entry_is_rehashed (after edit)"
    );

    // inode_change_invalidates: replaced by rename, same size and mtime.
    let fresh = row_for(&file, stat_of(&file).mtime_ns + 5_000_000_000);
    let replacement = dir.path().join("g");
    fs::write(&replacement, "cccc").unwrap();
    File::options()
        .write(true)
        .open(&replacement)
        .unwrap()
        .set_times(FileTimes::new().set_modified(mtime))
        .unwrap();
    fs::rename(&replacement, &file).unwrap();
    let renamed = stat_of(&file);
    assert_eq!(
        (renamed.size, renamed.mtime_ns),
        (fresh.size, fresh.mtime_ns)
    );
    assert!(
        !cache_reusable(&fresh, &renamed),
        "inode_change_invalidates"
    );
}

#[test]
fn read_stable_detects_concurrent_append() {
    const LINE: &[u8] = b"0123456789abcdef\n";
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("log");

    // Rows: on which read attempts (0-based) another writer appends a line
    // while the file is half read, and what read_stable must return.
    let rows: &[(&str, &[usize], Option<usize>)] = &[
        ("quiet file is read once", &[], Some(100)),
        ("append during the first read is retried", &[0], Some(101)),
        ("appends during two reads are retried", &[0, 1], Some(102)),
        ("appends during every read are unstable", &[0, 1, 2], None),
    ];
    for (row, append_on, expect_lines) in rows {
        fs::write(&path, LINE.repeat(100)).unwrap();
        let walked = stat_of(&path);
        let mut attempt = 0;
        let outcome = read_stable(
            dir.path(),
            b"log",
            &walked,
            |file, _| -> std::io::Result<Vec<u8>> {
                let mut out = vec![0u8; LINE.len() * 50];
                file.read_exact(&mut out)?;
                if append_on.contains(&attempt) {
                    let mut other = fs::OpenOptions::new().append(true).open(&path)?;
                    other.write_all(LINE)?;
                    // Let the clock tick, so the append also moves the mtime.
                    thread::sleep(Duration::from_millis(5));
                }
                attempt += 1;
                file.read_to_end(&mut out)?;
                Ok(out)
            },
        )
        .unwrap();
        match (outcome, expect_lines) {
            (ReadOutcome::Read { value, stat }, Some(lines)) => {
                assert_eq!(value, LINE.repeat(*lines), "{row}");
                assert_eq!(
                    stat.size,
                    value.len() as u64,
                    "{row}: stat of what was read"
                );
            }
            (ReadOutcome::Unstable, None) => {}
            (other, _) => panic!("{row}: got {other:?}"),
        }
    }
}

#[test]
fn double_scan_settles() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "a.txt", "a");
    write(dir.path(), "src/b.rs", "b");
    let mut recorded = scan(dir.path(), &ScanRules::default()).unwrap().entries;
    let result = settle(dir.path(), &ScanRules::default(), &mut recorded, |_, _| {
        panic!("nothing changed, nothing to re-read")
    })
    .unwrap();
    assert_eq!(result, Consistency::Settled { rounds: 1 });
}

#[test]
fn double_scan_marks_fuzzy() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "steady.txt", "s");
    write(dir.path(), "busy.log", "");
    let mut recorded = scan(dir.path(), &ScanRules::default()).unwrap().entries;

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (stop, path) = (stop.clone(), dir.path().join("busy.log"));
        thread::spawn(move || {
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            while !stop.load(Ordering::Relaxed) {
                file.write_all(b"x").unwrap();
                thread::sleep(Duration::from_millis(2));
            }
        })
    };
    thread::sleep(Duration::from_millis(20));
    let mut rounds_reprocessed = 0;
    let result = settle(
        dir.path(),
        &ScanRules::default(),
        &mut recorded,
        |changed, _| {
            rounds_reprocessed += 1;
            // Re-reading takes time; the writer keeps going meanwhile.
            thread::sleep(Duration::from_millis(20));
            Ok(changed.to_vec())
        },
    )
    .unwrap();
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();

    assert_eq!(
        result,
        Consistency::Fuzzy {
            changing: vec![b"busy.log".to_vec()]
        }
    );
    assert_eq!(
        rounds_reprocessed, 2,
        "three walks, two re-reads in between"
    );
}

#[test]
#[ignore = "creates and scans 100,000 files"]
fn rescan_100k_unchanged_files_fast() {
    let dir = TempDir::new().unwrap();
    for folder in 0..1_000 {
        let path = dir.path().join(format!("d{folder:04}"));
        fs::create_dir(&path).unwrap();
        for file in 0..100 {
            fs::write(path.join(format!("f{file:03}.txt")), b"x").unwrap();
        }
    }
    // Let every file age past the racy margin before it is cached.
    thread::sleep(Duration::from_millis(1_100));
    let first = scan(dir.path(), &ScanRules::default()).unwrap();
    let cache: HashMap<Vec<u8>, StatRow> = first
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .map(|entry| {
            let stat = entry.stat;
            let row = StatRow {
                checkout: b"/w".to_vec(),
                path: entry.path.clone(),
                size: stat.size,
                mtime_ns: stat.mtime_ns,
                ctime_ns: stat.ctime_ns,
                ino: stat.ino,
                dev: stat.dev,
                perm: stat.perm,
                chunks: Vec::new(),
                cached_at_ns: first.started_at_ns,
            };
            (entry.path.clone(), row)
        })
        .collect();
    assert_eq!(cache.len(), 100_000);

    let started = Instant::now();
    let second = scan(dir.path(), &ScanRules::default()).unwrap();
    let reusable = second
        .entries
        .iter()
        .filter(|entry| {
            cache
                .get(&entry.path)
                .is_some_and(|row| cache_reusable(row, &entry.stat))
        })
        .count();
    let elapsed = started.elapsed();
    eprintln!("rescan of 100,000 unchanged files: {elapsed:?}");
    assert_eq!(reusable, 100_000);
    assert!(elapsed < Duration::from_millis(1_500), "took {elapsed:?}");
}

#[test]
fn tracked_files_stay_in_scope_under_git_ignores() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(root)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["init", "-q"]);
    for name in ["build/keep", "gone/old", "other/skip", "build/local.key"] {
        write(root, name, "fixture");
    }
    git(&["add", "."]);
    fs::remove_file(root.join("gone/old")).unwrap();
    write(root, ".gitignore", "build/\ngone/\nother/\n");
    write(root, ".tidepackignore", "other/skip\n");
    write(root, "gone/untracked", "fixture");
    let entries: Vec<_> = scan(root, &ScanRules::default())
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.path)
        .collect();
    for name in ["build", "build/keep"] {
        assert!(entries.iter().any(|path| path == name.as_bytes()), "{name}");
    }
    for name in [
        "other",
        "gone",
        "gone/untracked",
        "other/skip",
        "build/local.key",
    ] {
        assert!(
            !entries.iter().any(|path| path == name.as_bytes()),
            "{name}"
        );
    }
}
