//! Unified transactional edit journal and conflict-checked `undo` engine.
//!
//! Records committed multi-file mutations across `block_edit`, `ast_edit(apply: true)`,
//! and `lsp_rename(apply: true)`, allowing safe reversal with SHA-256 conflict detection,
//! `dry_run` preview, `force` override, pre-undo state rollback if an I/O error occurs
//! mid-apply, and optional durable disk persistence so `undo` survives server restarts
//! and CLI recovery.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::types::{RebarError, RebarResult};

mod selective;

/// Maximum number of recorded transactions retained per workspace journal.
const MAX_TRANSACTIONS: usize = 100;

/// Maximum total bytes of deduplicated pre-edit blobs persisted on disk per workspace journal.
const MAX_PERSISTED_BYTES: usize = 64 * 1024 * 1024;

/// Compute the lowercase 64-character hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn is_journal_disabled(value: &str) -> bool {
    let normalized = value.trim();
    normalized.eq_ignore_ascii_case("0")
        || normalized.eq_ignore_ascii_case("false")
        || normalized.eq_ignore_ascii_case("off")
        || normalized.eq_ignore_ascii_case("no")
}

fn non_empty_os_path(value: Option<&OsStr>) -> Option<PathBuf> {
    let raw = value?;
    if raw.is_empty() || raw.to_str().is_some_and(|text| text.trim().is_empty()) {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn platform_default_journals_base() -> Option<PathBuf> {
    dirs::data_local_dir()
        .map(|d| d.join("rebar").join("journals"))
        .or_else(|| {
            dirs::home_dir().map(|h| {
                h.join(".local")
                    .join("share")
                    .join("rebar")
                    .join("journals")
            })
        })
}

fn resolve_journal_dir_with(
    workspace_cwd: &Path,
    journal_env: Option<&str>,
    dir_env: Option<&OsStr>,
    default_base: Option<PathBuf>,
) -> Option<PathBuf> {
    if journal_env.is_some_and(is_journal_disabled) {
        return None;
    }
    let base = non_empty_os_path(dir_env).or(default_base)?;
    let canonical = fs::canonicalize(workspace_cwd).unwrap_or_else(|_| workspace_cwd.to_path_buf());
    let digest = sha256_hex(canonical.to_string_lossy().as_bytes());
    let workspace_key = &digest[..16];
    Some(base.join(workspace_key))
}

/// Resolve the default persistent journal directory for `workspace_cwd`.
///
/// Returns `None` when disk persistence is explicitly disabled via `REBAR_JOURNAL`
/// (`0`, `false`, `off`, or `no`, case-insensitive) or when no base directory can be determined.
/// Honors `REBAR_JOURNAL_DIR` when set and non-empty as the base directory override; otherwise
/// defaults to `<data_local_dir>/rebar/journals` (falling back to `~/.local/share/rebar/journals`).
/// Appends a deterministic 16-hex-character subdirectory derived from the canonicalized
/// `workspace_cwd` path.
pub fn default_journal_dir(workspace_cwd: &Path) -> Option<PathBuf> {
    let journal_env = std::env::var("REBAR_JOURNAL").ok();
    let dir_env = std::env::var_os("REBAR_JOURNAL_DIR");
    resolve_journal_dir_with(
        workspace_cwd,
        journal_env.as_deref(),
        dir_env.as_deref(),
        platform_default_journals_base(),
    )
}

/// Single file-level mutation recorded as part of a workspace edit transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMutation {
    /// Canonical/absolute path of the file prior to the edit.
    pub original_path: PathBuf,
    /// Destination path when the mutation moved/renamed the file (`MV` / LSP `RenameFile`).
    pub new_path: Option<PathBuf>,
    /// Pre-transaction raw file bytes, or `None` if the transaction created the file.
    pub before_bytes: Option<Vec<u8>>,
    /// Pre-transaction Unix permission mode bits, if known.
    pub before_mode: Option<u32>,
    /// Lowercase SHA-256 hex digest of post-transaction bytes at `new_path` (or `original_path`),
    /// or `None` when the file was deleted.
    pub after_hash: Option<String>,
    /// `true` when the file was deleted by the transaction (`REM` / LSP `DeleteFile`).
    pub deleted: bool,
}

impl FileMutation {
    fn is_distinct_move(&self) -> bool {
        self.new_path
            .as_deref()
            .is_some_and(|dest| dest != self.original_path.as_path())
    }

    fn post_path(&self) -> &Path {
        if self.is_distinct_move() {
            self.new_path
                .as_deref()
                .unwrap_or(self.original_path.as_path())
        } else {
            self.original_path.as_path()
        }
    }
}

/// Public summary of a recorded edit transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionSummary {
    pub id: String,
    pub tool: String,
    pub summary: String,
    pub timestamp_unix: u64,
    pub reverted: bool,
    pub files: Vec<String>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// Arguments for the `undo` tool (excluding `workspace`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UndoArgs {
    /// Specific transaction ID to revert (e.g. `"tx_1"`). Defaults to latest non-reverted tx.
    #[serde(default)]
    pub tx_id: Option<String>,
    /// When `true`, list recorded transactions without mutating any files.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub list: bool,
    /// When `true`, validate conflicts and preview planned actions without modifying disk.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub dry_run: bool,
    /// When `true`, overwrite newer conflicting changes on disk.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub force: bool,
    /// Preserve later changes to other lines of eligible in-place text edits.
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub preserve_edits: bool,
}

/// Result returned by [`EditJournal::undo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoOutcome {
    pub tx_id: String,
    pub summary: String,
    pub dry_run: bool,
    /// Files written, recreated, or moved back to their pre-transaction location.
    pub restored_paths: Vec<PathBuf>,
    /// Files removed because the transaction created them or moved them to a new path.
    pub deleted_paths: Vec<PathBuf>,
    /// Human-readable summary of the list, preview, or completed reversal.
    pub text: String,
}

#[derive(Debug, Clone)]
enum BeforePayload {
    /// File did not exist prior to the transaction (created by the transaction).
    Created,
    /// Pre-transaction raw bytes kept in memory (in-memory journals or unpersisted fallback).
    InMemory(Vec<u8>),
    /// Pre-transaction raw bytes persisted under `<journal_dir>/blobs/<sha256_hex>`.
    PersistedBlob(String),
}

#[derive(Debug, Clone)]
struct JournalMutation {
    original_path: PathBuf,
    new_path: Option<PathBuf>,
    before: BeforePayload,
    before_mode: Option<u32>,
    after_hash: Option<String>,
    edited_lines: selective::LineStamps,
    deleted: bool,
}

impl JournalMutation {
    fn from_in_memory(m: FileMutation, budget: &mut usize) -> Self {
        let edited_lines = selective::capture(&m, budget).unwrap_or_default();
        let before = match m.before_bytes {
            Some(bytes) => BeforePayload::InMemory(bytes),
            None => BeforePayload::Created,
        };
        Self {
            original_path: m.original_path,
            new_path: m.new_path,
            before,
            before_mode: m.before_mode,
            after_hash: m.after_hash,
            edited_lines,
            deleted: m.deleted,
        }
    }

    fn is_distinct_move(&self) -> bool {
        self.new_path
            .as_deref()
            .is_some_and(|dest| dest != self.original_path.as_path())
    }

    fn post_path(&self) -> &Path {
        if self.is_distinct_move() {
            self.new_path
                .as_deref()
                .unwrap_or(self.original_path.as_path())
        } else {
            self.original_path.as_path()
        }
    }

    fn blob_hash(&self) -> Option<&str> {
        match &self.before {
            BeforePayload::PersistedBlob(hash) => Some(hash.as_str()),
            BeforePayload::Created | BeforePayload::InMemory(_) => None,
        }
    }

    fn to_persisted(&self) -> PersistedMutation {
        PersistedMutation {
            original_path: self.original_path.clone(),
            new_path: self.new_path.clone(),
            before_blob_hash: self.blob_hash().map(ToString::to_string),
            before_mode: self.before_mode,
            after_hash: self.after_hash.clone(),
            edited_lines: self.edited_lines.clone(),
            deleted: self.deleted,
        }
    }
}

#[derive(Debug, Clone)]
struct Transaction {
    id: String,
    seq: u64,
    tool: String,
    summary: String,
    timestamp_unix: u64,
    reverted: bool,
    mutations: Vec<JournalMutation>,
    persisted: bool,
}

