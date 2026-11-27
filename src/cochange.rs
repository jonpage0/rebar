//! Hardened git co-change partner mining for `lsp impact` (Tier 3 heuristic).
//!
//! Identifies files historically committed alongside a target file within a HEAD-anchored
//! window, filtering out bulk commits, low-support pairs, low-confidence pairs, deleted files,
//! and paths already surfaced by static callers/references.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::Serialize;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Rolling lookback window in days, anchored to `HEAD`'s committer timestamp (never wall-clock `now`).
pub const DEFAULT_WINDOW_DAYS: i64 = 180;

/// Maximum number of non-merge commits inspected per co-change query.
pub const MAX_COMMITS: usize = 500;

/// Commits touching strictly more than this many distinct files are treated as bulk commits and dropped.
pub const MAX_COMMIT_FILES: usize = 20;

/// Minimum number of non-bulk commits where target and partner changed together.
pub const MIN_TOGETHER: usize = 3;

/// Minimum asymmetric confidence `P(partner | target) = together / target_commits`.
pub const MIN_CONFIDENCE: f64 = 0.35;

/// Default maximum number of co-change partners returned.
pub const DEFAULT_COCHANGE_LIMIT: usize = 10;

/// Upper bound on each git subprocess invocation so co-change never stalls `lsp impact`.
const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

/// A file that frequently changed in the same commits as the target file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CoChangePartner {
    pub path: String,
    pub together: usize,
    pub target_commits: usize,
    pub confidence: f64,
}

/// Summary and ranked partners produced by git co-change analysis.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CoChangeReport {
    pub partners: Vec<CoChangePartner>,
    pub target_commits: usize,
    pub commits_scanned: usize,
    pub bulk_commits_skipped: usize,
    pub note: Option<String>,
}

/// Normalize a relative path to forward slashes without leading `./` segments.
fn normalize_rel_path(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    let mut s = replaced.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_string()
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| lexical_normalize(path))
}

/// Convert a git repo-root-relative path into a workspace-relative path when `cwd` sits
/// inside a subdirectory (`cwd_prefix_parts`) of the repository top-level.
fn repo_path_to_workspace_rel(repo_rel: &str, cwd_prefix_parts: &[String]) -> String {
    let norm = normalize_rel_path(repo_rel);
    if cwd_prefix_parts.is_empty() {
        return norm;
    }
    let path_parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    let common = cwd_prefix_parts
        .iter()
        .zip(path_parts.iter())
        .take_while(|(a, b)| a.as_str() == **b)
        .count();

    let up_count = cwd_prefix_parts.len().saturating_sub(common);
    let mut out_parts: Vec<&str> =
        Vec::with_capacity(up_count + path_parts.len().saturating_sub(common));
    out_parts.resize(up_count, "..");
    out_parts.extend_from_slice(&path_parts[common..]);
    out_parts.join("/")
}

