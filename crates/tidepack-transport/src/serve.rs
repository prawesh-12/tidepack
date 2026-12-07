//! `tidepack serve`: the remote end of a connection, on a blocking byte
//! stream. It runs the remote-side rules on the storage half of a store and
//! never holds a key. The client is untrusted too: every path is built from
//! the root and ids it has checked, and every limit is checked before
//! anything is allocated or touched.

use std::io::{Read, Write};
use std::path::PathBuf;

use thiserror::Error;
use tidepack_store::storage::{
    GcSweepOutcome, MAX_IDS, MAX_SMALL_BLOB, pack_set_digest, ref_set_digest,
};
use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, PackId, RepoId, StorageSide, StoreDirs, StoreError,
};

use crate::frame::{Frame, FrameError, MAX_BODY, read_frame, write_frame};
use crate::proto::{
    ErrorCode, OkReply, RemoteRefJson, Reply, Request, bitmap, decode_blobs, decode_ids,
    encode_blobs, encode_footers, pack_row,
};
use crate::remote::PROTOCOL;

/// Key files an `init_repo` may carry.
const MAX_KEY_FILES: usize = 1024;

#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// The store root: each repository is `<root>/<repo id>/`.
    pub root: PathBuf,
    /// Refuse every write.
    pub read_only: bool,
    /// This machine's id, told to clients in `hello_ok`.
    pub machine_id: Option<String>,
}

#[derive(Debug, Error)]
pub enum ServeError {
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// The client broke the protocol; it was told so and the connection
    /// closed.
    #[error("the client broke the protocol: {0}")]
    Protocol(String),
}

/// Serve one connection until the client says `bye` or closes the stream.
/// Upload leases this connection took are released on the way out.
pub fn serve(
    input: &mut impl Read,
    output: &mut impl Write,
    options: &ServeOptions,
) -> Result<(), ServeError> {
    let mut session = Session {
        options,
        repo_id: None,
        protocol_ok: true,
        side: None,
        last_rid: None,
        legacy: LegacyCleanup::None,
    };
    let result = session.run(input, output);
    session.release_leases();
    result
}

/// Why a request was refused.
struct Refusal {
    code: ErrorCode,
    message: String,
}

impl Refusal {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Protocol, message)
    }
}

impl From<StoreError> for Refusal {
    fn from(error: StoreError) -> Self {
        Self::new(ErrorCode::of(&error), error.to_string())
    }
}

type Handled = Result<(Reply, Vec<u8>), Refusal>;

#[derive(Clone, Copy)]
enum LegacyCleanup {
    None,
    RefListing([u8; 32]),
    PackListing {
        refs: [u8; 32],
        teardown: Option<([u8; 32], u64)>,
    },
}

struct Session<'a> {
    options: &'a ServeOptions,
    repo_id: Option<RepoId>,
    protocol_ok: bool,
    side: Option<StorageSide>,
    last_rid: Option<u64>,
    legacy: LegacyCleanup,
}