#[derive(Debug, Clone)]
struct HydratedTransaction {
    id: String,
    tool: String,
    summary: String,
    mutations: Vec<FileMutation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedTransaction {
    id: String,
    seq: u64,
    tool: String,
    summary: String,
    timestamp_unix: u64,
    #[serde(default)]
    reverted: bool,
    mutations: Vec<PersistedMutation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedMutation {
    original_path: PathBuf,
    #[serde(default)]
    new_path: Option<PathBuf>,
    #[serde(default)]
    before_blob_hash: Option<String>,
    #[serde(default)]
    before_mode: Option<u32>,
    #[serde(default)]
    after_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    edited_lines: selective::LineStamps,
    #[serde(default)]
    deleted: bool,
}

#[derive(Debug, Clone)]
struct PersistenceConfig {
    dir: PathBuf,
    max_persisted_bytes: usize,
}

#[derive(Debug, Default)]
struct JournalInner {
    next_id: u64,
    transactions: VecDeque<Transaction>,
    blob_sizes: HashMap<String, u64>,
}

/// Thread-safe per-workspace edit transaction journal with optional durable disk persistence.
#[derive(Debug)]
pub struct EditJournal {
    persistence: Option<PersistenceConfig>,
    max_transactions: usize,
    inner: Mutex<JournalInner>,
}

impl Default for EditJournal {
    fn default() -> Self {
        Self::new()
    }
}

impl EditJournal {
    /// Create an empty purely in-memory edit journal.
    pub fn new() -> Self {
        Self {
            persistence: None,
            max_transactions: MAX_TRANSACTIONS,
            inner: Mutex::new(JournalInner::default()),
        }
    }

    /// Open or initialize a disk-persisted edit journal rooted at `journal_dir`.
    ///
    /// If `journal_dir` does not yet exist, initializes an empty persistent journal and creates
    /// the directory lazily on the first recorded transaction. Existing valid `tx_<N>.json`
    /// records are loaded in ascending `seq` order while stray `.tmp` and corrupt JSON files
    /// are safely skipped.
    ///
    /// # Errors
    ///
    /// Returns [`RebarError::Io`] if `journal_dir` exists but cannot be read as a directory.
    pub fn with_persistence(journal_dir: PathBuf) -> RebarResult<Self> {
        Self::with_persistence_limits(journal_dir, MAX_TRANSACTIONS, MAX_PERSISTED_BYTES)
    }

    /// Open or initialize a disk-persisted edit journal with explicit retention bounds.
    pub(crate) fn with_persistence_limits(
        journal_dir: PathBuf,
        max_transactions: usize,
        max_persisted_bytes: usize,
    ) -> RebarResult<Self> {
        let inner = load_persisted_journal(&journal_dir, max_transactions)?;
        Ok(Self {
            persistence: Some(PersistenceConfig {
                dir: journal_dir,
                max_persisted_bytes,
            }),
            max_transactions,
            inner: Mutex::new(inner),
        })
    }

    /// Return the disk persistence directory when persistence is enabled, or `None` for
    /// in-memory journals.
    pub fn persistence_dir(&self) -> Option<&Path> {
        self.persistence.as_ref().map(|cfg| cfg.dir.as_path())
    }

    /// Record a committed transaction's mutations and return its sequential ID (`"tx_N"`).
    ///
    /// Returns `None` when `mutations` is empty. Retains at most the configured transaction
    /// count (default 100) and persisted blob byte budget (default 64 MiB). When disk
    /// persistence is enabled, non-fatal I/O errors or transactions exceeding the byte budget
    /// are logged to stderr and retained in memory so edits are never disrupted.
    pub fn record(
        &self,
        tool: impl Into<String>,
        summary: impl Into<String>,
        mutations: Vec<FileMutation>,
    ) -> Option<String> {
        if mutations.is_empty() {
            return None;
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.next_id += 1;
        let seq = inner.next_id;
        let tool = tool.into();
        let summary = summary.into();
        let timestamp_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());

        let mut budget = selective::LINE_BUDGET;
        let mut tx = Transaction {
            id: format!("tx_{seq}"),
            seq,
            tool,
            summary,
            timestamp_unix,
            reverted: false,
            mutations: mutations
                .into_iter()
                .map(|m| JournalMutation::from_in_memory(m, &mut budget))
                .collect(),
            persisted: false,
        };
        if let Some(cfg) = &self.persistence {
            try_persist_transaction(cfg, &mut inner, &mut tx);
        }

        let id = tx.id.clone();
        let just_persisted = tx.persisted;
        inner.transactions.push_back(tx);

        prune_journal(
            &mut inner,
            self.max_transactions,
            self.persistence.as_ref(),
            just_persisted,
        );

        Some(id)
    }

    /// Return summaries of recorded transactions, newest first, with display paths relative to `cwd`.
    pub fn list(&self, cwd: &Path) -> Vec<TransactionSummary> {
        let inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let canonical_cwd = fs::canonicalize(cwd).ok();
        inner
            .transactions
            .iter()
            .rev()
            .map(|tx| summarize_transaction(tx, cwd, canonical_cwd.as_deref()))
            .collect()
    }

    /// Format recorded transactions as a concise human-readable list.
    pub fn format_list(&self, cwd: &Path) -> String {
        let summaries = self.list(cwd);
        if summaries.is_empty() {
            return "No recorded edit transactions in this workspace.".to_string();
        }
        let mut out = format!("Recorded edit transactions ({}):", summaries.len());
        for tx in &summaries {
            let status = if tx.reverted { " [reverted]" } else { "" };
            let file_label = if tx.files.len() == 1 { "file" } else { "files" };
            let _ = write!(
                &mut out,
                "\n- {} [{}]{}: {} ({} {}: {})",
                tx.id,
                tx.tool,
                status,
                tx.summary,
                tx.files.len(),
                file_label,
                tx.files.join(", ")
            );
        }
        out
    }

    /// List, preview (`dry_run`), or apply reversal of a recorded transaction.
    pub fn undo(&self, cwd: &Path, args: &UndoArgs) -> RebarResult<UndoOutcome> {
        if args.preserve_edits && args.force {
            return Err(RebarError::InvalidInput(
                "preserve_edits and force are mutually exclusive.".into(),
            ));
        }
        if args.list {
            return Ok(UndoOutcome {
                tx_id: String::new(),
                summary: String::new(),
                dry_run: true,
                restored_paths: Vec::new(),
                deleted_paths: Vec::new(),
                text: self.format_list(cwd),
            });
        }

        let canonical_cwd = fs::canonicalize(cwd).ok();
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);

        let target_idx = match args.tx_id.as_deref() {
            Some(requested_id) => {
                let Some(idx) = inner
                    .transactions
                    .iter()
                    .position(|tx| tx.id == requested_id)
                else {
                    return Err(RebarError::NotFound(format!(
                        "Transaction '{requested_id}' not found in workspace journal."
                    )));
                };
                if inner.transactions[idx].reverted {
                    return Err(RebarError::InvalidInput(format!(
                        "Transaction '{requested_id}' has already been reverted."
                    )));
                }
                idx
            }
            None => inner
                .transactions
                .iter()
                .rposition(|tx| !tx.reverted)
                .ok_or_else(|| {
                    RebarError::NotFound(
                        "No non-reverted edit transactions available to undo.".to_string(),
                    )
                })?,
        };

        let mut tx_hydrated = hydrate_transaction(
            &inner.transactions[target_idx],
            self.persistence.as_ref().map(|cfg| cfg.dir.as_path()),
            cwd,
            canonical_cwd.as_deref(),
        )?;
        let kept = if args.preserve_edits {
            selective::prepare(&inner.transactions[target_idx], &mut tx_hydrated, cwd)?
        } else {
            Vec::new()
        };

        // Phase 1: Conflict check across all mutations in reverse recording order
        // before modifying a single file on disk.
        let conflicts = detect_conflicts(&tx_hydrated, cwd, canonical_cwd.as_deref())?;
        if !conflicts.is_empty() && !args.force {
            let mut msg = format!(
                "Cannot undo {} cleanly because {} file(s) changed since the transaction:",
                tx_hydrated.id,
                conflicts.len()
            );
            for conflict in &conflicts {
                let _ = write!(&mut msg, "\n- {conflict}");
            }
            if args.preserve_edits {
                msg.push_str("\nSelective undo could not verify non-overlapping edits. No files changed. Inspect the diff and reverse only the intended edits.");
            } else {
                msg.push_str("\nFor unrelated changes on other lines try preserve_edits: true. Pass force: true to overwrite newer changes.");
            }
            return Err(RebarError::StaleSnapshot(msg));
        }

        let mut plan = build_undo_plan(&tx_hydrated, cwd, canonical_cwd.as_deref());
        for path in kept {
            plan.action_lines
                .push(format!("preserve newer edits in {path}"));
        }

        if args.dry_run {
            let text = format_undo_text(&tx_hydrated, &plan, &conflicts, true, args.force);
            return Ok(UndoOutcome {
                tx_id: tx_hydrated.id,
                summary: tx_hydrated.summary,
                dry_run: true,
                restored_paths: plan.restored_paths,
                deleted_paths: plan.deleted_paths,
                text,
            });
        }

        // Phase 2: Capture pre-undo disk state of every affected path, then apply mutations
        // in reverse order with rollback on any filesystem error.
        let pre_undo_states = capture_pre_undo_states(&tx_hydrated.mutations)?;
        if args.preserve_edits {
            selective::verify_inputs(&tx_hydrated.mutations, &pre_undo_states)?;
        }
        apply_undo_mutations(&tx_hydrated.mutations, &pre_undo_states, args.force)?;

        inner.transactions[target_idx].reverted = true;
        if let Some(cfg) = &self.persistence {
            let tx = &inner.transactions[target_idx];
            if tx.persisted {
                if let Err(err) = persist_transaction_record(&cfg.dir, tx) {
                    eprintln!(
                        "rebar: warning: failed to persist reverted state for {} in {}: {err}",
                        tx.id,
                        cfg.dir.display()
                    );
                }
            }
        }
        let text = format_undo_text(&tx_hydrated, &plan, &conflicts, false, args.force);

        Ok(UndoOutcome {
            tx_id: tx_hydrated.id,
            summary: tx_hydrated.summary,
            dry_run: false,
            restored_paths: plan.restored_paths,
            deleted_paths: plan.deleted_paths,
            text,
        })
    }
}

#[derive(Debug, Clone)]
enum DiskState {
    Missing,
    File(Vec<u8>),
    Other,
}

#[derive(Debug, Clone)]
enum SavedDiskState {
    Missing,
    File { bytes: Vec<u8>, mode: Option<u32> },
    Other,
}

struct UndoPlan {
    restored_paths: Vec<PathBuf>,
    deleted_paths: Vec<PathBuf>,
    action_lines: Vec<String>,
}

fn summarize_transaction(
    tx: &Transaction,
    cwd: &Path,
    canonical_cwd: Option<&Path>,
) -> TransactionSummary {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for m in &tx.mutations {
        let label = if m.is_distinct_move() {
            format!(
                "{} -> {}",
                display_path(cwd, canonical_cwd, &m.original_path),
                display_path(cwd, canonical_cwd, m.post_path())
            )
        } else {
            display_path(cwd, canonical_cwd, &m.original_path)
        };
        if seen.insert(label.clone()) {
            files.push(label);
        }
    }
    TransactionSummary {
        id: tx.id.clone(),
        tool: tx.tool.clone(),
        summary: tx.summary.clone(),
        timestamp_unix: tx.timestamp_unix,
        reverted: tx.reverted,
        files,
    }
}

fn read_disk_state(path: &Path) -> RebarResult<DiskState> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(DiskState::Missing),
        Err(err) => Err(RebarError::Io(err)),
        Ok(sym_meta) => {
            if sym_meta.is_dir() {
                return Ok(DiskState::Other);
            }
            match fs::metadata(path) {
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(DiskState::Other),
                Err(err) => Err(RebarError::Io(err)),
                Ok(meta) if meta.is_file() => Ok(DiskState::File(fs::read(path)?)),
                Ok(_) => Ok(DiskState::Other),
            }
        }
    }
}

fn detect_conflicts(
    tx: &HydratedTransaction,
    cwd: &Path,
    canonical_cwd: Option<&Path>,
) -> RebarResult<Vec<String>> {
    // Overlay models the expected disk state as reverse-order undo steps proceed so
    // chained mutations on the same path within one transaction do not false-conflict.
    let mut simulated: HashMap<PathBuf, DiskState> = HashMap::new();
    let mut conflicts = Vec::new();

    for m in tx.mutations.iter().rev() {
        let is_move = m.is_distinct_move();
        let post_path = m.post_path();

        if m.deleted {
            let current = match simulated.get(&m.original_path) {
                Some(state) => state.clone(),
                None => read_disk_state(&m.original_path)?,
            };
            if !matches!(current, DiskState::Missing) {
                let rel = display_path(cwd, canonical_cwd, &m.original_path);
                conflicts.push(format!("{rel} (recreated after deletion in {})", tx.id));
            }
            let next_state = match &m.before_bytes {
                Some(bytes) => DiskState::File(bytes.clone()),
                None => DiskState::Missing,
            };
            simulated.insert(m.original_path.clone(), next_state);
            continue;
        }

        if let Some(expected_hash) = &m.after_hash {
            let current = match simulated.get(post_path) {
                Some(state) => state.clone(),
                None => read_disk_state(post_path)?,
            };
            let rel = display_path(cwd, canonical_cwd, post_path);
            match current {
                DiskState::Missing => {
                    conflicts.push(format!("{rel} (missing on disk since {})", tx.id));
                }
                DiskState::Other => {
                    conflicts.push(format!("{rel} (no longer a regular file since {})", tx.id));
                }
                DiskState::File(bytes) => {
                    if sha256_hex(&bytes) != *expected_hash {
                        conflicts.push(format!("{rel} (modified after {})", tx.id));
                    }
                }
            }
        }

        if is_move {
            let orig_state = match simulated.get(&m.original_path) {
                Some(state) => state.clone(),
                None => read_disk_state(&m.original_path)?,
            };
            if !matches!(orig_state, DiskState::Missing) {
                let rel = display_path(cwd, canonical_cwd, &m.original_path);
                conflicts.push(format!(
                    "{rel} (exists on disk and would be overwritten when reverting move from {})",
                    tx.id
                ));
            }
            simulated.insert(post_path.to_path_buf(), DiskState::Missing);
        }

        let restored_state = match &m.before_bytes {
            Some(bytes) => DiskState::File(bytes.clone()),
            None => DiskState::Missing,
        };
        simulated.insert(m.original_path.clone(), restored_state);
    }

    Ok(conflicts)
}

