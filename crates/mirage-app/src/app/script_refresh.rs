//! Refreshes publish the new body only after the selected profile accepts it.
use super::pipeline;
use super::runtime::{self, OverlayOutcome};
use super::script_status::ScriptCheck;
use super::state::{Notice, RuntimeStatus};
use super::{AppCore, Internal, info_notice};
use crate::cores::mihomo::compose::Composed;
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{ProfileId, now};
use crate::domain::redact::redact_log;
use crate::overrides::scripts::{self, ScriptEntry, ScriptsFile};
use std::collections::VecDeque;

const STAGE: &str = "scripts.refresh";

#[derive(PartialEq, Eq)]
pub(super) struct RefreshOrigin {
    generation: u64,
    selected: Option<ProfileId>,
    list_revision: i32,
}

#[derive(Default)]
pub(super) struct RefreshQueue {
    ready: VecDeque<ScriptEntry>,
    active: Option<String>,
    applying: Option<(u64, tokio::task::AbortHandle)>,
}

pub(super) struct RefreshChecked {
    entry: ScriptEntry,
    base: ScriptCheck,
    result: AppResult<Composed>,
}

pub(super) struct RefreshApplied {
    entry: ScriptEntry,
    base: ScriptCheck,
    generation: u64,
    outcome: OverlayOutcome,
}

fn superseded() -> AppError {
    AppError::new(
        AppErrorKind::Cancelled,
        STAGE,
        "连接或配置已变化，本次刷新未提交",
    )
}

impl AppCore {
    pub(super) fn refresh_origin(&self) -> RefreshOrigin {
        RefreshOrigin {
            generation: self.generation,
            selected: self.profiles.selected_id().cloned(),
            list_revision: self.scripts_revision,
        }
    }

    pub(super) fn queue_script_refresh(&mut self, entry: ScriptEntry) {
        self.script_refresh.ready.push_back(entry);
    }

    fn refresh_current(&self, id: &str) -> bool {
        self.scripts_fetching.get(id) == Some(&self.refresh_origin())
    }

    // Downloads can finish together. Validate against the last committed
    // combination after the previous candidate or revision reload completes.
    pub(super) fn resume_script_refresh(&mut self) {
        self.cancel_stale_refresh();
        if self.script_refresh.active.is_some()
            || self.view.service_busy
            || self.profile_switch.is_some()
            || !matches!(
                self.view.runtime,
                RuntimeStatus::Stopped | RuntimeStatus::Running | RuntimeStatus::Failed(_)
            )
        {
            return;
        }
        while let Some(entry) = self.script_refresh.ready.pop_front() {
            let id = entry.id.clone();
            if !self.refresh_current(&id) {
                self.finish_script_refresh(&id, Err(superseded()));
                continue;
            }
            let active_revision = self
                .profiles
                .selected()
                .and_then(|p| p.active_revision.as_ref());
            let changed = self
                .scripts
                .scripts
                .iter()
                .any(|s| s.id == id && s.content_sha256 != entry.content_sha256);
            if !entry.enabled || !changed {
                let result = self.commit_script_refresh(entry);
                self.finish_script_refresh(&id, result);
                continue;
            }
            if active_revision.is_none() {
                self.finish_script_refresh(
                    &id,
                    Err(AppError::new(
                        AppErrorKind::NeedsUserAction,
                        STAGE,
                        "请选择有可用版本的配置后再次刷新",
                    )),
                );
                continue;
            }
            let Some(mut check) = self.overlay_check(self.user_overlay()) else {
                self.finish_script_refresh(
                    &id,
                    Err(AppError::new(
                        AppErrorKind::CoreBinaryInvalid,
                        STAGE,
                        "当前配置无法校验",
                    )),
                );
                continue;
            };
            let base = self.override_check_key(&check);
            let Some(slot) = check.scripts.iter_mut().find(|s| s.id == id) else {
                self.finish_script_refresh(&id, Err(superseded()));
                continue;
            };
            *slot = entry.clone();
            self.script_refresh.active = Some(id);
            self.spawn(async move {
                let result = pipeline::check_overlay(&check).await.map(|p| p.composed);
                Internal::RefreshChecked(Box::new(RefreshChecked {
                    entry,
                    base,
                    result,
                }))
            });
            break;
        }
    }

    fn refresh_check_current(&self, id: &str, base: &ScriptCheck) -> bool {
        self.refresh_current(id)
            && self
                .overlay_check(self.user_overlay())
                .is_some_and(|check| self.override_check_key(&check) == *base)
    }

    pub(super) fn on_refresh_checked(&mut self, checked: RefreshChecked) {
        let RefreshChecked {
            entry,
            base,
            result,
        } = checked;
        let id = entry.id.clone();
        if !self.refresh_check_current(&id, &base) {
            self.finish_script_refresh(&id, Err(superseded()));
            return;
        }
        let composed = match result {
            Ok(composed) => composed,
            Err(error) => {
                self.finish_script_refresh(&id, Err(error));
                return;
            }
        };
        if self.running.is_none() {
            let result = self.commit_script_refresh(entry);
            if result.is_ok() {
                self.finish_script_check(&self.script_check(&base.profile_id), None);
            }
            self.finish_script_refresh(&id, result);
        } else if self.view.runtime == RuntimeStatus::Running
            && !self.view.service_busy
            && self.profile_switch.is_none()
        {
            if let Err(error) = self.apply_script_refresh(entry, base, composed) {
                self.finish_script_refresh(&id, Err(error));
            }
        } else {
            // Another operation won the core while the candidate was checked.
            self.script_refresh.active = None;
            self.queue_script_refresh(entry);
        }
    }