impl Session<'_> {
    fn run(&mut self, input: &mut impl Read, output: &mut impl Write) -> Result<(), ServeError> {
        loop {
            let frame = match read_frame(input) {
                Ok(Some(frame)) => frame,
                Ok(None) => return Ok(()),
                Err(FrameError::Io(error)) => return Err(FrameError::Io(error).into()),
                Err(error) => return refuse_and_close(output, 0, error.to_string()),
            };
            let (rid, request) = match frame.message::<Request>() {
                Ok(message) => message,
                Err(error) => {
                    let rid = frame.fields().map_or(0, |(rid, _)| rid);
                    return refuse_and_close(output, rid, error.to_string());
                }
            };
            if self.last_rid.is_some_and(|last| rid <= last) {
                return refuse_and_close(output, rid, "request ids must increase".to_owned());
            }
            self.last_rid = Some(rid);
            if matches!(request, Request::Bye {}) {
                return Ok(());
            }
            let (reply, body) = match self.handle(request, frame.body) {
                Ok(reply) => reply,
                Err(refusal) if refusal.code == ErrorCode::Protocol => {
                    return refuse_and_close(output, rid, refusal.message);
                }
                Err(refusal) => refused(refusal),
            };
            let frame = Frame::new(rid, &reply, body).or_else(|error| {
                Frame::new(
                    rid,
                    &Reply::Err {
                        code: ErrorCode::Limit,
                        message: error.to_string(),
                    },
                    Vec::new(),
                )
            })?;
            write_frame(output, &frame)?;
        }
    }

    fn handle(&mut self, request: Request, body: Vec<u8>) -> Handled {
        let no_body = |body: &[u8]| {
            if body.is_empty() {
                Ok(())
            } else {
                Err(Refusal::protocol("this message takes no body"))
            }
        };
        match request {
            Request::Hello {
                protocol, repo_id, ..
            } => {
                no_body(&body)?;
                self.hello(protocol, &repo_id)
            }
            Request::InitRepo { repo_id } => {
                self.writable()?;
                self.init_repo(&repo_id, &body)
            }
            Request::SealedConfig {} => {
                no_body(&body)?;
                let config = self.side()?.sealed_config().to_vec();
                Ok(ok_body(encode_blobs([config.as_slice()])))
            }
            Request::KeyFiles {} => {
                no_body(&body)?;
                let files = self.side()?.key_files()?;
                Ok(ok_body(encode_blobs(
                    files.iter().map(|file| file.bytes.as_slice()),
                )))
            }
            Request::PutKeyFile {} => {
                self.writable()?;
                if body.len() > MAX_SMALL_BLOB {
                    return Err(Refusal::new(ErrorCode::Limit, "key file is over 64 KiB"));
                }
                self.side()?.put_key_file(&KeyFile::from_bytes(body))?;
                Ok(ok())
            }
            Request::ListPacks { after } => {
                no_body(&body)?;
                let after = after.as_deref().map(parse_pack_id).transpose()?;
                if after.is_none() && !matches!(self.legacy, LegacyCleanup::RefListing(_)) {
                    self.legacy = LegacyCleanup::PackListing {
                        refs: ref_set_digest(&self.side()?.list_refs()?),
                        teardown: None,
                    };
                }
                let (packs, more) = self.side()?.list_packs(after)?;
                Ok((
                    Reply::Ok(OkReply {
                        packs: Some(packs.iter().map(pack_row).collect()),
                        more: Some(more),
                        ..OkReply::default()
                    }),
                    Vec::new(),
                ))
            }
            Request::HasPacks { count } => {
                let ids = decode_ids(&body, count).map_err(Refusal::protocol)?;
                let flags = self.side()?.has_packs(&ids)?;
                Ok(ok_body(bitmap(&flags)))
            }
            Request::PutPack { pack_id } => {
                self.writable()?;
                let id = parse_pack_id(&pack_id)?;
                self.side()?.put_pack(id, &mut body.as_slice())?;
                Ok(ok())
            }
            Request::GetFooters { count } => {
                let ids = decode_ids(&body, count).map_err(Refusal::protocol)?;
                let footers = self.side()?.footers(&ids)?;
                let total: u64 = footers.iter().map(|(_, blob)| 36 + blob.len() as u64).sum();
                if total > MAX_BODY {
                    return Err(Refusal::new(
                        ErrorCode::Limit,
                        "those footers are over 64 MiB; ask for fewer",
                    ));
                }
                Ok(ok_body(encode_footers(&footers)))
            }
            Request::GetRanges { pack_id, ranges } => {
                no_body(&body)?;
                let id = parse_pack_id(&pack_id)?;
                let parts = self.side()?.ranges(&id, &ranges)?;
                Ok(ok_body(parts.concat()))
            }
            Request::ReadRef { hidden } => {
                no_body(&body)?;
                let hidden = parse_hidden(&hidden)?;
                let found = self.side()?.read_ref(&hidden)?;
                Ok((
                    Reply::Ok(OkReply {
                        found: found.as_ref().map(RemoteRefJson::from),
                        ..OkReply::default()
                    }),
                    Vec::new(),
                ))
            }
            Request::ListRefs {} => {
                no_body(&body)?;
                let refs = self.side()?.list_refs()?;
                self.legacy = LegacyCleanup::RefListing(ref_set_digest(&refs));
                Ok((
                    Reply::Ok(OkReply {
                        refs: Some(refs.iter().map(RemoteRefJson::from).collect()),
                        ..OkReply::default()
                    }),
                    Vec::new(),
                ))
            }
            Request::CasRef {
                hidden,
                expect_version,
                machine,
                fence,
                expect_new_fence,
                owner_change,
                force,
            } => {
                self.writable()?;
                if machine.len() > 64 {
                    return Err(Refusal::new(ErrorCode::Limit, "machine id is too long"));
                }
                let request = CasRequest {
                    hidden: parse_hidden(&hidden)?,
                    expect_version,
                    machine,
                    fence,
                    new_sealed: body,
                    expect_new_fence,
                    owner_change: owner_change.map(Into::into),
                    force,
                };
                Ok(match self.side()?.cas_ref(&request)? {
                    CasOutcome::Ok { version, fence } => {
                        (Reply::CasOk { version, fence }, Vec::new())
                    }
                    CasOutcome::Conflict { current } => (
                        Reply::CasConflict {
                            current: current.as_ref().map(RemoteRefJson::from),
                        },
                        Vec::new(),
                    ),
                    CasOutcome::Fenced { current } => (
                        Reply::CasFenced {
                            current: RemoteRefJson::from(&current),
                        },
                        Vec::new(),
                    ),
                })
            }
            Request::LeaseAcquire { ttl_ms } => {
                no_body(&body)?;
                self.writable()?;
                let lease = self.side()?.acquire_lease(ttl_ms)?;
                Ok(lease_reply(lease.id, lease.expires_ms))
            }
            Request::LeaseRenew { lease_id, ttl_ms } => {
                no_body(&body)?;
                self.writable()?;
                let lease = self.side()?.renew_lease(&lease_id, ttl_ms)?;
                Ok(lease_reply(lease.id, lease.expires_ms))
            }
            Request::LeaseRelease { lease_id } => {
                no_body(&body)?;
                self.writable()?;
                self.side()?.release_lease(&lease_id)?;
                Ok(ok())
            }
            Request::GcMarks { pack_ids } => {
                no_body(&body)?;
                let ids = cleanup_ids(&pack_ids)?;
                let marks = self.side()?.gc_marks(&ids)?;
                Ok((
                    Reply::Ok(OkReply {
                        gc_marks: Some(
                            marks
                                .iter()
                                .map(|(pack, marked)| (pack.to_string(), *marked))
                                .collect(),
                        ),
                        ..OkReply::default()
                    }),
                    Vec::new(),
                ))
            }
            Request::GcMark { pack_ids } => {
                no_body(&body)?;
                self.writable()?;
                let ids = cleanup_ids(&pack_ids)?;
                let marks = self.side()?.gc_mark(&ids)?;
                Ok((
                    Reply::Ok(OkReply {
                        gc_marks: Some(
                            marks
                                .iter()
                                .map(|(pack, marked)| (pack.to_string(), *marked))
                                .collect(),
                        ),
                        ..OkReply::default()
                    }),
                    Vec::new(),
                ))
            }
            Request::CleanupReady {} => {
                no_body(&body)?;
                self.side()?;
                Ok(ok())
            }
            Request::GcSweepChecked {
                pack_ids,
                grace_ms,
                refs,
            } => {
                no_body(&body)?;
                self.writable()?;
                let ids = cleanup_ids(&pack_ids)?;
                let refs = parse_digest(&refs)?;
                let result = self.side()?.gc_sweep(&ids, grace_ms, &refs)?;
                Ok(sweep_reply(result))
            }
            Request::GcDeleteChecked {
                packs,
                grace_ms,
                refs,
            } => {
                no_body(&body)?;
                self.writable()?;
                let (_, kept) =
                    self.retire(parse_digest(&packs)?, grace_ms, parse_digest(&refs)?)?;
                Ok((
                    Reply::Ok(OkReply {
                        gc_kept: Some(
                            kept.into_iter()
                                .take(1)
                                .map(|(p, r)| (p.to_string(), r))
                                .collect(),
                        ),
                        ..OkReply::default()
                    }),
                    Vec::new(),
                ))
            }
            Request::GcSweep { pack_ids, grace_ms } => {
                no_body(&body)?;
                self.writable()?;
                let ids = cleanup_ids(&pack_ids)?;
                match self.legacy {
                    LegacyCleanup::RefListing(refs) => {
                        let result = self.side()?.gc_sweep(&ids, grace_ms, &refs)?;
                        Ok(sweep_reply(result))
                    }
                    LegacyCleanup::PackListing { refs, .. } => {
                        // Old teardown asks for a sweep of the whole inventory
                        // before issuing its explicit delete. Preserve every pack
                        // until the final request validates this exact view.
                        let (_, kept) = self.side()?.preview_sweep(&ids, grace_ms)?;
                        self.legacy = LegacyCleanup::PackListing {
                            refs,
                            teardown: Some((pack_set_digest(&ids), grace_ms)),
                        };
                        Ok(sweep_reply((Vec::new(), kept)))
                    }
                    LegacyCleanup::None => Err(missing_view()),
                }
            }
            Request::GcDeleteRepo {} => {
                no_body(&body)?;
                self.writable()?;
                let LegacyCleanup::PackListing { refs, teardown } = self.legacy else {
                    return Err(missing_view());
                };
                let (packs, grace) = teardown.unwrap_or_else(|| (pack_set_digest(&[]), 0));
                let (_, kept) = self.retire(packs, grace, refs)?;
                if !kept.is_empty() {
                    return Err(Refusal::new(
                        ErrorCode::Busy,
                        "repository changed; retry cleanup",
                    ));
                }
                Ok(ok())
            }
            Request::Bye {} => Err(Refusal::protocol("bye is handled before this")),
        }
    }

    fn retire(
        &mut self,
        packs: [u8; 32],
        grace_ms: u64,
        refs: [u8; 32],
    ) -> Result<GcSweepOutcome, Refusal> {
        self.said_hello()?;
        let side = self
            .side
            .take()
            .ok_or_else(|| Refusal::new(ErrorCode::NotFound, "repository is not open"))?;
        self.legacy = LegacyCleanup::None;
        Ok(side.drop_repo(&packs, grace_ms, &refs)?)
    }

    fn hello(&mut self, protocol: u32, repo_id: &str) -> Handled {
        let repo_id = parse_repo_id(repo_id)?;
        if let Some(side) = &self.side {
            side.ensure_no_session_leases()?;
        }
        self.legacy = LegacyCleanup::None;
        self.repo_id = Some(repo_id);
        self.side = None;
        self.protocol_ok = protocol == PROTOCOL;
        let exists = if self.protocol_ok {
            self.side = if self.options.read_only {
                StorageSide::open_readonly(self.dirs(repo_id), repo_id)?
            } else {
                StorageSide::open(self.dirs(repo_id), repo_id)?
            };
            self.side.is_some()
        } else {
            false
        };
        Ok((
            Reply::HelloOk {
                protocol: PROTOCOL,
                tool_version: tidepack_store::tool_version(),
                exists,
                machine_id: self.options.machine_id.clone(),
            },
            Vec::new(),
        ))
    }

    fn init_repo(&mut self, repo_id: &str, body: &[u8]) -> Handled {
        let repo_id = parse_repo_id(repo_id)?;
        let said = self.said_hello()?;
        if said != repo_id {
            return Err(StoreError::RepoMismatch {
                expected: said,
                found: repo_id,
            }
            .into());
        }
        let mut blobs = decode_blobs(body, 1 + MAX_KEY_FILES).map_err(Refusal::protocol)?;
        if blobs.is_empty() {
            return Err(Refusal::protocol("init_repo needs the sealed config"));
        }
        let config = blobs.remove(0);
        let key_files: Vec<KeyFile> = blobs.into_iter().map(KeyFile::from_bytes).collect();
        let side = StorageSide::init(self.dirs(repo_id), repo_id, &config, &key_files)?;
        self.side = Some(side);
        Ok(ok())
    }

    fn dirs(&self, repo_id: RepoId) -> StoreDirs {
        // `repo_id` was checked to be 32 hex digits: one plain folder name.
        StoreDirs::at(self.options.root.join(repo_id.to_string()))
    }

    fn said_hello(&self) -> Result<RepoId, Refusal> {
        let repo_id = self
            .repo_id
            .ok_or_else(|| Refusal::protocol("say hello first"))?;
        if !self.protocol_ok {
            return Err(Refusal::new(
                ErrorCode::ProtocolMismatch,
                format!("this remote speaks protocol {PROTOCOL}"),
            ));
        }
        Ok(repo_id)
    }

    fn side(&mut self) -> Result<&mut StorageSide, Refusal> {
        self.said_hello()?;
        self.side.as_mut().ok_or_else(|| {
            Refusal::new(ErrorCode::NotFound, "this remote holds no such repository")
        })
    }

    fn writable(&self) -> Result<(), Refusal> {
        if self.options.read_only {
            return Err(Refusal::new(
                ErrorCode::ReadOnly,
                "this remote is served read-only",
            ));
        }
        Ok(())
    }

    fn release_leases(&mut self) {
        if let Some(side) = self.side.as_mut()
            && let Err(error) = side.release_session_leases()
        {
            tracing::warn!("could not release this connection's upload leases: {error}");
        }
    }
}

