//! Settings page and per-profile options (DESIGN.md §17.1): ports, bypass,
//! LAN access, default UA, startup behaviour, routing mode, geodata.

use super::state::{Retry, RuntimeStatus, SettingsView};
use super::{AppCore, Command, Internal, error_notice, info_notice};
use crate::cores::mihomo::controller::Controller;
use crate::domain::error::{AppError, AppErrorKind, AppResult};
use crate::domain::model::{EgressPolicy, Ipv6Mode, RoutingMode, SubscriptionSource};
use crate::platform::windows::autostart;
use crate::platform::windows::clipboard;
use crate::storage::meta;

const STAGE: &str = "app.settings";
/// Ports below this are reserved or need elevation on some systems.
const MIN_PORT: u16 = 1024;
const MAX_BYPASS: usize = 4096;
const MAX_UA: usize = 256;
pub(super) const MAX_INTERVAL_HOURS: u32 = 24 * 30;
const MAX_CONNECTION_LOG_LIMIT: usize = 10_000;
const MAX_OPERATION_LOG_DAYS: usize = 60;
/// Window/sidebar size is saved once resizing has been idle this long.
const GEOMETRY_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(800);

#[derive(Default)]
pub(super) enum ModeSync {
    #[default]
    Idle,
    InFlight,
    Queued,
}

/// Edits from the settings page; validated before anything is saved.
#[derive(Debug, Clone)]
pub struct SettingsInput {
    pub mixed_port: String,
    pub bypass: String,
    pub default_user_agent: String,
    pub allow_lan: bool,
    pub auto_connect: bool,
    pub close_to_tray: bool,
    /// Start with Windows (§11.6); applied to the Run key, not to the config.
    pub autostart: bool,
    pub connection_log_limit: String,
    pub operation_log_days: String,
    pub ipv6: Ipv6Mode,
    /// Delay tests exclude handshakes (`unified-delay`, iteration 2 §5).
    pub unified_delay: bool,
}

impl AppCore {
    pub(super) fn refresh_settings_view(&mut self) {
        let s = &self.settings;
        self.view.settings = SettingsView {
            theme_mode: s.theme_mode,
            mixed_port: s.mixed_port,
            bypass: s.bypass.clone(),
            default_user_agent: s.default_user_agent.clone(),
            provider_egress: s.provider_egress,
            allow_lan: s.allow_lan,
            auto_connect: s.auto_connect,
            close_to_tray: s.close_to_tray,
            close_hint_shown: s.close_hint_shown,
            autostart: s.autostart,
            connection_log_limit: s.connection_log_limit,
            operation_log_days: s.operation_log_days,
            ipv6: s.ipv6,
            unified_delay: s.unified_delay,
            revision: self.view.settings.revision,
        };
        self.view.mixed_port = s.mixed_port;
    }

    pub(super) fn set_theme_mode(&mut self, mode: meta::ThemeMode) {
        if self.settings.theme_mode == mode {
            return;
        }
        let previous = self.settings.theme_mode;
        self.settings.theme_mode = mode;
        if let Err(error) = self.save_settings_file() {
            self.settings.theme_mode = previous;
            self.view.notice = Some(error_notice(&error));
        }
        self.view.settings.theme_mode = self.settings.theme_mode;
        self.view_dirty = true;
    }

    pub(super) fn set_ui_geometry(&mut self, geometry: meta::UiGeometry) {
        let geometry = geometry.normalized();
        if self.settings_load_error.is_none() && self.settings.ui_geometry != geometry {
            self.settings.ui_geometry = geometry;
            // Each change pushes the deadline back, so only the settled size is written.
            self.ui_geometry_save_at = Some(tokio::time::Instant::now() + GEOMETRY_DEBOUNCE);
        }
    }

    pub(super) fn flush_ui_geometry(&mut self) {
        if self.ui_geometry_save_at.is_none() {
            return;
        }
        match self.save_settings_file() {
            Ok(()) => self.ui_geometry_save_at = None,
            Err(e) => {
                tracing::warn!(error = %e, "save UI geometry failed");
                self.ui_geometry_save_at = Some(tokio::time::Instant::now() + GEOMETRY_DEBOUNCE);
            }
        }
    }

    pub(super) fn save_settings_file(&self) -> AppResult<()> {
        if let Some(error) = &self.settings_load_error {
            return Err(error.clone());
        }
        meta::save(&self.layout.settings_file(), &self.settings, STAGE)
    }

