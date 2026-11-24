//! Unified transactional edit journal and conflict-checked `undo` engine.
//!
//! Records committed multi-file mutations across `block_edit`, `ast_edit(apply: true)`,
//! and `lsp_rename(apply: true)`, allowing safe reversal with SHA-256 conflict detection,
//! `dry_run` preview, `force` override, and pre-undo state rollback if an I/O error
//! occurs mid-apply.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use crate::types::{DevkitError, DevkitResult};

/// Maximum number of recorded transactions retained per workspace journal.
const MAX_TRANSACTIONS: usize = 100;

/// Compute the lowercase 64-character hexadecimal SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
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
struct Transaction {
    id: String,
    tool: String,
    summary: String,
    timestamp_unix: u64,
    reverted: bool,
    mutations: Vec<FileMutation>,
}

#[derive(Debug, Default)]
struct JournalInner {
    next_id: u64,
    transactions: VecDeque<Transaction>,
}

/// Thread-safe per-workspace edit transaction journal.
#[derive(Debug, Default)]
pub struct EditJournal {
    inner: Mutex<JournalInner>,
}

impl EditJournal {
    /// Create an empty edit journal.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a committed transaction's mutations and return its sequential ID (`"tx_N"`).
    ///
    /// Returns `None` when `mutations` is empty. Retains at most the latest 100 transactions.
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
        let id = format!("tx_{}", inner.next_id);
        let timestamp_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());

        inner.transactions.push_back(Transaction {
            id: id.clone(),
            tool: tool.into(),
            summary: summary.into(),
            timestamp_unix,
            reverted: false,
            mutations,
        });

        while inner.transactions.len() > MAX_TRANSACTIONS {
            inner.transactions.pop_front();
        }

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
    pub fn undo(&self, cwd: &Path, args: &UndoArgs) -> DevkitResult<UndoOutcome> {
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
                    return Err(DevkitError::NotFound(format!(
                        "Transaction '{requested_id}' not found in workspace journal."
                    )));
                };
                if inner.transactions[idx].reverted {
                    return Err(DevkitError::InvalidInput(format!(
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
                    DevkitError::NotFound(
                        "No non-reverted edit transactions available to undo.".to_string(),
                    )
                })?,
        };

        let tx_snapshot = inner.transactions[target_idx].clone();

        // Phase 1: Conflict check across all mutations in reverse recording order
        // before modifying a single file on disk.
        let conflicts = detect_conflicts(&tx_snapshot, cwd, canonical_cwd.as_deref())?;
        if !conflicts.is_empty() && !args.force {
            let mut msg = format!(
                "Cannot undo {} cleanly because {} file(s) changed since the transaction:",
                tx_snapshot.id,
                conflicts.len()
            );
            for conflict in &conflicts {
                let _ = write!(&mut msg, "\n- {conflict}");
            }
            msg.push_str("\nPass force: true to overwrite newer changes.");
            return Err(DevkitError::StaleSnapshot(msg));
        }

        let plan = build_undo_plan(&tx_snapshot, cwd, canonical_cwd.as_deref());

        if args.dry_run {
            let text = format_undo_text(&tx_snapshot, &plan, &conflicts, true, args.force);
            return Ok(UndoOutcome {
                tx_id: tx_snapshot.id,
                summary: tx_snapshot.summary,
                dry_run: true,
                restored_paths: plan.restored_paths,
                deleted_paths: plan.deleted_paths,
                text,
            });
        }

        // Phase 2: Capture pre-undo disk state of every affected path, then apply mutations
        // in reverse order with rollback on any filesystem error.
        let pre_undo_states = capture_pre_undo_states(&tx_snapshot.mutations)?;
        apply_undo_mutations(&tx_snapshot.mutations, &pre_undo_states, args.force)?;

        inner.transactions[target_idx].reverted = true;
        let text = format_undo_text(&tx_snapshot, &plan, &conflicts, false, args.force);

        Ok(UndoOutcome {
            tx_id: tx_snapshot.id,
            summary: tx_snapshot.summary,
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

fn read_disk_state(path: &Path) -> DevkitResult<DiskState> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(DiskState::Missing),
        Err(err) => Err(DevkitError::Io(err)),
        Ok(sym_meta) => {
            if sym_meta.is_dir() {
                return Ok(DiskState::Other);
            }
            match fs::metadata(path) {
                Err(err) if err.kind() == ErrorKind::NotFound => Ok(DiskState::Other),
                Err(err) => Err(DevkitError::Io(err)),
                Ok(meta) if meta.is_file() => Ok(DiskState::File(fs::read(path)?)),
                Ok(_) => Ok(DiskState::Other),
            }
        }
    }
}

fn detect_conflicts(
    tx: &Transaction,
    cwd: &Path,
    canonical_cwd: Option<&Path>,
) -> DevkitResult<Vec<String>> {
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
                    conflicts.push(format!(
                        "{rel} (no longer a regular file since {})",
                        tx.id
                    ));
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

fn build_undo_plan(tx: &Transaction, cwd: &Path, canonical_cwd: Option<&Path>) -> UndoPlan {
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
) -> DevkitResult<HashMap<PathBuf, SavedDiskState>> {
    let mut saved = HashMap::new();
    for m in mutations {
        capture_one_path(&m.original_path, &mut saved)?;
        if let Some(dest) = &m.new_path {
            capture_one_path(dest, &mut saved)?;
        }
    }
    Ok(saved)
}

fn capture_one_path(
    path: &Path,
    saved: &mut HashMap<PathBuf, SavedDiskState>,
) -> DevkitResult<()> {
    if saved.contains_key(path) {
        return Ok(());
    }
    let state = match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => SavedDiskState::Missing,
        Err(err) => return Err(DevkitError::Io(err)),
        Ok(sym_meta) => {
            if sym_meta.is_dir() {
                SavedDiskState::Other
            } else {
                match fs::metadata(path) {
                    Err(err) if err.kind() == ErrorKind::NotFound => SavedDiskState::Other,
                    Err(err) => return Err(DevkitError::Io(err)),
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
) -> DevkitResult<()> {
    let mut mutated_paths: Vec<PathBuf> = Vec::new();
    let mut created_dirs: Vec<PathBuf> = Vec::new();

    for m in mutations.iter().rev() {
        let step_result = apply_single_undo(m, force, &mut mutated_paths, &mut created_dirs);
        if let Err(err) = step_result {
            rollback_undo_writes(&mutated_paths, pre_undo_states, &created_dirs);
            return Err(DevkitError::Io(err));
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
    tx: &Transaction,
    plan: &UndoPlan,
    conflicts: &[String],
    dry_run: bool,
    force: bool,
) -> String {
    let header = if dry_run {
        format!("Dry run — would undo {} ({}: {}):", tx.id, tx.tool, tx.summary)
    } else {
        format!("Undid {} ({}: {}):", tx.id, tx.tool, tx.summary)
    };
    let mut out = header;
    for line in &plan.action_lines {
        let _ = write!(&mut out, "\n- {line}");
    }
    if force && !conflicts.is_empty() {
        let verb = if dry_run { "Would overwrite" } else { "Overwrote" };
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

        let err = journal
            .undo(dir.path(), &UndoArgs::default())
            .unwrap_err();
        assert!(matches!(err, DevkitError::NotFound(_)));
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
        assert!(matches!(again, DevkitError::InvalidInput(_)));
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
        assert!(matches!(err, DevkitError::StaleSnapshot(_)));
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
        assert!(matches!(err, DevkitError::Io(_)));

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
        assert!(matches!(evicted, DevkitError::NotFound(_)));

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
}