fn parse_digest(text: &str) -> Result<[u8; 32], Refusal> {
    let mut digest = [0; 32];
    if text.bytes().any(|b| b.is_ascii_uppercase())
        || hex::decode_to_slice(text, &mut digest).is_err()
    {
        return Err(Refusal::protocol(
            "cleanup digest must be 64 lowercase hex digits",
        ));
    }
    Ok(digest)
}

fn cleanup_ids(ids: &[String]) -> Result<Vec<PackId>, Refusal> {
    if ids.len() > MAX_IDS {
        return Err(Refusal::new(ErrorCode::Limit, "too many pack ids"));
    }
    ids.iter().map(|s| parse_pack_id(s)).collect()
}

fn missing_view() -> Refusal {
    Refusal::new(
        ErrorCode::Busy,
        "cleanup needs a fresh repository listing; retry",
    )
}

fn sweep_reply((deleted, kept): GcSweepOutcome) -> (Reply, Vec<u8>) {
    (
        Reply::Ok(OkReply {
            gc_deleted: Some(deleted.iter().map(ToString::to_string).collect()),
            gc_kept: Some(kept.into_iter().map(|(p, r)| (p.to_string(), r)).collect()),
            ..OkReply::default()
        }),
        Vec::new(),
    )
}

fn ok() -> (Reply, Vec<u8>) {
    (Reply::Ok(OkReply::default()), Vec::new())
}