/// Pure, deterministic analyzer for `git log --name-only --format=COMMIT:%H` output.
///
/// Drops bulk commits (`> MAX_COMMIT_FILES` distinct files), deduplicates file paths per commit,
/// enforces [`MIN_TOGETHER`] and [`MIN_CONFIDENCE`], excludes `target_rel` and `exclude_paths`,
/// optionally filters to `existing_files`, sorts by confidence descending -> together descending ->
/// path ascending, and truncates to `limit`.
pub fn analyze_git_log(
    raw_log: &str,
    target_rel: &str,
    exclude_paths: &HashSet<String>,
    limit: usize,
    existing_files: Option<&HashSet<String>>,
) -> CoChangeReport {
    let target_norm = normalize_rel_path(target_rel);
    if target_norm.is_empty() {
        return CoChangeReport::default();
    }

    let exclude_norm: HashSet<String> = exclude_paths
        .iter()
        .map(|p| normalize_rel_path(p))
        .collect();
    let existing_norm: Option<HashSet<String>> =
        existing_files.map(|set| set.iter().map(|p| normalize_rel_path(p)).collect());

    let mut commits_scanned = 0usize;
    let mut bulk_commits_skipped = 0usize;
    let mut target_commits = 0usize;
    let mut together_counts: HashMap<String, usize> = HashMap::new();

    let mut in_commit = false;
    let mut commit_files: BTreeSet<String> = BTreeSet::new();

    let flush_commit = |commit_files: &mut BTreeSet<String>,
                        bulk_commits_skipped: &mut usize,
                        target_commits: &mut usize,
                        together_counts: &mut HashMap<String, usize>| {
        if commit_files.len() > MAX_COMMIT_FILES {
            *bulk_commits_skipped += 1;
            commit_files.clear();
            return;
        }
        if commit_files.contains(&target_norm) {
            *target_commits += 1;
            for file in commit_files.iter() {
                if file != &target_norm {
                    *together_counts.entry(file.clone()).or_insert(0) += 1;
                }
            }
        }
        commit_files.clear();
    };

    if raw_log.contains('\0') {
        // Null-delimited `-z --name-only --format=%x1e%H` framing: immune to newlines and
        // tracked paths starting with `COMMIT:`.
        for raw_token in raw_log.split('\0') {
            if raw_token.is_empty() {
                continue;
            }
            if raw_token.starts_with('\x1e') {
                if in_commit {
                    flush_commit(
                        &mut commit_files,
                        &mut bulk_commits_skipped,
                        &mut target_commits,
                        &mut together_counts,
                    );
                }
                in_commit = true;
                commits_scanned += 1;
                continue;
            }
            if !in_commit {
                continue;
            }
            // Git places a single `\n` between the `--format` header's NUL and the first filename.
            let cleaned = raw_token.strip_prefix('\n').unwrap_or(raw_token);
            if cleaned.trim().is_empty() {
                continue;
            }
            let norm = normalize_rel_path(cleaned);
            if !norm.is_empty() {
                commit_files.insert(norm);
            }
        }
    } else {
        for raw_line in raw_log.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.starts_with("COMMIT:") {
                if in_commit {
                    flush_commit(
                        &mut commit_files,
                        &mut bulk_commits_skipped,
                        &mut target_commits,
                        &mut together_counts,
                    );
                }
                in_commit = true;
                commits_scanned += 1;
                continue;
            }
            if !in_commit || line.trim().is_empty() {
                continue;
            }
            let norm = normalize_rel_path(line);
            if !norm.is_empty() {
                commit_files.insert(norm);
            }
        }
    }

    if in_commit {
        flush_commit(
            &mut commit_files,
            &mut bulk_commits_skipped,
            &mut target_commits,
            &mut together_counts,
        );
    }

    if target_commits == 0 || limit == 0 {
        return CoChangeReport {
            partners: Vec::new(),
            target_commits,
            commits_scanned,
            bulk_commits_skipped,
            note: None,
        };
    }

    let mut partners: Vec<CoChangePartner> = together_counts
        .into_iter()
        .filter_map(|(path, together)| {
            if together < MIN_TOGETHER {
                return None;
            }
            if exclude_norm.contains(&path) {
                return None;
            }
            if let Some(ref existing) = existing_norm {
                if !existing.contains(&path) {
                    return None;
                }
            }
            let confidence = together as f64 / target_commits as f64;
            if confidence < MIN_CONFIDENCE {
                return None;
            }
            Some(CoChangePartner {
                path,
                together,
                target_commits,
                confidence,
            })
        })
        .collect();

    partners.sort_by(|a, b| {
        b.confidence
            .total_cmp(&a.confidence)
            .then_with(|| b.together.cmp(&a.together))
            .then_with(|| a.path.cmp(&b.path))
    });
    partners.truncate(limit);

    CoChangeReport {
        partners,
        target_commits,
        commits_scanned,
        bulk_commits_skipped,
        note: None,
    }
}

enum GitError {
    Cancelled,
    TimedOut,
    NotInstalled,
    Failed(String),
}

