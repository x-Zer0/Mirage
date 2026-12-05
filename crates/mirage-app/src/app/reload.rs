//! Revision commits, serialized hot reload and last-good rollback.
use super::runtime::ReloadOutcome;
use super::script_status::ScriptCheck;
use super::state::{Notice, RuntimeStatus};
use super::{AppCore, Internal, info_notice, runtime, updates::profile_time};
use crate::cores::mihomo::compose::UserOverlay;
use crate::domain::error::AppError;
use crate::domain::model::{FetchRecord, ProfileId, RevisionId, Validity, now};
use crate::subscriptions::revisions;

impl AppCore {
    pub(super) fn retry_rejected_revision(&mut self) -> bool {
        let Some(profile_id) = self.profiles.selected_id().cloned() else {
            return false;
        };
        let Some((revision, _)) = self.rejected_revisions.get(&profile_id) else {
            return false;
        };
        let revision = revision.clone();
        if self.update_operations.contains_key(&profile_id) {
            return true;
        }
        let text = format!("正在重新校验候选版本 {revision}");
        if self.view.runtime == RuntimeStatus::Running
            && self
                .running
                .as_ref()
                .is_some_and(|r| r.profile_id == profile_id)
        {
            self.begin_update_log(&profile_id, true);
            self.commit_candidate(&profile_id, revision, true);
        } else if self.running.is_some() || !self.check_saved_scripts_offline(Some(revision)) {
            self.view.notice = Some(info_notice("当前无法校验此配置"));
            return true;
        }
        self.view.notice = Some(info_notice(text));
        self.refresh_scripts_view();
        true
    }

    /// §8 step 7: a profile that is not running just switches its active
    /// revision; the running one goes through a hot reload first.
    pub(super) fn commit_candidate(
        &mut self,
        profile_id: &ProfileId,
        rev: RevisionId,
        manual: bool,
    ) {
        if self
            .rejected_revisions
            .get(profile_id)
            .is_some_and(|(id, _)| id != &rev)
        {
            self.rejected_revisions.remove(profile_id);
        }
        let starting = matches!(
            self.view.runtime,
            RuntimeStatus::Starting | RuntimeStatus::Restarting
        ) && self.profiles.selected_id() == Some(profile_id);
        let running_this = self
            .running
            .as_ref()
            .is_some_and(|r| &r.profile_id == profile_id);
        if starting || (running_this && self.view.runtime == RuntimeStatus::Reloading) {
            if let Some((previous, _)) = self.queued_reload.replace((profile_id.clone(), rev))
                && &previous != profile_id
            {
                self.finish_update_log(&previous, "失败", "配置已切换，等待应用的更新已中断");
            }
            return;
        }
        if running_this && self.view.runtime.is_up() {
            self.begin_reload(profile_id, rev);
            return;
        }
        let saved = self.mark_good(profile_id, &rev);
        self.complete_revision_log(profile_id, &rev, saved, "新版本已保存，下次连接使用");
        if manual && let Some(p) = self.profiles.get(profile_id) {
            self.view.notice = Some(info_notice(format!("\"{}\" 已更新", p.name)));
        }
    }

    /// Reload of the running core with the current settings' user overlay.
    pub(super) fn reload_request(
        &self,
        profile_id: &ProfileId,
        candidate: RevisionId,
    ) -> Option<runtime::ReloadRequest> {
        let (Some(running), Some(profile)) = (&self.running, self.profiles.get(profile_id)) else {
            return None;
        };
        Some(runtime::ReloadRequest {
            layout: self.layout.clone(),
            binary: self.binary.clone()?,
            profile: profile.clone(),
            controller: running.controller.clone(),
            controller_addr: running.controller_addr,
            secret: running.secret.clone(),
            mixed_port: running.mixed_port,
            allow_lan: running.allow_lan,
            mode: self.settings.routing_mode,
            candidate,
            tun: running.process.service().is_some(),
            user: self.user_overlay(),
            service: running.process.service(),
            scripts: self.scripts.scripts.clone(),
        })
    }