fn build_undo_plan(tx: &HydratedTransaction, cwd: &Path, canonical_cwd: Option<&Path>) -> UndoPlan {
    let mut restored_paths: Vec<PathBuf> = Vec::new();
    let mut deleted_paths: Vec<PathBuf> = Vec::new();
    let mut action_lines: Vec<String> = Vec::new();

    for m in tx.mutations.iter().rev() {
        let orig_rel = display_path(cwd, canonical_cwd, &m.original_path);
        if m.deleted {
            if m.before_bytes.is_some() {
                mark_restored(&mut restored_paths, &mut deleted_paths, &m.original_path);
                action_lines.push(format!("recreate {orig_rel}"));
            }
        } else if m.is_distinct_move() {
            let dest_path = m.post_path();
            let dest_rel = display_path(cwd, canonical_cwd, dest_path);
            if m.before_bytes.is_some() {
                mark_restored(&mut restored_paths, &mut deleted_paths, &m.original_path);
            }
            mark_deleted(&mut restored_paths, &mut deleted_paths, dest_path);
            action_lines.push(format!("move back {dest_rel} -> {orig_rel}"));
        } else if m.before_bytes.is_some() {
            mark_restored(&mut restored_paths, &mut deleted_paths, &m.original_path);
            action_lines.push(format!("restore {orig_rel}"));
        } else {
            mark_deleted(&mut restored_paths, &mut deleted_paths, &m.original_path);
            action_lines.push(format!("delete {orig_rel}"));
        }
    }

    UndoPlan {
        restored_paths,
        deleted_paths,
        action_lines,
    }
}

fn mark_restored(restored: &mut Vec<PathBuf>, deleted: &mut Vec<PathBuf>, path: &Path) {
    deleted.retain(|p| p.as_path() != path);
    if !restored.iter().any(|p| p.as_path() == path) {
        restored.push(path.to_path_buf());
    }
}

fn mark_deleted(restored: &mut Vec<PathBuf>, deleted: &mut Vec<PathBuf>, path: &Path) {
    restored.retain(|p| p.as_path() != path);
    if !deleted.iter().any(|p| p.as_path() == path) {
        deleted.push(path.to_path_buf());
    }
}

fn capture_pre_undo_states(
    mutations: &[FileMutation],
) -> RebarResult<HashMap<PathBuf, SavedDiskState>> {
    let mut saved = HashMap::new();
    for m in mutations {
        capture_one_path(&m.original_path, &mut saved)?;
        if let Some(dest) = &m.new_path {
            capture_one_path(dest, &mut saved)?;
        }
    }
    Ok(saved)
}

fn capture_one_path(path: &Path, saved: &mut HashMap<PathBuf, SavedDiskState>) -> RebarResult<()> {
    if saved.contains_key(path) {
        return Ok(());
    }
    let state = match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => SavedDiskState::Missing,
        Err(err) => return Err(RebarError::Io(err)),
        Ok(sym_meta) => {
            if sym_meta.is_dir() {
                SavedDiskState::Other
            } else {
                match fs::metadata(path) {
                    Err(err) if err.kind() == ErrorKind::NotFound => SavedDiskState::Other,
                    Err(err) => return Err(RebarError::Io(err)),
                    Ok(meta) if meta.is_file() => {
                        let bytes = fs::read(path)?;
                        let mode = read_unix_mode(&meta);
                        SavedDiskState::File { bytes, mode }
                    }
                    Ok(_) => SavedDiskState::Other,
                }
            }
        }
    };
    saved.insert(path.to_path_buf(), state);
    Ok(())
}

fn apply_undo_mutations(
    mutations: &[FileMutation],
    pre_undo_states: &HashMap<PathBuf, SavedDiskState>,
    force: bool,
) -> RebarResult<()> {
    let mut mutated_paths: Vec<PathBuf> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();

    for m in mutations.iter().rev() {
        let step_result = apply_single_undo(m, force, &mut mutated_paths, &mut created_dirs);
        if let Err(err) = step_result {
            rollback_undo_writes(&mutated_paths, pre_undo_states, &created_dirs);
            return Err(RebarError::Io(err));
        }
    }

    Ok(())
}

fn apply_single_undo(
    m: &FileMutation,
    force: bool,
    mutated_paths: &mut Vec<PathBuf>,
    created_dirs: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    if m.deleted {
        if let Some(bytes) = &m.before_bytes {
            write_restored_file(
                &m.original_path,
                bytes,
                m.before_mode,
                mutated_paths,
                created_dirs,
            )?;
        }
        return Ok(());
    }

    if m.is_distinct_move() {
        let dest_path = m.post_path();
        if let Some(bytes) = &m.before_bytes {
            write_restored_file(
                &m.original_path,
                bytes,
                m.before_mode,
                mutated_paths,
                created_dirs,
            )?;
        }
        remove_file_for_undo(dest_path, force, mutated_paths)?;
        return Ok(());
    }

    if let Some(bytes) = &m.before_bytes {
        write_restored_file(
            &m.original_path,
            bytes,
            m.before_mode,
            mutated_paths,
            created_dirs,
        )?;
    } else {
        remove_file_for_undo(&m.original_path, force, mutated_paths)?;
    }
    Ok(())
}

fn record_touched(mutated_paths: &mut Vec<PathBuf>, path: &Path) {
    if !mutated_paths.iter().any(|p| p.as_path() == path) {
        mutated_paths.push(path.to_path_buf());
    }
}

fn ensure_parent_dir(path: &Path, created_dirs: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || parent.exists() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut cursor = Some(parent);
    while let Some(dir) = cursor {
        if dir.as_os_str().is_empty() || dir.exists() {
            break;
        }
        missing.push(dir.to_path_buf());
        cursor = dir.parent();
    }
    fs::create_dir_all(parent)?;
    for dir in missing.into_iter().rev() {
        created_dirs.push(dir);
    }
    Ok(())
}

fn write_restored_file(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    mutated_paths: &mut Vec<PathBuf>,
    created_dirs: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    ensure_parent_dir(path, created_dirs)?;
    record_touched(mutated_paths, path);
    fs::write(path, bytes)?;
    apply_unix_mode(path, mode)?;
    Ok(())
}

fn remove_file_for_undo(
    path: &Path,
    force: bool,
    mutated_paths: &mut Vec<PathBuf>,
) -> std::io::Result<()> {
    record_touched(mutated_paths, path);
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if force && err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn rollback_undo_writes(
    mutated_paths: &[PathBuf],
    pre_undo_states: &HashMap<PathBuf, SavedDiskState>,
    created_dirs: &[PathBuf],
) {
    for path in mutated_paths.iter().rev() {
        let Some(state) = pre_undo_states.get(path) else {
            continue;
        };
        match state {
            SavedDiskState::Missing => {
                let _ = fs::remove_file(path);
            }
            SavedDiskState::File { bytes, mode } => {
                if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::write(path, bytes).is_err() {
                    let _ = apply_unix_mode(path, Some(0o600));
                    let _ = fs::write(path, bytes);
                }
                let _ = apply_unix_mode(path, *mode);
            }
            SavedDiskState::Other => {}
        }
    }

    for dir in created_dirs.iter().rev() {
        let _ = fs::remove_dir(dir);
    }
}

fn format_undo_text(
    tx: &HydratedTransaction,
    plan: &UndoPlan,
    conflicts: &[String],
    dry_run: bool,
    force: bool,
) -> String {
    let header = if dry_run {
        format!(
            "Dry run — would undo {} ({}: {}):",
            tx.id, tx.tool, tx.summary
        )
    } else {
        format!("Undid {} ({}: {}):", tx.id, tx.tool, tx.summary)
    };
    let mut out = header;
    for line in &plan.action_lines {
        let _ = write!(&mut out, "\n- {line}");
    }
    if force && !conflicts.is_empty() {
        let verb = if dry_run {
            "Would overwrite"
        } else {
            "Overwrote"
        };
        let _ = write!(
            &mut out,
            "\nNote: {verb} {} conflicting file(s) due to force: true.",
            conflicts.len()
        );
    }
    out
}

fn display_path(cwd: &Path, canonical_cwd: Option<&Path>, path: &Path) -> String {
    let rel = path
        .strip_prefix(cwd)
        .ok()
        .or_else(|| canonical_cwd.and_then(|c| path.strip_prefix(c).ok()))
        .unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_tx_filename(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("tx_")?.strip_suffix(".json")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seq = rest.parse::<u64>().ok()?;
    if seq == 0 || name != format!("tx_{seq}.json") {
        return None;
    }
    Some(seq)
}

fn tx_file_path(journal_dir: &Path, seq: u64) -> PathBuf {
    journal_dir.join(format!("tx_{seq}.json"))
}

fn blobs_dir_path(journal_dir: &Path) -> PathBuf {
    journal_dir.join("blobs")
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_atomic(target: &Path, tmp_prefix: &str, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("target path has no parent directory: {}", target.display()),
        )
    })?;
    let tmp_path = parent.join(format!(".{tmp_prefix}.{}.tmp", Uuid::new_v4()));

    let write_result = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_data()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        fs::rename(&tmp_path, target)?;
        Ok(())
    })();

    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

/// Atomically publish a brand-new `tx_<seq>.json` file without ever overwriting an existing record
/// created by another session or workspace handle sharing the same journal directory.
///
/// Uses a `0600` temp file + `sync_data()` + `hard_link()` so concurrent readers never observe
/// partial writes and concurrent writers receive `ErrorKind::AlreadyExists` to claim the next ID.
fn publish_new_private_atomic(
    target: &Path,
    tmp_prefix: &str,
    bytes: &[u8],
) -> std::io::Result<()> {
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("target path has no parent directory: {}", target.display()),
        )
    })?;
    let tmp_path = parent.join(format!(".{tmp_prefix}.{}.tmp", Uuid::new_v4().simple()));

    let write_tmp = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_data()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    })();

    if let Err(err) = write_tmp {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    match fs::hard_link(&tmp_path, target) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            Err(err)
        }
        Err(_) => {
            // Fall back to `create_new` on filesystems that disallow hard links (`Unsupported`,
            // `PermissionDenied`/`EPERM`, etc.) while still refusing to overwrite existing records.
            let _ = fs::remove_file(&tmp_path);
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(target)?;
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_data()?;
            Ok(())
        }
    }
}

fn scan_max_tx_seq_on_disk(journal_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(journal_dir) else {
        return 0;
    };
    let mut max_seq = 0u64;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if let Some(seq) = file_name.to_str().and_then(parse_tx_filename) {
            max_seq = max_seq.max(seq);
        }
    }
    max_seq
}

fn collect_disk_referenced_blobs(journal_dir: &Path) -> HashSet<String> {
    let mut referenced = HashSet::new();
    let Ok(entries) = fs::read_dir(journal_dir) else {
        return referenced;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if file_name.to_str().and_then(parse_tx_filename).is_none() {
            continue;
        }
        let Ok(raw) = fs::read(entry.path()) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<PersistedTransaction>(&raw) else {
            continue;
        };
        for m in parsed.mutations {
            if let Some(hash) = m.before_blob_hash {
                if is_valid_sha256_hex(&hash) {
                    referenced.insert(hash);
                }
            }
        }
    }
    referenced
}

fn load_verified_blob(
    blobs_dir: &Path,
    hash: &str,
    tx_id: &str,
    rel_path: &str,
) -> RebarResult<Vec<u8>> {
    if !is_valid_sha256_hex(hash) {
        return Err(RebarError::External(format!(
            "Journal blob hash is invalid for {tx_id} ({rel_path}): '{hash}'."
        )));
    }
    let blob_path = blobs_dir.join(hash);
    let bytes = match fs::read(&blob_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(RebarError::External(format!(
                "Journal blob missing for {tx_id} ({rel_path}): expected {}.",
                blob_path.display()
            )));
        }
        Err(err) => {
            return Err(RebarError::External(format!(
                "Failed to read journal blob for {tx_id} ({rel_path}): {err}"
            )));
        }
    };
    let actual_hash = sha256_hex(&bytes);
    if actual_hash != hash {
        return Err(RebarError::External(format!(
            "Journal blob corrupted for {tx_id} ({rel_path}): expected SHA-256 {hash}, got {actual_hash}."
        )));
    }
    Ok(bytes)
}

