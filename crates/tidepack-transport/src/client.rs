//! `StreamRemote`: the [`Remote`] trait over a byte stream to `serve` (a
//! child process's stdin and stdout, or any pipe pair). Requests are
//! pipelined: up to [`MAX_OUTSTANDING`] are in flight, written by one task
//! and answered in order to another, so a big upload never blocks reading
//! replies.

use std::collections::VecDeque;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use serde_json::Value;
use tidepack_store::storage::MAX_IDS;
use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, Lease, PackId, RemoteRef, RepoId,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::process::{Child, Command};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::error::{Result, SyncError};
use crate::frame::{Frame, read_frame_async, write_frame_async};
use crate::proto::{
    ErrorCode, OkReply, Reply, Request, bitmap_flags, decode_blobs, decode_footers, encode_blobs,
    encode_ids, parse_pack_row,
};
use crate::remote::{PROTOCOL, PackPage, Remote, RemoteInfo};

/// Requests in flight at once on one connection.
pub const MAX_OUTSTANDING: usize = 4;
/// How long a request waits while nothing moves on the connection. Any byte
/// sent or received starts it again, so a slow line is not a dead one.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(120);
/// The tail of the remote's stderr kept for error messages.
const STDERR_KEPT: usize = 16 << 10;
/// How long to wait for a child to exit once its stream has ended.
const EXIT_WAIT: Duration = Duration::from_secs(5);

/// What is at the other end of the stream, for telling the user what went
/// wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peer {
    /// `ssh host … tidepack serve`.
    Ssh,
    /// `tidepack serve` as a child process on this machine.
    Process,
    /// A stream someone else set up.
    Stream,
}

/// A [`Remote`] spoken to through `serve`'s frames.
pub struct StreamRemote {
    inner: Arc<Inner>,
    reader: JoinHandle<()>,
}

impl std::fmt::Debug for StreamRemote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamRemote")
            .field("host", &self.inner.host)
            .finish_non_exhaustive()
    }
}

struct Inner {
    host: String,
    peer: Peer,
    timeout: Duration,
    permits: Semaphore,
    state: Mutex<State>,
    /// A good frame has arrived: failures after this are not login trouble.
    replied: AtomicBool,
    child: tokio::sync::Mutex<Option<Child>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_task: Mutex<Option<JoinHandle<()>>>,
    /// When a byte last moved in either direction.
    last_moved: Arc<Mutex<Instant>>,
}

struct State {
    next_rid: u64,
    outgoing: Option<mpsc::UnboundedSender<Frame>>,
    pending: VecDeque<(u64, oneshot::Sender<Frame>)>,
    broken: Option<Broken>,
}

/// Why the connection is no longer usable.
#[derive(Debug, Clone)]
enum Broken {
    Ssh(String),
    BinMissing,
    Noisy,
    Timeout,
    Gone(String),
    Closed,
}

impl Broken {
    fn error(&self, host: &str) -> SyncError {
        let host = host.to_owned();
        match self {
            Self::Ssh(detail) => SyncError::SshFailed {
                host,
                detail: detail.clone(),
            },
            Self::BinMissing => SyncError::RemoteBinMissing { host },
            Self::Noisy => SyncError::NoisyLogin { host },
            Self::Timeout => SyncError::Timeout { host },
            Self::Gone(detail) => SyncError::Disconnected {
                host,
                detail: detail.clone(),
            },
            Self::Closed => SyncError::Disconnected {
                host,
                detail: "the connection was closed".to_owned(),
            },
        }
    }
}

/// Why the reader stopped.
enum Cause {
    Eof,
    BadFrame(String),
    Io(String),
    OutOfOrder,
}

impl StreamRemote {
    /// Speak to `serve` over `reader` and `writer`. `host` names the other
    /// end in messages.
    pub fn new<R, W>(reader: R, writer: W, host: impl Into<String>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::build(Parts {
            reader,
            writer,
            host: host.into(),
            peer: Peer::Stream,
            child: None,
            stderr: Arc::default(),
            stderr_task: None,
            timeout: REPLY_TIMEOUT,
        })
    }

