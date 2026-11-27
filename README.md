# Rebar

Structural Rust reinforcement for AI coding agents ([rebar.fm](https://rebar.fm)) — a standalone MCP server and multi-harness installer for **Antigravity**, **T3 Code**, **Claude Code**, and **Codex**. It complements each harness's native file tools with cross-file LSP navigation, blast-radius impact analysis, and shadow-safe symbol renames; structural AST search and rewrites; persistent Python and JavaScript/Bun kernels; snapshot-verified large/block/multi-file edits with instant post-edit diagnostics and transactional undo; and local personal usage telemetry.

Your agent harness keeps its own loop and permissions. The server runs as your OS user; an `eval` cell can execute local code. Only enable it for agents and work you trust.

`rebar` ships as a single native Rust binary (`rebar-mcp` crate) with **no Bun or Node dependency to run the MCP server itself**. Local `python3` (3.9+) and `bun` or `node` are only required if you use the `eval` tool (`py` / `js` persistent kernels).

## Tools

`rebar` exposes ten local coding tools over standard stdio MCP (`2024-11-05`, `2025-03-26`, `2025-06-18`):

- `open_workspace`, `close_workspace` — manage isolated workspace handles, snapshots, registers, edit transaction journals, stored result handles, and persistent eval kernels
- `lsp`, `lsp_rename` — cross-file semantic navigation, diagnostics, blast-radius `impact` analysis, and shadow-safe previewable symbol renames
- `ast_grep`, `ast_edit` — structural syntax search and previewable AST rewrites
- `eval` — persistent stateful Python (`py`) and JavaScript/Bun (`js`) kernels with in-cell `tool.lsp`, `tool.ast_grep`, `tool.snapshot_read` (`tool.read`), and `tool.result` / `tool.results` bridges
- `snapshot_read`, `block_edit` — verified `[path#TAG]` range/tail reads and stale-safe edits for large line ranges (`PUT N.=M:`), whole AST/Markdown blocks (`PUT N*:`), multi-file batches, and cross-file cut-and-move (`CUT N* @reg` → `PUT <M @reg`) without re-emitting large target blocks
- `undo` — list, dry-run, and conflict-checked rollback of committed `tx_N` transactions from `block_edit`, `ast_edit`, and `lsp_rename` without `git checkout`

### Highlights (v0.3.0)

- **Multi-harness auto-install:** `rebar install` auto-detects and installs into **Antigravity** (`~/.gemini/config`), **T3 Code** (`~/.t3/userdata/providers/antigravity/*/config`), **Claude Code** (`~/.claude.json` + `~/.claude-*/.claude.json`), and **Codex** (`~/.codex/config.toml`).
- **Blast-radius impact:** Run `lsp` with `action: "impact"` before refactoring shared symbols to inspect a bounded caller/reference tree along with affected test files.
- **Instant post-edit diagnostics:** Pass `diagnostics: true` on `block_edit`, `ast_edit` (`apply: true`), or `lsp_rename` (`apply: true`) to receive LSP errors and warnings on touched files in the same tool call.
- **Transactional `undo`:** Every committed `block_edit`, `ast_edit`, and `lsp_rename` records a `tx_N` transaction; reverse multi-file edits safely in dirty worktrees using `undo` (`list: true`, `dry_run: true`, `tx_id`, `force`).
- **Searchable result handles (`res_N`):** Large `ast_grep` and `lsp` queries return a concise preview plus a `res_N` handle so `eval` cells can inspect, filter, or group the complete dataset via `await tool.result("res_N")` and `await tool.results()` without rerunning or flooding context.
- **Personal usage stats & optional OpenTelemetry:** Unified local NDJSON usage ledger (`rebar stats --by-client`) tracks every tool call across Antigravity, T3 Code, Claude Code, and Codex — surfacing latencies, error rates, and unused tools (`0 calls`), plus dormant OTLP/HTTP JSON trace export when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.

## Install

### Option 1: One-Command Auto-Install for Antigravity, T3 Code, Claude Code, & Codex (recommended)

The `rebar` binary embeds the entire Antigravity plugin bundle (`plugin.json`, `mcp_config.json`, `assets/logo.svg`, `rules/AGENTS.md`, `bin/launch.sh`) and registers itself cleanly in every detected agent harness:

```sh
# Build from source (or download a prebuilt binary from GitHub Releases):
cargo build --release

# Preview all detected Antigravity, T3 Code, Claude Code, & Codex profiles first:
./target/release/rebar install --dry-run

# Install into all detected harnesses:
./target/release/rebar install

# Useful flags:
#   --clean-legacy         Remove legacy `agy-devkit` / `agy-rebar` plugins, standalone entries, & old rule symlinks
#   --target antigravity   Install only into ~/.gemini/config
#   --target t3            Install only into T3 Code Antigravity profiles
#   --target claude        Install ~/.local/bin/rebar and register in Claude Code (~/.claude.json & profiles)
#   --target codex         Install ~/.local/bin/rebar and register in Codex (~/.codex/config.toml)
#   --profile <DIR>        Install into a custom Antigravity config root (e.g. a workspace `.agents` folder)
#   --symlink              Symlink the binary instead of copying (handy during local dev)
#
# Remove cleanly later:
./target/release/rebar uninstall
```

### Option 2: Antigravity Plugin — Offline Platform ZIP (zero network on first run)

Download the archive for your platform (`darwin-arm64`, `darwin-x64`, `linux-x64`, or `linux-arm64`) from GitHub Releases (`rebar-<version>-<target>.zip`):

1. Extract the ZIP. It contains a `rebar/` directory with the native `bin/rebar` binary bundled alongside `bin/launch.sh`.
2. Validate and install it:

   ```sh
   agy plugin validate --strict ./rebar
   agy plugin install ./rebar
   ```

No network access is required on first launch.

### Option 3: Antigravity Plugin — Universal Package & Release Marketplace

Each GitHub Release publishes both:
- `rebar-<version>-universal.zip` — packages the tiny POSIX `/bin/sh` launcher (`bin/launch.sh`) together with the release's pinned `checksums.sha256`. On first launch it checks for a bundled binary at `${PLUGIN_ROOT}/bin/rebar`, then reuses `${PLUGIN_DATA}/bin/rebar-<version>` if cached, or downloads the release binary for your OS/CPU (`darwin-arm64`, `darwin-x64`, `linux-x64`, `linux-arm64`), verifies its pinned SHA-256 against `checksums.sha256`, and atomically caches it into `${PLUGIN_DATA}/bin/`.
- `marketplace.json` — a strict-validated marketplace manifest referencing the release's `rebar-<version>-universal.zip` URL and pinned 64-hex `sha256`.

Install from an extracted universal release ZIP:

```sh
agy plugin validate --strict ./rebar
agy plugin install ./rebar
```

Or validate/install via the GitHub Release's `marketplace.json` URL (for example, `https://github.com/jonpage/rebar/releases/download/v0.3.0/marketplace.json`).

If a release's `checksums.sha256` (matching `packaging/plugin.json`'s `version`) has been committed into `packaging/checksums.sha256`, you can also install directly from GitHub:

```sh
agy plugin install https://github.com/jonpage/rebar/tree/main/packaging
```

Without a committed `packaging/checksums.sha256` (or bundled `bin/rebar`), `bin/launch.sh` intentionally fails closed rather than executing an unverified download; install from a GitHub Release offline ZIP, universal ZIP, or release `marketplace.json` instead.

> Note: If you publish or fork this repository under a different GitHub owner/org, update `jonpage/rebar` in `packaging/plugin.json` and `packaging/bin/launch.sh` (or set `REBAR_REPO=<owner>/<repo>` when packing). At runtime, `bin/launch.sh` also honors `REBAR_REPO` and `REBAR_RELEASE_BASE_URL` overrides (for internal mirrors or local testing).

### Option 4: Direct Binary Install (`cargo` or Homebrew prefix)

Requires Rust (`cargo` 1.85+):

```sh
cargo build --release
install -m 0755 target/release/rebar ~/.local/bin/rebar
# Or install into your Homebrew bin directory on macOS:
# install -m 0755 target/release/rebar "$(brew --prefix)/bin/rebar"
```

Register manually in any MCP host if you prefer not to use `rebar install`:

- **Claude Code:** `claude mcp add --scope user rebar -- ~/.local/bin/rebar`
- **Codex:** `codex mcp add rebar -- ~/.local/bin/rebar`
- **Antigravity (direct, non-plugin):** add `"rebar": { "command": "/Users/<you>/.local/bin/rebar" }` under `mcpServers` in `~/.gemini/config/mcp_config.json`

Optionally include [rules/rebar.md](rules/rebar.md) in your agent rules (`AGENTS.md` / `CLAUDE.md`).

## Verify Your Setup

1. **Check language servers, eval runtimes, and detected agent harnesses:**

   ```sh
   rebar doctor
   ```

   `rebar doctor` checks for installed language servers (`tsgo`, `tsc`, `typescript-language-server`, `basedpyright-langserver`, `pyright-langserver`, `rust-analyzer`, `gopls`, `clangd`, `zls`), optional `eval` runtimes (`python3`, `bun`, `node`), and all detected Antigravity, T3 Code, Claude Code, and Codex profiles.
   - `snapshot_read`, `block_edit`, `undo`, `ast_grep`, `ast_edit`, and workspace management work out of the box with no external runtime.
   - `eval` uses local `python3` for `py` cells and `bun` (or `node`) for `js` cells.
   - `lsp` and `lsp_rename` use whichever compatible language server is installed for your project's language.

2. **Verify inside your agent:**

   Start a fresh thread in Antigravity, T3 Code, Claude Code, or Codex. Look for `rebar_tools` (Antigravity plugin) or `rebar` (Claude Code / Codex / direct install). Ask the agent to open your project, set a Python or JavaScript variable in `eval`, then print it in the next turn. A live second result proves the kernel persisted.

## Personal Usage Stats & Optional OpenTelemetry

Every MCP tool call across all harnesses is appended as a compact local NDJSON record to a single unified ledger (`~/Library/Application Support/rebar/usage.jsonl` on macOS, `~/.local/share/rebar/usage.jsonl` on Linux) — zero network traffic, zero file contents, zero code snippets, and only the workspace directory basename (never full paths).

Inspect which agents/clients call `rebar`, p50/p95 latencies, error rates, and which tools are unused (`0 calls`):

```sh
rebar stats                  # last 30 days (default)
rebar stats --since 7d       # 7d, 24h, 30m, 60s, or all
rebar stats --by-client      # always show per-client MCP clientInfo table
rebar stats --json           # machine-readable JSON output
rebar stats --reset          # delete the local usage ledger
```

Environment controls:
- `REBAR_STATS=0` (`false` / `off` / `no`) — disable local usage logging completely.
- `REBAR_STATS_FILE=/path/to/usage.jsonl` — override the local ledger file path.
- `OTEL_EXPORTER_OTLP_ENDPOINT` or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` — optional dormant OTLP/HTTP JSON trace export (for example `http://127.0.0.1:4318` for Grafana Tempo, Jaeger, SigNoz, or Honeycomb). Stays 100% off unless set. Also honors `OTEL_EXPORTER_OTLP_HEADERS` (`key=value,...`) and `OTEL_SERVICE_NAME`.

## Packaging & Releases (Maintainers)

`scripts/pack-plugin.sh` is a pure POSIX `/bin/sh` script with zero Bun or Node dependency (requires `zip`; runs `agy plugin validate --strict` automatically when `agy` is on `PATH`):

```sh
# Build an offline platform-specific plugin ZIP:
sh scripts/pack-plugin.sh --offline darwin-arm64 target/release/rebar

# Build the universal plugin ZIP and strict-validated dist/marketplace.json:
sh scripts/pack-plugin.sh --universal checksums.sha256
```

Artifacts are written under `dist/`:
- `dist/rebar-<version>-<target>.zip` (offline, native `bin/rebar` bundled)
- `dist/rebar-<version>-universal.zip` (universal POSIX launcher + `checksums.sha256`)
- `dist/marketplace.json` (generated by `--universal` with the release ZIP URL and pinned 64-hex `sha256`)

Tagging `v<version>` (for example, `git tag v0.3.0 && git push origin v0.3.0`) triggers `.github/workflows/release.yml`, which builds release binaries for `aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`, and `aarch64-unknown-linux-gnu`, generates `checksums.sha256`, packs all four offline plugin ZIPs plus the universal plugin ZIP and `marketplace.json`, and attaches every artifact to the GitHub Release. To also enable direct GitHub installs from `tree/main/packaging`, commit the published release's `checksums.sha256` to `packaging/checksums.sha256` matching `packaging/plugin.json`'s `version`.
