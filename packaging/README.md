# Agy Rebar Plugin

Structural Rust reinforcement for Antigravity, complementing native `read_file`, `edit_file`, and `write_file` with 10 eager local coding tools via the native `agy-rebar` binary:

- **Workspace & undo:** `open_workspace`, `close_workspace`, `undo` (conflict-checked rollback of committed `tx_N` multi-file transactions without `git checkout`)
- **Semantic LSP intelligence:** `lsp` (definitions, references, hover, symbols, diagnostics, and blast-radius `impact` trees with affected test files) and `lsp_rename`
- **Structural AST search & rewrites:** `ast_grep`, `ast_edit`
- **Snapshot-verified block edits:** `snapshot_read`, `block_edit` (pass `diagnostics: true` on `block_edit`, `ast_edit`, or `lsp_rename` for immediate post-edit LSP diagnostics)
- **Persistent execution & result inspection:** `eval` (stateful Python and JavaScript kernels that can inspect full `res_N` datasets from large `ast_grep`/`lsp` queries via `await tool.result("res_N")` and `await tool.results()`)

## Runtime & Launch

- **Offline platform ZIPs** bundle `bin/agy-rebar` alongside `bin/launch.sh`, which immediately executes the bundled binary with zero network access on first launch.
- **Universal packages** run `bin/launch.sh`, which checks for a bundled binary first, reuses `${PLUGIN_DATA}/bin/agy-rebar-<version>` when cached, or downloads the platform release binary verified against `checksums.sha256`.
- Local `python3` (3.9+) and `bun` or `node` are only required if you use the `eval` tool. Run `agy-rebar doctor` to check available language servers and eval runtimes.
- Run `agy-rebar stats` (`--since 7d`, `--by-client`, `--json`, `--reset`) to inspect local tool usage, latencies, error rates, and unused tools. Set `AGY_REBAR_STATS=0` to disable local logging, or set `OTEL_EXPORTER_OTLP_ENDPOINT` to optionally emit OTLP/HTTP JSON trace spans to a collector.

## Security

The MCP server runs as your OS user, and `eval` executes local code. Only enable this plugin for agents and workspaces you trust.
