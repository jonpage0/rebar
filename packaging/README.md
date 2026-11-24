# Agy Devkit Plugin

Standalone Antigravity plugin complementing native `read_file`, `edit_file`, and `write_file` with semantic LSP navigation and renames (`lsp`, `lsp_rename`), structural AST search and rewrites (`ast_grep`, `ast_edit`), persistent Python and JavaScript kernels (`eval`), and large/block/multi-file edits (`snapshot_read`, `block_edit`) via the native `agy-devkit` binary.

## Runtime & Launch

- **Offline platform ZIPs** bundle `bin/agy-devkit` alongside `bin/launch.sh`, which immediately executes the bundled binary with zero network access on first launch.
- **Universal packages** run `bin/launch.sh`, which checks for a bundled binary first, reuses `${PLUGIN_DATA}/bin/agy-devkit-<version>` when cached, or downloads the platform release binary verified against `checksums.sha256`.
- Local `python3` (3.9+) and `bun` or `node` are only required if you use the `eval` tool. Run `agy-devkit doctor` to check available language servers and eval runtimes.

## Security

The MCP server runs as your OS user, and `eval` executes local code. Only enable this plugin for agents and workspaces you trust.
