---
name: rebar
description: Playbook for the rebar MCP server (LSP navigation/impact/diagnostics/renames, AST search/rewrites, snapshot-verified block edits, persistent Python/JS eval, and transactional undo). Load when using block_edit patch syntax, eval bridge helpers, or multi-file refactor workflows.
---

# Rebar Playbook

Use the `rebar` MCP server (`rebar_tools` in Antigravity plugins) when accuracy depends on language semantics, syntax structure, post-edit diagnostics, or safe multi-file rollback. Keep native file tools for routine small reads/edits, new files, and `.sql`/`.md`/config files.

## Workspace Binding

- Pass a `workspace` UUID handle from `open_workspace` / `snapshot_read(root)` to keep persistent `eval` kernels and snapshot dedup state across turns.
- Or pass an absolute project directory path directly in `workspace` (auto-reuses any open handle for that root).
- Or omit `workspace` when targeting an absolute `file` or `path` (auto-resolves the enclosing repo root).
- Call `close_workspace` only when done with the workspace, not after every turn.

## LSP Navigation, Impact, Diagnostics & Renames

- **Before changing a signature or deleting/refactoring a shared symbol:** call `lsp` with `action: "impact"` (`depth: 1..4`, includes tree-sitter fallback + git co-change partners; `cochange: false` to omit) or `action: "references"`.
- **Navigation:** `lsp` supports `definition`, `type_definition`, `implementation`, `hover`, `symbols` (`file: "<path>"` or `file: "*"` with `query`), `incoming_calls`, `outgoing_calls`, `diagnostics`, and `status`. `lsp` is strictly read-only.
- **Cross-file symbol renames:** call `lsp_rename` without `apply` first to preview locations and inspect any workspace coverage-guard warnings. Repeat the exact request with the returned `plan_id`, `apply: true` and `diagnostics: true`. Pass `force: true` only after verifying unlisted code mentions are unrelated same-name symbols.
- **Failure handling:** if an LSP fails to start or reports unchecked files, report the exact failure and fix hint rather than assuming zero errors. Run `rebar doctor` to probe servers and runtimes.

### Check the live worktree

- Run `lsp` with `action: "status"` and `file` or use `rebar doctor --file PATH` to see the root, server and fallback mode. A ready server still needs a diagnostics call.
- For agent-context code hits, verify the source and environment. Use `action: "locate"` with the destination `workspace`, the relative `document` in `file`, and its SHA-256 `version`. Supply `symbol` to identify a live declaration and optionally `start_byte` for matching bytes. Resolve ambiguity locally. Never patch an indexed offset directly.
- For a group of changes, use `action: "diagnostics"` with `files` (1–64 explicit paths) instead of `file`. A wildcard only checks cached files. Preserve independent build and test checks.
- Swift uses SourceKit-LSP. SwiftPM, build-server and compilation database roots take priority. Standalone Swift and iOS Simulator checks are partial. Confirm native app behavior and deployment settings with the project's Xcode build and tests.
- For impact, `limit` controls displayed rows. Review coverage notices and follow saved pages. Syntax and Git suggestions are heuristic.

## AST Search & Rewrites

- `ast_grep` matches syntax patterns ignoring comments/strings (`$X` = single node, `$$$ARGS` = sequence; omit `lang` to infer per file extension across `.ts`/`.tsx`).
- `ast_edit` rewrites matched syntax (`pat` -> `out`). Preview first (omit `apply`), then repeat with the returned `plan_id`, `apply: true` and `diagnostics: true`. Use `lsp_rename` instead for semantic symbol renames.

### Review and apply

The MCP preview includes a workspace-specific `plan_id` and a `diff_id` for paging the diff. Keep the same workspace and arguments. A stale plan, a new match or a malformed AST replacement requires a new preview. The rename coverage override cannot bypass a stale plan. Do not reuse plans across server restarts.

Use `result_read` with `workspace`, `id` (for example `res_3`), optional `query`, `regex`, zero-based `offset` and `limit` (1–100, default 20). Follow `next_offset` until absent. No Python or JS runtime is needed.

## Snapshot Reads & `block_edit` Patch Grammar

Use `snapshot_read` to inspect large files and obtain a verified `[path#TAG]` header:
- Outline folding: `path:outline` or `path:outline:budget=N`
- Line ranges: `path:START-END`, `path:1-20,80-100`, `path:-30` (tail), `path:N-` (to EOF), `path:N+K` (omit `offset`/`limit` when using inline ranges)
- Unchanged ranges deduplicate to a 1-line ref; append `:full` or `:raw` to re-emit verbatim.

Pass verified `[path#TAG]` sections to `block_edit` (with `diagnostics: true` for immediate post-edit LSP checks). Prefer structural targets over raw line ranges to avoid ±1 boundary clips:

```text
[src/example.rs#ABCD]
PUT sym:MyStruct::method:
+    fn method(&self) -> usize {
+        42
+    }

PUT 18*:
+fn replace_enclosing_block() {}

PUT >sym:helper:
+fn inserted_after_helper() {}

CUT sym:old_helper @moved

[src/other.rs#EF01]
PUT <1 @moved
```

Supported ops after `[path#TAG]`:
- Replace: `PUT N*:` (AST/Markdown block at line `N`), `PUT sym:Name:` / `PUT sym:Type::method:`, `PUT N.=M:` (inclusive line range)
- Insert before/after: `PUT <N:`, `PUT >N:`, `PUT <N*:`, `PUT >N*:`, `PUT <sym:Name:`, `PUT >sym:Name:` (`<1` = BOF, `>$` = EOF) with `+line` body lines
- Cut / paste: `CUT N* @reg`, `CUT sym:Name @reg`, `CUT N.=M @reg` -> `PUT <M @reg` / `PUT >N* @reg` / `PUT sym:Name @reg`
- File ops: `REM` (delete file), `MV DEST` (move/rename file)

Responses echo 2 surrounding context lines (`N|`) around each hunk.

## Persistent `eval` & Saved Result Handles (`res_N`)

- `eval` keeps persistent `py` and `js` (Bun/Node) kernels per workspace handle (`reset: true` restarts only the selected language; print with `print` / `console.log`).
- Large outputs from `ast_grep`, `lsp`, `ast_edit`, and `eval` auto-spill to `res_N`.
- Inside `eval` cells, await read-only workspace helpers without `workspace`:
  - `await tool.lsp({ action, file, ... })`
  - `await tool.ast_grep({ pat, ... })`
  - `await tool.snapshot_read({ path })` (alias `tool.read`)
  - `await tool.result("res_N", { query, regex, offset, limit })`
  - `await tool.last_result()` / `await tool.results()`

## Transactional `undo`

- Every committed `block_edit`, `ast_edit(apply: true)`, and `lsp_rename(apply: true)` records a durable `tx_N` transaction checked with SHA-256 hashes across restarts.
- Call `undo` with `list: true`, `dry_run: true`, `tx_id: "tx_N"`, and `force: true` only when intentionally overwriting newer disk edits (or run `rebar undo` offline in the CLI).