    /// Start `command` (which runs `serve --stdio`) and speak to it over its
    /// stdin and stdout. Its stderr is kept for error messages, and it is
    /// killed if this remote is dropped without [`Remote::close`].
    pub fn spawn(command: Command, host: impl Into<String>, peer: Peer) -> Result<Self> {
        Self::spawn_with_timeout(command, host, peer, REPLY_TIMEOUT)
    }

    /// [`StreamRemote::spawn`] with another reply timeout.
    pub fn spawn_with_timeout(
        mut command: Command,
        host: impl Into<String>,
        peer: Peer,
        timeout: Duration,
    ) -> Result<Self> {
        let host = host.into();
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| match peer {
            Peer::Ssh => SyncError::SshFailed {
                host: host.clone(),
                detail: format!(" (could not start ssh: {error})"),
            },
            Peer::Process | Peer::Stream => SyncError::Disconnected {
                host: host.clone(),
                detail: format!("could not start tidepack serve: {error}"),
            },
        })?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(SyncError::Disconnected {
                host,
                detail: "the child process has no pipes".to_owned(),
            });
        };
        let kept: Arc<Mutex<Vec<u8>>> = Arc::default();
        let stderr_task = tokio::spawn(keep_stderr(stderr, kept.clone()));
        Ok(Self::build(Parts {
            reader: stdout,
            writer: stdin,
            host,
            peer,
            child: Some(child),
            stderr: kept,
            stderr_task: Some(stderr_task),
            timeout,
        }))
    }

    fn build<R, W>(parts: Parts<R, W>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outgoing, receiver) = mpsc::unbounded_channel();
        let last_moved = Arc::new(Mutex::new(Instant::now()));
        let inner = Arc::new(Inner {
            host: parts.host,
            peer: parts.peer,
            timeout: parts.timeout,
            last_moved: last_moved.clone(),
            permits: Semaphore::new(MAX_OUTSTANDING),
            state: Mutex::new(State {
                next_rid: 1,
                outgoing: Some(outgoing),
                pending: VecDeque::new(),
                broken: None,
            }),
            replied: AtomicBool::new(false),
            child: tokio::sync::Mutex::new(parts.child),
            stderr: parts.stderr,
            stderr_task: Mutex::new(parts.stderr_task),
        });
        let writer = Watched {
            stream: parts.writer,
            last_moved: last_moved.clone(),
        };
        let reader = Watched {
            stream: parts.reader,
            last_moved,
        };
        tokio::spawn(write_loop(writer, receiver));
        let reader = tokio::spawn(read_loop(inner.clone(), reader));
        Self { inner, reader }
    }

    /// Send one request and wait for its reply. A refusal (`err`) is an
    /// error; any other reply is returned with its body.
    async fn call(&self, request: &Request, body: Vec<u8>) -> Result<(Reply, Vec<u8>)> {
        let frame = self.exchange(request, body).await?;
        let (_, reply) = frame
            .message::<Reply>()
            .map_err(|error| SyncError::corrupt(format!("unreadable reply: {error}")))?;
        if let Reply::Err { code, message } = reply {
            return Err(SyncError::Remote { code, message });
        }
        Ok((reply, frame.body))
    }

    async fn exchange(&self, request: &Request, body: Vec<u8>) -> Result<Frame> {
        let inner = &self.inner;
        let _permit = inner
            .permits
            .acquire()
            .await
            .map_err(|_| Broken::Closed.error(&inner.host))?;
        let mut waiting = {
            let mut state = lock(&inner.state);
            if let Some(broken) = &state.broken {
                return Err(broken.error(&inner.host));
            }
            let rid = state.next_rid;
            let frame = Frame::new(rid, request, body)
                .map_err(|error| SyncError::corrupt(format!("cannot frame a request: {error}")))?;
            let (sender, waiting) = oneshot::channel();
            let sent = state
                .outgoing
                .as_ref()
                .is_some_and(|outgoing| outgoing.send(frame).is_ok());
            if !sent {
                return Err(Broken::Closed.error(&inner.host));
            }
            state.next_rid += 1;
            state.pending.push_back((rid, sender));
            waiting
        };
        let sent = Instant::now();
        loop {
            let quiet_since = sent.max(*lock(&inner.last_moved));
            let deadline = quiet_since + inner.timeout;
            match tokio::time::timeout_at(deadline, &mut waiting).await {
                Ok(Ok(frame)) => return Ok(frame),
                Ok(Err(_)) => return Err(inner.broken().error(&inner.host)),
                Err(_) if *lock(&inner.last_moved) > quiet_since => {}
                Err(_) => {
                    inner.fail(Broken::Timeout);
                    if let Some(child) = inner.child.lock().await.as_mut() {
                        let _ = child.start_kill();
                    }
                    return Err(Broken::Timeout.error(&inner.host));
                }
            }
        }
    }

    fn ok(reply: Reply) -> Result<OkReply> {
        match reply {
            Reply::Ok(ok) => Ok(ok),
            other => Err(unexpected(&other)),
        }
    }
}

