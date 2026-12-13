## Coding with rebar

- **Claude Code:** `mcp__rebar__*` tools are deferred — load them immediately via `ToolSearch` (`select:mcp__rebar__lsp,mcp__rebar__lsp_rename,mcp__rebar__ast_grep,mcp__rebar__ast_edit,mcp__rebar__block_edit,mcp__rebar__snapshot_read,mcp__rebar__eval,mcp__rebar__undo`) before coding, reviewing, or refactoring.
- Use `rebar` (`rebar_tools` in Antigravity) by default for compiler-backed and structural work: `lsp` (`diagnostics` after code edits, `impact`/`references`/`definition` before refactors), `lsp_rename` for renames (never regex/sed), `ast_grep`/`ast_edit` for AST search/rewrites, and `block_edit` + `undo` for multi-hunk or declaration edits.
- Keep native tools for routine reads, small edits, new files, and `.md`/`.sql`/config files — do **not** call `snapshot_read` just to read ordinary files (use it only for `[path#TAG]` snapshots before `block_edit`, `:outline` on large files, or disjoint ranges).
- Preview `lsp_rename`/`ast_edit` before `apply: true`, report LSP startup errors or unchecked files instead of assuming zero errors, and load the `rebar` skill for `block_edit` syntax or `eval` bridges.
