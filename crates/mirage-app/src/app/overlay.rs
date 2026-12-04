//! User overlay (iteration 2 §1): settings layered over the policy output,
//! hot-applied to the running core when they change.
use super::runtime::{self, OverlayOutcome};
use super::state::{Notice, RuntimeStatus};
use super::{AppCore, Internal, info_notice};
use crate::cores::mihomo::compose::UserOverlay;
use crate::domain::error::{AppError, AppErrorKind};
use crate::overrides::scripts;

impl AppCore {
    pub(super) fn user_overlay(&self) -> UserOverlay {
        UserOverlay {
            rules: if self.settings.custom_rules_enabled {
                self.rules.rules.clone()
            } else {
                Vec::new()
            },
            hosts: if self.settings.custom_hosts_enabled {
                self.hosts.entries.clone()
            } else {
                Vec::new()
            },
            ipv6: self.settings.ipv6,
            unified_delay: self.settings.unified_delay,
        }
    }

    /// Re-composes the running revision when the saved overlay differs from
    /// the one the core runs. Waits while a start or reload is in flight;
    /// those paths call back here when they finish. Returns whether a hot
    /// reload started now or will follow the one in flight.
    pub(super) fn sync_user_overlay(&mut self) -> bool {
        let wanted = self.user_overlay();
        let wanted_scripts_key = crate::overrides::scripts::execution_key(&self.scripts);
        let Some(running) = &self.running else {
            // A start in flight composes the saved overlay itself.
            return false;
        };
        if running.user == wanted && running.scripts_key == wanted_scripts_key {
            return false;
        }
        if self.failed_overlay.as_ref() == Some(&(wanted.clone(), wanted_scripts_key.clone())) {
            return false;
        }
        if self.view.runtime != RuntimeStatus::Running {
            return self.view.runtime.is_up();
        }
        let profile_id = running.profile_id.clone();
        let (Some(binary), Some(rev)) = (
            self.binary.clone(),
            self.profiles
                .get(&profile_id)
                .and_then(|p| p.active_revision.clone()),
        ) else {
            return false;
        };
        let Some(req) = self.reload_request(&profile_id, rev) else {
            return false;
        };
        let Some(running) = self.running.as_mut() else {
            return false;
        };
        let previous = std::mem::replace(&mut running.user, req.user.clone());
        let previous_scripts_key =
            std::mem::replace(&mut running.scripts_key, wanted_scripts_key.clone());
        let attempted = req.user.clone();
        // The rules page already ran `-t` on exactly this overlay + scripts (§1.3).
        let checked = self.checked_overlay.take().is_some_and(|c| {
            c.profile_id == profile_id
                && c.revision == req.candidate
                && c.tun == req.tun
                && c.user == attempted
                && c.scripts_key == wanted_scripts_key
        });
        let generation = self.generation;
        self.reset_delay_tests();
        self.suspend_connection_stream();
        self.view.runtime = RuntimeStatus::Reloading;
        tracing::info!(profile = %profile_id, "overlay reload started");
        self.spawn(async move {
            Internal::OverlayApplied {
                generation,
                attempted,
                previous,
                attempted_scripts_key: wanted_scripts_key,
                previous_scripts_key,
                outcome: runtime::reapply(req, binary, checked).await,
            }
        });
        true
    }

    pub(super) fn on_overlay_applied(
        &mut self,
        generation: u64,
        attempted: UserOverlay,
        previous: UserOverlay,
        attempted_scripts_key: Vec<(String, String)>,
        previous_scripts_key: Vec<(String, String)>,
        outcome: OverlayOutcome,
    ) {
        if generation != self.generation {
            // Stopped or restarted meanwhile; the next start uses the saved settings.
            return;
        }
        if self.view.runtime == RuntimeStatus::Reloading {
            self.view.runtime = RuntimeStatus::Running;
        }
        let profile_id = self.running.as_ref().map(|r| r.profile_id.clone());
        let name = profile_id
            .as_deref()
            .map(|id| self.profile_log_name(id))
            .unwrap_or_default();
        // Named after what changed, so a rules page save is not reported as settings.
        let scripts_changed = attempted_scripts_key != previous_scripts_key;
        let label = changed_label(&attempted, &previous, scripts_changed);
        let (reason, restart) = match outcome {
            OverlayOutcome::Applied => {
                self.finish_applied_overlay(profile_id.as_deref(), &name, &label, &attempted);
                return;
            }
            OverlayOutcome::Rejected(error) => (
                self.overlay_rejection_reason(
                    profile_id.as_deref(),
                    &attempted_scripts_key,
                    &error,
                ),
                false,
            ),
            OverlayOutcome::RolledBack(reason) => (format!("热重载失败：{reason}"), false),
            OverlayOutcome::NeedsRestart(reason) => (format!("热重载失败：{reason}"), true),
        };
        let restored = self.restore_failed_overlay(
            attempted,
            previous,
            attempted_scripts_key,
            previous_scripts_key,
        );
        self.report_overlay_failure(&name, &label, &reason, restored, restart);
    }

