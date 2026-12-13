## Coding with rebar

- **Claude Code** — load deferred tools before coding or review via `ToolSearch` (`select:mcp__rebar__lsp,mcp__rebar__lsp_rename,mcp__rebar__ast_grep,mcp__rebar__ast_edit,mcp__rebar__block_edit,mcp__rebar__snapshot_read,mcp__rebar__result_read,mcp__rebar__eval,mcp__rebar__undo`).
- Use Rebar (`rebar_tools` in Antigravity). After code edits run `lsp` diagnostics on the changed file or batch `files`. Report partial or unchecked results. Before refactors use impact or references. For an indexed hit in another checkout use `lsp` locate with the destination workspace, relative file, version and symbol.
- Use `lsp_rename` for renames (never regex/sed), `ast_grep` and `ast_edit` for syntax. Preview rewrites and renames first. Repeat with the returned `plan_id` and `apply: true`. Use `result_read` for saved pages.
- Keep native tools for routine reads, small edits, new files, Markdown, SQL and config. Use `snapshot_read` for outlines, disjoint ranges or verified `block_edit` + `undo` on multi-hunk and declaration edits. Load the `rebar` skill for patch syntax or eval bridges.