    pub(super) fn save_settings(&mut self, input: SettingsInput) {
        let parsed = match validate(&input) {
            Ok(p) => p,
            Err(e) => {
                self.view.notice = Some(error_notice(&e));
                return;
            }
        };
        let changes = setting_changes(&self.settings, &parsed, &input);
        let listener_changed = parsed.mixed_port != self.settings.mixed_port
            || input.allow_lan != self.settings.allow_lan;
        let bypass_changed = parsed.bypass != self.settings.bypass;
        let autostart_changed = input.autostart != self.settings.autostart;
        let overlay_changed =
            input.ipv6 != self.settings.ipv6 || input.unified_delay != self.settings.unified_delay;
        let restart = listener_changed && self.view.runtime.is_up();
        if restart && !self.release_for_restart() {
            return;
        }

        if let Err(e) = self.store_settings(&input, parsed) {
            if restart {
                self.ensure_sysproxy();
            }
            self.record_operation("保存设置", "", "手动", "失败", &e.user_message());
            self.view.notice = Some(error_notice(&e));
            return;
        }

        self.connection_logs
            .set_limit(self.settings.connection_log_limit);
        if self.settings.operation_log_days == 0 {
            let _ = self.operation_logs.clear(&self.layout);
        } else {
            let _ = self
                .operation_logs
                .prune(&self.layout, self.settings.operation_log_days);
        }
        if !changes.is_empty() {
            self.record_operation("保存设置", "", "手动", "成功", &changes.join("；"));
        }
        self.refresh_settings_view();
        self.view.settings.revision += 1;
        self.refresh_scripts_view();
        self.apply_saved_settings(listener_changed, bypass_changed, autostart_changed);
        // Hot reload (iteration 2 §1.3); the outcome replaces the notice.
        if overlay_changed && !listener_changed && self.sync_user_overlay() {
            self.view.notice = Some(info_notice("设置已保存，正在热重载内核"));
        }
    }

    fn store_settings(&mut self, input: &SettingsInput, parsed: Parsed) -> AppResult<()> {
        let snapshot = self.settings.clone();
        self.settings.mixed_port = parsed.mixed_port;
        self.settings.allow_lan = input.allow_lan;
        self.settings.bypass = parsed.bypass;
        self.settings.default_user_agent = parsed.default_user_agent;
        self.settings.auto_connect = input.auto_connect;
        self.settings.close_to_tray = input.close_to_tray;
        self.settings.autostart = input.autostart;
        self.settings.connection_log_limit = parsed.connection_log_limit;
        self.settings.operation_log_days = parsed.operation_log_days;
        self.settings.ipv6 = input.ipv6;
        self.settings.unified_delay = input.unified_delay;
        if let Err(e) = self.save_settings_file() {
            self.settings = snapshot;
            return Err(e);
        }
        Ok(())
    }

    fn apply_saved_settings(
        &mut self,
        listener_changed: bool,
        bypass_changed: bool,
        autostart_changed: bool,
    ) {
        if autostart_changed {
            self.apply_autostart(self.settings.autostart);
        }
        if listener_changed && self.view.runtime.is_up() {
            // Reuse the port-change restart for a new listener scope.
            if let Some(previous) = self.running.take() {
                self.view.groups.clear();
                self.connection_source = "修改代理监听";
                self.start_after(Some(previous));
            }
            self.view.notice = Some(info_notice("设置已保存，正在按新的代理监听设置重启内核"));
            return;
        }
        if bypass_changed && self.view.system_proxy_active {
            if self.release_for_restart() && self.ensure_sysproxy() {
                self.view.notice = Some(info_notice("设置已保存，系统代理例外列表已更新"));
            }
        } else {
            if self.view.runtime.is_up() && !self.ensure_sysproxy() {
                return;
            }
            if !autostart_changed {
                self.view.notice = Some(info_notice("设置已保存"));
            }
        }
    }

    /// Records that the one-time close-to-tray hint was shown (§17.2).
    pub(super) fn close_hint_shown(&mut self) {
        if self.settings.close_hint_shown {
            return;
        }
        self.settings.close_hint_shown = true;
        if let Err(e) = self.save_settings_file() {
            tracing::warn!(error = %e, "settings not saved");
        }
        self.refresh_settings_view();
    }

