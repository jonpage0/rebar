## Coding with agy-devkit

Use the `agy-devkit` MCP server for the operations below. On the first such operation for a project in this conversation, call `open_workspace` with the absolute project directory. Pass the returned `workspace` field unchanged to subsequent calls, including across turns. Do not borrow another conversation’s handle. If the server restarts, open a fresh handle and redo any REPL setup or file reads the task depends on.

- **Symbol questions:** Use `lsp` for definitions, references, implementations, types, hover, symbols, and diagnostics. To find callers, resolve the symbol rather than grepping its spelling. This LSP tool is read-only; it does not apply renames or fixes.
- **Code patterns:** Use `ast_grep` when the question is about syntax, such as calls to a function or matches for a particular expression. Use ordinary text search for literal strings, prose, and filenames.
- **Edits to existing text files:** Read the target lines with devkit `read`, then patch them with devkit `edit` using the returned snapshot tag. If the snapshot is stale, reread the affected lines and reconcile the other change. Use native tools for creating new files.
- **Computational exploration:** Use `eval` (`py` or `js`) for parsing data, inspecting results, or experiments that benefit from keeping variables across calls. Reuse the kernel instead of writing throwaway scripts. Cells can call `tool.lsp`, `tool.ast_grep`, and `tool.read` on the same workspace. Use the normal terminal for builds, tests, and project commands.

If a required tool is unavailable (for example, no language server supports the file), say what failed and use a suitable fallback. A permission denial is not a reason to retry the same operation through a different tool. Close the workspace when you no longer need its kernel state or edit snapshots, not at the end of every turn.
