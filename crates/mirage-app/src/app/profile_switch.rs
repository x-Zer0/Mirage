//! Validate and start a switch target before saving it as the selected profile.
use super::runtime::{self, PreparedStart, Running};
use super::script_status::ScriptCheck;
use super::state::{Notice, Retry, RuntimeStatus, stage_label};
use super::{AppCore, Internal, info_notice};
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::ProfileId;

const STAGE: &str = "app.profile_switch";

pub(super) struct PendingSwitch {
    token: u64,
    selected: Option<ProfileId>,
    generation: u64,
    checked: ScriptCheck,
    prepared: Option<PreparedStart>,
    connect_after: bool,
}

pub(super) struct SwitchStarted {
    token: u64,
    generation: u64,
    checked: ScriptCheck,
    result: AppResult<Running>,
    previous: Option<PreparedStart>,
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

    pub(super) fn begin_profile_switch(&mut self, id: &str, connect_after: bool) {
        self.profile_switch_request += 1;
        self.profile_switch = None;
        if self.profiles.selected_id().is_some_and(|p| p == id) {
            return;
        }
        if !self.require_script_index() || self.require_binary().is_none() {
            return;
        }
        let Some(req) = self
            .profiles
            .get(id)
            .and_then(|profile| self.profile_check(profile, self.user_overlay()))
        else {
            self.reject_profile_switch(
                id,
                &AppError::new(AppErrorKind::NotAConfig, STAGE, "目标配置没有可用版本"),
            );
            return;
        };
        let token = self.profile_switch_request;
        self.profile_switch = Some(PendingSwitch {
            token,
            selected: self.profiles.selected_id().cloned(),
            generation: self.generation,
            checked: self.script_check(id),
            prepared: None,
            connect_after,
        });
        self.view.notice = Some(info_notice(format!(
            "正在校验配置「{}」及覆写脚本…",
            req.profile.name
        )));
        self.spawn(async move {
            Internal::ProfileSwitchChecked(token, Box::new(runtime::prepare_start(req).await))
        });
    }

    pub(super) fn on_profile_switch_checked(
        &mut self,
        token: u64,
        result: AppResult<PreparedStart>,
    ) {
        let Some(pending) = self.profile_switch.as_mut().filter(|p| p.token == token) else {
            return;
        };
        match result {
            Ok(prepared) => pending.prepared = Some(prepared),
            Err(error) => {
                let pending = self.profile_switch.take().expect("matched above");
                if self.switch_is_current(&pending) {
                    self.finish_script_check(&pending.checked, Some(&error));
                    self.reject_profile_switch(&pending.checked.profile_id, &error);
                }
            }
        }
    }

    fn switch_is_current(&mut self, pending: &PendingSwitch) -> bool {
        if pending.generation != self.generation
            || pending.selected.as_ref() != self.profiles.selected_id()
        {
            return false;
        }
        let id = &pending.checked.profile_id;
        if pending.checked != self.script_check(id) {
            self.begin_profile_switch(id, pending.connect_after);
            return false;
        }
        true
    }

    pub(super) fn resume_profile_switch(&mut self) {
        if self.view.service_busy
            || matches!(
                self.view.runtime,
                RuntimeStatus::Starting
                    | RuntimeStatus::Restarting
                    | RuntimeStatus::Reloading
                    | RuntimeStatus::Stopping
            )
            || self
                .profile_switch
                .as_ref()
                .is_none_or(|p| p.prepared.is_none())
        {
            return;
        }
        let mut pending = self.profile_switch.take().expect("ready switch");
        if !self.switch_is_current(&pending) {
            return;
        }
        let id = &pending.checked.profile_id;
        self.finish_script_check(&pending.checked, None);
        if !pending.connect_after && self.running.is_none() {
            if let Err(error) = self.commit_profile_switch(id) {
                self.reject_profile_switch(id, &error);
            }
            return;
        }
        let previous = match self
            .running
            .as_ref()
            .map(|r| runtime::snapshot_start(&self.layout, r))
            .transpose()
        {
            Ok(previous) => previous,
            Err(error) => {
                self.reject_profile_switch(id, &error);
                return;
            }
        };
        let Some(binary) = self.require_binary() else {
            return;
        };
        let prepared = pending.prepared.take().expect("ready switch");
        let running = self.running.take();
        let layout = self.layout.clone();
        self.view.groups.clear();
        self.connection_source = "切换配置";
        self.switch_in_flight = true;
        let generation = self.begin_start();
        let setup = self.tun_setup();
        self.spawn(async move {
            if let Some(running) = running {
                runtime::stop(running, &layout).await;
            }
            Internal::ProfileSwitchStarted(Box::new(SwitchStarted {
                token: pending.token,
                generation,
                checked: pending.checked,
                result: runtime::start_prepared(&layout, &binary, generation, prepared, setup)
                    .await,
                previous,
            }))
        });
    }

