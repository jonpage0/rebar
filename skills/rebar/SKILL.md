---
name: rebar
description: Optional syntax reference for block_edit and advanced eval after choosing Rebar.
---

# Rebar reference

Rebar is optional. Native tools usually suffice for routine changes, searches and one-off analysis. The examples below apply only to operations you've chosen to perform with Rebar.

## Workspace and verification

Reuse a workspace handle or absolute directory. An absolute file or path can identify its workspace. Keep the same workspace for saved results, plans, snapshots and kernels.

For an indexed hit from another checkout, `lsp` can verify the destination with `action:"locate"`, destination `workspace`, relative `file`, SHA-256 `version` and `symbol`. An optional `start_byte` is a UTF-8 offset. References and impact can clarify an ambiguous dependency. Diagnostics accept one file or an explicit `files` batch of up to 64. A wildcard checks cached files only. Report partial coverage. Standalone Swift and iOS fallbacks need Xcode or project tests.

## Guarded changes

For `ast_edit` and `lsp_rename`, preview, inspect coverage and repeat the same request with `apply:true` and `plan_id`. Read the full diff with `result_read` using the returned `diff_id`. Preview again if stale. Use `diagnostics:true` for immediate checks. Only override a coverage warning after verifying the omitted mentions.

To change an exported JS/TS name and its consumers together, start at the declaration with `include_reexports:true`. Explicit aliases stay intact. For `undo`, specify `tx_id`. Use `dry_run:true` to check first and `preserve_edits:true` for later changes on other lines. Stop on ambiguity. Only `force:true` overwrites newer content.

## Snapshot and patch grammar

Read each affected range first with `snapshot_read`. Use `file:1-20,80-100`, `file:-30`, `file:5+20` or `file:outline`. Append `:full` to repeat unchanged content. Use the returned headers and prefix replacement lines with `+`.

```text
[src/example.rs#ABCD]
PUT sym:MyStruct::method:
+    fn method(&self) -> usize {
+        42
+    }

CUT sym:old_helper @moved

[src/other.rs#EF01]
PUT <1 @moved
```

- Replace a block with `PUT N*:`, a symbol with `PUT sym:name:` or inclusive lines with `PUT N.=M:`.
- Insert with `PUT <N:` or `PUT >N:`. These also accept blocks or symbols. `<1` starts a file and `>$` ends it.
- Move with `CUT target @name` and `PUT >target @name`. `REM` deletes a file and `MV DEST` moves it.

## Reusing data

Use `result_read` with `id`, optional `query`, `regex`, zero-based `offset` and `limit` up to 100. Follow `next_offset`. Use the actual result ID while inputs are unchanged.

`eval` runs as the OS user. The persistent `js` and `py` kernels have read-only helpers `tool.lsp`, `tool.ast_grep`, `tool.snapshot_read`, `tool.result`, `tool.last_result` and `tool.results`. Await them without passing a workspace. Print the answer. Keep variables across turns or use `reset:true` to start over.

With `ast_grep(captures:true)` each saved row contains `captures`. Both `$X` and `$$$ARGS` produce arrays under their names without dollar signs. Each node has `kind`, `text` and a half-open UTF-8 byte range relative to the match. Sequence captures skip punctuation and comments.

```js
const rows = (await tool.result("res_1")).items
print(rows.map(r => r.captures.ARGS.map(n => n.kind)))
```
