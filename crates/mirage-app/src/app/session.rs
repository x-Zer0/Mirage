//! Connection transactions and core startup/completion handling.
use super::state::{Retry, RuntimeStatus};
use super::{AppCore, Internal, error_notice, info_notice, runtime};
use crate::domain::error::{AppError, AppErrorKind};
use crate::platform::windows::conflict::{self, Conflict};

impl AppCore {
    pub(super) fn connect(&mut self, manual: bool) {
        if self.view.service_busy
            || self.start_in_flight
            || self.after_proxy_restore == super::supervise::AfterProxyRestore::Disconnect
        {
            return;
        }
        if matches!(
            self.view.runtime,
            RuntimeStatus::Starting
                | RuntimeStatus::Running
                | RuntimeStatus::Reloading
                | RuntimeStatus::Stopping
        ) {
            return;
        }
        if !self.require_script_index() {
            return;
        }
        // §11.8: warn about the original client before starting. This never
        // blocks the connect: the user may be running it deliberately, and the
        // check exists to explain a failure, not to prevent an attempt.
        let conflicts = conflict::detect(self.view.mixed_port);
        if !conflicts.is_empty() {
            tracing::warn!(
                count = conflicts.len(),
                "conflicts with the original client"
            );
            let text = conflicts
                .iter()
                .map(Conflict::text)
                .collect::<Vec<_>>()
                .join("；");
            self.view.notice = Some(
                info_notice(format!("提示：{text}。若连接失败请先完全退出原客户端。")).notifying(),
            );
        }
        // An explicit connect starts a fresh restart budget and re-reads the
        // saved switch (an external change may have turned it off for this run).
        self.restart_attempts = 0;
        self.connected_since = None;
        self.view.connected_seconds = 0;
        self.settings.resume_connected = true;
        if let Err(e) = self.save_settings_file() {
            tracing::warn!(error = %e, "save connection intent failed");
        }
        self.connection_source = if manual { "手动" } else { "自动连接" };
        self.view.system_proxy_wanted = self.settings.system_proxy;
        self.view.tun_wanted = self.settings.tun_enabled;
        self.start_after(None);
    }

    /// Starts the selected profile, first stopping `previous` in the same task.
    pub(super) fn start_after(&mut self, previous: Option<runtime::Running>) {
        let Some(binary) = self.require_binary() else {
            return;
        };
        let Some(profile) = self.profiles.selected().cloned() else {
            self.view.notice = Some(info_notice("请先导入并选择一个配置"));
            return;
        };
        let Some(req) = self.profile_check(&profile, self.user_overlay()) else {
            self.view.notice = Some(info_notice("该配置没有可用版本"));
            return;
        };
        let checked = self.script_check(&profile.id);
        let layout = self.layout.clone();
        let generation = self.begin_start();
        let setup = self.tun_setup();
        self.spawn(async move {
            if let Some(previous) = previous {
                runtime::stop(previous, &layout).await;
            }
            let prepared = runtime::prepare_start(req).await;
            let check_error = prepared.as_ref().err().cloned();
            let result = match prepared {
                Ok(prepared) => {
                    runtime::start_prepared(&layout, &binary, generation, prepared, setup).await
                }
                Err(error) => Err(error),
            };
            Internal::Started(generation, checked, check_error, Box::new(result))
        });
    }

    pub(super) fn begin_start(&mut self) -> u64 {
        self.start_in_flight = true;
        self.view.service_progress = None;
        self.reset_delay_tests();
        self.reset_connectivity();
        self.generation += 1;
        self.view.runtime = RuntimeStatus::Starting;
        self.offline_check_request += 1;
        self.offline_candidate_check = None;
        self.running_script_error = None;
        self.refresh_scripts_view();
        self.view_dirty = true;
        self.view.error = None;
        self.checked_overlay = None;
        self.generation
    }

