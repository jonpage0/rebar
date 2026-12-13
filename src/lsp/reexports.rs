//! Join JS/TS rename edits on the original, unmodified workspace. TypeScript
//! normally treats the two sides of an unaliased export as distinct symbols.
use super::{
    canonicalize_or_normalize, compute_line_starts, extract_workspace_ops,
    infer_coverage_support_lang, position_to_byte_offset, uri_norm_key, url_to_path, LspClient,
    LspRenameArgs, PlannedWorkspaceOp, DEFAULT_REQUEST_TIMEOUT,
};
use crate::types::{RebarError, RebarResult};
use ast_grep_core::{Doc, Node};
use ast_grep_language::{LanguageExt, SupportLang};
use lsp_types::{Position, Range, TextEdit, Url, WorkspaceEdit};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use tokio_util::sync::CancellationToken;

const MAX_EXPORTS: usize = 64;

pub(super) async fn request(
    client: &LspClient,
    uri: &Url,
    position: Position,
    new_name: &str,
    cancel: &CancellationToken,
) -> RebarResult<Option<WorkspaceEdit>> {
    let value = client
        .request_raw(
            "textDocument/rename",
            json!({
                "textDocument": { "uri": uri.as_str() },
                "position": position,
                "newName": new_name
            }),
            DEFAULT_REQUEST_TIMEOUT,
            cancel,
        )
        .await?;
    let edit: Option<WorkspaceEdit> = serde_json::from_value(value).map_err(|err| {
        RebarError::External(format!(
            "Failed parsing textDocument/rename response: {err}"
        ))
    })?;
    Ok(edit.filter(|e| !extract_workspace_ops(e).is_empty()))
}

fn incomplete(reason: &str) -> RebarError {
    RebarError::InvalidInput(format!("Cannot combine re-exports: {reason}. No files changed. Inspect the ordinary rename preview without include_reexports."))
}

// Inspect the binding side only. A declaration's initializer, method
// body or an object key can legitimately mention the requested name.
fn binds<D: Doc>(node: &Node<'_, D>, wanted: &str) -> bool {
    match node.kind().as_ref() {
        "identifier" | "type_identifier" | "shorthand_property_identifier_pattern" => {
            node.text() == wanted
        }
        "pair_pattern" => node.field("value").is_some_and(|v| binds(&v, wanted)),
        "assignment_pattern" | "object_assignment_pattern" => {
            node.field("left").is_some_and(|v| binds(&v, wanted))
        }
        "ambient_declaration"
        | "lexical_declaration"
        | "variable_declaration"
        | "object_pattern"
        | "array_pattern"
        | "rest_pattern"
        | "namespace_export" => node.children().any(|n| n.is_named() && binds(&n, wanted)),
        _ => node.field("name").is_some_and(|n| binds(&n, wanted)),
    }
}

fn declares_export<D: Doc>(statement: &Node<'_, D>, new: &str) -> bool {
    if statement.children().any(|n| n.kind() == "default") {
        return false;
    }
    statement
        .field("declaration")
        .is_some_and(|decl| binds(&decl, new))
        || statement
            .children()
            .any(|node| node.kind() == "namespace_export" && binds(&node, new))
}

/// Only a bare export specifier is a join point. In particular, a rename of
/// `{ value }` in an object must keep the server's `{ value: replacement }`.
fn bare_export(
    lang: SupportLang,
    source: &str,
    range: Range,
    old: &str,
    new: &str,
) -> RebarResult<bool> {
    let starts = compute_line_starts(source);
    let offsets = position_to_byte_offset(source, &starts, range.start)
        ..position_to_byte_offset(source, &starts, range.end);
    if source.get(offsets.clone()) != Some(old) {
        return Err(crate::review::stale());
    }
    let ast = lang.ast_grep(source);
    let mut bare = false;
    let mut collision = false;
    for statement in ast
        .root()
        .children()
        .filter(|n| n.kind() == "export_statement")
    {
        collision |= declares_export(&statement, new);
        for clause in statement.children().filter(|n| n.kind() == "export_clause") {
            for node in clause.children().filter(|n| n.kind() == "export_specifier") {
                let Some(name) = node.field("name") else {
                    continue;
                };
                let alias = node.field("alias");
                bare |= alias.is_none() && name.range() == offsets && name.kind() == "identifier";
                let public = alias.as_ref().unwrap_or(&name);
                collision |= public.text().trim_matches(['\'', '"']) == new;
            }
        }
    }
    if bare && collision {
        return Err(incomplete("the module already exports the new name"));
    }
    Ok(bare)
}

type Batch = Vec<(Url, TextEdit)>;

fn text_only(edit: &WorkspaceEdit) -> RebarResult<Batch> {
    let mut batch = Vec::new();
    for op in extract_workspace_ops(edit) {
        let PlannedWorkspaceOp::TextEdits { uri, edits } = op else {
            return Err(incomplete("server returned a file operation"));
        };
        batch.extend(edits.into_iter().map(|e| (uri.clone(), e)));
    }
    Ok(batch)
}

// A default rename of the declaration gives `new as old`. A second
// read-only request at the *same span* must give `old as new`. Only then
// can that one shared edit be replaced with `new`, keeping all consumers.
fn take_consumers(
    response: &WorkspaceEdit,
    uri: &Url,
    range: Range,
    old: &str,
    new: &str,
) -> RebarResult<Batch> {
    let mut batch = text_only(response)?;
    let key = uri_norm_key(uri);
    let mirror = format!("{old} as {new}");
    let mut found = false;
    batch.retain(|(file, edit)| {
        if edit.range == range && edit.new_text == mirror && uri_norm_key(file) == key {
            found = true;
            false
        } else {
            true
        }
    });
    if !found {
        return Err(incomplete(
            "the server did not confirm both sides of an export",
        ));
    }
    Ok(batch)
}