    fn apply_script_refresh(
        &mut self,
        entry: ScriptEntry,
        base: ScriptCheck,
        composed: Composed,
    ) -> AppResult<()> {
        let revision = base.revision.clone().ok_or_else(superseded)?;
        let req = self
            .reload_request(&base.profile_id, revision)
            .ok_or_else(superseded)?;
        let generation = self.generation;
        self.reset_delay_tests();
        self.suspend_connection_stream();
        self.view.runtime = RuntimeStatus::Reloading;
        let tx = self.internal_tx.clone();
        let task = tokio::spawn(async move {
            let outcome = runtime::reapply(req, Some(composed)).await;
            let _ = tx.send(Internal::RefreshApplied(Box::new(RefreshApplied {
                entry,
                base,
                generation,
                outcome,
            })));
        });
        self.script_refresh.applying = Some((generation, task.abort_handle()));
        Ok(())
    }

    // Disconnect/exit revokes this session. In particular, its failing PUT
    // must not schedule a rollback write to a newer session's run.yaml.
    pub(super) fn cancel_stale_refresh(&mut self) {
        if self
            .script_refresh
            .applying
            .as_ref()
            .is_some_and(|(generation, _)| *generation != self.generation)
            && let Some((_, task)) = self.script_refresh.applying.take()
        {
            task.abort();
            if let Some(id) = self.script_refresh.active.take() {
                self.finish_script_refresh(&id, Err(superseded()));
            }
        }
    }

    pub(super) fn on_refresh_applied(&mut self, applied: RefreshApplied) {
        let RefreshApplied {
            entry,
            base,
            generation,
            outcome,
        } = applied;
        let id = entry.id.clone();
        if self.generation != generation || self.view.runtime != RuntimeStatus::Reloading {
            return;
        }
        self.script_refresh.applying = None;
        self.view.runtime = RuntimeStatus::Running;
        let mut restore = None;
        let result = match outcome {
            OverlayOutcome::Applied { previous_yaml } => {
                let result = if self.refresh_check_current(&id, &base) {
                    self.commit_script_refresh(entry)
                } else {
                    Err(superseded())
                };
                if result.is_ok() {
                    let checked = self.script_check(&base.profile_id);
                    if let Some(running) = self.running.as_mut() {
                        running.scripts_key.clone_from(&checked.scripts_key);
                        running.user.clone_from(&base.user);
                    }
                    self.failed_overlay = None;
                    self.running_script_error = None;
                    self.finish_script_check(&checked, None);
                } else {
                    restore = Some(previous_yaml);
                }
                result
            }
            OverlayOutcome::Rejected(error) => Err(error),
            OverlayOutcome::RolledBack(reason) => Err(AppError::new(
                AppErrorKind::ConfigCheckFailed,
                STAGE,
                reason,
            )),
            OverlayOutcome::NeedsRestart {
                reason,
                previous_yaml,
            } => {
                restore = Some(previous_yaml);
                Err(AppError::new(AppErrorKind::CoreNotReady, STAGE, reason))
            }
        };
        self.finish_script_refresh(&id, result);
        if let Some(yaml) = restore {
            self.restart_previous_yaml(yaml);
        } else {
            self.restart_live_streams();
            self.refresh_groups();
            self.commit_queued_revision();
        }
    }

    fn commit_script_refresh(&mut self, entry: ScriptEntry) -> AppResult<()> {
        let mut file = ScriptsFile {
            scripts: self.scripts.scripts.clone(),
        };
        let slot = file
            .scripts
            .iter_mut()
            .find(|s| s.id == entry.id)
            .ok_or_else(superseded)?;
        entry.persist_content(&self.layout)?;
        *slot = entry;
        let result = scripts::save(&self.layout, &file);
        if result.is_ok() {
            self.scripts = file;
        }
        scripts::prune_content(&self.layout, &self.scripts);
        result
    }

    pub(super) fn finish_script_refresh(&mut self, id: &str, result: AppResult<()>) {
        self.scripts_fetching.remove(id);
        if self.script_refresh.active.as_deref() == Some(id) {
            self.script_refresh.active = None;
        }
        if let Some(entry) = self.scripts.scripts.iter_mut().find(|s| s.id == id) {
            let name = entry.name.clone();
            self.view.notice = Some(match result {
                Ok(()) => info_notice(format!("脚本「{name}」已刷新")),
                Err(error) => {
                    let message = redact_log(&error.user_message()).into_owned();
                    entry.last_error = Some(message.clone());
                    entry.last_fetched = Some(now());
                    if let Err(e) = scripts::save(&self.layout, &self.scripts) {
                        tracing::warn!(error = %e, "script refresh record save failed");
                    }
                    Notice::error(format!("脚本「{name}」刷新失败，保留已保存版本：{message}"))
                }
            });
        }
        self.refresh_scripts_view();
    }
}
