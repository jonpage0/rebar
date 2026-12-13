//! Conservative, opt-in reversal of in-place, line-preserving edits.
//! The journal keeps only changed line numbers and their post-edit digests.
//! Reconstruct and authenticate the *entire* post-image before trusting a
//! mapping back to the live file. A failed match leaves normal conflicts intact.
use super::{
    display_path, read_unix_mode, sha256_hex, FileMutation, HydratedTransaction, SavedDiskState,
    Transaction,
};
use crate::types::{RebarError, RebarResult};
use similar::{DiffTag, TextDiff};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) type LineStamps = Vec<(usize, String)>;
pub(super) const LINE_BUDGET: usize = 1024;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_LINES: usize = 32_768;

fn lines(data: &[u8]) -> Option<Vec<&str>> {
    if data.len() > MAX_BYTES || data.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(data).ok()?;
    let rows: Vec<_> = text.split_inclusive('\n').take(MAX_LINES + 1).collect();
    if rows.len() > MAX_LINES
        || rows
            .iter()
            .any(|s| s.strip_suffix("\r\n").unwrap_or(s).contains('\r'))
    {
        return None;
    }
    Some(rows)
}

pub(super) fn capture(m: &FileMutation, budget: &mut usize) -> Option<LineStamps> {
    if *budget == 0 || m.deleted || m.new_path.is_some() {
        return None;
    }
    let original = lines(m.before_bytes.as_deref()?)?;
    let meta = fs::symlink_metadata(&m.original_path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
        return None;
    }
    let data = fs::read(&m.original_path).ok()?;
    if m.after_hash.as_deref()? != sha256_hex(&data) {
        return None;
    }
    let after = lines(&data)?;
    if after.len() != original.len()
        || original.last().is_some_and(|s| s.ends_with('\n'))
            != after.last().is_some_and(|s| s.ends_with('\n'))
    {
        return None;
    }
    let mut stamps = Vec::new();
    for (idx, (a, b)) in original.iter().zip(after).enumerate() {
        if *a != b {
            if stamps.len() == *budget {
                return None;
            }
            stamps.push((idx, sha256_hex(b.as_bytes())));
        }
    }
    *budget -= stamps.len();
    Some(stamps)
}

fn reverse_lines(
    before: &[u8],
    expected: &str,
    stamps: &LineStamps,
    current: &[u8],
) -> Option<Vec<u8>> {
    if stamps.is_empty() || stamps.len() > LINE_BUDGET {
        return None;
    }
    let old = lines(before)?;
    let mut live = lines(current)?;
    // Never guess which copy of a repeated line to change.
    let mut wanted: HashMap<_, _> = stamps.iter().map(|(_, h)| (h.as_str(), None)).collect();
    if wanted.len() != stamps.len() {
        return None;
    }
    for (j, line) in live.iter().enumerate() {
        if let Some(slot) = wanted.get_mut(sha256_hex(line.as_bytes()).as_str()) {
            if slot.replace(j).is_some() {
                return None;
            }
        }
    }
    let mut post = old.clone();
    let mut replacements = Vec::with_capacity(stamps.len());
    for (i, hash) in stamps {
        let j = wanted[hash.as_str()]?;
        *post.get_mut(*i)? = live[j];
        replacements.push((*i, j));
    }
    let post_text = post.concat();
    if sha256_hex(post_text.as_bytes()) != expected {
        return None;
    }
    // An identical line elsewhere in the original post-image is also ambiguous,
    // even if a later edit removed all but one copy.
    let mut unique = HashSet::new();
    let touched: HashSet<_> = replacements.iter().map(|&(i, _)| post[i]).collect();
    for line in &post {
        if touched.contains(line) && !unique.insert(line) {
            return None;
        }
    }
    let diff = TextDiff::configure()
        .timeout(Duration::from_millis(100))
        .diff_lines(post_text.as_str(), std::str::from_utf8(current).ok()?);
    let mut matches = diff
        .ops()
        .iter()
        .filter(|op| op.tag() == DiffTag::Equal)
        .peekable();
    for (i, j) in replacements {
        while matches.peek()?.old_range().end <= i {
            matches.next();
        }
        let block = matches.peek()?;
        if !block.old_range().contains(&i)
            || block.new_range().start + (i - block.old_range().start) != j
        {
            return None;
        }
        live[j] = old[i];
    }
    Some(live.concat().into_bytes())
}

pub(super) fn prepare(
    tx: &Transaction,
    hydrated: &mut HydratedTransaction,
    cwd: &Path,
) -> RebarResult<Vec<String>> {
    let root = fs::canonicalize(cwd)?;
    let mut paths = HashSet::new();
    let mut kept = Vec::new();
    for (m, record) in hydrated.mutations.iter_mut().zip(&tx.mutations) {
        let path = &m.original_path;
        let metadata = fs::symlink_metadata(path);
        if m.deleted
            || m.new_path.is_some()
            || m.before_bytes.is_none()
            || m.after_hash.is_none()
            || !paths.insert(path.clone())
            || !metadata.as_ref().is_ok_and(|md| md.is_file())
            || !fs::canonicalize(path).is_ok_and(|p| p.starts_with(&root))
        {
            return Err(RebarError::StaleSnapshot("Selective undo requires distinct, regular files edited in place within this workspace. Nothing changed.".into()));
        }
        let meta = metadata?;
        // Preserve the user's current file mode, including on unchanged content.
        m.before_mode = read_unix_mode(&meta);
        if record.edited_lines.is_empty() || meta.len() > MAX_BYTES as u64 {
            continue;
        }
        let current = fs::read(path)?;
        let digest = sha256_hex(&current);
        let Some(expected) = &m.after_hash else {
            continue;
        };
        if *expected == digest {
            continue;
        }
        if let Some(restored) = reverse_lines(
            m.before_bytes.as_deref().unwrap_or_default(),
            expected,
            &record.edited_lines,
            &current,
        ) {
            m.before_bytes = Some(restored);
            m.after_hash = Some(digest);
            kept.push(display_path(cwd, Some(&root), path));
        }
    }
    Ok(kept)
}

