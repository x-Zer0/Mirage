//! Global ordered override-script list (routing-override-subscriptions.md §6).
//!
//! Scripts are plain JS files whose `main(config)` transforms the Mihomo
//! config before `policy::apply` runs.  Persistence mirrors `rules.rs` and
//! `meta.rs`: atomic writes, `deny_unknown_fields` with `#[serde(default)]`
//! for forward-compat, file absent → empty list.

use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{SecretRef, Timestamp, new_id, now};
use crate::domain::redact::{SecretString, redact_log};
use crate::platform::windows::secret::SecretStore;
use crate::storage::{atomic, layout::Layout, meta};
use crate::subscriptions::revisions::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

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
    #[serde(default)]
    pub url_secret: SecretRef,
    #[serde(default)]
    pub host: String,
    /// Present only on new entries and while migrating the legacy index.
    #[serde(default, rename = "url", skip_serializing)]
    pending_url: Option<SecretString>,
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
    /// SHA-256 of the indexed body; absent until the first successful download.
    #[serde(default)]
    pub content_sha256: Option<String>,
    /// An in-flight clone keeps its verified source even after refresh or deletion.
    #[serde(skip)]
    source: Option<Arc<str>>,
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
    pub fn new(name: String, url: &reqwest::Url, interval_hours: u32) -> Self {
        let id = new_id();
        Self {
            url_secret: script_url_key(&id),
            id,
            name,
            host: url.host_str().unwrap_or_default().into(),
            pending_url: Some(SecretString::new(url.as_str())),
            enabled: true,
            interval_hours,
            last_fetched: None,
            content_sha256: None,
            source: None,
            last_error: None,
        }
    }

    /// Keep the plaintext available until the credential can be read back.
    pub fn store_url(&mut self, secrets: &SecretStore) -> AppResult<()> {
        let Some(url) = &self.pending_url else {
            return Ok(());
        };
        let bytes = url.expose().as_bytes();
        secrets.put(&self.url_secret, bytes)?;
        let stored = secrets.get(&self.url_secret)?;
        if stored.as_ref().map(|value| value.as_slice()) != Some(bytes) {
            return Err(AppError::storage(STAGE, "脚本地址凭据回读失败"));
        }
        self.pending_url = None;
        Ok(())
    }

    pub fn store_download(&mut self, layout: &Layout, text: String) -> AppResult<()> {
        let sha = sha256_hex(text.as_bytes());
        let (version, _) = body_paths(layout, &self.id, &sha)?;
        atomic::write(&version, text.as_bytes()).map_err(|e| AppError::storage(STAGE, e))?;
        self.content_sha256 = Some(sha);
        self.source = Some(text.into());
        self.last_fetched = Some(now());
        self.last_error = None;
        Ok(())
    }

    pub fn read_content(&self, layout: &Layout) -> AppResult<(Arc<str>, &str)> {
        let sha = self.content_sha256.as_deref().ok_or_else(|| {
            AppError::new(
                AppErrorKind::ScriptFailed,
                STAGE,
                "缺少脚本正文摘要，请刷新",
            )
        })?;
        if let Some(source) = &self.source {
            return Ok((source.clone(), sha));
        }
        let (version, legacy) = body_paths(layout, &self.id, sha)?;
        let file = std::fs::File::open(version)
            .or_else(|e| match e.kind() {
                io::ErrorKind::NotFound => std::fs::File::open(legacy),
                _ => Err(e),
            })
            .map_err(|e| AppError::storage(STAGE, e))?;
        let mut bytes = Vec::new();
        file.take(MAX_SCRIPT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| AppError::storage(STAGE, e))?;
        if bytes.len() > MAX_SCRIPT_BYTES || sha256_hex(&bytes) != sha {
            return Err(AppError::new(
                AppErrorKind::ScriptFailed,
                STAGE,
                "脚本缓存与已保存的摘要不符，请刷新",
            ));
        }
        let source = String::from_utf8(bytes).map_err(|e| AppError::storage(STAGE, e))?;
        Ok((source.into(), sha))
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
    let mut file: ScriptsFile = meta::load(&layout.scripts_file(), STAGE)?;
    let mut ids = HashSet::new();
    for entry in &mut file.scripts {
        let id = Uuid::parse_str(&entry.id).map_err(|e| AppError::storage(STAGE, e))?;
        if !ids.insert(id) {
            return Err(AppError::storage(STAGE, "脚本 ID 重复"));
        }
        let key = script_url_key(&entry.id);
        if let Some(url) = &entry.pending_url {
            let parsed = reqwest::Url::parse(url.expose())
                .map_err(|_| AppError::storage(STAGE, "旧脚本地址无效"))?;
            entry.host = parsed.host_str().unwrap_or_default().into();
            entry.url_secret = key;
            entry.last_error = entry
                .last_error
                .take()
                .map(|message| redact_log(&message).into_owned());
        } else if entry.url_secret != key {
            return Err(AppError::storage(STAGE, "脚本地址凭据引用无效"));
        }
        match entry.read_content(layout) {
            Ok((source, _)) => entry.source = Some(source),
            Err(error) => entry.last_error = Some(error.user_message()),
        }
    }
    prune_content(layout, &file);
    Ok(file)
}

