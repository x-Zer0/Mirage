//! Script chain runner: applies enabled scripts in priority order over the
//! original subscription YAML (routing-override-subscriptions.md §3).
//!
//! Execution order: list bottom-to-top (lowest priority first → highest
//! priority runs last and has the final word).

use super::{ScriptError, run_script};
use crate::overrides::scripts::ScriptEntry;
use crate::storage::layout::Layout;

/// Inputs for running the script chain.
pub struct ChainInput<'a> {
    /// Detected subscription text (UTF-8 YAML).
    pub original_yaml: &'a str,
    /// Full ordered script list (index 0 = highest priority = top of UI).
    pub scripts: &'a [ScriptEntry],
    pub layout: &'a Layout,
}

/// Result of a successful script chain run.
pub struct ChainOutput {
    /// YAML text after all enabled scripts have executed.
    pub yaml: String,
    /// `(script_id, content_sha256)` in execution order (bottom → top).
    pub executed: Vec<(String, String)>,
}

/// Run the enabled scripts in bottom-to-top order.
///
/// If no scripts are enabled the original YAML is returned unchanged with no
/// JS executed (fast path).  The first failing script aborts the chain.
pub fn run_chain(input: &ChainInput<'_>) -> Result<ChainOutput, ScriptError> {
    // Enabled entries in execution order: bottom of the UI list first.
    let enabled: Vec<&ScriptEntry> = input.scripts.iter().filter(|s| s.enabled).rev().collect();

    if enabled.is_empty() {
        return Ok(ChainOutput {
            yaml: input.original_yaml.to_owned(),
            executed: Vec::new(),
        });
    }

    let mut current = input.original_yaml.to_owned();
    let mut executed = Vec::with_capacity(enabled.len());

    for entry in enabled {
        let content =
            crate::overrides::scripts::read_content(input.layout, &entry.id).map_err(|e| {
                ScriptError {
                    script: entry.name.clone(),
                    script_id: Some(entry.id.clone()),
                    stage: "脚本内容读取失败",
                    message: e.user_message(),
                }
            })?;
        let sha = entry.content_sha256.clone().unwrap_or_default();
        current = run_script(&content, &entry.name, &current).map_err(|mut e| {
            e.script_id = Some(entry.id.clone());
            e
        })?;
        executed.push((entry.id.clone(), sha));
    }

    Ok(ChainOutput {
        yaml: current,
        executed,
    })
}
