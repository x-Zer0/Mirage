//! Dispatches UI commands and background completions to feature modules.
use super::state::RuntimeStatus;
use super::{AppCore, Command, Internal};

impl AppCore {
    pub(super) fn handle(&mut self, cmd: Command) {
        if !matches!(&cmd, Command::QueryLogs(_)) {
            tracing::debug!(?cmd, "command");
        }
        match cmd {
            Command::QueryLogs(query) => self.query_logs(query),
            Command::ClearConnectionLogs => self.clear_connection_logs(),
            Command::PickAndImport => self.pick_and_import(),
            Command::ImportLocalFile(path) if !self.core_checked() => {
                self.deferred.push(Command::ImportLocalFile(path));
            }
            Command::ImportLocalFile(path) => self.import(path),
            Command::SelectProfile(id) => self.select_profile(&id),
            Command::RemoveProfile(id) => self.remove_profile(&id),
            Command::AddRemoteProfile { name, url } => self.add_remote(name, url),
            Command::UpdateProfile(id) => self.update_profile(&id, true),
            Command::UpdateAll => self.update_all(),
            Command::ProviderLogin {
                provider_id,
                email,
                password,
            } => self.provider_login(provider_id, email, password),
            Command::RevalidateAccount(id) => self.revalidate_account(&id, true),
            Command::RevealAccount { id, visible } => self.reveal_account(&id, visible),
            Command::ImportLegacyProvider(provider_id) if !self.core_checked() => {
                self.deferred
                    .push(Command::ImportLegacyProvider(provider_id));
            }
            Command::ImportLegacyProvider(provider_id) => self.import_legacy(&provider_id),
            Command::ProbeProviderHosts => self.probe_provider_hosts(),
            Command::Connect => self.connect(true),
            Command::Disconnect => self.disconnect(),
            Command::SelectNode { group, node } => self.select_node(group, node),
            Command::TestGroupDelay(group) => self.test_delay(group),
            Command::SetSystemProxy(on) => self.set_system_proxy(on),
            Command::RetrySystemProxyRestore => self.retry_sysproxy_restore(true),
            Command::SetTun(on) => self.set_tun(on),
            Command::ManageService(install) => self.manage_service(install, false),
            Command::CheckConnectivity => self.check_connectivity(),
            Command::DismissNotice => self.view.error = None,
            Command::RetryNotice => self.retry(),
            Command::SetRoutingMode(mode) => self.set_routing_mode(mode),
            Command::SetThemeMode(mode) => self.set_theme_mode(mode),
            Command::SaveSettings(input) => self.save_settings(input),
            Command::ListLoopback => self.list_loopback(),
            Command::SaveLoopback(states) => self.save_loopback(states),
            Command::SaveOverride { kind, text } => self.save_override(kind, text),
            Command::SetUiGeometry(geometry) => self.set_ui_geometry(geometry),
            Command::SetUpdatePolicy {
                id,
                interval_hours,
                egress,
            } => self.set_update_policy(&id, interval_hours, egress),
            Command::CopyProfileUrl(id) => self.copy_profile_url(&id),
            Command::UpdateGeodata => self.update_geodata(),
            Command::SaveScripts => self.save_scripts(),
            Command::ResetScripts => self.reset_scripts(),
            Command::ToggleScript(id, enabled) => self.toggle_script(&id, enabled),
            Command::MoveScript(id, delta) => self.move_script(&id, delta),
            Command::RefreshScript(id) => self.refresh_script(id),
            Command::DeleteScript(id) => self.delete_script(id),
            Command::ViewFinalRules => self.view_final_rules(),
            Command::AddScript {
                name,
                url,
                interval_hours,
            } => self.add_script(name, url, interval_hours),
            Command::WindowVisible(visible) => self.set_window_visible(visible),
            Command::CloseHintShown => self.close_hint_shown(),
            Command::ExportDiagnostics => self.export_diagnostics(),
            Command::SetLiveSink(sink) => self.live.set_sink(sink),
            // Both end the actor loop before reaching here (app::AppCore::run).
            Command::SessionEnding(_) | Command::Quit(_) => {}
        }
    }

