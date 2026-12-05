use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use rand::{Rng, RngExt};

/// Apply `count` random changes to the tree rooted at `dir`, the way an agent
/// editing a workspace would. Never follows symlinks and never touches the
/// root itself.
pub fn mutate(dir: &Path, rng: &mut impl Rng, count: usize) -> io::Result<()> {
    for _ in 0..count {
        apply_one(dir, rng)?;
    }
    Ok(())
}

#[derive(Default)]
struct Entries {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    all: Vec<PathBuf>,
}

impl Entries {
    fn random_file(&self, rng: &mut impl Rng) -> Option<&PathBuf> {
        if self.files.is_empty() {
            None
        } else {
            Some(&self.files[rng.random_range(0..self.files.len())])
        }
    }

    fn random_dir(&self, rng: &mut impl Rng) -> Option<&PathBuf> {
        if self.dirs.is_empty() {
            None
        } else {
            Some(&self.dirs[rng.random_range(0..self.dirs.len())])
        }
    }
}

fn collect_entries(root: &Path) -> io::Result<Entries> {
    let mut entries = Entries::default();
    collect_into(root, &mut entries)?;
    entries.files.sort();
    entries.dirs.sort();
    entries.all.sort();
    Ok(entries)
}

fn collect_into(dir: &Path, entries: &mut Entries) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        entries.all.push(path.clone());
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            entries.dirs.push(path.clone());
            collect_into(&path, entries)?;
        } else if metadata.is_file() {
            entries.files.push(path);
        }
    }
    Ok(())
}

fn apply_one(root: &Path, rng: &mut impl Rng) -> io::Result<()> {
    let entries = collect_entries(root)?;
    match rng.random_range(0..12) {
        0 => modify_bytes(&entries, rng),
        1 => append_bytes(&entries, rng),
        2 => truncate_file(&entries, rng),
        3 => delete_file(root, &entries, rng),
        4 => add_file(root, rng),
        5 => toggle_executable(&entries, rng),
        6 => rename_entry(root, &entries, rng),
        7 => file_to_dir(&entries, rng),
        8 => dir_to_file(&entries, rng),
        9 => file_to_symlink(&entries, rng),
        10 => delete_dir(&entries, rng),
        _ => create_deep_chain(root, rng),
    }
}

fn modify_bytes(entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = entries.random_file(rng) else {
        return Ok(());
    };
    let mut bytes = fs::read(path)?;
    if bytes.is_empty() {
        bytes.push(rng.random::<u8>());
    } else {
        let index = rng.random_range(0..bytes.len());
        bytes[index] ^= 0xff;
    }
    fs::write(path, bytes)
}

fn append_bytes(entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = entries.random_file(rng) else {
        return Ok(());
    };
    let extra: Vec<u8> = (0..rng.random_range(1..=32))
        .map(|_| rng.random::<u8>())
        .collect();
    let mut file = OpenOptions::new().append(true).open(path)?;
    file.write_all(&extra)
}

fn truncate_file(entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = entries.random_file(rng) else {
        return Ok(());
    };
    let file = OpenOptions::new().write(true).open(path)?;
    if file.metadata()?.len() == 0 {
        drop(file);
        fs::write(path, b"no longer empty")?;
    } else {
        file.set_len(0)?;
    }
    Ok(())
}

fn delete_file(root: &Path, entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    if let Some(path) = entries.random_file(rng) {
        fs::remove_file(path)
    } else {
        add_file(root, rng)
    }
}

fn add_file(root: &Path, rng: &mut impl Rng) -> io::Result<()> {
    let path = unique_path(root, "added", rng);
    let bytes: Vec<u8> = (0..rng.random_range(0..=128))
        .map(|_| rng.random::<u8>())
        .collect();
    fs::write(path, bytes)
}

fn toggle_executable(entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = entries.random_file(rng) else {
        return Ok(());
    };
    let metadata = fs::metadata(path)?;
    let mode = metadata.permissions().mode() & 0o777;
    let new_mode = if mode & 0o111 == 0 {
        mode | 0o755 & !0o022
    } else {
        mode & !0o111
    };
    fs::set_permissions(path, fs::Permissions::from_mode(new_mode))
}

fn rename_entry(root: &Path, entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = random_entry(entries, rng) else {
        return Ok(());
    };
    let target = unique_path(root, "renamed", rng);
    fs::rename(path, target)
}

fn file_to_dir(entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = entries.random_file(rng) else {
        return Ok(());
    };
    fs::remove_file(path)?;
    fs::create_dir(path)
}

fn dir_to_file(entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = entries.random_dir(rng) else {
        return Ok(());
    };
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    fs::remove_dir_all(path)?;
    fs::write(path, b"was a folder")?;
    Ok(())
}

fn file_to_symlink(entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = entries.random_file(rng) else {
        return Ok(());
    };
    fs::remove_file(path)?;
    let targets = [b"target".as_slice(), b"missing".as_slice(), b"/".as_slice()];
    symlink(
        std::ffi::OsStr::from_bytes(targets[rng.random_range(0..targets.len())]),
        path,
    )
}

fn delete_dir(entries: &Entries, rng: &mut impl Rng) -> io::Result<()> {
    let Some(path) = entries.random_dir(rng) else {
        return Ok(());
    };
    make_writable(path)?;
    fs::remove_dir_all(path)
}

fn make_writable(dir: &Path) -> io::Result<()> {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            make_writable(&entry.path())?;
        }
    }
    Ok(())
}

fn create_deep_chain(root: &Path, rng: &mut impl Rng) -> io::Result<()> {
    let mut dir = root.join(format!("deep-{}", rng.random_range(0..1_000)));
    fs::create_dir_all(&dir)?;
    for _ in 0..rng.random_range(2..=5) {
        dir = dir.join(format!("level-{}", rng.random_range(0..1_000)));
        fs::create_dir_all(&dir)?;
    }
    fs::write(dir.join("leaf.txt"), b"deep")
}

fn random_entry<'a>(entries: &'a Entries, rng: &mut impl Rng) -> Option<&'a PathBuf> {
    if entries.all.is_empty() {
        None
    } else {
        Some(&entries.all[rng.random_range(0..entries.all.len())])
    }
}

fn unique_path(root: &Path, prefix: &str, rng: &mut impl Rng) -> PathBuf {
    loop {
        let path = root.join(format!("{prefix}-{}", rng.random_range(0..1_000_000)));
        if !path.exists() {
            return path;
        }
    }
}
