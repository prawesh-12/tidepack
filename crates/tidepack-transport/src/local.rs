//! `LocalRemote`: a remote that is a folder on this machine, opened
//! directly. It follows the same rules as `serve` and holds no key.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, Lease, PackId, RemoteRef, RepoId, StorageSide,
    StoreDirs, StoreError,
};

use crate::error::{Result, SyncError};
use crate::proto::ErrorCode;
use crate::remote::{PROTOCOL, PackPage, Remote, RemoteInfo};

/// A remote rooted at `home`: the repository lives in `home/<repo id>/`,
/// the same layout as a machine's own `TIDEPACK_HOME`, so a machine's
/// store can serve as a remote for others.
#[derive(Debug, Clone)]
pub struct LocalRemote {
    home: PathBuf,
    machine_id: Option<String>,
    session: Arc<Mutex<Session>>,
}

#[derive(Debug, Default)]
struct Session {
    repo_id: Option<RepoId>,
    side: Option<StorageSide>,
}

impl LocalRemote {
    pub fn new(home: impl Into<PathBuf>, machine_id: Option<String>) -> Self {
        Self {
            home: home.into(),
            machine_id,
            session: Arc::default(),
        }
    }

    fn dirs(&self, repo_id: RepoId) -> StoreDirs {
        StoreDirs::at(self.home.join(repo_id.to_string()))
    }

    /// Run `work` on the opened repository, on the blocking pool.
    async fn with<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut StorageSide) -> Result<T, StoreError> + Send + 'static,
    {
        let session = self.session.clone();
        blocking(move || {
            let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
            let side = session.side.as_mut().ok_or_else(|| {
                StoreError::NoStore("no repository open on this remote".to_owned())
            })?;
            work(side)
        })
        .await
    }
}

async fn blocking<T, F>(work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, StoreError> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| SyncError::Task(error.to_string()))?
        .map_err(remote_error)
}

/// What a remote's refusal looks like to the client: a code and a message,
/// as `serve` sends it.
pub fn remote_error(error: StoreError) -> SyncError {
    SyncError::Remote {
        code: ErrorCode::of(&error),
        message: error.to_string(),
    }
}

fn ttl_ms(ttl: Duration) -> u64 {
    u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)
}

#[async_trait::async_trait]
impl Remote for LocalRemote {
    async fn hello(&self, repo_id: RepoId) -> Result<RemoteInfo> {
        let dirs = self.dirs(repo_id);
        let session = self.session.clone();
        let exists = blocking(move || {
            let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(side) = &session.side {
                side.ensure_no_session_leases()?;
            }
            let side = StorageSide::open(dirs, repo_id)?;
            let exists = side.is_some();
            *session = Session {
                repo_id: Some(repo_id),
                side,
            };
            Ok(exists)
        })
        .await?;
        Ok(RemoteInfo {
            protocol: PROTOCOL,
            tool_version: tidepack_store::tool_version(),
            exists,
            machine_id: self.machine_id.clone(),
        })
    }

    async fn init_repo(
        &self,
        repo_id: RepoId,
        sealed_config: Vec<u8>,
        key_files: Vec<KeyFile>,
    ) -> Result<()> {
        let dirs = self.dirs(repo_id);
        let session = self.session.clone();
        blocking(move || {
            let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(said) = session.repo_id.filter(|said| *said != repo_id) {
                return Err(StoreError::RepoMismatch {
                    expected: said,
                    found: repo_id,
                });
            }
            let side = StorageSide::init(dirs, repo_id, &sealed_config, &key_files)?;
            *session = Session {
                repo_id: Some(repo_id),
                side: Some(side),
            };
            Ok(())
        })
        .await
    }

    async fn sealed_config(&self) -> Result<Vec<u8>> {
        self.with(|side| Ok(side.sealed_config().to_vec())).await
    }