fn hydrate_transaction(
    tx: &Transaction,
    journal_dir: Option<&Path>,
    cwd: &Path,
    canonical_cwd: Option<&Path>,
) -> RebarResult<HydratedTransaction> {
    let blobs_dir = journal_dir.map(blobs_dir_path);
    let mut mutations = Vec::with_capacity(tx.mutations.len());
    for m in &tx.mutations {
        let before_bytes = match &m.before {
            BeforePayload::Created => None,
            BeforePayload::InMemory(bytes) => Some(bytes.clone()),
            BeforePayload::PersistedBlob(hash) => {
                let dir = blobs_dir.as_deref().ok_or_else(|| {
                    RebarError::Internal(format!(
                        "Persisted blob reference for {} without persistence directory.",
                        tx.id
                    ))
                })?;
                let rel_path = display_path(cwd, canonical_cwd, &m.original_path);
                Some(load_verified_blob(dir, hash, &tx.id, &rel_path)?)
            }
        };
        mutations.push(FileMutation {
            original_path: m.original_path.clone(),
            new_path: m.new_path.clone(),
            before_bytes,
            before_mode: m.before_mode,
            after_hash: m.after_hash.clone(),
            deleted: m.deleted,
        });
    }
    Ok(HydratedTransaction {
        id: tx.id.clone(),
        tool: tx.tool.clone(),
        summary: tx.summary.clone(),
        mutations,
    })
}

fn persist_transaction_record(journal_dir: &Path, tx: &Transaction) -> RebarResult<()> {
    ensure_private_dir(journal_dir)?;
    let record = PersistedTransaction {
        id: tx.id.clone(),
        seq: tx.seq,
        tool: tx.tool.clone(),
        summary: tx.summary.clone(),
        timestamp_unix: tx.timestamp_unix,
        reverted: tx.reverted,
        mutations: tx
            .mutations
            .iter()
            .map(JournalMutation::to_persisted)
            .collect(),
    };
    let json_bytes = serde_json::to_vec(&record)?;
    let target = tx_file_path(journal_dir, tx.seq);
    let tmp_prefix = format!("tx_{}", tx.seq);
    write_private_atomic(&target, &tmp_prefix, &json_bytes)?;
    Ok(())
}

fn try_persist_transaction(
    cfg: &PersistenceConfig,
    inner: &mut JournalInner,
    tx: &mut Transaction,
) {
    let mut unique_blobs: BTreeMap<String, &[u8]> = BTreeMap::new();
    let mut mutation_hashes: Vec<Option<String>> = Vec::with_capacity(tx.mutations.len());

    for m in &tx.mutations {
        match &m.before {
            BeforePayload::InMemory(bytes) => {
                let hash = sha256_hex(bytes);
                unique_blobs.entry(hash.clone()).or_insert(bytes.as_slice());
                mutation_hashes.push(Some(hash));
            }
            BeforePayload::Created => mutation_hashes.push(None),
            BeforePayload::PersistedBlob(hash) => mutation_hashes.push(Some(hash.clone())),
        }
    }

    // Sync with any newer `tx_<seq>.json` on disk before checking limits so an oversized
    // in-memory-only transaction avoids colliding with already-persisted IDs.
    let disk_max = scan_max_tx_seq_on_disk(&cfg.dir);
    if disk_max >= tx.seq {
        let bumped = disk_max.saturating_add(1);
        tx.seq = bumped;
        tx.id = format!("tx_{bumped}");
        inner.next_id = inner.next_id.max(bumped);
    }

    let tx_unique_bytes: usize = unique_blobs
        .values()
        .map(|bytes| bytes.len())
        .fold(0usize, usize::saturating_add);
    if tx_unique_bytes > cfg.max_persisted_bytes {
        eprintln!(
            "rebar: warning: journal transaction {} ({tx_unique_bytes} bytes) exceeds persisted limit ({} bytes); keeping in memory only",
            tx.id, cfg.max_persisted_bytes
        );
        return;
    }

    let blobs_dir = blobs_dir_path(&cfg.dir);
    let write_outcome: RebarResult<()> = (|| {
        ensure_private_dir(&cfg.dir)?;
        ensure_private_dir(&blobs_dir)?;

        for (hash, bytes) in &unique_blobs {
            let blob_path = blobs_dir.join(hash);
            let already_present = fs::metadata(&blob_path)
                .is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64);
            if !already_present {
                write_private_atomic(&blob_path, "blob", bytes)?;
            }
        }

        let persisted_mutations: Vec<PersistedMutation> = tx
            .mutations
            .iter()
            .zip(&mutation_hashes)
            .map(|(m, blob_hash)| PersistedMutation {
                original_path: m.original_path.clone(),
                new_path: m.new_path.clone(),
                before_blob_hash: blob_hash.clone(),
                before_mode: m.before_mode,
                after_hash: m.after_hash.clone(),
                edited_lines: m.edited_lines.clone(),
                deleted: m.deleted,
            })
            .collect();

        // Claim a globally unique `tx_<seq>.json` via exclusive publication (retrying on AlreadyExists
        // if a sibling session or handle wrote a record after the initial disk scan).
        const MAX_CLAIM_ATTEMPTS: usize = 1024;
        let mut published = false;
        for _ in 0..MAX_CLAIM_ATTEMPTS {
            let record = PersistedTransaction {
                id: tx.id.clone(),
                seq: tx.seq,
                tool: tx.tool.clone(),
                summary: tx.summary.clone(),
                timestamp_unix: tx.timestamp_unix,
                reverted: tx.reverted,
                mutations: persisted_mutations.clone(),
            };
            let json_bytes = serde_json::to_vec(&record)?;
            let target = tx_file_path(&cfg.dir, tx.seq);
            let tmp_prefix = format!("tx_{}", tx.seq);
            match publish_new_private_atomic(&target, &tmp_prefix, &json_bytes) {
                Ok(()) => {
                    published = true;
                    break;
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    let next_seq = inner
                        .next_id
                        .max(tx.seq)
                        .max(scan_max_tx_seq_on_disk(&cfg.dir))
                        .saturating_add(1);
                    tx.seq = next_seq;
                    tx.id = format!("tx_{next_seq}");
                    inner.next_id = next_seq;
                }
                Err(err) => return Err(RebarError::Io(err)),
            }
        }
        if !published {
            return Err(RebarError::External(
                "Exhausted attempts claiming a unique journal transaction ID.".to_string(),
            ));
        }
        Ok(())
    })();

    match write_outcome {
        Ok(()) => {
            for (hash, bytes) in unique_blobs {
                inner.blob_sizes.insert(hash, bytes.len() as u64);
            }
            for (m, blob_hash) in tx.mutations.iter_mut().zip(mutation_hashes) {
                if let Some(hash) = blob_hash {
                    m.before = BeforePayload::PersistedBlob(hash);
                }
            }
            tx.persisted = true;
        }
        Err(err) => {
            eprintln!(
                "rebar: warning: failed to persist journal transaction {} in {}: {err}; keeping in memory only",
                tx.id,
                cfg.dir.display()
            );
            gc_unreferenced_blobs(&cfg.dir, &inner.transactions, &mut inner.blob_sizes);
        }
    }
}

fn remove_tx_file_best_effort(journal_dir: &Path, seq: u64) {
    let path = tx_file_path(journal_dir, seq);
    if let Err(err) = fs::remove_file(&path) {
        if err.kind() != ErrorKind::NotFound {
            eprintln!(
                "rebar: warning: failed to remove pruned journal record {}: {err}",
                path.display()
            );
        }
    }
}

fn collect_referenced_blobs(transactions: &VecDeque<Transaction>) -> HashSet<String> {
    let mut referenced = HashSet::new();
    for tx in transactions {
        if !tx.persisted {
            continue;
        }
        for m in &tx.mutations {
            if let Some(hash) = m.blob_hash() {
                referenced.insert(hash.to_string());
            }
        }
    }
    referenced
}

fn total_persisted_blob_bytes(
    transactions: &VecDeque<Transaction>,
    blob_sizes: &HashMap<String, u64>,
) -> u64 {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut total: u64 = 0;
    for tx in transactions {
        if !tx.persisted {
            continue;
        }
        for m in &tx.mutations {
            if let Some(hash) = m.blob_hash() {
                if seen.insert(hash) {
                    total = total.saturating_add(blob_sizes.get(hash).copied().unwrap_or(0));
                }
            }
        }
    }
    total
}

fn gc_unreferenced_blobs(
    journal_dir: &Path,
    transactions: &VecDeque<Transaction>,
    blob_sizes: &mut HashMap<String, u64>,
) {
    let mut referenced = collect_referenced_blobs(transactions);
    blob_sizes.retain(|hash, _| referenced.contains(hash));
    // Also preserve every blob referenced by any surviving `tx_*.json` on disk so
    // concurrent sessions/handles sharing `journal_dir` never delete each other's blobs.
    referenced.extend(collect_disk_referenced_blobs(journal_dir));

    let blobs_dir = blobs_dir_path(journal_dir);
    let Ok(entries) = fs::read_dir(&blobs_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_valid_sha256_hex(name) || referenced.contains(name) {
            continue;
        }
        let _ = fs::remove_file(entry.path());
    }
}

fn prune_journal(
    inner: &mut JournalInner,
    max_transactions: usize,
    persistence: Option<&PersistenceConfig>,
    check_byte_cap: bool,
) {
    let mut disk_evicted = false;

    while inner.transactions.len() > max_transactions {
        if let Some(evicted) = inner.transactions.pop_front() {
            if evicted.persisted {
                if let Some(cfg) = persistence {
                    remove_tx_file_best_effort(&cfg.dir, evicted.seq);
                    disk_evicted = true;
                }
            }
        }
    }

    let Some(cfg) = persistence else {
        return;
    };

    if check_byte_cap || disk_evicted {
        let limit = cfg.max_persisted_bytes as u64;
        loop {
            let total_bytes = total_persisted_blob_bytes(&inner.transactions, &inner.blob_sizes);
            if total_bytes <= limit {
                break;
            }
            let oldest_persisted = inner.transactions.iter().position(|tx| tx.persisted);
            let newest_persisted = inner.transactions.iter().rposition(|tx| tx.persisted);
            let Some(idx) = oldest_persisted else {
                break;
            };
            if Some(idx) == newest_persisted && inner.transactions[idx].seq == inner.next_id {
                break;
            }
            if let Some(evicted) = inner.transactions.remove(idx) {
                remove_tx_file_best_effort(&cfg.dir, evicted.seq);
                disk_evicted = true;
            }
        }
    }

    if disk_evicted {
        gc_unreferenced_blobs(&cfg.dir, &inner.transactions, &mut inner.blob_sizes);
    }
}

