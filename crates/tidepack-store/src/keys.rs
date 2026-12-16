use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use age::secrecy::{ExposeSecret, SecretBox, SecretString};
use data_encoding::BASE32_NOPAD;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tidepack_chunk::{ChunkKeyError, ChunkKeys};
use tidepack_core::{IdKey, IdVersion};
use zeroize::{Zeroize, Zeroizing};

const OBJECT_KEY_CONTEXT: &str = "tidepack 2026-11-30 object encryption v1";
const FOOTER_KEY_CONTEXT: &str = "tidepack 2026-11-30 pack footer encryption v1";
const RECORD_KEY_CONTEXT: &str = "tidepack 2026-11-30 record encryption v1";
const ID_KEY_CONTEXT: &str = "tidepack 2026-11-30 object id v1";
const NAME_KEY_CONTEXT: &str = "tidepack 2026-11-30 ref name v1";
const CHUNK_POLY_CONTEXT: &str = "tidepack 2026-11-30 chunker polynomial v1";
const CHUNK_AES_CONTEXT: &str = "tidepack 2026-11-30 chunker block cipher v1";

const IDENTITY_FILE: &str = "identity.txt";
const IDENTITY_MODE: u32 = 0o600;
const CONFIG_DIR_MODE: u32 = 0o700;
const MIN_PASSPHRASE_CHARS: usize = 16;

/// A stable, non-secret identifier for one repository: 16 bytes, 32 hex chars.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoId([u8; 16]);

impl RepoId {
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// 16 bytes from the OS RNG.
    pub fn generate() -> Result<Self, KeyError> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|error| KeyError::Random(error.to_string()))?;
        Ok(Self(bytes))
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RepoId({self})")
    }
}

impl FromStr for RepoId {
    type Err = RepoIdError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 32 {
            return Err(RepoIdError::WrongLength(text.len()));
        }
        let mut bytes = [0u8; 16];
        hex::decode_to_slice(text, &mut bytes).map_err(|_| RepoIdError::NotHex)?;
        Ok(Self(bytes))
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RepoIdError {
    #[error("repository id must be 32 hex characters, got {0}")]
    WrongLength(usize),
    #[error("repository id contains a non-hex character")]
    NotHex,
}

/// The repository master key. Only the OS RNG creates it and only key files
/// carry it; everything else is derived from it.
pub struct MasterKey {
    bytes: SecretBox<[u8; 32]>,
    version: IdVersion,
}

impl MasterKey {
    pub fn generate() -> Result<Self, KeyError> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| KeyError::Random(error.to_string()))?;
        Ok(Self::from_bytes(bytes, IdVersion::KindV2))
    }

    pub fn from_bytes(bytes: [u8; 32], version: IdVersion) -> Self {
        Self {
            bytes: SecretBox::new(Box::new(bytes)),
            version,
        }
    }

    pub fn expose(&self) -> &[u8; 32] {
        self.bytes.expose_secret()
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MasterKey(<redacted>)")
    }
}

/// Every key a working repository needs, derived once from the master key.
pub struct RepoKeys {
    object_key: SecretBox<[u8; 32]>,
    footer_key: SecretBox<[u8; 32]>,
    record_key: SecretBox<[u8; 32]>,
    name_key: SecretBox<[u8; 32]>,
    id_key: IdKey,
    chunk_keys: ChunkKeys,
}

impl RepoKeys {
    /// Derive each working key with an independent context string. Changing a
    /// context string changes the format.
    pub fn derive(master: &MasterKey) -> Result<Self, KeyError> {
        let derive =
            |context: &str| SecretBox::new(Box::new(blake3::derive_key(context, master.expose())));

        let poly_bytes = blake3::derive_key(CHUNK_POLY_CONTEXT, master.expose());
        let mut poly = u128::from_le_bytes(poly_bytes[..16].try_into().unwrap_or([0; 16]));
        poly %= tidepack_chunk::field::P;
        if poly == 0 {
            poly = 1;
        }
        let chunk_keys =
            ChunkKeys::from_parts(poly, blake3::derive_key(CHUNK_AES_CONTEXT, master.expose()))?;

        Ok(Self {
            object_key: derive(OBJECT_KEY_CONTEXT),
            footer_key: derive(FOOTER_KEY_CONTEXT),
            record_key: derive(RECORD_KEY_CONTEXT),
            name_key: derive(NAME_KEY_CONTEXT),
            id_key: IdKey::from_bytes(
                blake3::derive_key(ID_KEY_CONTEXT, master.expose()),
                master.version,
            ),
            chunk_keys,
        })
    }

