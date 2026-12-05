use std::fs;
use std::path::Path;
use std::process::Command;

use tidepack_testkit::{TestEnv, read_tree};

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
