<p align="center">
  <a href="https://github.com/jonpage0/rebar">
    <img src="packaging/assets/logo.svg" width="76" height="76" alt="Rebar logo" />
  </a>
</p>

<h1 align="center">Rebar</h1>

<p align="center">LSP, AST, persistent eval, and transactional edits for AI coding agents.</p>

<p align="center">
  <a href="#install"><strong>Install</strong></a> ·
  <a href="#tools">Tools</a> ·
  <a href="#what-we-tested">Test results</a> ·
  <a href="#how-we-decide-which-tools-belong">Tool criteria</a> ·
  <a href="#harnesses">Harnesses</a> ·
  <a href="#languages-and-runtimes">Languages</a> ·
  <a href="#cli-and-configuration">CLI</a> ·
  <a href="#security-and-privacy">Security</a> ·
  <a href="skills/rebar/SKILL.md">Agent playbook</a>
</p>

Rebar is a standalone local [Model Context Protocol (MCP)](https://modelcontextprotocol.io/) server and multi-harness installer for **Antigravity**, **Claude Code**, **Codex**, and **OpenCode**. It ships as one native Rust binary with no Bun or Node dependency to run the MCP server.

Your harness keeps its own loop, permissions, and built-in file tools. Rebar reinforces it where text search and blind edits break down: compiler-backed navigation and impact analysis, shadow-safe symbol renames, syntax-aware AST search and rewrites, persistent Python/JavaScript kernels, snapshot-verified block edits, and conflict-checked transactional undo.

## What you get

- **Compiler-backed code intelligence (`lsp`, `lsp_rename`)** — Cross-file definitions, references, hover, diagnostics, blast-radius `impact` (with tree-sitter and git co-change fallback when no language server is installed), and previewed symbol renames with workspace coverage guards.
- **Syntax-aware search and rewrites (`ast_grep`, `ast_edit`)** — Match and transform real AST patterns while ignoring comments and strings, with preview before apply.
- **Safe large and multi-file edits (`snapshot_read`, `block_edit`)** — Folded `:outline` reads, stale-safe `[path#TAG]` snapshots, declaration-level `sym:` edits, cross-file cut-and-move, 2-line surrounding context echoes, and instant post-edit diagnostics.
- **Transactional undo (`undo`, `rebar undo`)** — Durable SHA-256-checked rollback of `block_edit`, `ast_edit`, and `lsp_rename` across restarts — without touching `git checkout`.
- **Persistent workspaces and kernels (`eval`)** — Stateful Python (`py`) and JavaScript/Bun (`js`) cells that persist across turns, auto-spill oversized outputs into searchable `res_N` handles, and bridge `tool.lsp`, `tool.ast_grep`, and `tool.read` in-cell.
- **One installer across four harnesses** — Auto-detects Antigravity, Claude Code, Codex, and OpenCode, installs agent guidance and the zero-dependency OpenCode plugin, self-updates with `rebar update`, and tracks local-only usage with `rebar stats`.

## Install

### One-command install (macOS & Linux)

**Linux** — Starting with v0.6.0, the ARM64 and x64 binaries are built and tested on Debian 12 (glibc 2.36). If v0.5.1 fails to start or prints a loader warning on Debian 12, run the installer below to replace it.

Downloads the latest matching prebuilt binary (`darwin-arm64`, `darwin-x64`, `linux-x64`, or `linux-arm64`) from GitHub Releases, verifies its SHA-256 against `checksums.sha256`, installs `~/.local/bin/rebar`, and configures every detected harness:

```sh
curl -fsSL https://github.com/jonpage0/rebar/releases/latest/download/install.sh | sh
```

Preview planned changes first without modifying anything:

```sh
curl -fsSL https://github.com/jonpage0/rebar/releases/latest/download/install.sh | sh -s -- --dry-run
```

Pass `-s -- --binary-only` to install `~/.local/bin/rebar` without modifying harness configs.

### Or ask your coding agent to install it

Paste this into Claude Code, Codex, OpenCode, or Antigravity:

```text
Install Rebar by running `curl -fsSL https://github.com/jonpage0/rebar/releases/latest/download/install.sh | sh`, then run `"$HOME/.local/bin/rebar" doctor` and report installed harnesses, healthy language servers and any missing prerequisites.
```

### Verify and update

```sh
"$HOME/.local/bin/rebar" doctor
```

If your shell cannot find `rebar`, add `$HOME/.local/bin` to your `PATH`.

`rebar doctor` probes installed language servers with a real LSP `initialize` handshake, checks optional `eval` runtimes (`python3`, `bun`, `node`), shows `[installed]` for each detected harness, and reports the MCP schema footprint for all 11 tools.

Then start a fresh thread in your agent and ask it to check diagnostics on a code file or set a variable in `eval` and print it on the next turn.

**Upgrading from the published v0.4.0 build?** Run the installer again to get the new update command. Open a fresh agent session after upgrading to load the new tools. Existing MCP clients must pass the preview's `plan_id` when applying a rename or AST rewrite.

Starting with v0.5.0, Rebar can verify and install the latest release and refresh its embedded rules and plugins.

```sh
rebar update           # upgrade to the latest release and refresh harnesses
rebar update --check   # check for a newer release without modifying anything
```

<details>
<summary>Install a specific release or a private fork</summary>

Pin both the installer and the binary to v0.6.1.

```sh
curl -fsSL https://github.com/jonpage0/rebar/releases/download/v0.6.1/install.sh | sh -s -- --version v0.6.1
```

If you fork Rebar as a private repository, `install.sh` and `rebar update` automatically use authenticated `gh` CLI (`gh auth login`) or `GH_TOKEN` / `GITHUB_TOKEN`:

```sh
gh release download -R <owner>/rebar -p install.sh -O - | sh
```

</details>

<details>
<summary>Build from source (Rust 1.90+ and a C/C++ toolchain)</summary>

The compiled `rebar` binary embeds the Antigravity plugin bundle (`plugin.json`, eager `mcp_config.json`, `rules/AGENTS.md`, `skills/rebar/SKILL.md`, `assets/logo.svg`, `bin/launch.sh`) and the OpenCode plugin.

```sh
git clone https://github.com/jonpage0/rebar.git
cd rebar
cargo build --release --locked
./target/release/rebar install --dry-run
./target/release/rebar install
```

Or install the binary directly via Cargo:

```sh
cargo install --locked --git https://github.com/jonpage0/rebar --tag v0.6.1
"$HOME/.cargo/bin/rebar" install
```

Useful `rebar install` flags:

| Flag | Effect |
| --- | --- |
| `--dry-run` | Preview detected profiles and planned changes without writing files |
| `--target <auto\|all\|antigravity\|claude\|codex\|opencode>` | Limit installation to one harness (default: `auto`) |
| `--profile <DIR>` | Add an explicit Antigravity config root (repeatable, e.g. `.agents`) |
| `--no-rules` | Omit session-start guidance and remove existing managed Rebar blocks while keeping the tools available |
| `--no-skill` | Skip installing the on-demand `skills/rebar/SKILL.md` playbook |
| `--no-opencode-plugin` | Skip installing `~/.config/opencode/plugins/rebar` |
| `--clean-legacy` | Remove old `agy-devkit` / `agy-rebar` entries and rule symlinks |
| `--symlink` | Symlink the binary instead of copying (handy for local development) |

Remove everything cleanly later with `rebar uninstall` (supports `--dry-run` and `--target`).

</details>

<details>
<summary>Antigravity plugin ZIPs &amp; manual MCP registration</summary>

**Antigravity offline or universal plugin ZIP** (from [GitHub Releases](https://github.com/jonpage0/rebar/releases)):

- `rebar-<version>-<target>.zip` bundles native `bin/rebar` beside `bin/launch.sh` (zero network on first run).
- `rebar-<version>-universal.zip` caches the SHA-256-verified platform binary into `${PLUGIN_DATA}/bin/` on first run (honors `gh`, `GH_TOKEN`/`GITHUB_TOKEN`, `REBAR_REPO`, and `REBAR_RELEASE_BASE_URL`).
- `marketplace.json` pins the universal release ZIP URL and its 64-hex SHA-256.

Extract either ZIP and install with `agy`:

```sh
agy plugin validate --strict ./rebar
agy plugin install ./rebar
```

**Manual MCP registration** (if you prefer not to run `rebar install`):

**Claude Code:**

```sh
claude mcp add --scope user rebar -- ~/.local/bin/rebar
```

**Codex:**

```sh
codex mcp add rebar -- ~/.local/bin/rebar
```

**OpenCode:**

```sh
opencode mcp add --global rebar -- ~/.local/bin/rebar serve
```

**Antigravity (direct, non-plugin):** add `"rebar": { "command": "/absolute/path/to/.local/bin/rebar" }` under `mcpServers` in `~/.gemini/config/mcp_config.json`.

Optionally add [rules/rebar.md](rules/rebar.md) to your agent rules (`AGENTS.md` / `CLAUDE.md`).

</details>

## Tools

Rebar exposes **11 local MCP tools** over stdio MCP (`2024-11-05`, `2025-03-26`, `2025-06-18`):

| Tool | Purpose | Reach for it when… |
| --- | --- | --- |
| `lsp` | Definitions, types, implementations, references, hover, symbols, call hierarchy, `diagnostics`, and blast-radius `impact` | Changing a signature, checking callers/tests before refactoring, locating declarations, or verifying files after edits |
| `lsp_rename` | Semantic rename with a reviewed plan and workspace coverage check | Renaming a shared symbol among aliases, shadowed identifiers or unrelated occurrences |
| `ast_grep` | Structural syntax search ignoring comments and strings (`lang` auto-inferred) | Finding all call sites, expressions, or syntax shapes across files |
| `ast_edit` | Structural syntax rewrite with preview (`plan_id`, `apply: true`, `diagnostics: true`) | Applying the same AST-level rewrite across many call sites |
| `snapshot_read` | Verified `[path#TAG]` range, multi-range, tail, and folded `:outline` reads with session dedup | Inspecting large files or taking a verified snapshot before `block_edit` |
| `block_edit` | Stale-safe AST/Markdown block edits (`PUT N*:`, `PUT sym:Name:`), multi-file batches, and `CUT`/`@reg` moves with 2-line context echoes | Editing whole declarations, large blocks, or coordinated multi-file hunks |
| `undo` | List, dry-run, and SHA-256 conflict-checked rollback of `tx_N` edit transactions | Reversing a bad `block_edit`, `ast_edit`, or `lsp_rename` in a dirty worktree |
| `result_read` | Read a page of a saved result or a reviewed diff | Filter or page through `res_N` without starting an eval kernel |
| `eval` | Persistent Python (`py`) and JavaScript (`js`) kernels with read-only Rebar helpers | Reusing computed state across turns or combining multiple results. For a page or text filter, use `result_read` |
| `open_workspace` | Open an isolated workspace handle (optional for one-off lookups) | Reusing persistent eval kernels, snapshots, and registers across turns |
| `close_workspace` | Release workspace language servers, kernels, snapshots, and temp results | Cleaning up when completely finished with a workspace |

### Verified lookups and saved results

- When an index points to another checkout, `lsp` with `action: "locate"` can verify the file. Pass a destination workspace, relative document path in `file`, SHA-256 in `version`, optional UTF-8 `start_byte` and a `symbol`. Matching offsets become one-based LSP positions. Changed bytes trigger live symbol lookup when requested. Multiple declarations are reported separately.
- `lsp` diagnostics accepts a single `file` or an explicit batch of 1–64 `files`. The wildcard covers cached files. A call can succeed while the report still contains errors or unchecked files.
- `impact` collects up to 200 static locations independently of the display limit. Check the coverage notice. For any saved page or preview diff, call `result_read` with the same `workspace` and `id` from the result or `diff_id`. Use `query`, `regex`, `offset` and `limit` (1–100) to search or continue from `next_offset`.

### Rename a public JS or TypeScript symbol

Start at the declaration. A language server can preserve a public name by introducing an alias, even when it renames the underlying declaration. To change unaliased exports and their consumers together, pass `include_reexports: true` in the preview and the apply call.

```json
{"workspace":"/project","file":"src/lib.ts","line":1,"symbol":"rank","new_name":"score","include_reexports":true}
```

Read the preview, check unlisted code and inspect the complete diff with `result_read` if needed. Repeat the request with the returned `plan_id` and `apply: true`. Only use `force: true` after verifying every unlisted mention. The reviewed plan includes the contents of unlisted code files. Changing any of those files requires a new preview.

Rebar asks the language server about both sides of each bare export on the unchanged tree. It combines matching edits into one transaction. Explicit aliases such as `export { rank as mobile }` keep their public name. Server-provided shorthand expansions such as `{ rank: score }` keep the original object key. Omit the option to use the server's normal rename policy. The combined operation supports up to 64 linked exports and declines conflicting edits, unconfirmed joins and file operations. Review coverage and run the project checks, especially across packages.

### Undo without discarding later work

Use the transaction ID returned by the edit. By default, `undo` refuses a file changed since the transaction. For unrelated edits on other lines, try `{"workspace":"/project","tx_id":"tx_1","preserve_edits":true,"dry_run":true}`. Review the result and omit `dry_run` to commit. The offline equivalent is `rebar undo --tx-id tx_1 --preserve-edits`.

For eligible changes Rebar records line numbers and SHA-256 digests alongside the existing journal. It checks that each changed line still occurs uniquely, authenticates the full post-edit file and verifies that the same lines align with the current text. An overlap, missing match or ambiguous copy stops the entire reversal. Check for any later code that depended on the reverted change.

Selective reversal supports in-place UTF-8 edits with unchanged line count and final newline presence. Files up to 1 MiB and 32,768 lines qualify, with up to 1,024 changed lines tracked per transaction. Older records and untracked changes retain the strict whole-file check. Creations, moves and deletions require ordinary undo. `force` overwrites newer work and cannot be combined with `preserve_edits`.

### Reuse structured matches

For repeated analysis, set `captures: true` on `ast_grep`. A small preview shows three matches by default. The saved result contains the complete collected rows. With `pat: "publish($$$ARGS)"` the second argument is `row.captures.ARGS[1]`. For a single capture `$X`, read `row.captures.X[0]`. Sequence captures exclude punctuation, comments and other extra nodes.

```js
// In the same workspace's JS eval kernel, use the actual result ID.
const rows = (await tool.result("res_1")).items
const kinds = rows.map(row => row.captures.ARGS[1]?.kind)
print(kinds)
```

Each captured node has `kind`, `text` and zero-based `start_byte` and `end_byte` offsets into the match's UTF-8 text, with the end excluded. Kinds follow the language grammar. The same rows are available in Python and through `result_read`. Capture requests fail if the extra data would exceed 100,000 nodes or 8 MiB of captured text. Omit `captures` for ordinary searches. Saved rows describe the original search, so refresh after inputs change.

### For coding agents

- **Workspace resolution:** Pass a handle from `open_workspace`/`snapshot_read(root)`, pass an absolute directory path directly in `workspace` (auto-reuses an open workspace), or omit `workspace` when targeting an absolute `file`/`path` (auto-infers the enclosing repo root).
- **Preview before mutating:** Call `lsp_rename` and `ast_edit` without `apply: true` first to inspect matches and any unlisted-file warnings, then repeat with the returned `plan_id`, `apply: true` and `diagnostics: true`. A change to the files, workspace or matching edits requires a new preview. The MCP tools now reject direct unreviewed applies. Rewrites must also parse after replacement.
- **Rebar is optional.** Native tools usually suffice for reads, routine edits, text searches and one-off analysis. Skip duplicate checks unless a specific uncertainty remains. Keep required project tests and checks.
- **Where it can help.** Language servers can distinguish same-name symbols. A reviewed edit can protect existing work and provide a transaction to undo. Repeated checks can reuse a running server, and follow-up questions can reuse saved results while inputs stay unchanged. Starting a server or kernel for a single call can cost more than the work it saves.
- Claude Code can discover a deferred tool on demand with `ToolSearch`. The [optional reference](skills/rebar/SKILL.md) covers patch syntax and advanced eval helpers. Opt out of [session-start guidance](rules/rebar.md) with `--no-rules`.

## What we tested

**Native Codex finished fastest overall in a small pilot.** We ran the same four tasks once per setup in fresh Codex sessions with GPT-6.3 Astra at medium effort. All 16 runs passed and preserved existing work. The three Rebar setups used **v0.5.1** with the same tools and skill. Only the startup instructions varied.

| Setup | Tasks using Rebar | Total tool calls | Time across four tasks |
| --- | ---: | ---: | ---: |
| Native Codex | 0/4 | 9 | 49.0 s |
| Rebar without a startup rule | 0/4 | 9 | 53.3 s |
| Rebar with [selective guidance](https://github.com/jonpage0/rebar/blob/v0.6.0/rules/rebar.md) | 2/4 | 13 | 55.5 s |
| Rebar with [v0.5.1 guidance](https://github.com/jonpage0/rebar/blob/v0.5.1/rules/rebar.md) | 4/4 | 20 | 66.6 s |

With selective guidance, Codex used Rebar to trace aliases and rename a shared symbol. It used native tools for a one-line edit and a Python function count. This sample is too small to establish a general speed or safety advantage. The pilot predates the [optional wording in v0.6.1](rules/rebar.md).

**v0.6.0 release checks.** On macOS, 164 Rust tests and 67 Bun tests passed, including [end-to-end checks](tests/mcp_e2e.test.ts) for re-exports, selective undo and saved syntax matches. With each of the four [macOS and Linux binaries](https://github.com/jonpage0/rebar/releases/tag/v0.6.0) (ARM64 and x64), we searched code, previewed and applied an edit, then undid it.

## How we decide which tools belong

Apply these questions when adding, expanding or retiring a tool. Compare the same task with the best practical alternative in the target harness, including a short shell command or a capability the agent already has.

1. Does it prevent a consequential mistake?
2. Does it maintain useful state that would otherwise need to be repeatedly reconstructed?
3. Does it provide information that ordinary commands struggle to establish reliably?
4. Does it materially reduce the agent's work or context consumption?
5. Does it justify its ongoing discovery, maintenance and execution costs?

**Require a concrete benefit from at least one of the first four and a convincing answer to the fifth.** If an existing tool already does the job well, document that route. If the benefit is specific to one workflow, keep the guidance equally specific.

In the change description, name the task and alternative, show a reproducible example, and say what the agent gains and gives up. Check correctness first. For speed claims, separate first use from repeated calls and include a warm alternative where one exists. Count retries, output size, setup and permissions where they affect the decision. A call count alone cannot tell us whether a tool helped.

For example, a rename should preserve unrelated symbols with the same spelling and refuse a stale preview. Try changing a file between preview and apply to test that promise. A simple text search still belongs in the shell. Use `eval` when a second question can reuse a loaded dataset or combine saved results. Its bridge is read-only, but the code itself runs with your OS permissions.

## Harnesses

| Harness | What `rebar install` configures | MCP server name | Exposure & extras |
| --- | --- | --- | --- |
| **Antigravity** | Installs plugin bundle in `~/.gemini/config/plugins/rebar` and detected T3 Code embedded profiles | `rebar_tools` | 11 eager tools, selective `rules/AGENTS.md` and the optional skill |
| **Claude Code** | Registers MCP server in `~/.claude.json` and detected `~/.claude-*/.claude.json` profiles (`0600`) | `rebar` | Selective guidance in `CLAUDE.md`, an on-demand `ToolSearch` hint and the optional skill |
| **Codex** | Registers `[mcp_servers.rebar]` in `~/.codex/config.toml` (`0600`) | `rebar` | 11 tools, selective `AGENTS.md` guidance and the optional skill |
| **OpenCode** | Registers MCP server in `~/.config/opencode/opencode.json` (`0600`) | `rebar` (`tools["rebar"]` in Code Mode) | 11 pinned tools, selective `AGENTS.md` guidance, the optional skill and the v2 server and TUI plugin |

### OpenCode plugin & `rebar config`

Installing into OpenCode embeds a zero-dependency OpenCode v2 plugin at `~/.config/opencode/plugins/rebar/` (opt out with `--no-opencode-plugin`). It adds:

- **Automatic LSP diagnostics** after OpenCode's native `edit`, `write`, and `patch` calls. This hook is independent of the startup guidance. To leave diagnostics to the agent, run `rebar config set opencode.auto_diagnostics false`. Explicit diagnostics remain available.
- **Pre-tool guardrails** flagging bulk shell renames (`sed -i` / `perl -pi` on code) and `edit(replaceAll: true)` identifier renames (`warn` by default, or `block` / `off`).
- **Code Mode tool pinning & opt-in compaction context** (all 11 lean tools pinned into Code Mode at session start with zero per-turn hook injection; compaction context off by default — customize via `rebar config` or `/rebar-config`).
- **Chat commands & TUI:** `/rebar [status|config|toggle|doctor|undo|stats]`, `/rebar-config`, `/rebar-ui` (Command Palette: `Rebar: Configure Settings`), `/rebar-doctor`, `/rebar-undo`, `/rebar-stats`.

Configure globally (`~/.config/rebar/config.json`) or per project (`.rebar/config.json`):

```sh
rebar config show                              # view resolved global + project settings
rebar config toggle diagnostics                # toggle post-edit LSP diagnostics
rebar config set guardrails-mode block         # warn | block
rebar config set diagnostics-severity warning  # error | warning | all
rebar config toggle guardrails --project .     # per-project override
rebar config reset                             # restore defaults
```

## Languages and runtimes

- **Zero external runtimes required:** `snapshot_read`, `block_edit`, `undo`, `ast_grep`, `ast_edit`, `result_read`, and workspace management work out of the box.
- **Optional `eval` runtimes:** local `python3` (3.9+) for `py` cells; `bun` or `node` for `js` cells.
- **Auto-detected language servers (`lsp`, `lsp_rename`):**

| Language | Detected servers (priority order) |
| --- | --- |
| **TypeScript / JavaScript** | Project-local `effect-tsgo` → project-local `tsrs` → `tsrs` (`PATH`) → `tsgo` → TypeScript 7+ `tsc` → `typescript-language-server` (automatic crash fallback; override with `REBAR_TS_SERVER`) |
| **Python** | `basedpyright-langserver` → `pyright-langserver` |
| **Rust** | `rust-analyzer` |
| **Go** | `gopls` |
| **C / C++** | `clangd` |
| **Swift** | `sourcekit-lsp` from the Swift toolchain or Xcode |
| **Zig** | `zls` |

For Swift, Rebar discovers [SourceKit-LSP](https://github.com/swiftlang/sourcekit-lsp) on PATH or via Xcode. Package.swift, buildServer.json, .bsp and compilation database markers select the nearest build root. Without build settings, Swift checks are labeled partial. On macOS an `ios` directory can use the iPhone Simulator SDK, literal CocoaPods deployment targets and flat Swift source sets. This fallback cannot reconstruct an Xcode scheme, dependencies or device runtime. Verify the actual target with Xcode. Use `rebar doctor --file path/to/File.swift` to inspect server selection.

When no language server is installed for a language, `lsp` with `action: "impact"` degrades transparently to a tree-sitter syntactic scan plus HEAD-anchored git co-change partners (labeled clearly so heuristics are never confused with verified LSP callers). Run `rebar doctor --workspace <DIR>` to see exact server selection for any repo.

## CLI and configuration

| Command | Description |
| --- | --- |
| `rebar` / `rebar serve` | Run the MCP stdio server |
| `rebar doctor [--workspace DIR] [--file PATH] [--json]` | Probe language servers, eval runtimes, harness profiles, and schema footprint |
| `rebar install [options]` | Install binary, MCP entries, rules, and OpenCode plugin across detected harnesses |
| `rebar update [--check\|--version TAG\|--force\|--binary-only]` | Download SHA-256-verified release binary, replace atomically, and refresh harnesses |
| `rebar uninstall [options]` | Cleanly remove Rebar registrations, plugins, and marked rule blocks |
| `rebar config <show\|path\|get\|set\|toggle\|reset>` | Inspect or update `~/.config/rebar/config.json` or `.rebar/config.json` |
| `rebar undo [--list\|--dry-run\|--tx-id ID\|--preserve-edits\|--force]` | Inspect or roll back persisted edit transactions offline after a restart/crash |
| `rebar stats [--since 7d] [--by-client] [--json] [--reset]` | Inspect local tool call counts, p50/p95 latencies, errors, and unused tools |

### Local files and environment variables

| Variable / Path | Purpose |
| --- | --- |
| `~/.config/rebar/config.json` (and `.rebar/config.json`) | Global (`0600`) and per-project Rebar configuration |
| `<data_local_dir>/rebar/journals/` | Durable content-addressed `undo` journals (`REBAR_JOURNAL=0` disables; `REBAR_JOURNAL_DIR` overrides) |
| `<data_local_dir>/rebar/usage.jsonl` | Local NDJSON usage ledger (`~/Library/Application Support/rebar/usage.jsonl` on macOS, `~/.local/share/rebar/usage.jsonl` on Linux; `REBAR_STATS=0` disables; `REBAR_STATS_FILE` overrides) |
| `REBAR_TS_SERVER` | Override TypeScript LSP selection (`auto`, `effect-tsgo`, `tsrs`, `tsgo`, `tsc`, `typescript-language-server`, or executable path) |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Optional dormant OTLP/HTTP JSON trace export (100% off unless set; also honors `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_HEADERS`, `OTEL_SERVICE_NAME`, and W3C `_meta.traceparent`) |

## Security and privacy

- **Local execution boundary:** Rebar runs locally as your OS user, and `eval` can execute local Python/JavaScript code. Only enable it for agents and workspaces you trust.
- **Local usage data** — By default, Rebar records tool metadata in `usage.jsonl` on your machine. This includes the workspace basename, session ID, client, timing, outcome and output size. It omits source text and tool arguments. Set `REBAR_STATS=0` to disable the ledger. Configured trace export, language servers and code run through `eval` can use the network.
- **Verified installs and strict file modes:** `install.sh`, `rebar update`, and `bin/launch.sh` fail closed on SHA-256 verification against `checksums.sha256`. `rebar install` and `rebar config` preserve `0600` permissions on `~/.claude.json`, `~/.codex/config.toml`, `~/.config/opencode/opencode.json`, and `~/.config/rebar/config.json`.

<details>
<summary>Maintainers: packaging, tests, site, and releases</summary>

### Run tests

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo build --release
REBAR_BIN="$PWD/target/release/rebar" bun test
```

### Deploy `rebar.fm` (Cloudflare Worker)

`site/` contains the Cloudflare Worker for `https://rebar.fm/install`, `/llms.txt`, `/rules.md`, and the landing page:

```sh
cd site
bun test
CLOUDFLARE_ACCOUNT_ID=<account-id> cf deploy
```

### Pack Antigravity plugins

`scripts/pack-plugin.sh` is pure POSIX `/bin/sh` (requires `zip`; runs `agy plugin validate --strict` when `agy` is on `PATH`):

```sh
# Offline platform-specific plugin ZIP (bundles native bin/rebar):
sh scripts/pack-plugin.sh --offline darwin-arm64 target/release/rebar

# Universal plugin ZIP + strict-validated dist/marketplace.json:
sh scripts/pack-plugin.sh --universal checksums.sha256
```

Artifacts are written to `dist/` (`rebar-<version>-<target>.zip`, `rebar-<version>-universal.zip`, `marketplace.json`).

### Cut a release

Run the **Release** workflow manually on the intended branch to build all four binaries and offline plugins without publishing. Linux builds run on native ARM64 and x64 runners in the Debian 12 Rust image. Each Linux binary must start in that environment before packaging. Download the resulting workflow artifacts for any additional platform checks.

Pushing a new `v<version>` tag triggers `.github/workflows/release.yml`. It builds macOS and Linux binaries for arm64 and x64, creates the four offline plugin ZIPs and the universal ZIP, and publishes the assets with the installer, marketplace manifest and SHA-256 checksums.

Forking under another GitHub owner/org? Update `jonpage0/rebar` in `Cargo.toml`, `packaging/plugin.json`, `packaging/bin/launch.sh`, `scripts/install.sh`, `scripts/pack-plugin.sh`, `src/update.rs`, and `site/cloudflare.config.ts` (or pass `--repo <owner>/<repo>` / `REBAR_REPO`).

</details>

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
