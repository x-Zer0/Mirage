//! Local imports, profile selection/removal and profile list refresh.
use super::{AppCore, Internal, error_notice, info_notice, pipeline, profile_view::profile_view};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{Profile, ProfileId, SubscriptionSource, now};
use crate::subscriptions::revisions;

const STAGE: &str = "app.handlers";

impl AppCore {
    pub(super) fn pick_and_import(&mut self) {
        let tx = self.internal_tx.clone();
        let layout = self.layout.clone();
        let Some(binary) = self.require_binary() else {
            return;
        };
        let port = self.view.mixed_port;
        self.view.busy_tasks.insert("正在导入配置…".into());
        tokio::spawn(async move {
            let picked = rfd::AsyncFileDialog::new()
                .set_title("导入 Mihomo 配置")
                .add_filter("YAML 配置", &["yaml", "yml"])
                .add_filter("所有文件", &["*"])
                .pick_file()
                .await;
            let object = picked
                .as_ref()
                .and_then(|f| f.path().file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let result = match picked {
                Some(file) => pipeline::import_local(&binary, &layout, file.path(), port).await,
                None => Err(AppError::new(AppErrorKind::Cancelled, STAGE, "")),
            };
            let _ = tx.send(Internal::Imported(object, result));
        });
    }

    pub(super) fn import(&mut self, path: std::path::PathBuf) {
        let Some(binary) = self.require_binary() else {
            return;
        };
        let layout = self.layout.clone();
        let port = self.view.mixed_port;
        self.view.busy_tasks.insert("正在导入配置…".into());
        self.spawn(async move {
            Internal::Imported(
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                pipeline::import_local(&binary, &layout, &path, port).await,
            )
        });
    }

    pub(super) fn on_imported(
        &mut self,
        object: String,
        result: Result<pipeline::ImportOutcome, AppError>,
    ) {
        self.view.busy_tasks.clear();
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(e) if e.kind == AppErrorKind::Cancelled => return,
            Err(e) => {
                self.record_operation(
                    "导入配置",
                    &object,
                    "手动 · 本地文件",
                    "失败",
                    &e.user_message(),
                );
                self.view.notice = Some(error_notice(&e));
                return;
            }
        };
        let profile = Profile {
            id: outcome.profile_id.clone(),
            name: outcome.name.clone(),
            source: SubscriptionSource::LocalFile {
                original_name: outcome.name.clone(),
                imported_at: now(),
            },
            active_revision: Some(outcome.revision.id.clone()),
            last_good_revision: Some(outcome.revision.id.clone()),
            updated_at: now(),
            // Local files are never fetched; the interval only matters for URLs.
            update_policy: Default::default(),
            usage: None,
            last_fetch: None,
        };
        let stored =
            revisions::store_raw(&self.layout, &profile, &outcome.revision.id, &outcome.raw)
                .and_then(|()| {
                    revisions::upsert(&self.layout, &profile, outcome.revision.clone(), None)
                });
        if let Err(e) = stored {
            self.record_operation(
                "导入配置",
                &outcome.name,
                "手动 · 本地文件",
                "失败",
                &e.user_message(),
            );
            self.view.notice = Some(error_notice(&e));
            return;
        }
        self.profiles.add(profile);
        if let Err(e) = self.profiles.save(&self.layout) {
            self.record_operation(
                "导入配置",
                &outcome.name,
                "手动 · 本地文件",
                "失败",
                &e.user_message(),
            );
            self.view.notice = Some(error_notice(&e));
            return;
        }
        self.record_operation(
            "导入配置",
            &outcome.name,
            "手动 · 本地文件",
            "成功",
            &format!(
                "导入 {} 个节点；{}",
                outcome.revision.summary.proxies,
                outcome.revision.policy_notes.join("；")
            ),
        );
        self.view.policy_notes = outcome.revision.policy_notes.clone();
        self.view.check_lines = outcome.check_lines;
        let s = outcome.revision.summary;
        self.view.notice = Some(info_notice(format!(
            "已导入“{}”：{} 个节点，{} 个组，{} 条规则",
            outcome.name, s.proxies, s.groups, s.rules
        )));
        self.refresh_profiles_view();
    }

    pub(super) fn remove_profile(&mut self, id: &str) {
        if !self.view.login_busy && self.profiles.get(id).is_some() {
            self.queued_profile_removals.insert(id.to_owned());
        }
    }