    /// Writes or removes the Run entry (§11.6). The saved preference is the
    /// source of truth, so the registry is repaired whenever it disagrees.
    pub(super) fn apply_autostart(&mut self, wanted: bool) {
        let result = autostart::apply(wanted);
        if let Err(e) = &result {
            self.record_operation("设置开机启动", "", "手动", "失败", &e.to_string());
        }
        if let Err(e) = result.as_ref() {
            tracing::warn!(error = %e, "autostart entry not updated");
        }
        self.view.notice = Some(match result {
            Ok(true) if wanted => info_notice("已设置为开机启动"),
            Ok(true) => info_notice("已取消开机启动"),
            Ok(false) => info_notice("开机启动设置无需更改"),
            Err(e) => error_notice(&AppError::internal(STAGE, e)),
        });
    }

    /// User-chosen mode: saved, applied at runtime via `PATCH /configs`, and
    /// written into every later composed config (§9.2).
    pub(super) fn set_routing_mode(&mut self, mode: RoutingMode) {
        if self.settings.routing_mode == Some(mode) && self.view.routing_mode == Some(mode) {
            return;
        }
        let previous = self.settings.routing_mode.replace(mode);
        if let Err(e) = self.save_settings_file() {
            self.settings.routing_mode = previous;
            self.record_operation(
                "修改路由模式",
                mode.label(),
                "手动",
                "失败",
                &e.user_message(),
            );
            self.view.notice = Some(error_notice(&e));
            return;
        }
        self.refresh_scripts_view();
        if self.running.is_none() {
            let starting = matches!(
                self.view.runtime,
                RuntimeStatus::Starting | RuntimeStatus::Restarting
            );
            if !starting {
                self.view.routing_mode = Some(mode);
                self.view_dirty = true;
            }
            let when = if starting {
                "内核就绪后"
            } else {
                "下次连接"
            };
            self.record_operation(
                "修改路由模式",
                mode.label(),
                "手动",
                "成功",
                &format!("设置已保存，{when}生效"),
            );
            let hint = self.mode_rules_hint(mode);
            if !hint.is_empty() {
                self.view.notice = Some(info_notice(format!(
                    "已选择{}模式，{when}生效{hint}",
                    mode.label()
                )));
            }
            return;
        }
        self.sync_routing_mode();
    }

    pub(super) fn sync_routing_mode(&mut self) {
        if self.view.runtime != RuntimeStatus::Running {
            return;
        }
        let Some(running) = self.running.as_mut() else {
            return;
        };
        if !matches!(running.mode_sync, ModeSync::Idle) {
            running.mode_sync = ModeSync::Queued;
            return;
        }
        running.mode_sync = ModeSync::InFlight;
        let controller = running.controller.clone();
        let generation = self.generation;
        let wanted = self.settings.routing_mode;
        self.spawn(async move {
            let (actual, result) = sync_controller_mode(&controller, wanted).await;
            Internal::CoreMode(generation, actual, result)
        });
    }

    pub(super) fn on_core_mode(
        &mut self,
        generation: u64,
        actual: Option<RoutingMode>,
        result: AppResult<bool>,
    ) {
        if generation != self.generation {
            return;
        }
        let Some(running) = self.running.as_mut() else {
            return;
        };
        let queued = matches!(std::mem::take(&mut running.mode_sync), ModeSync::Queued);
        if self.view.runtime != RuntimeStatus::Running {
            return; // The reload completion reads the mode again.
        }
        if queued {
            self.sync_routing_mode();
            return;
        }
        self.view.routing_mode = actual;
        self.view_dirty = true;
        match (result, self.settings.routing_mode) {
            (Ok(true), Some(mode)) => {
                self.record_operation("修改路由模式", mode.label(), "系统", "成功", "已生效");
                self.view.notice = Some(info_notice(format!(
                    "已切换为{}模式{}",
                    mode.label(),
                    self.mode_rules_hint(mode)
                )));
                self.refresh_groups();
            }
            (Err(e), Some(mode)) => {
                self.record_operation(
                    "修改路由模式",
                    mode.label(),
                    "系统",
                    "失败",
                    &e.user_message(),
                );
                self.view.notice = Some(error_notice(&e));
            }
            (Err(e), None) => tracing::debug!(error = %e, "mode not readable"),
            _ => {}
        }
    }

