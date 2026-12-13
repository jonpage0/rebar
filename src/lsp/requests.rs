//! File-specific readiness, explicit diagnostic sets and read-only handoff from
//! an indexed checkout. A version is evidence, never an edit authorization.
use super::*;
use crate::types::ContentItem;

pub(crate) async fn status_for_file(
    manager: &LspManager,
    cwd: &Path,
    file: &str,
    cancel: &CancellationToken,
) -> RebarResult<ToolResult> {
    let path = resolve_target_file(cwd, file).await?;
    let rel = format_rel_path(&path, cwd);
    let Some((family, _)) = detect_language(&path) else {
        return Ok(ToolResult::with_structured(
            vec![ContentItem::text(format!(
                "{rel}: unsupported (no built-in language server mapping)"
            ))],
            json!({"file":rel,"state":"unsupported"}),
        ));
    };
    let root = find_project_root_for_family(family, &path, cwd);
    let client = match manager
        .get_or_start_for_family(family, &root, cwd, cancel)
        .await
    {
        Ok(c) => c,
        Err(err @ RebarError::Cancelled(_)) => return Err(err),
        Err(err) => {
            return Ok(ToolResult::with_structured(
                vec![ContentItem::text(format!(
                    "{rel}: unavailable, unchecked. {err}"
                ))],
                json!({"file":rel, "state":"unavailable","root":root,"reason":err.to_string()}),
            ))
        }
    };
    let caps = client.capability_summary().await;
    let mode = if family == LanguageFamily::Swift && !has_any_marker(&root, family.root_markers()) {
        if cfg!(target_os = "macos") && is_ios_root(&root) {
            "iOS Simulator fallback"
        } else {
            "standalone Swift fallback"
        }
    } else {
        "project"
    };
    let text = format!("{rel}: {} ready ({mode}), root={} command={}\nCapabilities: {}. Run diagnostics to check the file.",
        client.server_id,root.display(),client.command_display,caps.join(", "));
    Ok(ToolResult::with_structured(
        vec![ContentItem::text(text)],
        json!({"file":rel,"state":"ready","server":client.server_id,"root":root,"mode":mode,"capabilities":caps}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Locate {
    file: String,
    version: String,
    start_byte: Option<usize>,
    symbol: Option<String>,
}

pub(crate) async fn locate(
    manager: &LspManager,
    cwd: &Path,
    mut args: Value,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    args.as_object_mut().unwrap().remove("action");
    let input: Locate = serde_json::from_value(args)
        .map_err(|e| RebarError::InvalidInput(format!("Invalid locate arguments: {e}")))?;
    if input.version.len() != 64 || !input.version.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(RebarError::InvalidInput(
            "version must be the indexed SHA-256 (64 hex characters).".into(),
        ));
    }
    if Path::new(&input.file).is_absolute() {
        return Err(RebarError::InvalidInput(
            "Pass the relative document path in file and the destination worktree in workspace."
                .into(),
        ));
    }
    let path = resolve_target_file(cwd, &input.file).await?;
    if !path.starts_with(cwd) {
        return Err(RebarError::InvalidInput(
            "Indexed document resolves outside this workspace.".into(),
        ));
    }
    let content = tokio::fs::read_to_string(&path).await?;
    let live = sha256_hex(content.as_bytes());
    let same = live.eq_ignore_ascii_case(&input.version);
    let rel = format_rel_path(&path, cwd);
    let mut data = json!({"workspace":cwd,"file":rel,"matches":same,"version":live});
    let mut text = format!(
        "{rel}: {}. Live SHA-256 {live}.",
        if same {
            "indexed bytes match"
        } else {
            "worktree differs, indexed offsets ignored"
        }
    );
    if let Some(offset) = input.start_byte.filter(|_| same) {
        let before = content.get(..offset).ok_or_else(|| {
            RebarError::InvalidInput(
                "start_byte must be a UTF-8 boundary within the matching document.".into(),
            )
        })?;
        let line = before.bytes().filter(|b| *b == b'\n').count() + 1;
        let col = before
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .encode_utf16()
            .count()
            + 1;
        data["span_start"] = json!({"line":line,"column":col});
        let _ = write!(text, "\nIndexed span starts at {line}:{col} (UTF-16).");
    }
    if let Some(symbol) = input.symbol {
        if symbol.trim().is_empty() {
            return Err(RebarError::InvalidInput("symbol cannot be blank".into()));
        }
        let request: LspArgs =
            serde_json::from_value(json!({"action":"symbols","file":rel,"query":symbol}))?;
        let result = run_lsp_detailed(manager, cwd, request, cancel).await?;
        let items = result.stored.map(|s| s.5).unwrap_or_default();
        let matches: Vec<_> = items
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| {
                let name = item["name"].as_str().unwrap_or_default();
                (name == symbol || name.split('(').next() == Some(symbol.as_str()))
                    && item["path"] == rel
            })
            .collect();
        let state = match matches.len() {
            0 => "not found",
            1 => "unique",
            _ => "ambiguous",
        };
        let _ = write!(
            text,
            "\nLive LSP declarations for {symbol}: {state} ({}).",
            matches.len()
        );
        for item in matches.iter().take(20) {
            let _ = write!(
                text,
                "\n  {}:{}:{} {}",
                rel,
                item["line"],
                item["column"],
                item["container"].as_str().unwrap_or_default()
            );
        }
        data["resolution"] = json!(state);
        data["count"] = json!(matches.len());
        data["candidates"] = json!(matches.iter().take(20).collect::<Vec<_>>());
        if matches.len() > 20 {
            text.push_str("\nShowing 20 candidates. Use symbols to inspect the rest.");
        }
    }
    if tokio::fs::read(&path).await? != content.as_bytes() {
        return Err(RebarError::InvalidInput(
            "File changed during lookup. Retry locate.".into(),
        ));
    }
    Ok(ToolResult::with_structured(
        vec![ContentItem::text(text)],
        data,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiagnosticSet {
    files: Vec<PathBuf>,
}

pub(crate) async fn batch(
    manager: &LspManager,
    cwd: &Path,
    mut args: Value,
    cancel: CancellationToken,
) -> RebarResult<ToolResult> {
    args.as_object_mut().unwrap().remove("action");
    let set: DiagnosticSet = serde_json::from_value(args).map_err(|e| {
        RebarError::InvalidInput(format!(
            "Use files instead of file for batched diagnostics: {e}"
        ))
    })?;
    if !(1..=64).contains(&set.files.len())
        || set
            .files
            .iter()
            .any(|p| p.as_os_str().is_empty() || p == Path::new("*"))
    {
        return Err(RebarError::InvalidInput(
            "Provide 1 to 64 explicit file paths for diagnostics.".into(),
        ));
    }
    let report = collect_diagnostic_set(manager, cwd, &set.files, cancel)
        .await
        .ok_or_else(|| RebarError::InvalidInput("No files could be checked.".into()))?;
    let mut files = BTreeMap::new();
    for path in &set.files {
        let rel = format_rel_path(&canonicalize_or_normalize(&cwd.join(path)), cwd);
        files.insert(rel, json!({"state":"clean","errors":0,"warnings":0}));
    }
    for (file, d) in &report.items {
        if !is_error_or_warning(d.severity) {
            continue;
        }
        if let Some(row) = files.get_mut(file) {
            let k = if d.severity == Some(DiagnosticSeverity::WARNING) {
                "warnings"
            } else {
                "errors"
            };
            row[k] = json!(row[k].as_u64().unwrap_or(0) + 1);
            row["state"] = json!("issues");
        }
    }
    for (file, reason) in &report.unchecked {
        let state = if reason.starts_with("partial check") {
            "partial"
        } else if reason.starts_with("no built-in") {
            "unsupported"
        } else if reason.starts_with("file not found") {
            "missing"
        } else {
            "unchecked"
        };
        let row = files.entry(file.clone()).or_insert(json!({}));
        row["state"] = json!(state);
        row["reason"] = json!(reason);
    }
    let text = report.render().replacen("(post-edit)", "(batch)", 1);
    Ok(ToolResult::with_structured(
        vec![ContentItem::text(text)],
        json!({
            "issues":report.items.iter().filter(|(_,d)|is_error_or_warning(d.severity)).count(),
            "files":files,"checked":report.checked,"unchecked":report.unchecked.len(),"servers":report.servers
        }),
    ))
}