    pub(super) fn resume_profile_removals(&mut self) {
        use super::state::RuntimeStatus;
        if self.queued_profile_removals.is_empty() || self.view.login_busy {
            return;
        }
        let selected_queued = self
            .profiles
            .selected_id()
            .is_some_and(|id| self.queued_profile_removals.contains(id));
        let active_queued = self
            .running
            .as_ref()
            .is_some_and(|r| self.queued_profile_removals.contains(&r.profile_id));
        if active_queued
            || (selected_queued
                && matches!(
                    self.view.runtime,
                    RuntimeStatus::Starting | RuntimeStatus::Restarting
                ))
        {
            if self.after_proxy_restore != super::supervise::AfterProxyRestore::Disconnect {
                self.disconnect();
            }
            return;
        }
        if self.start_in_flight
            || self.view.runtime == RuntimeStatus::Stopping
            || self.after_proxy_restore == super::supervise::AfterProxyRestore::Disconnect
        {
            return;
        }
        if self.running.is_none()
            && self
                .queued_profile_removals
                .iter()
                .any(|id| crate::storage::journal::tun_may_own(&self.layout, id))
        {
            self.view.runtime = RuntimeStatus::Stopping;
            self.view_dirty = true;
            let layout = self.layout.clone();
            self.spawn(async move {
                Internal::RemovalCleanup(super::recovery::cleanup_tun(&layout).await)
            });
            return;
        }
        for id in std::mem::take(&mut self.queued_profile_removals) {
            self.commit_profile_removal(&id);
        }
    }

    pub(super) fn on_removal_cleanup(&mut self, result: AppResult<()>) {
        self.view.runtime = super::state::RuntimeStatus::Stopped;
        self.view_dirty = true;
        if let Err(e) = result {
            self.queued_profile_removals
                .retain(|id| !crate::storage::journal::tun_may_own(&self.layout, id));
            self.record_operation("删除配置", "", "手动", "未完成", &e.user_message());
            self.view.notice = Some(error_notice(
                &e.append("；未能确认 TUN 清理完成，已保留配置"),
            ));
        }
    }

    fn commit_profile_removal(&mut self, id: &str) {
        let Some(profile) = self.profiles.get(id).cloned() else {
            return;
        };
        if let Err(e) = self.profiles.commit_removal(&self.layout, id) {
            self.record_operation("删除配置", &profile.name, "手动", "失败", &e.user_message());
            self.view.notice = Some(error_notice(&e));
            return;
        }
        self.script_checks.remove(id);
        self.rejected_revisions.remove(id);
        self.finish_update_log(id, "失败", "配置已删除，更新已取消");
        if self
            .queued_reload
            .as_ref()
            .is_some_and(|(queued, _)| queued == id)
        {
            self.queued_reload = None;
        }
        self.record_operation(
            "删除配置",
            &profile.name,
            "手动",
            "成功",
            "配置已从列表删除",
        );
        self.retry_profile_removals();
        self.refresh_profiles_view();
    }

    pub(super) fn retry_profile_removals(&mut self) {
        for (id, source) in self.profiles.pending_removals().clone() {
            // A downloading worker can still create revision files until on_updated.
            if self.updating.contains(&id) {
                continue;
            }
            if let Err(e) = self.clean_removed_profile(&id, &source) {
                tracing::warn!(profile = %id, error = %e, "profile cleanup pending");
            }
        }
    }

    fn clean_removed_profile(
        &mut self,
        id: &ProfileId,
        source: &SubscriptionSource,
    ) -> AppResult<()> {
        if self.profiles.get(id).is_some() || uuid::Uuid::parse_str(id).is_err() {
            return Err(AppError::internal(STAGE, "待清理配置 ID 无效"));
        }
        match source {
            SubscriptionSource::LocalFile { .. } => {}
            SubscriptionSource::RemoteUrl { url_secret, .. } => self.secrets.delete(url_secret)?,
            SubscriptionSource::ProviderAccount { account_id, .. } => {
                self.remove_account(account_id)?
            }
        }
        match std::fs::remove_dir_all(self.layout.profile_dir(id)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(AppError::storage(STAGE, e)),
        }
        self.profiles.finish_removal(&self.layout, id)
    }

    pub(super) fn refresh_profiles_view(&mut self) {
        self.refresh_scripts_view();
        self.view_dirty = true;
        let selected = self.profiles.selected_id().cloned().unwrap_or_default();
        self.view.selected_profile = selected.clone();
        self.view.profiles = self
            .profiles
            .all()
            .iter()
            .map(|p| profile_view(&self.layout, p, &selected, self.updating.contains(&p.id)))
            .collect();
    }
}
