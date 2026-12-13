//! An edit receipt commits to the normalized request, workspace lifetime,
//! edit ranges, touched paths and exact input/output bytes. Recompute on apply
//! so that even a new matching file invalidates the receipt.
use crate::journal::sha256_hex;
use crate::results::ResultStore;
use crate::types::{ContentItem, RebarError, RebarResult, ToolResult};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use similar::TextDiff;
use std::path::Path;
use std::sync::Arc;

pub(crate) struct Review {
    digest: Sha256,
    supplied: Option<String>,
    results: Arc<ResultStore>,
    diff: String,
    count: usize,
}

impl Review {
    pub fn begin(
        workspace: &str,
        tool: &str,
        args: &mut Value,
        results: Arc<ResultStore>,
    ) -> RebarResult<Self> {
        let obj = args
            .as_object_mut()
            .ok_or_else(|| RebarError::InvalidInput("Expected edit arguments.".into()))?;
        let supplied = obj
            .remove("plan_id")
            .filter(|s| !s.is_null())
            .map(serde_json::from_value::<String>)
            .transpose()?;
        let apply = obj.get("apply").and_then(Value::as_bool).unwrap_or(false);
        if apply != supplied.is_some() {
            return Err(RebarError::InvalidInput(format!(
                "Preview {tool} first without plan_id, then repeat with apply: true and the returned plan_id."
            )));
        }
        let mut request = obj.clone();
        for flag in ["apply", "diagnostics", "force"] {
            request.remove(flag);
        }
        request.retain(|_, v| !v.is_null());
        let mut review = Self {
            digest: Sha256::new(),
            supplied,
            results,
            diff: String::new(),
            count: 0,
        };
        review.bind(&(workspace, tool, request))?;
        Ok(review)
    }

    pub fn bind(&mut self, data: &impl Serialize) -> RebarResult<()> {
        let bytes = serde_json::to_vec(data)?;
        self.digest.update((bytes.len() as u64).to_be_bytes());
        self.digest.update(bytes);
        Ok(())
    }

    pub fn text(&mut self, path: &Path, rel: &str, before: &str, after: &str) -> RebarResult<()> {
        self.bind(&(
            path,
            sha256_hex(before.as_bytes()),
            sha256_hex(after.as_bytes()),
        ))?;
        self.count += 1;
        if self.supplied.is_none() {
            self.diff.push_str(
                &TextDiff::from_lines(before, after)
                    .unified_diff()
                    .header(rel, rel)
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn resource(&mut self, path: &Path, description: &str) -> RebarResult<()> {
        let contents = match std::fs::read(path) {
            Ok(bytes) => Some(sha256_hex(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        self.bind(&(path, description, contents))?;
        self.count += 1;
        self.diff.push_str(description);
        self.diff.push('\n');
        Ok(())
    }

    pub fn finish(self, output: &mut ToolResult) -> RebarResult<()> {
        let id = format!("plan_{:x}", self.digest.finalize());
        if let Some(expected) = self.supplied {
            if expected != id || self.count == 0 {
                return Err(stale());
            }
            return Ok(());
        }
        if self.count == 0 {
            return Ok(());
        }
        let lines: Vec<_> = self.diff.lines().collect();
        let diff_id = if lines.is_empty() {
            None
        } else {
            let saved = self.results.save(
                "diff",
                format!("Reviewed diff for {id}"),
                lines.len(),
                0,
                true,
                &self.diff,
                json!(lines),
            )?;
            Some(saved.id)
        };
        let suffix = diff_id
            .as_ref()
            .map(|d| format!(" Full diff: result_read id={d}."))
            .unwrap_or_default();
        output.content.push(ContentItem::text(format!(
            "plan_id: {id}.{suffix} Repeat the same request with apply: true and plan_id."
        )));
        output.structured_content =
            Some(json!({"plan_id":id,"diff_id":diff_id,"files":self.count}));
        Ok(())
    }
}

pub(crate) fn stale() -> RebarError {
    RebarError::InvalidInput("Reviewed plan changed or belongs to another workspace. Nothing applied. Preview again and use the new plan_id.".into())
}
