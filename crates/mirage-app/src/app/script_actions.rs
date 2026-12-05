//! Override-script management (routing-override-subscriptions.md §4/§7).
//!
//! "保存并应用": save the ordered list → compose candidate → `mihomo -t` →
//! hot reload on success; keep running combination + notice on failure.
//! "刷新": re-download one script's body, keeping position and enabled state.
//! Additions, switches, ordering and deletions stay in the draft until saved.

use super::state::{Notice, RuntimeStatus};
use super::{AppCore, Internal, error_notice, info_notice};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{DEFAULT_SUBSCRIPTION_UA, EgressPolicy, now};
use crate::domain::redact::{SecretString, redact_log};
use crate::overrides::scripts::{self, ScriptEntry, ScriptId, ScriptsFile};
use crate::subscriptions::fetch::{Descriptor, download};
use reqwest::Url;

const STAGE: &str = "scripts";
const MAX_SCRIPT_CONTENT: usize = scripts::MAX_SCRIPT_BYTES;

impl AppCore {
    /// Uses the subscription scheduler's minute tick and the same refresh path
    /// as manual downloads, including per-id in-flight deduplication.
    pub(super) fn schedule_due_scripts(&mut self) {
        let at = now();
        let due: Vec<ScriptId> = self
            .scripts
            .scripts
            .iter()
            .filter(|s| s.is_due(at) && !self.scripts_fetching.contains(&s.id))
            .map(|s| s.id.clone())
            .collect();
        for id in due {
            self.refresh_script(id);
        }
    }

    /// "保存并应用": commit the draft list and hot-reload if connected.
    pub(super) fn save_scripts(&mut self) {
        if self.scripts_revision == 0 {
            return;
        }
        if !self.scripts_draft.downloads.is_empty() {
            self.view.notice = Some(info_notice("请等待脚本下载完成后再保存"));
            return;
        }
        if !self.scripts_draft.dirty(&self.scripts) {
            if self.view.scripts.retry {
                self.apply_saved_scripts("重新应用已保存的覆写脚本");
            }
            return;
        }
        let mut file = ScriptsFile {
            scripts: self.scripts_draft.rows(&self.scripts),
        };
        let added: Vec<_> = file
            .scripts
            .iter()
            .filter(|entry| !self.scripts.scripts.iter().any(|s| s.id == entry.id))
            .map(|entry| entry.url_secret.clone())
            .collect();
        let removed: Vec<_> = self
            .scripts
            .scripts
            .iter()
            .filter(|entry| !file.scripts.iter().any(|s| s.id == entry.id))
            .map(|entry| entry.url_secret.clone())
            .collect();
        if let Err(error) = self.persist_script_draft(&mut file) {
            for key in added {
                self.remove_script_url(&key);
            }
            scripts::prune_content(&self.layout, &self.scripts);
            self.view.notice = Some(error_notice(&error));
            return;
        }
        self.scripts = file;
        self.scripts_draft.reset();
        self.scripts_revision = self.scripts_revision.checked_add(1).unwrap_or(1);
        scripts::prune_content(&self.layout, &self.scripts);
        self.apply_saved_scripts("覆写脚本已保存");
        for key in removed {
            self.remove_script_url(&key);
        }
    }

    fn persist_script_draft(&self, file: &mut ScriptsFile) -> AppResult<()> {
        for entry in &mut file.scripts {
            if !self
                .scripts
                .scripts
                .iter()
                .any(|saved| saved.id == entry.id)
            {
                entry.persist_content(&self.layout)?;
                entry.store_url(&self.secrets)?;
            }
        }
        scripts::save(&self.layout, file)
    }

    pub(super) fn reset_scripts(&mut self) {
        self.scripts_draft.reset();
        self.refresh_scripts_view();
    }

    pub(super) fn toggle_script(&mut self, id: &str, enabled: bool) {
        if self.scripts_revision > 0 {
            self.scripts_draft.toggle(&self.scripts, id, enabled);
            self.refresh_scripts_view();
        }
    }

    pub(super) fn move_script(&mut self, id: &str, delta: i32) {
        if self.scripts_revision > 0 {
            self.scripts_draft.move_entry(&self.scripts, id, delta);
            self.refresh_scripts_view();
        }
    }

