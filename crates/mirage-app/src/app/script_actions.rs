//! Override-script management (routing-override-subscriptions.md §4/§7).
//!
//! "保存并应用": save the ordered list → compose candidate → `mihomo -t` →
//! hot reload on success; keep running combination + notice on failure.
//! "刷新": re-download one script's body, keeping position and enabled state.
//! "删除": remove entry + content file, then recompose.

use super::state::Notice;
use super::{AppCore, Internal, error_notice, info_notice};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{DEFAULT_SUBSCRIPTION_UA, EgressPolicy, new_id, now};
use crate::overrides::scripts::{self, ScriptEntry, ScriptId, ScriptUiEntry, ScriptsFile};
use crate::subscriptions::fetch::{Descriptor, download};
use reqwest::Url;

const STAGE: &str = "scripts";
const MAX_SCRIPT_CONTENT: usize = scripts::MAX_SCRIPT_BYTES;

impl AppCore {
    /// "保存并应用": commit the draft list and hot-reload if connected.
    pub(super) fn save_scripts(&mut self, entries: Vec<ScriptUiEntry>) {
        if self.scripts_applying {
            return;
        }
        // Merge ui draft back into the stored entries, preserving download
        // state (sha, last_fetched, last_error) for existing scripts.
        let merged = self.merge_ui_entries(entries);
        let new_file = ScriptsFile { scripts: merged };

        if let Err(e) = scripts::save(&self.layout, &new_file) {
            self.view.notice = Some(error_notice(&e));
            return;
        }
        self.scripts = new_file;
        self.scripts_revision += 1;
        self.refresh_scripts_view();

        // If not connected, done.
        let (Some(running), Some(binary)) = (&self.running, self.binary.clone()) else {
            self.view.notice = Some(info_notice("覆写脚本已保存，下次连接时生效"));
            return;
        };
        let profile_id = running.profile_id.clone();
        let Some(profile) = self.profiles.get(&profile_id).cloned() else {
            self.view.notice = Some(info_notice("覆写脚本已保存"));
            return;
        };
        let Some(rev_id) = profile.active_revision.clone() else {
            self.view.notice = Some(info_notice("覆写脚本已保存（当前配置无活跃版本）"));
            return;
        };
        let layout = self.layout.clone();
        let scripts = self.scripts.scripts.clone();
        let user = self.user_overlay();
        let mixed_port = self.view.mixed_port;
        let tun = self.view.tun_wanted;
        let mode = self.settings.routing_mode;
        let profile_id_clone = profile_id.clone();
        let generation = self.generation;

        self.scripts_applying = true;
        self.view.notice = Some(info_notice("正在校验覆写脚本…"));

        self.spawn(async move {
            use crate::app::pipeline;
            use crate::app::runtime::{CORE_LOG_LEVEL, PLACEHOLDER_CONTROLLER, random_secret};
            use crate::cores::mihomo::compose::ManagedOverlay;
            use crate::subscriptions::revisions;

            let result: AppResult<()> = async {
                let raw = revisions::read_raw(&layout, &profile, &rev_id)?;
                let scripted = pipeline::build_scripted(&layout, &scripts, &raw)?;
                let secret = random_secret()?;
                let overlay = ManagedOverlay {
                    mixed_port,
                    allow_lan: false,
                    controller: PLACEHOLDER_CONTROLLER,
                    secret: &secret,
                    log_level: CORE_LOG_LEVEL,
                    profile_id: &profile_id_clone,
                    mode,
                    tun,
                    user: &user,
                };
                pipeline::prepare(&binary, &layout, &new_id(), &raw, &scripted, &overlay).await?;
                Ok(())
            }
            .await;
            Internal::ScriptsApplied { generation, result }
        });
    }

    pub(super) fn on_scripts_applied(&mut self, generation: u64, result: AppResult<()>) {
        self.scripts_applying = false;
        if generation != self.generation {
            return;
        }
        match result {
            Ok(()) => {
                // sync_user_overlay compares the saved list with the running key and reloads.
                let reloaded = self.sync_user_overlay();
                let msg = if reloaded {
                    "覆写脚本已保存，正在热重载"
                } else {
                    "覆写脚本已保存并应用"
                };
                self.view.notice = Some(info_notice(msg));
            }
            Err(e) => {
                let stage = match e.kind {
                    AppErrorKind::ScriptFailed => "脚本执行",
                    AppErrorKind::ConfigCheckFailed => "内核校验",
                    AppErrorKind::PolicyRejected => "策略应用",
                    _ => "覆写脚本",
                };
                self.view.notice = Some(Notice::error(format!(
                    "覆写脚本{}失败，当前运行原始配置：{}",
                    stage,
                    e.user_message()
                )));
            }
        }
    }

    /// Re-download one script's body.
    pub(super) fn refresh_script(&mut self, id: String) {
        let Some(entry) = self.scripts.scripts.iter().find(|s| s.id == id).cloned() else {
            return;
        };
        if self.scripts_fetching.contains(&id) {
            return;
        }
        self.scripts_fetching.insert(id.clone());
        self.refresh_scripts_view();

        let egress = self.settings.provider_egress;
        let core_port = self.running.as_ref().map(|r| r.mixed_port);
        let layout = self.layout.clone();

        self.spawn(async move {
            let result = download_script(&entry, egress, core_port).await;
            let updated = result.and_then(|content| {
                let sha = scripts::write_content(&layout, &entry.id, &content)?;
                let mut updated = entry.clone();
                updated.content_sha256 = Some(sha);
                updated.last_fetched = Some(now());
                updated.last_error = None;
                Ok(updated)
            });
            Internal::ScriptDownloaded {
                existing_id: Some(id),
                name: entry.name.clone(),
                result: updated,
            }
        });
    }

