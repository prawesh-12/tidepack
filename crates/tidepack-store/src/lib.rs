#![forbid(unsafe_code)]

//! Repository keys and the authenticated encryption envelope for every stored
//! object, pack footer and metadata record.

pub mod crypto;
pub mod keys;

pub use crypto::{
    CryptoError, OpenedObject, harden_process, open_footer, open_object, open_record, padme,
    seal_footer, seal_object, seal_record,
};
pub use keys::{
    KeyError, MasterKey, RecoveryKey, RepoId, RepoIdError, RepoKeys, check_user_passphrase,
    generate_passphrase, load_or_create_identity, unlock, write_key_file,
};
