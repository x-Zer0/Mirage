//! Process-local validation of the saved script combination for each profile.
use super::runtime::ReloadRequest;
use super::state::{Notice, RuntimeStatus};
use super::{AppCore, Internal, pipeline};
use crate::cores::mihomo::compose::UserOverlay;
use crate::domain::error::{AppError, AppResult};
use crate::domain::model::{ProfileId, RevisionId, RoutingMode};
use crate::overrides::scripts;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct ScriptCheck {
    pub profile_id: ProfileId,
    pub revision: Option<RevisionId>,
    pub scripts_key: Vec<(String, String)>,
    pub user: UserOverlay,
    pub mode: Option<RoutingMode>,
    pub tun: bool,
    pub mixed_port: u16,
    pub allow_lan: bool,
}

pub(super) struct ScriptCheckResult {
    checked: ScriptCheck,
    error: Option<AppError>,
}

impl AppCore {
    pub(super) fn script_check(&self, profile_id: &str) -> ScriptCheck {
        ScriptCheck {
            profile_id: profile_id.to_owned(),
            revision: self
                .profiles
                .get(profile_id)
                .and_then(|p| p.active_revision.clone()),
            scripts_key: scripts::execution_key(&self.scripts),
            user: self.user_overlay(),
            mode: self.settings.routing_mode,
            tun: self.view.tun_wanted,
            mixed_port: self.view.mixed_port,
            allow_lan: self.settings.allow_lan,
        }
    }

    pub(super) fn check_saved_scripts_offline(&mut self, candidate: Option<RevisionId>) -> bool {
        self.offline_check_request += 1;
        self.offline_candidate_check = None;
        let Some(mut check) = self.overlay_check(self.user_overlay()) else {
            return false;
        };
        let checked = self.script_check(&check.profile.id);
        if let Some(revision) = &candidate {
            check.revision.clone_from(revision);
            self.offline_candidate_check = Some(checked.profile_id.clone());
        } else {
            self.script_checks.remove(&checked.profile_id);
        }
        let request = self.offline_check_request;
        self.spawn(async move {
            let result = pipeline::check_overlay(&check).await.map(|_| ());
            Internal::ScriptsChecked(request, checked, candidate, result)
        });
        true
    }

    pub(super) fn reload_script_check(&self, req: &ReloadRequest) -> ScriptCheck {
        let mut checked = self.script_check(&req.profile.id);
        checked.revision = Some(req.candidate.clone());
        checked.mixed_port = req.mixed_port;
        checked.allow_lan = req.allow_lan;
        checked.tun = req.tun;
        checked
    }

    pub(super) fn on_scripts_checked(
        &mut self,
        request: u64,
        mut checked: ScriptCheck,
        candidate: Option<RevisionId>,
        result: AppResult<()>,
    ) {
        if request != self.offline_check_request {
            return;
        }
        if self.offline_candidate_check.take().is_some() {
            self.refresh_scripts_view();
        }
        if self.profiles.selected_id() != Some(&checked.profile_id)
            || self.running.is_some()
            || matches!(
                self.view.runtime,
                RuntimeStatus::Starting | RuntimeStatus::Restarting
            )
            || self.script_check(&checked.profile_id) != checked
        {
            return;
        }
        if let Some(revision) = candidate {
            let Some((id, reason)) = self.rejected_revisions.get_mut(&checked.profile_id) else {
                return;
            };
            if *id != revision || self.update_operations.contains_key(&checked.profile_id) {
                return;
            }
            if let Err(error) = result {
                *reason = error.user_message();
                self.view.notice = Some(Notice::error(format!(
                    "候选版本 {revision} 校验失败：{reason}"
                )));
                self.refresh_scripts_view();
                return;
            }
            checked.revision = Some(revision.clone());
            self.begin_update_log(&checked.profile_id, true);
            self.commit_candidate(&checked.profile_id, revision, true);
            self.refresh_profiles_view();
        }
        self.finish_script_check(&checked, result.as_ref().err());
        if let Err(error) = result {
            let name = self.profile_log_name(&checked.profile_id);
            self.view.notice = Some(Notice::error(format!(
                "配置「{name}」脚本组合校验失败：{}",
                error.user_message()
            )));
        }
    }

    pub(super) fn finish_script_check(&mut self, checked: &ScriptCheck, error: Option<&AppError>) {
        if self.script_check(&checked.profile_id) == *checked {
            self.script_checks.insert(
                checked.profile_id.clone(),
                ScriptCheckResult {
                    checked: checked.clone(),
                    error: error.cloned(),
                },
            );
        }
        self.refresh_scripts_view();
    }

    pub(super) fn record_running_script_error(&mut self, checked: &ScriptCheck, error: AppError) {
        if self.script_check(&checked.profile_id) == *checked {
            self.running_script_error = Some((checked.clone(), error));
        }
    }

    pub(super) fn script_combination_status(
        &self,
        checked: &ScriptCheck,
    ) -> (&'static str, Option<&AppError>) {
        let result = self
            .script_checks
            .get(&checked.profile_id)
            .filter(|r| r.checked == *checked);
        let error = self
            .running_script_error
            .as_ref()
            .filter(|(context, _)| context == checked && self.view.runtime.is_up())
            .map(|(_, error)| error)
            .or_else(|| result.and_then(|r| r.error.as_ref()));
        let status = match (&self.view.runtime, &self.running) {
            (RuntimeStatus::Running | RuntimeStatus::Reloading, Some(running))
                if running.profile_id == checked.profile_id
                    && Some(&running.revision) == checked.revision.as_ref()
                    && running.scripts_key == checked.scripts_key
                    && running.user == checked.user =>
            {
                "已应用"
            }
            (RuntimeStatus::Running | RuntimeStatus::Reloading, Some(_)) => "仍运行上次组合",
            (RuntimeStatus::Starting | RuntimeStatus::Restarting, _) => "正在连接",
            _ if error.is_some() => "校验失败",
            _ if result.is_some() => "已校验，待连接",
            _ => "待校验",
        };
        (status, error)
    }
}