fn load_persisted_journal(
    journal_dir: &Path,
    max_transactions: usize,
) -> RebarResult<JournalInner> {
    let entries = match fs::read_dir(journal_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(JournalInner::default()),
        Err(err) => return Err(RebarError::Io(err)),
    };

    let mut loaded: Vec<Transaction> = Vec::new();
    for entry_res in entries {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(err) => {
                eprintln!(
                    "rebar: warning: skipping unreadable entry in {}: {err}",
                    journal_dir.display()
                );
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Some(filename_seq) = parse_tx_filename(name) else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(err) => {
                eprintln!(
                    "rebar: warning: skipping unreadable journal record {}: {err}",
                    path.display()
                );
                continue;
            }
        };
        let parsed: PersistedTransaction = match serde_json::from_slice(&raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                eprintln!(
                    "rebar: warning: skipping corrupt journal record {}: {err}",
                    path.display()
                );
                continue;
            }
        };
        if parsed.seq != filename_seq
            || parsed.id != format!("tx_{}", parsed.seq)
            || parsed.mutations.is_empty()
        {
            eprintln!(
                "rebar: warning: skipping malformed journal record {}",
                path.display()
            );
            continue;
        }

        let mutations = parsed
            .mutations
            .into_iter()
            .map(|m| JournalMutation {
                original_path: m.original_path,
                new_path: m.new_path,
                before: match m.before_blob_hash {
                    Some(hash) => BeforePayload::PersistedBlob(hash),
                    None => BeforePayload::Created,
                },
                before_mode: m.before_mode,
                after_hash: m.after_hash,
                edited_lines: m.edited_lines,
                deleted: m.deleted,
            })
            .collect();

        loaded.push(Transaction {
            id: parsed.id,
            seq: parsed.seq,
            tool: parsed.tool,
            summary: parsed.summary,
            timestamp_unix: parsed.timestamp_unix,
            reverted: parsed.reverted,
            mutations,
            persisted: true,
        });
    }

    loaded.sort_by_key(|tx| tx.seq);
    let next_id = loaded.last().map_or(0, |tx| tx.seq);

    if loaded.len() > max_transactions {
        let excess = loaded.len() - max_transactions;
        loaded.drain(..excess);
    }

    let blobs_dir = blobs_dir_path(journal_dir);
    let mut blob_sizes = HashMap::new();
    for tx in &loaded {
        for m in &tx.mutations {
            if let Some(hash) = m.blob_hash() {
                if is_valid_sha256_hex(hash) && !blob_sizes.contains_key(hash) {
                    if let Ok(meta) = fs::metadata(blobs_dir.join(hash)) {
                        if meta.is_file() {
                            blob_sizes.insert(hash.to_string(), meta.len());
                        }
                    }
                }
            }
        }
    }

    Ok(JournalInner {
        next_id,
        transactions: VecDeque::from(loaded),
        blob_sizes,
    })
}

#[cfg(unix)]
fn read_unix_mode(meta: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode())
}