    /// Re-download one script's body.
    pub(super) fn refresh_script(&mut self, id: String) {
        if self.scripts_revision == 0 || self.scripts_fetching.contains(&id) {
            return;
        }
        let Some(entry) = self.scripts.scripts.iter_mut().find(|s| s.id == id) else {
            return;
        };
        // Keep this attempt in memory even if persisting its result fails.
        entry.last_fetched = Some(now());
        let entry = entry.clone();
        let url = self.load_url(&entry.url_secret);
        self.scripts_fetching.insert(id.clone());
        self.refresh_scripts_view();

        let egress = self.settings.provider_egress;
        let core_port = self.running.as_ref().map(|r| r.mixed_port);
        let permits = self.fetch_permits.clone();

        self.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let name = entry.name.clone();
            let result = match url {
                Ok(url) => download_script(url, &name, egress, core_port)
                    .await
                    .map(|content| (entry, content)),
                Err(e) => Err(e),
            };
            Internal::ScriptDownloaded { id, name, result }
        });
    }

    pub(super) fn on_script_downloaded(
        &mut self,
        id: ScriptId,
        name: String,
        result: AppResult<(ScriptEntry, String)>,
    ) {
        if self.scripts_draft.downloads.remove(&id) {
            self.on_script_added(name, result);
            return;
        }
        if !self.scripts_fetching.remove(&id) || !self.scripts.scripts.iter().any(|s| s.id == id) {
            // Ignore cancelled additions and refreshes of committed deletions.
            return;
        }
        match result.and_then(|(entry, source)| self.save_download(entry, source)) {
            Ok(false) => {}
            Ok(true) => {
                self.apply_saved_scripts(&format!("脚本「{name}」已刷新"));
            }
            Err(e) => {
                // Record error on the entry without removing it.
                let err_msg = redact_log(&e.user_message()).into_owned();
                if let Some(entry) = self.scripts.scripts.iter_mut().find(|s| s.id == id) {
                    entry.last_fetched = Some(now());
                    entry.last_error = Some(err_msg.clone());
                }
                if let Err(save_error) = scripts::save(&self.layout, &self.scripts) {
                    tracing::warn!(error = %save_error, "script fetch record save failed");
                }
                self.refresh_scripts_view();
                self.view.notice =
                    Some(Notice::error(format!("脚本「{name}」下载失败：{err_msg}")));
            }
        }
    }

    fn on_script_added(&mut self, name: String, result: AppResult<(ScriptEntry, String)>) {
        match result {
            Ok((mut entry, source)) => {
                entry.stage_download(source);
                self.scripts_draft.add(&self.scripts, entry);
                self.view.notice = Some(info_notice(format!(
                    "脚本「{name}」已加入草稿，点击“保存并应用”后生效"
                )));
            }
            Err(error) => self.view.notice = Some(error_notice(&error)),
        }
        self.refresh_scripts_view();
    }

    fn save_download(&mut self, entry: ScriptEntry, source: String) -> AppResult<bool> {
        let mut updated = self.scripts.scripts.clone();
        let Some(saved) = updated.iter_mut().find(|saved| saved.id == entry.id) else {
            return Ok(false);
        };
        saved.store_download(&self.layout, source)?;
        let committed = self.commit_scripts(ScriptsFile { scripts: updated });
        scripts::prune_content(&self.layout, &self.scripts);
        Ok(committed)
    }

    /// Deletion affects only the draft until SaveScripts commits it.
    pub(super) fn delete_script(&mut self, id: String) {
        if self.scripts_revision > 0 {
            self.scripts_draft.delete(&self.scripts, &id);
            self.refresh_scripts_view();
        }
    }

    fn remove_script_url(&mut self, key: &str) {
        if let Err(e) = self.secrets.delete(key) {
            tracing::warn!(error = %e, "unused override-script URL credential not removed");
            self.view.notice = Some(error_notice(&e.append("。未能清理脚本地址凭据。")));
        }
    }

    // -----------------------------------------------------------------------
    // State helpers
    // -----------------------------------------------------------------------

    /// Commit storage before changing the saved list in memory or in the UI.
    fn commit_scripts(&mut self, file: ScriptsFile) -> bool {
        if self.scripts_revision == 0 {
            self.view.notice = Some(Notice::error("脚本列表读取失败，请修复后重启".into()));
            return false;
        }
        if let Err(e) = scripts::save(&self.layout, &file) {
            self.refresh_scripts_view();
            self.view.notice = Some(error_notice(&e));
            return false;
        }
        self.scripts = file;
        self.refresh_scripts_view();
        true
    }

    /// The reload pipeline validates once; its completion also picks up saves
    /// made during an earlier start or reload.
    fn apply_saved_scripts(&mut self, action: &str) {
        self.failed_overlay = None;
        let busy = matches!(
            self.view.runtime,
            RuntimeStatus::Starting | RuntimeStatus::Restarting | RuntimeStatus::Reloading
        );
        let reloading = self.sync_user_overlay();
        let tail = if busy {
            "当前操作完成后将应用最新脚本"
        } else if reloading {
            "正在校验并热重载"
        } else if self.running.is_some() {
            "当前配置已同步"
        } else if self.check_saved_scripts_offline() {
            "正在校验当前配置"
        } else {
            "待校验"
        };
        self.refresh_scripts_view();
        self.view.notice = Some(info_notice(format!("{action}，{tail}")));
    }

    /// Show the draft alongside the status of the saved runtime configuration.
    pub(super) fn refresh_scripts_view(&mut self) {
        use super::state::ScriptRowState;
        let selected = self.profiles.selected();
        let current = selected.map(|p| self.script_check(&p.id));
        let (combination, error) = current
            .as_ref()
            .map_or(("待校验", None), |c| self.script_combination_status(c));
        let status = selected.map_or_else(
            || "尚未选择配置，待校验".to_owned(),
            |p| {
                let mut text = format!("已保存配置：{} · {combination}", p.name);
                if let Some(error) = error {
                    text.push_str(&format!(" · {}", error.user_message()));
                }
                text
            },
        );
        let dirty = self.scripts_draft.dirty(&self.scripts);
        let retry = error.is_some()
            || current.as_ref().is_some_and(|checked| {
                self.failed_overlay
                    .as_ref()
                    .is_some_and(|(user, key)| user == &checked.user && key == &checked.scripts_key)
            });
        let rows: Vec<ScriptRowState> = self
            .scripts_draft
            .rows(&self.scripts)
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let status = self.script_row_status(s, combination, error, dirty);
                let status_level = if status.starts_with("失败") || status == "校验失败" {
                    2
                } else if status == "已应用" || status == "已校验，待连接" {
                    1
                } else {
                    0
                };
                ScriptRowState {
                    id: s.id.clone(),
                    priority: (i + 1) as i32,
                    name: s.name.clone(),
                    url_host: s.host.clone(),
                    enabled: s.enabled,
                    status,
                    status_level,
                    fetching: self.scripts_fetching.contains(&s.id),
                    saved: self.scripts.scripts.iter().any(|saved| saved.id == s.id),
                }
            })
            .collect();
        self.view.scripts = super::state::ScriptsView {
            rows,
            status,
            revision: self.scripts_revision,
            dirty,
            downloading: !self.scripts_draft.downloads.is_empty(),
            retry: retry
                && !matches!(
                    self.view.runtime,
                    RuntimeStatus::Starting | RuntimeStatus::Restarting | RuntimeStatus::Reloading
                ),
            ..Default::default()
        };
        self.view_dirty = true;
    }

    fn script_row_status(
        &self,
        entry: &ScriptEntry,
        combination: &str,
        error: Option<&AppError>,
        dirty: bool,
    ) -> String {
        let saved = self.scripts.scripts.iter().find(|s| s.id == entry.id);
        if saved.is_none() {
            "新增待保存".into()
        } else if saved.is_some_and(|s| s.enabled != entry.enabled) {
            if entry.enabled {
                "启用待保存"
            } else {
                "停用待保存"
            }
            .into()
        } else if dirty {
            "组合待保存".into()
        } else if !entry.enabled {
            "已停用".into()
        } else if self.scripts_fetching.contains(&entry.id) {
            "正在刷新…".into()
        } else if let Some(err) = &entry.last_error {
            format!("失败：{err}")
        } else if let Some(err) = error.filter(|err| err.script_id.as_ref() == Some(&entry.id)) {
            format!("失败：{}", err.user_message())
        } else if entry.content_sha256.is_some() {
            combination.into()
        } else {
            "未下载".into()
        }
    }

    /// Download and validate into memory; SaveScripts persists and applies it.
    pub(super) fn add_script(&mut self, name: String, url: SecretString, interval_hours: u32) {
        if self.scripts_revision == 0 {
            self.view.notice = Some(Notice::error("脚本列表未能加载，请先恢复索引文件".into()));
            return;
        }
        if self.scripts_draft.rows(&self.scripts).len() + self.scripts_draft.downloads.len()
            >= scripts::MAX_SCRIPTS
        {
            self.view.notice = Some(Notice::error(format!(
                "最多 {} 个覆写脚本",
                scripts::MAX_SCRIPTS
            )));
            return;
        }
        if name.trim().is_empty() || name.chars().count() > scripts::MAX_SCRIPT_NAME {
            self.view.notice = Some(Notice::error(format!(
                "脚本名称需为 1–{} 个字符",
                scripts::MAX_SCRIPT_NAME
            )));
            return;
        }
        let interval_hours = interval_hours.min(super::settings::MAX_INTERVAL_HOURS);
        let url = match crate::net::parse_url(url.expose()) {
            Ok(url) => url,
            Err(e) => {
                self.view.notice = Some(error_notice(&e));
                return;
            }
        };
        let entry = ScriptEntry::new(name.clone(), &url, interval_hours);
        let id = entry.id.clone();
        self.scripts_draft.downloads.insert(id.clone());
        let egress = self.settings.provider_egress;
        let core_port = self.running.as_ref().map(|r| r.mixed_port);
        let permits = self.fetch_permits.clone();

        self.refresh_scripts_view();
        self.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let result = download_script(url, &name, egress, core_port)
                .await
                .map(|content| (entry, content));
            Internal::ScriptDownloaded { id, name, result }
        });
    }
}