    /// Global / direct ignore every rule, the extra ones included (iteration
    /// 2 §3.1); say so when the user has some enabled.
    fn mode_rules_hint(&self, mode: RoutingMode) -> &'static str {
        if mode == RoutingMode::Rule
            || !self.settings.custom_rules_enabled
            || self.rules.rules.is_empty()
        {
            ""
        } else {
            "；附加规则仅在规则模式下生效"
        }
    }

    pub(super) fn set_update_policy(&mut self, id: &str, interval_hours: u32, egress: usize) {
        let Some(profile) = self.profiles.get_mut(id) else {
            return;
        };
        let egress = EgressPolicy::ALL.get(egress).copied().unwrap_or_default();
        let interval_hours = interval_hours.min(MAX_INTERVAL_HOURS);
        if profile.update_policy.interval_hours == interval_hours
            && profile.update_policy.egress == egress
        {
            return;
        }
        let name = profile.name.clone();
        let summary = format!(
            "更新间隔：{} → {} 小时（0 为手动）；出口：{} → {}",
            profile.update_policy.interval_hours,
            interval_hours,
            profile.update_policy.egress.label(),
            egress.label()
        );
        let policy = &mut profile.update_policy;
        if policy.interval_hours != interval_hours {
            policy.interval_hours = interval_hours;
            policy.user_set = true;
        }
        policy.egress = egress;
        if !self.save_profiles() {
            self.record_operation("修改更新策略", &name, "手动", "失败", "配置保存失败");
            return;
        }
        self.record_operation("修改更新策略", &name, "手动", "成功", &summary);
        self.refresh_profiles_view();
        self.view.notice = Some(info_notice("更新设置已保存"));
    }

    /// The only path a full subscription URL takes out of the SecretStore
    /// (§17.3); it is never put into a UI property.
    pub(super) fn copy_profile_url(&mut self, id: &str) {
        let Some(SubscriptionSource::RemoteUrl { url_secret, .. }) =
            self.profiles.get(id).map(|p| p.source.clone())
        else {
            return;
        };
        let copied = self
            .secrets
            .get(&url_secret)
            .and_then(|v| {
                v.ok_or_else(|| {
                    AppError::new(AppErrorKind::Storage, STAGE, "找不到已保存的订阅地址")
                })
            })
            .and_then(|bytes| {
                let text = zeroize::Zeroizing::new(String::from_utf8_lossy(&bytes).into_owned());
                clipboard::set_text(&text).map_err(|e| AppError::internal(STAGE, e))
            });
        self.view.notice = Some(match copied {
            Ok(()) => info_notice("订阅链接已复制到剪贴板"),
            Err(e) => error_notice(&e),
        });
    }

    pub(super) fn update_geodata(&mut self) {
        if self.view.geo_updating {
            return;
        }
        let Some(running) = self.running.as_ref().filter(|_| self.view.runtime.is_up()) else {
            self.view.notice = Some(info_notice("请先连接，geodata 通过运行中的内核更新"));
            return;
        };
        let controller = running.controller.clone();
        self.view.geo_updating = true;
        self.spawn(async move { Internal::GeoUpdated(controller.upgrade_geo().await) });
    }

    pub(super) fn on_geo_updated(&mut self, result: AppResult<()>) {
        self.view.geo_updating = false;
        self.record_operation(
            "更新规则数据",
            "geodata",
            "手动",
            if result.is_ok() { "成功" } else { "失败" },
            &result
                .as_ref()
                .map(|_| "规则数据已更新".to_owned())
                .unwrap_or_else(|e| e.user_message()),
        );
        self.view.notice = Some(match result {
            Ok(()) => info_notice("geodata 已更新"),
            Err(e) => error_notice(&e).with_stage("geodata 更新"),
        });
    }

    /// Autostart is applied from [`Self::save_settings`] when the switch
    /// changes, and reconciled at startup (§11.6).
    ///
    /// Error bar retry button (§17.3).
    pub(super) fn retry(&mut self) {
        let Some(retry) = self.view.error.take().and_then(|n| n.retry) else {
            return;
        };
        let cmd = match retry {
            Retry::EnableTun => Command::SetTun(true),
            Retry::SwitchProfile(id) => {
                self.begin_profile_switch(&id, true);
                return;
            }
            Retry::RestoreSystemProxy => Command::RetrySystemProxyRestore,
            Retry::Connect => {
                if self.view.runtime != RuntimeStatus::Stopped
                    && !matches!(self.view.runtime, RuntimeStatus::Failed(_))
                {
                    return;
                }
                Command::Connect
            }
            Retry::UpdateProfile(id) => Command::UpdateProfile(id),
            Retry::RevalidateAccount(id) => Command::RevalidateAccount(id),
        };
        self.handle(cmd);
    }
}