    pub(super) fn on_profile_switch_started(&mut self, started: SwitchStarted) {
        let SwitchStarted {
            token,
            generation,
            checked,
            result,
            previous,
        } = started;
        if generation != self.generation {
            self.stop_cancelled_switch(result.ok());
            return;
        }
        let (target, failure) = match result {
            Ok(running) => (Some(running), None),
            Err(error) => (None, Some(error)),
        };
        // Restoring another TUN snapshot would immediately repeat the same service action.
        if let Some(error) = failure.as_ref().filter(|e| super::tun::setup_failed(e))
            && previous.as_ref().is_none_or(|p| p.tun)
        {
            self.switch_in_flight = false;
            self.on_started(generation, Err(error.clone()));
            if token == self.profile_switch_request
                && let Some(notice) = &mut self.view.notice
            {
                notice.retry = Some(Retry::SwitchProfile(checked.profile_id));
            }
            return;
        }
        if token == self.profile_switch_request && checked == self.script_check(&checked.profile_id)
        {
            if let Some(running) = target {
                match self.commit_profile_switch(&checked.profile_id) {
                    Ok(()) => {
                        self.switch_in_flight = false;
                        self.on_started(generation, Ok(running));
                    }
                    Err(error) => {
                        self.reject_profile_switch(&checked.profile_id, &error);
                        self.restore_snapshot(generation, Some(running), previous.ok_or(error));
                    }
                }
                return;
            }
            if let Some(error) = &failure {
                self.reject_profile_switch(&checked.profile_id, error);
            }
        } else if token == self.profile_switch_request
            && self.profiles.get(&checked.profile_id).is_some()
        {
            self.begin_profile_switch(&checked.profile_id, true);
        }
        let reason = failure.unwrap_or_else(|| {
            AppError::new(AppErrorKind::Cancelled, STAGE, "切换目标或配置已变化")
        });
        self.restore_snapshot(generation, target, previous.ok_or(reason));
    }

    pub(super) fn restart_previous_yaml(&mut self, yaml: String) {
        let Some(running) = self.running.take() else {
            return;
        };
        let snapshot = runtime::previous_start(&running, yaml);
        self.view.groups.clear();
        self.switch_in_flight = true;
        let generation = self.begin_start();
        self.restore_snapshot(generation, Some(running), Ok(snapshot));
    }

    fn restore_snapshot(
        &mut self,
        generation: u64,
        target: Option<Running>,
        previous: AppResult<PreparedStart>,
    ) {
        let layout = self.layout.clone();
        let binary = self.binary.clone();
        let setup = self.tun_setup();
        self.spawn(async move {
            if let Some(target) = target {
                runtime::stop(target, &layout).await;
            }
            let result = match (binary, previous) {
                (Some(binary), Ok(previous)) => {
                    runtime::start_prepared(&layout, &binary, generation, previous, setup).await
                }
                (_, Err(error)) => Err(error),
                (None, _) => Err(AppError::new(
                    AppErrorKind::CoreBinaryInvalid,
                    STAGE,
                    "无法恢复内核",
                )),
            };
            Internal::ProfileSwitchRestored(generation, Box::new(result))
        });
    }

    pub(super) fn on_profile_switch_restored(
        &mut self,
        generation: u64,
        result: AppResult<Running>,
    ) {
        if generation != self.generation {
            self.stop_cancelled_switch(result.ok());
            return;
        }
        self.switch_in_flight = false;
        self.connection_source = "恢复上次成功的配置";
        match result {
            Ok(running) => self.on_started(generation, Ok(running)),
            Err(error) => {
                self.cancel_queued_revision();
                self.update_tun_state(false);
                self.connected_since = None;
                self.view.connected_seconds = 0;
                let name = self
                    .profiles
                    .selected_id()
                    .map(|id| self.profile_log_name(id))
                    .unwrap_or_default();
                self.record_operation("恢复配置", &name, "系统", "失败", &error.user_message());
                self.view.runtime = RuntimeStatus::Failed("恢复配置失败".into());
                let notice = Notice::error(format!("恢复配置失败：{}", error.user_message()));
                self.view.notice = Some(if super::tun::setup_failed(&error) {
                    notice.with_retry(Retry::Connect)
                } else {
                    notice
                });
                self.refresh_scripts_view();
                self.release_sysproxy();
            }
        }
    }

    fn stop_cancelled_switch(&mut self, running: Option<Running>) {
        let layout = self.layout.clone();
        self.spawn(async move {
            if let Some(running) = running {
                runtime::stop(running, &layout).await;
            }
            Internal::ProfileSwitchStopped
        });
    }

    fn reject_profile_switch(&mut self, id: &str, error: &AppError) {
        let name = self.profile_log_name(id);
        self.record_operation("切换配置", &name, "手动", "失败", &error.user_message());
        let notice = Notice::error(format!(
            "无法切换到「{name}」，仍保留当前配置：{}",
            error.user_message()
        ))
        .with_stage(stage_label(error.stage));
        self.view.notice = Some(if super::tun::setup_failed(error) {
            notice.with_retry(Retry::SwitchProfile(id.to_owned()))
        } else {
            notice
        });
    }

    fn commit_profile_switch(&mut self, id: &str) -> AppResult<()> {
        let mut next = self.profiles.clone();
        next.select(id)?;
        next.save(&self.layout)?;
        self.profiles = next;
        self.failed_overlay = None;
        let name = self.profile_log_name(id);
        self.record_operation(
            "切换配置",
            &name,
            "手动",
            "成功",
            "组合校验通过，已保存选择",
        );
        self.refresh_profiles_view();
        Ok(())
    }
}