// ---------------------------------------------------------------------------
// Script download (re-uses subscription fetch infrastructure)
// ---------------------------------------------------------------------------

async fn download_script(
    url: Url,
    name: &str,
    egress: EgressPolicy,
    core_port: Option<u16>,
) -> AppResult<String> {
    let desc = Descriptor::plain(url, DEFAULT_SUBSCRIPTION_UA.to_owned());
    let downloaded = download(&desc, egress, core_port).await?;
    let content = String::from_utf8(downloaded.raw).map_err(|_| {
        AppError::new(
            AppErrorKind::UnsupportedFormat,
            STAGE,
            "脚本不是有效的 UTF-8",
        )
    })?;
    if content.len() > MAX_SCRIPT_CONTENT {
        return Err(AppError::new(
            AppErrorKind::ResponseTooLarge,
            STAGE,
            format!("脚本超过 {} 字节上限", MAX_SCRIPT_CONTENT),
        ));
    }
    // Basic syntax check: evaluate in a throwaway context to confirm `main`
    // is defined.  Detailed validation happens at compose time.
    validate_script_source(&content, name)?;
    Ok(content)
}

fn validate_script_source(source: &str, name: &str) -> AppResult<()> {
    use crate::scripts;
    // Run with an empty-ish config to confirm the script evals and defines main.
    // A script that always errors on empty config is acceptable here.
    let minimal = "proxies: []\nproxy-groups: []\nrules: []\n";
    match scripts::run_script(source, name, minimal) {
        Ok(_) => Ok(()),
        // Syntax errors and a missing `main` are fatal; errors that depend on the
        // empty stub config (e.g. "no proxies found") are expected.
        Err(e) if matches!(e.stage, "缺少 main 函数" | "脚本执行失败") => Err(
            AppError::new(AppErrorKind::ScriptFailed, STAGE, e.user_message()),
        ),
        Err(_) => Ok(()),
    }
}
