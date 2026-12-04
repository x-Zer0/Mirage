//! Override-script management (routing-override-subscriptions.md §4/§7).
//!
//! "保存并应用": save the ordered list → compose candidate → `mihomo -t` →
//! hot reload on success; keep running combination + notice on failure.
//! "刷新": re-download one script's body, keeping position and enabled state.
//! "删除": persist the remaining list, remove the content file, then recompose.

use super::state::{Notice, RuntimeStatus};
use super::{AppCore, Internal, error_notice, info_notice};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{DEFAULT_SUBSCRIPTION_UA, EgressPolicy, new_id, now};
use crate::overrides::scripts::{self, ScriptEntry, ScriptId, ScriptUiEntry, ScriptsFile};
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
    pub(super) fn save_scripts(&mut self, revision: i32, entries: Vec<ScriptUiEntry>) {
        let Some(new_file) = self.merge_ui_entries(revision, entries) else {
            self.view.notice = Some(Notice::error(
                "脚本列表尚未加载或已变更，请核对最新列表后重新保存".into(),
            ));
            return;
        };
        if self.commit_scripts(new_file, true) {
            self.apply_saved_scripts("覆写脚本已保存");
        }
    }

    /// Re-download one script's body.
    pub(super) fn refresh_script(&mut self, id: String) {
        if self.scripts_fetching.contains(&id) {
            return;
        }
        let Some(entry) = self.scripts.scripts.iter_mut().find(|s| s.id == id) else {
            return;
        };
        // Keep this attempt in memory even if persisting its result fails.
        entry.last_fetched = Some(now());
        let entry = entry.clone();
        self.scripts_fetching.insert(id.clone());
        self.refresh_scripts_view();

        let egress = self.settings.provider_egress;
        let core_port = self.running.as_ref().map(|r| r.mixed_port);
        let permits = self.fetch_permits.clone();

        self.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let name = entry.name.clone();
            let result = download_script(&entry, egress, core_port)
                .await
                .map(|content| (entry, content));
            Internal::ScriptDownloaded {
                existing_id: Some(id),
                name,
                result,
            }
        });
    }

    pub(super) fn on_script_downloaded(
        &mut self,
        existing_id: Option<ScriptId>,
        name: String,
        result: AppResult<(ScriptEntry, String)>,
    ) {
        if let Some(ref id) = existing_id {
            self.scripts_fetching.remove(id);
            if !self.scripts.scripts.iter().any(|s| &s.id == id) {
                // A refresh may finish after the entry was deleted.
                self.refresh_scripts_view();
                return;
            }
        }
        let result = result.and_then(|(entry, source)| {
            let mut updated = self.scripts.scripts.clone();
            let target = match updated.iter().position(|s| s.id == entry.id) {
                Some(i) => i,
                None => {
                    if updated.len() >= scripts::MAX_SCRIPTS {
                        return Err(AppError::new(
                            AppErrorKind::InvalidInput,
                            STAGE,
                            "脚本列表已满",
                        ));
                    }
                    updated.insert(0, entry);
                    0
                }
            };
            updated[target].store_download(&self.layout, source)?;
            Ok(ScriptsFile { scripts: updated })
        });
        match result {
            Ok(file) => {
                let committed = self.commit_scripts(file, existing_id.is_none());
                scripts::prune_content(&self.layout, &self.scripts);
                if !committed {
                    return;
                }
                if self.running.is_some() {
                    let action = if existing_id.is_some() {
                        "已刷新"
                    } else {
                        "已添加"
                    };
                    self.apply_saved_scripts(&format!("脚本「{name}」{action}"));
                } else {
                    self.view.notice = Some(info_notice(format!("脚本「{name}」已下载")));
                }
            }
            Err(e) => {
                // Record error on the entry without removing it.
                let err_msg = e.user_message();
                if let Some(id) = existing_id.as_ref() {
                    if let Some(entry) = self.scripts.scripts.iter_mut().find(|s| &s.id == id) {
                        entry.last_fetched = Some(now());
                        entry.last_error = Some(err_msg.clone());
                    }
                    if let Err(save_error) = scripts::save(&self.layout, &self.scripts) {
                        tracing::warn!(error = %save_error, "script fetch record save failed");
                    }
                    self.refresh_scripts_view();
                }
                self.view.notice =
                    Some(Notice::error(format!("脚本「{name}」下载失败：{err_msg}")));
            }
        }
    }

    /// Remove a script entry and its cached body, then recompose.
    pub(super) fn delete_script(&mut self, id: String) {
        let Some(pos) = self.scripts.scripts.iter().position(|s| s.id == id) else {
            return;
        };
        let mut remaining = self.scripts.scripts.clone();
        remaining.remove(pos);
        if !self.commit_scripts(ScriptsFile { scripts: remaining }, true) {
            return;
        }
        scripts::prune_content(&self.layout, &self.scripts);
        self.apply_saved_scripts("脚本已删除");
    }

    /// "查看最终规则": compose once and show the final `rules` list.
    pub(super) fn view_final_rules(&mut self) {
        let (Some(binary), Some(profile)) =
            (self.binary.clone(), self.profiles.selected().cloned())
        else {
            self.view.notice = Some(Notice::error("尚未选择配置".into()));
            return;
        };
        let Some(rev_id) = profile.active_revision.clone() else {
            self.view.notice = Some(Notice::error("当前配置无活跃版本".into()));
            return;
        };
        let checked = self.script_check(&profile.id);
        let layout = self.layout.clone();
        let scripts = self.scripts.scripts.clone();
        let user = self.user_overlay();
        let mixed_port = self.view.mixed_port;
        let tun = self.view.tun_wanted;
        let mode = self.settings.routing_mode;

        self.spawn(async move {
            use crate::app::pipeline;
            use crate::app::runtime::{CORE_LOG_LEVEL, PLACEHOLDER_CONTROLLER, random_secret};
            use crate::cores::mihomo::compose::ManagedOverlay;
            use crate::subscriptions::revisions;

            let result: AppResult<String> = async {
                let raw = revisions::read_raw(&layout, &profile, &rev_id)?;
                let scripted = pipeline::build_scripted(&layout, &scripts, &raw)?;
                let secret = random_secret()?;
                let overlay = ManagedOverlay {
                    mixed_port,
                    allow_lan: false,
                    controller: PLACEHOLDER_CONTROLLER,
                    secret: &secret,
                    log_level: CORE_LOG_LEVEL,
                    profile_id: &profile.id,
                    mode,
                    tun,
                    user: &user,
                };
                let prepared =
                    pipeline::prepare(&binary, &layout, &new_id(), &raw, &scripted, &overlay)
                        .await?;
                super::final_rules::format(&prepared.composed.yaml)
            }
            .await;
            Internal::FinalRulesReady(checked, result)
        });
    }

    pub(super) fn on_final_rules_ready(
        &mut self,
        checked: super::script_status::ScriptCheck,
        result: AppResult<String>,
    ) {
        self.finish_script_check(&checked, result.as_ref().err());
        match result {
            Ok(text) => {
                self.view.final_rules.revision += 1;
                self.view.final_rules.text = text.into();
                self.view_dirty = true;
            }
            Err(e) => {
                self.view.notice = Some(error_notice(&e));
            }
        }
    }

    // -----------------------------------------------------------------------
    // State helpers
    // -----------------------------------------------------------------------

    /// Commit storage before changing the saved list in memory or in the UI.
    fn commit_scripts(&mut self, file: ScriptsFile, list_changed: bool) -> bool {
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
        if list_changed {
            self.scripts_revision = self.scripts_revision.checked_add(1).unwrap_or(1);
        }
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
        } else {
            "下次连接时生效"
        };
        self.view.notice = Some(info_notice(format!("{action}，{tail}")));
    }

    /// Rebuild `ScriptsView` from `self.scripts` and push to `self.view`.
    pub(super) fn refresh_scripts_view(&mut self) {
        use super::state::ScriptRowState;
        let scripts_key = scripts::execution_key(&self.scripts);
        let running_key: Vec<_> = self
            .running
            .as_ref()
            .map(|r| r.scripts_key.clone())
            .unwrap_or_default();
        let rows: Vec<ScriptRowState> = self
            .scripts
            .scripts
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let applied = running_key
                    .iter()
                    .any(|(id, sha)| id == &s.id && s.content_sha256.as_ref() == Some(sha));
                let status = if !s.enabled {
                    "已停用".into()
                } else if self.scripts_fetching.contains(&s.id) {
                    "正在刷新…".into()
                } else if let Some(err) = &s.last_error {
                    format!("失败：{err}")
                } else if let Some(err) = self.script_runtime_error(&s.id, &scripts_key) {
                    err
                } else if applied {
                    "已应用".into()
                } else if s.content_sha256.is_some() {
                    "已缓存，待应用".into()
                } else {
                    "未下载".into()
                };
                let status_level = if status.starts_with("失败") {
                    2
                } else if status == "已应用" {
                    1
                } else {
                    0
                };
                ScriptRowState {
                    id: s.id.clone(),
                    priority: (i + 1) as i32,
                    name: s.name.clone(),
                    url_host: url_host(&s.url),
                    enabled: s.enabled,
                    status,
                    status_level,
                    fetching: self.scripts_fetching.contains(&s.id),
                }
            })
            .collect();
        self.view.scripts = super::state::ScriptsView {
            rows,
            revision: self.scripts_revision,
            ..Default::default()
        };
        self.view_dirty = true;
    }

    fn merge_ui_entries(&self, revision: i32, ui: Vec<ScriptUiEntry>) -> Option<ScriptsFile> {
        let saved = &self.scripts.scripts;
        if revision == 0 || revision != self.scripts_revision || ui.len() != saved.len() {
            return None;
        }
        let mut remaining: std::collections::HashMap<_, _> =
            saved.iter().map(|s| (s.id.as_str(), s)).collect();
        let mut scripts = Vec::with_capacity(ui.len());
        for draft in ui {
            let mut entry = remaining.remove(draft.id.as_str())?.clone();
            entry.name = draft.name;
            entry.enabled = draft.enabled;
            scripts.push(entry);
        }
        Some(ScriptsFile { scripts })
    }

    /// Add a new script: download → validate → write content → insert at the
    /// top of the list (enabled).  On success, auto-apply when connected.
    pub(super) fn add_script(&mut self, name: String, url: String, interval_hours: u32) {
        if self.scripts_revision == 0 {
            self.view.notice = Some(Notice::error("脚本列表未能加载，请先恢复索引文件".into()));
            return;
        }
        if self.scripts.scripts.len() >= scripts::MAX_SCRIPTS {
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
        let entry = ScriptEntry::new(name.clone(), url, interval_hours);
        let egress = self.settings.provider_egress;
        let core_port = self.running.as_ref().map(|r| r.mixed_port);
        let permits = self.fetch_permits.clone();

        self.refresh_scripts_view();
        self.spawn(async move {
            let _permit = permits.acquire_owned().await;
            let result = download_script(&entry, egress, core_port)
                .await
                .map(|content| (entry, content));
            Internal::ScriptDownloaded {
                existing_id: None,
                name,
                result,
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Script download (re-uses subscription fetch infrastructure)
// ---------------------------------------------------------------------------

async fn download_script(
    entry: &ScriptEntry,
    egress: EgressPolicy,
    core_port: Option<u16>,
) -> AppResult<String> {
    let desc = Descriptor {
        url: Url::parse(&entry.url).map_err(|e| {
            AppError::new(
                AppErrorKind::InvalidUrl,
                STAGE,
                format!("脚本地址无效：{e}"),
            )
        })?,
        user_agent: DEFAULT_SUBSCRIPTION_UA.to_owned(),
        follow_redirects: true,
        format: crate::domain::model::DownloadFormat::Auto,
    };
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
    validate_script_source(&content, &entry.name)?;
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

fn url_host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default()
}