    async fn key_files(&self) -> Result<Vec<KeyFile>> {
        self.with(|side| side.key_files()).await
    }

    async fn put_key_file(&self, key_file: KeyFile) -> Result<()> {
        self.with(move |side| side.put_key_file(&key_file)).await
    }

    async fn list_packs(&self, after: Option<PackId>) -> Result<PackPage> {
        self.with(move |side| {
            let (packs, more) = side.list_packs(after)?;
            Ok(PackPage { packs, more })
        })
        .await
    }

    async fn has_packs(&self, ids: &[PackId]) -> Result<Vec<bool>> {
        let ids = ids.to_vec();
        self.with(move |side| side.has_packs(&ids)).await
    }

    async fn put_pack(&self, pack_id: PackId, bytes: Vec<u8>) -> Result<()> {
        self.with(move |side| side.put_pack(pack_id, &mut bytes.as_slice()))
            .await
    }

    async fn get_footers(&self, ids: &[PackId]) -> Result<Vec<(PackId, Vec<u8>)>> {
        let ids = ids.to_vec();
        self.with(move |side| side.footers(&ids)).await
    }

    async fn get_ranges(&self, pack: PackId, ranges: &[(u64, u32)]) -> Result<Vec<Vec<u8>>> {
        let ranges = ranges.to_vec();
        self.with(move |side| side.ranges(&pack, &ranges)).await
    }

    async fn read_ref(&self, hidden: &HiddenRef) -> Result<Option<RemoteRef>> {
        let hidden = *hidden;
        self.with(move |side| side.read_ref(&hidden)).await
    }

    async fn list_refs(&self) -> Result<Vec<RemoteRef>> {
        self.with(|side| side.list_refs()).await
    }

    async fn cas_ref(&self, request: CasRequest) -> Result<CasOutcome> {
        self.with(move |side| side.cas_ref(&request)).await
    }

    async fn acquire_upload_lease(&self, ttl: Duration) -> Result<Lease> {
        self.with(move |side| side.acquire_lease(ttl_ms(ttl))).await
    }

    async fn renew_lease(&self, lease: &Lease, ttl: Duration) -> Result<Lease> {
        let id = lease.id.clone();
        self.with(move |side| side.renew_lease(&id, ttl_ms(ttl)))
            .await
    }

    async fn release_lease(&self, lease: Lease) -> Result<()> {
        self.with(move |side| side.release_lease(&lease.id)).await
    }

    async fn close(&self) -> Result<()> {
        let session = self.session.clone();
        blocking(move || {
            let mut session = session.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(mut side) = session.side.take() {
                side.release_session_leases()?;
            }
            session.repo_id = None;
            Ok(())
        })
        .await
    }

    async fn cleanup_ready(&self) -> Result<()> {
        self.with(|_| Ok(())).await
    }

    async fn gc_mark(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        let ids = pack_ids.to_vec();
        self.with(move |side| side.gc_mark(&ids)).await
    }

    async fn gc_marks(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        let ids = pack_ids.to_vec();
        self.with(move |side| side.gc_marks(&ids)).await
    }

    async fn gc_sweep(
        &self,
        pack_ids: &[PackId],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<(Vec<PackId>, Vec<(PackId, String)>)> {
        let ids = pack_ids.to_vec();
        let refs = *expected_refs;
        self.with(move |side| side.gc_sweep(&ids, grace_ms, &refs))
            .await
    }

    async fn gc_delete_repo(
        &self,
        expected_packs: &[u8; 32],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        let packs = *expected_packs;
        let refs = *expected_refs;
        // The session's side is dropped with the repository; the next
        // call reopens (and finds nothing).
        let session = self.session.clone();
        blocking(move || {
            let mut session = session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let side = session.side.take().ok_or_else(|| {
                tidepack_store::StoreError::NoStore("no repository open on this remote".to_owned())
            })?;
            side.drop_repo(&packs, grace_ms, &refs)
        })
        .await
    }
}
