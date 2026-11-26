# Agy Rebar

Structural Rust reinforcement for Antigravity — a standalone MCP server and plugin focused on local code intelligence and execution. It complements Antigravity's native `read_file`, `edit_file`, and `write_file` (which stay best for everyday reads, small targeted edits, and new files) with cross-file LSP navigation, blast-radius impact analysis, and shadow-safe symbol renames; structural AST search and rewrites; persistent Python and JavaScript/Bun kernels; and snapshot-verified large/block/multi-file edits with instant post-edit diagnostics and transactional undo.

Antigravity keeps its own agent loop and permissions. The server runs as your OS user; an `eval` cell can execute local code. Only enable it for agents and work you trust.

`agy-rebar` ships as a single native binary with **no Bun or Node dependency to run the MCP server itself**. Local `python3` (3.9+) and `bun` or `node` are only required if you use the `eval` tool (`py` / `js` persistent kernels).

## Tools

`agy-rebar` exposes ten local coding tools:

- `open_workspace`, `close_workspace` — manage isolated workspace handles, snapshots, registers, edit transaction journals, stored result handles, and persistent eval kernels
- `lsp`, `lsp_rename` — cross-file semantic navigation, diagnostics, blast-radius `impact` analysis, and shadow-safe previewable symbol renames
- `ast_grep`, `ast_edit` — structural syntax search and previewable AST rewrites
- `eval` — persistent stateful Python (`py`) and JavaScript/Bun (`js`) kernels with in-cell `tool.lsp`, `tool.ast_grep`, `tool.snapshot_read` (`tool.read`), and `tool.result` / `tool.results` bridges
- `snapshot_read`, `block_edit` — verified `[path#TAG]` range/tail reads and stale-safe edits for large line ranges (`PUT N.=M:`), whole AST/Markdown blocks (`PUT N*:`), multi-file batches, and cross-file cut-and-move (`CUT N* @reg` → `PUT <M @reg`) without re-emitting large target blocks
- `undo` — list, dry-run, and conflict-checked rollback of committed `tx_N` transactions from `block_edit`, `ast_edit`, and `lsp_rename` without `git checkout`

### Highlights (v0.3.0)

- **Blast-radius impact:** Run `lsp` with `action: "impact"` before refactoring shared symbols to inspect a bounded caller/reference tree along with affected test files.
- **Instant post-edit diagnostics:** Pass `diagnostics: true` on `block_edit`, `ast_edit` (`apply: true`), or `lsp_rename` (`apply: true`) to receive LSP errors and warnings on touched files in the same tool call.
- **Transactional `undo`:** Every committed `block_edit`, `ast_edit`, and `lsp_rename` records a `tx_N` transaction; reverse multi-file edits safely in dirty worktrees using `undo` (`list: true`, `dry_run: true`, `tx_id`, `force`).
- **Searchable result handles (`res_N`):** Large `ast_grep` and `lsp` queries return a concise preview plus a `res_N` handle so `eval` cells can inspect, filter, or group the complete dataset via `await tool.result("res_N")` and `await tool.results()` without rerunning or flooding context.
- **Personal usage stats & optional OpenTelemetry:** Local NDJSON usage ledger (`agy-rebar stats`) surfaces per-tool calls, error rates, p50/p95 latencies, MCP client breakdown, and unused tools (`0 calls`), plus dormant OTLP/HTTP JSON trace export when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.

## Install

### Option 1: One-Command Auto-Install for Antigravity & T3 Code (recommended)

The `agy-rebar` binary embeds the entire Antigravity plugin bundle (`plugin.json`, `mcp_config.json`, `assets/logo.svg`, `rules/AGENTS.md`, `bin/launch.sh`) and auto-detects both **stock Antigravity** (`~/.gemini/config`) and **every T3 Code Antigravity provider profile** (`~/.t3/userdata/providers/antigravity/*/config`):

```sh
# Build from source (or download the prebuilt binary from GitHub Releases):
cargo build --release

# Preview detected Antigravity & T3 Code profiles first:
./target/release/agy-rebar install --dry-run

# Install the self-contained plugin into all detected profiles:
./target/release/agy-rebar install

# Useful flags:
#   --clean-legacy         Remove legacy `agy-devkit` plugins, standalone `mcpServers` entries, & old rule symlinks
#   --target antigravity   Install only into ~/.gemini/config
#   --target t3            Install only into T3 Code Antigravity profiles
#   --profile <DIR>        Install into a custom config root (e.g. a workspace `.agents` folder)
#   --symlink              Symlink the binary instead of copying (handy during local dev)
#
# Remove cleanly later:
./target/release/agy-rebar uninstall
```