impl Drop for StreamRemote {
    fn drop(&mut self) {
        // Closing the outgoing side ends the writer, which closes the
        // stream; the reader is stopped so a hung peer can't keep it alive.
        // A child still running is killed when the last handle goes.
        lock(&self.inner.state).outgoing = None;
        self.reader.abort();
    }
}

struct Parts<R, W> {
    reader: R,
    writer: W,
    host: String,
    peer: Peer,
    child: Option<Child>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_task: Option<JoinHandle<()>>,
    timeout: Duration,
}

impl Inner {
    fn broken(&self) -> Broken {
        lock(&self.state).broken.clone().unwrap_or(Broken::Closed)
    }

    /// Mark the connection broken and answer every waiting request.
    fn fail(&self, broken: Broken) {
        let mut state = lock(&self.state);
        if state.broken.is_none() {
            state.broken = Some(broken);
        }
        state.outgoing = None;
        // Dropping the senders wakes each waiter, which reads `broken`.
        state.pending.clear();
    }

    /// Turn why the stream ended into what to tell the user.
    async fn diagnose(&self, cause: Cause) -> Broken {
        let replied = self.replied.load(Ordering::SeqCst);
        if !replied && matches!(cause, Cause::BadFrame(_)) && self.peer != Peer::Stream {
            return Broken::Noisy;
        }
        let status = {
            let mut child = self.child.lock().await;
            match child.as_mut() {
                Some(child) => tokio::time::timeout(EXIT_WAIT, child.wait())
                    .await
                    .ok()
                    .and_then(|status| status.ok())
                    .and_then(|status| status.code()),
                None => None,
            }
        };
        let task = lock(&self.stderr_task).take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
        }
        let stderr = String::from_utf8_lossy(&lock(&self.stderr)).into_owned();
        let last_line = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map(str::trim)
            .map(|line| {
                // Remote stderr is attacker-controlled text that lands
                // in our error messages: strip control characters.
                line.chars().filter(|c| !c.is_control()).collect::<String>()
            })
            .unwrap_or_default();
        if !replied {
            if self.peer == Peer::Ssh && status == Some(255) {
                let detail = if last_line.is_empty() {
                    String::new()
                } else {
                    format!(" ({last_line})")
                };
                return Broken::Ssh(detail);
            }
            if status == Some(127) || stderr.to_lowercase().contains("not found") {
                return Broken::BinMissing;
            }
        }
        let detail = match cause {
            Cause::Eof if last_line.is_empty() => "the remote closed the connection".to_owned(),
            Cause::Eof => format!("the remote closed the connection: {last_line}"),
            Cause::BadFrame(detail) => format!("the remote sent a bad frame: {detail}"),
            Cause::Io(detail) => detail,
            Cause::OutOfOrder => "the remote answered out of order".to_owned(),
        };
        Broken::Gone(detail)
    }
}