#[cfg(not(unix))]
fn read_unix_mode(_meta: &fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn apply_unix_mode(path: &Path, mode: Option<u32>) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn apply_unix_mode(_path: &Path, _mode: Option<u32>) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn journal_is_send_sync_and_sha256_matches_known_vector() {
        assert_send_sync::<EditJournal>();
        assert_eq!(
            sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn empty_record_and_empty_list_behave_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let journal = EditJournal::new();

        assert_eq!(journal.record("block_edit", "noop", Vec::new()), None);
        assert!(journal.list(dir.path()).is_empty());
        assert_eq!(
            journal.format_list(dir.path()),
            "No recorded edit transactions in this workspace."
        );

        let list_out = journal
            .undo(
                dir.path(),
                &UndoArgs {
                    list: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(list_out.dry_run);
        assert!(list_out.tx_id.is_empty());
        assert!(list_out.restored_paths.is_empty());
        assert!(list_out.deleted_paths.is_empty());
        assert_eq!(
            list_out.text,
            "No recorded edit transactions in this workspace."
        );

        let err = journal.undo(dir.path(), &UndoArgs::default()).unwrap_err();
        assert!(matches!(err, RebarError::NotFound(_)));
    }

    #[test]
    fn undo_in_place_edit_restores_bytes_and_unix_mode() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("script.sh");
        let original = b"#!/bin/sh\necho old\n";
        let updated = b"#!/bin/sh\necho new\n";
        fs::write(&file, updated).unwrap();

        #[cfg(unix)]
        let before_mode = Some(0o755);
        #[cfg(not(unix))]
        let before_mode = None;

        let journal = EditJournal::new();
        let tx_id = journal
            .record(
                "block_edit",
                "updated script.sh",
                vec![FileMutation {
                    original_path: file.clone(),
                    new_path: None,
                    before_bytes: Some(original.to_vec()),
                    before_mode,
                    after_hash: Some(sha256_hex(updated)),
                    deleted: false,
                }],
            )
            .unwrap();
        assert_eq!(tx_id, "tx_1");

        // Dry run validates and previews without modifying disk or marking reverted.
        let dry = journal
            .undo(
                dir.path(),
                &UndoArgs {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.tx_id, "tx_1");
        assert_eq!(dry.restored_paths, vec![file.clone()]);
        assert!(dry.deleted_paths.is_empty());
        assert!(dry.text.contains("Dry run"));
        assert_eq!(fs::read(&file).unwrap(), updated);
        assert!(!journal.list(dir.path())[0].reverted);

        // Real undo restores original bytes and mode.
        let outcome = journal.undo(dir.path(), &UndoArgs::default()).unwrap();
        assert!(!outcome.dry_run);
        assert_eq!(outcome.tx_id, "tx_1");
        assert_eq!(outcome.restored_paths, vec![file.clone()]);
        assert!(outcome.deleted_paths.is_empty());
        assert_eq!(fs::read(&file).unwrap(), original);
        assert!(journal.list(dir.path())[0].reverted);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }

        // Re-undoing the same tx by ID returns InvalidInput.
        let again = journal
            .undo(
                dir.path(),
                &UndoArgs {
                    tx_id: Some("tx_1".to_string()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(again, RebarError::InvalidInput(_)));
    }

    #[test]
    fn undo_delete_move_and_create_in_one_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let deleted_file = dir.path().join("removed").join("gone.txt");
        let moved_orig = dir.path().join("old_dir").join("orig.rs");
        let moved_dest = dir.path().join("new_dir").join("renamed.rs");
        let created_file = dir.path().join("created.txt");

        // Set up post-transaction disk state:
        // - deleted_file does not exist (nor does its parent dir)
        // - moved_dest exists with edited content; moved_orig does not exist
        // - created_file exists
        fs::create_dir_all(moved_dest.parent().unwrap()).unwrap();
        fs::write(&moved_dest, b"pub fn renamed() {}\n").unwrap();
        fs::write(&created_file, b"brand new\n").unwrap();

        let journal = EditJournal::new();
        let tx_id = journal
            .record(
                "lsp_rename",
                "multi-op refactor",
                vec![
                    FileMutation {
                        original_path: deleted_file.clone(),
                        new_path: None,
                        before_bytes: Some(b"was here\n".to_vec()),
                        before_mode: None,
                        after_hash: None,
                        deleted: true,
                    },
                    FileMutation {
                        original_path: moved_orig.clone(),
                        new_path: Some(moved_dest.clone()),
                        before_bytes: Some(b"pub fn orig() {}\n".to_vec()),
                        before_mode: None,
                        after_hash: Some(sha256_hex(b"pub fn renamed() {}\n")),
                        deleted: false,
                    },
                    FileMutation {
                        original_path: created_file.clone(),
                        new_path: None,
                        before_bytes: None,
                        before_mode: None,
                        after_hash: Some(sha256_hex(b"brand new\n")),
                        deleted: false,
                    },
                ],
            )
            .unwrap();
        assert_eq!(tx_id, "tx_1");

        let outcome = journal.undo(dir.path(), &UndoArgs::default()).unwrap();
        assert!(!outcome.dry_run);
        assert_eq!(fs::read(&deleted_file).unwrap(), b"was here\n");
        assert_eq!(fs::read(&moved_orig).unwrap(), b"pub fn orig() {}\n");
        assert!(!moved_dest.exists());
        assert!(!created_file.exists());
        assert!(outcome.restored_paths.contains(&deleted_file));
        assert!(outcome.restored_paths.contains(&moved_orig));
        assert!(outcome.deleted_paths.contains(&moved_dest));
        assert!(outcome.deleted_paths.contains(&created_file));
    }

    #[test]
    fn conflict_detection_blocks_all_writes_until_force_is_true() {
        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("a.txt");
        let file_b = dir.path().join("b.txt");
        let deleted_c = dir.path().join("c.txt");
        let move_orig = dir.path().join("old.txt");
        let move_dest = dir.path().join("new.txt");

        // Post-tx state, plus conflicts on file_b (edited), deleted_c (recreated),
        // and move_orig (recreated while move_dest still matches).
        fs::write(&file_a, b"a_after").unwrap();
        fs::write(&file_b, b"b_externally_changed").unwrap();
        fs::write(&deleted_c, b"c_recreated").unwrap();
        fs::write(&move_orig, b"unexpected_orig").unwrap();
        fs::write(&move_dest, b"moved_after").unwrap();

        let journal = EditJournal::new();
        journal.record(
            "block_edit",
            "multi-file edit",
            vec![
                FileMutation {
                    original_path: file_a.clone(),
                    new_path: None,
                    before_bytes: Some(b"a_before".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"a_after")),
                    deleted: false,
                },
                FileMutation {
                    original_path: file_b.clone(),
                    new_path: None,
                    before_bytes: Some(b"b_before".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"b_after")),
                    deleted: false,
                },
                FileMutation {
                    original_path: deleted_c.clone(),
                    new_path: None,
                    before_bytes: Some(b"c_before".to_vec()),
                    before_mode: None,
                    after_hash: None,
                    deleted: true,
                },
                FileMutation {
                    original_path: move_orig.clone(),
                    new_path: Some(move_dest.clone()),
                    before_bytes: Some(b"moved_before".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"moved_after")),
                    deleted: false,
                },
            ],
        );

        // Without force: must fail with StaleSnapshot listing all conflicting paths
        // and leave file_a completely untouched!
        let err = journal.undo(dir.path(), &UndoArgs::default()).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, RebarError::StaleSnapshot(_)));
        assert!(msg.contains("b.txt"), "expected b.txt in: {msg}");
        assert!(msg.contains("c.txt"), "expected c.txt in: {msg}");
        assert!(msg.contains("old.txt"), "expected old.txt in: {msg}");
        assert!(msg.contains("Pass force: true to overwrite newer changes."));
        assert_eq!(fs::read(&file_a).unwrap(), b"a_after");
        assert!(!journal.list(dir.path())[0].reverted);

        // With force: true, all mutations are forcibly reverted.
        let forced = journal
            .undo(
                dir.path(),
                &UndoArgs {
                    force: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(!forced.dry_run);
        assert!(forced.text.contains("force: true"));
        assert_eq!(fs::read(&file_a).unwrap(), b"a_before");
        assert_eq!(fs::read(&file_b).unwrap(), b"b_before");
        assert_eq!(fs::read(&deleted_c).unwrap(), b"c_before");
        assert_eq!(fs::read(&move_orig).unwrap(), b"moved_before");
        assert!(!move_dest.exists());
        assert!(journal.list(dir.path())[0].reverted);
    }

    #[test]
    fn io_failure_mid_undo_rolls_back_earlier_writes_and_keeps_tx_unreverted() {
        let dir = tempfile::tempdir().unwrap();
        let file1 = dir.path().join("first.txt");
        let file2 = dir.path().join("second.txt");
        let recreated_in_nested = dir.path().join("nested").join("third.txt");

        // Reverse apply runs mutation 2 (recreated_in_nested), then mutation 1 (file2),
        // then mutation 0 (file1). Replace file1 with a directory so step 3 fails with EISDIR
        // even when running as root.
        fs::create_dir(&file1).unwrap();
        fs::write(&file2, b"second_after").unwrap();

        let journal = EditJournal::new();
        journal.record(
            "ast_edit",
            "batch rewrite",
            vec![
                FileMutation {
                    original_path: file1.clone(),
                    new_path: None,
                    before_bytes: Some(b"first_before".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"first_after")),
                    deleted: false,
                },
                FileMutation {
                    original_path: file2.clone(),
                    new_path: None,
                    before_bytes: Some(b"second_before".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"second_after")),
                    deleted: false,
                },
                FileMutation {
                    original_path: recreated_in_nested.clone(),
                    new_path: None,
                    before_bytes: Some(b"third_before".to_vec()),
                    before_mode: None,
                    after_hash: None,
                    deleted: true,
                },
            ],
        );

        let err = journal
            .undo(
                dir.path(),
                &UndoArgs {
                    force: true,
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, RebarError::Io(_)));

        // Earlier undo steps must be rolled back completely.
        assert_eq!(fs::read(&file2).unwrap(), b"second_after");
        assert!(!recreated_in_nested.exists());
        assert!(!recreated_in_nested.parent().unwrap().exists());
        assert!(file1.is_dir());
        assert!(!journal.list(dir.path())[0].reverted);

        // Once the blocking directory is removed, undo succeeds cleanly.
        fs::remove_dir(&file1).unwrap();
        let ok = journal
            .undo(
                dir.path(),
                &UndoArgs {
                    force: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(ok.tx_id, "tx_1");
        assert_eq!(fs::read(&file1).unwrap(), b"first_before");
        assert_eq!(fs::read(&file2).unwrap(), b"second_before");
        assert_eq!(fs::read(&recreated_in_nested).unwrap(), b"third_before");
        assert!(journal.list(dir.path())[0].reverted);
    }

    #[test]
    fn sequential_undo_history_cap_and_null_deserialization() {
        let dir = tempfile::tempdir().unwrap();
        let journal = EditJournal::new();

        // Verify UndoArgs accepts omitted and explicit null booleans.
        let parsed: UndoArgs = serde_json::from_str(
            r#"{"tx_id": null, "list": null, "dry_run": null, "force": null}"#,
        )
        .unwrap();
        assert!(parsed.tx_id.is_none());
        assert!(!parsed.list);
        assert!(!parsed.dry_run);
        assert!(!parsed.force);

        // Record 105 transactions; oldest 5 are evicted while IDs stay monotonic.
        for i in 1..=105 {
            let p = dir.path().join(format!("f_{i}.txt"));
            fs::write(&p, format!("after_{i}")).unwrap();
            let id = journal
                .record(
                    "block_edit",
                    format!("edit {i}"),
                    vec![FileMutation {
                        original_path: p,
                        new_path: None,
                        before_bytes: Some(format!("before_{i}").into_bytes()),
                        before_mode: None,
                        after_hash: Some(sha256_hex(format!("after_{i}").as_bytes())),
                        deleted: false,
                    }],
                )
                .unwrap();
            assert_eq!(id, format!("tx_{i}"));
        }

        let listed = journal.list(dir.path());
        assert_eq!(listed.len(), MAX_TRANSACTIONS);
        assert_eq!(listed[0].id, "tx_105");
        assert_eq!(listed.last().unwrap().id, "tx_6");

        // Evicted tx_1 returns NotFound.
        let evicted = journal
            .undo(
                dir.path(),
                &UndoArgs {
                    tx_id: Some("tx_1".to_string()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(evicted, RebarError::NotFound(_)));

        // Calling undo with tx_id: None walks backwards through non-reverted transactions.
        let u1 = journal.undo(dir.path(), &UndoArgs::default()).unwrap();
        assert_eq!(u1.tx_id, "tx_105");
        let u2 = journal.undo(dir.path(), &UndoArgs::default()).unwrap();
        assert_eq!(u2.tx_id, "tx_104");
        assert_eq!(
            fs::read_to_string(dir.path().join("f_105.txt")).unwrap(),
            "before_105"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("f_104.txt")).unwrap(),
            "before_104"
        );
    }

    #[test]
    fn chained_move_and_recreate_in_same_transaction_reverts_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path_a = dir.path().join("a.rs");
        let path_b = dir.path().join("b.rs");

        // Transaction moved original a.rs -> b.rs, then created a brand new a.rs.
        fs::write(&path_b, b"moved content").unwrap();
        fs::write(&path_a, b"replacement content").unwrap();

        let journal = EditJournal::new();
        journal.record(
            "block_edit",
            "move a.rs -> b.rs and create new a.rs",
            vec![
                FileMutation {
                    original_path: path_a.clone(),
                    new_path: Some(path_b.clone()),
                    before_bytes: Some(b"original a".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"moved content")),
                    deleted: false,
                },
                FileMutation {
                    original_path: path_a.clone(),
                    new_path: None,
                    before_bytes: None,
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"replacement content")),
                    deleted: false,
                },
            ],
        );

        let list_text = journal.format_list(dir.path());
        assert!(list_text.contains("a.rs -> b.rs"));

        let outcome = journal.undo(dir.path(), &UndoArgs::default()).unwrap();
        assert_eq!(fs::read(&path_a).unwrap(), b"original a");
        assert!(!path_b.exists());
        assert_eq!(outcome.restored_paths, vec![path_a]);
        assert_eq!(outcome.deleted_paths, vec![path_b]);
    }

    #[test]
    fn persistent_journal_round_trips_across_restart_with_dry_run_and_unix_mode() {
        let ws = tempfile::tempdir().unwrap();
        let store_parent = tempfile::tempdir().unwrap();
        let journal_dir = store_parent.path().join("workspace-journal");

        assert!(EditJournal::new().persistence_dir().is_none());

        // Opening on a non-existent dir must NOT create the directory lazily until record().
        let journal = EditJournal::with_persistence(journal_dir.clone()).unwrap();
        assert_eq!(journal.persistence_dir(), Some(journal_dir.as_path()));
        assert!(!journal_dir.exists());
        assert!(journal.list(ws.path()).is_empty());
        assert_eq!(
            journal.format_list(ws.path()),
            "No recorded edit transactions in this workspace."
        );
        assert!(matches!(
            journal.undo(ws.path(), &UndoArgs::default()),
            Err(RebarError::NotFound(_))
        ));

        let file = ws.path().join("run.sh");
        let original = b"#!/bin/sh\necho original\n";
        let updated = b"#!/bin/sh\necho updated\n";
        fs::write(&file, updated).unwrap();

        #[cfg(unix)]
        let before_mode = Some(0o755);
        #[cfg(not(unix))]
        let before_mode = None;

        let tx_id = journal
            .record(
                "block_edit",
                "updated run.sh",
                vec![FileMutation {
                    original_path: file.clone(),
                    new_path: None,
                    before_bytes: Some(original.to_vec()),
                    before_mode,
                    after_hash: Some(sha256_hex(updated)),
                    deleted: false,
                }],
            )
            .unwrap();
        assert_eq!(tx_id, "tx_1");
        assert!(journal_dir.join("tx_1.json").is_file());
        let blob_path = journal_dir.join("blobs").join(sha256_hex(original));
        assert!(blob_path.is_file());

        // Verify compact JSON record carries all required fields.
        let tx_json: serde_json::Value =
            serde_json::from_slice(&fs::read(journal_dir.join("tx_1.json")).unwrap()).unwrap();
        assert_eq!(tx_json["id"], "tx_1");
        assert_eq!(tx_json["seq"], 1);
        assert_eq!(tx_json["tool"], "block_edit");
        assert_eq!(tx_json["summary"], "updated run.sh");
        assert!(tx_json["timestamp_unix"].is_u64());
        assert_eq!(tx_json["reverted"], false);
        assert_eq!(
            tx_json["mutations"][0]["before_blob_hash"],
            sha256_hex(original)
        );
        assert_eq!(tx_json["mutations"][0]["deleted"], false);

        // No stray `.tmp` files remain after atomic persistence.
        for dir_to_check in [&journal_dir, &journal_dir.join("blobs")] {
            for entry in fs::read_dir(dir_to_check).unwrap() {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                assert!(!name.ends_with(".tmp"), "unexpected tmp file: {name}");
            }
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&journal_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(journal_dir.join("blobs"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(journal_dir.join("tx_1.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&blob_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Simulate server restart by dropping and reloading a fresh EditJournal.
        drop(journal);
        let reloaded = EditJournal::with_persistence(journal_dir.clone()).unwrap();
        let listed = reloaded.list(ws.path());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "tx_1");
        assert_eq!(listed[0].tool, "block_edit");
        assert_eq!(listed[0].summary, "updated run.sh");
        assert!(!listed[0].reverted);
        assert_eq!(listed[0].files, vec!["run.sh".to_string()]);

        // Dry run previews without modifying disk or marking reverted.
        let dry = reloaded
            .undo(
                ws.path(),
                &UndoArgs {
                    dry_run: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(dry.dry_run);
        assert_eq!(dry.tx_id, "tx_1");
        assert_eq!(dry.restored_paths, vec![file.clone()]);
        assert_eq!(fs::read(&file).unwrap(), updated);
        assert!(!reloaded.list(ws.path())[0].reverted);

        // Real undo restores exact original bytes and mode.
        let outcome = reloaded.undo(ws.path(), &UndoArgs::default()).unwrap();
        assert!(!outcome.dry_run);
        assert_eq!(outcome.tx_id, "tx_1");
        assert_eq!(outcome.restored_paths, vec![file.clone()]);
        assert_eq!(fs::read(&file).unwrap(), original);
        assert!(reloaded.list(ws.path())[0].reverted);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755);
        }
    }

    #[test]
    fn persistent_journal_preserves_monotonic_ids_across_restart_and_pruning() {
        let ws = tempfile::tempdir().unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        let f1 = ws.path().join("a.txt");
        let f2 = ws.path().join("b.txt");
        let f3 = ws.path().join("c.txt");
        let f4 = ws.path().join("d.txt");
        fs::write(&f1, b"a1").unwrap();
        fs::write(&f2, b"b1").unwrap();
        fs::write(&f3, b"c1").unwrap();
        fs::write(&f4, b"d1").unwrap();

        {
            let journal = EditJournal::with_persistence_limits(
                journal_dir.path().to_path_buf(),
                2,
                MAX_PERSISTED_BYTES,
            )
            .unwrap();
            assert_eq!(
                journal
                    .record(
                        "block_edit",
                        "edit 1",
                        vec![FileMutation {
                            original_path: f1.clone(),
                            new_path: None,
                            before_bytes: Some(b"a0".to_vec()),
                            before_mode: None,
                            after_hash: Some(sha256_hex(b"a1")),
                            deleted: false,
                        }],
                    )
                    .as_deref(),
                Some("tx_1")
            );
        }

        // Restart after tx_1: next ID must be tx_2, then tx_3 (which evicts tx_1).
        {
            let journal = EditJournal::with_persistence_limits(
                journal_dir.path().to_path_buf(),
                2,
                MAX_PERSISTED_BYTES,
            )
            .unwrap();
            assert_eq!(
                journal
                    .record(
                        "block_edit",
                        "edit 2",
                        vec![FileMutation {
                            original_path: f2.clone(),
                            new_path: None,
                            before_bytes: Some(b"b0".to_vec()),
                            before_mode: None,
                            after_hash: Some(sha256_hex(b"b1")),
                            deleted: false,
                        }],
                    )
                    .as_deref(),
                Some("tx_2")
            );
            assert_eq!(
                journal
                    .record(
                        "block_edit",
                        "edit 3",
                        vec![FileMutation {
                            original_path: f3.clone(),
                            new_path: None,
                            before_bytes: Some(b"c0".to_vec()),
                            before_mode: None,
                            after_hash: Some(sha256_hex(b"c1")),
                            deleted: false,
                        }],
                    )
                    .as_deref(),
                Some("tx_3")
            );
            assert!(!journal_dir.path().join("tx_1.json").exists());
        }

        // Restart after pruning: surviving [tx_2, tx_3] -> next ID must be tx_4.
        {
            let journal = EditJournal::with_persistence_limits(
                journal_dir.path().to_path_buf(),
                2,
                MAX_PERSISTED_BYTES,
            )
            .unwrap();
            let ids: Vec<String> = journal
                .list(ws.path())
                .into_iter()
                .map(|tx| tx.id)
                .collect();
            assert_eq!(ids, vec!["tx_3", "tx_2"]);
            assert_eq!(
                journal
                    .record(
                        "block_edit",
                        "edit 4",
                        vec![FileMutation {
                            original_path: f4.clone(),
                            new_path: None,
                            before_bytes: Some(b"d0".to_vec()),
                            before_mode: None,
                            after_hash: Some(sha256_hex(b"d1")),
                            deleted: false,
                        }],
                    )
                    .as_deref(),
                Some("tx_4")
            );
        }
    }

    #[test]
    fn persistent_journal_falls_back_to_in_memory_on_disk_write_io_error() {
        let ws = tempfile::tempdir().unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        // Block `blobs/` directory creation with a regular file (fails even as root).
        fs::write(journal_dir.path().join("blobs"), b"blocking file").unwrap();

        let file = ws.path().join("data.txt");
        fs::write(&file, b"new_data").unwrap();

        let journal = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
        let tx_id = journal
            .record(
                "block_edit",
                "io fallback edit",
                vec![FileMutation {
                    original_path: file.clone(),
                    new_path: None,
                    before_bytes: Some(b"old_data".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"new_data")),
                    deleted: false,
                }],
            )
            .unwrap();
        assert_eq!(tx_id, "tx_1");
        assert!(!journal_dir.path().join("tx_1.json").exists());

        // Even though persistence failed, in-memory undo still restores the file cleanly.
        let outcome = journal.undo(ws.path(), &UndoArgs::default()).unwrap();
        assert_eq!(outcome.tx_id, "tx_1");
        assert_eq!(fs::read(&file).unwrap(), b"old_data");
        assert!(journal.list(ws.path())[0].reverted);
    }

    #[test]
    fn persistent_journal_persists_reverted_flag_across_restart() {
        let ws = tempfile::tempdir().unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        let file = ws.path().join("lib.rs");
        fs::write(&file, b"after").unwrap();

        {
            let journal = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
            journal.record(
                "ast_edit",
                "rewrite lib.rs",
                vec![FileMutation {
                    original_path: file.clone(),
                    new_path: None,
                    before_bytes: Some(b"before".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"after")),
                    deleted: false,
                }],
            );
            let outcome = journal.undo(ws.path(), &UndoArgs::default()).unwrap();
            assert_eq!(outcome.tx_id, "tx_1");
            assert_eq!(fs::read(&file).unwrap(), b"before");
        }

        // Reload after restart: tx_1 must still be marked reverted and refuse double-undo.
        let reloaded = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
        let listed = reloaded.list(ws.path());
        assert_eq!(listed.len(), 1);
        assert!(listed[0].reverted);

        let err_by_id = reloaded
            .undo(
                ws.path(),
                &UndoArgs {
                    tx_id: Some("tx_1".to_string()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err_by_id, RebarError::InvalidInput(_)));

        let err_latest = reloaded.undo(ws.path(), &UndoArgs::default()).unwrap_err();
        assert!(matches!(err_latest, RebarError::NotFound(_)));
    }

    #[test]
    fn persistent_journal_round_trips_binary_empty_and_created_files() {
        let ws = tempfile::tempdir().unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        let bin_file = ws.path().join("blob.bin");
        let empty_file = ws.path().join("empty.dat");
        let created_file = ws.path().join("brand_new.bin");

        let original_bin: Vec<u8> = (0u8..=255u8)
            .chain([0x00, 0xFF, 0x80, 0xFE, 0xC3, 0x28, 0xED, 0xA0, 0x80])
            .collect();
        let updated_bin: Vec<u8> = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0xFF];
        fs::write(&bin_file, &updated_bin).unwrap();
        fs::write(&empty_file, b"now non-empty").unwrap();
        fs::write(&created_file, [0x00, 0x01, 0xFF]).unwrap();

        {
            let journal = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
            journal.record(
                "block_edit",
                "binary and empty file edits",
                vec![
                    FileMutation {
                        original_path: bin_file.clone(),
                        new_path: None,
                        before_bytes: Some(original_bin.clone()),
                        before_mode: None,
                        after_hash: Some(sha256_hex(&updated_bin)),
                        deleted: false,
                    },
                    FileMutation {
                        original_path: empty_file.clone(),
                        new_path: None,
                        before_bytes: Some(Vec::new()),
                        before_mode: None,
                        after_hash: Some(sha256_hex(b"now non-empty")),
                        deleted: false,
                    },
                    FileMutation {
                        original_path: created_file.clone(),
                        new_path: None,
                        before_bytes: None,
                        before_mode: None,
                        after_hash: Some(sha256_hex(&[0x00, 0x01, 0xFF])),
                        deleted: false,
                    },
                ],
            );
        }

        let reloaded = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
        let outcome = reloaded.undo(ws.path(), &UndoArgs::default()).unwrap();
        assert_eq!(outcome.tx_id, "tx_1");
        assert_eq!(fs::read(&bin_file).unwrap(), original_bin);
        assert!(empty_file.is_file());
        assert!(fs::read(&empty_file).unwrap().is_empty());
        assert!(!created_file.exists());
    }

    #[test]
    fn persistent_journal_conflict_detection_blocks_undo_after_restart_until_forced() {
        let ws = tempfile::tempdir().unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        let file = ws.path().join("main.rs");
        fs::write(&file, b"after_tx").unwrap();

        {
            let journal = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
            journal.record(
                "lsp_rename",
                "rename symbol",
                vec![FileMutation {
                    original_path: file.clone(),
                    new_path: None,
                    before_bytes: Some(b"before_tx".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"after_tx")),
                    deleted: false,
                }],
            );
        }

        // External edit occurs after server restart.
        fs::write(&file, b"user_newer_edit").unwrap();

        let reloaded = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
        let err = reloaded.undo(ws.path(), &UndoArgs::default()).unwrap_err();
        assert!(matches!(err, RebarError::StaleSnapshot(_)));
        assert_eq!(fs::read(&file).unwrap(), b"user_newer_edit");
        assert!(!reloaded.list(ws.path())[0].reverted);

        // Force override restores original bytes and persists reverted state.
        let forced = reloaded
            .undo(
                ws.path(),
                &UndoArgs {
                    force: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(forced.tx_id, "tx_1");
        assert_eq!(fs::read(&file).unwrap(), b"before_tx");
        assert!(reloaded.list(ws.path())[0].reverted);
    }

    #[test]
    fn persistent_journal_prunes_by_count_and_bytes_and_preserves_shared_blobs() {
        // Part 1: Byte-cap pruning removes old tx files and unreferenced blobs while
        // preserving shared blobs still referenced by newer transactions.
        let ws = tempfile::tempdir().unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        let f_x = ws.path().join("x.txt");
        let f_s1 = ws.path().join("s1.txt");
        let f_s2 = ws.path().join("s2.txt");
        let f_y = ws.path().join("y.txt");
        let f_big = ws.path().join("big.txt");

        let blob_x = vec![b'x'; 60];
        let blob_shared = vec![b's'; 20];
        let blob_y = vec![b'y'; 50];
        let blob_big = vec![b'B'; 250];

        fs::write(&f_x, b"x_after").unwrap();
        fs::write(&f_s1, b"s1_after").unwrap();
        fs::write(&f_s2, b"s2_after").unwrap();
        fs::write(&f_y, b"y_after").unwrap();
        fs::write(&f_big, b"big_after").unwrap();

        let hash_x = sha256_hex(&blob_x);
        let hash_shared = sha256_hex(&blob_shared);
        let hash_y = sha256_hex(&blob_y);
        let hash_big = sha256_hex(&blob_big);

        let journal =
            EditJournal::with_persistence_limits(journal_dir.path().to_path_buf(), 10, 100)
                .unwrap();

        // tx_1: 60 + 20 = 80 bytes <= 100.
        assert_eq!(
            journal
                .record(
                    "block_edit",
                    "tx1",
                    vec![
                        FileMutation {
                            original_path: f_x.clone(),
                            new_path: None,
                            before_bytes: Some(blob_x.clone()),
                            before_mode: None,
                            after_hash: Some(sha256_hex(b"x_after")),
                            deleted: false,
                        },
                        FileMutation {
                            original_path: f_s1.clone(),
                            new_path: None,
                            before_bytes: Some(blob_shared.clone()),
                            before_mode: None,
                            after_hash: Some(sha256_hex(b"s1_after")),
                            deleted: false,
                        },
                    ],
                )
                .as_deref(),
            Some("tx_1")
        );
        assert!(journal_dir.path().join("tx_1.json").is_file());
        assert!(journal_dir.path().join("blobs").join(&hash_x).is_file());
        assert!(journal_dir
            .path()
            .join("blobs")
            .join(&hash_shared)
            .is_file());

        // tx_2 shares blob_shared (20 B) + blob_y (50 B) => combined unique = 130 > 100.
        // tx_1 must be evicted, blob_x must be GC'd, and shared blob_shared + blob_y MUST remain.
        assert_eq!(
            journal
                .record(
                    "block_edit",
                    "tx2",
                    vec![
                        FileMutation {
                            original_path: f_s2.clone(),
                            new_path: None,
                            before_bytes: Some(blob_shared.clone()),
                            before_mode: None,
                            after_hash: Some(sha256_hex(b"s2_after")),
                            deleted: false,
                        },
                        FileMutation {
                            original_path: f_y.clone(),
                            new_path: None,
                            before_bytes: Some(blob_y.clone()),
                            before_mode: None,
                            after_hash: Some(sha256_hex(b"y_after")),
                            deleted: false,
                        },
                    ],
                )
                .as_deref(),
            Some("tx_2")
        );
        assert!(!journal_dir.path().join("tx_1.json").exists());
        assert!(journal_dir.path().join("tx_2.json").is_file());
        assert!(!journal_dir.path().join("blobs").join(&hash_x).exists());
        assert!(journal_dir
            .path()
            .join("blobs")
            .join(&hash_shared)
            .is_file());
        assert!(journal_dir.path().join("blobs").join(&hash_y).is_file());

        // Oversized single tx (250 B > 100 B cap) must stay in memory, NOT fail, NOT write to
        // disk, and NOT evict tx_2 from disk.
        assert_eq!(
            journal
                .record(
                    "block_edit",
                    "oversized tx3",
                    vec![FileMutation {
                        original_path: f_big.clone(),
                        new_path: None,
                        before_bytes: Some(blob_big.clone()),
                        before_mode: None,
                        after_hash: Some(sha256_hex(b"big_after")),
                        deleted: false,
                    }],
                )
                .as_deref(),
            Some("tx_3")
        );
        assert!(!journal_dir.path().join("tx_3.json").exists());
        assert!(!journal_dir.path().join("blobs").join(&hash_big).exists());
        assert!(journal_dir.path().join("tx_2.json").is_file());
        // In-memory undo of oversized tx_3 still works cleanly!
        let undone_big = journal
            .undo(
                ws.path(),
                &UndoArgs {
                    tx_id: Some("tx_3".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(undone_big.tx_id, "tx_3");
        assert_eq!(fs::read(&f_big).unwrap(), blob_big);

        // Reloading from disk recovers tx_2 intact with its shared blob and unique blob.
        drop(journal);
        let reloaded =
            EditJournal::with_persistence_limits(journal_dir.path().to_path_buf(), 10, 100)
                .unwrap();
        let listed = reloaded.list(ws.path());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "tx_2");
        reloaded.undo(ws.path(), &UndoArgs::default()).unwrap();
        assert_eq!(fs::read(&f_s2).unwrap(), blob_shared);
        assert_eq!(fs::read(&f_y).unwrap(), blob_y);

        // Part 2: max_transactions pruning also removes old tx files and unreferenced blobs
        // while keeping shared blobs.
        let count_dir = tempfile::tempdir().unwrap();
        let count_journal = EditJournal::with_persistence_limits(
            count_dir.path().to_path_buf(),
            2,
            MAX_PERSISTED_BYTES,
        )
        .unwrap();
        let blob_a = b"only_in_tx1".to_vec();
        let blob_b = b"only_in_tx2".to_vec();
        let blob_c = b"only_in_tx3".to_vec();
        let hash_a = sha256_hex(&blob_a);
        let hash_b = sha256_hex(&blob_b);
        let hash_c = sha256_hex(&blob_c);

        count_journal.record(
            "block_edit",
            "c1",
            vec![
                FileMutation {
                    original_path: ws.path().join("c1a.txt"),
                    new_path: None,
                    before_bytes: Some(blob_a),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"1")),
                    deleted: false,
                },
                FileMutation {
                    original_path: ws.path().join("c1s.txt"),
                    new_path: None,
                    before_bytes: Some(blob_shared.clone()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"1s")),
                    deleted: false,
                },
            ],
        );
        count_journal.record(
            "block_edit",
            "c2",
            vec![FileMutation {
                original_path: ws.path().join("c2.txt"),
                new_path: None,
                before_bytes: Some(blob_b),
                before_mode: None,
                after_hash: Some(sha256_hex(b"2")),
                deleted: false,
            }],
        );
        count_journal.record(
            "block_edit",
            "c3",
            vec![
                FileMutation {
                    original_path: ws.path().join("c3.txt"),
                    new_path: None,
                    before_bytes: Some(blob_c),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"3")),
                    deleted: false,
                },
                FileMutation {
                    original_path: ws.path().join("c3s.txt"),
                    new_path: None,
                    before_bytes: Some(blob_shared),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"3s")),
                    deleted: false,
                },
            ],
        );

        assert!(!count_dir.path().join("tx_1.json").exists());
        assert!(count_dir.path().join("tx_2.json").is_file());
        assert!(count_dir.path().join("tx_3.json").is_file());
        assert!(!count_dir.path().join("blobs").join(&hash_a).exists());
        assert!(count_dir.path().join("blobs").join(&hash_b).is_file());
        assert!(count_dir.path().join("blobs").join(&hash_c).is_file());
        assert!(count_dir.path().join("blobs").join(&hash_shared).is_file());
    }

    #[test]
    fn persistent_journal_tolerates_corrupt_files_and_rejects_missing_or_corrupt_blobs() {
        let ws = tempfile::tempdir().unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        let file_a = ws.path().join("a.txt");
        let file_b = ws.path().join("b.txt");
        fs::write(&file_a, b"a_after").unwrap();
        fs::write(&file_b, b"b_after").unwrap();

        let before_a = b"a_before_content";
        let before_b = b"b_before_content";

        {
            let journal = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
            journal.record(
                "block_edit",
                "edit a",
                vec![FileMutation {
                    original_path: file_a.clone(),
                    new_path: None,
                    before_bytes: Some(before_a.to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"a_after")),
                    deleted: false,
                }],
            );
            journal.record(
                "block_edit",
                "edit b",
                vec![FileMutation {
                    original_path: file_b.clone(),
                    new_path: None,
                    before_bytes: Some(before_b.to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"b_after")),
                    deleted: false,
                }],
            );
        }

        // Plant stray `.tmp` files, a corrupt partial `tx_999.json`, and a malformed `tx_500.json`.
        fs::write(
            journal_dir.path().join(".tx_3.partial.tmp"),
            b"{\"id\":\"tx_3\"",
        )
        .unwrap();
        fs::write(
            journal_dir.path().join("blobs").join(".blob.partial.tmp"),
            b"partial",
        )
        .unwrap();
        fs::write(journal_dir.path().join("tx_999.json"), b"{corrupt json").unwrap();
        fs::write(
            journal_dir.path().join("tx_500.json"),
            br#"{"id":"tx_1","seq":1,"tool":"x","summary":"bad","timestamp_unix":0,"reverted":false,"mutations":[]}"#,
        )
        .unwrap();

        // Remove tx_1's blob and corrupt tx_2's blob.
        let blob_a_path = journal_dir.path().join("blobs").join(sha256_hex(before_a));
        let blob_b_path = journal_dir.path().join("blobs").join(sha256_hex(before_b));
        fs::remove_file(&blob_a_path).unwrap();
        fs::write(&blob_b_path, b"tampered_bytes!!").unwrap();

        // Reload must succeed and expose only valid tx_1 and tx_2 in deterministic order.
        let reloaded = EditJournal::with_persistence(journal_dir.path().to_path_buf()).unwrap();
        let ids: Vec<String> = reloaded
            .list(ws.path())
            .into_iter()
            .map(|tx| tx.id)
            .collect();
        assert_eq!(ids, vec!["tx_2", "tx_1"]);

        // Missing blob must fail cleanly with External error on dry_run, normal, AND force undo,
        // leaving file_a completely untouched and tx_1 unreverted.
        for (dry_run, force) in [(true, false), (false, false), (false, true)] {
            let err = reloaded
                .undo(
                    ws.path(),
                    &UndoArgs {
                        tx_id: Some("tx_1".to_string()),
                        dry_run,
                        force,
                        ..Default::default()
                    },
                )
                .unwrap_err();
            assert!(
                matches!(&err, RebarError::External(msg) if msg.contains("Journal blob missing")),
                "expected External missing-blob error, got: {err:?}"
            );
            assert_eq!(fs::read(&file_a).unwrap(), b"a_after");
        }
        assert!(
            !reloaded
                .list(ws.path())
                .iter()
                .find(|tx| tx.id == "tx_1")
                .unwrap()
                .reverted
        );

        // Corrupted blob must fail cleanly with External error and leave file_b untouched.
        let corrupt_err = reloaded
            .undo(
                ws.path(),
                &UndoArgs {
                    tx_id: Some("tx_2".to_string()),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(
            matches!(&corrupt_err, RebarError::External(msg) if msg.contains("Journal blob corrupted")),
            "expected External corrupted-blob error, got: {corrupt_err:?}"
        );
        assert_eq!(fs::read(&file_b).unwrap(), b"b_after");
    }

    struct EnvRestoreGuard {
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    impl EnvRestoreGuard {
        fn capture(keys: &[&'static str]) -> Self {
            let saved = keys
                .iter()
                .map(|&key| (key, std::env::var_os(key)))
                .collect();
            Self { saved }
        }
    }

    impl Drop for EnvRestoreGuard {
        fn drop(&mut self) {
            for (key, value) in &self.saved {
                match value {
                    Some(val) => std::env::set_var(key, val),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn default_journal_dir_honors_env_overrides_disable_flags_and_deterministic_hashing() {
        let ws_a = tempfile::tempdir().unwrap();
        let ws_b = tempfile::tempdir().unwrap();
        let default_base = PathBuf::from("/fallback/rebar/journals");
        let custom_base = PathBuf::from("/custom/journals");

        let canonical_a = fs::canonicalize(ws_a.path()).unwrap();
        let expected_key_a = &sha256_hex(canonical_a.to_string_lossy().as_bytes())[..16];
        assert_eq!(expected_key_a.len(), 16);

        // Pure resolver checks: disable flags, custom dir, whitespace fallback, distinct hashes.
        for disabled in ["0", "false", "FALSE", "off", "no", " No "] {
            assert_eq!(
                resolve_journal_dir_with(
                    ws_a.path(),
                    Some(disabled),
                    Some(custom_base.as_os_str()),
                    Some(default_base.clone()),
                ),
                None,
                "REBAR_JOURNAL={disabled:?} should disable persistence"
            );
        }

        assert_eq!(
            resolve_journal_dir_with(
                ws_a.path(),
                Some("1"),
                Some(custom_base.as_os_str()),
                Some(default_base.clone()),
            ),
            Some(custom_base.join(expected_key_a))
        );

        assert_eq!(
            resolve_journal_dir_with(
                ws_a.path(),
                None,
                Some(OsStr::new("   ")),
                Some(default_base.clone()),
            ),
            Some(default_base.join(expected_key_a))
        );

        let dir_a =
            resolve_journal_dir_with(ws_a.path(), None, None, Some(default_base.clone())).unwrap();
        let dir_b =
            resolve_journal_dir_with(ws_b.path(), None, None, Some(default_base.clone())).unwrap();
        assert_ne!(dir_a, dir_b);

        // Non-existent path falls back cleanly without failing.
        let nonexistent = ws_a.path().join("does-not-exist-yet");
        let expected_missing_key = &sha256_hex(nonexistent.to_string_lossy().as_bytes())[..16];
        assert_eq!(
            resolve_journal_dir_with(&nonexistent, None, None, Some(default_base)),
            Some(PathBuf::from("/fallback/rebar/journals").join(expected_missing_key))
        );

        // End-to-end check of `default_journal_dir` reading real process environment variables.
        let _env_guard = EnvRestoreGuard::capture(&["REBAR_JOURNAL", "REBAR_JOURNAL_DIR"]);
        std::env::remove_var("REBAR_JOURNAL");
        std::env::set_var("REBAR_JOURNAL_DIR", &custom_base);
        assert_eq!(
            default_journal_dir(ws_a.path()),
            Some(custom_base.join(expected_key_a))
        );

        std::env::set_var("REBAR_JOURNAL", "0");
        assert_eq!(default_journal_dir(ws_a.path()), None);
    }

    #[test]
    fn concurrent_journals_on_same_dir_allocate_distinct_ids_and_preserve_each_others_blobs() {
        let ws = tempfile::tempdir().unwrap();
        let journal_root = tempfile::tempdir().unwrap();
        let journal_dir = journal_root.path().join("shared-ws");

        let file_x = ws.path().join("x.txt");
        let file_y = ws.path().join("y.txt");
        let file_z = ws.path().join("z.txt");
        fs::write(&file_x, b"x-after\n").unwrap();
        fs::write(&file_y, b"y-after\n").unwrap();
        fs::write(&file_z, b"z-after\n").unwrap();

        // Two separate sessions/handles open the same journal directory simultaneously.
        let session_a =
            EditJournal::with_persistence_limits(journal_dir.clone(), 1, 1024 * 1024).unwrap();
        let session_b = EditJournal::with_persistence(journal_dir.clone()).unwrap();

        let tx_a1 = session_a
            .record(
                "block_edit",
                "edit x.txt",
                vec![FileMutation {
                    original_path: file_x.clone(),
                    new_path: None,
                    before_bytes: Some(b"x-before\n".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"x-after\n")),
                    deleted: false,
                }],
            )
            .unwrap();
        assert_eq!(tx_a1, "tx_1");

        // Session B (whose in-memory next_id is still 0) must claim tx_2 without overwriting tx_1!
        let tx_b1 = session_b
            .record(
                "block_edit",
                "edit y.txt",
                vec![FileMutation {
                    original_path: file_y.clone(),
                    new_path: None,
                    before_bytes: Some(b"y-before-unique\n".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"y-after\n")),
                    deleted: false,
                }],
            )
            .unwrap();
        assert_eq!(tx_b1, "tx_2");

        // Session A records another edit (evicting its own tx_1 due to max_transactions=1 and
        // running blob GC) — it must claim tx_3 and MUST NOT delete session B's blob for tx_2!
        let tx_a2 = session_a
            .record(
                "block_edit",
                "edit z.txt",
                vec![FileMutation {
                    original_path: file_z.clone(),
                    new_path: None,
                    before_bytes: Some(b"z-before\n".to_vec()),
                    before_mode: None,
                    after_hash: Some(sha256_hex(b"z-after\n")),
                    deleted: false,
                }],
            )
            .unwrap();
        assert_eq!(tx_a2, "tx_3");

        // Offline recovery (fresh journal) sees tx_2 and tx_3 intact, and undoing tx_2 restores y.txt.
        let reloaded = EditJournal::with_persistence(journal_dir).unwrap();
        let ids: Vec<String> = reloaded.list(ws.path()).into_iter().map(|t| t.id).collect();
        assert!(ids.contains(&"tx_2".to_string()), "missing tx_2: {ids:?}");
        assert!(ids.contains(&"tx_3".to_string()), "missing tx_3: {ids:?}");

        let undone = reloaded
            .undo(
                ws.path(),
                &UndoArgs {
                    tx_id: Some("tx_2".to_string()),
                    ..UndoArgs::default()
                },
            )
            .unwrap();
        assert_eq!(undone.tx_id, "tx_2");
        assert_eq!(fs::read(&file_y).unwrap(), b"y-before-unique\n");
    }
}
