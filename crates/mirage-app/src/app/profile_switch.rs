//! Check the complete target configuration before committing a profile switch.
use super::state::{Notice, RuntimeStatus, stage_label};
use super::{AppCore, Internal, error_notice, info_notice, pipeline, runtime};
use crate::cores::mihomo::binary::CoreBinary;
use crate::cores::mihomo::compose::{ManagedOverlay, UserOverlay};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{Profile, ProfileId, RevisionId, RoutingMode, new_id};
use crate::overrides::scripts::{self, ScriptEntry};
use crate::storage::layout::Layout;
use crate::subscriptions::revisions;

const STAGE: &str = "app.profile_switch";

#[derive(Clone, PartialEq, Eq)]
struct SwitchInputs {
    profile_id: ProfileId,
    revision: RevisionId,
    selected: Option<ProfileId>,
    generation: u64,
    scripts_key: Vec<(String, String)>,
    user: UserOverlay,
    mode: Option<RoutingMode>,
    tun: bool,
    mixed_port: u16,
    allow_lan: bool,
}

#[derive(Clone)]
pub(super) struct PendingSwitch {
    token: u64,
    inputs: SwitchInputs,
    ready: bool,
    connect_after: bool,
}

impl AppCore {
    pub(super) fn select_profile(&mut self, id: &str) {
        let connect_after = self.running.is_some()
            || matches!(
                self.view.runtime,
                RuntimeStatus::Starting | RuntimeStatus::Restarting
            );
        self.begin_profile_switch(id, connect_after);
    }

    fn begin_profile_switch(&mut self, id: &str, connect_after: bool) {
        self.profile_switch_request += 1;
        self.profile_switch = None;
        if self.profiles.selected_id().map(String::as_str) == Some(id) {
            return;
        }
        let Some(inputs) = self.profile_switch_inputs(id) else {
            let error = AppError::new(AppErrorKind::NotAConfig, STAGE, "目标配置没有可用版本");
            self.reject_profile_switch(id, error);
            return;
        };
        let Some(binary) = self.require_binary() else {
            return;
        };
        let Some(profile) = self.profiles.get(id).cloned() else {
            return;
        };
        let layout = self.layout.clone();
        let scripts = self.scripts.scripts.clone();
        let token = self.profile_switch_request;
        self.profile_switch = Some(PendingSwitch {
            token,
            inputs: inputs.clone(),
            ready: false,
            connect_after,
        });
        self.view.notice = Some(info_notice(format!(
            "正在校验配置「{}」及覆写脚本…",
            profile.name
        )));
        self.spawn(async move {
            Internal::ProfileSwitchChecked {
                token,
                result: check_switch(binary, layout, profile, scripts, inputs).await,
            }
        });
    }

    pub(super) fn on_profile_switch_checked(&mut self, token: u64, result: AppResult<()>) {
        let Some(pending) = self
            .profile_switch
            .as_ref()
            .filter(|p| p.token == token)
            .cloned()
        else {
            return;
        };
        if !self.profile_switch_is_current(&pending.inputs) {
            return;
        }
        match result {
            Ok(()) => {
                if let Some(pending) = self.profile_switch.as_mut() {
                    pending.ready = true;
                }
                self.resume_profile_switch();
            }
            Err(error) => {
                self.profile_switch = None;
                self.reject_profile_switch(&pending.inputs.profile_id, error);
            }
        }
    }

    /// Lifecycle completions resume a checked switch after the old start or
    /// reload finishes, so no old worker can write a config during the switch.
    pub(super) fn resume_profile_switch(&mut self) {
        if self.view.service_busy
            || matches!(
                self.view.runtime,
                RuntimeStatus::Starting
                    | RuntimeStatus::Restarting
                    | RuntimeStatus::Reloading
                    | RuntimeStatus::Stopping
            )
        {
            return;
        }
        let Some(pending) = self.profile_switch.as_ref().filter(|p| p.ready).cloned() else {
            return;
        };
        if !self.profile_switch_is_current(&pending.inputs) {
            return;
        }
        self.profile_switch = None;
        self.commit_profile_switch(&pending.inputs.profile_id, pending.connect_after);
    }

    fn profile_switch_inputs(&self, id: &str) -> Option<SwitchInputs> {
        Some(SwitchInputs {
            profile_id: id.to_owned(),
            revision: self.profiles.get(id)?.active_revision.clone()?,
            selected: self.profiles.selected_id().cloned(),
            generation: self.generation,
            scripts_key: scripts::execution_key(&self.scripts),
            user: self.user_overlay(),
            mode: self.settings.routing_mode,
            tun: self.view.tun_wanted,
            mixed_port: self.view.mixed_port,
            allow_lan: self.settings.allow_lan,
        })
    }

    fn profile_switch_is_current(&mut self, inputs: &SwitchInputs) -> bool {
        if inputs.generation != self.generation
            || inputs.selected != self.profiles.selected_id().cloned()
        {
            self.profile_switch = None;
            return false;
        }
        match self.profile_switch_inputs(&inputs.profile_id) {
            Some(current) if current == *inputs => true,
            Some(_) => {
                // Script/settings/revision changes require a fresh preflight.
                let connect_after = self
                    .profile_switch
                    .as_ref()
                    .is_some_and(|p| p.connect_after);
                self.begin_profile_switch(&inputs.profile_id, connect_after);
                false
            }
            None => {
                self.profile_switch = None;
                false
            }
        }
    }

    fn reject_profile_switch(&mut self, id: &str, error: AppError) {
        let name = self.profile_log_name(id);
        self.record_script_error(id, &error);
        self.record_operation("切换配置", &name, "手动", "失败", &error.user_message());
        self.view.notice = Some(
            Notice::error(format!(
                "无法切换到「{name}」，仍保留当前配置：{}",
                error.user_message()
            ))
            .with_stage(stage_label(error.stage)),
        );
    }

    fn commit_profile_switch(&mut self, id: &str, connect_after: bool) {
        let mut next = self.profiles.clone();
        if let Err(error) = next.select(id).and_then(|()| next.save(&self.layout)) {
            let name = self.profile_log_name(id);
            self.record_operation("切换配置", &name, "手动", "失败", &error.user_message());
            self.view.notice = Some(error_notice(&error));
            return;
        }
        self.profiles = next;
        self.clear_script_errors(id);
        let name = self.profile_log_name(id);
        self.record_operation(
            "切换配置",
            &name,
            "手动",
            "成功",
            "组合校验通过，已保存选择",
        );
        self.refresh_profiles_view();
        let previous = self.running.take();
        if previous.is_some() || connect_after {
            self.view.groups.clear();
            self.connection_source = "切换配置";
            self.start_after(previous);
        }
    }
}

async fn check_switch(
    binary: CoreBinary,
    layout: Layout,
    profile: Profile,
    scripts: Vec<ScriptEntry>,
    inputs: SwitchInputs,
) -> AppResult<()> {
    let raw = revisions::read_raw(&layout, &profile, &inputs.revision)?;
    let scripted = pipeline::build_scripted(&layout, &scripts, &raw)?;
    let secret = runtime::random_secret()?;
    let overlay = ManagedOverlay {
        mixed_port: inputs.mixed_port,
        allow_lan: inputs.allow_lan,
        controller: runtime::PLACEHOLDER_CONTROLLER,
        secret: &secret,
        log_level: runtime::CORE_LOG_LEVEL,
        profile_id: &profile.id,
        mode: inputs.mode,
        tun: inputs.tun,
        user: &inputs.user,
    };
    pipeline::prepare(&binary, &layout, &new_id(), &raw, &scripted, &overlay)
        .await
        .map(|_| ())
}
