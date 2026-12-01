# Rebar

Structural Rust reinforcement for AI coding agents ([rebar.fm](https://rebar.fm)) — a standalone MCP server and multi-harness installer for **Antigravity**, **Claude Code**, **Codex**, and **OpenCode**. It complements each harness's native file tools with cross-file LSP navigation, blast-radius impact analysis, and shadow-safe symbol renames; structural AST search and rewrites; persistent Python and JavaScript/Bun kernels; snapshot-verified large/block/multi-file edits with instant post-edit diagnostics and transactional undo; and local personal usage telemetry.

Your agent harness keeps its own loop and permissions. The server runs as your OS user; an `eval` cell can execute local code. Only enable it for agents and work you trust.

`rebar` ships as a single native Rust binary (`rebar-mcp` crate) with **no Bun or Node dependency to run the MCP server itself**. Local `python3` (3.9+) and `bun` or `node` are only required if you use the `eval` tool (`py` / `js` persistent kernels).

## Tools

`rebar` exposes ten local coding tools over standard stdio MCP (`2024-11-05`, `2025-03-26`, `2025-06-18`):

- `open_workspace`, `close_workspace` — manage isolated workspace handles, snapshots, registers, edit transaction journals, stored result handles, and persistent eval kernels (other tools also accept an absolute directory path directly in `workspace` or infer the enclosing repo root from an absolute `file`/`path`)
- `lsp`, `lsp_rename` — cross-file semantic navigation, diagnostics, blast-radius `impact` analysis, and shadow-safe previewable symbol renames
- `ast_grep`, `ast_edit` — structural syntax search and previewable AST rewrites
- `eval` — persistent stateful Python (`py`) and JavaScript/Bun (`js`) kernels with in-cell `tool.lsp`, `tool.ast_grep`, `tool.snapshot_read` (`tool.read`), and `tool.result` / `tool.results` bridges
- `snapshot_read`, `block_edit` — verified `[path#TAG]` range/tail/outline reads and stale-safe edits preferring AST/Markdown blocks (`PUT N*:`, `PUT sym:Name:`), multi-file batches, and cross-file cut-and-move (`CUT N* @reg` → `PUT <M @reg`) with 2-line surrounding boundary context (`N|`) in every response
- `undo` — list, dry-run, and conflict-checked rollback of committed `tx_N` transactions from `block_edit`, `ast_edit`, and `lsp_rename` without `git checkout`

### Highlights (v0.4.0)

- **Client-aware preview budgets & `eval` auto-spill:** Adapts inline preview byte budgets per MCP `clientInfo` (8 KiB for Antigravity, 12 KiB default) across `eval`, `ast_grep`, `ast_edit`, and `lsp`. Oversized `eval` output automatically spills into searchable `res_N` line handles with head+tail previews and exact next-call pagination hints; `tool.result("res_N", { query, regex, offset, limit })` supports both regex filtering and multi-term BM25 ranking.
- **AST/Markdown `:outline` folding, session dedup & `sym:` block edits:** Read large files as folded signatures with `snapshot_read(path: "file.rs:outline")` or `:outline:budget=N` (ranking public/top-level declarations and disclosing `omitted=K`), auto-deduplicate unchanged already-read ranges (`:full` to bypass), and edit declarations by symbol name (`PUT sym:Type::method:`, `CUT sym:Name @reg`, `PUT >sym:Name:`).
- **Three-tier honest `lsp impact`:** Defaults to 1-hop callers (`depth: 1`, opt-in `2..=4`) labelled `lsp (verified)`, degrades cleanly to a tree-sitter syntactic scan (`tree-sitter (syntactic heuristic)`) when no LSP server is installed, and surfaces HEAD-anchored git co-change partners absent from static callers (`cochange: false` to omit) with tail-first heuristic shedding under byte budgets.
- **Durable `undo` across restarts & offline CLI recovery:** Workspace edit transactions (`block_edit`, `ast_edit`, `lsp_rename`) persist atomically under `<data_local_dir>/rebar/journals/` with content-addressed blobs and SHA-256 conflict checks — reversible both in MCP (`undo`) and offline via `rebar undo --list|--dry-run|--tx-id <tx_N>`.
- **Multi-harness auto-install, schema footprint & W3C trace propagation:** `rebar install` auto-detects and installs into **Antigravity**, **Claude Code**, **Codex**, and **OpenCode**; `rebar doctor` reports `tools/list` + instructions byte/token footprint; `tools/call` propagates W3C `_meta.traceparent` into optional OTLP/HTTP JSON trace spans; `rebar stats --by-client` tracks local personal usage telemetry.

## Install

### Option 1: One-Command Release Install (macOS & Linux, Private or Public Repo)

Downloads the matching prebuilt binary (`darwin-arm64`, `darwin-x64`, `linux-x64`, or `linux-arm64`) from the GitHub Release, verifies its SHA-256 against `checksums.sha256`, installs `~/.local/bin/rebar`, and runs `rebar install` to configure all detected harnesses (**Antigravity**, **Claude Code**, **Codex**, and **OpenCode**):

```sh
# With `gh` authenticated (works for private and public repos):
gh release download v0.4.0 --repo jonpage0/rebar --pattern install.sh --output - | sh

# Or install the latest release directly via GitHub API / `gh`:
gh api repos/jonpage0/rebar/contents/scripts/install.sh -H "Accept: application/vnd.github.raw" | sh

# Headless Linux/VPS without `gh` (using GH_TOKEN):
GH_TOKEN=<token> curl -fsSL -H "Authorization: Bearer $GH_TOKEN" \
  -H "Accept: application/vnd.github.raw" \
  https://api.github.com/repos/jonpage0/rebar/contents/scripts/install.sh | sh

# Pass flags through to `rebar install` (e.g. preview or binary-only):
gh release download v0.4.0 --repo jonpage0/rebar --pattern install.sh --output - | sh -s -- --dry-run
gh release download v0.4.0 --repo jonpage0/rebar --pattern install.sh --output - | sh -s -- --binary-only
```

Or build from source and run `rebar install` directly (the `rebar` binary embeds the entire Antigravity plugin bundle `plugin.json`, `mcp_config.json`, `assets/logo.svg`, `rules/AGENTS.md`, `bin/launch.sh`, plus the OpenCode plugin):

```sh
# Build from source (or install via `cargo install --git https://github.com/jonpage0/rebar --tag v0.4.0`):
cargo build --release

# Preview all detected Antigravity, Claude Code, Codex, & OpenCode profiles first:
./target/release/rebar install --dry-run

# Install into all detected harnesses:
./target/release/rebar install

# Useful flags:
#   --clean-legacy         Remove legacy `agy-devkit` / `agy-rebar` plugins, standalone entries, & old rule symlinks
#   --no-rules             Skip adding/updating the marked rebar rules block in Claude Code's CLAUDE.md and Codex/OpenCode's AGENTS.md (installed by default; removed by `rebar uninstall`)
#   --no-opencode-plugin   Skip installing the embedded OpenCode server+TUI plugin (~/.config/opencode/plugins/rebar)
#   --target antigravity   Install only into detected Antigravity profiles
#   --target claude        Install ~/.local/bin/rebar and register in Claude Code (~/.claude.json & profiles)
#   --target codex         Install ~/.local/bin/rebar and register in Codex (~/.codex/config.toml)
#   --target opencode      Install ~/.local/bin/rebar, register in OpenCode (~/.config/opencode/opencode.json), and install the OpenCode plugin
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

Or validate/install via the GitHub Release's `marketplace.json` URL (for example, `https://github.com/jonpage0/rebar/releases/download/v0.4.0/marketplace.json`).

If a release's `checksums.sha256` (matching `packaging/plugin.json`'s `version`) has been committed into `packaging/checksums.sha256`, you can also install directly from GitHub:

```sh
agy plugin install https://github.com/jonpage0/rebar/tree/main/packaging
```

Without a committed `packaging/checksums.sha256` (or bundled `bin/rebar`), `bin/launch.sh` intentionally fails closed rather than executing an unverified download; install from a GitHub Release offline ZIP, universal ZIP, or release `marketplace.json` instead.

> Note: If you publish or fork this repository under a different GitHub owner/org, update `jonpage0/rebar` in `packaging/plugin.json` and `packaging/bin/launch.sh` (or set `REBAR_REPO=<owner>/<repo>` when packing). At runtime, `bin/launch.sh` also honors `REBAR_REPO`, `REBAR_RELEASE_BASE_URL`, `GH_TOKEN`/`GITHUB_TOKEN`, and authenticated `gh` CLI (for private releases).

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
- **OpenCode:** `opencode mcp add --global rebar -- ~/.local/bin/rebar serve`
- **Antigravity (direct, non-plugin):** add `"rebar": { "command": "/Users/<you>/.local/bin/rebar" }` under `mcpServers` in `~/.gemini/config/mcp_config.json`

Optionally include [rules/rebar.md](rules/rebar.md) in your agent rules (`AGENTS.md` / `CLAUDE.md`).

## Verify Your Setup

1. **Check language servers, eval runtimes, and detected agent harnesses:**

   ```sh
   rebar doctor
   ```

   `rebar doctor` actively probes installed language servers (running a real LSP `initialize` handshake for `tsrs`, `tsgo`, `tsc`, `typescript-language-server`, `basedpyright-langserver`, `pyright-langserver`, `rust-analyzer`, `gopls`, `clangd`, `zls`), optional `eval` runtimes (`python3`, `bun`, `node`), TypeScript server selection for the target workspace (`--workspace <DIR>`), all detected Antigravity, Claude Code, Codex, and OpenCode profiles, and Rebar's `tools/list` + server instructions byte/estimated-token footprint.

   **TypeScript language server priority & override (`REBAR_TS_SERVER`):** By default, Rebar prefers project-local `effect-tsgo` (`effect-tsgo tsrs --lsp --stdio`), then project-local `tsrs`, then `tsrs` on `PATH`, then `tsgo` / TypeScript 7+ `tsc` / `typescript-language-server` (and falls back automatically to the next candidate if a server crashes). Set `REBAR_TS_SERVER` to `auto`, `effect-tsgo`, `tsrs`, `tsgo`, `tsc`, `typescript-language-server`, or a path to an executable to override server selection, and run `rebar doctor --workspace <DIR>` to see which server will be used and why.

   To inspect or reverse persisted edit transactions offline after a crash or server restart:

   ```sh
   rebar undo --list
   rebar undo --dry-run
   rebar undo --tx-id tx_1
   ```

   Set `REBAR_JOURNAL=0` (`false`/`off`/`no`) to disable disk persistence or `REBAR_JOURNAL_DIR=/path` to override the journal root.
   - `snapshot_read`, `block_edit`, `undo`, `ast_grep`, `ast_edit`, and workspace management work out of the box with no external runtime.
   - `eval` uses local `python3` for `py` cells and `bun` (or `node`) for `js` cells.
   - `lsp` and `lsp_rename` use whichever compatible language server is installed for your project's language.

2. **Verify inside your agent:**

   Start a fresh thread in Antigravity, Claude Code, Codex, or OpenCode. Look for `rebar_tools` (Antigravity plugin) or `rebar` (Claude Code / Codex / OpenCode / direct install; in OpenCode Code Mode, Rebar is exposed under `tools["rebar"]`). Ask the agent to open your project, set a Python or JavaScript variable in `eval`, then print it in the next turn. A live second result proves the kernel persisted.

## OpenCode Plugin & Configuration (`rebar config`)

Installing into OpenCode (`rebar install` / `rebar install --target opencode`) embeds and installs a zero-dependency OpenCode v2 server + TUI plugin at `~/.config/opencode/plugins/rebar/` (pass `--no-opencode-plugin` to opt out). Every hook can be configured globally in `~/.config/rebar/config.json` (or per-project in `.rebar/config.json`) via either the `rebar config` CLI or custom OpenCode slash commands:

- **Auto-injected LSP diagnostics (`opencode.auto_diagnostics`):** Runs warm Rebar LSP diagnostics after OpenCode's native `edit`, `write`, and `patch` calls and appends errors directly to the tool output (reusing the session's active Rebar workspace handle). Configurable severity (`error` | `warning` | `all`) and per-patch file cap.
- **Pre-tool guardrails (`opencode.guardrails.*`):** Detects bulk in-place shell renames (`sed -i` / `perl -pi` on source code) and `edit(replaceAll: true)` identifier renames — configurable in `warn` mode (default, appends `<rebar-guardrail>`) or `block` mode (rejects before execution), or disabled completely.
- **Session context & compaction preservation (`opencode.session_context.*`):** Preserves the active Rebar `workspace` handle across turns and compaction and injects a 1-line summary of healthy LSP servers for the workspace.
- **Code Mode tool pinning (`opencode.codemode.pin_tools`):** Pins high-frequency Rebar tools into OpenCode's always-visible Code Mode catalog.
- **Custom OpenCode slash commands & TUI dialog:**
  - `/rebar [status|config|toggle|doctor|undo|stats]` — inspect live status or run any subcommand without triggering an LLM turn
  - `/rebar-config [show|get|set|toggle|reset] [--project]` — configure Rebar live from chat (changes apply immediately)
  - `/rebar-ui` (and Command Palette `Rebar: Configure Settings`) — interactive TUI toggle picker for all settings
  - `/rebar-doctor`, `/rebar-undo`, `/rebar-stats` — quick workspace diagnostics, edit rollback, and telemetry

```sh
rebar config show                              # view effective settings (global + project)
rebar config toggle diagnostics                # turn auto-injected post-edit diagnostics on/off
rebar config toggle guardrails                 # turn pre-tool guardrails on/off
rebar config set guardrails-mode block         # switch guardrails between warn and block
rebar config set diagnostics-severity warning  # error | warning | all
rebar config set pin-tools none                # clear or customize pinned Code Mode tools
rebar config toggle guardrails --project .     # per-project override in .rebar/config.json
rebar config reset                             # restore defaults
```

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
