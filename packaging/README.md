<p align="center">
  <img src="assets/logo.svg" width="64" height="64" alt="Rebar logo" />
</p>

# Rebar Plugin

LSP, AST, persistent eval, and transactional edits for AI coding agents — 11 lean eager local MCP tools + compact 4-line routing rules + bundled `rebar` skill backed by one native Rust binary ([rebar.fm](https://rebar.fm)).

## Tools

- **Semantic LSP intelligence (`lsp`, `lsp_rename`):** Definitions, references, hover, symbols, diagnostics, blast-radius `impact` (with tree-sitter and git co-change fallback when no LSP is installed), and previewed cross-file renames with workspace coverage guards.
- **Structural AST search & rewrites (`ast_grep`, `ast_edit`):** Syntax-aware pattern search and previewed rewrites ignoring comments and strings.
- **Snapshot-verified block edits (`snapshot_read`, `block_edit`):** Folded `:outline` reads, stale-safe `[path#TAG]` snapshots, `sym:` declaration edits, cross-file cut-and-move, 2-line context echoes, and instant post-edit diagnostics (`diagnostics: true`).
- **Transactional undo (`undo`):** Durable SHA-256 conflict-checked rollback of committed `tx_N` multi-file edits without `git checkout` (also available offline via `rebar undo`).
- **Persistent kernels & workspace lifecycle (`eval`, `open_workspace`, `close_workspace`):** Stateful Python (`py`) and JavaScript/Bun (`js`) kernels with `tool.lsp` / `tool.ast_grep` / `tool.read` bridges and searchable `res_N` output handles.

- **Review and retrieval** — Preview `ast_edit` or `lsp_rename`, read the diff via `result_read`, and repeat with the returned `plan_id` and `apply: true`. Use `lsp` with `action: "locate"` to validate indexed code in the active worktree. Batch diagnostics with `files`.

## Runtime & Verification

- **Offline platform ZIPs** bundle native `bin/rebar` beside `bin/launch.sh` (zero network on first launch).
- **Universal packages** verify and cache the matching release binary into `${PLUGIN_DATA}/bin/rebar-<version>` against pinned `checksums.sha256` (supporting `gh` CLI and `GH_TOKEN`/`GITHUB_TOKEN` for private releases).
- Local `python3` (3.9+) and `bun` or `node` are only required for `eval`.
- Run `rebar doctor` to verify language servers, eval runtimes, and detected Antigravity, Claude Code, Codex, and OpenCode profiles.
- Run `rebar update` to upgrade to the latest SHA-256-verified release and refresh embedded plugins/rules.
- Run `rebar stats` for local-only usage metrics (`REBAR_STATS=0` disables; `OTEL_EXPORTER_OTLP_ENDPOINT` optionally enables OTLP/HTTP JSON trace export).

## Security

Rebar runs locally as your OS user, and `eval` executes local code. Only enable this plugin for agents and workspaces you trust.