fn script_url_key(id: &str) -> SecretRef {
    format!("script/{id}/url")
}

/// Publish the migrated index only after every legacy URL is retrievable.
pub fn migrate_urls(
    layout: &Layout,
    file: &mut ScriptsFile,
    secrets: &SecretStore,
) -> AppResult<()> {
    if file.scripts.iter().any(|entry| entry.pending_url.is_some()) {
        for entry in &mut file.scripts {
            entry.store_url(secrets)?;
        }
        save(layout, file)?;
    }
    Ok(())
}

/// Write the script list atomically.
pub fn save(layout: &Layout, file: &ScriptsFile) -> AppResult<()> {
    if file.scripts.iter().any(|entry| entry.pending_url.is_some()) {
        return Err(AppError::storage(STAGE, "脚本地址尚未存入凭据库"));
    }
    meta::save(&layout.scripts_file(), file, STAGE)
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn body_paths(layout: &Layout, id: &str, sha: &str) -> AppResult<(PathBuf, PathBuf)> {
    let id = Uuid::parse_str(id).map_err(|e| AppError::storage(STAGE, e))?;
    if !valid_sha(sha) {
        return Err(AppError::storage(STAGE, "脚本摘要无效，请刷新"));
    }
    let dir = layout.scripts_dir();
    Ok((
        dir.join(format!("{id}.{sha}.js")),
        dir.join(format!("{id}.js")),
    ))
}

/// Only the actor writes bodies and the index. Cloned entries pin source bytes
/// in memory, so files unreachable from the durable index can be collected now.
pub fn prune_content(layout: &Layout, file: &ScriptsFile) {
    let mut keep = HashSet::new();
    for entry in &file.scripts {
        // An incomplete index cannot safely identify which files to discard.
        let Some(sha) = &entry.content_sha256 else {
            return;
        };
        let Ok((version, legacy)) = body_paths(layout, &entry.id, sha) else {
            return;
        };
        if !matches!(version.try_exists(), Ok(true)) {
            keep.insert(legacy);
        }
        keep.insert(version);
    }
    let Ok(items) = std::fs::read_dir(layout.scripts_dir()) else {
        return;
    };
    for item in items.flatten() {
        let path = item.path();
        if is_body_file(&path)
            && !keep.contains(&path)
            && let Err(error) = std::fs::remove_file(&path)
        {
            tracing::warn!(%error, "could not prune override-script cache");
        }
    }
}

fn is_body_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(stem) = name
        .strip_suffix(".js.tmp")
        .or_else(|| name.strip_suffix(".js"))
    else {
        return false;
    };
    let (id, sha) = stem
        .split_once('.')
        .map_or((stem, None), |(id, sha)| (id, Some(sha)));
    Uuid::parse_str(id).is_ok() && sha.is_none_or(valid_sha)
}

/// The script editor owns only the switches and relative order of visible IDs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScriptUiEntry {
    pub id: ScriptId,
    pub enabled: bool,
}

/// New downloads stay at the top, and deleted IDs never re-enter the list.
pub fn apply_draft<T>(
    rows: &mut [T],
    draft: &[ScriptUiEntry],
    id: impl Fn(&T) -> &str,
    set_enabled: impl Fn(&mut T, bool),
) {
    let positions: std::collections::HashMap<_, _> = draft
        .iter()
        .enumerate()
        .map(|(i, entry)| (entry.id.as_str(), (i, entry.enabled)))
        .collect();
    rows.sort_by_key(|row| positions.get(id(row)).map(|(position, _)| *position));
    for row in rows {
        if let Some(&(_, enabled)) = positions.get(id(row)) {
            set_enabled(row, enabled);
        }
    }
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