    fn begin_reload(&mut self, profile_id: &ProfileId, candidate: RevisionId) {
        let Some(req) = self.reload_request(profile_id, candidate.clone()) else {
            return;
        };
        let generation = self.generation;
        let checked = self.reload_script_check(&req);
        let profile_id = profile_id.clone();
        let Some(operation_id) = self.update_operations.get(&profile_id).cloned() else {
            return;
        };
        self.reset_delay_tests();
        self.suspend_connection_stream();
        self.view.runtime = RuntimeStatus::Reloading;
        tracing::info!(profile = %profile_id, "hot reload started");
        self.spawn(async move {
            let outcome = runtime::reload(req).await;
            Internal::Reloaded {
                generation,
                operation_id,
                profile_id,
                revision: candidate,
                checked,
                outcome,
            }
        });
    }

    pub(super) fn on_reloaded(
        &mut self,
        generation: u64,
        operation_id: String,
        profile_id: ProfileId,
        revision: RevisionId,
        checked: ScriptCheck,
        outcome: ReloadOutcome,
    ) {
        if self.update_operations.get(&profile_id) != Some(&operation_id) {
            return;
        }
        if generation != self.generation || self.view.runtime != RuntimeStatus::Reloading {
            self.finish_update_log(&profile_id, "失败", "连接已变化，本次更新未提交");
            return;
        }
        self.view.runtime = RuntimeStatus::Running;
        let name = self
            .profiles
            .get(&profile_id)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        match outcome {
            ReloadOutcome::Applied {
                user,
                skipped_overlay,
            } => {
                self.finish_reloaded_revision(
                    &profile_id,
                    &revision,
                    &name,
                    user,
                    checked,
                    skipped_overlay,
                );
            }
            ReloadOutcome::Rejected(error) => {
                self.reject_reloaded_revision(&profile_id, &revision, &name, &error);
            }
            ReloadOutcome::RolledBack(reason) => {
                self.record_revision_rollback(
                    &profile_id,
                    revision,
                    &checked,
                    reason,
                    "已回退到原版本",
                );
            }
            ReloadOutcome::NeedsRestart {
                reason,
                previous_yaml,
            } => {
                self.record_revision_rollback(
                    &profile_id,
                    revision,
                    &checked,
                    reason,
                    "正在使用原版本重启",
                );
                self.restart_previous_yaml(previous_yaml);
                self.save_profiles();
                self.refresh_profiles_view();
                return;
            }
        }
        if self.running.is_some() {
            self.restart_live_streams();
            self.refresh_groups();
        }
        self.save_profiles();
        self.refresh_profiles_view();
        self.commit_queued_revision();
    }

    fn finish_reloaded_revision(
        &mut self,
        profile_id: &ProfileId,
        revision: &RevisionId,
        name: &str,
        user: UserOverlay,
        checked: ScriptCheck,
        without_overlay: Option<String>,
    ) {
        if let Some(running) = self.running.as_mut() {
            running.revision.clone_from(revision);
            running.scripts_key.clone_from(&checked.scripts_key);
            if without_overlay.is_some() {
                running.user = UserOverlay::default();
                self.failed_overlay = Some((user, checked.scripts_key.clone()));
            } else {
                running.user = user;
                self.failed_overlay = None;
            }
        }
        let saved = self.mark_good(profile_id, revision);
        self.running_script_error = None;
        let Some(reason) = without_overlay else {
            self.finish_script_check(&checked, None);
            tracing::info!(profile = %profile_id, "hot reload applied");
            self.complete_revision_log(profile_id, revision, saved, "新配置已应用");
            self.view.notice = Some(info_notice(format!(
                "\"{name}\" 已更新并热重载，节点选择已恢复"
            )));
            return;
        };
        tracing::warn!(profile = %profile_id, %reason, "hot reload applied without overlay");
        self.complete_revision_log(
            profile_id,
            revision,
            saved,
            "新配置已应用，附加规则 / Hosts / IPv6 设置未生效",
        );
        self.view.notice = Some(Notice::error(format!(
            "\"{name}\" 已更新，但与附加规则 / Hosts / IPv6 设置一起应用失败，当前不带这些设置运行，请在“规则”或“设置”页检查后重新保存：{reason}"
        )));
    }