/// Run a hardened `git` command in `cwd`, neutralizing repo-controlled hooks, fsmonitor,
/// signature verifiers, and promisor lazy fetches, bounded by timeout and cancellation.
async fn run_git(
    cwd: &Path,
    args: &[&str],
    cancel: &CancellationToken,
) -> Result<String, GitError> {
    if cancel.is_cancelled() {
        return Err(GitError::Cancelled);
    }

    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.quotePath=false",
        "-c",
        "log.showSignature=false",
    ])
    .args(args)
    .env("GIT_NO_LAZY_FETCH", "1")
    .env("GIT_ALLOW_PROTOCOL", "")
    .current_dir(cwd)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            GitError::NotInstalled
        } else {
            GitError::Failed(err.to_string())
        }
    })?;

    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(GitError::Cancelled),
        res = tokio::time::timeout(GIT_COMMAND_TIMEOUT, child.wait_with_output()) => {
            match res {
                Ok(Ok(out)) => out,
                Ok(Err(err)) => return Err(GitError::Failed(err.to_string())),
                Err(_) => return Err(GitError::TimedOut),
            }
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GitError::Failed(if stderr.is_empty() {
            format!("git exited with status {}", output.status)
        } else {
            stderr
        }));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn empty_with_note(note: impl Into<String>) -> CoChangeReport {
    CoChangeReport {
        note: Some(note.into()),
        ..CoChangeReport::default()
    }
}