    pub(super) fn on_started(
        &mut self,
        generation: u64,
        result: Result<runtime::Running, AppError>,
    ) {
        if generation != self.generation {
            self.stop_disconnected_core(result.ok());
            return;
        }
        self.start_in_flight = false;
        match result {
            Ok(running) => {
                if self.view.runtime == RuntimeStatus::Restarting {
                    tracing::info!(attempt = self.restart_attempts, "core restarted");
                    self.view.notice = Some(info_notice("内核已自动重启"));
                }
                let name = self.profile_log_name(&running.profile_id);
                let action = if self.view.runtime == RuntimeStatus::Restarting {
                    "自动恢复连接"
                } else {
                    "连接"
                };
                self.record_operation(
                    action,
                    &name,
                    self.connection_source,
                    "成功",
                    "配置已启动，代理内核运行中",
                );
                self.view.runtime = RuntimeStatus::Running;
                if self.connected_since.is_none() {
                    self.connected_since = Some(std::time::Instant::now());
                    self.view.connected_seconds = 0;
                }
                self.view.check_lines = running.check_lines.clone();
                self.view.policy_notes = running.policy_notes.clone();
                self.update_tun_state(running.process.service().is_some());
                self.watch_exit(&running);
                self.running = Some(running);
                self.refresh_scripts_view();
                self.ensure_sysproxy();
                self.refresh_groups();
                self.view.routing_mode = None;
                self.check_connectivity();
                // The controller address changed with the new process.
                self.restart_live_streams();
            }
            Err(e) => {
                let name = self
                    .profiles
                    .selected()
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                let action = if self.view.runtime == RuntimeStatus::Restarting {
                    "自动恢复连接"
                } else {
                    "连接"
                };
                self.record_operation(
                    action,
                    &name,
                    self.connection_source,
                    "失败",
                    &e.user_message(),
                );
                let e = if matches!(
                    e.kind,
                    AppErrorKind::ConfigCheckFailed | AppErrorKind::CoreExited
                ) {
                    e.append(self.overlay_hint())
                } else {
                    e
                };
                self.update_tun_state(false);
                let setup_failed = super::tun::setup_failed(&e);
                if !setup_failed
                    && self.view.tun_wanted
                    && self.view.runtime != RuntimeStatus::Restarting
                    && matches!(
                        e.kind,
                        AppErrorKind::ServiceUnavailable | AppErrorKind::TunDeviceNotReady
                    )
                {
                    self.view.tun_wanted = false;
                    self.start_after(None);
                    self.view.notice = Some(error_notice(&e.append("；正在恢复普通代理模式")));
                    return;
                }
                if self.view.runtime == RuntimeStatus::Restarting && !setup_failed {
                    self.schedule_restart(e.user_message());
                } else {
                    // A failed user connect may follow a crash; never leave the
                    // system proxy pointing at a port nobody listens on.
                    // The status names the failure; the error bar carries the
                    // detail (which may include the core's log tail).
                    let reason = if e.kind == AppErrorKind::ServiceUnavailable {
                        e.user_message()
                    } else {
                        e.kind.label().to_owned()
                    };
                    self.view.runtime = RuntimeStatus::Failed(reason);
                    self.refresh_scripts_view();
                    self.view.notice = Some(error_notice(&e).with_retry(Retry::Connect));
                    self.release_sysproxy();
                }
            }
        }
        if generation == self.generation {
            self.commit_queued_revision();
            self.migrate_provider_profiles();
            // The startup account check waits for the core (iteration 2 §10).
            self.startup_accounts_due();
        }
    }

    /// User disconnect: system proxy first, then the core (§11.4).
    pub(super) fn disconnect(&mut self) {
        if self.view.runtime == RuntimeStatus::Stopping {
            return;
        }
        if !self.release_sysproxy() {
            self.after_proxy_restore = super::supervise::AfterProxyRestore::Disconnect;
            return;
        }
        self.after_proxy_restore = Default::default();
        self.finish_disconnect();
    }

    pub(super) fn finish_disconnect(&mut self) {
        self.view.service_progress = None;
        self.cancel_queued_revision();
        self.view_dirty = true;
        self.connected_since = None;
        self.view.connected_seconds = 0;
        self.settings.resume_connected = false;
        if let Err(e) = self.save_settings_file() {
            tracing::warn!(error = %e, "save connection intent failed");
        }
        self.generation += 1;
        self.restart_attempts = 0;
        self.update_tun_state(false);
        self.view.groups.clear();
        self.reset_delay_tests();
        self.reset_connectivity();
        let Some(running) = self.running.take() else {
            self.view.runtime = if self.start_in_flight {
                RuntimeStatus::Stopping
            } else {
                RuntimeStatus::Stopped
            };
            self.refresh_scripts_view();
            return;
        };
        self.view.runtime = RuntimeStatus::Stopping;
        self.refresh_scripts_view();
        self.stop_disconnected_core(Some(running));
    }

    pub(super) fn stop_disconnected_core(&self, running: Option<runtime::Running>) {
        let layout = self.layout.clone();
        let generation = self.generation;
        self.spawn(async move {
            let stopped = match running {
                Some(running) => runtime::stop(running, &layout).await,
                None => true,
            };
            Internal::Stopped(generation, stopped)
        });
    }
}