    pub fn object_key(&self) -> &[u8; 32] {
        self.object_key.expose_secret()
    }

    pub fn footer_key(&self) -> &[u8; 32] {
        self.footer_key.expose_secret()
    }

    pub fn record_key(&self) -> &[u8; 32] {
        self.record_key.expose_secret()
    }

    pub fn name_key(&self) -> &[u8; 32] {
        self.name_key.expose_secret()
    }

    pub fn id_key(&self) -> &IdKey {
        &self.id_key
    }

    pub fn chunk_keys(&self) -> &ChunkKeys {
        &self.chunk_keys
    }
}

impl fmt::Debug for RepoKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RepoKeys(<redacted>)")
    }
}

#[derive(Serialize, Deserialize)]
struct KeyFile {
    v: u8,
    repo_id: String,
    master_key: String,
}

impl Drop for KeyFile {
    fn drop(&mut self) {
        self.master_key.zeroize();
    }
}

/// Write one age-encrypted key file wrapping `master` for each recipient.
/// Returns the path of the new file.
pub fn write_key_file(
    keys_dir: &Path,
    repo_id: RepoId,
    master: &MasterKey,
    recipients: &[&dyn age::Recipient],
) -> Result<PathBuf, KeyError> {
    let prepared = prepare_key_file(keys_dir, repo_id, master, recipients)?;
    publish_prepared_key_file(keys_dir, &prepared)
}

/// A key wrap prepared privately but not yet published: encrypted to
/// its recipient and staged under a non-`.age` name until the caller
/// durably binds its exact identity (`name`, full content `digest`)
/// and publishes it. A crash in between leaves only the staged file,
/// which no inventory reads and no adoption logic guesses at.
#[derive(Debug, Clone)]
pub struct PreparedKeyFile {
    pub name: String,
    pub digest: String,
    pub staged: PathBuf,
}