pub(super) async fn expand(
    client: &LspClient,
    cwd: &Path,
    initial: &WorkspaceEdit,
    args: &LspRenameArgs,
    cancel: &CancellationToken,
) -> RebarResult<(WorkspaceEdit, usize)> {
    let old = &args.symbol;
    let new = &args.new_name;
    let preserved = format!("{new} as {old}");
    let root = canonicalize_or_normalize(cwd);
    let mut seen = HashSet::new();
    let mut queue: VecDeque<_> = text_only(initial)?.into();
    let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
    let mut links = 0;
    while let Some((uri, mut edit)) = queue.pop_front() {
        if cancel.is_cancelled() {
            return Err(RebarError::Cancelled("lsp_rename cancelled.".into()));
        }
        if !seen.insert((uri.clone(), edit.range, edit.new_text.clone())) {
            continue;
        }
        if !changes.contains_key(&uri) {
            let file = url_to_path(&uri).ok_or_else(|| incomplete("non-file edit"))?;
            if !canonicalize_or_normalize(&file).starts_with(&root) {
                return Err(incomplete("an edit leaves the workspace"));
            }
        }
        if edit.new_text == preserved {
            let file = url_to_path(&uri).ok_or_else(|| incomplete("non-file edit"))?;
            let lang = infer_coverage_support_lang(&file)
                .ok_or_else(|| incomplete("unknown export language"))?;
            let source = tokio::fs::read_to_string(&file).await?;
            if bare_export(lang, &source, edit.range, old, new)? {
                if links >= MAX_EXPORTS {
                    return Err(incomplete("too many linked exports"));
                }
                let response = request(client, &uri, edit.range.start, new, cancel)
                    .await?
                    .ok_or_else(|| incomplete("no matching export edit"))?;
                queue.extend(take_consumers(&response, &uri, edit.range, old, new)?);
                edit.new_text.clone_from(new);
                links += 1;
            }
        }
        changes.entry(uri).or_default().push(edit);
    }
    // Stable order is part of the reviewed plan. Reject every other overlap.
    for edits in changes.values_mut() {
        edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
        edits.dedup();
        if edits
            .windows(2)
            .any(|p| p[0].range.end > p[1].range.start || p[0].range.start == p[1].range.start)
        {
            return Err(incomplete("the server returned conflicting edits"));
        }
    }
    Ok((
        WorkspaceEdit {
            changes: Some(changes),
            ..Default::default()
        },
        links,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_only_unaliased_exports_at_the_exact_utf16_span() {
        fn check(line: &str) -> RebarResult<bool> {
            let start = line.find("item").unwrap();
            let col = line[..start].encode_utf16().count() as u32;
            bare_export(
                SupportLang::TypeScript,
                line,
                Range::new(Position::new(0, col), Position::new(0, col + 4)),
                "item",
                "renamed",
            )
        }
        assert!(check("/*🍋*/ export {item} from './lib'").unwrap());
        assert!(check("export type {item} from './lib'").unwrap());
        assert!(!check("export {item as submitted} from './lib'").unwrap());
        assert!(!check("export {item as item} from './lib'").unwrap());
        assert!(!check("import {item} from './lib'").unwrap());
        assert!(!check("export const api = {item}").unwrap());
        assert!(!check("// export {item}").unwrap());
        assert!(check("export {item, other as renamed}").is_err());
    }

    #[test]
    fn rejects_existing_module_exports_but_allows_unrelated_nested_names() {
        let check = |extra: &str| {
            bare_export(
                SupportLang::TypeScript,
                &format!("export {{item}} from './lib';\n{extra}"),
                Range::new(Position::new(0, 8), Position::new(0, 12)),
                "item",
                "renamed",
            )
        };
        for other in [
            "export const first = 1, renamed = 2;",
            "export function renamed() {}",
            "export class renamed {}",
            "export interface renamed {}",
            "export declare const renamed: number;",
            "export const {v:renamed} = source;",
            "export const [renamed] = source;",
            "export * as renamed from './other';",
            "export { x as 'renamed' } from './other';",
        ] {
            assert!(check(other).is_err(), "{other}");
        }
        for other in [
            "export const different = obj.renamed;",
            "export const {renamed: other} = source;",
            "export function helper(renamed: number) {return renamed}",
            "export default class renamed {}",
            "export namespace nested {export const renamed = 1;}",
        ] {
            assert!(check(other).unwrap(), "{other}");
        }
    }

    #[test]
    fn requires_the_complementary_alias_at_the_same_uri_and_range() {
        let file = Url::parse("file:///tmp/exports.ts").unwrap();
        let other = Url::parse("file:///tmp/other.ts").unwrap();
        let range = Range::new(Position::new(0, 9), Position::new(0, 13));
        let edit = |file: Url, text: &str| WorkspaceEdit {
            changes: Some(HashMap::from([(
                file,
                vec![TextEdit::new(range, text.into())],
            )])),
            ..Default::default()
        };
        let check = |e| take_consumers(&e, &file, range, "item", "renamed");
        assert!(check(edit(other, "item as renamed")).is_err());
        assert!(check(edit(file.clone(), "renamed")).is_err());
        assert!(check(edit(file.clone(), "item as renamed"))
            .unwrap()
            .is_empty());
    }
}
