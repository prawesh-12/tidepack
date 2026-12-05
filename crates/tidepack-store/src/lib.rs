#![forbid(unsafe_code)]

//! The store: repository keys and sealed encryption, pack files, the
//! `meta.db` index and the single writer that commits snapshots.

pub mod config;
pub mod crypto;
pub mod db;
pub mod dirs;
pub mod error;
pub mod keys;
pub mod lock;
pub mod pack;
pub mod refs;
pub mod store;
pub mod writer;

pub use config::RepoConfig;
pub use crypto::{
    CryptoError, OpenedObject, RepoCrypto, harden_process, open_footer, open_object, open_record,
    padme, seal_footer, seal_object, seal_record,
};
pub use db::{CheckoutRow, MetaDb, ObjectLocation, RepoMeta, SnapshotRow, StatRow};
pub use dirs::StoreDirs;
pub use error::{Result, StoreError};
pub use keys::{
    KeyError, MasterKey, RecoveryKey, RepoId, RepoIdError, RepoKeys, check_user_passphrase,
    generate_passphrase, load_or_create_identity, unlock, unlock_master, write_key_file,
};
pub use lock::StoreLock;
pub use pack::{
    PACK_TARGET, PackEntry, PackId, PackReader, PackReport, PackShape, PackWriter, SealedPack,
    check_pack_structure, verify_pack_file,
};
pub use refs::RefState;
pub use store::{InitParams, Store};
pub use writer::{CommitOutcome, CommitRequest, RefUpdate, StoredEntry, WriteOptions, WriteTxn};
