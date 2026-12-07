//! The `Remote` trait: a dumb, untrusted storage interface. A remote holds
//! encrypted packs, sealed ref records and upload leases; it never sees an
//! object id, an object boundary, a ref name or a file size.

use std::time::Duration;

use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, Lease, PackId, PackInfo, RemoteRef, RepoId,
};

use crate::error::Result;

/// The protocol version this build speaks.
pub const PROTOCOL: u32 = 1;

/// What `hello` learns about a remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteInfo {
    pub protocol: u32,
    /// The remote's tidepack version, when it runs one.
    pub tool_version: String,
    /// Whether the remote holds this repository already.
    pub exists: bool,
    /// The serving machine's id; `None` for object storage.
    pub machine_id: Option<String>,
}

/// One page of `list_packs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackPage {
    /// Sorted by id, all after the `after` asked for.
    pub packs: Vec<PackInfo>,
    /// More packs follow the last one.
    pub more: bool,
}

#[async_trait::async_trait]
pub trait Remote: Send + Sync {
    /// Start a session for `repo_id`. Every other call needs it first.
    async fn hello(&self, repo_id: RepoId) -> Result<RemoteInfo>;
    /// Create the repository; only if the remote has none.
    async fn init_repo(
        &self,
        repo_id: RepoId,
        sealed_config: Vec<u8>,
        key_files: Vec<KeyFile>,
    ) -> Result<()>;
    async fn sealed_config(&self) -> Result<Vec<u8>>;
    async fn key_files(&self) -> Result<Vec<KeyFile>>;
    /// Create-only.
    async fn put_key_file(&self, key_file: KeyFile) -> Result<()>;
    async fn list_packs(&self, after: Option<PackId>) -> Result<PackPage>;
    async fn has_packs(&self, ids: &[PackId]) -> Result<Vec<bool>>;
    /// Idempotent. The remote checks the hash and the pack's shape only.
    async fn put_pack(&self, pack_id: PackId, bytes: Vec<u8>) -> Result<()>;
    /// `header (8) || sealed footer` per pack.
    async fn get_footers(&self, ids: &[PackId]) -> Result<Vec<(PackId, Vec<u8>)>>;
    /// Stored bytes at each `(offset, len)` of one pack.
    async fn get_ranges(&self, pack: PackId, ranges: &[(u64, u32)]) -> Result<Vec<Vec<u8>>>;
    async fn read_ref(&self, hidden: &HiddenRef) -> Result<Option<RemoteRef>>;
    async fn list_refs(&self) -> Result<Vec<RemoteRef>>;
    async fn cas_ref(&self, request: CasRequest) -> Result<CasOutcome>;
    async fn acquire_upload_lease(&self, ttl: Duration) -> Result<Lease>;
    async fn renew_lease(&self, lease: &Lease, ttl: Duration) -> Result<Lease>;
    async fn release_lease(&self, lease: Lease) -> Result<()>;

    /// Probe before a cleanup that can mutate repository storage.
    async fn cleanup_ready(&self) -> Result<()> {
        Err(crate::error::SyncError::Remote {
            code: crate::proto::ErrorCode::ProtocolMismatch,
            message: "upgrade the serving tidepack to use coordinated cleanup".into(),
        })
    }

    /// Include every registered pack when checking the scope of repository retirement.
    async fn teardown_inventory(&self) -> Result<std::collections::BTreeMap<PackId, PackInfo>> {
        crate::index::list_all_packs(self).await
    }
    /// Observe the ref set for teardown, including when the old key is unavailable.
    async fn cleanup_refs(&self) -> Result<[u8; 32]> {
        Ok(tidepack_store::storage::ref_set_digest(
            &self.list_refs().await?,
        ))
    }

    /// Mark packs for garbage collection at the remote's own clock.
    /// Returns (pack, marked_ms) for the packs recorded.
    async fn gc_mark(&self, _pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        Err(crate::error::SyncError::corrupt(
            "this remote does not support garbage collection",
        ))
    }

    /// The marks already recorded for these packs (read-only; marks
    /// nothing).
    async fn gc_marks(&self, _pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        Err(crate::error::SyncError::corrupt(
            "this remote does not support garbage collection",
        ))
    }

    /// Delete marked packs whose grace has passed and that no older
    /// upload lease protects. Returns (deleted, kept with reason).
    async fn gc_sweep(
        &self,
        _pack_ids: &[PackId],
        _grace_ms: u64,
        _expected_refs: &[u8; 32],
    ) -> Result<(Vec<PackId>, Vec<(PackId, String)>)> {
        Err(crate::error::SyncError::corrupt(
            "this remote does not support garbage collection",
        ))
    }

    /// Retire the observed repository only when all packs and writers permit it.
    async fn gc_delete_repo(
        &self,
        _expected_packs: &[u8; 32],
        _grace_ms: u64,
        _expected_refs: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        Err(crate::error::SyncError::corrupt(
            "this remote does not support deleting a repository",
        ))
    }
    /// End the session cleanly. A remote that is dropped ends it too,
    /// less politely.
    async fn close(&self) -> Result<()> {
        Ok(())
    }
}