/// One direction of the connection, noting when bytes last moved on it. It
/// must not hold [`Inner`]: a writer stuck on a hung peer would then keep
/// the child alive after the remote is dropped.
struct Watched<S> {
    stream: S,
    last_moved: Arc<Mutex<Instant>>,
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.stream).poll_read(cx, buf))?;
        if buf.filled().len() > before {
            *lock(&self.last_moved) = Instant::now();
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let written = ready!(Pin::new(&mut self.stream).poll_write(cx, buf))?;
        if written > 0 {
            *lock(&self.last_moved) = Instant::now();
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

async fn write_loop(
    mut writer: impl AsyncWrite + Unpin,
    mut frames: mpsc::UnboundedReceiver<Frame>,
) {
    while let Some(frame) = frames.recv().await {
        if let Err(error) = write_frame_async(&mut writer, &frame).await {
            // The reader sees the stream end and says why.
            tracing::debug!("writing to the remote failed: {error}");
            return;
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_loop(inner: Arc<Inner>, mut reader: impl AsyncRead + Unpin) {
    let cause = loop {
        let frame = match read_frame_async(&mut reader).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break Cause::Eof,
            Err(crate::frame::FrameError::Io(error)) => break Cause::Io(error.to_string()),
            Err(error) => break Cause::BadFrame(error.to_string()),
        };
        let rid = match frame.fields() {
            Ok((rid, _)) => rid,
            Err(error) => break Cause::BadFrame(error.to_string()),
        };
        let mut state = lock(&inner.state);
        match state.pending.front() {
            Some((want, _)) if *want == rid => {
                if let Some((_, sender)) = state.pending.pop_front() {
                    inner.replied.store(true, Ordering::SeqCst);
                    // A waiter that gave up is no reason to stop.
                    let _ = sender.send(frame);
                }
            }
            _ => break Cause::OutOfOrder,
        }
    };
    let closing = lock(&inner.state).outgoing.is_none() && matches!(cause, Cause::Eof);
    let broken = if closing {
        Broken::Closed
    } else {
        inner.diagnose(cause).await
    };
    inner.fail(broken);
}

async fn keep_stderr(mut stderr: impl AsyncRead + Unpin, kept: Arc<Mutex<Vec<u8>>>) {
    let mut buffer = [0u8; 4096];
    while let Ok(read) = stderr.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&buffer[..read]);
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            tracing::debug!(target: "remote", "{line}");
        }
        let mut kept = lock(&kept);
        kept.extend_from_slice(&buffer[..read]);
        if kept.len() > STDERR_KEPT {
            let cut = kept.len() - STDERR_KEPT;
            kept.drain(..cut);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unexpected(reply: &Reply) -> SyncError {
    let name = serde_json::to_value(reply)
        .ok()
        .and_then(|value| value.get("t").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    SyncError::corrupt(format!("unexpected reply {name:?}"))
}

fn parse_kept(rows: Option<Vec<(String, String)>>) -> Result<Vec<(PackId, String)>> {
    rows.ok_or_else(|| corrupt("missing kept packs".into()))?
        .into_iter()
        .map(|(id, reason)| {
            Ok((
                id.parse()
                    .map_err(|_| corrupt("invalid kept pack ID".into()))?,
                reason,
            ))
        })
        .collect()
}

fn ttl_ms(ttl: Duration) -> u64 {
    u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX)
}

fn corrupt(reason: String) -> SyncError {
    SyncError::corrupt(reason)
}

#[async_trait::async_trait]
impl Remote for StreamRemote {
    async fn hello(&self, repo_id: RepoId) -> Result<RemoteInfo> {
        let request = Request::Hello {
            protocol: PROTOCOL,
            tool_version: tidepack_store::tool_version(),
            repo_id: repo_id.to_string(),
        };
        let frame = self.exchange(&request, Vec::new()).await?;
        // Read the protocol before anything else, so a remote that speaks
        // another one is reported as such rather than as a bad reply.
        let (_, fields) = frame
            .fields()
            .map_err(|error| corrupt(format!("unreadable hello reply: {error}")))?;
        if fields.get("t").and_then(Value::as_str) == Some("hello_ok") {
            let protocol = fields
                .get("protocol")
                .and_then(Value::as_u64)
                .and_then(|protocol| u32::try_from(protocol).ok())
                .ok_or_else(|| corrupt("hello reply has no protocol".to_owned()))?;
            if protocol != PROTOCOL {
                let tool_version = fields
                    .get("tool_version")
                    .and_then(Value::as_str)
                    .unwrap_or("of an unknown version")
                    .chars()
                    .take(64)
                    .collect();
                return Ok(RemoteInfo {
                    protocol,
                    tool_version,
                    exists: false,
                    machine_id: None,
                });
            }
        }
        let (_, reply) = frame
            .message::<Reply>()
            .map_err(|error| corrupt(format!("unreadable hello reply: {error}")))?;
        match reply {
            Reply::HelloOk {
                protocol,
                tool_version,
                exists,
                machine_id,
            } => Ok(RemoteInfo {
                protocol,
                tool_version,
                exists,
                machine_id,
            }),
            Reply::Err { code, message } => Err(SyncError::Remote { code, message }),
            other => Err(unexpected(&other)),
        }
    }

    async fn init_repo(
        &self,
        repo_id: RepoId,
        sealed_config: Vec<u8>,
        key_files: Vec<KeyFile>,
    ) -> Result<()> {
        let body = encode_blobs(
            std::iter::once(sealed_config.as_slice())
                .chain(key_files.iter().map(|file| file.bytes.as_slice())),
        );
        let request = Request::InitRepo {
            repo_id: repo_id.to_string(),
        };
        Self::ok(self.call(&request, body).await?.0)?;
        Ok(())
    }

    async fn sealed_config(&self) -> Result<Vec<u8>> {
        let (reply, body) = self.call(&Request::SealedConfig {}, Vec::new()).await?;
        Self::ok(reply)?;
        let mut blobs = decode_blobs(&body, 1).map_err(corrupt)?;
        blobs
            .pop()
            .ok_or_else(|| corrupt("no sealed config in the reply".to_owned()))
    }

    async fn key_files(&self) -> Result<Vec<KeyFile>> {
        let (reply, body) = self.call(&Request::KeyFiles {}, Vec::new()).await?;
        Self::ok(reply)?;
        let blobs = decode_blobs(&body, MAX_IDS).map_err(corrupt)?;
        Ok(blobs.into_iter().map(KeyFile::from_bytes).collect())
    }

    async fn put_key_file(&self, key_file: KeyFile) -> Result<()> {
        Self::ok(self.call(&Request::PutKeyFile {}, key_file.bytes).await?.0)?;
        Ok(())
    }

    async fn list_packs(&self, after: Option<PackId>) -> Result<PackPage> {
        let request = Request::ListPacks {
            after: after.map(|id| id.to_string()),
        };
        let ok = Self::ok(self.call(&request, Vec::new()).await?.0)?;
        let rows = ok
            .packs
            .ok_or_else(|| corrupt("pack list reply has no packs".to_owned()))?;
        if rows.len() > tidepack_store::storage::LIST_PAGE {
            return Err(corrupt("pack list page is too long".to_owned()));
        }
        Ok(PackPage {
            packs: rows.iter().map(parse_pack_row).collect::<Result<_>>()?,
            more: ok.more.unwrap_or(false),
        })
    }

    async fn has_packs(&self, ids: &[PackId]) -> Result<Vec<bool>> {
        let mut flags = Vec::with_capacity(ids.len());
        for batch in ids.chunks(MAX_IDS) {
            let request = Request::HasPacks {
                count: batch.len() as u32,
            };
            let (reply, body) = self.call(&request, encode_ids(batch)).await?;
            Self::ok(reply)?;
            flags.extend(bitmap_flags(&body, batch.len())?);
        }
        Ok(flags)
    }

    async fn put_pack(&self, pack_id: PackId, bytes: Vec<u8>) -> Result<()> {
        let request = Request::PutPack {
            pack_id: pack_id.to_string(),
        };
        Self::ok(self.call(&request, bytes).await?.0)?;
        Ok(())
    }

    async fn get_footers(&self, ids: &[PackId]) -> Result<Vec<(PackId, Vec<u8>)>> {
        let request = Request::GetFooters {
            count: ids.len() as u32,
        };
        let (reply, body) = self.call(&request, encode_ids(ids)).await?;
        Self::ok(reply)?;
        decode_footers(&body, ids.len()).map_err(corrupt)
    }

    async fn get_ranges(&self, pack: PackId, ranges: &[(u64, u32)]) -> Result<Vec<Vec<u8>>> {
        let request = Request::GetRanges {
            pack_id: pack.to_string(),
            ranges: ranges.to_vec(),
        };
        let (reply, body) = self.call(&request, Vec::new()).await?;
        Self::ok(reply)?;
        let total: u64 = ranges.iter().map(|(_, len)| u64::from(*len)).sum();
        if body.len() as u64 != total {
            return Err(corrupt(format!(
                "asked for {total} bytes of ranges, got {}",
                body.len()
            )));
        }
        let mut rest = body.as_slice();
        Ok(ranges
            .iter()
            .map(|(_, len)| {
                let (part, tail) = rest.split_at(*len as usize);
                rest = tail;
                part.to_vec()
            })
            .collect())
    }

    async fn read_ref(&self, hidden: &HiddenRef) -> Result<Option<RemoteRef>> {
        let request = Request::ReadRef {
            hidden: hidden.to_string(),
        };
        let ok = Self::ok(self.call(&request, Vec::new()).await?.0)?;
        ok.found.as_ref().map(RemoteRef::try_from).transpose()
    }

    async fn list_refs(&self) -> Result<Vec<RemoteRef>> {
        let ok = Self::ok(self.call(&Request::ListRefs {}, Vec::new()).await?.0)?;
        ok.refs
            .ok_or_else(|| corrupt("ref list reply has no refs".to_owned()))?
            .iter()
            .map(RemoteRef::try_from)
            .collect()
    }

    async fn cas_ref(&self, request: CasRequest) -> Result<CasOutcome> {
        let message = Request::CasRef {
            hidden: request.hidden.to_string(),
            expect_version: request.expect_version,
            machine: request.machine,
            fence: request.fence,
            expect_new_fence: request.expect_new_fence,
            owner_change: request.owner_change.map(Into::into),
            force: request.force,
        };
        match self.call(&message, request.new_sealed).await?.0 {
            Reply::CasOk { version, fence } => Ok(CasOutcome::Ok { version, fence }),
            Reply::CasConflict { current } => Ok(CasOutcome::Conflict {
                current: current.as_ref().map(RemoteRef::try_from).transpose()?,
            }),
            Reply::CasFenced { current } => Ok(CasOutcome::Fenced {
                current: RemoteRef::try_from(&current)?,
            }),
            other => Err(unexpected(&other)),
        }
    }

    async fn acquire_upload_lease(&self, ttl: Duration) -> Result<Lease> {
        let request = Request::LeaseAcquire {
            ttl_ms: ttl_ms(ttl),
        };
        lease(self.call(&request, Vec::new()).await?.0)
    }

    async fn renew_lease(&self, lease_held: &Lease, ttl: Duration) -> Result<Lease> {
        let request = Request::LeaseRenew {
            lease_id: lease_held.id.clone(),
            ttl_ms: ttl_ms(ttl),
        };
        lease(self.call(&request, Vec::new()).await?.0)
    }

    async fn release_lease(&self, lease_held: Lease) -> Result<()> {
        let request = Request::LeaseRelease {
            lease_id: lease_held.id,
        };
        Self::ok(self.call(&request, Vec::new()).await?.0)?;
        Ok(())
    }

    async fn gc_mark(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        let request = Request::GcMark {
            pack_ids: pack_ids.iter().map(|id| id.to_string()).collect(),
        };
        let ok = Self::ok(self.call(&request, Vec::new()).await?.0)?;
        let rows = ok
            .gc_marks
            .ok_or_else(|| corrupt("gc_mark reply has no marks".to_owned()))?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, marked) in rows {
            let pack: PackId = id
                .parse()
                .map_err(|_| corrupt("gc_mark reply has a bad pack id".to_owned()))?;
            out.push((pack, marked));
        }
        Ok(out)
    }

    async fn gc_marks(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        let request = Request::GcMarks {
            pack_ids: pack_ids.iter().map(|id| id.to_string()).collect(),
        };
        let ok = Self::ok(self.call(&request, Vec::new()).await?.0)?;
        let rows = ok
            .gc_marks
            .ok_or_else(|| corrupt("gc_marks reply has no marks".to_owned()))?;
        let mut out = Vec::with_capacity(rows.len());
        for (id, marked) in rows {
            let pack: PackId = id
                .parse()
                .map_err(|_| corrupt("gc_marks reply has a bad pack id".to_owned()))?;
            out.push((pack, marked));
        }
        Ok(out)
    }

    async fn cleanup_ready(&self) -> Result<()> {
        match self.call(&Request::CleanupReady {}, Vec::new()).await {
            Err(SyncError::Remote {
                code: ErrorCode::Protocol,
                ..
            }) => Err(SyncError::Remote {
                code: ErrorCode::ProtocolMismatch,
                message: "upgrade the serving tidepack to use coordinated cleanup".into(),
            }),
            result => {
                Self::ok(result?.0)?;
                Ok(())
            }
        }
    }

    async fn gc_sweep(
        &self,
        pack_ids: &[PackId],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        let request = Request::GcSweepChecked {
            pack_ids: pack_ids.iter().map(ToString::to_string).collect(),
            grace_ms,
            refs: hex::encode(expected_refs),
        };
        let ok = Self::ok(self.call(&request, Vec::new()).await?.0)?;
        let deleted = ok
            .gc_deleted
            .ok_or_else(|| corrupt("missing sweep results".into()))?
            .iter()
            .map(|id| {
                id.parse()
                    .map_err(|_| corrupt("invalid deleted pack ID".into()))
            })
            .collect::<Result<_>>()?;
        Ok((deleted, parse_kept(ok.gc_kept)?))
    }

    async fn gc_delete_repo(
        &self,
        expected_packs: &[u8; 32],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        let request = Request::GcDeleteChecked {
            packs: hex::encode(expected_packs),
            grace_ms,
            refs: hex::encode(expected_refs),
        };
        let ok = Self::ok(self.call(&request, Vec::new()).await?.0)?;
        Ok((Vec::new(), parse_kept(ok.gc_kept)?))
    }

    async fn close(&self) -> Result<()> {
        lock(&self.inner.state).outgoing = None;
        let mut child = self.inner.child.lock().await;
        if let Some(child) = child.as_mut() {
            match tokio::time::timeout(EXIT_WAIT, child.wait()).await {
                Ok(Ok(status)) if !status.success() => {
                    tracing::debug!("tidepack serve on {} exited with {status}", self.inner.host);
                }
                Ok(_) => {}
                Err(_) => {
                    let _ = child.start_kill();
                }
            }
        }
        Ok(())
    }
}

fn lease(reply: Reply) -> Result<Lease> {
    match reply {
        Reply::Lease {
            lease_id,
            expires_ms,
        } if lease_id.len() <= 64 => Ok(Lease {
            id: lease_id,
            expires_ms,
        }),
        other => Err(unexpected(&other)),
    }
}
