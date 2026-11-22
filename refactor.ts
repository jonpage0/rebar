import { resolve } from 'node:path';
import { type } from '@oh-my-pi/omptype';
import { astEdit } from '@oh-my-pi/pi-natives';
import { LspTool } from '@oh-my-pi/pi-coding-agent/lsp';
import { rerunWithGrammars } from '@oh-my-pi/pi-coding-agent/utils/grammars';
import type { Tool, ToolSession } from '@oh-my-pi/pi-coding-agent/tools';

const applyFlag = type('boolean').describe('Omit or pass false to preview. Pass true to execute against the current files.');
const nonempty = type('string').atLeastLength(1);
const rename = type({ file: nonempty, line: type('number').atLeast(1), symbol: nonempty, new_name: nonempty, 'apply?': applyFlag, '+': 'reject' });
const rewrite = type({ path: nonempty.describe('Target file or directory, relative to this workspace or absolute.'), 'glob?': nonempty.describe('File filter under a directory target, e.g. **/*.ts.'), 'lang?': nonempty, pat: nonempty, out: 'string', 'apply?': applyFlag, '+': 'reject' });

export function refactorTools(session: ToolSession): Tool[] {
  // This instance is private to the narrow rename wrapper. The lsp tool available
  // in the catalog and the REPL retains its read-only session.
  const renamer = new LspTool({ ...session, lspReadOnly: false });
  return [
    {
      name: 'lsp_rename', label: 'Rename symbol', parameters: rename,
      description: 'Rename the symbol at file, 1-based line and symbol text. Preview shows the files, locations and source snippets the language server would edit. Coverage follows its project configuration. Use apply:true to recompute and apply.',
      async execute(id, args: typeof rename.infer, signal) {
        const result = await renamer.execute(id, { ...args, action: 'rename', apply: args.apply === true }, signal);
        return { ...result, isError: result.details?.success === false || result.isError === true };
      },
    },
    {
      name: 'ast_edit', label: 'Rewrite syntax', parameters: rewrite,
      description: 'Rewrite a syntax pattern (pat) with a replacement template (out) in a local file or directory. $X captures one node; $$$ARGS captures a sequence. Preview by default; use apply:true to rewrite current matches. Use lsp_rename for semantic symbol renames.',
      async execute(_id, args: typeof rewrite.infer, signal) {
        const options = { path: resolve(session.cwd, args.path), glob: args.glob, lang: args.lang,
          rewrites: { [args.pat]: args.out }, failOnParseError: true, maxFiles: 1000, maxReplacements: 1000, signal };
        const preview = await rerunWithGrammars(() => astEdit({ ...options, dryRun: true }));
        if (preview.limitReached) throw new Error('Rewrite preview reached its limit. Narrow path or glob; no changes applied.');
        if (preview.missingGrammars?.length || preview.parseErrors?.length) {
          throw new Error(`Incomplete rewrite preview; no changes applied. ${[...(preview.missingGrammars ?? []), ...(preview.parseErrors ?? [])].join('; ')}`);
        }
        const writing = args.apply === true && preview.totalReplacements > 0;
        const result = writing ? await astEdit({ ...options, dryRun: false }) : preview;
        const incomplete = result.limitReached || !!result.missingGrammars?.length || !!result.parseErrors?.length;
        const summary = `${writing ? 'Applied' : 'Preview (no writes)'}: ${result.totalReplacements} replacements in ${result.filesTouched} files.`;
        const rows = writing ? result.fileChanges.map(f => `${f.path}: ${f.count}`) : result.changes.map(c => `${c.path}:${c.startLine}:${c.startColumn}  ${JSON.stringify(c.before)} → ${JSON.stringify(c.after)}`);
        if (incomplete) rows.push('The apply pass was incomplete; inspect the files above before continuing.');
        return { content: [{ type: 'text', text: [summary, ...rows].join('\n') }], isError: incomplete, details: { applied: result.applied } };
      },
    },
  ];
}
