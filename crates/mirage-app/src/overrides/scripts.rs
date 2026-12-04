//! Global ordered override-script list (routing-override-subscriptions.md §6).
//!
//! Scripts are plain JS files whose `main(config)` transforms the Mihomo
//! config before `policy::apply` runs.  Persistence mirrors `rules.rs` and
//! `meta.rs`: atomic writes, `deny_unknown_fields` with `#[serde(default)]`
//! for forward-compat, file absent → empty list.

use crate::domain::error::{AppError, AppResult};
use crate::domain::model::{Timestamp, new_id};
use crate::storage::{atomic, layout::Layout};
use serde::{Deserialize, Serialize};

const STAGE: &str = "overrides.scripts";
pub const MAX_SCRIPTS: usize = 20;
pub const MAX_SCRIPT_BYTES: usize = 512 * 1024;
pub const MAX_SCRIPT_NAME: usize = 64;

pub type ScriptId = String;

/// One entry in the global override-script list.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptEntry {
    pub id: ScriptId,
    pub name: String,
    /// Plain HTTPS URL.  No credential in v1; v2 may add a SecretRef.
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Refresh interval in hours; 0 = manual only.
    #[serde(default)]
    pub interval_hours: u32,
    /// Unix timestamp of the most recent download attempt, including failures;
    /// scheduled refreshes wait a full interval before trying again.
    /// None until the first attempt.
    #[serde(default)]
    pub last_fetched: Option<Timestamp>,
    /// SHA-256 hex of the cached `<id>.js`; None until first fetch.
    #[serde(default)]
    pub content_sha256: Option<String>,
    /// Last fetch/execution error (redacted), display-only.
    #[serde(default)]
    pub last_error: Option<String>,
}

fn default_true() -> bool {
    true
}

impl ScriptEntry {
    /// Enabled controls composition only; cached scripts refresh independently.
    pub fn is_due(&self, at: Timestamp) -> bool {
        let interval = i64::from(self.interval_hours) * 3600;
        interval > 0
            && self
                .last_fetched
                .is_none_or(|last| at.saturating_sub(last) >= interval)
    }

    /// Create a new entry that will be inserted at the top of the list.
    pub fn new(name: String, url: String, interval_hours: u32) -> Self {
        Self {
            id: new_id(),
            name,
            url,
            enabled: true,
            interval_hours,
            last_fetched: None,
            content_sha256: None,
            last_error: None,
        }
    }
}

/// `overrides/scripts.json` — the full ordered list (index 0 = highest priority).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptsFile {
    #[serde(default)]
    pub scripts: Vec<ScriptEntry>,
}

/// Load the script list; returns an empty list when the file is absent
/// (old installs without the feature — zero migration required).
pub fn load(layout: &Layout) -> AppResult<ScriptsFile> {
    let path = layout.scripts_file();
    if !path.exists() {
        return Ok(ScriptsFile::default());
    }
    let text = std::fs::read_to_string(&path).map_err(|e| AppError::storage(STAGE, e))?;
    serde_json::from_str(&text).map_err(|e| AppError::storage(STAGE, e))
}

/// Write the script list atomically.
pub fn save(layout: &Layout, file: &ScriptsFile) -> AppResult<()> {
    let text = serde_json::to_string_pretty(file).map_err(|e| AppError::internal(STAGE, e))?;
    atomic::write(layout.scripts_file().as_ref(), text.as_bytes())
        .map_err(|e| AppError::storage(STAGE, e))
}

/// Read the cached body for one script.  Returns `NotAConfig` when the file is
/// missing (not yet downloaded) so the caller can surface a clear message.
pub fn read_content(layout: &Layout, id: &ScriptId) -> AppResult<String> {
    let path = layout.script_file(id);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(AppError::new(
            crate::domain::error::AppErrorKind::ScriptFailed,
            STAGE,
            format!("脚本内容未下载（{id}）"),
        )),
        Err(e) => Err(AppError::storage(STAGE, e)),
    }
}

/// Atomically write a script body to `<id>.js`.
/// Returns the SHA-256 hex of the written content.
pub fn write_content(layout: &Layout, id: &ScriptId, text: &str) -> AppResult<String> {
    use sha2::{Digest, Sha256};
    atomic::write(layout.script_file(id).as_ref(), text.as_bytes())
        .map_err(|e| AppError::storage(STAGE, e))?;
    Ok(hex::encode(Sha256::digest(text.as_bytes())))
}

/// Best-effort: delete the cached body (on remove / replace).
pub fn remove_content(layout: &Layout, id: &ScriptId) {
    let _ = std::fs::remove_file(layout.script_file(id));
}

/// UI draft entry for `SaveScripts` — the full ordered list as the user
/// arranged it. Only id/name/enabled/order matter: the URL, interval and download state
/// live in the store and are looked up by id.  New scripts enter through
/// `Command::AddScript` (download-first), never through this path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptUiEntry {
    pub id: ScriptId,
    pub name: String,
    pub enabled: bool,
}

/// Build the execution-order script list for a `ScriptsFile`'s enabled entries.
/// Execution order = bottom of the UI list first (lowest priority first),
/// so the top entry (highest priority) runs last and has the final word.
pub fn execution_order(file: &ScriptsFile) -> impl Iterator<Item = &ScriptEntry> {
    file.scripts.iter().filter(|s| s.enabled).rev()
}

/// Collect `(id, sha)` pairs in execution order for cache-key comparison.
/// Entries whose `content_sha256` is not yet set are included with an empty
/// sha, which will not match any real record and forces a fresh composition.
pub fn execution_key(file: &ScriptsFile) -> Vec<(ScriptId, String)> {
    execution_order(file)
        .map(|s| (s.id.clone(), s.content_sha256.clone().unwrap_or_default()))
        .collect()
}