    fn finish_applied_overlay(
        &mut self,
        profile_id: Option<&str>,
        name: &str,
        label: &str,
        attempted: &UserOverlay,
    ) {
        tracing::info!("overlay reload applied");
        if let Some(id) = profile_id {
            self.clear_script_errors(id);
        }
        self.record_operation(
            &format!("应用{label}"),
            name,
            "手动",
            "成功",
            &format!("已热重载 · {}", attempted.describe()),
        );
        self.failed_overlay = None;
        self.view.notice = Some(info_notice(format!("{label}已热重载生效")));
        self.finish_overlay_reload();
    }

    fn overlay_rejection_reason(
        &mut self,
        profile_id: Option<&str>,
        attempted_scripts_key: &[(String, String)],
        error: &AppError,
    ) -> String {
        if scripts::execution_key(&self.scripts) == attempted_scripts_key
            && let Some(id) = profile_id
        {
            self.record_script_error(id, error);
        }
        let stage = match error.kind {
            AppErrorKind::ScriptFailed => "脚本合成失败",
            AppErrorKind::ConfigCheckFailed => "内核校验未通过",
            _ => "配置准备失败",
        };
        format!("{stage}：{}", error.user_message())
    }

    fn restore_failed_overlay(
        &mut self,
        attempted: UserOverlay,
        previous: UserOverlay,
        attempted_scripts_key: Vec<(String, String)>,
        previous_scripts_key: Vec<(String, String)>,
    ) -> bool {
        if let Some(running) = self.running.as_mut() {
            running.user = previous.clone();
            running.scripts_key = previous_scripts_key.clone();
        }
        self.restore_overlay_settings(&attempted, &previous);
        let restored = self.user_overlay() == previous
            && scripts::execution_key(&self.scripts) == previous_scripts_key;
        if !restored {
            // A newer save meanwhile is tried by `finish_overlay_reload`.
            self.failed_overlay = Some((attempted, attempted_scripts_key));
        }
        self.refresh_scripts_view();
        restored
    }

    fn restore_overlay_settings(&mut self, attempted: &UserOverlay, previous: &UserOverlay) {
        // Restore the settings this attempt changed unless the user already
        // changed them again. Saved override files stay; the core keeps
        // running without them.
        let settings_changed =
            (attempted.ipv6, attempted.unified_delay) != (previous.ipv6, previous.unified_delay);
        if settings_changed
            && self.settings.ipv6 == attempted.ipv6
            && self.settings.unified_delay == attempted.unified_delay
        {
            self.settings.ipv6 = previous.ipv6;
            self.settings.unified_delay = previous.unified_delay;
            if let Err(e) = self.save_settings_file() {
                tracing::warn!(error = %e, "overlay settings not restored");
            }
            self.refresh_settings_view();
            self.view.settings.revision += 1;
        }
    }

    fn report_overlay_failure(
        &mut self,
        name: &str,
        label: &str,
        reason: &str,
        restored: bool,
        restart: bool,
    ) {
        let tail = match (restored, restart) {
            (true, false) => "已恢复原设置，仍运行上一次成功的配置",
            (true, true) => "已恢复原设置，正在重启内核",
            (false, false) => "仍运行上一次成功的配置，请检查后重新保存",
            (false, true) => "已保存的 Hosts、规则或脚本未生效，正在重启内核",
        };
        self.record_operation(
            &format!("应用{label}"),
            name,
            "手动",
            "失败",
            &format!("{reason}；{tail}"),
        );
        self.view.notice = Some(Notice::error(format!("{reason}；{tail}")));
        if restart && let Some(running) = self.running.take() {
            self.view.groups.clear();
            self.start_after(Some(running));
            return;
        }
        self.finish_overlay_reload();
    }

    /// Iteration 2 §1.3: a failed check or start may come from the user's
    /// rules or hosts; point the user at the rules page.
    pub(super) fn overlay_hint(&self) -> &'static str {
        let user = self.user_overlay();
        if user.rules.is_empty() && user.hosts.is_empty() {
            ""
        } else {
            "；可能由附加规则或 Hosts 导致，可在“规则”页停用后重试"
        }
    }

    fn finish_overlay_reload(&mut self) {
        if self.running.is_some() {
            self.restart_live_streams();
            self.refresh_groups();
        }
        self.commit_queued_revision();
    }
}

/// "设置" (IPv6 / unified delay), "附加规则", "Hosts", joined by what differs.
fn changed_label(attempted: &UserOverlay, previous: &UserOverlay, scripts_changed: bool) -> String {
    let mut parts = Vec::new();
    if (attempted.ipv6, attempted.unified_delay) != (previous.ipv6, previous.unified_delay) {
        parts.push("设置");
    }
    if attempted.rules != previous.rules {
        parts.push("附加规则");
    }
    if attempted.hosts != previous.hosts {
        parts.push("Hosts");
    }
    if scripts_changed {
        parts.push("覆写脚本");
    }
    if parts.is_empty() {
        parts.push("设置");
    }
    parts.join("、")
}
