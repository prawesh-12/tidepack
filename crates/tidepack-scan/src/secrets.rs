//! The secret scan: rules that recognise common credential shapes in the
//! bytes about to leave this machine, which files get scanned, the allow
//! list, and output that never carries a secret further than four
//! characters.
//!
//! The rule table is pinned in `docs/formats/secret-scan.md`.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::OnceLock;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::bytes::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};
use tidepack_core::{Entry, ObjectId};
use tidepack_store::{Store, StoreError};

use crate::ScanError;

/// [`scan_bytes`] scans at most this many leading bytes of the slice it is
/// given. Whole files are scanned by streaming (see `scan_files`), which
/// has no such cutoff.
pub const SCAN_CAP: usize = 8 * 1024 * 1024;
/// A NUL byte within this many leading bytes marks the file binary.
pub const BINARY_SNIFF: usize = 8 * 1024;
/// Streaming window for whole-file scans, and the overlap kept between
/// windows so a secret split across a boundary is still seen whole.
const SCAN_WINDOW: usize = 1024 * 1024;
const SCAN_OVERLAP: usize = 16 * 1024;
/// At most this many bytes of one file are scanned; a larger file's tail
/// is reported as a blocking `file-too-large` finding instead of being
/// skipped silently.
const MAX_SCAN_BYTES: u64 = 1024 * 1024 * 1024;

/// One possible secret. Holds no secret bytes: `preview` is at most the
/// first four characters plus the length, so a `Finding` can be logged,
/// printed and serialised freely.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Finding {
    /// Workspace-relative path, or the path inside a sessions tree.
    pub path: Vec<u8>,
    /// 1-based line number.
    pub line: usize,
    /// The rule that matched.
    pub rule: &'static str,
    /// Redacted preview: first 4 characters, then the length.
    pub preview: String,
    /// Length of the matched secret, in characters.
    pub len: usize,
    /// `<path>::<rule>::<hex>`: identifies this exact finding (same secret,
    /// same rule, same path). Lets one vetted finding be allowed through
    /// without suppressing different secrets at the same path. The hex is
    /// a hash, never secret bytes.
    pub fingerprint: String,
}

impl Finding {
    /// `path:line  rule  preview`, for one human line.
    pub fn line_text(&self) -> String {
        format!(
            "{}:{}  {}  {}",
            String::from_utf8_lossy(&self.path),
            self.line,
            self.rule,
            self.preview
        )
    }
}

/// The pinned rule table, in priority order: a match of both
/// `anthropic-key` and `openai-key` reports `anthropic-key`.
const RULES: &[(&str, &str)] = &[
    ("private-key", r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----"),
    (
        "age-secret-key",
        r"AGE-SECRET-KEY-(?:PQ-)?1[QPZRY9X8GF2TVDW0S3JN54KHCE6MUA7L]{58}",
    ),
    ("aws-access-key-id", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
    (
        "github-token",
        r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{36,}\b",
    ),
    (
        "github-fine-grained-pat",
        r"\bgithub_pat_[A-Za-z0-9_]{60,}\b",
    ),
    ("gitlab-token", r"\bglpat-[A-Za-z0-9_-]{20,}\b"),
    ("slack-token", r"\bxox[abprs]-[A-Za-z0-9-]{10,}"),
    ("stripe-live-key", r"\b[rs]k_live_[A-Za-z0-9]{20,}\b"),
    ("anthropic-key", r"\bsk-ant-[A-Za-z0-9_-]{20,}"),
    ("openai-key", r"\bsk-(?:proj-|svcacct-)?[A-Za-z0-9_-]{32,}"),
    ("google-api-key", r"\bAIza[0-9A-Za-z_-]{35}\b"),
    ("npm-token", r"\bnpm_[A-Za-z0-9]{36}\b"),
    (
        "url-credentials",
        r"\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s@]{3,}@",
    ),
    (
        "jwt",
        r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b",
    ),
    (
        "authorization-header",
        r"(?i)\bauthorization\s*:\s*(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}",
    ),
    (
        "generic-assignment",
        r#"(?i)\b(?:password|passwd|pwd|secret|client[_-]?secret|api[_-]?key|access[_-]?token|auth[_-]?token|private[_-]?key)\s*[:=]\s*["']?([A-Za-z0-9+/_=-]{8,})"#,
    ),
];

struct RuleSet {
    set: RegexSet,
    each: Vec<Regex>,
}

#[expect(
    clippy::expect_used,
    reason = "a pinned pattern that does not compile is a broken binary, not a runtime case"
)]
fn rule_set() -> &'static RuleSet {
    static RULE_SET: OnceLock<RuleSet> = OnceLock::new();
    RULE_SET.get_or_init(|| {
        let mut set_builder = RegexSetBuilder::new(RULES.iter().map(|(_, pattern)| *pattern));
        set_builder.unicode(false);
        let set = set_builder
            .build()
            .expect("the pinned secret patterns must compile");
        let each = RULES
            .iter()
            .map(|(_, pattern)| {
                RegexBuilder::new(pattern)
                    .unicode(false)
                    .build()
                    .expect("the pinned secret patterns must compile")
            })
            .collect();
        RuleSet { set, each }
    })
}

/// How a file's bytes are interpreted for scanning, decided from its first
/// [`BINARY_SNIFF`] bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanMode {
    Text,
    Binary,
    Utf16Le,
    Utf16Be,
}

fn classify(prefix: &[u8]) -> ScanMode {
    if prefix.starts_with(&[0xFF, 0xFE]) {
        return ScanMode::Utf16Le;
    }
    if prefix.starts_with(&[0xFE, 0xFF]) {
        return ScanMode::Utf16Be;
    }
    // UTF-16 text without a BOM: nearly every second byte is NUL (the high
    // byte of ASCII code points), on one side only.
    let pairs = prefix.len() / 2;
    if pairs >= 8 {
        let mut nul_even = 0usize;
        let mut nul_odd = 0usize;
        for pair in prefix[..pairs * 2].as_chunks::<2>().0 {
            if pair[0] == 0 {
                nul_even += 1;
            }
            if pair[1] == 0 {
                nul_odd += 1;
            }
        }
        if nul_odd * 10 > pairs * 7 && nul_even * 20 < pairs {
            return ScanMode::Utf16Le;
        }
        if nul_even * 10 > pairs * 7 && nul_odd * 20 < pairs {
            return ScanMode::Utf16Be;
        }
    }
    if prefix.contains(&0) {
        ScanMode::Binary
    } else {
        ScanMode::Text
    }
}