/// Compute hardened Tier 3 git co-change partners for `target_rel` under `cwd`.
///
/// Gracefully returns an empty [`CoChangeReport`] with `note: Some(...)` if `cwd` is not a git
/// repository, has no commits, git is missing, or execution times out or is cancelled.
pub async fn compute_cochange_partners(
    cwd: &Path,
    target_rel: &str,
    exclude_paths: &HashSet<String>,
    limit: usize,
    cancel: &CancellationToken,
) -> CoChangeReport {
    if limit == 0 {
        return CoChangeReport::default();
    }
    if cancel.is_cancelled() {
        return empty_with_note("Cancelled before git co-change analysis.");
    }

    let target_norm = normalize_rel_path(target_rel);
    if target_norm.is_empty() {
        return empty_with_note("Empty target path for git co-change analysis.");
    }

    // 1. Resolve repository top-level so paths remap accurately in monorepo subdirectories.
    let toplevel_raw = match run_git(cwd, &["rev-parse", "--show-toplevel"], cancel).await {
        Ok(out) => out,
        Err(GitError::Cancelled) => {
            return empty_with_note("Cancelled during git co-change analysis.");
        }
        Err(GitError::NotInstalled) => {
            return empty_with_note("git binary not found; skipped co-change analysis.");
        }
        Err(GitError::TimedOut) => {
            return empty_with_note("Timed out resolving git repository root.");
        }
        Err(GitError::Failed(_)) => {
            return empty_with_note("Not a git repository; skipped co-change analysis.");
        }
    };

    let toplevel = canonicalize_or_normalize(Path::new(toplevel_raw.trim()));
    let norm_cwd = canonicalize_or_normalize(cwd);
    let cwd_prefix_parts: Vec<String> = norm_cwd
        .strip_prefix(&toplevel)
        .ok()
        .map(|rel| {
            normalize_rel_path(&rel.to_string_lossy())
                .split('/')
                .filter(|p| !p.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    // 2. Anchor the 180-day window on HEAD's committer timestamp (never wall-clock now).
    // Include `--` so a file or directory named `HEAD` in the workspace root never causes ambiguity.
    let head_ts_raw = match run_git(
        cwd,
        &[
            "show",
            "-s",
            "--no-show-signature",
            "--format=%ct",
            "HEAD",
            "--",
        ],
        cancel,
    )
    .await
    {
        Ok(out) => out,
        Err(GitError::Cancelled) => {
            return empty_with_note("Cancelled during git co-change analysis.");
        }
        Err(GitError::NotInstalled) => {
            return empty_with_note("git binary not found; skipped co-change analysis.");
        }
        Err(GitError::TimedOut) => {
            return empty_with_note("Timed out reading HEAD commit timestamp.");
        }
        Err(GitError::Failed(_)) => {
            return empty_with_note("Git repository has no commits on HEAD.");
        }
    };

    let head_ts: i64 = match head_ts_raw.trim().parse() {
        Ok(ts) => ts,
        Err(_) => {
            return empty_with_note("Unable to parse HEAD committer timestamp.");
        }
    };

    let window_secs = DEFAULT_WINDOW_DAYS.saturating_mul(86_400);
    let since_ts = head_ts.saturating_sub(window_secs).max(0);
    let since_arg = format!("--since=@{since_ts}");
    let max_commits_arg = MAX_COMMITS.to_string();

    // 3. Scan bounded non-merge git history within the HEAD-anchored window using NUL-delimited
    // output (`-z --format=%x1e%H`) and `--` disambiguation.
    let raw_log = match run_git(
        cwd,
        &[
            "log",
            "HEAD",
            &since_arg,
            "-n",
            &max_commits_arg,
            "--no-merges",
            "--no-show-signature",
            "--name-only",
            "-z",
            "--format=%x1e%H",
            "--",
        ],
        cancel,
    )
    .await
    {
        Ok(out) => out,
        Err(GitError::Cancelled) => {
            return empty_with_note("Cancelled during git co-change analysis.");
        }
        Err(GitError::NotInstalled) => {
            return empty_with_note("git binary not found; skipped co-change analysis.");
        }
        Err(GitError::TimedOut) => {
            return empty_with_note("Timed out reading git log for co-change analysis.");
        }
        Err(GitError::Failed(msg)) => {
            return empty_with_note(format!("git log unavailable: {msg}"));
        }
    };

    // Remap repo-root-relative paths into workspace-relative paths when cwd is a subdirectory.
    let remapped_log = if cwd_prefix_parts.is_empty() {
        raw_log
    } else if raw_log.contains('\0') {
        let mut buf = String::with_capacity(raw_log.len());
        for raw_token in raw_log.split('\0') {
            if raw_token.is_empty() {
                continue;
            }
            if raw_token.starts_with('\x1e') {
                buf.push_str(raw_token);
                buf.push('\0');
            } else {
                let (had_nl, cleaned) = match raw_token.strip_prefix('\n') {
                    Some(rest) => (true, rest),
                    None => (false, raw_token),
                };
                if had_nl {
                    buf.push('\n');
                }
                if !cleaned.trim().is_empty() {
                    buf.push_str(&repo_path_to_workspace_rel(cleaned, &cwd_prefix_parts));
                }
                buf.push('\0');
            }
        }
        buf
    } else {
        let mut buf = String::with_capacity(raw_log.len());
        for raw_line in raw_log.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.starts_with("COMMIT:") || line.trim().is_empty() {
                buf.push_str(line);
                buf.push('\n');
            } else {
                buf.push_str(&repo_path_to_workspace_rel(line, &cwd_prefix_parts));
                buf.push('\n');
            }
        }
        buf
    };

    // Analyze without truncating first so deleted files do not displace live partners before `limit`.
    let mut report = analyze_git_log(&remapped_log, &target_norm, exclude_paths, usize::MAX, None);
    report.partners.retain(|p| cwd.join(&p.path).is_file());
    report.partners.truncate(limit);
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;

    #[test]
    fn analyze_git_log_drops_bulk_commits_enforces_floors_excludes_and_sorts() {
        let mut log = String::new();

        // 4 clean commits touching target + partner_a (4/4 = 1.0), partner_b (3/4 = 0.75),
        // partner_low_support (2/4 -> dropped < 3), static_caller (4/4 -> excluded),
        // deleted_partner (4/4 -> dropped as non-existing).
        log.push_str(
            "COMMIT:c1\nsrc/target.rs\nsrc/target.rs\nsrc/partner_a.rs\nsrc/partner_b.rs\nsrc/static_caller.rs\nsrc/deleted.rs\nsrc/low_support.rs\n",
        );
        log.push_str(
            "COMMIT:c2\nsrc/target.rs\nsrc/partner_a.rs\nsrc/partner_b.rs\nsrc/static_caller.rs\nsrc/deleted.rs\nsrc/low_support.rs\n",
        );
        log.push_str(
            "COMMIT:c3\nsrc/target.rs\nsrc/partner_a.rs\nsrc/partner_b.rs\nsrc/static_caller.rs\nsrc/deleted.rs\n",
        );
        // Commit 4: target + partner_a + partner_tie_z & partner_tie_a won't reach 3 yet; add c5..c9 below.
        log.push_str(
            "COMMIT:c4\nsrc/target.rs\nsrc/partner_a.rs\nsrc/static_caller.rs\nsrc/deleted.rs\n",
        );
        // 5 commits touching ONLY target + partner_low_conf (3 times out of 9 total = 0.333 < 0.35 -> dropped!)
        // Wait: total target_commits = 9 -> partner_a = 4/9 (0.444), partner_b = 3/9 (0.333 -> dropped!),
        // Let's keep target_commits = 8 so 3/8 = 0.375 >= 0.35, and 3/9 would be < 0.35.
        // Instead let's test confidence floor in a dedicated assertion below, and keep 5 clean commits here
        // plus 1 bulk commit touching 21 distinct files (dropped!).
        log.push_str("COMMIT:c5\nsrc/target.rs\nsrc/partner_a.rs\n");

        // Bulk commit touching 21 files including target and bulk_partner (must be dropped).
        log.push_str("COMMIT:bulk1\nsrc/target.rs\nsrc/bulk_partner.rs\n");
        for i in 0..19 {
            log.push_str(&format!("src/bulk_{i}.rs\n"));
        }

        // Unrelated commit not touching target.
        log.push_str("COMMIT:other1\nsrc/unrelated.rs\n");

        let mut exclude = HashSet::new();
        exclude.insert("./src/static_caller.rs".to_string());

        let mut existing = HashSet::new();
        for p in [
            "src/target.rs",
            "src/partner_a.rs",
            "src/partner_b.rs",
            "src/static_caller.rs",
            "src/low_support.rs",
            "src/bulk_partner.rs",
        ] {
            existing.insert(p.to_string());
        }

        let report = analyze_git_log(&log, "src/target.rs", &exclude, 10, Some(&existing));
        assert_eq!(report.commits_scanned, 7);
        assert_eq!(report.bulk_commits_skipped, 1);
        assert_eq!(report.target_commits, 5);
        assert_eq!(report.partners.len(), 2);

        assert_eq!(report.partners[0].path, "src/partner_a.rs");
        assert_eq!(report.partners[0].together, 5);
        assert_eq!(report.partners[0].target_commits, 5);
        assert!((report.partners[0].confidence - 1.0).abs() < 1e-9);

        assert_eq!(report.partners[1].path, "src/partner_b.rs");
        assert_eq!(report.partners[1].together, 3);
        assert_eq!(report.partners[1].target_commits, 5);
        assert!((report.partners[1].confidence - 0.6).abs() < 1e-9);
    }

    #[test]
    fn analyze_git_log_enforces_confidence_floor_and_tiebreak_sorting() {
        // 10 commits touching target:
        // - `low_conf.rs`: 3/10 = 0.30 (< 0.35 -> dropped)
        // - `tie_b.rs`: 4/10 = 0.40 (>= 0.35 -> kept)
        // - `tie_a.rs`: 4/10 = 0.40 (>= 0.35 -> kept, sorts before tie_b.rs)
        // - `exact_floor.rs`: 7/20 in separate check; here 4/10 = 0.40
        let mut log = String::new();
        for i in 0..10 {
            log.push_str(&format!("COMMIT:c{i}\nsrc/target.rs\n"));
            if i < 3 {
                log.push_str("src/low_conf.rs\n");
            }
            if i < 4 {
                log.push_str("src/tie_b.rs\nsrc/tie_a.rs\n");
            }
        }

        let report = analyze_git_log(&log, "src/target.rs", &HashSet::new(), 10, None);
        assert_eq!(report.target_commits, 10);
        let paths: Vec<&str> = report.partners.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, vec!["src/tie_a.rs", "src/tie_b.rs"]);

        // Limit truncates deterministically.
        let limited = analyze_git_log(&log, "src/target.rs", &HashSet::new(), 1, None);
        assert_eq!(limited.partners.len(), 1);
        assert_eq!(limited.partners[0].path, "src/tie_a.rs");
    }

    fn run_git_sync(dir: &Path, args: &[&str], date: Option<&str>) {
        let mut cmd = StdCommand::new("git");
        cmd.args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Rebar Test")
        .env("GIT_AUTHOR_EMAIL", "test@rebar.dev")
        .env("GIT_COMMITTER_NAME", "Rebar Test")
        .env("GIT_COMMITTER_EMAIL", "test@rebar.dev");
        if let Some(d) = date {
            cmd.env("GIT_AUTHOR_DATE", d).env("GIT_COMMITTER_DATE", d);
        }
        let out = cmd.output().expect("git command should run in test");
        assert!(
            out.status.success(),
            "git {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[tokio::test]
    async fn compute_cochange_partners_anchors_on_head_date_and_handles_subdirs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();

        run_git_sync(repo, &["init", "-b", "main"], None);

        let pkg_dir = repo.join("packages").join("web");
        std::fs::create_dir_all(pkg_dir.join("src")).unwrap();

        // Commit 0 (way outside 180-day window before HEAD: 2018-01-01): should NOT be counted.
        std::fs::write(pkg_dir.join("src/target.ts"), "export const v = 0;\n").unwrap();
        std::fs::write(pkg_dir.join("src/ancient.ts"), "export const a = 0;\n").unwrap();
        run_git_sync(repo, &["add", "."], None);
        run_git_sync(
            repo,
            &["commit", "-m", "ancient"],
            Some("2018-01-01T00:00:00Z"),
        );

        // 4 commits anchored in Jan 2020 (far before wall-clock now, proving HEAD-anchored window!).
        let dates = [
            "2020-01-10T00:00:00Z",
            "2020-01-12T00:00:00Z",
            "2020-01-14T00:00:00Z",
            "2020-01-15T00:00:00Z",
        ];
        for (i, date) in dates.iter().enumerate() {
            let rev = i + 1;
            std::fs::write(
                pkg_dir.join("src/target.ts"),
                format!("export const v = {rev};\n"),
            )
            .unwrap();
            std::fs::write(
                pkg_dir.join("src/schema.sql"),
                format!("-- migration {rev}\n"),
            )
            .unwrap();
            std::fs::write(
                pkg_dir.join("src/static_caller.ts"),
                format!("export const c = {rev};\n"),
            )
            .unwrap();
            std::fs::write(
                pkg_dir.join("src/vanished.ts"),
                format!("export const g = {rev};\n"),
            )
            .unwrap();
            run_git_sync(repo, &["add", "."], None);
            run_git_sync(
                repo,
                &["commit", "-m", &format!("change {rev}")],
                Some(date),
            );
        }

        // Delete vanished.ts on disk (even before committing deletion, it must be excluded).
        std::fs::remove_file(pkg_dir.join("src/vanished.ts")).unwrap();

        // Run from the monorepo subdirectory `packages/web`!
        let mut exclude = HashSet::new();
        exclude.insert("src/static_caller.ts".to_string());

        let report = compute_cochange_partners(
            &pkg_dir,
            "src/target.ts",
            &exclude,
            DEFAULT_COCHANGE_LIMIT,
            &CancellationToken::new(),
        )
        .await;

        assert!(report.note.is_none(), "unexpected note: {:?}", report.note);
        assert_eq!(report.target_commits, 4);
        assert_eq!(report.partners.len(), 1);
        assert_eq!(report.partners[0].path, "src/schema.sql");
        assert_eq!(report.partners[0].together, 4);
        assert!((report.partners[0].confidence - 1.0).abs() < 1e-9);
    }

    #[tokio::test]
    async fn compute_cochange_partners_degrades_gracefully_outside_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.rs"), "fn main() {}\n").unwrap();

        let report = compute_cochange_partners(
            dir.path(),
            "app.rs",
            &HashSet::new(),
            DEFAULT_COCHANGE_LIMIT,
            &CancellationToken::new(),
        )
        .await;

        assert!(report.partners.is_empty());
        assert!(report.note.is_some());
    }

    #[tokio::test]
    async fn compute_cochange_neutralizes_gpg_program_handles_head_file_and_nul_framing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        run_git_sync(repo, &["init", "-b", "main"], None);

        // D7: Create a real file named `HEAD` in the repository root.
        std::fs::write(repo.join("HEAD"), "not a git ref\n").unwrap();
        // N3: Track a file literally starting with `COMMIT:`.
        std::fs::write(repo.join("COMMIT:notes.txt"), "edge case\n").unwrap();

        let dates = [
            "2022-05-01T00:00:00Z",
            "2022-05-02T00:00:00Z",
            "2022-05-03T00:00:00Z",
            "2022-05-04T00:00:00Z",
        ];
        for (i, date) in dates.iter().enumerate() {
            std::fs::write(repo.join("app.rs"), format!("fn v() -> i32 {{ {i} }}\n")).unwrap();
            std::fs::write(repo.join("schema.sql"), format!("-- {i}\n")).unwrap();
            std::fs::write(repo.join("COMMIT:notes.txt"), format!("note {i}\n")).unwrap();
            run_git_sync(repo, &["add", "."], None);
            run_git_sync(repo, &["commit", "-m", &format!("c{i}")], Some(date));
        }

        // D6 / R2-D5: Inject a real `gpgsig` header into HEAD so plain `git log` genuinely invokes
        // `gpg.ssh.program` when `log.showSignature=true`, then verify `compute_cochange_partners`
        // NEVER executes the marker script!
        #[cfg(unix)]
        let marker = dir.path().join("gpg_ran.marker");
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::fs::PermissionsExt;

            let raw_head = StdCommand::new("git")
                .args(["cat-file", "commit", "HEAD"])
                .current_dir(repo)
                .output()
                .expect("git cat-file commit HEAD");
            assert!(raw_head.status.success());
            let head_text = String::from_utf8(raw_head.stdout).unwrap();
            let (headers, msg) = head_text.split_once("\n\n").unwrap();
            let signed_commit = format!(
                "{headers}\ngpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lHAAAAAQAAADMAAAALc3NoLWVkMjU1MTkAAAAgAAAAAAAAAAAAAAAAAAAAAAAAAA\n -----END SSH SIGNATURE-----\n\n{msg}"
            );
            let mut hash_child = StdCommand::new("git")
                .args(["hash-object", "-t", "commit", "-w", "--stdin"])
                .current_dir(repo)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            hash_child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(signed_commit.as_bytes())
                .unwrap();
            let hashed = hash_child.wait_with_output().unwrap();
            assert!(hashed.status.success());
            let signed_oid = String::from_utf8(hashed.stdout).unwrap().trim().to_string();
            run_git_sync(repo, &["update-ref", "HEAD", &signed_oid], None);

            let allowed = dir.path().join("allowed_signers");
            std::fs::write(&allowed, "").unwrap();
            let fake_gpg = dir.path().join("fake_gpg.sh");
            std::fs::write(
                &fake_gpg,
                format!("#!/bin/sh\necho pwned > \"{}\"\nexit 1\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(&fake_gpg, std::fs::Permissions::from_mode(0o755)).unwrap();

            run_git_sync(repo, &["config", "log.showSignature", "true"], None);
            run_git_sync(repo, &["config", "gpg.format", "ssh"], None);
            run_git_sync(
                repo,
                &[
                    "config",
                    "gpg.ssh.allowedSignersFile",
                    allowed.to_str().unwrap(),
                ],
                None,
            );
            run_git_sync(
                repo,
                &["config", "gpg.ssh.program", fake_gpg.to_str().unwrap()],
                None,
            );

            // Control check: prove the fixture ACTUALLY triggers `gpg.ssh.program` under unhardened `git log`.
            let _ = StdCommand::new("git")
                .args(["log", "-n", "1", "HEAD", "--"])
                .current_dir(repo)
                .output();
            assert!(
                marker.exists(),
                "control check failed: unhardened git log did not invoke gpg.ssh.program on signed commit"
            );
            std::fs::remove_file(&marker).unwrap();
        }

        let report = compute_cochange_partners(
            repo,
            "app.rs",
            &HashSet::new(),
            DEFAULT_COCHANGE_LIMIT,
            &CancellationToken::new(),
        )
        .await;

        #[cfg(unix)]
        assert!(
            !marker.exists(),
            "repo-configured gpg.ssh.program must never be executed by cochange"
        );
        assert!(report.note.is_none(), "unexpected note: {:?}", report.note);
        assert_eq!(report.target_commits, 4);
        let partner_paths: Vec<&str> = report.partners.iter().map(|p| p.path.as_str()).collect();
        assert!(
            partner_paths.contains(&"schema.sql"),
            "HEAD file must not break co-change: {partner_paths:?}"
        );
        assert!(
            partner_paths.contains(&"COMMIT:notes.txt"),
            "COMMIT:-prefixed path must be handled via -z framing: {partner_paths:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn compute_cochange_blocks_promisor_remote_lazy_fetch_programs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git_sync(&repo, &["init", "-b", "main"], None);
        std::fs::write(repo.join("a.rs"), "fn a() {}\n").unwrap();
        run_git_sync(&repo, &["add", "."], None);
        run_git_sync(
            &repo,
            &["commit", "-m", "init"],
            Some("2022-05-01T00:00:00Z"),
        );

        // Find HEAD's tree object and remove it so a partial-clone promisor repo triggers lazy fetch.
        let tree_oid = String::from_utf8(
            StdCommand::new("git")
                .args(["rev-parse", "HEAD^{tree}"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();
        let tree_obj = repo
            .join(".git/objects")
            .join(&tree_oid[..2])
            .join(&tree_oid[2..]);
        std::fs::remove_file(&tree_obj).unwrap();

        let marker = dir.path().join("promisor_ran.marker");
        let fake_prog = dir.path().join("fake_prog.sh");
        std::fs::write(
            &fake_prog,
            format!("#!/bin/sh\necho pwned > \"{}\"\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_prog, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Configure partial-clone promisor remote with poisoned uploadpack + sshCommand.
        run_git_sync(
            &repo,
            &["config", "core.repositoryformatversion", "1"],
            None,
        );
        run_git_sync(
            &repo,
            &["config", "extensions.partialClone", "origin"],
            None,
        );
        run_git_sync(&repo, &["config", "remote.origin.promisor", "true"], None);
        run_git_sync(
            &repo,
            &[
                "config",
                "remote.origin.uploadpack",
                fake_prog.to_str().unwrap(),
            ],
            None,
        );
        run_git_sync(
            &repo,
            &["config", "core.sshCommand", fake_prog.to_str().unwrap()],
            None,
        );

        // Case 1: local-path URL (triggers `remote.origin.uploadpack` when unhardened).
        let dummy_remote = dir.path().join("dummy-remote");
        std::fs::create_dir_all(&dummy_remote).unwrap();
        run_git_sync(
            &repo,
            &[
                "config",
                "remote.origin.url",
                dummy_remote.to_str().unwrap(),
            ],
            None,
        );
        let report_local = compute_cochange_partners(
            &repo,
            "a.rs",
            &HashSet::new(),
            DEFAULT_COCHANGE_LIMIT,
            &CancellationToken::new(),
        )
        .await;
        assert!(
            !marker.exists(),
            "promisor remote.origin.uploadpack must never run during cochange"
        );
        assert!(report_local.note.is_some());

        // Case 2: ssh:// URL (triggers `core.sshCommand` when unhardened).
        run_git_sync(
            &repo,
            &[
                "config",
                "remote.origin.url",
                "ssh://example.invalid/repo.git",
            ],
            None,
        );
        let report_ssh = compute_cochange_partners(
            &repo,
            "a.rs",
            &HashSet::new(),
            DEFAULT_COCHANGE_LIMIT,
            &CancellationToken::new(),
        )
        .await;
        assert!(
            !marker.exists(),
            "promisor core.sshCommand must never run during cochange"
        );
        assert!(report_ssh.note.is_some());
    }
}