    fn reject_reloaded_revision(
        &mut self,
        profile_id: &ProfileId,
        revision: &RevisionId,
        name: &str,
        error: &AppError,
    ) {
        let reason = error.user_message();
        self.rejected_revisions
            .insert(profile_id.clone(), (revision.clone(), reason.clone()));
        let text = format!("候选版本 {revision} 未应用，仍运行上一次成功的配置：{reason}");
        self.finish_update_log(profile_id, "失败", &text);
        self.view.notice = Some(
            Notice::error(format!("\"{name}\" {text}"))
                .with_stage(super::state::stage_label(error.stage)),
        );
    }

    fn record_revision_rollback(
        &mut self,
        profile_id: &ProfileId,
        revision: RevisionId,
        checked: &ScriptCheck,
        reason: String,
        recovery: &str,
    ) {
        let summary = format!("候选版本 {revision} 应用失败，{recovery}：{reason}");
        self.finish_update_log(profile_id, "失败", &summary);
        let name = self.profile_log_name(profile_id);
        self.view.notice = Some(Notice::error(format!("「{name}」{summary}")));
        if checked.scripts_key.is_empty() {
            self.rejected_revisions.remove(profile_id);
            self.mark_invalid(profile_id, &revision, &reason);
        } else {
            self.rejected_revisions
                .insert(profile_id.clone(), (revision, reason));
        }
    }

    pub(super) fn commit_queued_revision(&mut self) {
        if let Some((id, rev)) = self.queued_reload.take() {
            self.commit_candidate(&id, rev, false);
        }
        self.sync_user_overlay();
        self.sync_routing_mode();
    }

    pub(super) fn cancel_queued_revision(&mut self) {
        if let Some((id, _)) = self.queued_reload.take() {
            self.finish_update_log(&id, "失败", "连接已停止，等待应用的更新已中断");
        }
    }

    /// Applied (or not running): becomes active and last_good (§8 step 8).
    fn mark_good(&mut self, profile_id: &ProfileId, rev: &RevisionId) -> bool {
        self.rejected_revisions.remove(profile_id);
        let Some(profile) = self.profiles.get_mut(profile_id) else {
            return false;
        };
        profile.active_revision = Some(rev.clone());
        profile.last_good_revision = Some(rev.clone());
        profile.updated_at = now();
        let profile = profile.clone();
        let saved = self.save_profiles();
        // Re-prune now that the pinned revisions changed.
        if let Ok(Some(r)) = revisions::find(&self.layout, &profile, rev)
            && let Err(e) = revisions::upsert(&self.layout, &profile, r, None)
        {
            tracing::warn!(error = %e, "revision prune failed");
        }
        saved
    }

    fn complete_revision_log(&mut self, id: &str, rev: &str, saved: bool, text: &str) {
        let summary = self
            .profiles
            .get(id)
            .and_then(|p| {
                revisions::find(&self.layout, p, &rev.to_owned())
                    .ok()
                    .flatten()
            })
            .map(|r| {
                format!(
                    "{} 个节点 · {} 个组 · {} 条规则 · {text}{}",
                    r.summary.proxies,
                    r.summary.groups,
                    r.summary.rules,
                    if r.policy_notes.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", r.policy_notes.join("；"))
                    }
                )
            })
            .unwrap_or_else(|| text.into());
        self.finish_update_log(
            id,
            if saved { "成功" } else { "失败" },
            if saved {
                &summary
            } else {
                "配置保存失败"
            },
        );
    }
    fn mark_invalid(&mut self, profile_id: &ProfileId, rev: &RevisionId, reason: &str) {
        let Some(profile) = self.profiles.get_mut(profile_id) else {
            return;
        };
        profile.last_fetch = Some(FetchRecord {
            at: now(),
            error: Some(format!(
                "新版本应用失败（仍使用 {} 的版本）：{reason}",
                profile_time(profile.updated_at)
            )),
        });
        let profile = profile.clone();
        match revisions::find(&self.layout, &profile, rev) {
            Ok(Some(mut r)) => {
                r.validity = Validity::Invalid(reason.to_owned());
                if let Err(e) = revisions::upsert(&self.layout, &profile, r, None) {
                    tracing::warn!(error = %e, "revision not marked invalid");
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(error = %e, "revision lookup failed"),
        }
    }
}