impl ScanMode {
    // Leave an incomplete code unit or surrogate pair for the next chunk.
    fn decode(self, bytes: &[u8], eof: bool) -> (Cow<'_, [u8]>, usize) {
        let unit = match self {
            Self::Utf16Le => u16::from_le_bytes,
            Self::Utf16Be => u16::from_be_bytes,
            Self::Text | Self::Binary => return (Cow::Borrowed(bytes), bytes.len()),
        };
        let (mut pairs, _) = bytes.as_chunks::<2>();
        if !eof
            && pairs
                .last()
                .is_some_and(|p| (0xd800..=0xdbff).contains(&unit(*p)))
        {
            pairs = &pairs[..pairs.len() - 1];
        }
        let text: String = char::decode_utf16(pairs.iter().copied().map(unit))
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        (Cow::Owned(text.into_bytes()), pairs.len() * 2)
    }
}

/// One rule match before it becomes a `Finding`: enough to rebuild the
/// finding for any path sharing the same content.
#[derive(Debug, Clone)]
struct HitTemplate {
    line: usize,
    rule: &'static str,
    preview: String,
    len: usize,
    matched_hash: [u8; 32],
}

fn fingerprint_for(path: &[u8], rule: &str, matched_hash: &[u8; 32]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(path);
    hasher.update(b"\0");
    hasher.update(rule.as_bytes());
    hasher.update(b"\0");
    hasher.update(matched_hash);
    format!(
        "{}::{}::{}",
        String::from_utf8_lossy(path),
        rule,
        hasher.finalize().to_hex()
    )
}

// Resolve all overlaps in the window (including its lookahead), then emit
// accepted matches in file order. Every offset here indexes decoded bytes.
fn scan_slice(
    bytes: &[u8],
    mode: ScanMode,
    line_base: usize,
    emit: Range<usize>,
) -> Vec<HitTemplate> {
    let rules = rule_set();
    let mut accepted = BTreeMap::new();
    // RegexSet returns rule indices in ascending order (the pinned priority).
    for order in rules.set.matches(bytes).iter() {
        let rule = RULES[order].0;
        if mode == ScanMode::Binary && rule != "private-key" {
            continue;
        }
        for found in rules.each[order].find_iter(bytes) {
            let (start, end) = (found.start(), found.end());
            // Accepted intervals are disjoint. If the last interval starting
            // before this end is clear, every earlier interval is clear too.
            if accepted
                .range(..end)
                .next_back()
                .is_some_and(|(_, &(hi, _))| hi > start)
                || !valid_match(rule, found.as_bytes())
            {
                continue;
            }
            accepted.insert(start, (end, rule));
        }
    }
    let mut line = line_base + 1;
    let mut previous = 0;
    accepted
        .range(emit)
        .map(|(&start, &(end, rule))| {
            line += bytes[previous..start]
                .iter()
                .filter(|&&b| b == b'\n')
                .count();
            previous = start;
            let matched = &bytes[start..end];
            let text = String::from_utf8_lossy(matched);
            let head: String = text.chars().take(4).collect();
            let len = text.chars().count();
            HitTemplate {
                line,
                rule,
                preview: format!("{head}… ({len} chars)"),
                len,
                matched_hash: *blake3::hash(matched).as_bytes(),
            }
        })
        .collect()
}

fn valid_match(rule: &str, matched: &[u8]) -> bool {
    match rule {
        "jwt" => jwt_valid(matched),
        "generic-assignment" => generic_valid(matched),
        _ => true,
    }
}