### Option 2: Antigravity Plugin — Offline Platform ZIP (zero network on first run)

Download the archive for your platform (`darwin-arm64`, `darwin-x64`, `linux-x64`, or `linux-arm64`) from GitHub Releases (`agy-rebar-<version>-<target>.zip`):

1. Extract the ZIP. It contains an `agy-rebar/` directory with the native `bin/agy-rebar` binary bundled alongside `bin/launch.sh`.
2. Validate and install it:

   ```sh
   agy plugin validate --strict ./agy-rebar
   agy plugin install ./agy-rebar
   ```

No network access is required on first launch.

### Option 3: Antigravity Plugin — Universal Package & Release Marketplace

Each GitHub Release publishes both:
- `agy-rebar-<version>-universal.zip` — packages the tiny POSIX `/bin/sh` launcher (`bin/launch.sh`) together with the release's pinned `checksums.sha256`. On first launch it checks for a bundled binary at `${PLUGIN_ROOT}/bin/agy-rebar`, then reuses `${PLUGIN_DATA}/bin/agy-rebar-<version>` if cached, or downloads the release binary for your OS/CPU (`darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`), verifies its pinned SHA-256 against `checksums.sha256`, and atomically caches it into `${PLUGIN_DATA}/bin/`.
- `marketplace.json` — a strict-validated marketplace manifest referencing the release's `agy-rebar-<version>-universal.zip` URL and pinned 64-hex `sha256`.

Install from an extracted universal release ZIP:

```sh
agy plugin validate --strict ./agy-rebar
agy plugin install ./agy-rebar
```

Or validate/install via the GitHub Release's `marketplace.json` URL (for example, `https://github.com/jonpage/agy-rebar/releases/download/v0.3.0/marketplace.json`).

If a release's `checksums.sha256` (matching `packaging/plugin.json`'s `version`) has been committed into `packaging/checksums.sha256`, you can also install directly from GitHub:

```sh
agy plugin install https://github.com/jonpage/agy-rebar/tree/main/packaging
```

Without a committed `packaging/checksums.sha256` (or bundled `bin/agy-rebar`), `bin/launch.sh` intentionally fails closed rather than executing an unverified download; install from a GitHub Release offline ZIP, universal ZIP, or release `marketplace.json` instead.

> Note: If you publish or fork this repository under a different GitHub owner/org, update `jonpage/agy-rebar` in `packaging/plugin.json` and `packaging/bin/launch.sh` (or set `AGY_REBAR_REPO=<owner>/<repo>` when packing). At runtime, `bin/launch.sh` also honors `AGY_REBAR_REPO` and `AGY_REBAR_RELEASE_BASE_URL` overrides (for internal mirrors or local testing).

### Option 4: Direct Binary Install (`cargo`, Homebrew prefix, or any MCP client)

Requires Rust (`cargo` 1.85+):

```sh
cargo build --release
install -m 0755 target/release/agy-rebar ~/.local/bin/agy-rebar
# Or install into your Homebrew bin directory on macOS:
# install -m 0755 target/release/agy-rebar "$(brew --prefix)/bin/agy-rebar"
```

Register the binary directly in `~/.gemini/config/mcp_config.json` (only if you are not using the plugin install):

```json
{
  "mcpServers": {
    "agy-rebar": {
      "command": "/Users/<you>/.local/bin/agy-rebar"
    }
  }
}
```

Because `agy-rebar` speaks standard stdio MCP (`2024-11-05`, `2025-03-26`, `2025-06-18`), you can also register the same binary in Claude Code (`claude mcp add agy-rebar -- ~/.local/bin/agy-rebar`) or Codex (`codex mcp add agy-rebar -- ~/.local/bin/agy-rebar`).

Optionally include [rules/rebar.md](rules/rebar.md) in your agent rules.

## Verify Your Setup