    pub(super) fn handle_internal(&mut self, msg: Internal) {
        match msg {
            Internal::TunProgress(generation, label, reply) => {
                let current = generation == self.generation;
                if current {
                    self.view.service_progress = label;
                    self.view_dirty = true;
                    if label.is_none() {
                        self.view.service_installed =
                            crate::platform::windows::service::installed();
                    }
                }
                let _ = reply.send(current);
            }
            Internal::Connections(epoch, rows) => self.on_connections(epoch, rows),
            Internal::LogStreamStatus(generation, status) => {
                if generation == self.live.epoch {
                    self.set_log_status(status);
                }
            }
            Internal::NodeSelected {
                generation,
                group,
                node,
                result,
            } => self.on_node_selected(generation, group, node, result),
            Internal::ServiceManaged {
                generation,
                install,
                enable,
                result,
            } => self.on_service_managed(generation, install, enable, result),
            Internal::CoreVerified(result) => self.on_core_verified(result),
            Internal::StartupAccountsDue => self.startup_accounts_due(),
            Internal::Imported(object, result) => self.on_imported(object, result),
            Internal::Started(generation, checked, check_error, result) => {
                if generation == self.generation {
                    self.finish_script_check(&checked, check_error.as_ref());
                }
                self.on_started(generation, *result)
            }
            Internal::ProfileSwitchChecked(token, result) => {
                self.on_profile_switch_checked(token, *result)
            }
            Internal::ProfileSwitchStarted(started) => self.on_profile_switch_started(*started),
            Internal::ProfileSwitchRestored(generation, result) => {
                self.on_profile_switch_restored(generation, *result)
            }
            Internal::CoreExited { generation, detail } => self.on_core_exited(generation, detail),
            Internal::Groups(generation, epoch, result) => {
                self.on_groups(generation, epoch, result)
            }
            Internal::Stopped(generation, stopped) => {
                if generation == self.generation && self.view.runtime == RuntimeStatus::Stopping {
                    self.start_in_flight = false;
                    self.view.runtime = RuntimeStatus::Stopped;
                    self.view_dirty = true;
                    if stopped {
                        self.record_operation("断开连接", "", "系统", "成功", "代理内核已停止");
                    } else {
                        let reason = "未能确认 TUN 内核已停止，已保留配置和恢复记录";
                        self.record_operation("断开连接", "", "系统", "未完成", reason);
                        self.view.notice = Some(super::state::Notice::error(reason.into()));
                    }
                }
            }
            Internal::RemovalCleanup(result) => self.on_removal_cleanup(result),
            Internal::NodeDelay(generation, batch, event) => {
                self.on_node_delay(generation, batch, event);
            }
            Internal::RestartDue(generation) => self.on_restart_due(generation),
            Internal::Connectivity(generation, request, result) => {
                self.on_connectivity(generation, request, result)
            }
            Internal::RemoteAdded(added) => self.on_remote_added(*added),
            Internal::Updated(outcome, manual) => self.on_updated(*outcome, manual),
            Internal::Reloaded {
                generation,
                operation_id,
                profile_id,
                revision,
                checked,
                outcome,
            } => self.on_reloaded(
                generation,
                operation_id,
                profile_id,
                revision,
                checked,
                outcome,
            ),
            Internal::LoopbackListed(result) => self.on_loopback_listed(result),
            Internal::LoopbackSaved(result) => self.on_loopback_saved(result),
            Internal::OverrideChecked {
                kind,
                text,
                checked,
                generation,
                result,
            } => self.on_override_checked(kind, text, checked, generation, result),
            Internal::OverlayApplied {
                generation,
                attempted,
                previous,
                previous_scripts_key,
                outcome,
            } => self.on_overlay_applied(
                generation,
                attempted,
                previous,
                previous_scripts_key,
                outcome,
            ),
            Internal::LoggedIn {
                provider_id,
                result,
            } => self.on_logged_in(provider_id, *result),
            Internal::ProviderProfileAdded { account_id, result } => {
                self.on_provider_profile_added(account_id, *result)
            }
            Internal::AccountRefreshed {
                account_id,
                result,
                manual,
            } => self.on_account_refreshed(account_id, result, manual),
            Internal::HostsProbed(result) => self.on_hosts_probed(result),
            Internal::CoreMode(generation, actual, result) => {
                self.on_core_mode(generation, actual, result)
            }
            Internal::GeoUpdated(result) => self.on_geo_updated(result),
            Internal::DiagnosticsExported(result) => self.on_diagnostics_exported(result),
            Internal::ScriptsChecked(request, checked, candidate, result) => {
                self.on_scripts_checked(request, checked, candidate, result)
            }
            Internal::RefreshChecked(result) => self.on_refresh_checked(*result),
            Internal::RefreshApplied(result) => self.on_refresh_applied(*result),
            Internal::ScriptAdded(id, result) => self.on_script_added(id, result),
            Internal::ScriptDownloaded { id, result } => self.on_script_downloaded(id, result),
            Internal::FinalRulesReady(checked, result) => {
                self.on_final_rules_ready(checked, result)
            }
        }
        self.resume_core_exit();
        self.resume_profile_switch();
    }
}