fn b64url_decode(text: &[u8]) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u32> {
        match byte {
            b'A'..=b'Z' => Some((byte - b'A') as u32),
            b'a'..=b'z' => Some((byte - b'a' + 26) as u32),
            b'0'..=b'9' => Some((byte - b'0' + 52) as u32),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut nbits = 0u32;
    for &byte in text {
        if byte == b'=' {
            break;
        }
        acc = (acc << 6) | value(byte)?;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    Some(out)
}

/// A JWT shape is only a finding when the segments decode as JWT JSON:
/// header object with `"alg"`, payload object. Keeps coincidental
/// `eyJ…`-looking strings (encoded blobs) out.
fn jwt_valid(matched: &[u8]) -> bool {
    let text = String::from_utf8_lossy(matched);
    let mut parts = text.split('.');
    let (Some(header), Some(payload), Some(_signature)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let Some(header) = b64url_decode(header.as_bytes()) else {
        return false;
    };
    let Some(payload) = b64url_decode(payload.as_bytes()) else {
        return false;
    };
    header.starts_with(b"{")
        && header.windows(5).any(|w| w == b"\"alg\"")
        && payload.starts_with(b"{")
}

const PLACEHOLDER_VALUES: &[&str] = &[
    "changeme",
    "change-me",
    "password",
    "passwd",
    "secret",
    "example",
    "placeholder",
    "your-key-here",
    "your_key_here",
    "xxxxxxxx",
    "12345678",
    "abcdefgh",
    "testtest",
    "dummyvalue",
    "redacted",
    "null",
    "none",
    "true",
    "false",
];

/// The generic-assignment rule fires on keyword + value shape; require the
/// value to look like a credential (entropy, not a placeholder or a
/// template/indirection) so ordinary config stays quiet.
fn generic_valid(matched: &[u8]) -> bool {
    let text = String::from_utf8_lossy(matched);
    let Some(sep) = text.find(['=', ':']) else {
        return false;
    };
    let value = text[sep + 1..]
        .trim()
        .trim_matches(|c| c == '"' || c == '\'');
    if value.len() < 8 {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if PLACEHOLDER_VALUES.contains(&lower.as_str())
        || lower.contains("example")
        || lower.contains("placeholder")
        || lower.starts_with("your")
        || lower.starts_with("xxx")
    {
        return false;
    }
    shannon_entropy(value.as_bytes()) >= 3.5
}

fn shannon_entropy(bytes: &[u8]) -> f64 {
    let mut counts = [0usize; 256];
    for &byte in bytes {
        counts[byte as usize] += 1;
    }
    let total = bytes.len() as f64;
    counts
        .iter()
        .filter(|&&count| count > 0)
        .map(|&count| {
            let p = count as f64 / total;
            -p * p.log2()
        })
        .sum()
}

/// Scan `bytes` (capped at [`SCAN_CAP`]) for every rule, classifying the
/// slice itself. Whole files go through `scan_files`, which streams and
/// classifies once per file. A file with a NUL byte in its first
/// [`BINARY_SNIFF`] bytes (and not UTF-16 text) is binary: only
/// `private-key` is checked there, since keys turn up inside bundles.
pub fn scan_bytes(path: &[u8], bytes: &[u8]) -> Vec<Finding> {
    let bytes = &bytes[..bytes.len().min(SCAN_CAP)];
    let mode = classify(&bytes[..bytes.len().min(BINARY_SNIFF)]);
    let (decoded, _) = mode.decode(bytes, true);
    scan_slice(&decoded, mode, 0, 0..decoded.len())
        .into_iter()
        .map(|hit| Finding {
            path: path.to_vec(),
            fingerprint: fingerprint_for(path, hit.rule, &hit.matched_hash),
            line: hit.line,
            rule: hit.rule,
            preview: hit.preview,
            len: hit.len,
        })
        .collect()
}

/// The allow list: globs and finding fingerprints that let a finding
/// through (still reported, never silent). A glob pattern without a `/`
/// matches at any depth. A pattern of the form `<path>::<rule>::<hex64>`
/// is a fingerprint: it allows exactly that finding (see
/// [`Finding::fingerprint`]), not everything at the path.
#[derive(Debug, Clone)]
pub struct AllowList {
    set: GlobSet,
    patterns: Vec<String>,
    fingerprints: HashSet<String>,
}

/// Whether `pattern` is a finding fingerprint (`path::rule::hex`), as
/// opposed to a path glob.
fn is_fingerprint(pattern: &str) -> bool {
    // Form: `<path>::<rule>::<64 hex>`. Split from the right so a path
    // containing "::" still parses.
    let Some((path_and_rule, hex)) = pattern.rsplit_once("::") else {
        return false;
    };
    let Some((path, rule)) = path_and_rule.rsplit_once("::") else {
        return false;
    };
    !path.is_empty()
        && !rule.is_empty()
        && !rule.contains('/')
        && hex.len() == 64
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

impl AllowList {
    pub fn new(patterns: &[String]) -> Result<Self, ScanError> {
        let mut builder = GlobSetBuilder::new();
        let mut fingerprints = HashSet::new();
        for pattern in patterns {
            if is_fingerprint(pattern) {
                fingerprints.insert(pattern.clone());
                continue;
            }
            let trimmed = pattern.trim_end_matches('/');
            let anchored = match trimmed.strip_prefix('/') {
                Some(rooted) => rooted.to_owned(),
                None if trimmed.contains('/') => trimmed.to_owned(),
                None => format!("**/{trimmed}"),
            };
            let glob = GlobBuilder::new(&anchored)
                .literal_separator(true)
                .backslash_escape(true)
                .build()
                .map_err(|error| ScanError::BadGlob(format!("{pattern}: {error}")))?;
            builder.add(glob);
        }
        let set = builder
            .build()
            .map_err(|error| ScanError::BadGlob(error.to_string()))?;
        Ok(Self {
            set,
            patterns: patterns.to_vec(),
            fingerprints,
        })
    }

    pub fn empty() -> Self {
        Self {
            set: GlobSet::empty(),
            patterns: Vec::new(),
            fingerprints: HashSet::new(),
        }
    }

    /// Whether `path` is allowed through by a glob.
    pub fn allows(&self, path: &[u8]) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        self.set
            .is_match_candidate(&globset::Candidate::from_bytes(path))
    }

    /// Whether this exact finding is allowed through: by fingerprint, or
    /// by a path glob covering its path.
    pub fn allows_finding(&self, finding: &Finding) -> bool {
        self.fingerprints.contains(&finding.fingerprint) || self.allows(&finding.path)
    }

    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Scan(#[from] ScanError),
}

pub type Result<T, E = SecretsError> = std::result::Result<T, E>;

/// One file to scan: where it is reported as, and its chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileToScan {
    pub path: Vec<u8>,
    pub chunks: Vec<ObjectId>,
}

/// Every file under a tree (no folders, no symlinks), in walk order.
pub fn tree_files(store: &Store, root: ObjectId) -> Result<Vec<FileToScan>> {
    let mut out = Vec::new();
    let mut stack: Vec<(Vec<u8>, ObjectId)> = vec![(Vec::new(), root)];
    // No dedupe by tree id: two folders with identical contents share one
    // tree id, and both paths still have to be listed (and scanned).
    // Objects are hash-checked on read, so a tree cannot form a cycle.
    while let Some((prefix, tree_id)) = stack.pop() {
        let tree = store.get_tree(&tree_id)?;
        for entry in tree.entries() {
            let path = if prefix.is_empty() {
                entry.name().to_vec()
            } else {
                [prefix.as_slice(), b"/", entry.name()].concat()
            };
            match entry {
                Entry::File { chunks, .. } => out.push(FileToScan {
                    path,
                    chunks: chunks.clone(),
                }),
                Entry::Dir { tree, .. } => stack.push((path, *tree)),
                Entry::Symlink { .. } => {}
            }
        }
    }
    out.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(out)
}

/// The files under `root` that are new or changed compared with `base`
/// (every file when there is no base). Compared by chunk list at the same
/// path.
pub fn changed_files(
    store: &Store,
    base: Option<ObjectId>,
    root: ObjectId,
) -> Result<Vec<FileToScan>> {
    let current = tree_files(store, root)?;
    let Some(base_root) = base else {
        return Ok(current);
    };
    let base_map: HashMap<Vec<u8>, Vec<ObjectId>> = tree_files(store, base_root)?
        .into_iter()
        .map(|file| (file.path, file.chunks))
        .collect();
    Ok(current
        .into_iter()
        .filter(|file| base_map.get(&file.path) != Some(&file.chunks))
        .collect())
}

/// What a scan of the snapshots about to leave found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanOutcome {
    /// Findings the allow list doesn't cover: the push is blocked.
    pub blocked: Vec<Finding>,
    /// Findings an allow glob covers: reported, then let through.
    pub allowed: Vec<Finding>,
}

impl ScanOutcome {
    pub fn is_blocked(&self) -> bool {
        !self.blocked.is_empty()
    }
}

/// Scan one file's chunks from the store, streaming in windows so a file
/// of any size is fully scanned with bounded memory. Returns hit
/// templates (path-free) plus whether the file ran past
/// [`MAX_SCAN_BYTES`] and so has an unscanned tail.
fn scan_file_chunks(store: &Store, chunks: &[ObjectId]) -> Result<(Vec<HitTemplate>, bool)> {
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    let mut emit = |batch: Vec<HitTemplate>| {
        hits.extend(
            batch
                .into_iter()
                .filter(|hit| seen.insert((hit.line, hit.rule, hit.matched_hash))),
        )
    };
    let mut raw = Vec::new();
    let mut window = Vec::new();
    let mut mode = None;
    let mut line_base = 0;
    let mut emit_from = 0;
    let mut total = 0u64;
    let mut oversized = false;
    for chunk in chunks {
        let bytes = store.get(chunk)?;
        let take = bytes.len().min((MAX_SCAN_BYTES - total) as usize);
        total += take as u64;
        raw.extend_from_slice(&bytes[..take]);
        if mode.is_none() && raw.len() < BINARY_SNIFF {
            continue;
        }
        let mode = *mode.get_or_insert_with(|| classify(&raw[..BINARY_SNIFF]));
        let (decoded, consumed) = mode.decode(&raw, false);
        window.extend_from_slice(&decoded);
        raw.drain(..consumed);
        while window.len() > SCAN_WINDOW + SCAN_OVERLAP {
            emit(scan_slice(
                &window[..SCAN_WINDOW + SCAN_OVERLAP],
                mode,
                line_base,
                emit_from..SCAN_WINDOW,
            ));
            // Keep left context as well as lookahead so a fresh window
            // cannot introduce a new word boundary at the cut.
            let drain = SCAN_WINDOW - SCAN_OVERLAP;
            line_base += window[..drain].iter().filter(|&&b| b == b'\n').count();
            window.drain(..drain);
            emit_from = SCAN_OVERLAP;
        }
        if take < bytes.len() {
            oversized = true;
            break;
        }
    }
    let mode = mode.unwrap_or_else(|| classify(&raw));
    window.extend_from_slice(&mode.decode(&raw, true).0);
    emit(scan_slice(
        &window,
        mode,
        line_base,
        emit_from..window.len(),
    ));
    Ok((hits, oversized))
}

/// Scan `files` from the store. Reading goes through the store, so what is
/// scanned is exactly what would be sent. Identical content (same chunk
/// list) at several paths is scanned once and reported at every path.
pub fn scan_files(store: &Store, files: &[FileToScan], allow: &AllowList) -> Result<ScanOutcome> {
    let mut outcome = ScanOutcome::default();
    let mut cache: HashMap<Vec<ObjectId>, Vec<HitTemplate>> = HashMap::new();
    for file in files {
        let templates = match cache.get(&file.chunks) {
            Some(cached) => cached.clone(),
            None => {
                let (hits, oversized) = scan_file_chunks(store, &file.chunks)?;
                let mut hits = hits;
                if oversized {
                    hits.push(HitTemplate {
                        line: 1,
                        rule: "file-too-large",
                        preview: format!("file over {} bytes; tail unscanned", MAX_SCAN_BYTES),
                        len: 0,
                        matched_hash: *blake3::hash(b"file-too-large").as_bytes(),
                    });
                }
                cache.insert(file.chunks.clone(), hits.clone());
                hits
            }
        };
        for hit in templates {
            let finding = Finding {
                path: file.path.clone(),
                fingerprint: fingerprint_for(&file.path, hit.rule, &hit.matched_hash),
                line: hit.line,
                rule: hit.rule,
                preview: hit.preview,
                len: hit.len,
            };
            if allow.allows_finding(&finding) {
                outcome.allowed.push(finding);
            } else {
                outcome.blocked.push(finding);
            }
        }
    }
    outcome.blocked.sort_by(|a, b| {
        (a.path.as_slice(), a.line, a.rule).cmp(&(b.path.as_slice(), b.line, b.rule))
    });
    outcome.allowed.sort_by(|a, b| {
        (a.path.as_slice(), a.line, a.rule).cmp(&(b.path.as_slice(), b.line, b.rule))
    });
    // The same secret in the same version of a file is reported once, even
    // when several pushed snapshots contain that version.
    outcome.blocked.dedup();
    outcome.allowed.dedup();
    Ok(outcome)
}

/// Scan the snapshots being pushed (`pushed`, oldest first), compared with
/// the snapshot the remote had (`base`; `None` on a first push). Agent
/// session files are always scanned: transcripts copy `.env` contents
/// into themselves, and an unchanged transcript still leaves.
pub fn scan_snapshots(
    store: &Store,
    base: Option<ObjectId>,
    pushed: &[ObjectId],
    allow: &AllowList,
) -> Result<ScanOutcome> {
    let base_root = match base {
        Some(id) => Some(store.get_snapshot(&id)?.root),
        None => None,
    };
    let mut files: Vec<FileToScan> = Vec::new();
    let mut seen: HashSet<(Vec<u8>, Vec<ObjectId>)> = HashSet::new();
    let mut push = |file: FileToScan, files: &mut Vec<FileToScan>| {
        if seen.insert((file.path.clone(), file.chunks.clone())) {
            files.push(file);
        }
    };
    for id in pushed {
        let snapshot = store.get_snapshot(id)?;
        for file in changed_files(store, base_root, snapshot.root)? {
            push(file, &mut files);
        }
        if let Some(sessions) = snapshot.sessions {
            for file in tree_files(store, sessions)? {
                push(file, &mut files);
            }
        }
    }
    scan_files(store, &files, allow)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    use proptest::prelude::*;
    use tidepack_core::{CaptureMethod, Encode, Entry, ObjectId, RefName, Snapshot, TreeBuilder};
    use tidepack_store::{CommitRequest, InitParams, RefUpdate, SnapshotRow, Store, WriteTxn};
    use tidepack_testkit::TestEnv;

    use super::*;

    /// Fake credentials built at runtime from pieces, so no scanner (ours
    /// included, or a forge's push protection) sees a literal secret here.
    fn fake(rule: &str) -> String {
        match rule {
            "private-key" => "-----BEGIN ".to_owned() + "RSA " + "PRIVATE KEY-----",
            "aws-access-key-id" => format!("{}{}", "AKIA", "A".repeat(16)),
            "github-token" => format!("{}{}", "ghp_", "a1".repeat(18)),
            "github-fine-grained-pat" => format!("{}{}", "github_pat_", "b2".repeat(30)),
            "gitlab-token" => format!("{}{}", "glpat-", "c3".repeat(10)),
            "slack-token" => format!("{}{}", "xoxb-", "d4-".repeat(4)),
            "stripe-live-key" => format!("{}{}", "sk_live_", "e5".repeat(10)),
            "anthropic-key" => format!("{}{}", "sk-ant-", "f6".repeat(10)),
            "openai-key" => format!("{}{}", "sk-", "g7".repeat(16)),
            "google-api-key" => format!("{}{}", "AIza", "h8".repeat(17) + "i"),
            "npm-token" => format!("{}{}", "npm_", "j9".repeat(18)),
            "url-credentials" => format!("{}://user:{}@example.com/x", "https", "k0".repeat(4)),
            "age-secret-key" => format!("{}{}", "AGE-SECRET-KEY-1", "L".repeat(58)),
            // {"alg":"HS256"} and {"sub":"1"} base64url-wrapped.
            "jwt" => "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signaturepart".to_owned(),
            "authorization-header" => {
                format!("{} {}", "Authorization: Bearer", "t1".repeat(10))
            }
            "generic-assignment" => format!("{}{}", "password = ", "xK9mQ2vL8pR4nW7z"),
            other => panic!("unknown rule {other}"),
        }
    }

    #[test]
    fn rules_match_samples() {
        let rows: &[(&str, &str)] = &[
            ("private-key", "const k = \""),
            ("aws-access-key-id", "key "),
            ("github-token", "t="),
            ("github-fine-grained-pat", "t="),
            ("gitlab-token", "t="),
            ("slack-token", "s "),
            ("stripe-live-key", "s="),
            ("anthropic-key", "a "),
            ("openai-key", "o "),
            ("google-api-key", "g "),
            ("npm-token", "n "),
            ("url-credentials", "u "),
            ("age-secret-key", "k "),
            ("jwt", "t="),
            ("authorization-header", "h: "),
            ("generic-assignment", "c: "),
        ];
        for (rule, prefix) in rows {
            let text = format!("{prefix}{}\n", fake(rule));
            let findings = scan_bytes(b"f.txt", text.as_bytes());
            assert!(
                findings.iter().any(|finding| finding.rule == *rule),
                "{rule} did not match {:?}: {findings:?}",
                text
            );
        }
        // Near misses don't match.
        let misses: Vec<String> = vec![
            format!("{}{}", "AKIA", "A".repeat(15)),
            format!("{}{}", "ghp_", "a".repeat(35)),
            format!("{}{}", "sk_live_", "e".repeat(19)),
            format!("{}{}", "AIza", "h".repeat(34)),
            "-----BEGIN CERTIFICATE-----".to_owned(),
            format!("{}://user@x/", "https"),
            // A JWT shape whose header does not decode to JSON with "alg".
            "eyJub3Rqc29u.eyJub3Rqc29u.signaturepart".to_owned(),
            // Placeholder / low-entropy generic values stay quiet.
            "password = changeme123".to_owned(),
            "api_key = aaaaaaaa".to_owned(),
        ];
        for text in misses {
            assert!(
                scan_bytes(b"f.txt", text.as_bytes()).is_empty(),
                "near miss matched: {text:?}"
            );
        }
        // anthropic wins over openai on the same bytes.
        let both = scan_bytes(b"f.txt", fake("anthropic-key").as_bytes());
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].rule, "anthropic-key");
        assert_eq!(both[0].preview, "sk-a… (27 chars)");
        // Line numbers.
        let text = format!("one\ntwo {}\nthree\n", fake("aws-access-key-id"));
        let findings = scan_bytes(b"f.txt", text.as_bytes());
        assert_eq!(findings[0].line, 2);
    }

    #[test]
    fn binary_skipped_except_private_key() {
        let mut bytes = vec![0u8, 1, 2, 0];
        bytes.extend_from_slice(fake("aws-access-key-id").as_bytes());
        bytes.extend_from_slice(b"\n");
        bytes.extend_from_slice(fake("private-key").as_bytes());
        let findings = scan_bytes(b"blob.bin", &bytes);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].rule, "private-key");
        // The single-slice helper caps at SCAN_CAP; whole files are
        // streamed by scan_files (see secret_past_eight_mib_is_scanned).
        let mut big = vec![b'a'; SCAN_CAP];
        big.extend_from_slice(fake("aws-access-key-id").as_bytes());
        assert!(scan_bytes(b"big.txt", &big).is_empty());
    }

    fn store(env: &TestEnv) -> Store {
        let identity = age::pq::Identity::generate();
        Store::init(
            &env.paths(),
            InitParams {
                workspace_name: "shop-api".to_owned(),
                chunk: tidepack_chunk::ChunkParams::default(),
                recipients: vec![Box::new(identity.to_public())],
            },
        )
        .unwrap()
    }

    fn write(root: &Path, path: &str, content: &[u8]) {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    /// A folder's files: path components and bytes.
    type Files = Vec<(Vec<String>, Vec<u8>)>;

    /// Every file under `root`, as its components and bytes.
    fn collect(root: &Path) -> Files {
        fn walk(dir: &Path, prefix: &[String], out: &mut Files) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let mut parts = prefix.to_vec();
                parts.push(entry.file_name().to_string_lossy().into_owned());
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, &parts, out);
                } else {
                    out.push((parts, fs::read(path).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, &[], &mut out);
        out.sort();
        out
    }

    /// Build and put the tree for `prefix` from `files`.
    fn build_tree(txn: &WriteTxn, files: &Files, prefix: &[String]) -> ObjectId {
        let mut builder = TreeBuilder::new();
        let mut dirs: BTreeMap<String, Files> = BTreeMap::new();
        for (parts, content) in files {
            if !parts.starts_with(prefix) || parts.len() <= prefix.len() {
                continue;
            }
            let name = &parts[prefix.len()];
            if parts.len() == prefix.len() + 1 {
                let chunk = txn.put(tidepack_core::ObjectKind::Chunk, content).unwrap();
                builder
                    .add(Entry::File {
                        name: name.as_bytes().to_vec(),
                        perm: 0o644,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                        size: content.len() as u64,
                        chunks: vec![chunk],
                    })
                    .unwrap();
            } else {
                dirs.entry(name.clone())
                    .or_default()
                    .push((parts.clone(), content.clone()));
            }
        }
        for (name, inside) in dirs {
            let mut deeper = prefix.to_vec();
            deeper.push(name.clone());
            let tree = build_tree(txn, &inside, &deeper);
            builder
                .add(Entry::Dir {
                    name: name.as_bytes().to_vec(),
                    perm: 0o755,
                    tree,
                })
                .unwrap();
        }
        let bytes = builder.build().unwrap().encode();
        txn.put(tidepack_core::ObjectKind::Tree, &bytes).unwrap()
    }

    /// Commit a snapshot of the folder now, on `main`.
    fn snap(store: &Store, ws: &Path, sessions: Option<ObjectId>) -> ObjectId {
        let main = RefName::parse("main").unwrap();
        let current = store.db().read_ref(&main, store.crypto()).unwrap();
        let txn = store.begin_write().unwrap();
        let root = build_tree(&txn, &collect(ws), &[]);
        let parents = current
            .as_ref()
            .map(|state| vec![state.snapshot])
            .unwrap_or_default();
        let snapshot = Snapshot {
            root,
            parents: parents.clone(),
            created_at_ms: 1_700_000_000_000,
            method: CaptureMethod::Hook,
            machine_id: "machine-1".to_owned(),
            machine_name: "laptop".to_owned(),
            message: "test".to_owned(),
            workspace_path: ws.as_os_str().as_encoded_bytes().to_vec(),
            sessions,
            tool_version: "test".to_owned(),
        };
        let bytes = snapshot.encode();
        let id = txn
            .put(tidepack_core::ObjectKind::Snapshot, &bytes)
            .unwrap();
        let outcome = txn
            .commit(CommitRequest {
                snapshot: Some(SnapshotRow {
                    id,
                    root,
                    first_parent: parents.first().copied(),
                    log_parent: parents.first().copied(),
                    created_at_ms: snapshot.created_at_ms,
                    machine_name: snapshot.machine_name.clone(),
                    message: snapshot.message.clone(),
                    method: snapshot.method,
                }),
                ref_update: Some(RefUpdate {
                    name: main,
                    expect_version: current.map(|state| state.version),
                    new_snapshot: id,
                    ownership: None,
                }),
                ..CommitRequest::default()
            })
            .unwrap();
        assert!(matches!(
            outcome,
            tidepack_store::CommitOutcome::Committed { .. }
        ));
        id
    }

    /// Put one file's bytes in the store as a one-file tree; returns its id.
    fn put_tree(store: &Store, name: &[u8], content: &[u8]) -> ObjectId {
        let txn: WriteTxn = store.begin_write().unwrap();
        let chunk = txn.put(tidepack_core::ObjectKind::Chunk, content).unwrap();
        let mut builder = tidepack_core::TreeBuilder::new();
        builder
            .add(tidepack_core::Entry::File {
                name: name.to_vec(),
                perm: 0o644,
                mtime_sec: 0,
                mtime_nsec: 0,
                size: content.len() as u64,
                chunks: vec![chunk],
            })
            .unwrap();
        let bytes = builder.build().unwrap().encode();
        let id = txn.put(tidepack_core::ObjectKind::Tree, &bytes).unwrap();
        txn.commit(tidepack_store::CommitRequest::default())
            .unwrap();
        id
    }

    #[test]
    fn scans_only_changed_files() {
        let env = TestEnv::new();
        let ws = env.workspace("shop-api");
        let store = store(&env);
        write(&ws, "secret.txt", fake("aws-access-key-id").as_bytes());
        write(&ws, "clean.txt", b"fine\n");
        let first = snap(&store, &ws, None);
        // Change only the clean file; the secret file is unchanged since
        // the base (what the remote already has), so it isn't rescanned.
        write(&ws, "clean.txt", b"changed\n");
        let second = snap(&store, &ws, None);
        let outcome = scan_snapshots(&store, Some(first), &[second], &AllowList::empty()).unwrap();
        assert!(outcome.blocked.is_empty(), "{outcome:?}");
        // Change the secret file: now it is scanned and reported.
        write(&ws, "secret.txt", fake("github-token").as_bytes());
        let third = snap(&store, &ws, None);
        let outcome = scan_snapshots(&store, Some(second), &[third], &AllowList::empty()).unwrap();
        assert_eq!(outcome.blocked.len(), 1, "{outcome:?}");
        assert_eq!(outcome.blocked[0].path, b"secret.txt");
        assert_eq!(outcome.blocked[0].rule, "github-token");
    }

    #[test]
    fn scans_identical_tree_at_a_new_path() {
        let env = TestEnv::new();
        let ws = env.workspace("shop-api");
        let store = store(&env);
        write(&ws, "a/secret.txt", fake("aws-access-key-id").as_bytes());
        let base = snap(&store, &ws, None);
        // `0/` has the same contents as `a/`, so both share one tree id.
        // The new path must still be scanned even though `a/**` is allowed.
        write(&ws, "0/secret.txt", fake("aws-access-key-id").as_bytes());
        let next = snap(&store, &ws, None);
        let allow = AllowList::new(&["a/**".to_owned()]).unwrap();
        let outcome = scan_snapshots(&store, Some(base), &[next], &allow).unwrap();
        assert_eq!(outcome.blocked.len(), 1, "{outcome:?}");
        assert_eq!(outcome.blocked[0].path, b"0/secret.txt");
    }

    #[test]
    fn utf16_files_are_scanned() {
        for big_endian in [false, true] {
            let env = TestEnv::new();
            let ws = env.workspace("shop-api");
            let store = store(&env);
            let text = format!("token {}\n", fake("aws-access-key-id"));
            let mut bytes = Vec::new();
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
                if big_endian {
                    let n = bytes.len();
                    bytes.swap(n - 2, n - 1);
                }
            }
            write(&ws, "creds.txt", &bytes);
            let head = snap(&store, &ws, None);
            let outcome = scan_snapshots(&store, None, &[head], &AllowList::empty()).unwrap();
            assert_eq!(
                outcome.blocked.len(),
                1,
                "big_endian={big_endian}: {outcome:?}"
            );
            assert_eq!(outcome.blocked[0].rule, "aws-access-key-id");
        }
    }

    /// Store `parts` as chunks and return their ids, for multi-chunk
    /// file tests (the store caps one chunk at 4 MiB).
    fn put_chunks(store: &Store, parts: &[Vec<u8>]) -> Vec<ObjectId> {
        let txn = store.begin_write().unwrap();
        let ids: Vec<ObjectId> = parts
            .iter()
            .map(|part| txn.put(tidepack_core::ObjectKind::Chunk, part).unwrap())
            .collect();
        txn.commit(tidepack_store::CommitRequest::default())
            .unwrap();
        ids
    }

    #[test]
    fn secret_past_eight_mib_is_scanned() {
        let env = TestEnv::new();
        let store = store(&env);
        let filler = vec![b'a'; 3 * 1024 * 1024];
        let mut tail = b"\n".to_vec();
        tail.extend_from_slice(fake("aws-access-key-id").as_bytes());
        tail.push(b'\n');
        let chunks = put_chunks(&store, &[filler.clone(), filler.clone(), filler, tail]);
        let file = FileToScan {
            path: b"big.txt".to_vec(),
            chunks,
        };
        let outcome = scan_files(&store, &[file], &AllowList::empty()).unwrap();
        assert_eq!(outcome.blocked.len(), 1, "{outcome:?}");
        assert_eq!(outcome.blocked[0].path, b"big.txt");
    }

    #[test]
    fn secret_straddling_scan_window_is_scanned_once() {
        let env = TestEnv::new();
        let ws = env.workspace("shop-api");
        let store = store(&env);
        let token = fake("github-token");
        let mut content = vec![b'a'; SCAN_WINDOW - 5];
        content.push(b'\n');
        content.extend_from_slice(token.as_bytes());
        content.extend_from_slice(&vec![b'b'; SCAN_OVERLAP + 4096]);
        write(&ws, "wide.txt", &content);
        let head = snap(&store, &ws, None);
        let outcome = scan_snapshots(&store, None, &[head], &AllowList::empty()).unwrap();
        assert_eq!(outcome.blocked.len(), 1, "{outcome:?}");
        assert_eq!(outcome.blocked[0].rule, "github-token");
    }

    #[test]
    fn machine_identity_is_reported_at_its_path() {
        use age::secrecy::ExposeSecret;
        let env = TestEnv::new();
        let store = store(&env);
        let ws = env.workspace("example");
        let identity = tidepack_store::load_or_create_identity(env.paths().config_dir()).unwrap();
        write(
            &ws,
            "private.txt",
            identity.to_string().expose_secret().as_bytes(),
        );
        write(
            &ws,
            "public.txt",
            identity.to_public().to_string().as_bytes(),
        );
        let head = snap(&store, &ws, None);
        let outcome = scan_snapshots(&store, None, &[head], &AllowList::empty()).unwrap();
        assert_eq!(outcome.blocked.len(), 1);
        let finding = &outcome.blocked[0];
        assert_eq!(
            (&finding.path[..], finding.rule),
            (&b"private.txt"[..], "age-secret-key")
        );
        assert_eq!(finding.len, identity.to_string().expose_secret().len());
    }

    #[test]
    fn multilingual_scan_reports_the_same_lines_and_fingerprints_in_each_encoding() {
        let env = TestEnv::new();
        let store = store(&env);
        let token = format!("{}{}", "ghp_", "abcd0123456789".repeat(3));
        let record = format!("{}\napi_key = {token}\n", "《上冊》🌊".repeat(50));
        let text = record.repeat(1600);
        let path = b"report.txt";
        let expected = scan_bytes(path, token.as_bytes()).pop().unwrap();
        for big_endian in [false, true] {
            let bytes: Vec<_> = std::iter::once(0xfeff)
                .chain(text.encode_utf16())
                .flat_map(|u| {
                    if big_endian {
                        u.to_be_bytes()
                    } else {
                        u.to_le_bytes()
                    }
                })
                .collect();
            let parts = bytes.chunks(87_101).map(<[u8]>::to_vec).collect::<Vec<_>>();
            let file = FileToScan {
                path: path.to_vec(),
                chunks: put_chunks(&store, &parts),
            };
            let report = scan_files(&store, &[file], &AllowList::empty()).unwrap();
            assert_eq!(report.blocked.len(), 1600);
            for (i, finding) in report.blocked.iter().enumerate() {
                assert_eq!(finding.rule, "github-token");
                assert_eq!(finding.line, (i + 1) * 2);
                assert_eq!(finding.fingerprint, expected.fingerprint);
            }
        }
    }

    #[test]
    fn identical_content_reports_every_path() {
        let env = TestEnv::new();
        let ws = env.workspace("shop-api");
        let store = store(&env);
        write(&ws, "a/s.txt", fake("aws-access-key-id").as_bytes());
        write(&ws, "b/s.txt", fake("aws-access-key-id").as_bytes());
        let head = snap(&store, &ws, None);
        let outcome = scan_snapshots(&store, None, &[head], &AllowList::empty()).unwrap();
        let mut paths: Vec<&[u8]> = outcome.blocked.iter().map(|f| f.path.as_slice()).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![b"a/s.txt".as_slice(), b"b/s.txt".as_slice()],
            "{outcome:?}"
        );
    }

    #[test]
    fn fingerprint_allow_is_exact() {
        let env = TestEnv::new();
        let ws = env.workspace("shop-api");
        let store = store(&env);
        write(&ws, "config.txt", fake("aws-access-key-id").as_bytes());
        let head = snap(&store, &ws, None);
        let first = scan_snapshots(&store, None, &[head], &AllowList::empty()).unwrap();
        assert_eq!(first.blocked.len(), 1, "{first:?}");
        let fingerprint = first.blocked[0].fingerprint.clone();
        assert!(
            fingerprint.starts_with("config.txt::aws-access-key-id::"),
            "{fingerprint}"
        );
        let allow = AllowList::new(&[fingerprint]).unwrap();
        let allowed = scan_snapshots(&store, None, &[head], &allow).unwrap();
        assert!(allowed.blocked.is_empty(), "{allowed:?}");
        assert_eq!(allowed.allowed.len(), 1, "{allowed:?}");

        // A different secret at the same path is not covered.
        write(&ws, "config.txt", fake("github-token").as_bytes());
        let head = snap(&store, &ws, None);
        let blocked = scan_snapshots(&store, None, &[head], &allow).unwrap();
        assert_eq!(blocked.blocked.len(), 1, "{blocked:?}");
        assert_eq!(blocked.blocked[0].rule, "github-token");
    }

    #[test]
    fn always_scans_sessions() {
        let env = TestEnv::new();
        let ws = env.workspace("shop-api");
        let store = store(&env);
        write(&ws, "clean.txt", b"fine\n");
        let sessions = put_tree(
            &store,
            b"transcript.jsonl",
            fake("anthropic-key").as_bytes(),
        );
        let first = snap(&store, &ws, Some(sessions));
        // A later snapshot with the same sessions tree: sessions are
        // scanned again even though neither tree changed relative to base.
        write(&ws, "clean.txt", b"changed\n");
        let second = snap(&store, &ws, Some(sessions));
        let outcome = scan_snapshots(&store, Some(first), &[second], &AllowList::empty()).unwrap();
        assert_eq!(outcome.blocked.len(), 1, "{outcome:?}");
        assert_eq!(outcome.blocked[0].path, b"transcript.jsonl");
        assert_eq!(outcome.blocked[0].rule, "anthropic-key");
    }

    #[test]
    fn allow_glob_suppresses_but_notes() {
        let env = TestEnv::new();
        let ws = env.workspace("shop-api");
        let store = store(&env);
        write(
            &ws,
            "fixtures/sample.txt",
            fake("aws-access-key-id").as_bytes(),
        );
        write(&ws, "src/config.ts", fake("openai-key").as_bytes());
        let head = snap(&store, &ws, None);
        let allow =
            AllowList::new(&["fixtures/**".to_owned(), "src/config.ts".to_owned()]).unwrap();
        let outcome = scan_snapshots(&store, None, &[head], &allow).unwrap();
        assert!(outcome.blocked.is_empty(), "{outcome:?}");
        assert_eq!(outcome.allowed.len(), 2, "{outcome:?}");
        // Without the allow list both are blocked.
        let outcome = scan_snapshots(&store, None, &[head], &AllowList::empty()).unwrap();
        assert_eq!(outcome.blocked.len(), 2, "{outcome:?}");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        #[test]
        fn output_never_contains_secret(
            rule in 0usize..12,
            tail in "[A-Z0-9]{8,40}",
        ) {
            let names = [
                "private-key", "aws-access-key-id", "github-token",
                "github-fine-grained-pat", "gitlab-token", "slack-token",
                "stripe-live-key", "anthropic-key", "openai-key",
                "google-api-key", "npm-token", "url-credentials",
            ];
            let mut secret = fake(names[rule]);
            // Vary the random middle for the prefix-shaped rules.
            if secret.len() > 16 && names[rule] != "private-key" && names[rule] != "url-credentials" {
                let at = secret.len() - 4;
                secret.replace_range(at..at + 4, &tail[..4]);
            }
            if names[rule] == "url-credentials" {
                secret.truncate(secret.find('@').unwrap() + 1);
            }
            let text = format!("value = {secret} end\n");
            let findings = scan_bytes(b"f.txt", text.as_bytes());
            prop_assert_eq!(findings.len(), 1);
            for finding in findings {
                prop_assert_eq!(finding.rule, names[rule]);
                let shown = finding.line_text();
                prop_assert_eq!(shown, format!("f.txt:1  {}  {}… ({} chars)", names[rule], &secret[..4], secret.len()));
            }
        }
    }
}
