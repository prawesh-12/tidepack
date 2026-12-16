#![forbid(unsafe_code)]

//! The store: repository keys and sealed encryption, pack files, the
//! `meta.db` index and the single writer that commits snapshots.

pub mod config;
pub mod crypto;
pub mod db;
pub mod dirs;
pub mod error;
pub mod failpoint;
pub mod gc;
pub mod keys;
pub mod lock;
pub mod pack;
pub mod rebuild;
pub mod refs;
pub mod remotes;
pub mod storage;
pub mod store;
pub mod verify;
pub mod writer;

pub use config::RepoConfig;
pub use crypto::{
    CryptoError, OpenedObject, RepoCrypto, harden_process, open_footer, open_object, open_record,
    padme, seal_footer, seal_object, seal_record,
};
pub use db::{CheckoutRow, LeaseRow, MetaDb, ObjectLocation, RepoMeta, SnapshotRow, StatRow};
pub use dirs::StoreDirs;
pub use error::{Result, StoreError};
pub use failpoint::{FAILPOINTS, failpoint};
pub use gc::{
    GcOptions, GcReport, PackGcStat, RetentionPolicy, mark_live, pack_stats, prune_retention,
    retention_keep, run_gc,
};
pub use keys::{
    KeyError, MasterKey, PreparedKeyFile, RecoveryKey, RepoId, RepoIdError, RepoKeys,
    check_user_passphrase, generate_passphrase, load_or_create_identity, publish_prepared_key_file,
    unlock, unlock_master, write_key_file,
};
pub use lock::StoreLock;
pub use pack::{
    PACK_TARGET, PackEntry, PackId, PackReader, PackReport, PackShape, PackWriter, SealedPack,
    UploadPack, check_pack_structure, open_remote_footer, open_verified, verify_pack_file,
};
pub use rebuild::{RebuildReport, RefsSource, rebuild_index};
pub use refs::{
    Ownership, RefState, hidden_ref_name, open_ref_record, open_ref_record_body, seal_ref_record,
};
pub use remotes::{IndexedPack, SeenRef};
pub use storage::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, Lease, OwnerChange, PackInfo, RemoteRef,
    StorageSide,
};
pub use store::{InitParams, Store, tool_version};
pub use verify::{Problem, VerifyOptions, VerifyReport, verify};
pub use writer::{
    CommitOutcome, CommitRequest, MetaChange, RefUpdate, StoredEntry, WriteOptions, WriteTxn,
};
