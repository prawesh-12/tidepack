use tidepack_testkit::TestEnv;

#[test]
fn testenv_isolates_paths() {
    let env = TestEnv::new();
    let root = env.root();
    let paths = env.paths();

    for (name, path) in [
        ("home", paths.home()),
        ("config", paths.config_dir()),
        ("state", paths.state_dir()),
        ("claude", paths.claude_config_dir()),
        ("codex", paths.codex_home()),
    ] {
        assert!(
            path.starts_with(root),
            "{name} path {} escaped {}",
            path.display(),
            root.display()
        );
    }

    let workspace = env.workspace("demo");
    assert!(workspace.starts_with(root));
    assert!(workspace.is_dir());
}