fn ok_body(body: Vec<u8>) -> (Reply, Vec<u8>) {
    (Reply::Ok(OkReply::default()), body)
}

fn lease_reply(lease_id: String, expires_ms: u64) -> (Reply, Vec<u8>) {
    (
        Reply::Lease {
            lease_id,
            expires_ms,
        },
        Vec::new(),
    )
}

fn refused(refusal: Refusal) -> (Reply, Vec<u8>) {
    (
        Reply::Err {
            code: refusal.code,
            message: refusal.message,
        },
        Vec::new(),
    )
}

/// Tell the client what it got wrong, then close.
fn refuse_and_close(output: &mut impl Write, rid: u64, message: String) -> Result<(), ServeError> {
    let reply = Reply::Err {
        code: ErrorCode::Protocol,
        message: message.clone(),
    };
    if let Ok(frame) = Frame::new(rid, &reply, Vec::new()) {
        // The connection closes either way; a failed write changes nothing.
        let _ = write_frame(output, &frame);
    }
    Err(ServeError::Protocol(message))
}

/// A repository id is exactly 32 lowercase hex digits: it becomes a folder
/// name, so nothing else (no `..`, no `/`, no other spelling of the same
/// id) gets through.
fn parse_repo_id(text: &str) -> Result<RepoId, Refusal> {
    let valid = text.len() == 32
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid {
        return Err(Refusal::protocol(
            "a repository id is 32 lowercase hex digits",
        ));
    }
    text.parse()
        .map_err(|_| Refusal::protocol("a repository id is 32 lowercase hex digits"))
}

fn parse_pack_id(text: &str) -> Result<PackId, Refusal> {
    text.parse()
        .map_err(|_| Refusal::protocol("a pack id is 64 hex digits"))
}

fn parse_hidden(text: &str) -> Result<HiddenRef, Refusal> {
    text.parse()
        .map_err(|_| Refusal::protocol("a hidden ref name is 64 hex digits"))
}
