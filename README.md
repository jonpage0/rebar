# Agy Devkit

A local Antigravity plugin that gives the agent persistent Python and Bun/JS kernels, tagged file reads and edits, LSP navigation and diagnostics, AST search, and previewable AST rewrites and symbol renames. Antigravity keeps its own agent loop and permissions. The server runs as your OS user; an eval cell can execute local code. Only enable it for agents and work you trust.

## Install the shared ZIP

Install [Bun](https://bun.sh) 1.4.4 or newer and make sure `bun` is on the **Antigravity process's PATH**. You do not need OMP, this repository, or an API key for the devkit. Python eval requires Python 3.9+; TypeScript 7 is included in the pinned dependencies. Other languages need their own compatible language server. The first connection needs network access to fetch public packages for your OS/CPU. The ZIP is not an offline binary distribution.

1. Extract the ZIP. It contains an `agy-devkit/` directory.
2. From the directory containing that folder, run:

   ```sh
   agy plugin validate --strict ./agy-devkit
   agy plugin install ./agy-devkit
   ```

3. Start a new local Antigravity thread. In `/mcp`, look for the plugin server `agy-devkit_tools`. Ask the agent to open your project, set a Python variable in `eval`, then print it in the next turn. A live second result proves the kernel persisted. If MCP approval is requested, review the specific call.

The plugin installs its dependencies once into its own writable plugin data directory. Later launches reuse the installed runtime. It ships its own always-on rules and eager tool declarations; it does not edit global `AGENTS.md`, change permissions, or configure Codex or Claude Code. If you already registered a standalone `agy-devkit` server, keep just one registration for the same workspace. T3 may use a separate Antigravity profile: a stock CLI installation is not proof that tools are loaded in T3. Use the plugin in the profile that runs the agent and verify in a fresh thread there.

## Optional: connect your own index

The default catalog contains nine tools, counting `open_workspace` and `close_workspace`. No index is created or scanned. If you operate a compatible `agent-context` service, set `AGY_DEVKIT_CONTEXT_COMMAND` to the absolute path of **your** launcher in the environment that starts Antigravity. It must accept `mcp` and select your data directory. Alternatively, set that environment variable under `mcpServers.tools.env` in the unpacked `mcp_config.json` before installing. The six read-only connectors then expose indexed code search, conversation search/browse/read, source inventory and status. Their results are visible to the agent; enable them only for data you intend to share with it. No launcher, index, model weights, or conversations accompany the plugin.

## How it is packaged

The ZIP includes devkit source, the MCP and plugin definitions, routing rules, the Bun lockfile, and a small patch to the pinned OMP library for rename previews. Public dependency packages retain their own licenses and notices; the OMP license for the patch is in `notices/OMP-LICENSE.txt` in the ZIP. No provider sign-in or proxy is used by the package.

Maintainers: from the **source checkout**, run `bun install --frozen-lockfile`, then `bun run pack:plugin` (requires `zip`). The shareable artifact is written under `dist/`. Packaging takes only named runtime inputs, never an installed profile or a data directory.