pub(super) fn verify_inputs(
    mutations: &[FileMutation],
    saved: &HashMap<PathBuf, SavedDiskState>,
) -> RebarResult<()> {
    for m in mutations {
        if let Some(SavedDiskState::File { bytes, mode }) = saved.get(&m.original_path) {
            if m.after_hash.as_deref() == Some(sha256_hex(bytes).as_str()) && m.before_mode == *mode
            {
                continue;
            }
        }
        return Err(RebarError::StaleSnapshot("Files changed while preparing selective undo. Nothing changed. Check the current files and retry.".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{EditJournal, UndoArgs};

    fn edit(path: &Path, before: &str, after: &str) -> FileMutation {
        fs::write(path, after).unwrap();
        FileMutation {
            original_path: path.to_owned(),
            new_path: None,
            before_bytes: Some(before.as_bytes().to_vec()),
            before_mode: None,
            after_hash: Some(sha256_hex(after.as_bytes())),
            deleted: false,
        }
    }
    fn selective() -> UndoArgs {
        UndoArgs {
            preserve_edits: true,
            ..Default::default()
        }
    }

    #[test]
    fn preserves_disjoint_work_after_restart_with_unicode_crlf_and_line_shifts() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let path = cwd.join("example.ts");
        let before = "let old = 1;\r\n// 🍋\r\nuse(old);\r\n";
        let after = "let next = 1;\r\n// 🍋\r\nuse(next);\r\n";
        let later = "// header\r\nlet next = 1;\r\n// user\r\nuse(next);\r\n// footer\r\n";
        let open = || EditJournal::with_persistence(cwd.join("journal")).unwrap();
        open()
            .record("lsp_rename", "rename", vec![edit(&path, before, after)])
            .unwrap();
        fs::write(&path, later).unwrap();
        let j = open();
        assert!(j.undo(cwd, &UndoArgs::default()).is_err());
        assert!(j
            .undo(
                cwd,
                &UndoArgs {
                    force: true,
                    ..selective()
                }
            )
            .is_err());
        let dry = j
            .undo(
                cwd,
                &UndoArgs {
                    dry_run: true,
                    ..selective()
                },
            )
            .unwrap();
        assert!(dry.text.contains("preserve newer edits"));
        assert_eq!(fs::read_to_string(&path).unwrap(), later);
        assert!(!j.list(cwd)[0].reverted);
        j.undo(cwd, &selective()).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "// header\r\nlet old = 1;\r\n// user\r\nuse(old);\r\n// footer\r\n"
        );
        assert!(open().list(cwd)[0].reverted);
    }

    #[test]
    fn overlapping_or_ambiguous_lines_stop_the_whole_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let j = EditJournal::new();
        j.record(
            "lsp_rename",
            "rename",
            vec![
                edit(&a, "old\n", "new\n"),
                edit(&b, "original\n", "changed\n"),
            ],
        )
        .unwrap();
        fs::write(&b, "changed\nlater\n").unwrap();
        for replacement in [
            "new with user edit\n",
            "new\nnew\n",
            "",
            "new\r\n",
            "new\n\0",
        ] {
            fs::write(&a, replacement).unwrap();
            assert!(j.undo(dir.path(), &selective()).is_err());
            assert_eq!(fs::read_to_string(&a).unwrap(), replacement);
            assert_eq!(fs::read_to_string(&b).unwrap(), "changed\nlater\n");
            assert!(!j.list(dir.path())[0].reverted);
        }
        fs::write(&a, "new\n").unwrap();
        j.undo(dir.path(), &selective()).unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "original\nlater\n");
    }

    #[test]
    fn invalid_metadata_or_unsupported_edits_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edit");
        let mut budget = 1;
        assert!(capture(&edit(&path, "a\nb\n", "c\nd\n"), &mut budget).is_none());
        assert!(capture(&edit(&path, "a", "b\n"), &mut budget).is_none());
        assert!(capture(&edit(&path, "a\n", "a\nb\n"), &mut budget).is_none());
        assert!(capture(&edit(&path, "a\0", "b\0"), &mut budget).is_none());
        let m = edit(&path, "a\n", "b\n");
        let stamps = capture(&m, &mut budget).unwrap();
        assert_eq!(budget, 0);
        assert!(capture(&m, &mut budget).is_none());
        assert!(reverse_lines(b"a\n", "bad", &stamps, b"b\nuser\n").is_none());
        assert!(reverse_lines(b"a\n", &sha256_hex(b"b\n"), &vec![], b"b\nuser\n").is_none());
        assert!(reverse_lines(b"a\nb\n", &sha256_hex(b"b\nb\n"), &stamps, b"b\n").is_none());
        let obsolete = HashMap::from([(
            path,
            SavedDiskState::File {
                bytes: b"concurrent".to_vec(),
                mode: None,
            },
        )]);
        assert!(verify_inputs(&[m], &obsolete).is_err());
    }
}
