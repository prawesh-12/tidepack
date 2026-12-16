//! Live-layout classification: each kind of root `.git` entry on disk.

use std::fs;
use std::os::unix::fs::symlink;

use tidepack_restore::{GitLayout, live_layout};
use tidepack_testkit::TestEnv;

#[test]
fn live_layout_table() {
    let env = TestEnv::new();
    let root = env.workspace("shop-api");

    // No `.git` at all.
    assert_eq!(live_layout(&root).unwrap(), GitLayout::NoGit);

    // An ordinary `.git` directory is self-contained.
    let git_dir = root.join(".git");
    fs::create_dir(&git_dir).unwrap();
    assert_eq!(live_layout(&root).unwrap(), GitLayout::Standalone);

    // A `commondir` inside it means the metadata is shared.
    fs::write(git_dir.join("commondir"), b"../shared\n").unwrap();
    assert_eq!(live_layout(&root).unwrap(), GitLayout::SharedCommonDir);
    fs::remove_file(git_dir.join("commondir")).unwrap();

    // A regular file is a gitfile however valid its target looks.
    fs::remove_dir(&git_dir).unwrap();
    fs::write(&git_dir, b"gitdir: /elsewhere/.git/worktrees/shop-api\n").unwrap();
    assert_eq!(live_layout(&root).unwrap(), GitLayout::GitFile);

    // A symlink is refused without being followed.
    fs::remove_file(&git_dir).unwrap();
    symlink("/elsewhere", &git_dir).unwrap();
    assert_eq!(live_layout(&root).unwrap(), GitLayout::Unsupported);

    // A missing root is an error, not a plain folder.
    assert!(live_layout(&root.join("not-there")).is_err());
}