/// Encrypt a wrap for `recipients` and stage it (exclusive create,
/// synced file and directory) without publishing it.
pub fn prepare_key_file(
    keys_dir: &Path,
    repo_id: RepoId,
    master: &MasterKey,
    recipients: &[&dyn age::Recipient],
) -> Result<PreparedKeyFile, KeyError> {
    let key_file = KeyFile {
        v: master.version as u8,
        repo_id: repo_id.to_string(),
        master_key: hex::encode(master.expose()),
    };
    let plaintext = Zeroizing::new(serde_json::to_vec(&key_file)?);

    let encryptor = age::Encryptor::with_recipients(recipients.iter().copied())
        .map_err(|error| KeyError::Age(error.to_string()))?;
    let mut stored = Vec::new();
    let mut writer = encryptor
        .wrap_output(&mut stored)
        .map_err(|error| KeyError::Age(error.to_string()))?;
    writer
        .write_all(&plaintext)
        .map_err(|error| KeyError::Age(error.to_string()))?;
    writer
        .finish()
        .map_err(|error| KeyError::Age(error.to_string()))?;

    let digest = hex::encode(blake3::hash(&stored).as_bytes());
    let name = format!("{}.age", &digest[..16]);
    fs::create_dir_all(keys_dir)?;
    set_mode(keys_dir, CONFIG_DIR_MODE)?;
    for attempt in 0..16u32 {
        let staged = keys_dir.join(format!(
            ".{name}.pending-{digest_suffix}-{attempt}",
            digest_suffix = &digest[16..24]
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(IDENTITY_MODE)
            .open(&staged)
        {
            Ok(mut file) => {
                file.write_all(&stored)?;
                file.sync_all()?;
                drop(file);
                File::open(keys_dir)?.sync_all()?;
                return Ok(PreparedKeyFile {
                    name,
                    digest,
                    staged,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(KeyError::Corrupt(
        "could not stage a prepared key file uniquely",
    ))
}

/// Publish a prepared wrap by linking it to its final name without
/// overwriting anything: a final file with the same digest is adopted
/// (that exact wrap already landed), a different one is refused.
pub fn publish_prepared_key_file(
    keys_dir: &Path,
    prepared: &PreparedKeyFile,
) -> Result<PathBuf, KeyError> {
    let staged_bytes = fs::read(&prepared.staged)?;
    let digest = hex::encode(blake3::hash(&staged_bytes).as_bytes());
    if digest != prepared.digest || prepared.name != format!("{}.age", &digest[..16]) {
        return Err(KeyError::Corrupt(
            "prepared key file changed before publication",
        ));
    }
    let dest = keys_dir.join(&prepared.name);
    match fs::symlink_metadata(&dest) {
        Ok(_) => {
            let existing = fs::read(&dest)?;
            if hex::encode(blake3::hash(&existing).as_bytes()) != prepared.digest {
                return Err(KeyError::Corrupt(
                    "a different key file already has the prepared name",
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match fs::hard_link(&prepared.staged, &dest) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let existing = fs::read(&dest)?;
                    if hex::encode(blake3::hash(&existing).as_bytes()) != prepared.digest {
                        return Err(KeyError::Corrupt(
                            "a different key file already has the prepared name",
                        ));
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    }
    let _ = fs::remove_file(&prepared.staged);
    File::open(keys_dir)?.sync_all()?;
    Ok(dest)
}

/// Try every key file in `keys_dir` with every identity. The first file that
/// decrypts and names `repo_id` wins.
pub fn unlock(
    keys_dir: &Path,
    repo_id: RepoId,
    identities: &[Box<dyn age::Identity>],
) -> Result<RepoKeys, KeyError> {
    RepoKeys::derive(&unlock_master(keys_dir, repo_id, identities)?)
}

/// Like [`unlock`], but returns the master key itself, to wrap it for a
/// new recipient.
pub fn unlock_master(
    keys_dir: &Path,
    repo_id: RepoId,
    identities: &[Box<dyn age::Identity>],
) -> Result<MasterKey, KeyError> {
    let entries = match fs::read_dir(keys_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(KeyError::NoKeyFiles(keys_dir.to_path_buf()));
        }
        Err(error) => return Err(error.into()),
    };

    let mut tried = 0usize;
    let mut saw_key_file = false;
    let mut decrypted_other_repo = false;

    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("age") {
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            // A different process can remove one of several wraps while a reader opens them.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        saw_key_file = true;
        tried += 1;
        let decryptor = match age::Decryptor::new(bytes.as_slice()) {
            Ok(decryptor) => decryptor,
            Err(_) => continue,
        };
        let reader = match decryptor.decrypt(identities.iter().map(|identity| &**identity)) {
            Ok(reader) => reader,
            Err(_) => continue,
        };
        let mut plaintext = Zeroizing::new(Vec::new());
        let mut reader = reader;
        reader.read_to_end(&mut plaintext)?;
        let file = match serde_json::from_slice::<KeyFile>(&plaintext) {
            Ok(file) => file,
            Err(_) => continue,
        };

        let found: RepoId = file
            .repo_id
            .parse()
            .map_err(|_| KeyError::Corrupt("key file has an invalid repository id"))?;
        if found != repo_id {
            decrypted_other_repo = true;
            continue;
        }
        let version = match file.v {
            1 => IdVersion::PlaintextV1,
            2 => IdVersion::KindV2,
            _ => {
                return Err(KeyError::Corrupt(
                    "unsupported key file version; update Tidepack",
                ));
            }
        };
        let mut master_bytes = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(file.master_key.as_bytes(), master_bytes.as_mut())
            .map_err(|_| KeyError::Corrupt("key file has an invalid master key"))?;
        return Ok(MasterKey::from_bytes(*master_bytes, version));
    }

    if !saw_key_file {
        return Err(KeyError::NoKeyFiles(keys_dir.to_path_buf()));
    }
    if decrypted_other_repo {
        return Err(KeyError::RepoIdMismatch { expected: repo_id });
    }
    Err(KeyError::NoMatchingIdentity {
        tried,
        keys_dir: keys_dir.to_path_buf(),
    })
}

/// A generated recovery passphrase and its scrypt recipient.
pub struct RecoveryKey {
    phrase: SecretString,
}

impl RecoveryKey {
    pub fn generate() -> Result<Self, KeyError> {
        Ok(Self {
            phrase: generate_passphrase()?,
        })
    }

    /// The 52-character key, in groups of four, shown once to the user.
    pub fn phrase(&self) -> &str {
        self.phrase.expose_secret()
    }

    pub fn recipient(&self) -> age::scrypt::Recipient {
        age::scrypt::Recipient::new(self.phrase.clone())
    }

    pub fn identity(&self) -> age::scrypt::Identity {
        age::scrypt::Identity::new(self.phrase.clone())
    }
}

/// A generated passphrase for `key add --passphrase`.
pub fn generate_passphrase() -> Result<SecretString, KeyError> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(bytes.as_mut()).map_err(|error| KeyError::Random(error.to_string()))?;
    let mut encoded = Zeroizing::new(BASE32_NOPAD.encode(bytes.as_ref()));
    encoded.make_ascii_lowercase();
    let mut grouped = Zeroizing::new(String::with_capacity(64));
    for (index, ch) in encoded.char_indices() {
        if index != 0 && index % 4 == 0 {
            grouped.push('-');
        }
        grouped.push(ch);
    }
    Ok(SecretString::from(grouped.as_str()))
}

/// A user-supplied passphrase must be long enough to survive guessing.
pub fn check_user_passphrase(passphrase: &str) -> Result<(), KeyError> {
    if passphrase.chars().count() < MIN_PASSPHRASE_CHARS {
        return Err(KeyError::PassphraseTooShort);
    }
    Ok(())
}

/// Read an existing native identity without creating files or directories.
pub fn load_identity(config_dir: &Path) -> Result<age::pq::Identity, KeyError> {
    read_private_text(&config_dir.join(IDENTITY_FILE))?
        .trim()
        .parse::<age::pq::Identity>()
        .map_err(|_| KeyError::Corrupt("identity file is not an age secret key"))
}

/// Load the machine's age identity, creating `identity.txt` on first use.
pub fn load_or_create_identity(config_dir: &Path) -> Result<age::pq::Identity, KeyError> {
    match load_identity(config_dir) {
        Err(KeyError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(identity) => {
            // The process that published this file may still be syncing its directory.
            File::open(config_dir)?.sync_all()?;
            return Ok(identity);
        }
        Err(error) => return Err(error),
    }
    create_config_dir(config_dir)?;
    let identity = age::pq::Identity::generate();
    let mut file = tempfile::NamedTempFile::new_in(config_dir)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(IDENTITY_MODE))?;
    writeln!(file, "{}", identity.to_string().expose_secret())?;
    file.as_file().sync_all()?;
    let installed = match file.persist_noclobber(config_dir.join(IDENTITY_FILE)) {
        Ok(_) => identity,
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            load_identity(config_dir)?
        }
        Err(error) => return Err(error.error.into()),
    };
    File::open(config_dir)?.sync_all()?;
    Ok(installed)
}

fn create_config_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() || path.as_os_str().is_empty() {
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    create_config_dir(parent)?;
    crate::dirs::create_private_dir(path)?;
    File::open(parent)?.sync_all()
}

/// Open an enrolled recovery key or passphrase from a private, single-line file.
pub fn load_passphrase_identity(path: &Path) -> Result<age::scrypt::Identity, KeyError> {
    let text = read_private_text(path)?;
    let phrase = text
        .strip_suffix('\n')
        .unwrap_or(&text)
        .trim_end_matches('\r');
    if phrase.is_empty() || phrase.contains('\n') {
        return Err(KeyError::Corrupt(
            "expected one nonempty line in the unlock file",
        ));
    }
    Ok(age::scrypt::Identity::new(SecretString::from(phrase)))
}

fn read_private_text(path: &Path) -> Result<Zeroizing<String>, KeyError> {
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
                KeyError::IdentitySymlink {
                    path: path.to_path_buf(),
                }
            } else {
                KeyError::Io(error)
            }
        })?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(KeyError::Corrupt(
            "expected a regular file for secret input",
        ));
    }
    check_identity_metadata(path, &meta)?;
    let mut text = Zeroizing::new(String::new());
    file.read_to_string(&mut text)?;
    Ok(text)
}

fn check_identity_metadata(path: &Path, metadata: &fs::Metadata) -> Result<(), KeyError> {
    let mode = metadata.mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(KeyError::IdentityLooseMode {
            path: path.to_path_buf(),
            mode,
        });
    }
    if metadata.uid() != rustix::process::getuid().as_raw() {
        return Err(KeyError::IdentityWrongOwner {
            path: path.to_path_buf(),
        });
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[derive(Debug, Error)]
pub enum KeyError {
    #[error("no key files in {}", .0.display())]
    NoKeyFiles(PathBuf),
    #[error(
        "no key file in {} matched the available identities (tried {tried}); the identity file may be missing",
        keys_dir.display()
    )]
    NoMatchingIdentity { tried: usize, keys_dir: PathBuf },
    #[error("the key file belongs to a different repository (expected {expected})")]
    RepoIdMismatch { expected: RepoId },
    #[error("key material is corrupt: {0}")]
    Corrupt(&'static str),
    #[error("identity file {} is a symlink; move the real file there instead", path.display())]
    IdentitySymlink { path: PathBuf },
    #[error(
        "identity file {} has mode {mode:o}; run `chmod 600 {}`",
        path.display(),
        path.display()
    )]
    IdentityLooseMode { path: PathBuf, mode: u32 },
    #[error("identity file {} is not owned by you", path.display())]
    IdentityWrongOwner { path: PathBuf },
    #[error("a user passphrase needs at least 16 characters")]
    PassphraseTooShort,
    #[error("OS random number generator: {0}")]
    Random(String),
    #[error("age: {0}")]
    Age(String),
    #[error("chunk key: {0}")]
    Chunk(#[from] ChunkKeyError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] io::Error),
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::os::unix::fs::symlink;

    use super::*;
    use tidepack_chunk::{ChunkParams, chunk_reader};

    fn master() -> MasterKey {
        MasterKey::from_bytes([0x11; 32], tidepack_core::IdVersion::KindV2)
    }

    fn repo() -> RepoId {
        RepoId::from_bytes([0x22; 16])
    }

    fn assert_same(left: &RepoKeys, right: &RepoKeys) {
        assert_eq!(left.object_key(), right.object_key());
        assert_eq!(left.footer_key(), right.footer_key());
        assert_eq!(left.record_key(), right.record_key());
        assert_eq!(left.name_key(), right.name_key());
        assert_eq!(
            left.id_key().for_chunk(b"probe"),
            right.id_key().for_chunk(b"probe")
        );
    }

    fn pattern(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut bytes = Vec::with_capacity(len);
        while bytes.len() < len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            bytes.extend_from_slice(&state.to_le_bytes());
        }
        bytes.truncate(len);
        bytes
    }

    #[test]
    fn derive_is_stable() {
        let keys = RepoKeys::derive(&master()).unwrap();
        let probe = keys.id_key().for_chunk(b"tidepack derive probe");

        let data = pattern(2 * 1024 * 1024);
        let params = ChunkParams::default();
        let mut offset = 0usize;
        let mut boundaries = Vec::new();
        for chunk in chunk_reader(
            Cursor::new(&data),
            data.len() as u64,
            &params,
            keys.chunk_keys(),
            keys.id_key(),
        ) {
            let chunk = chunk.unwrap();
            boundaries.push(format!("{offset}:{}", chunk.data.len()));
            offset += chunk.data.len();
        }

        let text = format!(
            "object {}\nfooter {}\nrecord {}\nname {}\nid {}\nchunks\n{}\n",
            hex::encode(keys.object_key()),
            hex::encode(keys.footer_key()),
            hex::encode(keys.record_key()),
            hex::encode(keys.name_key()),
            probe,
            boundaries.join("\n"),
        );
        insta::assert_snapshot!("derive_is_stable", text);
    }

    #[expect(
        deprecated,
        reason = "legacy X25519 identities must stay constructible to prove old key files still read"
    )]
    fn old_x25519_identity() -> age::x25519::Identity {
        age::x25519::Identity::generate()
    }

    #[test]
    fn keyfile_roundtrip_table() {
        let expected = RepoKeys::derive(&master()).unwrap();

        // All three wraps independently open the same repository, including
        // the original X25519 wrap after adding PQ and scrypt recipients.
        let dir = tempfile::tempdir().unwrap();
        let legacy = old_x25519_identity();
        write_key_file(dir.path(), repo(), &master(), &[&legacy.to_public()]).unwrap();
        let pq = age::pq::Identity::generate();
        write_key_file(dir.path(), repo(), &master(), &[&pq.to_public()]).unwrap();
        let phrase = generate_passphrase().unwrap();
        let mut recipient = age::scrypt::Recipient::new(phrase.clone());
        recipient.set_work_factor(10);
        write_key_file(dir.path(), repo(), &master(), &[&recipient]).unwrap();

        let identities: [Box<dyn age::Identity>; 3] = [
            Box::new(legacy),
            Box::new(pq),
            Box::new(age::scrypt::Identity::new(phrase)),
        ];
        for identity in identities {
            let opened = unlock(dir.path(), repo(), &[identity]).unwrap();
            assert_same(&opened, &expected);
        }
    }

    #[test]
    fn recovery_key_unlocks() {
        let dir = tempfile::tempdir().unwrap();
        let recovery = RecoveryKey::generate().unwrap();
        assert_eq!(recovery.phrase().len(), 52 + 12);
        let recipient = recovery.recipient();
        write_key_file(dir.path(), repo(), &master(), &[&recipient]).unwrap();
        let opened = unlock(dir.path(), repo(), &[Box::new(recovery.identity())]).unwrap();
        assert_same(&opened, &RepoKeys::derive(&master()).unwrap());
    }

    #[test]
    fn keyfile_wrong_identity_fails() {
        let dir = tempfile::tempdir().unwrap();
        let identity = age::pq::Identity::generate();
        write_key_file(dir.path(), repo(), &master(), &[&identity.to_public()]).unwrap();

        let wrong = age::pq::Identity::generate();
        match unlock(dir.path(), repo(), &[Box::new(wrong)]) {
            Err(KeyError::NoMatchingIdentity { tried, .. }) => assert_eq!(tried, 1),
            other => panic!("expected NoMatchingIdentity, got {other:?}"),
        }
    }

    #[test]
    fn keyfile_repo_id_checked() {
        let dir = tempfile::tempdir().unwrap();
        let identity = age::pq::Identity::generate();
        write_key_file(dir.path(), repo(), &master(), &[&identity.to_public()]).unwrap();
        let other_repo = RepoId::from_bytes([0x99; 16]);
        match unlock(dir.path(), other_repo, &[Box::new(identity)]) {
            Err(KeyError::RepoIdMismatch { .. }) => {}
            other => panic!("expected RepoIdMismatch, got {other:?}"),
        }
    }

    #[test]
    fn identity_created_0600() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let start = std::sync::Barrier::new(8);
        let recipients = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        load_or_create_identity(&config)
                            .unwrap()
                            .to_public()
                            .to_string()
                    })
                })
                .collect();
            readers
                .into_iter()
                .map(|r| r.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(fs::metadata(&config).unwrap().mode() & 0o777, 0o700);
        let path = config.join(IDENTITY_FILE);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

        let again = load_or_create_identity(&config).unwrap();
        let recipient = again.to_public().to_string();
        assert!(recipients.iter().all(|r| r == &recipient));
    }

    #[test]
    fn identity_rejects_loose_mode() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        load_or_create_identity(&config).unwrap();
        let path = config.join(IDENTITY_FILE);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        match load_or_create_identity(&config) {
            Err(KeyError::IdentityLooseMode { mode, .. }) => assert_eq!(mode, 0o644),
            _ => panic!("expected IdentityLooseMode"),
        }
    }

    #[test]
    fn identity_rejects_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        fs::create_dir_all(&config).unwrap();
        let real = dir.path().join("real-identity.txt");
        let identity = age::pq::Identity::generate();
        fs::write(&real, identity.to_string().expose_secret()).unwrap();
        symlink(&real, config.join(IDENTITY_FILE)).unwrap();
        assert!(matches!(
            load_or_create_identity(&config),
            Err(KeyError::IdentitySymlink { .. })
        ));
    }

    #[test]
    fn user_passphrase_too_short_refused() {
        assert!(matches!(
            check_user_passphrase("fifteen chars!!"),
            Err(KeyError::PassphraseTooShort)
        ));
        assert!(check_user_passphrase("sixteen chars!!!").is_ok());
        let generated = generate_passphrase().unwrap();
        assert!(generated.expose_secret().len() >= MIN_PASSPHRASE_CHARS);
    }
}