    pub(super) fn on_script_downloaded(
        &mut self,
        existing_id: Option<ScriptId>,
        name: String,
        result: AppResult<ScriptEntry>,
    ) {
        if let Some(ref id) = existing_id {
            self.scripts_fetching.remove(id);
        }
        match result {
            Ok(entry) => {
                let id = entry.id.clone();
                if let Some(e) = self.scripts.scripts.iter_mut().find(|s| s.id == id) {
                    *e = entry;
                } else {
                    self.scripts.scripts.insert(0, entry);
                }
                if let Err(e) = scripts::save(&self.layout, &self.scripts) {
                    tracing::warn!(error = %e, "script list save failed after download");
                }
                self.scripts_revision += 1;
                self.refresh_scripts_view();
                // Auto-apply after refresh if connected.
                if existing_id.is_some() && self.running.is_some() {
                    let entries = self.scripts_as_ui_entries();
                    self.save_scripts(entries);
                } else {
                    self.view.notice = Some(info_notice(format!("脚本「{name}」已下载")));
                }
            }
            Err(e) => {
                // Record error on the entry without removing it.
                let err_msg = e.user_message();
                if let Some(id) = existing_id.as_ref() {
                    if let Some(entry) = self.scripts.scripts.iter_mut().find(|s| &s.id == id) {
                        entry.last_error = Some(err_msg.clone());
                    }
                    let _ = scripts::save(&self.layout, &self.scripts);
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
        scripts::remove_content(&self.layout, &id);
        self.scripts.scripts.remove(pos);
        if let Err(e) = scripts::save(&self.layout, &self.scripts) {
            self.view.notice = Some(error_notice(&e));
            return;
        }
        self.scripts_revision += 1;
        self.refresh_scripts_view();
        // Recompose if connected.
        if self.running.is_some() {
            let entries = self.scripts_as_ui_entries();
            self.save_scripts(entries);
        } else {
            self.view.notice = Some(info_notice("脚本已删除"));
        }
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
                let rules: Vec<&str> = prepared
                    .composed
                    .yaml
                    .lines()
                    .skip_while(|l| !l.trim_start().starts_with("rules:"))
                    .take(500)
                    .collect();
                Ok(rules.join("\n"))
            }
            .await;
            Internal::FinalRulesReady(result)
        });
    }

    pub(super) fn on_final_rules_ready(&mut self, result: AppResult<String>) {
        match result {
            Ok(text) => {
                let preview = if text.len() > 2000 {
                    format!("{}…（已截断）", &text[..2000])
                } else {
                    text
                };
                self.view.notice = Some(Notice::info(format!("最终规则预览：\n{preview}")));
            }
            Err(e) => {
                self.view.notice = Some(error_notice(&e));
            }
        }
    }

    // -----------------------------------------------------------------------
    // State helpers
    // -----------------------------------------------------------------------

    /// Rebuild `ScriptsView` from `self.scripts` and push to `self.view`.
    pub(super) fn refresh_scripts_view(&mut self) {
        use super::state::ScriptRowState;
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
                let applied = running_key.iter().any(|(id, _)| id == &s.id);
                let status = if !s.enabled {
                    "已停用".into()
                } else if self.scripts_fetching.contains(&s.id) {
                    "正在刷新…".into()
                } else if let Some(err) = &s.last_error {
                    format!("失败：{err}")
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
            saving: self.scripts_applying,
            revision: self.scripts_revision,
        };
    }

    fn merge_ui_entries(&self, ui: Vec<ScriptUiEntry>) -> Vec<ScriptEntry> {
        let old = &self.scripts.scripts;
        let mut merged: Vec<ScriptEntry> = Vec::with_capacity(ui.len());
        for u in ui {
            if let Some(existing) = old.iter().find(|e| e.id == u.id) {
                let mut e = existing.clone();
                e.name = u.name;
                e.enabled = u.enabled;
                e.interval_hours = u.interval_hours;
                merged.push(e);
            } else {
                tracing::warn!(id = %u.id, "UI draft references unknown script; dropped");
            }
        }
        merged
    }

    fn scripts_as_ui_entries(&self) -> Vec<ScriptUiEntry> {
        self.scripts
            .scripts
            .iter()
            .map(|s| ScriptUiEntry {
                id: s.id.clone(),
                name: s.name.clone(),
                enabled: s.enabled,
                interval_hours: s.interval_hours,
            })
            .collect()
    }

    /// Add a new script: download → validate → write content → insert at the
    /// top of the list (enabled).  On success, auto-apply when connected.
    pub(super) fn add_script(&mut self, name: String, url: String, interval_hours: u32) {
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
        let mut entry = ScriptEntry::new(name.clone(), url, interval_hours);
        let egress = self.settings.provider_egress;
        let core_port = self.running.as_ref().map(|r| r.mixed_port);
        let layout = self.layout.clone();

        self.refresh_scripts_view();
        self.spawn(async move {
            let result = download_script(&entry, egress, core_port)
                .await
                .and_then(|content| {
                    let sha = scripts::write_content(&layout, &entry.id, &content)?;
                    entry.content_sha256 = Some(sha);
                    entry.last_fetched = Some(crate::domain::model::now());
                    entry.last_error = None;
                    Ok(entry)
                });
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