/// Read after startup or hot reload, which may have used an older preference.
async fn sync_controller_mode(
    controller: &Controller,
    wanted: Option<RoutingMode>,
) -> (Option<RoutingMode>, AppResult<bool>) {
    let read = controller
        .mode()
        .await
        .map(|text| RoutingMode::parse(&text));
    let Some(mode) = wanted else {
        return match read {
            Ok(actual) => (actual, Ok(false)),
            Err(e) => (None, Err(e)),
        };
    };
    let actual = read.ok().flatten();
    if actual == Some(mode) {
        return (actual, Ok(false));
    }
    match controller
        .patch_configs(serde_json::json!({ "mode": mode.as_str() }))
        .await
    {
        Ok(()) => {
            let _ = controller.close_all_connections().await;
            (Some(mode), Ok(true))
        }
        Err(e) => (actual, Err(e)),
    }
}

struct Parsed {
    connection_log_limit: usize,
    operation_log_days: usize,
    mixed_port: u16,
    bypass: String,
    default_user_agent: String,
}

fn validate(input: &SettingsInput) -> AppResult<Parsed> {
    let invalid = |detail: &str| AppError::new(AppErrorKind::InvalidInput, STAGE, detail);
    let mixed_port: u16 = input
        .mixed_port
        .trim()
        .parse()
        .ok()
        .filter(|p| *p >= MIN_PORT)
        .ok_or_else(|| invalid(&format!("端口必须是 {MIN_PORT}–65535 之间的数字")))?;
    let bypass: String = input
        .bypass
        .split([';', '\n', '\r', ','])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(";");
    if bypass.len() > MAX_BYPASS || bypass.chars().any(char::is_control) {
        return Err(invalid("例外列表过长或包含非法字符"));
    }
    let connection_log_limit = parse_range(
        &input.connection_log_limit,
        MAX_CONNECTION_LOG_LIMIT,
        "连接日志条数",
    )?;
    let operation_log_days = parse_range(
        &input.operation_log_days,
        MAX_OPERATION_LOG_DAYS,
        "配置日志保留天数",
    )?;
    let ua = input.default_user_agent.trim();
    if ua.is_empty() || ua.len() > MAX_UA || !ua.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
        return Err(invalid("User-Agent 不能为空，且只能包含 ASCII 可见字符"));
    }
    Ok(Parsed {
        mixed_port,
        bypass,
        default_user_agent: ua.to_owned(),
        connection_log_limit,
        operation_log_days,
    })
}

fn parse_range(value: &str, max: usize, label: &str) -> AppResult<usize> {
    value
        .trim()
        .parse()
        .ok()
        .filter(|v| *v <= max)
        .ok_or_else(|| {
            AppError::new(
                AppErrorKind::InvalidInput,
                STAGE,
                format!("{label}必须是 0–{max} 之间的整数"),
            )
        })
}

fn setting_changes(
    saved: &meta::SettingsFile,
    parsed: &Parsed,
    input: &SettingsInput,
) -> Vec<String> {
    let mut changes = Vec::new();
    if parsed.mixed_port != saved.mixed_port {
        changes.push(format!("端口 {} → {}", saved.mixed_port, parsed.mixed_port));
    }
    if parsed.bypass != saved.bypass {
        changes.push("系统代理例外列表已修改".into());
    }
    if parsed.default_user_agent != saved.default_user_agent {
        changes.push("订阅 User-Agent 已修改".into());
    }
    if parsed.connection_log_limit != saved.connection_log_limit {
        changes.push(format!(
            "连接日志条数：{} → {}",
            saved.connection_log_limit, parsed.connection_log_limit
        ));
    }
    if parsed.operation_log_days != saved.operation_log_days {
        changes.push(format!(
            "配置日志保留天数：{} → {}",
            saved.operation_log_days, parsed.operation_log_days
        ));
    }
    if input.ipv6 != saved.ipv6 {
        changes.push(format!(
            "IPv6：{} → {}",
            saved.ipv6.label(),
            input.ipv6.label()
        ));
    }
    for (label, before, after) in [
        ("允许局域网代理", saved.allow_lan, input.allow_lan),
        ("自动连接", saved.auto_connect, input.auto_connect),
        ("关闭到托盘", saved.close_to_tray, input.close_to_tray),
        ("开机启动", saved.autostart, input.autostart),
        ("测速去除握手延迟", saved.unified_delay, input.unified_delay),
    ] {
        if before != after {
            changes.push(format!(
                "{label}：{} → {}",
                if before { "开" } else { "关" },
                if after { "开" } else { "关" }
            ));
        }
    }
    changes
}