1. **Check language servers and eval runtimes:**

   ```sh
   agy-rebar doctor
   ```

   `agy-rebar doctor` checks for installed language servers (`tsgo`, `tsc`, `typescript-language-server`, `basedpyright-langserver`, `pyright-langserver`, `rust-analyzer`, `gopls`, `clangd`, `zls`) and optional `eval` runtimes (`python3`, `bun`, `node`), printing status and install hints.
   - `snapshot_read`, `block_edit`, `undo`, `ast_grep`, `ast_edit`, and workspace management work out of the box with no external runtime.
   - `eval` uses local `python3` for `py` cells and `bun` (or `node`) for `js` cells.
   - `lsp` and `lsp_rename` use whichever compatible language server is installed for your project's language.

2. **Verify inside Antigravity:**

   Start a new local Antigravity thread. In `/mcp`, look for the plugin server `agy-rebar_tools` (or `agy-rebar` for a direct install). Ask the agent to open your project, set a Python or JavaScript variable in `eval`, then print it in the next turn. A live second result proves the kernel persisted. If MCP approval is requested, review the specific call.

The plugin ships its own always-on rules (`rules/AGENTS.md`) and eager declarations for all 10 coding tools; it does not edit global `AGENTS.md`, change permissions, or configure other agents. If you already registered a direct `agy-rebar` server, keep only one registration for the same workspace. T3 may use a separate Antigravity profile: a stock CLI installation is not proof that tools are loaded in T3. Install the plugin in the profile that runs the agent and verify in a fresh thread there.

## Personal Usage Stats & Optional OpenTelemetry

Every MCP tool call is appended as a compact local NDJSON record to a single unified ledger (`~/Library/Application Support/agy-rebar/usage.jsonl` on macOS, `~/.local/share/agy-rebar/usage.jsonl` on Linux) — zero network traffic, zero file contents, zero code snippets, and only the workspace directory basename (never full paths).

Inspect which agents/clients call `agy-rebar`, p50/p95 latencies, error rates, and which tools are unused (`0 calls`):

```sh
agy-rebar stats                  # last 30 days (default)
agy-rebar stats --since 7d       # 7d, 24h, 30m, 60s, or all
agy-rebar stats --by-client      # always show per-client MCP clientInfo table
agy-rebar stats --json           # machine-readable JSON output
agy-rebar stats --reset          # delete the local usage ledger
```

Environment controls:
- `AGY_REBAR_STATS=0` (`false` / `off` / `no`) — disable local usage logging completely.
- `AGY_REBAR_STATS_FILE=/path/to/usage.jsonl` — override the local ledger file path.
- `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` — optional dormant OTLP/HTTP JSON trace export (for example `http://127.0.0.1:4318` for Grafana Tempo, Jaeger, SigNoz, or Honeycomb). Stays 100% off unless set. Also honors `OTEL_EXPORTER_OTLP_HEADERS` (`key=value,...`) and `OTEL_SERVICE_NAME`.

## Packaging & Releases (Maintainers)

`scripts/pack-plugin.sh` is a pure POSIX `/bin/sh` script with zero Bun or Node dependency (requires `zip`; runs `agy plugin validate --strict` automatically when `agy` is on `PATH`):

```sh
# Build an offline platform-specific plugin ZIP:
sh scripts/pack-plugin.sh --offline darwin-arm64 target/release/agy-rebar

# Build the universal plugin ZIP and strict-validated dist/marketplace.json:
sh scripts/pack-plugin.sh --universal checksums.sha256
```

Artifacts are written under `dist/`:
- `dist/agy-rebar-<version>-<target>.zip` (offline, native `bin/agy-rebar` bundled)
- `dist/agy-rebar-<version>-universal.zip` (universal POSIX launcher + `checksums.sha256`)
- `dist/marketplace.json` (generated by `--universal` with the release ZIP URL and pinned 64-hex `sha256`)

Tagging `v<version>` (for example, `git tag v0.3.0 && git push origin v0.3.0`) triggers `.github/workflows/release.yml`, which builds release binaries for `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu`, generates `checksums.sha256`, packs all four offline plugin ZIPs plus the universal plugin ZIP and `marketplace.json`, and attaches every artifact to the GitHub Release. To also enable direct GitHub installs from `tree/main/packaging`, commit the published release's `checksums.sha256` to `packaging/checksums.sha256` matching `packaging/plugin.json`'s `version`.
